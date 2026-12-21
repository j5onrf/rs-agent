use anyhow::Result;
use eventsource_stream::Eventsource;
use futures_util::StreamExt;
use reqwest::Client;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use crate::config::ProviderConfig;
use crate::profile::ReasoningSetting;
use crate::spinner::InlineSpinner;
use crate::stream::{StreamRenderer, UsageStats};

const STREAM_IDLE_TIMEOUT_SECS: u64 = 120;
const FALLBACK_HEADER_TIMEOUT_SECS: u64 = 15;
const CONNECT_TIMEOUT_SECS: u64 = 15;

pub enum StreamEvent<'a> {
    Chunk(&'a str, bool),
    ToolStart,
    Fallback(&'a str),
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ChatMessage {
    pub role: String,
    pub content: Value,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reasoning_content: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool_calls: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool_call_id: Option<String>,
}

impl ChatMessage {
    pub fn system(content: impl Into<String>) -> Self {
        Self {
            role: "system".into(),
            content: Value::String(content.into()),
            reasoning_content: None,
            tool_calls: None,
            tool_call_id: None,
        }
    }

    pub fn user(content: impl Into<String>) -> Self {
        Self {
            role: "user".into(),
            content: Value::String(content.into()),
            reasoning_content: None,
            tool_calls: None,
            tool_call_id: None,
        }
    }

    pub fn assistant(content: impl Into<String>) -> Self {
        Self {
            role: "assistant".into(),
            content: Value::String(content.into()),
            reasoning_content: None,
            tool_calls: None,
            tool_call_id: None,
        }
    }

    pub fn assistant_with_reasoning(content: impl Into<String>, reasoning: Option<String>) -> Self {
        Self {
            role: "assistant".into(),
            content: Value::String(content.into()),
            reasoning_content: reasoning,
            tool_calls: None,
            tool_call_id: None,
        }
    }

    pub fn tool_response(tool_call_id: String, content: String) -> Self {
        Self {
            role: "tool".into(),
            content: Value::String(content),
            reasoning_content: None,
            tool_calls: None,
            tool_call_id: Some(tool_call_id),
        }
    }

    pub fn content_as_str(&self) -> &str {
        self.content.as_str().unwrap_or("")
    }
}

fn pct_encode_query(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for &b in s.as_bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{:02X}", b));
        }
    }
    out
}

fn derive_props_urls(base_url: &str, model: &str) -> Vec<String> {
    let no_query = base_url.split('?').next().unwrap_or(base_url).trim().trim_end_matches('/');
    let root = no_query
        .strip_suffix("/v1/chat/completions")
        .or_else(|| no_query.strip_suffix("/chat/completions"))
        .or_else(|| no_query.strip_suffix("/v1"))
        .unwrap_or(no_query);
    let plain = format!("{root}/props");
    let m = model.trim();
    if !m.is_empty() && !m.eq_ignore_ascii_case("local-model") && !m.eq_ignore_ascii_case("default") {
        vec![format!("{plain}?model={}", pct_encode_query(m)), plain]
    } else {
        vec![plain]
    }
}

fn parse_reasoning_effort_levels(json: &Value) -> Vec<String> {
    let caps = match json.get("chat_template_caps") {
        Some(c) => c,
        None => return Vec::new(),
    };
    if caps.get("supports_reasoning_effort").and_then(|v| v.as_bool()) == Some(false) {
        return Vec::new();
    }
    caps.get("reasoning_effort_levels")
        .and_then(|v| v.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|x| x.as_str().map(|s| s.trim().to_ascii_lowercase()))
                .filter(|s| !s.is_empty())
                .collect()
        })
        .unwrap_or_default()
}

fn effort_rank(level: &str) -> Option<i32> {
    match level.trim().to_ascii_lowercase().as_str() {
        "none" => Some(0),
        "minimal" => Some(1),
        "low" => Some(2),
        "medium" => Some(3),
        "high" => Some(4),
        "xhigh" => Some(5),
        "max" => Some(6),
        _ => None,
    }
}

fn resolve_local_reasoning_effort(setting: &ReasoningSetting, levels: &[String]) -> Option<String> {
    if levels.is_empty() {
        return None;
    }
    let is_off = matches!(setting, ReasoningSetting::Tokens(0))
        || matches!(setting, ReasoningSetting::Tier(t) if t.eq_ignore_ascii_case("none"));
    if is_off {
        // Only emit "none" if the loaded template explicitly accepts it (per llama.cpp server-common.cpp)
        return levels.iter().find(|l| l.eq_ignore_ascii_case("none")).cloned();
    }

    let wanted = match setting {
        ReasoningSetting::Tier(t) => t.to_ascii_lowercase(),
        ReasoningSetting::Tokens(n) => {
            if *n <= 100 {
                "minimal".into()
            } else if *n <= 350 {
                "low".into()
            } else if *n <= 750 {
                "medium".into()
            } else if *n <= 2000 {
                "high".into()
            } else {
                "xhigh".into()
            }
        }
    };

    if let Some(exact) = levels.iter().find(|l| l.eq_ignore_ascii_case(&wanted)) {
        return Some(exact.clone());
    }

    let non_none: Vec<&String> = levels.iter().filter(|l| !l.eq_ignore_ascii_case("none")).collect();
    let pool = if non_none.is_empty() { levels.iter().collect() } else { non_none };

    if let Some(w_rank) = effort_rank(&wanted) {
        if let Some(best) = pool
            .iter()
            .filter_map(|cand| effort_rank(cand).map(|r| (r, *cand)))
            .min_by_key(|(r, _)| ((r - w_rank).abs(), -*r))
            .map(|(_, cand)| cand.clone())
        {
            return Some(best);
        }
    }
    pool.first().map(|s| (*s).clone())
}

pub struct LlmClient {
    reasoning: std::sync::Mutex<Option<ReasoningSetting>>,
    last_model: std::sync::Mutex<String>,
    last_fallback_model: std::sync::Mutex<Option<String>>,
    props_cache: std::sync::Mutex<Option<(String, String, Vec<String>)>>,
    http: Client,
    config: ProviderConfig,
}

#[inline]
pub fn is_local_endpoint(url: &str) -> bool {
    let u = url.to_lowercase();
    u.contains("127.0.0.1")
        || u.contains("localhost")
        || u.contains("0.0.0.0")
        || u.contains("::1")
        || u.contains(":8080")
        || u.contains(":11434")
        || u.contains(":20128")
        || u.contains(".local")
}

/// Redacts query parameters that could leak credentials in error telemetry.
fn redact_url(url: &str) -> String {
    if let Some((base, query)) = url.split_once('?') {
        let clean: Vec<String> = query
            .split('&')
            .map(|pair| {
                if let Some((k, _)) = pair.split_once('=') {
                    if k.eq_ignore_ascii_case("key")
                        || k.eq_ignore_ascii_case("api_key")
                        || k.eq_ignore_ascii_case("token")
                        || k.eq_ignore_ascii_case("access_token")
                    {
                        return format!("{}=[REDACTED]", k);
                    }
                }
                pair.to_string()
            })
            .collect();
        format!("{}?{}", base, clean.join("&"))
    } else {
        url.to_string()
    }
}

fn strip_html_error(raw: &str) -> String {
    let t = raw.trim();
    let low = t.to_ascii_lowercase();
    if !(low.starts_with("<!doctype") || low.starts_with("<html") || low.contains("<body")) {
        return t.to_string();
    }
    if let Some(title) = low
        .find("<title>")
        .and_then(|a| {
            let start = a + 7;
            low[start..]
                .find("</title>")
                .and_then(|b| t.get(start..start + b).map(|s| s.split_whitespace().collect::<Vec<_>>().join(" ")))
        })
        .filter(|s| !s.is_empty())
    {
        return title;
    }
    let mut out = String::with_capacity(t.len().min(400));
    let mut in_tag = false;
    for ch in t.chars() {
        if out.len() >= 1600 {
            break;
        }
        match ch {
            '<' => in_tag = true,
            '>' => {
                in_tag = false;
                if !out.ends_with(' ') {
                    out.push(' ');
                }
            }
            _ if !in_tag => out.push(ch),
            _ => {}
        }
    }
    let clean = out.split_whitespace().collect::<Vec<_>>().join(" ");
    if clean.is_empty() {
        "HTML error response".into()
    } else {
        clean
    }
}

/// Normalizes error details from JSON payloads into clamped, actionable messages.
fn format_http_error(status: reqwest::StatusCode, body_text: &str, model: &str, url: &str) -> String {
    let clean_url = redact_url(url);
    let extracted = serde_json::from_str::<Value>(body_text).ok().and_then(|v| {
        if let Some(err) = v.get("error") {
            if let Some(s) = err.as_str() {
                return Some(s.to_string());
            }
            if let Some(m) = err.get("message").and_then(|m| m.as_str()) {
                return Some(m.to_string());
            }
            if let Some(arr) = err.as_array() {
                let msgs: Vec<&str> = arr
                    .iter()
                    .filter_map(|e| e.get("message").and_then(|m| m.as_str()).or_else(|| e.as_str()))
                    .collect();
                if !msgs.is_empty() {
                    return Some(msgs.join("; "));
                }
            }
        }
        if let Some(arr) = v.get("errors").and_then(|e| e.as_array()) {
            let msgs: Vec<&str> =
                arr.iter().filter_map(|e| e.get("message").and_then(|m| m.as_str()).or_else(|| e.as_str())).collect();
            if !msgs.is_empty() {
                return Some(msgs.join("; "));
            }
        }
        v.get("message")
            .and_then(|m| m.as_str())
            .or_else(|| v.get("detail").and_then(|d| d.as_str()))
            .map(ToString::to_string)
    });

    let raw_detail = extracted.unwrap_or_else(|| {
        let cleaned = strip_html_error(body_text);
        if cleaned.is_empty() {
            "Empty response body".into()
        } else {
            cleaned
        }
    });
    let detail: String = raw_detail.chars().take(400).collect();

    match status.as_u16() {
        400 => {
            format!("HTTP 400 Bad Request from '{}': {}\nCheck model parameters or message schema.", clean_url, detail)
        }
        401 => format!("HTTP 401 Unauthorized from '{}': Invalid or missing API key.\nDetail: {}", clean_url, detail),
        403 => {
            format!("HTTP 403 Forbidden from '{}': Access denied for model '{}'.\nDetail: {}", clean_url, model, detail)
        }
        404 => format!(
            "HTTP 404 Not Found from '{}': Model '{}' or route does not exist.\nDetail: {}",
            clean_url, model, detail
        ),
        429 => format!(
            "HTTP 429 Too Many Requests from '{}': Rate limit or quota exhausted.\nDetail: {}",
            clean_url, detail
        ),
        500 => format!("HTTP 500 Internal Server Error from '{}':\nDetail: {}", clean_url, detail),
        502..=504 => format!(
            "HTTP {} Server Unavailable from '{}': Is the endpoint running?\nDetail: {}",
            status.as_u16(),
            clean_url,
            detail
        ),
        code => format!("HTTP {} Error from '{}': {}", code, clean_url, detail),
    }
}

/// Enforces tool pairing: normalizes IDs/arguments, prunes empty stubs or orphaned tools, and synthesizes cancelled results.
fn sanitize_tool_pairing(messages: &mut Vec<Value>) {
    let mut i = 0;
    while i < messages.len() {
        let role = messages[i].get("role").and_then(|r| r.as_str()).unwrap_or("").to_string();

        if role == "assistant" {
            let has_tool_calls =
                messages[i].get("tool_calls").and_then(|tc| tc.as_array()).map(|arr| !arr.is_empty()).unwrap_or(false);

            if let Some(obj) = messages[i].as_object_mut() {
                if obj.get("content").map(|c| c.is_null()).unwrap_or(true) {
                    obj.insert("content".to_string(), Value::String(String::new()));
                }
                if !has_tool_calls {
                    obj.remove("tool_calls");
                }
            }

            if !has_tool_calls {
                let is_empty = messages[i].get("content").and_then(|c| c.as_str()).is_some_and(|t| t.is_empty());
                if is_empty && messages.len() > 1 {
                    messages.remove(i);
                } else {
                    i += 1;
                }
                continue;
            }

            let mut expected_ids: Vec<String> = Vec::new();
            let mut seen_ids = std::collections::HashSet::new();
            if let Some(arr) = messages[i].get_mut("tool_calls").and_then(|tc| tc.as_array_mut()) {
                for (k, tc) in arr.iter_mut().enumerate() {
                    let Some(tc_obj) = tc.as_object_mut() else { continue };
                    if tc_obj.get("type").and_then(|v| v.as_str()).is_none_or(str::is_empty) {
                        tc_obj.insert("type".to_string(), Value::String("function".to_string()));
                    }
                    let raw_id = tc_obj.get("id").and_then(|v| v.as_str()).unwrap_or("").trim().to_string();
                    let final_id = if raw_id.is_empty() || !seen_ids.insert(raw_id.clone()) {
                        let mut cand = format!("call_{i}_{k}");
                        while !seen_ids.insert(cand.clone()) {
                            cand.push('_');
                        }
                        tc_obj.insert("id".to_string(), Value::String(cand.clone()));
                        cand
                    } else {
                        raw_id
                    };
                    expected_ids.push(final_id);

                    if let Some(fn_obj) = tc_obj.get_mut("function").and_then(|f| f.as_object_mut()) {
                        let valid_args = fn_obj
                            .get("arguments")
                            .and_then(|a| a.as_str())
                            .is_some_and(|s| !s.trim().is_empty() && serde_json::from_str::<Value>(s).is_ok());
                        if !valid_args {
                            let fixed = match fn_obj.get("arguments") {
                                Some(v) if v.is_object() => v.to_string(),
                                _ => "{}".to_string(),
                            };
                            fn_obj.insert("arguments".to_string(), Value::String(fixed));
                        }
                    }
                }
            }

            let mut j = i + 1;
            while j < messages.len() {
                if messages[j].get("role").and_then(|r| r.as_str()) == Some("tool") {
                    let call_id = messages[j].get("tool_call_id").and_then(|id| id.as_str()).unwrap_or("");
                    if expected_ids.iter().any(|id| id == call_id) {
                        expected_ids.retain(|id| id != call_id);
                        if let Some(obj) = messages[j].as_object_mut() {
                            if obj.get("content").map(|c| c.is_null()).unwrap_or(true) {
                                obj.insert("content".to_string(), Value::String(String::new()));
                            }
                        }
                        j += 1;
                    } else {
                        // Prune unmatched or duplicate tool responses to prevent OpenAI/Gemini/Anthropic 400 rejection
                        messages.remove(j);
                    }
                } else {
                    break;
                }
            }

            for missing_id in expected_ids {
                messages.insert(
                    j,
                    serde_json::json!({
                        "role": "tool",
                        "tool_call_id": missing_id,
                        "content": "[Tool action cancelled or interrupted]"
                    }),
                );
                j += 1;
            }

            i = j;
        } else if role == "tool" {
            messages.remove(i);
        } else {
            if let Some(obj) = messages[i].as_object_mut() {
                if obj.get("content").map(|c| c.is_null()).unwrap_or(true) {
                    obj.insert("content".to_string(), Value::String(String::new()));
                }
            }
            i += 1;
        }
    }
}

#[inline]
fn extract_response_model_version(json: &Value, is_google: bool) -> Option<String> {
    let explicit = json.get("modelVersion").or_else(|| json.get("model_version")).and_then(|v| v.as_str());
    let candidate = explicit.or_else(|| if is_google { json.get("model").and_then(|v| v.as_str()) } else { None })?;
    let clean = candidate.trim().strip_prefix("models/").unwrap_or(candidate.trim());
    if clean.is_empty() {
        None
    } else {
        Some(clean.to_string())
    }
}

fn format_telemetry_model(requested: &str, observed: Option<&str>) -> String {
    let Some(mv) = observed.map(str::trim).filter(|s| !s.is_empty()) else {
        return requested.to_string();
    };
    if mv.eq_ignore_ascii_case(requested) {
        requested.to_string()
    } else if mv.contains(requested) {
        mv.to_string()
    } else {
        format!("{requested} ({mv})")
    }
}

#[inline]
fn parse_usage_and_timings(json: &Value, stats: &mut UsageStats) {
    if let Some(usage) = json.get("usage") {
        if let Some(p) = usage.get("prompt_tokens").and_then(|v| v.as_u64()) {
            stats.prompt_tokens = p as usize;
        }
        if let Some(c) = usage.get("completion_tokens").and_then(|v| v.as_u64()) {
            stats.completion_tokens = c as usize;
        }
        if let Some(t) = usage.get("total_tokens").and_then(|v| v.as_u64()) {
            stats.total_tokens = t as usize;
        }
        if let Some(cached) = usage
            .get("prompt_tokens_details")
            .and_then(|d| d.get("cached_tokens"))
            .and_then(|v| v.as_u64())
            .or_else(|| usage.get("cached_tokens").and_then(|v| v.as_u64()))
        {
            stats.cached_tokens = cached as usize;
        }
        if let Some(reasoning) =
            usage.get("completion_tokens_details").and_then(|d| d.get("reasoning_tokens")).and_then(|v| v.as_u64())
        {
            stats.reasoning_tokens = reasoning as usize;
        }
    }

    if let Some(timings) = json.get("timings") {
        if let Some(cache_n) = timings.get("cache_n").and_then(|v| v.as_u64()) {
            if stats.cached_tokens == 0 {
                stats.cached_tokens = cache_n as usize;
            }
        }
        if let Some(tps) = timings.get("predicted_per_second").and_then(|v| v.as_f64()).filter(|&v| v > 0.0) {
            stats.predicted_tps = Some(tps);
        }
    }
}

#[inline]
fn accumulate_tool_calls(delta: &Value, tool_calls_map: &mut BTreeMap<usize, (String, String, String, Option<Value>)>) {
    if let Some(tc_array) = delta.get("tool_calls").and_then(|v| v.as_array()) {
        for tc in tc_array {
            let tc_id = tc.get("id").and_then(|v| v.as_str()).filter(|s| !s.is_empty());
            let tc_fn = tc.get("function");
            let tc_fn_name = tc_fn.and_then(|f| f.get("name")).and_then(|v| v.as_str()).filter(|s| !s.is_empty());

            // Resilient index resolution: handle standard OpenAI index or Google's missing index
            let idx = if let Some(i) = tc.get("index").and_then(|v| v.as_u64()) {
                i as usize
            } else if let Some(id) = tc_id {
                if let Some((&existing_idx, _)) = tool_calls_map.iter().find(|(_, entry)| entry.0 == id) {
                    existing_idx
                } else if tool_calls_map.is_empty() {
                    0
                } else {
                    tool_calls_map.keys().max().map_or(0, |m| m + 1)
                }
            } else if let Some(name) = tc_fn_name {
                if let Some((&last_idx, last_entry)) = tool_calls_map.iter().next_back() {
                    if !last_entry.1.is_empty() && (!last_entry.2.is_empty() || last_entry.1 != name) {
                        last_idx + 1
                    } else {
                        last_idx
                    }
                } else {
                    0
                }
            } else {
                tool_calls_map.keys().next_back().copied().unwrap_or(0)
            };

            let entry = tool_calls_map.entry(idx).or_insert_with(|| {
                (
                    tc_id.map(ToString::to_string).unwrap_or_else(|| format!("call_{idx}")),
                    String::new(),
                    String::new(),
                    None,
                )
            });

            if let Some(id) = tc_id {
                entry.0 = id.to_string();
            }
            if let Some(name) = tc_fn_name {
                entry.1 = name.to_string();
            }
            if let Some(fn_obj) = tc_fn {
                if let Some(args) = fn_obj.get("arguments").and_then(|v| v.as_str()) {
                    entry.2.push_str(args);
                } else if let Some(params) = fn_obj.get("parameters") {
                    if let Some(s) = params.as_str() {
                        entry.2.push_str(s);
                    } else if params.is_object() {
                        entry.2.push_str(&params.to_string());
                    }
                }
            }
            if let Some(ec) = tc.get("extra_content") {
                entry.3 = Some(ec.clone());
            } else if let Some(ec) = delta.get("extra_content") {
                entry.3 = Some(ec.clone());
            }
        }
    }
}

#[inline]
fn extract_stream_error(json: &Value) -> Option<String> {
    if let Some(err) = json.get("error") {
        if let Some(s) = err.as_str() {
            return Some(s.to_string());
        }
        if let Some(m) = err.get("message").and_then(|m| m.as_str()) {
            return Some(m.to_string());
        }
    }
    if let Some(arr) = json.get("errors").and_then(|e| e.as_array()) {
        let msgs: Vec<&str> =
            arr.iter().filter_map(|e| e.get("message").and_then(|m| m.as_str()).or_else(|| e.as_str())).collect();
        if !msgs.is_empty() {
            return Some(msgs.join("; "));
        }
    }
    None
}

#[inline]
fn extract_delta_reasoning(delta: &Value) -> Option<&str> {
    delta
        .get("reasoning_content")
        .or_else(|| delta.get("thinking"))
        .or_else(|| delta.get("reasoning"))
        .and_then(|r| r.as_str())
}

impl LlmClient {
    pub fn set_reasoning(&self, setting: Option<ReasoningSetting>) {
        if let Ok(mut guard) = self.reasoning.lock() {
            *guard = setting;
        }
    }

    fn current_reasoning(&self) -> Option<ReasoningSetting> {
        self.reasoning.lock().ok().and_then(|g| g.clone())
    }

    pub fn last_model(&self) -> String {
        self.last_model.lock().map(|g| g.clone()).unwrap_or_else(|_| self.config.model.clone())
    }

    pub fn last_fallback_model(&self) -> Option<String> {
        self.last_fallback_model.lock().ok().and_then(|g| g.clone())
    }

    pub fn new(config: ProviderConfig) -> Self {
        let initial_model = config.model.clone();
        let http = Client::builder()
            .connect_timeout(Duration::from_secs(CONNECT_TIMEOUT_SECS))
            .tcp_keepalive(Duration::from_secs(30))
            .pool_idle_timeout(Duration::from_secs(90))
            .pool_max_idle_per_host(10)
            .build()
            .unwrap_or_default();

        Self {
            reasoning: std::sync::Mutex::new(None),
            last_model: std::sync::Mutex::new(initial_model),
            last_fallback_model: std::sync::Mutex::new(None),
            props_cache: std::sync::Mutex::new(None),
            http,
            config,
        }
    }

    fn cached_effort_levels(&self, model: &str) -> Vec<String> {
        self.props_cache
            .lock()
            .ok()
            .and_then(|g| {
                g.as_ref().filter(|(u, m, _)| u == &self.config.base_url && m == model).map(|(_, _, l)| l.clone())
            })
            .unwrap_or_default()
    }

    async fn ensure_local_effort_levels(&self, model: &str) {
        let already = self
            .props_cache
            .lock()
            .ok()
            .is_some_and(|g| g.as_ref().is_some_and(|(u, m, _)| u == &self.config.base_url && m == model));
        if already {
            return;
        }
        let mut levels = Vec::new();
        let mut should_cache = false;
        for url in derive_props_urls(&self.config.base_url, model) {
            if let Ok(Ok(resp)) = tokio::time::timeout(Duration::from_millis(250), self.http.get(&url).send()).await {
                let st = resp.status();
                if st.is_success() {
                    should_cache = true;
                    if let Ok(json) = resp.json::<Value>().await {
                        levels = parse_reasoning_effort_levels(&json);
                    }
                    break;
                } else if matches!(st.as_u16(), 404 | 405) {
                    should_cache = true;
                } else {
                    should_cache = false;
                    break;
                }
            }
        }
        if should_cache {
            if let Ok(mut g) = self.props_cache.lock() {
                *g = Some((self.config.base_url.clone(), model.to_string(), levels));
            }
        }
    }

    #[cfg(test)]
    fn build_request_body(&self, messages: &[ChatMessage], tools: Option<Value>) -> Value {
        self.build_request_body_with_reasoning(&self.config.model, messages, tools, None)
    }

    fn build_request_body_with_reasoning(
        &self,
        model: &str,
        messages: &[ChatMessage],
        tools: Option<Value>,
        reasoning_override: Option<Option<ReasoningSetting>>,
    ) -> Value {
        let levels = self.cached_effort_levels(model);
        self.build_request_body_with_caps(model, messages, tools, reasoning_override, &levels)
    }

    fn build_request_body_with_caps(
        &self,
        model: &str,
        messages: &[ChatMessage],
        tools: Option<Value>,
        reasoning_override: Option<Option<ReasoningSetting>>,
        effort_levels: &[String],
    ) -> Value {
        let active_reasoning = reasoning_override.unwrap_or_else(|| self.current_reasoning());
        let is_local = is_local_endpoint(&self.config.base_url);
        let is_google = self.config.base_url.contains("googleapis.com") || model.to_lowercase().contains("gemini");

        let mut sanitized_messages = serde_json::to_value(messages).unwrap_or_else(|_| serde_json::json!([]));

        if let Some(arr) = sanitized_messages.as_array_mut() {
            sanitize_tool_pairing(arr);
            // Strip prior-turn and non-tool-loop reasoning_content; keep active intra-turn tool reasoning for DeepSeek/Qwen.
            let active_start =
                arr.iter().rposition(|m| m.get("role").and_then(|r| r.as_str()) == Some("user")).unwrap_or(arr.len());
            for (idx, msg) in arr.iter_mut().enumerate() {
                let Some(obj) = msg.as_object_mut() else { continue };
                let has_calls = obj.get("tool_calls").and_then(|v| v.as_array()).is_some_and(|a| !a.is_empty());
                let empty_reasoning =
                    obj.get("reasoning_content").and_then(|v| v.as_str()).is_some_and(|s| s.trim().is_empty());
                if idx < active_start || !has_calls || empty_reasoning {
                    obj.remove("reasoning_content");
                }
            }
        }

        if is_google {
            if let Some(arr) = sanitized_messages.as_array_mut() {
                let mut tool_names: std::collections::HashMap<String, String> = std::collections::HashMap::new();
                for msg in arr {
                    if let Some(obj) = msg.as_object_mut() {
                        obj.remove("reasoning_content");
                    }
                    let role = msg.get("role").and_then(|r| r.as_str()).unwrap_or("").to_string();
                    if role == "tool" {
                        if let Some(obj) = msg.as_object_mut() {
                            let call_id = obj.get("tool_call_id").and_then(|v| v.as_str()).unwrap_or("");
                            if let Some(name) = tool_names.get(call_id) {
                                obj.insert("name".to_string(), Value::String(name.clone()));
                            }
                        }
                        continue;
                    }
                    if role == "assistant" {
                        if let Some(tcs) = msg.get_mut("tool_calls").and_then(|v| v.as_array_mut()) {
                            for tc in tcs.iter_mut() {
                                let tc_id = tc.get("id").and_then(|v| v.as_str()).unwrap_or("").to_string();
                                if let Some(fn_obj) = tc.get_mut("function").and_then(|f| f.as_object_mut()) {
                                    if let Some(name) = fn_obj.get("name").and_then(|v| v.as_str()) {
                                        if !tc_id.is_empty() {
                                            tool_names.insert(tc_id, name.to_string());
                                        }
                                    }
                                    if let Some(args_val) = fn_obj.get_mut("arguments") {
                                        let needs_heal = match args_val.as_str() {
                                            Some(s) => s.trim().is_empty() || serde_json::from_str::<Value>(s).is_err(),
                                            None => true,
                                        };
                                        if needs_heal {
                                            *args_val = Value::String("{}".to_string());
                                        }
                                    }
                                }
                            }
                            // Gemini 4 parallel tool turns carry thought_signature only on the first call
                            let first_has_sig = tcs
                                .first()
                                .and_then(|tc| tc.get("extra_content"))
                                .and_then(|ec| ec.get("google"))
                                .and_then(|g| g.get("thought_signature"))
                                .and_then(|s| s.as_str())
                                .map(|s| !s.is_empty())
                                .unwrap_or(false);

                            if !first_has_sig {
                                if let Some(first_obj) = tcs.first_mut().and_then(|tc| tc.as_object_mut()) {
                                    first_obj.insert(
                                        "extra_content".to_string(),
                                        serde_json::json!({
                                            "google": {
                                                "thought_signature": "skip_thought_signature_validator"
                                            }
                                        }),
                                    );
                                }
                            }
                        }
                    }
                }
            }
        }

        let mut body = serde_json::json!({
            "model": model,
            "messages": sanitized_messages,
            "stream": true,
            "stream_options": { "include_usage": true }
        });

        if let Some(tool_specs) = tools {
            body["tools"] = tool_specs;
        }

        if is_local {
            body["cache_prompt"] = serde_json::json!(true);

            if let Some(setting) = active_reasoning {
                let rb = setting.to_local_tokens();
                if let Some(obj) = body.as_object_mut() {
                    obj.insert("reasoning_budget".to_string(), serde_json::json!(rb));
                    obj.insert("reasoning_budget_tokens".to_string(), serde_json::json!(rb));
                    obj.insert("thinking_budget_tokens".to_string(), serde_json::json!(rb));
                    let mut ct_kwargs = serde_json::Map::new();
                    if rb == 0 {
                        ct_kwargs.insert("enable_thinking".to_string(), serde_json::json!(false));
                    }
                    if let Some(effort) = resolve_local_reasoning_effort(&setting, effort_levels) {
                        ct_kwargs.insert("reasoning_effort".to_string(), serde_json::json!(effort));
                    }
                    if !ct_kwargs.is_empty() {
                        obj.insert("chat_template_kwargs".to_string(), Value::Object(ct_kwargs));
                    }
                }
            }
        } else if let Some(setting) = active_reasoning {
            if self.config.base_url.contains("openrouter.ai") {
                body["reasoning"] = match setting {
                    ReasoningSetting::Tokens(0) => serde_json::json!({ "effort": "none" }),
                    ReasoningSetting::Tokens(n) => serde_json::json!({ "max_tokens": n }),
                    ReasoningSetting::Tier(t) => serde_json::json!({ "effort": t }),
                };
            } else {
                let effort = setting.to_cloud_tier(is_google, model);
                body["reasoning_effort"] = serde_json::json!(effort);
            }
        }

        body
    }

    fn prepare_request(&self, body: &Value) -> reqwest::RequestBuilder {
        let mut req = self
            .http
            .post(&self.config.base_url)
            .header("Content-Type", "application/json")
            .header("Accept", "text/event-stream, application/json")
            .header("Cache-Control", "no-cache")
            .json(body);

        if self.config.api_key != "not-needed" && !self.config.api_key.is_empty() {
            req = req.header("Authorization", format!("Bearer {}", self.config.api_key));
        }

        if self.config.base_url.contains("openrouter.ai") {
            req = req.header("HTTP-Referer", "https://github.com/j5onrf/rs-agent");
            req = req.header("X-Title", "rs-agent");
        }

        req
    }

    fn is_retryable_status(status: reqwest::StatusCode) -> bool {
        matches!(status.as_u16(), 404 | 408 | 429 | 500 | 502 | 503 | 504)
    }

    fn is_transient_same_model_status(status: reqwest::StatusCode) -> bool {
        matches!(status.as_u16(), 408 | 429 | 500 | 502 | 503 | 504)
    }

    fn parse_retry_after_secs(headers: &reqwest::header::HeaderMap) -> Option<u64> {
        headers
            .get(reqwest::header::RETRY_AFTER)
            .and_then(|v| v.to_str().ok())
            .and_then(|s| s.trim().parse::<u64>().ok())
            .map(|s| s.clamp(1, 8))
    }

    async fn wait_for_cancel(cancel_flag: &Option<Arc<AtomicBool>>) {
        if let Some(ref flag) = cancel_flag {
            while !flag.load(Ordering::Relaxed) {
                tokio::time::sleep(Duration::from_millis(30)).await;
            }
        } else {
            std::future::pending::<()>().await;
        }
    }

    async fn try_stream_once<F>(
        &self,
        model: &str,
        has_fallback: bool,
        messages: &[ChatMessage],
        tools: Option<Value>,
        cancel_flag: Option<Arc<AtomicBool>>,
        reasoning_override: Option<Option<ReasoningSetting>>,
        on_event: &mut F,
    ) -> std::result::Result<
        (String, Option<String>, Option<Vec<Value>>, UsageStats),
        (anyhow::Error, bool, bool, Option<u64>),
    >
    where
        F: FnMut(StreamEvent<'_>) + Send,
    {
        if is_local_endpoint(&self.config.base_url)
            && reasoning_override.as_ref().map_or_else(|| self.current_reasoning().is_some(), |o| o.is_some())
        {
            self.ensure_local_effort_levels(model).await;
        }
        let body = self.build_request_body_with_reasoning(model, messages, tools, reasoning_override);
        let req = self.prepare_request(&body);
        let wait_secs = if has_fallback { FALLBACK_HEADER_TIMEOUT_SECS } else { STREAM_IDLE_TIMEOUT_SECS };

        let response = tokio::select! {
            biased;
            _ = Self::wait_for_cancel(&cancel_flag) => {
                return Err((anyhow::anyhow!("Cancelled"), false, false, None));
            }
            send_res = tokio::time::timeout(Duration::from_secs(wait_secs), req.send()) => match send_res {
                Ok(Ok(res)) => res,
                Ok(Err(e)) => {
                    return Err((anyhow::Error::new(e).context("Failed to connect to LLM endpoint"), true, true, None));
                }
                Err(_) => {
                    return Err((
                        anyhow::anyhow!("Connection timeout waiting for response from '{}'", redact_url(&self.config.base_url)),
                        true,
                        false,
                        None,
                    ));
                }
            }
        };

        if !response.status().is_success() {
            let status = response.status();
            let retry_after = Self::parse_retry_after_secs(response.headers());
            let err_body = response.text().await.unwrap_or_default();
            let err_msg =
                crate::security::redact_secrets(&format_http_error(status, &err_body, model, &self.config.base_url));
            return Err((
                anyhow::anyhow!("{}", err_msg),
                Self::is_retryable_status(status),
                Self::is_transient_same_model_status(status),
                retry_after,
            ));
        }

        let mut stream = response.bytes_stream().eventsource();
        let mut full_response = String::new();
        let mut full_reasoning = String::new();
        let mut think_parser = ThinkTagParser::new();
        let mut saw_done = false;
        let mut saw_finish = false;
        let mut has_emitted = false;
        let mut first_token_at: Option<std::time::Instant> = None;
        let mut last_token_at: Option<std::time::Instant> = None;
        let is_google_model =
            self.config.base_url.contains("googleapis.com") || model.to_lowercase().contains("gemini");
        let mut observed_model_version: Option<String> = None;
        let mut stats = UsageStats::default();
        let mut tool_calls_map: BTreeMap<usize, (String, String, String, Option<Value>)> = BTreeMap::new();
        let mut stream_err: Option<(anyhow::Error, bool, bool, Option<u64>)> = None;

        while let Some(event_res) = {
            let chunk_timeout =
                if !has_emitted && has_fallback { FALLBACK_HEADER_TIMEOUT_SECS } else { STREAM_IDLE_TIMEOUT_SECS };
            tokio::select! {
                biased;
                _ = async {
                    if let Some(ref flag) = cancel_flag {
                        while !flag.load(Ordering::Relaxed) {
                            tokio::time::sleep(Duration::from_millis(30)).await;
                        }
                    } else {
                        std::future::pending::<()>().await;
                    }
                } => {
                    None
                }
                next_opt = tokio::time::timeout(Duration::from_secs(chunk_timeout), stream.next()) => {
                    match next_opt {
                        Ok(Some(ev)) => Some(ev),
                        Ok(None) => None,
                        Err(_) => {
                            stream_err = Some((
                                anyhow::anyhow!(
                                    "Stream idle timeout: no data received from '{}' for {}s",
                                    redact_url(&self.config.base_url),
                                    chunk_timeout
                                ),
                                !has_emitted,
                                false,
                                None,
                            ));
                            None
                        }
                    }
                }
            }
        } {
            let event = match event_res {
                Ok(ev) => ev,
                Err(e) => {
                    stream_err =
                        Some((anyhow::anyhow!("Error reading SSE event: {}", e), !has_emitted, !has_emitted, None));
                    break;
                }
            };

            if event.data == "[DONE]" {
                saw_done = true;
                break;
            }

            if let Ok(json) = serde_json::from_str::<Value>(&event.data) {
                let prev_bytes = full_response.len() + full_reasoning.len();
                let prev_tc_bytes: usize = tool_calls_map.values().map(|e| e.1.len() + e.2.len()).sum();
                if let Some(err_msg) = extract_stream_error(&json) {
                    stream_err = Some((
                        anyhow::anyhow!("Stream error from LLM endpoint: {}", err_msg),
                        !has_emitted,
                        false,
                        None,
                    ));
                    break;
                }

                parse_usage_and_timings(&json, &mut stats);
                if let Some(mv) = extract_response_model_version(&json, is_google_model) {
                    observed_model_version = Some(mv);
                }

                if let Some(choice) = json["choices"].get(0) {
                    if let Some(fr) = choice.get("finish_reason").and_then(|f| f.as_str()) {
                        saw_finish = true;
                        if fr == "length" {
                            stats.hit_length_limit = true;
                            eprintln!("\n[Notice: LLM generation reached token limit]");
                        }
                    }

                    if let Some(delta) = choice.get("delta") {
                        if let Some(reasoning) = extract_delta_reasoning(delta) {
                            if !reasoning.is_empty() {
                                has_emitted = true;
                                on_event(StreamEvent::Chunk(reasoning, true));
                                full_reasoning.push_str(reasoning);
                            }
                        }

                        if let Some(content) = delta.get("content").and_then(|c| c.as_str()) {
                            if !content.is_empty() {
                                think_parser.feed(content, |slice, is_thinking| {
                                    if !slice.is_empty() {
                                        has_emitted = true;
                                        on_event(StreamEvent::Chunk(slice, is_thinking));
                                        if is_thinking {
                                            full_reasoning.push_str(slice);
                                        } else {
                                            full_response.push_str(slice);
                                        }
                                    }
                                });
                            }
                        }

                        if delta.get("tool_calls").and_then(|v| v.as_array()).is_some_and(|a| !a.is_empty()) {
                            has_emitted = true;
                            on_event(StreamEvent::ToolStart);
                            accumulate_tool_calls(delta, &mut tool_calls_map);
                        }
                    }
                }
                let new_bytes = full_response.len() + full_reasoning.len();
                let new_tc_bytes: usize = tool_calls_map.values().map(|e| e.1.len() + e.2.len()).sum();
                if new_bytes > prev_bytes || new_tc_bytes > prev_tc_bytes {
                    let now = std::time::Instant::now();
                    if first_token_at.is_none() {
                        first_token_at = Some(now);
                    }
                    last_token_at = Some(now);
                }
            }
        }

        think_parser.flush(|slice, is_thinking| {
            if !slice.is_empty() {
                has_emitted = true;
                on_event(StreamEvent::Chunk(slice, is_thinking));
                if is_thinking {
                    full_reasoning.push_str(slice);
                } else {
                    full_response.push_str(slice);
                }
            }
        });

        if let Some(err) = stream_err {
            return Err(err);
        }

        let cancelled = cancel_flag.as_ref().map(|f| f.load(Ordering::Relaxed)).unwrap_or(false);
        if !cancelled && !saw_done && !saw_finish {
            if !has_emitted {
                return Err((
                    anyhow::anyhow!(
                        "Empty stream from '{}' terminated without completion signal",
                        redact_url(&self.config.base_url)
                    ),
                    true,
                    true,
                    None,
                ));
            }
            return Err((
                anyhow::anyhow!(
                    "Stream from '{}' terminated abruptly without completion signal",
                    redact_url(&self.config.base_url)
                ),
                false,
                false,
                None,
            ));
        }

        let tool_calls = if tool_calls_map.is_empty() {
            None
        } else {
            Some(
                tool_calls_map
                    .into_values()
                    .map(|(id, name, mut args, extra_content)| {
                        if args.trim().is_empty() {
                            args = "{}".to_string();
                        }
                        let mut call = serde_json::json!({
                            "id": id,
                            "type": "function",
                            "function": { "name": name, "arguments": args }
                        });
                        if let Some(ec) = extra_content {
                            call["extra_content"] = ec;
                        }
                        call
                    })
                    .collect(),
            )
        };

        stats.decode_secs = match (first_token_at, last_token_at) {
            (Some(f), Some(l)) if l > f => Some(l.duration_since(f).as_secs_f64()),
            _ => first_token_at.map(|f| f.elapsed().as_secs_f64()),
        };
        let opt_reasoning = if !full_reasoning.is_empty() { Some(full_reasoning) } else { None };
        if let Ok(mut g) = self.last_model.lock() {
            *g = format_telemetry_model(model, observed_model_version.as_deref());
        }
        Ok((full_response, opt_reasoning, tool_calls, stats))
    }

    /// Single unified streaming engine for both interactive chat and ACP bridge.
    async fn execute_stream<F>(
        &self,
        messages: &[ChatMessage],
        tools: Option<Value>,
        cancel_flag: Option<Arc<AtomicBool>>,
        reasoning_override: Option<Option<ReasoningSetting>>,
        mut on_event: F,
    ) -> Result<(String, Option<String>, Option<Vec<Value>>, UsageStats)>
    where
        F: FnMut(StreamEvent<'_>) + Send,
    {
        let candidates: Vec<&str> = std::iter::once(self.config.model.as_str())
            .chain(self.config.fallback_models.iter().map(String::as_str))
            .collect();

        if let Ok(mut g) = self.last_fallback_model.lock() {
            *g = None;
        }
        let mut last_err = anyhow::anyhow!("No model configured");
        let mut attempts: Vec<String> = Vec::new();
        for (idx, model) in candidates.iter().enumerate() {
            if cancel_flag.as_ref().is_some_and(|f| f.load(Ordering::Relaxed)) {
                return Err(format_attempts_error(&attempts, last_err));
            }
            if idx > 0 {
                on_event(StreamEvent::Fallback(model));
            }
            let has_fallback = idx + 1 < candidates.len();
            let max_attempts = if has_fallback { 1 } else { 3 };
            let mut model_err: Option<String> = None;

            for attempt in 0..max_attempts {
                if cancel_flag.as_ref().is_some_and(|f| f.load(Ordering::Relaxed)) {
                    if let Some(reason) = model_err.take() {
                        attempts.push(format!("{} ({})", model, reason));
                    }
                    return Err(format_attempts_error(&attempts, last_err));
                }
                match self
                    .try_stream_once(
                        model,
                        has_fallback,
                        messages,
                        tools.clone(),
                        cancel_flag.clone(),
                        reasoning_override.clone(),
                        &mut on_event,
                    )
                    .await
                {
                    Ok(res) => {
                        if idx > 0 {
                            if let Ok(mut g) = self.last_fallback_model.lock() {
                                *g = Some((*model).to_string());
                            }
                        }
                        return Ok(res);
                    }
                    Err((err, retryable, can_retry_same, retry_after)) => {
                        let reason = summarize_attempt_error(&err);
                        last_err = err;
                        model_err = Some(reason);
                        if !has_fallback && can_retry_same && attempt + 1 < max_attempts {
                            let delay = retry_after.unwrap_or(1 << attempt).min(8);
                            tokio::select! {
                                biased;
                                _ = Self::wait_for_cancel(&cancel_flag) => {
                                    if let Some(r) = model_err.take() {
                                        attempts.push(format!("{} ({})", model, r));
                                    }
                                    return Err(format_attempts_error(&attempts, last_err));
                                }
                                _ = tokio::time::sleep(Duration::from_secs(delay)) => {}
                            }
                            continue;
                        }
                        if let Some(r) = model_err.take() {
                            attempts.push(format!("{} ({})", model, r));
                        }
                        if !retryable || !has_fallback {
                            return Err(format_attempts_error(&attempts, last_err));
                        }
                        break;
                    }
                }
            }
            if let Some(r) = model_err.take() {
                attempts.push(format!("{} ({})", model, r));
            }
        }
        Err(format_attempts_error(&attempts, last_err))
    }

    pub async fn stream_chat_raw_with_reasoning<F>(
        &self,
        messages: &[ChatMessage],
        tools: Option<Value>,
        cancel_flag: Option<Arc<AtomicBool>>,
        reasoning_override: Option<Option<ReasoningSetting>>,
        mut on_chunk: F,
    ) -> Result<(String, Option<String>, Option<Vec<Value>>, UsageStats)>
    where
        F: FnMut(&str, bool) + Send,
    {
        self.execute_stream(messages, tools, cancel_flag, reasoning_override, |ev| match ev {
            StreamEvent::Chunk(chunk, is_thinking) => on_chunk(chunk, is_thinking),
            StreamEvent::Fallback(model) => on_chunk(&format!("\n↳ {}\n", model), false),
            StreamEvent::ToolStart => {}
        })
        .await
    }

    pub async fn stream_chat_raw<F>(
        &self,
        messages: &[ChatMessage],
        tools: Option<Value>,
        cancel_flag: Option<Arc<AtomicBool>>,
        on_chunk: F,
    ) -> Result<(String, Option<String>, Option<Vec<Value>>, UsageStats)>
    where
        F: FnMut(&str, bool) + Send,
    {
        self.stream_chat_raw_with_reasoning(messages, tools, cancel_flag, None, on_chunk).await
    }

    pub async fn stream_chat(
        &self,
        messages: &[ChatMessage],
        tools: Option<Value>,
        renderer: &mut StreamRenderer,
        spinner: &mut InlineSpinner,
    ) -> Result<(String, Option<String>, Option<Vec<Value>>, UsageStats)> {
        let mut tool_signaled = false;
        let on_event = |ev: StreamEvent<'_>| match ev {
            StreamEvent::Chunk(chunk, is_thinking) => {
                spinner.stop();
                renderer.on_chunk(chunk, is_thinking);
            }
            StreamEvent::ToolStart => {
                if !tool_signaled {
                    renderer.close_thinking();
                    spinner.start("Drafting tool action...");
                    tool_signaled = true;
                }
            }
            StreamEvent::Fallback(model) => {
                spinner.update(&format!("Fallback: {}...", model));
            }
        };

        let res = self.execute_stream(messages, tools, None, None, on_event).await;
        renderer.close_thinking();
        spinner.stop();
        res
    }
}

fn summarize_attempt_error(err: &anyhow::Error) -> String {
    let msg = err.to_string();
    if msg.starts_with("Connection timeout") || msg.contains("timed out") {
        return "timeout".into();
    }
    if msg.starts_with("Failed to connect") {
        return "connect error".into();
    }
    if msg.starts_with("Empty stream") {
        return "empty stream".into();
    }
    for tok in msg.split(|c: char| !c.is_ascii_digit()) {
        if tok.len() == 3 {
            if let Ok(code) = tok.parse::<u16>() {
                if (400..=599).contains(&code) {
                    return code.to_string();
                }
            }
        }
    }
    let first = msg.lines().next().unwrap_or("error").trim();
    if first.chars().count() > 48 {
        format!("{}...", first.chars().take(45).collect::<String>())
    } else {
        first.to_string()
    }
}

fn format_attempts_error(attempts: &[String], last_err: anyhow::Error) -> anyhow::Error {
    if attempts.len() > 1 {
        anyhow::anyhow!("Failed after attempting: {}", attempts.join(", "))
    } else {
        last_err
    }
}

struct ThinkTagParser {
    in_thinking: bool,
    close_tag: Option<&'static str>,
    pending: String,
}

impl ThinkTagParser {
    fn new() -> Self {
        Self { in_thinking: false, close_tag: None, pending: String::new() }
    }

    fn find_earliest_open(haystack: &str) -> Option<(usize, &'static str, &'static str)> {
        const OPEN_PAIRS: &[(&str, &str)] =
            &[("<think>", "</think>"), ("<thought>", "</thought>"), ("```reasoning", "```"), ("```thinking", "```")];
        OPEN_PAIRS
            .iter()
            .filter_map(|&(open, close)| haystack.find(open).map(|pos| (pos, open, close)))
            .min_by_key(|(pos, _, _)| *pos)
    }

    fn partial_suffix_len(haystack: &str, tags: &[&str]) -> usize {
        let max_tag = tags.iter().map(|t| t.len()).max().unwrap_or(0);
        let start = haystack.len().saturating_sub(max_tag.saturating_sub(1));
        for i in start..haystack.len() {
            if !haystack.is_char_boundary(i) {
                continue;
            }
            let suffix = &haystack[i..];
            if tags.iter().any(|t| t.starts_with(suffix)) {
                return suffix.len();
            }
        }
        0
    }

    fn feed<F: FnMut(&str, bool)>(&mut self, chunk: &str, mut emit: F) {
        const OPEN_TAGS: &[&str] = &["<think>", "<thought>", "```reasoning", "```thinking"];

        self.pending.push_str(chunk);
        loop {
            if self.in_thinking {
                let close = self.close_tag.unwrap_or("</think>");
                if let Some(pos) = self.pending.find(close) {
                    if pos > 0 {
                        emit(&self.pending[..pos], true);
                    }
                    self.pending.drain(..pos + close.len());
                    self.in_thinking = false;
                    self.close_tag = None;
                } else {
                    let keep = Self::partial_suffix_len(&self.pending, &[close]);
                    let emit_len = self.pending.len() - keep;
                    if emit_len > 0 {
                        emit(&self.pending[..emit_len], true);
                        self.pending.drain(..emit_len);
                    }
                    break;
                }
            } else if let Some((pos, open, close)) = Self::find_earliest_open(&self.pending) {
                if pos > 0 {
                    emit(&self.pending[..pos], false);
                }
                self.pending.drain(..pos + open.len());
                if close == "```" {
                    if self.pending.starts_with("\r\n") {
                        self.pending.drain(..2);
                    } else if self.pending.starts_with('\n') {
                        self.pending.drain(..1);
                    }
                }
                self.in_thinking = true;
                self.close_tag = Some(close);
            } else {
                let keep = Self::partial_suffix_len(&self.pending, OPEN_TAGS);
                let emit_len = self.pending.len() - keep;
                if emit_len > 0 {
                    emit(&self.pending[..emit_len], false);
                    self.pending.drain(..emit_len);
                }
                break;
            }
        }
    }

    fn flush<F: FnMut(&str, bool)>(&mut self, mut emit: F) {
        if !self.pending.is_empty() {
            emit(&self.pending, self.in_thinking);
            self.pending.clear();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_think_tag_parser_handles_fences_and_preserves_inner_code_blocks() {
        let run = |chunks: &[&str]| {
            let mut p = ThinkTagParser::new();
            let (mut think, mut ans) = (String::new(), String::new());
            let mut push = |s: &str, is_t: bool| {
                if is_t {
                    think.push_str(s);
                } else {
                    ans.push_str(s);
                }
            };
            for c in chunks {
                p.feed(c, &mut push);
            }
            p.flush(&mut push);
            (think, ans)
        };
        let (t1, a1) = run(&["```rea", "soning\nSimple greeting\n```hi!"]);
        assert_eq!(t1, "Simple greeting\n");
        assert_eq!(a1, "hi!");

        let (t2, a2) = run(&["<think>check ```rust\nfn a(){}\n```</think>ok"]);
        assert_eq!(t2, "check ```rust\nfn a(){}\n```");
        assert_eq!(a2, "ok");

        let (t3, a3) = run(&["```rust\nfn main() {}\n```"]);
        assert_eq!(t3, "");
        assert_eq!(a3, "```rust\nfn main() {}\n```");
    }

    #[test]
    fn test_sanitize_tool_pairing_removes_orphans_and_unmatched() {
        let mut messages = vec![
            serde_json::json!({
                "role": "assistant",
                "content": null,
                "tool_calls": [{ "id": "call_1", "type": "function", "function": { "name": "t1", "arguments": "{}" } }]
            }),
            serde_json::json!({ "role": "tool", "tool_call_id": "call_unmatched", "content": "err" }),
            serde_json::json!({ "role": "user", "content": "next" }),
        ];

        sanitize_tool_pairing(&mut messages);
        assert_eq!(messages.len(), 3);
        assert_eq!(messages[0]["role"], "assistant");
        assert_eq!(messages[1]["tool_call_id"], "call_1");
        assert_eq!(messages[2]["role"], "user");
    }

    #[test]
    fn test_redact_url_scrubs_keys() {
        let clean = redact_url(
            "https://generativelanguage.googleapis.com/v1beta/openai/chat/completions?key=AIzaSySecret123&alt=json",
        );
        assert!(!clean.contains("AIzaSySecret123"));
        assert!(clean.contains("key=[REDACTED]"));
        assert!(clean.contains("alt=json"));
    }

    #[test]
    fn test_format_http_error_json_message() {
        let err_json = r#"{"error": {"message": "Invalid API key", "code": "invalid_api_key"}}"#;
        let formatted = format_http_error(reqwest::StatusCode::UNAUTHORIZED, err_json, "gemini-3.5", "https://api.com");
        assert!(formatted.contains("HTTP 401 Unauthorized"));
        assert!(formatted.contains("Invalid API key"));
    }

    #[test]
    fn test_hydrogen_cloud_reasoning_and_parallel_signatures() {
        let cfg = ProviderConfig {
            base_url: "https://generativelanguage.googleapis.com/v1beta/openai/chat/completions".into(),
            api_key: "test".into(),
            model: "gemini-4-hydrogen".into(),
            fallback_models: Vec::new(),
            max_tokens: 65536,
        };
        let client = LlmClient::new(cfg);
        client.set_reasoning(Some(ReasoningSetting::Tier("xhigh".into())));

        let mut assistant = ChatMessage::assistant("");
        assistant.tool_calls = Some(serde_json::json!([
            {
                "id": "call_1",
                "type": "function",
                "function": { "name": "read_file", "arguments": "{\"path\":\"a.rs\"}" },
                "extra_content": { "google": { "thought_signature": "sig_abc" } }
            },
            {
                "id": "call_2",
                "type": "function",
                "function": { "name": "read_file", "arguments": "{\"path\":\"b.rs\"}" }
            }
        ]));
        let msgs = vec![
            ChatMessage::user("check both"),
            assistant,
            ChatMessage::tool_response("call_1".into(), "a".into()),
            ChatMessage::tool_response("call_2".into(), "b".into()),
        ];

        let body = client.build_request_body(&msgs, None);
        assert_eq!(body["reasoning_effort"], "xhigh");
        assert!(body.get("reasoning_budget").is_none());
        let tcs = body["messages"][1]["tool_calls"].as_array().unwrap();
        assert_eq!(tcs[0]["extra_content"]["google"]["thought_signature"], "sig_abc");
        assert!(tcs[1].get("extra_content").is_none());

        client.set_reasoning(Some(ReasoningSetting::Tier("none".into())));
        let body_clamped = client.build_request_body(&[ChatMessage::user("hi")], None);
        assert_eq!(body_clamped["reasoning_effort"], "low");
    }

    #[test]
    fn test_think_tag_parser_handles_split_sse_chunks_and_leading_text() {
        let mut parser = ThinkTagParser::new();
        let mut thinking = String::new();
        let mut answer = String::new();
        let mut collect = |s: &str, is_t: bool| {
            if is_t {
                thinking.push_str(s);
            } else {
                answer.push_str(s);
            }
        };

        for part in ["Hi <th", "ink>step 1", "</thi", "nk>Done! a < b"] {
            parser.feed(part, &mut collect);
        }
        parser.flush(&mut collect);

        assert_eq!(thinking, "step 1");
        assert_eq!(answer, "Hi Done! a < b");
    }

    #[test]
    fn test_retryable_status_and_fallback_body_model() {
        assert!(LlmClient::is_retryable_status(reqwest::StatusCode::TOO_MANY_REQUESTS));
        assert!(LlmClient::is_retryable_status(reqwest::StatusCode::SERVICE_UNAVAILABLE));
        assert!(!LlmClient::is_retryable_status(reqwest::StatusCode::BAD_REQUEST));
        assert!(!LlmClient::is_retryable_status(reqwest::StatusCode::UNAUTHORIZED));

        let cfg = ProviderConfig {
            base_url: "https://api.tokenlab.amd.com/v1/chat/completions".into(),
            api_key: "test".into(),
            model: "DeepSeek-V4.1-Flash".into(),
            fallback_models: vec!["Qwen3.8-27B".into()],
            max_tokens: 65536,
        };
        let client = LlmClient::new(cfg);
        let body = client.build_request_body_with_reasoning("Qwen3.8-27B", &[ChatMessage::user("hi")], None, None);
        assert_eq!(body["model"], "Qwen3.8-27B");
    }

    #[test]
    fn test_parse_retry_after_clamps_and_transient_status() {
        let mut h = reqwest::header::HeaderMap::new();
        h.insert(reqwest::header::RETRY_AFTER, "30".parse().unwrap());
        assert_eq!(LlmClient::parse_retry_after_secs(&h), Some(8));
        assert!(LlmClient::is_transient_same_model_status(reqwest::StatusCode::TOO_MANY_REQUESTS));
        assert!(!LlmClient::is_transient_same_model_status(reqwest::StatusCode::NOT_FOUND));
    }

    #[test]
    fn test_extract_delta_reasoning_handles_openrouter_and_local_fields() {
        assert_eq!(extract_delta_reasoning(&serde_json::json!({"reasoning_content": "a"})), Some("a"));
        assert_eq!(extract_delta_reasoning(&serde_json::json!({"thinking": "b"})), Some("b"));
        assert_eq!(extract_delta_reasoning(&serde_json::json!({"reasoning": "c"})), Some("c"));
        assert_eq!(extract_delta_reasoning(&serde_json::json!({"reasoning": {"encrypted": "x"}})), None);
        assert_eq!(extract_delta_reasoning(&serde_json::json!({"reasoning": null})), None);
    }

    #[test]
    fn test_openrouter_uses_reasoning_max_tokens_without_reasoning_effort() {
        let cfg = ProviderConfig {
            base_url: "https://openrouter.ai/api/v1/chat/completions".into(),
            api_key: "test".into(),
            model: "nvidia/nemotron-3.5-lightning:free".into(),
            fallback_models: Vec::new(),
            max_tokens: 8192,
        };
        let client = LlmClient::new(cfg);
        client.set_reasoning(Some(ReasoningSetting::Tokens(250)));
        let b1 = client.build_request_body(&[ChatMessage::user("hi")], None);
        assert_eq!(b1["reasoning"]["max_tokens"], 250);
        assert!(b1.get("reasoning_effort").is_none());

        client.set_reasoning(Some(ReasoningSetting::Tier("medium".into())));
        let b2 = client.build_request_body(&[ChatMessage::user("hi")], None);
        assert_eq!(b2["reasoning"]["effort"], "medium");
        assert!(b2.get("reasoning_effort").is_none());
    }

    #[test]
    fn test_accumulate_tool_calls_ignores_empty_id_and_name_deltas() {
        let mut map = BTreeMap::new();
        accumulate_tool_calls(
            &serde_json::json!({"tool_calls": [{"index": 0, "id": "call_1", "function": {"name": "read_file", "arguments": r#"{"path":"#}}]}),
            &mut map,
        );
        accumulate_tool_calls(
            &serde_json::json!({"tool_calls": [{"index": 0, "id": "", "function": {"name": "", "arguments": r#""a.rs"}"#}}]}),
            &mut map,
        );
        let entry = map.get(&0).unwrap();
        assert_eq!(entry.0, "call_1");
        assert_eq!(entry.1, "read_file");
        assert_eq!(entry.2, r#"{"path":"a.rs"}"#);
    }

    #[test]
    fn test_accumulate_tool_calls_gemini_missing_index() {
        let mut map = BTreeMap::new();
        accumulate_tool_calls(
            &serde_json::json!({
                "tool_calls": [{
                    "id": "call_read",
                    "function": { "name": "read_file", "arguments": r#"{"path":"math_demo.py"}"# }
                }]
            }),
            &mut map,
        );
        accumulate_tool_calls(
            &serde_json::json!({
                "tool_calls": [{
                    "id": "call_bash",
                    "function": { "name": "run_command", "arguments": r#"{"command":"python3 math_demo.py"}"# }
                }]
            }),
            &mut map,
        );
        assert_eq!(map.len(), 2);
        assert_eq!(map.get(&0).unwrap().1, "read_file");
        assert_eq!(map.get(&1).unwrap().1, "run_command");
    }

    #[test]
    fn test_parse_usage_and_timings_captures_total_and_predicted_tps() {
        let mut stats = UsageStats::default();
        let payload = serde_json::json!({
            "usage": { "prompt_tokens": 500, "completion_tokens": 20, "total_tokens": 720 },
            "timings": { "cache_n": 100, "predicted_per_second": 94.5 }
        });
        parse_usage_and_timings(&payload, &mut stats);
        assert_eq!(stats.prompt_tokens, 500);
        assert_eq!(stats.completion_tokens, 20);
        assert_eq!(stats.total_tokens, 720);
        assert_eq!(stats.cached_tokens, 100);
        assert_eq!(stats.predicted_tps, Some(94.5));
    }

    #[test]
    fn test_strips_prior_turn_reasoning_keeps_active_turn_reasoning() {
        let cfg = ProviderConfig {
            base_url: "http://127.0.0.1:8080/v1/chat/completions".into(),
            api_key: "not-needed".into(),
            model: "LFM3-1.7B".into(),
            fallback_models: Vec::new(),
            max_tokens: 8192,
        };
        let client = LlmClient::new(cfg);
        let mut active_asst = ChatMessage::assistant_with_reasoning("", Some("active thought".into()));
        active_asst.tool_calls = Some(serde_json::json!([
            { "id": "c1", "type": "function", "function": { "name": "read_file", "arguments": "{}" } }
        ]));
        let msgs = vec![
            ChatMessage::system("sys"),
            ChatMessage::user("q1"),
            ChatMessage::assistant_with_reasoning("a1", Some("old thought".into())),
            ChatMessage::user("q2"),
            active_asst,
            ChatMessage::tool_response("c1".into(), "ok".into()),
        ];
        let body = client.build_request_body(&msgs, None);
        assert!(body["messages"][2].get("reasoning_content").is_none());
        assert_eq!(body["messages"][4]["reasoning_content"], "active thought");
    }

    #[test]
    fn test_format_http_error_strips_html_pages() {
        let cf_html = "<!DOCTYPE html><html><head><title>502 Bad Gateway</title><style>body{color:red}</style></head><body><h1>502</h1></body></html>";
        let out = format_http_error(reqwest::StatusCode::BAD_GATEWAY, cf_html, "m", "https://api.example.com");
        assert!(out.contains("502 Bad Gateway"));
        assert!(!out.contains("<!DOCTYPE") && !out.contains("color:red"));

        let no_title = "<html><body><p>Upstream</p> <p>Overloaded</p></body></html>";
        let out2 =
            format_http_error(reqwest::StatusCode::SERVICE_UNAVAILABLE, no_title, "m", "https://api.example.com");
        assert!(out2.contains("Upstream Overloaded"));
        assert!(!out2.contains("<p>"));
    }

    #[test]
    fn test_prepare_request_sets_sse_anti_buffering_headers() {
        let cfg = ProviderConfig {
            base_url: "https://api.example.com/v1/chat/completions".into(),
            api_key: "sk-test".into(),
            model: "test-model".into(),
            fallback_models: Vec::new(),
            max_tokens: 8192,
        };
        let client = LlmClient::new(cfg);
        let built = client.prepare_request(&serde_json::json!({})).build().unwrap();
        assert_eq!(built.headers().get("accept").unwrap(), "text/event-stream, application/json");
        assert_eq!(built.headers().get("cache-control").unwrap(), "no-cache");
    }

    #[test]
    fn test_derive_props_urls_handles_router_and_single_model() {
        assert_eq!(
            derive_props_urls("http://127.0.0.1:8080/v1/chat/completions", "Inkling-2.gguf"),
            vec!["http://127.0.0.1:8080/props?model=Inkling-2.gguf", "http://127.0.0.1:8080/props"]
        );
        assert_eq!(
            derive_props_urls("http://127.0.0.1:8080/v1/chat/completions", "local-model"),
            vec!["http://127.0.0.1:8080/props"]
        );
    }

    #[test]
    fn test_parse_reasoning_effort_levels_respects_caps_flag() {
        let off = serde_json::json!({
            "chat_template_caps": { "supports_reasoning_effort": false, "reasoning_effort_levels": ["low"] }
        });
        assert!(parse_reasoning_effort_levels(&off).is_empty());

        let on = serde_json::json!({
            "chat_template_caps": { "supports_reasoning_effort": true, "reasoning_effort_levels": ["low", "Medium", "xhigh"] }
        });
        assert_eq!(parse_reasoning_effort_levels(&on), vec!["low", "medium", "xhigh"]);
    }

    #[test]
    fn test_resolve_local_reasoning_effort_snapping_across_models() {
        let inkling: Vec<String> =
            ["none", "minimal", "low", "medium", "high", "xhigh", "max"].into_iter().map(String::from).collect();
        assert_eq!(resolve_local_reasoning_effort(&ReasoningSetting::Tokens(0), &inkling).as_deref(), Some("none"));
        assert_eq!(resolve_local_reasoning_effort(&ReasoningSetting::Tokens(200), &inkling).as_deref(), Some("low"));
        assert_eq!(
            resolve_local_reasoning_effort(&ReasoningSetting::Tier("high".into()), &inkling).as_deref(),
            Some("high")
        );

        let qwen38: Vec<String> = ["low", "medium", "xhigh"].into_iter().map(String::from).collect();
        assert_eq!(resolve_local_reasoning_effort(&ReasoningSetting::Tokens(0), &qwen38), None);
        assert_eq!(
            resolve_local_reasoning_effort(&ReasoningSetting::Tier("minimal".into()), &qwen38).as_deref(),
            Some("low")
        );
        assert_eq!(
            resolve_local_reasoning_effort(&ReasoningSetting::Tier("high".into()), &qwen38).as_deref(),
            Some("xhigh")
        );
        assert_eq!(resolve_local_reasoning_effort(&ReasoningSetting::Tokens(500), &qwen38).as_deref(), Some("medium"));

        let hi_only: Vec<String> = ["high", "max"].into_iter().map(String::from).collect();
        assert_eq!(resolve_local_reasoning_effort(&ReasoningSetting::Tokens(0), &hi_only), None);
        assert_eq!(resolve_local_reasoning_effort(&ReasoningSetting::Tokens(250), &hi_only).as_deref(), Some("high"));
        assert_eq!(
            resolve_local_reasoning_effort(&ReasoningSetting::Tier("xhigh".into()), &hi_only).as_deref(),
            Some("max")
        );

        assert_eq!(resolve_local_reasoning_effort(&ReasoningSetting::Tokens(500), &[]), None);
    }

    #[test]
    fn test_local_request_body_injects_chat_template_kwargs_safely() {
        let cfg = ProviderConfig {
            base_url: "http://127.0.0.1:8080/v1/chat/completions".into(),
            api_key: "not-needed".into(),
            model: "Inkling-2-Mini".into(),
            fallback_models: Vec::new(),
            max_tokens: 16384,
        };
        let client = LlmClient::new(cfg);
        let msgs = vec![ChatMessage::user("hi")];
        let qwen38: Vec<String> = ["low", "medium", "xhigh"].into_iter().map(String::from).collect();
        let inkling: Vec<String> =
            ["none", "minimal", "low", "medium", "high", "xhigh", "max"].into_iter().map(String::from).collect();

        // Off on Qwen3.8 -> enable_thinking: false without unsupported "none"
        let b_q0 = client.build_request_body_with_caps(
            "Qwen3.8",
            &msgs,
            None,
            Some(Some(ReasoningSetting::Tokens(0))),
            &qwen38,
        );
        assert_eq!(b_q0["reasoning_budget"], 0);
        assert_eq!(b_q0["chat_template_kwargs"]["enable_thinking"], false);
        assert!(b_q0["chat_template_kwargs"].get("reasoning_effort").is_none());

        // Off on Inkling -> enable_thinking: false AND reasoning_effort: "none"
        let b_i0 = client.build_request_body_with_caps(
            "Inkling-2",
            &msgs,
            None,
            Some(Some(ReasoningSetting::Tokens(0))),
            &inkling,
        );
        assert_eq!(b_i0["chat_template_kwargs"]["enable_thinking"], false);
        assert_eq!(b_i0["chat_template_kwargs"]["reasoning_effort"], "none");

        // Positive budget on Inkling -> snapped reasoning_effort inside chat_template_kwargs
        let b_i200 = client.build_request_body_with_caps(
            "Inkling-2",
            &msgs,
            None,
            Some(Some(ReasoningSetting::Tokens(200))),
            &inkling,
        );
        assert_eq!(b_i200["reasoning_budget_tokens"], 200);
        assert_eq!(b_i200["chat_template_kwargs"]["reasoning_effort"], "low");
        assert!(b_i200["chat_template_kwargs"].get("enable_thinking").is_none());

        // Empty caps (e.g. ling-tiny) -> no reasoning_effort injected
        let b_empty = client.build_request_body_with_caps(
            "Ling-3.0-tiny",
            &msgs,
            None,
            Some(Some(ReasoningSetting::Tokens(350))),
            &[],
        );
        assert_eq!(b_empty["reasoning_budget"], 350);
        assert!(b_empty.get("chat_template_kwargs").is_none());
    }

    #[tokio::test]
    async fn test_ensure_local_effort_levels_skips_503_cache_and_caches_200_404() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let responses = [
                ("503 Service Unavailable", r#"{"error":"loading"}"#),
                (
                    "200 OK",
                    r#"{"chat_template_caps":{"supports_reasoning_effort":true,"reasoning_effort_levels":["low","medium"]}}"#,
                ),
            ];
            for (status, body) in responses {
                if let Ok((mut sock, _)) = listener.accept().await {
                    let mut buf = [0u8; 1024];
                    let _ = sock.read(&mut buf).await;
                    let hdr = format!(
                        "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = sock.write_all(hdr.as_bytes()).await;
                    let _ = sock.shutdown().await;
                }
            }
        });

        let cfg = ProviderConfig {
            base_url: format!("http://{addr}/v1/chat/completions"),
            api_key: "not-needed".into(),
            model: "Inkling-2".into(),
            fallback_models: Vec::new(),
            max_tokens: 8192,
        };
        let client = LlmClient::new(cfg);

        // 503 must NOT populate props_cache
        client.ensure_local_effort_levels("Inkling-2").await;
        assert!(client.props_cache.lock().unwrap().is_none());

        // Subsequent 200 populates props_cache
        client.ensure_local_effort_levels("Inkling-2").await;
        assert_eq!(client.cached_effort_levels("Inkling-2"), vec!["low", "medium"]);

        // 404 (e.g. non-llama.cpp server) caches empty [] so it won't re-probe every turn
        let l404 = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let a404 = l404.local_addr().unwrap();
        tokio::spawn(async move {
            for _ in 0..2 {
                if let Ok((mut sock, _)) = l404.accept().await {
                    let mut buf = [0u8; 1024];
                    let _ = sock.read(&mut buf).await;
                    let _ = sock
                        .write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                        .await;
                    let _ = sock.shutdown().await;
                }
            }
        });
        let c404 = LlmClient::new(ProviderConfig {
            base_url: format!("http://{a404}/v1/chat/completions"),
            api_key: "not-needed".into(),
            model: "ollama-model".into(),
            fallback_models: Vec::new(),
            max_tokens: 8192,
        });
        c404.ensure_local_effort_levels("ollama-model").await;
        let cached = c404.props_cache.lock().unwrap().clone().unwrap();
        assert!(cached.2.is_empty());
    }

    #[test]
    fn test_rolling_alias_model_version_formatting() {
        let j1 = serde_json::json!({"modelVersion": "models/gemini-3.8-flash-001"});
        assert_eq!(extract_response_model_version(&j1, true).as_deref(), Some("gemini-3.8-flash-001"));
        assert_eq!(format_telemetry_model("gemini-3.8-flash", Some("gemini-3.8-flash-001")), "gemini-3.8-flash-001");
        assert_eq!(
            format_telemetry_model("gemini-4-carbon", Some("gemini-4-flash-lite")),
            "gemini-4-carbon (gemini-4-flash-lite)"
        );
        let j2 = serde_json::json!({"model": "gemini-3.8-flash-preview"});
        assert_eq!(extract_response_model_version(&j2, true).as_deref(), Some("gemini-3.8-flash-preview"));
        assert_eq!(extract_response_model_version(&serde_json::json!({"model": "gpt-3.5-turbo"}), false), None);
    }

    #[test]
    fn test_sanitize_tool_pairing_strict_schemas_and_wire_reasoning() {
        let mut msgs = vec![
            serde_json::json!({"role": "system", "content": null}),
            serde_json::json!({"role": "assistant", "content": ""}),
            serde_json::json!({
                "role": "assistant",
                "content": null,
                "tool_calls": [
                    {"id": "", "function": {"name": "read_file", "arguments": ""}},
                    {"id": "call_0_0", "function": {"name": "list_dir", "arguments": "{\"path\":\".\"}"}}
                ]
            }),
            serde_json::json!({"role": "tool", "tool_call_id": "call_0_0", "content": "ok"}),
            serde_json::json!({"role": "tool", "tool_call_id": "call_0_0", "content": "dup"}),
        ];
        sanitize_tool_pairing(&mut msgs);
        assert_eq!(msgs[0]["content"], "");
        assert_eq!(msgs[1]["role"], "assistant");
        let tcs = msgs[1]["tool_calls"].as_array().unwrap();
        assert_ne!(tcs[0]["id"], tcs[1]["id"]);
        assert_eq!(tcs[0]["type"], "function");
        assert_eq!(tcs[0]["function"]["arguments"], "{}");
        assert_eq!(msgs.iter().filter(|m| m["role"] == "tool").count(), 2);

        let cfg = ProviderConfig {
            base_url: "http://127.0.0.1:8080/v1/chat/completions".into(),
            api_key: "not-needed".into(),
            model: "Qwen3.8".into(),
            fallback_models: Vec::new(),
            max_tokens: 8192,
        };
        let client = LlmClient::new(cfg);
        let chat = vec![
            ChatMessage::user("hi"),
            ChatMessage::assistant_with_reasoning("done", Some("completed thought".into())),
        ];
        let body = client.build_request_body(&chat, None);
        assert!(body["messages"][1].get("reasoning_content").is_none());
    }

    #[tokio::test]
    async fn test_stream_records_gemini_model_version_in_last_model() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            if let Ok((mut sock, _)) = listener.accept().await {
                let mut buf = [0u8; 2048];
                let _ = sock.read(&mut buf).await;
                let sse = concat!(
                    "data: {\"choices\":[{\"delta\":{\"content\":\"hi\"}}],\"modelVersion\":\"gemini-3.8-flash-202612\"}\n\n",
                    "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n",
                    "data: [DONE]\n\n"
                );
                let hdr = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    sse.len(),
                    sse
                );
                let _ = sock.write_all(hdr.as_bytes()).await;
                let _ = sock.shutdown().await;
            }
        });

        let client = LlmClient::new(ProviderConfig {
            base_url: format!("http://{addr}/v1beta/openai/chat/completions"),
            api_key: "test".into(),
            model: "gemini-3.8-flash".into(),
            fallback_models: Vec::new(),
            max_tokens: 8192,
        });
        let (ans, _, _, _) = client.stream_chat_raw(&[ChatMessage::user("ping")], None, None, |_, _| {}).await.unwrap();
        assert_eq!(ans, "hi");
        assert_eq!(client.last_model(), "gemini-3.8-flash-202612");
        assert_eq!(client.last_fallback_model(), None);
    }

    #[tokio::test]
    async fn test_cancel_aborts_before_headers() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        std::thread::spawn(move || {
            if let Ok((sock, _)) = listener.accept() {
                std::thread::sleep(Duration::from_secs(2));
                drop(sock);
            }
        });
        let client = LlmClient::new(ProviderConfig {
            base_url: format!("http://{}/v1/chat/completions", addr),
            api_key: String::new(),
            model: "test-model".into(),
            fallback_models: Vec::new(),
            max_tokens: 4096,
        });
        let flag = Arc::new(AtomicBool::new(false));
        let flag_c = Arc::clone(&flag);
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(50)).await;
            flag_c.store(true, Ordering::SeqCst);
        });
        let t0 = std::time::Instant::now();
        let res =
            client.stream_chat_raw_with_reasoning(&[ChatMessage::user("hi")], None, Some(flag), None, |_, _| {}).await;
        assert!(res.is_err());
        assert!(t0.elapsed() < Duration::from_secs(2));
    }

    #[tokio::test]
    async fn test_fallback_emits_marker_and_succeeds() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let body503 = r#"{"error":"overloaded"}"#;
            let resp503 = format!(
                "HTTP/1.1 503 Service Unavailable\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body503.len(),
                body503
            );
            let sse_ok = concat!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n",
                "data: {\"choices\":[{\"delta\":{\"content\":\"ok\"},\"finish_reason\":\"stop\"}]}\n\n",
                "data: [DONE]\n\n"
            );
            for payload in [resp503.as_bytes(), sse_ok.as_bytes()] {
                if let Ok((mut sock, _)) = listener.accept().await {
                    let mut buf = [0u8; 4096];
                    let _ = sock.read(&mut buf).await;
                    let _ = sock.write_all(payload).await;
                    let _ = sock.shutdown().await;
                }
            }
        });

        let client = LlmClient::new(ProviderConfig {
            base_url: format!("http://{}/v1/chat/completions", addr),
            api_key: "test".into(),
            model: "gemini-3.5-flash-lite".into(),
            fallback_models: vec!["gemini-3.8-flash".into()],
            max_tokens: 4096,
        });
        let mut streamed = String::new();
        let (reply, _, _, _) = client
            .stream_chat_raw_with_reasoning(&[ChatMessage::user("hi")], None, None, None, |chunk, is_t| {
                if !is_t {
                    streamed.push_str(chunk);
                }
            })
            .await
            .unwrap();
        assert_eq!(reply, "ok");
        assert_eq!(streamed, "\n↳ gemini-3.8-flash\nok");
        assert_eq!(client.last_model(), "gemini-3.8-flash");
        assert_eq!(client.last_fallback_model().as_deref(), Some("gemini-3.8-flash"));
    }

    #[tokio::test]
    async fn test_fallback_all_candidates_fail_reports_attempts() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let responses =
                [("503 Service Unavailable", r#"{"error":"overloaded"}"#), ("404 Not Found", r#"{"error":"missing"}"#)];
            for (status, body) in responses {
                if let Ok((mut sock, _)) = listener.accept().await {
                    let mut buf = [0u8; 4096];
                    let _ = sock.read(&mut buf).await;
                    let resp = format!(
                        "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = sock.write_all(resp.as_bytes()).await;
                    let _ = sock.shutdown().await;
                }
            }
        });

        let client = LlmClient::new(ProviderConfig {
            base_url: format!("http://{}/v1/chat/completions", addr),
            api_key: "test".into(),
            model: "gemini-3.5-flash-lite".into(),
            fallback_models: vec!["gemini-3.8-flash".into()],
            max_tokens: 4096,
        });
        let err = client
            .stream_chat_raw_with_reasoning(&[ChatMessage::user("hi")], None, None, None, |_, _| {})
            .await
            .unwrap_err();
        assert_eq!(err.to_string(), "Failed after attempting: gemini-3.5-flash-lite (503), gemini-3.8-flash (404)");
        assert_eq!(summarize_attempt_error(&anyhow::anyhow!("Connection timeout waiting for response")), "timeout");
    }
}
