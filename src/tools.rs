// Zero-allocation character-safe string slicing for UTF-8 boundaries
fn char_slice_head(s: &str, max_chars: usize) -> &str {
    match s.char_indices().nth(max_chars) {
        Some((idx, _)) => &s[..idx],
        None => s,
    }
}

fn char_slice_tail(s: &str, max_chars: usize) -> &str {
    let total = s.chars().count();
    if total <= max_chars {
        return s;
    }
    let skip = total.saturating_sub(max_chars);
    match s.char_indices().nth(skip) {
        Some((idx, _)) => &s[idx..],
        None => s,
    }
}

use crate::adapter::heal_json_args;
use crate::config::{get_context_ceilings, ToolTier};
use crate::security::SecurityBoundary;
use serde_json::{json, Value};
use std::fs;
use std::io::Read;
use std::path::Path;
use std::time::Duration;
use tokio::time::timeout;

extern "C" {
    fn kill(pid: i32, sig: i32) -> i32;
}
const SIGTERM: i32 = 15;
const SIGKILL: i32 = 9;

static SUBAGENT_DEPTH: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
static READ_SEMAPHORE: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(8);

async fn run_bounded_read<F>(timeout_secs: u64, op_name: &str, f: F) -> Result<String, String>
where
    F: FnOnce() -> Result<String, String> + Send + 'static,
{
    let _permit = READ_SEMAPHORE.acquire().await.map_err(|_| format!("{op_name} concurrency guard closed"))?;
    match timeout(Duration::from_secs(timeout_secs), tokio::task::spawn_blocking(f)).await {
        Ok(Ok(res)) => res,
        Ok(Err(e)) => Err(format!("{op_name} task failed: {e}")),
        Err(_) => Err(format!("{op_name} timed out after {timeout_secs}s.")),
    }
}

fn is_env_path(p: &Path) -> bool {
    p.file_name().and_then(|n| n.to_str()).is_some_and(|n| n == ".env" || n.starts_with(".env."))
}

pub fn is_env_tool_blocked(fn_name: &str, args: &Value, boundary: &SecurityBoundary) -> bool {
    let env_file = crate::config::get_env_path();
    if fn_name == "run_command" {
        let low = args.get("command").and_then(|v| v.as_str()).unwrap_or("").to_ascii_lowercase();
        if low.contains(".env") {
            return true;
        }
        let env_str = env_file.to_string_lossy().to_ascii_lowercase();
        return !env_str.is_empty() && low.contains(&env_str);
    }
    if let Some(p_str) = args.get("path").and_then(|v| v.as_str()) {
        let resolved = boundary.resolve_path(p_str);
        if is_env_path(&resolved) || resolved.components().any(|c| c.as_os_str() == ".env") {
            return true;
        }
        if let Ok(cr) = resolved.canonicalize() {
            if is_env_path(&cr) || env_file.canonicalize().is_ok_and(|ce| ce == cr) {
                return true;
            }
        }
    }
    false
}

#[inline]
pub fn is_read_only_tool(name: &str) -> bool {
    matches!(name, "read_file" | "list_dir" | "search_code")
}

pub fn get_tools_schema(tier: &ToolTier, delegate: bool) -> Value {
    get_base_tools_schema(tier, delegate)
}

fn matches_mcp_allowlist(full_name: &str, mcp_servers: &[String], allowlist: &[String]) -> bool {
    if allowlist.is_empty() || allowlist.iter().any(|w| w == full_name) {
        return true;
    }
    mcp_servers.iter().any(|srv| {
        full_name.strip_prefix(&format!("mcp_{}_", srv)).is_some_and(|short| allowlist.iter().any(|w| w == short))
    })
}

fn compact_mcp_schema(schema: &mut Value) {
    if let Some(fn_obj) = schema.get_mut("function").and_then(|v| v.as_object_mut()) {
        if let Some(desc) = fn_obj.get("description").and_then(|v| v.as_str()) {
            let line = desc.lines().next().unwrap_or(desc).trim();
            let sent = line.split(". ").next().unwrap_or(line);
            let clamped: String = sent.chars().take(120).collect();
            fn_obj.insert("description".to_string(), Value::String(clamped));
        }
        if let Some(params) = fn_obj.get_mut("parameters").and_then(|v| v.as_object_mut()) {
            params.remove("$schema");
            params.remove("additionalProperties");
            params.remove("title");
        }
    }
}

pub async fn get_tools_schema_with_mcp(
    tier: &ToolTier,
    delegate: bool,
    mcp_servers: &[String],
    mcp_tools: &[String],
) -> Value {
    let mut base_schema = get_base_tools_schema(tier, delegate);
    if !mcp_servers.is_empty() {
        let should_compact = !mcp_tools.is_empty() || crate::config::get_max_tokens() <= 16_384;
        if let Some(arr) = base_schema.as_array_mut() {
            for server in mcp_servers {
                match crate::mcp::get_server_tools_schema(server).await {
                    Ok(schemas) => {
                        for mut s in schemas {
                            let name = s["function"]["name"].as_str().unwrap_or("");
                            if matches_mcp_allowlist(name, mcp_servers, mcp_tools) {
                                if should_compact {
                                    compact_mcp_schema(&mut s);
                                }
                                arr.push(s);
                            }
                        }
                    }
                    Err(e) => {
                        eprintln!("  \x1b[1;33m▲ [mcp warning]\x1b[0m Could not connect to '{}': {}", server, e);
                    }
                }
            }
        }
    }
    base_schema
}

fn get_base_tools_schema(tier: &ToolTier, delegate: bool) -> Value {
    match tier {
        ToolTier::PureBash => json!([
            {
                "type": "function",
                "function": {
                    "name": "run_command",
                    "description": "Execute a shell command inside the workspace directory.",
                    "parameters": {
                        "type": "object",
                        "properties": {
                            "command": { "type": "string", "description": "Shell command to run." }
                        },
                        "required": ["command"]
                    }
                }
            }
        ]),
        ToolTier::Core4 | ToolTier::Smol => {
            let mut tools_vec = vec![
                json!({
                    "type": "function",
                    "function": {
                        "name": "read_file",
                        "description": "Read a text file from the project. Optionally specify line_start (negative reads last N lines) and line_end.",
                        "parameters": {
                            "type": "object",
                            "properties": {
                                "path": { "type": "string", "description": "Relative path to file." },
                                "line_start": { "type": "integer", "description": "Starting line (1-indexed, or negative like -40 for last N lines)." },
                                "line_end": { "type": "integer", "description": "Ending line number (inclusive)." }
                            },
                            "required": ["path"]
                        }
                    }
                }),
                json!({
                    "type": "function",
                    "function": {
                        "name": "edit_file",
                        "description": "Surgically replace exact text (old_str) with new_str in an existing file. Confirms disk write without needing read_file.",
                        "parameters": {
                            "type": "object",
                            "properties": {
                                "path": { "type": "string", "description": "Relative path to file." },
                                "old_str": { "type": "string", "description": "Exact text to find and replace." },
                                "new_str": { "type": "string", "description": "New replacement text." }
                            },
                            "required": ["path", "old_str", "new_str"]
                        }
                    }
                }),
                json!({
                    "type": "function",
                    "function": {
                        "name": "write_file",
                        "description": "Create a new file or overwrite an existing file. Confirms disk write without needing read_file.",
                        "parameters": {
                            "type": "object",
                            "properties": {
                                "path": { "type": "string", "description": "Relative path to file." },
                                "content": { "type": "string", "description": "Full file content." },
                                "overwrite": { "type": "boolean", "description": "Set true to confirm overwriting existing file." }
                            },
                            "required": ["path", "content"]
                        }
                    }
                }),
            ];

            if matches!(tier, ToolTier::Smol) {
                tools_vec.push(json!({
                    "type": "function",
                    "function": {
                        "name": "list_dir",
                        "description": "List directory contents in the workspace.",
                        "parameters": {
                            "type": "object",
                            "properties": {
                                "path": { "type": "string", "description": "Relative directory path. Defaults to '.' (root)." }
                            }
                        }
                    }
                }));
                tools_vec.push(json!({
                    "type": "function",
                    "function": {
                        "name": "search_code",
                        "description": "Search for text or regex pattern across workspace files.",
                        "parameters": {
                            "type": "object",
                            "properties": {
                                "pattern": { "type": "string", "description": "Text or regex pattern to search for." },
                                "path": { "type": "string", "description": "Relative directory path to search within." }
                            },
                            "required": ["pattern"]
                        }
                    }
                }));
            }

            tools_vec.push(json!({
                "type": "function",
                "function": {
                    "name": "run_command",
                    "description": "Run a shell command inside the workspace directory (auto-killed after 30s timeout).",
                    "parameters": {
                        "type": "object",
                        "properties": {
                            "command": { "type": "string", "description": "Command to execute." }
                        },
                        "required": ["command"]
                    }
                }
            }));

            if delegate {
                tools_vec.push(json!({
                    "type": "function",
                    "function": {
                        "name": "delegate_task",
                        "description": "Delegate an isolated sub-task or code research query to a temporary sub-agent. Returns only a concise summary report to keep context clean.",
                        "parameters": {
                            "type": "object",
                            "properties": {
                                "goal": { "type": "string", "description": "Specific isolated sub-task or code research objective." }
                            },
                            "required": ["goal"]
                        }
                    }
                }));
            }

            Value::Array(tools_vec)
        }
    }
}

struct SubagentDepthGuard;

impl SubagentDepthGuard {
    fn enter() -> Option<Self> {
        SUBAGENT_DEPTH
            .fetch_update(std::sync::atomic::Ordering::SeqCst, std::sync::atomic::Ordering::SeqCst, |d| {
                if d < 1 {
                    Some(d + 1)
                } else {
                    None
                }
            })
            .ok()
            .map(|_| Self)
    }
}

impl Drop for SubagentDepthGuard {
    fn drop(&mut self) {
        SUBAGENT_DEPTH.fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
    }
}

pub fn read_task_spec(target_dir: &Path) -> Option<String> {
    for fname in &["TASK.md", "task.md", "TODO.md"] {
        let p = target_dir.join(fname);
        if p.is_file() {
            if let Ok(c) = fs::read_to_string(&p) {
                let t = c.trim().to_string();
                if !t.is_empty() {
                    return Some(t);
                }
            }
        }
    }
    None
}

pub fn is_task_complete(text: &str) -> bool {
    let lower = text.to_lowercase();
    lower.contains("task complete") || lower.contains("goal complete")
}

/// Computes Levenshtein distance similarity ratio (0.0 to 1.0) in O(m) space
fn levenshtein_similarity(a: &str, b: &str) -> f64 {
    let a_chars: Vec<char> = a.chars().collect();
    let b_chars: Vec<char> = b.chars().collect();
    let n = a_chars.len();
    let m = b_chars.len();
    if n == 0 && m == 0 {
        return 1.0;
    }
    if n == 0 || m == 0 {
        return 0.0;
    }

    let mut prev: Vec<usize> = (0..=m).collect();
    let mut curr = vec![0usize; m + 1];

    for i in 1..=n {
        curr[0] = i;
        for j in 1..=m {
            let cost = usize::from(a_chars[i - 1] != b_chars[j - 1]);
            curr[j] = (prev[j] + 1).min(curr[j - 1] + 1).min(prev[j - 1] + cost);
        }
        std::mem::swap(&mut prev, &mut curr);
    }

    let dist = prev[m];
    1.0 - (dist as f64 / n.max(m) as f64)
}

/// 3-Stage Resilient Replacer (Exact -> Indent-Delta Whitespace -> Fuzzy)
pub fn resilient_replace(original: &str, old_str: &str, new_str: &str) -> Result<String, String> {
    if original.contains(old_str) {
        if original.matches(old_str).count() > 1 {
            return Err(
                "Target 'old_str' matched multiple times. Include more surrounding lines to make it unique.".into()
            );
        }
        return Ok(original.replacen(old_str, new_str, 1));
    }

    let clean_orig = original.replace("\r\n", "\n");
    let clean_old = old_str.replace("\r\n", "\n");
    let clean_new = new_str.replace("\r\n", "\n");

    let orig_lines: Vec<&str> = clean_orig.lines().collect();
    let old_lines: Vec<&str> = clean_old.lines().collect();
    if old_lines.is_empty() {
        return Err("Parameter 'old_str' cannot be empty.".into());
    }

    let mut non_blank_orig = Vec::new();
    let mut non_blank_indices = Vec::new();
    for (idx, line) in orig_lines.iter().enumerate() {
        let trimmed = line.trim();
        if !trimmed.is_empty() {
            non_blank_orig.push(trimmed);
            non_blank_indices.push(idx);
        }
    }

    let norm_old: Vec<&str> = old_lines.iter().map(|l| l.trim()).filter(|l| !l.is_empty()).collect();
    let old_len = norm_old.len();
    if old_len == 0 {
        return Err("Parameter 'old_str' contains no non-whitespace content.".into());
    }

    let old_first_non_blank = old_lines.iter().copied().find(|l| !l.trim().is_empty()).unwrap_or(old_lines[0]);

    let mut matches = Vec::new();
    if non_blank_orig.len() >= old_len {
        for i in 0..=(non_blank_orig.len() - old_len) {
            if non_blank_orig[i..i + old_len] == norm_old[..] {
                let start_idx = non_blank_indices[i];
                let end_idx = non_blank_indices[i + old_len - 1] + 1;
                matches.push((start_idx, end_idx));
            }
        }
    }

    fn reconstruct_with_indent(
        orig_lines: &[&str],
        start_idx: usize,
        end_idx: usize,
        old_first_line: &str,
        clean_new: &str,
        preserve_trailing_nl: bool,
    ) -> String {
        let orig_first_line = orig_lines[start_idx];
        let orig_indent = orig_first_line.len() - orig_first_line.trim_start().len();
        let old_indent = old_first_line.len() - old_first_line.trim_start().len();
        let indent_delta = orig_indent as isize - old_indent as isize;

        let mut parts: Vec<String> = orig_lines[..start_idx].iter().map(|s| (*s).to_string()).collect();
        for nl in clean_new.lines() {
            if nl.trim().is_empty() {
                parts.push(String::new());
            } else if indent_delta > 0 {
                parts.push(format!("{}{}", " ".repeat(indent_delta as usize), nl));
            } else if indent_delta < 0 && nl.starts_with(&" ".repeat(indent_delta.unsigned_abs())) {
                parts.push(nl[indent_delta.unsigned_abs()..].to_string());
            } else {
                parts.push(nl.to_string());
            }
        }
        for l in &orig_lines[end_idx..] {
            parts.push((*l).to_string());
        }

        let mut reconstructed = parts.join("\n");
        if preserve_trailing_nl && !reconstructed.is_empty() && !reconstructed.ends_with('\n') {
            reconstructed.push('\n');
        }
        reconstructed
    }

    let had_trailing_nl = original.ends_with('\n');

    if matches.len() == 1 {
        let (start_idx, end_idx) = matches[0];
        return Ok(reconstruct_with_indent(
            &orig_lines,
            start_idx,
            end_idx,
            old_first_non_blank,
            &clean_new,
            had_trailing_nl,
        ));
    } else if matches.len() > 1 {
        return Err(format!(
            "Whitespace-normalized old_str matched {} locations. Include more surrounding lines to make it unique.",
            matches.len()
        ));
    }

    let old_block_str = norm_old.join("\n");
    let old_char_len = old_block_str.chars().count();
    let mut best_ratio = 0.0;
    let mut best_window = None;
    let deadline = std::time::Instant::now() + Duration::from_secs(5);

    if non_blank_orig.len() >= old_len {
        for i in 0..=(non_blank_orig.len() - old_len) {
            if std::time::Instant::now() >= deadline {
                return Err("Fuzzy match timed out; use read_file and retry with exact lines.".into());
            }
            let cand_block_str = non_blank_orig[i..i + old_len].join("\n");
            let cand_char_len = cand_block_str.chars().count();
            let max_c = old_char_len.max(cand_char_len);
            if max_c > 0 && (old_char_len.min(cand_char_len) as f64 / max_c as f64) < 0.85 {
                continue;
            }
            let ratio = levenshtein_similarity(&old_block_str, &cand_block_str);
            if ratio > best_ratio {
                best_ratio = ratio;
                best_window = Some((non_blank_indices[i], non_blank_indices[i + old_len - 1] + 1));
            }
        }
    }

    if let Some((start_idx, end_idx)) = best_window.filter(|_| best_ratio >= 0.85) {
        return Ok(reconstruct_with_indent(
            &orig_lines,
            start_idx,
            end_idx,
            old_first_non_blank,
            &clean_new,
            had_trailing_nl,
        ));
    }

    Err("Target 'old_str' not found in file (even with whitespace tolerance and fuzzy matching). Use read_file to inspect exact lines.".into())
}

pub async fn execute_tool(
    name: &str,
    raw_args: &str,
    workspace: &Path,
    boundary: &SecurityBoundary,
) -> Result<String, String> {
    execute_tool_with_auth(name, raw_args, workspace, boundary, false).await
}

fn has_bwrap() -> bool {
    static OK: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *OK.get_or_init(|| {
        std::process::Command::new("bwrap")
            .args(["--ro-bind", "/", "/", "--dev", "/dev", "--proc", "/proc", "--", "true"])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .is_ok_and(|s| s.success())
    })
}

fn is_readonly_sys_root(p: &Path) -> bool {
    let canon = p.canonicalize().ok().or_else(|| {
        p.parent().and_then(|pr| pr.canonicalize().ok()).map(|pr| match p.file_name() {
            Some(name) => pr.join(name),
            None => pr,
        })
    });
    let target = canon.as_deref().unwrap_or(p);
    target.starts_with("/usr") || target.starts_with("/opt")
}

fn sandboxed_shell_command(cmd: &str, workspace: &Path, boundary: &SecurityBoundary) -> tokio::process::Command {
    let ws = workspace.canonicalize().unwrap_or_else(|_| workspace.to_path_buf());
    if !cfg!(target_os = "linux") || !has_bwrap() {
        let mut c = tokio::process::Command::new("sh");
        crate::security::scrub_command_env(&mut c);
        c.arg("-c").arg(cmd).current_dir(&ws);
        return c;
    }
    let mut c = tokio::process::Command::new("bwrap");
    c.args(["--die-with-parent", "--ro-bind", "/", "/", "--dev", "/dev", "--proc", "/proc", "--tmpfs", "/tmp"]);
    if let Some(home) = dirs::home_dir().map(|h| h.canonicalize().unwrap_or(h)) {
        c.arg("--tmpfs").arg(&home);
        // shortcut: binds only rustup/cargo caches from $HOME; add extra $HOME toolchains if needed
        for sub in [".rustup", ".cargo/bin", ".cargo/registry", ".cargo/git"] {
            let sub_path = home.join(sub);
            if sub_path.exists() {
                c.arg("--ro-bind").arg(&sub_path).arg(&sub_path);
            }
        }
    }
    c.arg("--bind").arg(&ws).arg(&ws);
    for root in &boundary.extra_roots {
        if root.exists() {
            let bind_flag = if is_readonly_sys_root(root) { "--ro-bind" } else { "--bind" };
            c.arg(bind_flag).arg(root).arg(root);
        }
    }
    let env_path = crate::config::get_env_path();
    if env_path.is_file() && (env_path.starts_with(&ws) || boundary.extra_roots.iter().any(|r| env_path.starts_with(r)))
    {
        c.args(["--ro-bind", "/dev/null"]).arg(&env_path);
    }
    crate::security::scrub_command_env(&mut c);
    c.arg("--chdir").arg(&ws).args(["--", "sh", "-c", cmd]);
    c
}

pub async fn execute_tool_with_auth(
    name: &str,
    raw_args: &str,
    workspace: &Path,
    boundary: &SecurityBoundary,
    preauthorized_cmd: bool,
) -> Result<String, String> {
    let args = heal_json_args(raw_args);
    if is_env_tool_blocked(name, &args, boundary) {
        return Err("[denied] .env is always zero-trust.".into());
    }
    let ceilings = get_context_ceilings();

    if let Some(rest) = name.strip_prefix("mcp_") {
        let servers = crate::mcp::load_servers_config();
        let mut best: Option<(&str, &str)> = None;
        for srv in servers.keys() {
            if let Some(tool_part) = rest.strip_prefix(srv.as_str()).and_then(|r| r.strip_prefix('_')) {
                if best.map(|(b, _)| srv.len() > b.len()).unwrap_or(true) {
                    best = Some((srv.as_str(), tool_part));
                }
            }
        }
        if let Some((server, tool_name)) = best {
            return crate::mcp::call_tool_in_dir(server, tool_name, &args, Some(workspace)).await;
        }
        if let Some((server, tool_name)) = rest.split_once('_') {
            return crate::mcp::call_tool_in_dir(server, tool_name, &args, Some(workspace)).await;
        }
        return Err(format!("Malformed MCP tool name '{}'. Expected mcp_<server>_<tool>", name));
    }

    match name {
        "delegate_task" => {
            let goal = args["goal"].as_str().ok_or("Missing 'goal' parameter")?;
            let _depth_guard = SubagentDepthGuard::enter().ok_or_else(|| {
                "[error] Sub-agents cannot recursively delegate tasks. Execute direct tools.".to_string()
            })?;

            let provider = crate::config::ProviderConfig::load().await;
            let client = crate::client::LlmClient::new(provider);
            let sub_boundary = boundary.child(workspace);

            let sub_tools = get_base_tools_schema(&ToolTier::Smol, false);
            let sys_prompt = format!(
                "You are an isolated sub-agent in workspace: {}.\nGoal: {}\nExecute direct tools (read_file, search_code, list_dir, run_command, edit_file, write_file) to accomplish the goal.\nWhen finished, output ONLY a concise factual summary report.",
                workspace.display(), goal
            );

            let mut sub_history = vec![
                crate::client::ChatMessage::system(sys_prompt),
                crate::client::ChatMessage::user(format!("Execute sub-task: {}", goal)),
            ];

            let mut final_report = String::new();
            for _step in 0..5 {
                let stream_res = client.stream_chat_raw(&sub_history, Some(sub_tools.clone()), None, |_, _| {}).await;
                match stream_res {
                    Ok((ans, opt_reasoning, tool_calls, _)) => {
                        final_report = ans.clone();
                        if let Some(calls) = tool_calls {
                            if calls.is_empty() {
                                break;
                            }
                            sub_history.push(crate::client::ChatMessage {
                                role: "assistant".into(),
                                content: serde_json::Value::String(ans),
                                reasoning_content: opt_reasoning,
                                tool_calls: Some(serde_json::Value::Array(calls.clone())),
                                tool_call_id: None,
                            });
                            let mut idx = 0;
                            while idx < calls.len() {
                                let fn_name = calls[idx]["function"]["name"].as_str().unwrap_or("tool");
                                if is_read_only_tool(fn_name) {
                                    let mut batch_end = idx + 1;
                                    while batch_end < calls.len()
                                        && is_read_only_tool(
                                            calls[batch_end]["function"]["name"].as_str().unwrap_or("tool"),
                                        )
                                    {
                                        batch_end += 1;
                                    }
                                    let mut futs = Vec::with_capacity(batch_end - idx);
                                    for call in &calls[idx..batch_end] {
                                        let c_id = call["id"].as_str().unwrap_or("call_sub").to_string();
                                        let c_name = call["function"]["name"].as_str().unwrap_or("tool").to_string();
                                        let c_args = crate::adapter::repair_tool_args(
                                            &c_name,
                                            call["function"]["arguments"].as_str().unwrap_or("{}"),
                                        );
                                        let ws = workspace;
                                        let bnd = &sub_boundary;
                                        futs.push(async move {
                                            let res =
                                                Box::pin(execute_tool_with_auth(&c_name, &c_args, ws, bnd, false))
                                                    .await;
                                            (c_id, res)
                                        });
                                    }
                                    for (c_id, res) in futures_util::future::join_all(futs).await {
                                        let res_str = res.unwrap_or_else(|e| format!("[error] {}", e));
                                        sub_history.push(crate::client::ChatMessage::tool_response(c_id, res_str));
                                    }
                                    idx = batch_end;
                                } else {
                                    let call = &calls[idx];
                                    let c_id = call["id"].as_str().unwrap_or("call_sub").to_string();
                                    let c_args = crate::adapter::repair_tool_args(
                                        fn_name,
                                        call["function"]["arguments"].as_str().unwrap_or("{}"),
                                    );
                                    let res = Box::pin(execute_tool_with_auth(
                                        fn_name,
                                        &c_args,
                                        workspace,
                                        &sub_boundary,
                                        false,
                                    ))
                                    .await;
                                    let res_str = res.unwrap_or_else(|e| format!("[error] {}", e));
                                    sub_history.push(crate::client::ChatMessage::tool_response(c_id, res_str));
                                    idx += 1;
                                }
                            }
                        } else {
                            break;
                        }
                    }
                    Err(e) => {
                        final_report = format!("[sub-agent error: {}]", e);
                        break;
                    }
                }
            }
            Ok(if final_report.is_empty() { "Sub-agent completed task with no output.".into() } else { final_report })
        }

        "read_file" => {
            let path_str = args["path"].as_str().ok_or("Missing 'path' parameter")?.to_string();
            let safe_path = boundary.resolve_path(&path_str);
            if boundary.is_outside(&safe_path) && !boundary.authorize(&format!("OUT-OF-BOUNDS READ: '{}'", path_str)) {
                return Err("[denied] Out-of-bounds read cancelled by user.".into());
            }
            let l_start_i = args.get("line_start").and_then(|v| v.as_i64());
            let tail_arg = args.get("tail").and_then(|v| v.as_u64()).filter(|&n| n > 0);
            let l_end = args.get("line_end").and_then(|v| v.as_u64()).map(|v| v as usize);
            let ws = workspace.to_path_buf();
            let line_ceiling = ceilings.line_ceiling;
            let preview_lines = ceilings.preview_lines;
            let char_cap = ceilings.char_cap;

            run_bounded_read(15, "read_file", move || {
                if !safe_path.is_file() {
                    return Err(format!("File not found: '{}'", path_str));
                }
                const MAX_READ_BYTES: u64 = 2 * 1024 * 1024;
                let meta = fs::metadata(&safe_path).map_err(|e| e.to_string())?;
                if meta.len() > MAX_READ_BYTES {
                    return Err(format!(
                        "File '{}' is too large to read directly ({} bytes, max 2 MB); use search_code or head/tail.",
                        path_str,
                        meta.len()
                    ));
                }

                let mut f = fs::File::open(&safe_path).map_err(|e| e.to_string())?;
                let mut buf = Vec::with_capacity((meta.len() as usize).min(MAX_READ_BYTES as usize));
                f.by_ref().take(MAX_READ_BYTES + 1).read_to_end(&mut buf).map_err(|e| e.to_string())?;
                if buf.len() as u64 > MAX_READ_BYTES {
                    return Err(format!(
                        "File '{}' is too large to read directly (> 2 MB); use search_code or head/tail.",
                        path_str
                    ));
                }
                if buf[..buf.len().min(8192)].contains(&0) {
                    return Err(format!("Binary file '{}' ({} bytes); cannot read as text.", path_str, buf.len()));
                }
                let content = String::from_utf8(buf).map_err(|e| {
                    format!(
                        "Binary or non-UTF-8 file '{}' ({} bytes); cannot read as text.",
                        path_str,
                        e.as_bytes().len()
                    )
                })?;

                let lines: Vec<&str> = content.lines().collect();
                let total = lines.len();
                let read_char_cap = char_cap.max(line_ceiling.saturating_mul(160));
                let clamp_or_save = |formatted: String| -> String {
                    if formatted.chars().count() > read_char_cap {
                        let scratchpad_dir = ws.join(".rs");
                        let _ = fs::create_dir_all(&scratchpad_dir);
                        let _ = fs::write(scratchpad_dir.join("scratchpad.log"), &content);
                        format!(
                            "{}\n\n... [Output clamped to {} chars; full content saved to .rs/scratchpad.log]",
                            char_slice_head(&formatted, read_char_cap),
                            read_char_cap
                        )
                    } else {
                        formatted
                    }
                };

                if let Some(raw_tail_u64) = tail_arg.or_else(|| l_start_i.filter(|&n| n < 0).map(|n| n.unsigned_abs())) {
                    if total == 0 {
                        return Ok(format!("### File: {} (0 lines)\n", path_str));
                    }
                    let raw_tail = raw_tail_u64.min(usize::MAX as u64) as usize;
                    let count = raw_tail.min(line_ceiling).min(total);
                    let start_idx = total - count;
                    let slice = lines[start_idx..total].join("\n");
                    let note = if raw_tail > line_ceiling && total > line_ceiling {
                        format!("\n... [Clamped to {}-line ceiling]", line_ceiling)
                    } else {
                        String::new()
                    };
                    return Ok(clamp_or_save(format!(
                        "### File: {} (Lines {}-{} of {})\n{}{}",
                        path_str,
                        start_idx + 1,
                        total,
                        total,
                        slice,
                        note
                    )));
                }

                let l_start = l_start_i.filter(|&n| n >= 0).map(|n| n as usize);
                if l_start.is_some() || l_end.is_some() {
                    let s = l_start.unwrap_or(1).max(1);
                    let start_idx = s.saturating_sub(1);
                    if total == 0 || start_idx >= total {
                        return Err(format!("Invalid line range starting at {} for file with {} lines", s, total));
                    }
                    let end_idx = l_end
                        .map(|e| e.min(total))
                        .unwrap_or_else(|| (start_idx + line_ceiling).min(total));
                    if start_idx >= end_idx {
                        return Err(format!("Invalid line range {}-{} for file with {} lines", s, end_idx, total));
                    }
                    let slice = lines[start_idx..end_idx].join("\n");
                    let note = if l_end.is_none() && end_idx < total {
                        format!("\n... [Clamped to {}-line ceiling; pass line_end to read further]", line_ceiling)
                    } else {
                        String::new()
                    };
                    Ok(clamp_or_save(format!(
                        "### File: {} (Lines {}-{} of {})\n{}{}",
                        path_str, s, end_idx, total, slice, note
                    )))
                } else if total > line_ceiling {
                    let preview_count = preview_lines.min(total);
                    let preview = lines[..preview_count].join("\n");
                    let scratchpad_dir = ws.join(".rs");
                    let _ = fs::create_dir_all(&scratchpad_dir);
                    let _ = fs::write(scratchpad_dir.join("scratchpad.log"), &content);
                    Ok(format!(
                        "### File Preview: {} (Showing 1-{} of {} lines)\n{}\n\n... [File truncated: {} lines exceeds {}-line ceiling]\nFull content saved to .rs/scratchpad.log.",
                        path_str, preview_count, total, preview, total, line_ceiling
                    ))
                } else {
                    Ok(clamp_or_save(format!("### File: {} ({} lines)\n{}", path_str, total, content)))
                }
            })
            .await
        }

        "edit_file" => {
            let path_str = args["path"].as_str().ok_or("Missing 'path' parameter")?;
            let old_str = args["old_str"].as_str().ok_or("Missing 'old_str' parameter")?;
            let new_str = args["new_str"].as_str().ok_or("Missing 'new_str' parameter")?;

            let safe_path = boundary.resolve_path(path_str);
            if is_readonly_sys_root(&safe_path) {
                return Err("[denied] Path is read-only under /usr or /opt.".into());
            }
            if boundary.is_outside(&safe_path) && !boundary.authorize(&format!("OUT-OF-BOUNDS EDIT: '{}'", path_str)) {
                return Err("[denied] Out-of-bounds edit cancelled by user.".into());
            }

            if !safe_path.is_file() {
                return Err(format!("File not found: '{}'", path_str));
            }

            let original = fs::read_to_string(&safe_path).map_err(|e| e.to_string())?;
            let updated = resilient_replace(&original, old_str, new_str)?;
            fs::write(&safe_path, updated).map_err(|e| e.to_string())?;
            Ok(format!("✓ File updated: {}. Disk state confirmed. Halt if goal complete.", path_str))
        }

        "write_file" => {
            let path_str = args["path"].as_str().ok_or("Missing 'path' parameter")?;
            let content = args["content"].as_str().ok_or("Missing 'content' parameter")?;
            let _overwrite = args.get("overwrite").and_then(|v| v.as_bool()).unwrap_or(false);

            let safe_path = boundary.resolve_path(path_str);
            if is_readonly_sys_root(&safe_path) {
                return Err("[denied] Path is read-only under /usr or /opt.".into());
            }
            if boundary.is_outside(&safe_path) && !boundary.authorize(&format!("OUT-OF-BOUNDS WRITE: '{}'", path_str)) {
                return Err("[denied] Out-of-bounds write cancelled by user.".into());
            }

            // Direct overwrite allowed in autonomous workspace

            if let Some(parent) = safe_path.parent() {
                fs::create_dir_all(parent).map_err(|e| e.to_string())?;
            }

            // TOCTOU re-validation before commit
            if boundary.is_outside(&safe_path) {
                return Err("[denied] Path escaped boundary after directory resolution.".into());
            }

            fs::write(&safe_path, content).map_err(|e| e.to_string())?;
            Ok(format!("✓ File written to {}. Disk state confirmed. Halt if goal complete.", path_str))
        }

        "list_dir" => {
            let sub = args.get("path").and_then(|v| v.as_str()).unwrap_or(".").to_string();
            let safe_path = boundary.resolve_path(&sub);
            if boundary.is_outside(&safe_path) && !boundary.authorize(&format!("OUT-OF-BOUNDS LIST DIR: '{}'", sub)) {
                return Err("[denied] Out-of-bounds list_dir cancelled by user.".into());
            }
            run_bounded_read(15, "list_dir", move || {
                if !safe_path.is_dir() {
                    return Err(format!("'{}' is not a directory.", sub));
                }
                let mut entries = Vec::new();
                for entry in fs::read_dir(safe_path).map_err(|e| e.to_string())?.flatten() {
                    let name = entry.file_name().to_string_lossy().to_string();
                    if !name.starts_with('.') {
                        if entry.path().is_dir() {
                            entries.push(format!("{}/", name));
                        } else {
                            entries.push(name);
                        }
                    }
                }
                entries.sort();
                const MAX_ENTRIES: usize = 500;
                if entries.len() > MAX_ENTRIES {
                    let total = entries.len();
                    entries.truncate(MAX_ENTRIES);
                    entries.push(format!("... [Truncated: showing {MAX_ENTRIES} of {total} entries]"));
                }
                Ok(entries.join("\n"))
            })
            .await
        }

        "search_code" => {
            let pattern = args["pattern"].as_str().ok_or("Missing 'pattern' parameter")?.to_string();
            let sub = args.get("path").and_then(|v| v.as_str()).unwrap_or(".");
            let safe_path = boundary.resolve_path(sub);
            if boundary.is_outside(&safe_path) && !boundary.authorize(&format!("OUT-OF-BOUNDS SEARCH: '{}'", sub)) {
                return Err("[denied] Out-of-bounds search cancelled by user.".into());
            }
            let ws = workspace.to_path_buf();
            let search_cap = ceilings.search_cap;

            run_bounded_read(20, "search_code", move || {
                let build = |p: &str| regex::RegexBuilder::new(p).case_insensitive(true).build();
                let re = build(&pattern).or_else(|_| build(&regex::escape(&pattern))).map_err(|e| e.to_string())?;

                let mut matches = Vec::new();
                let mut truncated = false;
                let mut timed_out = false;
                let deadline = std::time::Instant::now() + Duration::from_secs(20);

                fn walk_search(
                    dir: &Path,
                    re: &regex::Regex,
                    root: &Path,
                    matches: &mut Vec<String>,
                    limit: usize,
                    truncated: &mut bool,
                    timed_out: &mut bool,
                    deadline: std::time::Instant,
                ) {
                    if *truncated || *timed_out || std::time::Instant::now() >= deadline {
                        if std::time::Instant::now() >= deadline {
                            *timed_out = true;
                        }
                        return;
                    }
                    if let Ok(entries) = fs::read_dir(dir) {
                        for entry in entries.flatten() {
                            if *truncated || *timed_out || std::time::Instant::now() >= deadline {
                                if std::time::Instant::now() >= deadline {
                                    *timed_out = true;
                                }
                                return;
                            }
                            let path = entry.path();
                            let fname = entry.file_name().to_string_lossy().to_string();
                            if fname.starts_with('.') || fname == "target" || fname == "node_modules" {
                                continue;
                            }
                            let Ok(meta) = fs::symlink_metadata(&path) else {
                                continue;
                            };
                            if meta.file_type().is_symlink() {
                                continue;
                            }
                            if meta.is_dir() {
                                walk_search(&path, re, root, matches, limit, truncated, timed_out, deadline);
                            } else if meta.is_file() && meta.len() <= 2 * 1024 * 1024 {
                                if meta.len() > 0 {
                                    let Ok(mut f) = fs::File::open(&path) else { continue };
                                    let mut head = [0u8; 512];
                                    if let Ok(n) = f.read(&mut head) {
                                        if head[..n].contains(&0) {
                                            continue;
                                        }
                                    }
                                }
                                if let Ok(c) = fs::read_to_string(&path) {
                                    for (idx, line) in c.lines().enumerate() {
                                        if re.is_match(line) {
                                            if matches.len() >= limit {
                                                *truncated = true;
                                                return;
                                            }
                                            let rel = path.strip_prefix(root).unwrap_or(&path).display();
                                            let lt = line.trim();
                                            if lt.chars().count() > 240 {
                                                matches.push(format!(
                                                    "{}:{}: {}…",
                                                    rel,
                                                    idx + 1,
                                                    char_slice_head(lt, 240)
                                                ));
                                            } else {
                                                matches.push(format!("{}:{}: {}", rel, idx + 1, lt));
                                            }
                                        }
                                    }
                                }
                            }
                        }
                    }
                }

                walk_search(&safe_path, &re, &ws, &mut matches, search_cap, &mut truncated, &mut timed_out, deadline);
                if timed_out {
                    return Err("search_code timed out after 20s.".into());
                }
                if matches.is_empty() {
                    Ok(format!("No matches found for '{}' (search complete)", pattern))
                } else if truncated {
                    Ok(format!(
                        "### Code Search for '{}' (capped at {} matches; more exist — narrow pattern or path):\n{}",
                        pattern,
                        matches.len(),
                        matches.join("\n")
                    ))
                } else {
                    Ok(format!(
                        "### Code Search for '{}' ({} match(es) — search complete):\n{}",
                        pattern,
                        matches.len(),
                        matches.join("\n")
                    ))
                }
            })
            .await
        }

        "run_command" => {
            let cmd = args["command"].as_str().ok_or("Missing 'command' parameter")?;

            if !preauthorized_cmd {
                if let Some(forbidden) = boundary.check_command(cmd) {
                    if !boundary.authorize(&format!("MUTATING SYSTEM COMMAND: '{}' ({})", cmd, forbidden)) {
                        return Err(format!(
                            "[denied] Execution of forbidden command '{}' cancelled by user.",
                            forbidden
                        ));
                    }
                }
            }

            let child = sandboxed_shell_command(cmd, workspace, boundary)
                .env("PAGER", "cat")
                .env("MANPAGER", "cat")
                .env("GIT_PAGER", "cat")
                .env("PIP_PROGRESS_BAR", "off")
                .env("TQDM_DISABLE", "1")
                .env("PYTHONDONTWRITEBYTECODE", "1")
                .process_group(0)
                .kill_on_drop(true)
                .stdout(std::process::Stdio::piped())
                .stderr(std::process::Stdio::piped())
                .spawn()
                .map_err(|e| format!("Command spawn failed: {}", e))?;

            let pid = child.id().unwrap_or(0) as i32;
            let run_res = timeout(Duration::from_secs(30), child.wait_with_output()).await;

            let output = match run_res {
                Ok(Ok(out)) => out,
                Ok(Err(e)) => return Err(format!("Command execution failed: {}", e)),
                Err(_) => {
                    if pid > 0 {
                        unsafe {
                            kill(-pid, SIGTERM);
                        }
                        tokio::time::sleep(Duration::from_millis(150)).await;
                        unsafe {
                            kill(-pid, SIGKILL);
                        }
                    }
                    return Err(format!("Command timed out after 30 seconds: '{}'. Process group terminated.", cmd));
                }
            };

            let stdout = String::from_utf8_lossy(&output.stdout);
            let stderr = String::from_utf8_lossy(&output.stderr);
            let combined = crate::security::redact_secrets(&format!("{}{}", stdout, stderr));
            let trimmed = combined.trim();

            let total_chars = trimmed.chars().count();
            let result = if total_chars > ceilings.char_cap {
                let scratchpad_dir = workspace.join(".rs");
                let _ = fs::create_dir_all(&scratchpad_dir);
                let _ = fs::write(scratchpad_dir.join("scratchpad.log"), trimmed);

                let head_max = ceilings.char_cap / 3;
                let tail_max = (ceilings.char_cap * 2) / 3;
                let head = char_slice_head(trimmed, head_max);
                let tail = char_slice_tail(trimmed, tail_max);

                format!(
                    "{}\n\n... [Output truncated: {} chars exceeds {} cap. Full raw output saved to .rs/scratchpad.log] ...\n\n{}",
                    head, total_chars, ceilings.char_cap, tail
                )
            } else if trimmed.is_empty() {
                "(no output)".into()
            } else {
                trimmed.to_string()
            };

            #[cfg(unix)]
            {
                use std::os::unix::process::ExitStatusExt;
                if let Some(sig) = output.status.signal() {
                    return Ok(format!("(killed by signal {})\n{}", sig, result));
                }
            }

            match output.status.code() {
                Some(0) => Ok(if trimmed.is_empty() { "(exit 0, no output)".into() } else { result }),
                Some(code) => Ok(format!("(exit {})\n{}", code, result)),
                None => Ok(format!("(terminated abnormally)\n{}", result)),
            }
        }

        _ => Err(format!("Unknown tool '{}'", name)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_resilient_replace_preserves_trailing_newline_and_leading_blank_indent() {
        let orig = "fn demo() {\n    let a = 1;\n    let b = 2;\n}\n";
        let old = "\n  let a = 1;\n  let b = 2;";
        let new = "  let a = 10;\n  let b = 20;";
        let out = resilient_replace(orig, old, new).unwrap();
        assert_eq!(out, "fn demo() {\n    let a = 10;\n    let b = 20;\n}\n");
    }

    #[test]
    fn test_resilient_replace_fuzzy_stage3() {
        let orig = "fn calc(val: i32) -> i32 {\n    let result = val * 2 + 1;\n    result\n}\n";
        let old = "let result = val * 2 + 0;\nresult";
        let new = "let result = val * 3;\nresult";
        let out = resilient_replace(orig, old, new).unwrap();
        assert!(out.contains("    let result = val * 3;"));
        assert!(out.ends_with("\n"));
    }

    #[test]
    fn test_mcp_allowlist_and_compaction() {
        let srvs = vec!["photocraft".to_string()];
        let allow = vec!["doc_new".to_string(), "ui_set".to_string()];
        assert!(matches_mcp_allowlist("mcp_photocraft_doc_new", &srvs, &allow));
        assert!(!matches_mcp_allowlist("mcp_photocraft_jobs_cancel", &srvs, &allow));

        let mut schema = json!({
            "type": "function",
            "function": {
                "name": "mcp_photocraft_doc_new",
                "description": "[photocraft] Create a new document. Extra verbose paragraph here.",
                "parameters": { "$schema": "http://json-schema.org", "type": "object", "additionalProperties": false }
            }
        });
        compact_mcp_schema(&mut schema);
        assert_eq!(schema["function"]["description"], "[photocraft] Create a new document");
        assert!(schema["function"]["parameters"].get("$schema").is_none());
    }

    #[tokio::test]
    async fn test_read_file_tail_and_search_completeness() {
        let tmp = std::env::temp_dir().join(format!("railbot_tail_search_{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(&tmp).unwrap();
        let bnd = SecurityBoundary::new_headless(&tmp);

        let lines_10 = (1..=10).map(|i| format!("line {i}")).collect::<Vec<_>>().join("\n");
        fs::write(tmp.join("log.txt"), &lines_10).unwrap();
        fs::write(tmp.join("empty.txt"), "").unwrap();

        let tail_neg = execute_tool_with_auth("read_file", r#"{"path":"log.txt","line_start":-3}"#, &tmp, &bnd, true)
            .await
            .unwrap();
        assert!(tail_neg.contains("Lines 8-10 of 10"));
        assert!(tail_neg.contains("line 8") && tail_neg.contains("line 10") && !tail_neg.contains("line 7"));

        let tail_kw =
            execute_tool_with_auth("read_file", r#"{"path":"log.txt","tail":2}"#, &tmp, &bnd, true).await.unwrap();
        assert!(tail_kw.contains("Lines 9-10 of 10"));

        let empty_tail =
            execute_tool_with_auth("read_file", r#"{"path":"empty.txt","line_start":-5}"#, &tmp, &bnd, true)
                .await
                .unwrap();
        assert!(empty_tail.contains("(0 lines)"));

        let complete =
            execute_tool_with_auth("search_code", r#"{"pattern":"line 10"}"#, &tmp, &bnd, true).await.unwrap();
        assert!(complete.contains("1 match(es) — search complete"));

        let none = execute_tool_with_auth("search_code", r#"{"pattern":"does_not_exist_xyz"}"#, &tmp, &bnd, true)
            .await
            .unwrap();
        assert!(none.contains("search complete"));

        let cap = get_context_ceilings().search_cap;
        let many = (1..=(cap + 2)).map(|i| format!("hit_{i}")).collect::<Vec<_>>().join("\n");
        fs::write(tmp.join("many.txt"), &many).unwrap();
        let capped = execute_tool_with_auth("search_code", r#"{"pattern":"hit_"}"#, &tmp, &bnd, true).await.unwrap();
        assert!(capped.contains(&format!("capped at {cap} matches; more exist")));

        let _ = fs::remove_dir_all(&tmp);
    }

    #[tokio::test]
    async fn test_execute_tool_with_auth_always_blocks_env() {
        let tmp = std::env::temp_dir().join(format!("rs_tools_env_{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(&tmp).unwrap();
        let bnd = SecurityBoundary::new_headless(&tmp);

        let err = execute_tool_with_auth("read_file", r#"{"path":".env"}"#, &tmp, &bnd, true).await.unwrap_err();
        assert!(err.contains("zero-trust"));

        let cmd_err =
            execute_tool_with_auth("run_command", r#"{"command":"cat .env"}"#, &tmp, &bnd, true).await.unwrap_err();
        assert!(cmd_err.contains("zero-trust"));
        let _ = fs::remove_dir_all(&tmp);
    }

    #[tokio::test]
    async fn test_read_file_blocks_binary_and_oversized() {
        let tmp = std::env::temp_dir().join(format!("rs_tools_bin_{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(&tmp).unwrap();
        let bnd = SecurityBoundary::new_headless(&tmp);

        fs::write(tmp.join("blob.pyc"), b"\x00\x01\x02\x03binary").unwrap();
        let bin_err =
            execute_tool_with_auth("read_file", r#"{"path":"blob.pyc"}"#, &tmp, &bnd, true).await.unwrap_err();
        assert!(bin_err.contains("Binary file"));

        let f = fs::File::create(tmp.join("huge.log")).unwrap();
        f.set_len(2 * 1024 * 1024 + 1).unwrap();
        let big_err =
            execute_tool_with_auth("read_file", r#"{"path":"huge.log"}"#, &tmp, &bnd, true).await.unwrap_err();
        assert!(big_err.contains("too large"));
        let _ = fs::remove_dir_all(&tmp);
    }

    #[tokio::test]
    async fn test_read_file_midfile_binary_minified_clamp_and_parallel_reads() {
        let tmp = std::env::temp_dir().join(format!("rs_tools_bounds_{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(&tmp).unwrap();
        let bnd = SecurityBoundary::new_headless(&tmp);

        let mut mid_bin = vec![b'a'; 1024];
        mid_bin.push(0);
        mid_bin.extend_from_slice(b"tail");
        fs::write(tmp.join("mid.bin"), mid_bin).unwrap();
        let bin_err = execute_tool_with_auth("read_file", r#"{"path":"mid.bin"}"#, &tmp, &bnd, true).await.unwrap_err();
        assert!(bin_err.contains("Binary file"));

        let minified = "x".repeat(700_000);
        fs::write(tmp.join("min.js"), &minified).unwrap();
        let clamped = execute_tool_with_auth("read_file", r#"{"path":"min.js"}"#, &tmp, &bnd, true).await.unwrap();
        assert!(clamped.contains(".rs/scratchpad.log"));
        assert!(clamped.len() < minified.len());

        let long_line = format!("needle {}", "y".repeat(400));
        fs::write(tmp.join("a.txt"), &long_line).unwrap();
        fs::write(tmp.join("b.bin"), b"needle \x00binary").unwrap();
        let (r_read, r_list, r_search) = tokio::join!(
            execute_tool_with_auth("read_file", r#"{"path":"a.txt"}"#, &tmp, &bnd, true),
            execute_tool_with_auth("list_dir", r#"{}"#, &tmp, &bnd, true),
            execute_tool_with_auth("search_code", r#"{"pattern":"needle"}"#, &tmp, &bnd, true),
        );
        assert!(r_read.unwrap().contains("needle"));
        assert!(r_list.unwrap().contains("a.txt"));
        let s_out = r_search.unwrap();
        assert!(s_out.contains("a.txt:1:") && s_out.contains('…') && !s_out.contains("b.bin"));

        let _ = fs::remove_dir_all(&tmp);
    }
}

#[cfg(test)]
mod hardening_tests {
    use super::*;

    #[test]
    fn task_complete_phrases_unchanged() {
        for s in ["✓ Task complete", "task completed", "Goal complete", "GOAL COMPLETED"] {
            assert!(is_task_complete(s));
        }
        assert!(!is_task_complete("still working"));
    }

    #[cfg(unix)]
    #[test]
    fn env_symlink_under_another_name_is_blocked() {
        let d = std::env::temp_dir().join(format!("rb_env_link_{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        fs::write(d.join(".env"), "K=v").unwrap();
        std::os::unix::fs::symlink(d.join(".env"), d.join("notes.txt")).unwrap();
        let b = SecurityBoundary::new(&d);
        assert!(is_env_tool_blocked("read_file", &json!({"path": "notes.txt"}), &b));
        assert!(!is_env_tool_blocked("read_file", &json!({"path": "README.md"}), &b));
        let _ = fs::remove_dir_all(&d);
    }
}

#[cfg(test)]
mod extended_root_tests {
    use super::*;

    #[test]
    fn test_is_readonly_sys_root_and_bwrap_ro_bind() {
        assert!(is_readonly_sys_root(Path::new("/usr/share/omarchy")));
        assert!(is_readonly_sys_root(Path::new("/opt/tools")));
        assert!(!is_readonly_sys_root(Path::new("/tmp/ws")));

        if cfg!(target_os = "linux") && has_bwrap() && Path::new("/usr/share").is_dir() {
            let tmp = std::env::temp_dir().join(format!("rb_ro_bind_{}", std::process::id()));
            let _ = fs::remove_dir_all(&tmp);
            let ws = tmp.join("ws");
            let rw = tmp.join("rw");
            fs::create_dir_all(&ws).unwrap();
            fs::create_dir_all(&rw).unwrap();

            let bnd = SecurityBoundary::new_headless(&ws)
                .with_extra_roots(vec![std::path::PathBuf::from("/usr/share"), rw.clone()]);
            let cmd = sandboxed_shell_command("true", &ws, &bnd);
            let args: Vec<String> = cmd.as_std().get_args().map(|a| a.to_string_lossy().into_owned()).collect();
            let usr_pos = args.windows(3).position(|w| w == ["--ro-bind", "/usr/share", "/usr/share"]);
            let rw_canon = rw.canonicalize().unwrap_or(rw);
            let rw_str = rw_canon.display().to_string();
            let rw_pos = args.windows(3).position(|w| w == ["--bind", rw_str.as_str(), rw_str.as_str()]);
            assert!(usr_pos.is_some(), "expected --ro-bind for /usr/share in {:?}", args);
            assert!(rw_pos.is_some(), "expected --bind for temp extra root in {:?}", args);

            let _ = fs::remove_dir_all(&tmp);
        }
    }
}
