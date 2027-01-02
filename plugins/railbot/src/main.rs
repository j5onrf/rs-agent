use anyhow::Result;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Instant;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{mpsc, oneshot, Mutex};

use rs_agent::adapter;
use rs_agent::client::{is_local_endpoint, ChatMessage, LlmClient};
use rs_agent::config::{
    get_env_path, get_local_port, get_max_rounds, get_max_tokens, pick_active_model_from_list, set_profile_max_tokens,
    strip_inline_comment, ProviderConfig, ToolTier, WorkspaceConfig,
};
use rs_agent::mcp::{self, McpServerConfig};
use rs_agent::profile::{build_system_prompt, Profile, ReasoningSetting};
use rs_agent::security::SecurityBoundary;
use rs_agent::skill::Skill;
use rs_agent::state;
use rs_agent::tools;
use rs_agent::ui::format_endpoint;

const UI_HTML: &str = include_str!("ui.html");

const MAX_PREVIEW_BYTES: usize = 1024 * 1024;
const MAX_PREVIEW_ENTRIES: usize = 8;

type PreviewEntry = (String, &'static str, Vec<u8>);
type PreviewStore = std::sync::Mutex<std::collections::VecDeque<PreviewEntry>>;

static PREVIEW_SEQ: AtomicU64 = AtomicU64::new(1);
static PREVIEW_STORE: std::sync::OnceLock<PreviewStore> = std::sync::OnceLock::new();

fn preview_store() -> &'static PreviewStore {
    PREVIEW_STORE.get_or_init(|| std::sync::Mutex::new(std::collections::VecDeque::new()))
}

fn store_preview(lang: &str, code: &str) -> Result<String, &'static str> {
    let ct = match lang.trim().to_ascii_lowercase().as_str() {
        "html" | "htm" => "text/html; charset=utf-8",
        "svg" => "image/svg+xml",
        _ => return Err("Unsupported preview type"),
    };
    if code.trim().is_empty() {
        return Err("Empty preview content");
    }
    if code.len() > MAX_PREVIEW_BYTES {
        return Err("Preview exceeds 1 MiB limit");
    }
    let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_nanos());
    let pid = std::process::id();
    let seq = PREVIEW_SEQ.fetch_add(1, Ordering::Relaxed);
    let id = format!("{:016x}{pid:08x}{seq:08x}", nanos as u64);
    let mut store = preview_store().lock().unwrap_or_else(|e| e.into_inner());
    while store.len() >= MAX_PREVIEW_ENTRIES {
        store.pop_front();
    }
    store.push_back((id.clone(), ct, code.as_bytes().to_vec()));
    Ok(id)
}

fn get_preview(id: &str) -> Option<(&'static str, Vec<u8>)> {
    if id.is_empty() || id.len() > 40 || !id.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    let store = preview_store().lock().unwrap_or_else(|e| e.into_inner());
    store.iter().find(|(k, _, _)| k == id).map(|(_, ct, bytes)| (*ct, bytes.clone()))
}

fn find_in_path(bin: &str) -> Option<PathBuf> {
    let path_var = std::env::var_os("PATH")?;
    std::env::split_paths(&path_var).map(|dir| dir.join(bin)).find(|cand| cand.is_file())
}

// shortcut: Linux/PATH Chromium binaries only; remote clients fall back to window.open.
fn launch_preview_app(url: &str) -> bool {
    let candidates: [(&str, bool); 14] = [
        ("omarchy-launch-webapp", true),
        ("brave-origin", false),
        ("brave-origin-beta", false),
        ("brave", false),
        ("brave-browser", false),
        ("chromium", false),
        ("chromium-browser", false),
        ("google-chrome", false),
        ("google-chrome-stable", false),
        ("vivaldi", false),
        ("vivaldi-stable", false),
        ("microsoft-edge", false),
        ("opera", false),
        ("helium", false),
    ];
    for (bin, raw_url_arg) in candidates {
        let Some(exe) = find_in_path(bin) else {
            continue;
        };
        let mut cmd = std::process::Command::new(exe);
        if raw_url_arg {
            cmd.arg(url);
        } else {
            cmd.arg(format!("--app={url}"));
        }
        cmd.stdin(std::process::Stdio::null()).stdout(std::process::Stdio::null()).stderr(std::process::Stdio::null());
        if let Ok(mut child) = cmd.spawn() {
            std::thread::spawn(move || {
                if let Err(e) = child.wait() {
                    eprintln!("preview browser wait failed: {e}");
                }
            });
            return true;
        }
    }
    false
}

#[cfg(test)]
mod preview_tests {
    use super::*;

    #[test]
    fn preview_store_validates_and_evicts() {
        assert!(store_preview("python", "print(1)").is_err());
        assert!(store_preview("html", "   ").is_err());
        assert!(get_preview("../etc/passwd").is_none());
        let mut ids = Vec::new();
        for i in 0..=MAX_PREVIEW_ENTRIES {
            let id = store_preview("html", &format!("<h1>{i}</h1>")).expect("store ok");
            ids.push(id);
        }
        assert!(get_preview(&ids[0]).is_none());
        let (ct, body) = get_preview(&ids[MAX_PREVIEW_ENTRIES]).expect("latest present");
        assert_eq!(ct, "text/html; charset=utf-8");
        assert_eq!(body, format!("<h1>{MAX_PREVIEW_ENTRIES}</h1>").as_bytes());
        let svg_id = store_preview("svg", "<svg></svg>").expect("svg ok");
        assert_eq!(get_preview(&svg_id).expect("svg present").0, "image/svg+xml");
    }
}

fn is_false(b: &bool) -> bool {
    !*b
}

#[derive(Clone, Serialize, Deserialize)]
struct ActionItem {
    cmd: String,
    #[serde(default)]
    desc: String,
}

#[derive(Clone, Serialize, Deserialize, PartialEq, Eq)]
struct SwarmLink {
    master: String,
    #[serde(default)]
    branch: String,
    #[serde(default)]
    color: u8,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    new_swarm: bool,
}

#[derive(Clone, Serialize, Deserialize)]
struct RailConfig {
    #[serde(default)]
    show_right_panel: bool,
    #[serde(default)]
    bot_mode: bool,
    #[serde(default)]
    voice_enabled: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    last_project: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    hidden_projects: Vec<String>,
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    project_labels: HashMap<String, Vec<String>>,
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    project_names: HashMap<String, String>,
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    project_descriptions: HashMap<String, String>,
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    project_bots: HashMap<String, String>,
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    project_providers: HashMap<String, String>,
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    project_collabs: HashMap<String, Vec<String>>,
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    project_actions: HashMap<String, Vec<ActionItem>>,
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    project_paths: HashMap<String, String>,
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    project_security: HashMap<String, String>,
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    project_roots: HashMap<String, Vec<String>>,
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    project_rescue: HashMap<String, String>,
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    project_swarms: HashMap<String, SwarmLink>,
    #[serde(default, skip_serializing_if = "is_false")]
    trust_all: bool,
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    model_projects: HashMap<String, String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    model_unlinked: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    local_script: Option<String>,
}

impl Default for RailConfig {
    fn default() -> Self {
        Self {
            show_right_panel: false,
            bot_mode: false,
            voice_enabled: false,
            last_project: None,
            hidden_projects: Vec::new(),
            project_labels: HashMap::new(),
            project_names: HashMap::new(),
            project_descriptions: HashMap::new(),
            project_bots: HashMap::new(),
            project_providers: HashMap::new(),
            project_collabs: HashMap::new(),
            project_actions: HashMap::new(),
            project_paths: HashMap::new(),
            project_security: HashMap::new(),
            project_roots: HashMap::new(),
            project_rescue: HashMap::new(),
            project_swarms: HashMap::new(),
            trust_all: false,
            model_projects: HashMap::new(),
            model_unlinked: Vec::new(),
            local_script: None,
        }
    }
}

static RAIL_CFG_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
static TMP_SEQ: AtomicU64 = AtomicU64::new(0);

impl RailConfig {
    fn load(path: &Path) -> Self {
        fs::read_to_string(path).ok().and_then(|s| serde_json::from_str(&s).ok()).unwrap_or_default()
    }

    fn load_for_write(path: &Path) -> Result<Self> {
        match fs::read_to_string(path) {
            Ok(s) if s.trim().is_empty() => Ok(Self::default()),
            Ok(s) => Ok(serde_json::from_str(&s)?),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Self::default()),
            Err(e) => Err(e.into()),
        }
    }

    fn save(&self, path: &Path) -> Result<()> {
        atomic_write(path, &serde_json::to_string_pretty(self)?)
    }
}
fn call_action_target(cmd: &str) -> Option<&str> {
    let after = cmd.strip_prefix("/call")?;
    if !after.starts_with(|c: char| c.is_whitespace() || c == ':') {
        return None;
    }
    let rest = after.trim_start_matches(|c: char| c.is_whitespace() || c == ':');
    let tok = rest.split(|c: char| c.is_whitespace() || c == ':').next()?.trim_start_matches('@');
    (!tok.is_empty()).then_some(tok)
}

fn sweep_rail_config(root: &Path, cfg: &mut RailConfig, drop_slug: Option<&str>) -> Vec<String> {
    let ext: Vec<String> = cfg.project_paths.keys().cloned().collect();
    let mut dead: Vec<String> = Vec::new();
    let mut is_dead = |s: &str| -> bool {
        if s == "chat" && drop_slug != Some("chat") {
            return false;
        }
        let d = match drop_slug {
            Some(x) => s == x,
            None => !ext.iter().any(|k| k == s) && !root.join("projects").join(s).is_dir(),
        };
        if d && !dead.iter().any(|x| x == s) {
            dead.push(s.to_string());
        }
        d
    };
    if let Ok(mut v) = serde_json::to_value(&*cfg) {
        if let Some(obj) = v.as_object_mut() {
            for (k, val) in obj.iter_mut() {
                if k.starts_with("project_") && k != "project_paths" {
                    if let Some(m) = val.as_object_mut() {
                        m.retain(|slug, _| !is_dead(slug));
                    }
                }
            }
        }
        if let Ok(mut next) = serde_json::from_value::<RailConfig>(v) {
            if next.last_project.as_deref().is_some_and(|p| is_dead(p)) {
                next.last_project = root.join("projects/chat").is_dir().then(|| "chat".into());
            }
            next.hidden_projects.retain(|p| !is_dead(p));
            next.model_unlinked.retain(|p| !is_dead(p));
            next.model_projects.retain(|_, p| !is_dead(p));
            next.project_rescue.retain(|_, val| parse_rescue_val(val).is_some_and(|(t, _)| !is_dead(&t)));
            for (p, targets) in &mut next.project_collabs {
                targets.retain(|t| t != p && !is_dead(t));
            }
            for items in next.project_actions.values_mut() {
                items.retain(|a| call_action_target(&a.cmd).map_or(true, |t| !is_dead(t)));
            }
            *cfg = next;
        }
    }
    dead.sort();
    dead
}

fn prune_orphan_swarms(cfg: &mut RailConfig) -> Vec<String> {
    let active_masters: HashSet<String> =
        cfg.project_swarms.values().filter(|s| !s.branch.is_empty()).map(|s| s.master.clone()).collect();
    let mut dropped: Vec<String> = cfg
        .project_swarms
        .iter()
        .filter(|(slug, s)| s.branch.is_empty() && !active_masters.contains(*slug))
        .map(|(slug, _)| slug.clone())
        .collect();
    dropped.sort();
    for slug in &dropped {
        cfg.project_swarms.remove(slug);
        if let Some(labels) = cfg.project_labels.get_mut(slug) {
            labels.retain(|l| l != "swarm");
            if labels.is_empty() {
                cfg.project_labels.remove(slug);
            }
        }
    }
    dropped
}

fn project_dir_in(root: &Path, cfg: &RailConfig, name: &str) -> PathBuf {
    if name != "chat" {
        if let Some(p) = cfg.project_paths.get(name) {
            return PathBuf::from(p);
        }
    }
    root.join("projects").join(name)
}

fn list_all_project_dirs(root: &Path, cfg: &RailConfig) -> Vec<(String, PathBuf, bool)> {
    let mut map: HashMap<String, (PathBuf, bool)> = HashMap::new();
    if let Ok(rd) = fs::read_dir(root.join("projects")) {
        for ent in rd.flatten() {
            let p = ent.path();
            if !p.is_dir() {
                continue;
            }
            if let Some(name) = p.file_name().and_then(|n| n.to_str()) {
                if !name.starts_with('.') {
                    map.insert(name.to_string(), (p, false));
                }
            }
        }
    }
    for (name, raw) in &cfg.project_paths {
        if is_valid_slug(name) && name != "chat" {
            let p = PathBuf::from(raw);
            if p.is_dir() {
                map.insert(name.clone(), (p, true));
            }
        }
    }
    let mut out: Vec<(String, PathBuf, bool)> = map.into_iter().map(|(n, (p, ext))| (n, p, ext)).collect();
    out.sort_by(|a, b| a.0.cmp(&b.0));
    out
}

fn is_forbidden_sys_path(p: &Path) -> bool {
    const FORBIDDEN: &[&str] =
        &["/etc", "/usr", "/var", "/bin", "/sbin", "/opt", "/root", "/boot", "/sys", "/proc", "/dev"];
    FORBIDDEN.iter().any(|d| p == Path::new(d) || p.starts_with(d))
}

fn is_extended_ro_sys_path(p: &Path) -> bool {
    p.starts_with("/usr/share") || p.starts_with("/opt")
}

fn is_forbidden_extended_sys_path(p: &Path) -> bool {
    is_forbidden_sys_path(p) && !is_extended_ro_sys_path(p)
}

fn expand_user_path(raw: &str) -> PathBuf {
    let clean = raw.trim().trim_matches(|c| c == '"' || c == char::from(39));
    if clean == "~" {
        dirs::home_dir().unwrap_or_else(|| PathBuf::from(clean))
    } else if let Some(rest) = clean.strip_prefix("~/") {
        dirs::home_dir().map(|h| h.join(rest)).unwrap_or_else(|| PathBuf::from(clean))
    } else {
        PathBuf::from(clean)
    }
}

fn validate_external_workspace_path(raw: &str, app_root: &Path) -> std::result::Result<PathBuf, String> {
    let p = expand_user_path(raw);
    if !p.is_absolute() || !p.is_dir() {
        return Err("Folder does not exist or is not an absolute directory".into());
    }
    let canon = p.canonicalize().map_err(|e| e.to_string())?;
    if canon == Path::new("/") || is_forbidden_sys_path(&canon) {
        return Err("Cannot use root or system directory as workspace".into());
    }
    if dirs::home_dir().and_then(|h| h.canonicalize().ok()).is_some_and(|h| canon == h) {
        return Err("Pick a subfolder instead of your entire home directory".into());
    }
    if let Ok(ar) = app_root.canonicalize() {
        if canon == ar || canon == ar.join("projects") || canon.starts_with(ar.join("projects")) {
            return Err("Folder is inside rs-agent internals; create a normal workspace instead".into());
        }
    }
    Ok(canon)
}

fn is_sensitive_home_dir(canon: &Path) -> bool {
    let Some(home) = dirs::home_dir().and_then(|h| h.canonicalize().ok()) else {
        return false;
    };
    if canon == home {
        return true;
    }
    [".ssh", ".gnupg", ".aws", ".kube", ".docker"].iter().any(|d| canon.starts_with(home.join(d)))
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum RootScope {
    Standard,
    Extended,
}

fn validate_extra_root_path_with_scope(raw: &str, scope: RootScope) -> std::result::Result<PathBuf, String> {
    let p = expand_user_path(raw);
    if !p.is_absolute() || !p.is_dir() {
        return Err("Folder does not exist or is not an absolute directory".into());
    }
    let canon = p.canonicalize().map_err(|e| e.to_string())?;
    let forbidden = match scope {
        RootScope::Standard => is_forbidden_sys_path(&canon),
        RootScope::Extended => is_forbidden_extended_sys_path(&canon),
    };
    if canon == Path::new("/") || forbidden {
        return Err("Cannot grant root or system directory".into());
    }
    if is_sensitive_home_dir(&canon) {
        return Err("Cannot grant home root or credential directory (.ssh, .gnupg, .aws, .kube, .docker)".into());
    }
    Ok(canon)
}

#[cfg(test)]
fn validate_extra_root_path(raw: &str) -> std::result::Result<PathBuf, String> {
    validate_extra_root_path_with_scope(raw, RootScope::Standard)
}

fn sanitize_label(raw: &str) -> Option<String> {
    let s = raw.trim();
    if s.is_empty() || s.len() > 24 || s.chars().any(|c| c.is_control()) {
        return None;
    }
    Some(s.to_string())
}

fn sanitize_hidden_projects(raw: &[Value]) -> Vec<String> {
    let mut out: Vec<String> =
        raw.iter().filter_map(|v| v.as_str()).filter(|s| is_valid_slug(s)).map(ToString::to_string).collect();
    out.sort();
    out.dedup();
    out
}

fn sanitize_project_labels(obj: &serde_json::Map<String, Value>) -> HashMap<String, Vec<String>> {
    let mut out = HashMap::new();
    for (proj, val) in obj {
        if !is_valid_slug(proj) {
            continue;
        }
        let mut labels = Vec::new();
        if let Some(arr) = val.as_array() {
            for item in arr {
                if let Some(clean) = item.as_str().and_then(sanitize_label) {
                    if !labels.contains(&clean) && labels.len() < 8 {
                        labels.push(clean);
                    }
                }
            }
        }
        if !labels.is_empty() {
            out.insert(proj.clone(), labels);
        }
    }
    out
}

fn sanitize_project_names(obj: &serde_json::Map<String, Value>) -> HashMap<String, String> {
    let mut out = HashMap::new();
    for (proj, val) in obj {
        if !is_valid_slug(proj) {
            continue;
        }
        if let Some(raw) = val.as_str() {
            let s = raw.trim();
            if !s.is_empty() && s != proj && s.chars().count() <= 36 && !s.chars().any(|c| c.is_control()) {
                out.insert(proj.clone(), s.to_string());
            }
        }
    }
    out
}

fn sanitize_project_descriptions(obj: &serde_json::Map<String, Value>) -> HashMap<String, String> {
    let mut out = HashMap::new();
    for (proj, val) in obj {
        if !is_valid_slug(proj) {
            continue;
        }
        if let Some(raw) = val.as_str() {
            let s = raw.trim();
            if !s.is_empty() && s.chars().count() <= 100 && !s.chars().any(char::is_control) {
                out.insert(proj.clone(), s.to_string());
            }
        }
    }
    out
}

const CHAT_BOT_MASK: u16 = 0x8010;

fn default_bot_mask(name: &str) -> u16 {
    if name == "chat" || name == "chatbot" {
        return CHAT_BOT_MASK;
    }
    let mut h: u32 = 2166136261;
    for b in name.bytes() {
        h = (h ^ (b as u32)).wrapping_mul(16777619);
    }
    ((h as u16) & 0x7fff) | (1 << 4)
}

fn botpack_path(root: &Path) -> PathBuf {
    root.join("plugins/railbot/botpack.json")
}

fn is_safe_viewbox(s: &str) -> bool {
    let t = s.trim();
    if t.is_empty() || t.len() > 32 || !t.bytes().all(|b| b.is_ascii_digit() || b == b' ') {
        return false;
    }
    let nums: Vec<u32> = t.split_whitespace().filter_map(|p| p.parse().ok()).collect();
    nums.len() == 4 && nums[2] > 0 && nums[3] > 0
}

fn is_safe_svg_path(s: &str) -> bool {
    let t = s.trim();
    !t.is_empty()
        && t.len() <= 4096
        && t.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b' ' | b'.' | b',' | b'+' | b'-'))
}

fn resolve_botpack_urls(raw: &str) -> Result<Vec<String>, String> {
    let t = raw.trim().trim_end_matches('/');
    let rest = t.strip_prefix("https://").ok_or_else(|| "URL must start with https://".to_string())?;
    let host_part = rest.split('/').next().unwrap_or("");
    let host = host_part.split(':').next().unwrap_or("").to_ascii_lowercase();
    if host.is_empty()
        || host_part.contains('@')
        || host == "localhost"
        || host.starts_with("127.")
        || host.starts_with("10.")
        || host.starts_with("192.168.")
        || host.starts_with("169.254.")
        || host == "0.0.0.0"
        || host.contains('[')
        || (host.starts_with("172.")
            && host.split('.').nth(1).and_then(|o| o.parse::<u8>().ok()).is_some_and(|n| (16..=31).contains(&n)))
    {
        return Err("Invalid or private host".into());
    }
    if host == "github.com" {
        let segs: Vec<&str> = rest.split('/').skip(1).filter(|s| !s.is_empty()).collect();
        if segs.len() == 2 {
            let repo = segs[1].strip_suffix(".git").unwrap_or(segs[1]);
            return Ok(vec![
                format!("https://raw.githubusercontent.com/{}/{}/main/botpack.json", segs[0], repo),
                format!("https://raw.githubusercontent.com/{}/{}/master/botpack.json", segs[0], repo),
            ]);
        }
        if segs.len() >= 5 && segs[2] == "blob" {
            return Ok(vec![format!(
                "https://raw.githubusercontent.com/{}/{}/{}",
                segs[0],
                segs[1],
                segs[3..].join("/")
            )]);
        }
    }
    Ok(vec![t.to_string()])
}

fn is_safe_bot_color(s: &str) -> bool {
    matches!(
        s,
        "hi" | "mid" | "lo" | "deep" | "cream" | "cream-lo" | "eye" | "glow" | "gold" | "gold-lo" | "ink" | "none"
    ) || (s.starts_with('#')
        && (s.len() == 4 || s.len() == 7)
        && s.as_bytes()[1..].iter().all(|b| b.is_ascii_hexdigit()))
}

fn parse_bot_layers(item: &Value, id: &str) -> Result<Option<Value>, String> {
    let Some(raw_layers) = item.get("layers") else {
        return Ok(None);
    };
    let arr = raw_layers.as_array().ok_or_else(|| format!("Invalid 'layers' array in '{id}'"))?;
    if arr.is_empty() || arr.len() > 16 {
        return Err(format!("Bot '{id}' layers must contain 1..=16 items"));
    }
    let mut out_layers = Vec::with_capacity(arr.len());
    for l in arr {
        let z = l.get("z").and_then(|x| x.as_f64()).unwrap_or(0.0);
        if !z.is_finite() || !(-32.0..=32.0).contains(&z) {
            return Err(format!("Invalid layer z in '{id}'"));
        }
        let shapes =
            l.get("shapes").and_then(|x| x.as_array()).ok_or_else(|| format!("Missing layer 'shapes' in '{id}'"))?;
        if shapes.is_empty() || shapes.len() > 24 {
            return Err(format!("Layer shapes in '{id}' must contain 1..=24 items"));
        }
        let mut out_shapes = Vec::with_capacity(shapes.len());
        for s in shapes {
            let d = s.get("d").and_then(|x| x.as_str()).unwrap_or("").trim();
            if !is_safe_svg_path(d) {
                return Err(format!("Invalid SVG layer path in '{id}'"));
            }
            let fill = s.get("fill").and_then(|x| x.as_str()).unwrap_or("mid").trim();
            if !is_safe_bot_color(fill) {
                return Err(format!("Invalid layer color '{fill}' in '{id}'"));
            }
            let mut sh = json!({ "d": d, "fill": fill });
            if let Some(op) = s.get("opacity").and_then(|x| x.as_f64()) {
                if !op.is_finite() || !(0.0..=1.0).contains(&op) {
                    return Err(format!("Invalid layer opacity in '{id}'"));
                }
                sh["opacity"] = json!(op);
            }
            if let Some(st) = s.get("stroke").and_then(|x| x.as_str()).map(str::trim) {
                if !st.is_empty() {
                    if !is_safe_bot_color(st) {
                        return Err(format!("Invalid layer stroke '{st}' in '{id}'"));
                    }
                    sh["stroke"] = Value::String(st.to_string());
                }
            }
            if let Some(sw) = s.get("sw").and_then(|x| x.as_f64()) {
                if !sw.is_finite() || !(0.1..=8.0).contains(&sw) {
                    return Err(format!("Invalid layer stroke width in '{id}'"));
                }
                sh["sw"] = json!(sw);
            }
            if let Some(sop) = s.get("strokeOpacity").and_then(|x| x.as_f64()) {
                if !sop.is_finite() || !(0.0..=1.0).contains(&sop) {
                    return Err(format!("Invalid layer strokeOpacity in '{id}'"));
                }
                sh["strokeOpacity"] = json!(sop);
            }
            out_shapes.push(sh);
        }
        out_layers.push(json!({ "z": z, "shapes": out_shapes }));
    }
    Ok(Some(Value::Array(out_layers)))
}

fn parse_botpack_json(raw: &str, url: Option<&str>) -> Result<(Value, Option<String>), String> {
    let v: Value = serde_json::from_str(raw).map_err(|_| "Invalid botpack JSON".to_string())?;
    let default_vb = v.get("viewBox").and_then(|x| x.as_str()).unwrap_or("0 0 16 16").trim();
    if !is_safe_viewbox(default_vb) {
        return Err("Invalid viewBox".into());
    }
    let (arr_owned, single_id): (Vec<Value>, Option<String>) = match v.get("bots").and_then(|x| x.as_array()) {
        Some(a) => (a.clone(), None),
        None if v.get("id").is_some() && (v.get("shell").is_some() || v.get("layers").is_some()) => {
            let sid = v.get("id").and_then(|x| x.as_str()).unwrap_or("").trim().to_string();
            (vec![v.clone()], Some(sid))
        }
        None => return Err("Missing 'bots' array or single bot 'id'/'shell'".into()),
    };
    if arr_owned.is_empty() || arr_owned.len() > 256 {
        return Err("Bot pack must contain 1..=256 bots".into());
    }
    let pack_name = v
        .get("name")
        .and_then(|x| x.as_str())
        .map(|s| s.trim().chars().take(48).collect::<String>())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "Bot Library".to_string());
    let mut seen = std::collections::HashSet::new();
    let mut bots = Vec::with_capacity(arr_owned.len());
    for item in &arr_owned {
        let id = item.get("id").and_then(|x| x.as_str()).unwrap_or("").trim();
        if !is_valid_slug(id) || id.len() > 48 || !seen.insert(id.to_string()) {
            return Err(format!("Invalid or duplicate bot id '{id}'"));
        }
        let vb = item.get("viewBox").and_then(|x| x.as_str()).unwrap_or(default_vb).trim();
        if !is_safe_viewbox(vb) {
            return Err(format!("Invalid viewBox in '{id}'"));
        }
        let layers = parse_bot_layers(item, id)?;
        let shell = item.get("shell").and_then(|x| x.as_str()).unwrap_or("").trim();
        if layers.is_none() && !is_safe_svg_path(shell) {
            return Err(format!("Invalid SVG shell path in '{id}'"));
        }
        if !shell.is_empty() && !is_safe_svg_path(shell) {
            return Err(format!("Invalid SVG shell path in '{id}'"));
        }
        let eyes = item.get("eyes").and_then(|x| x.as_str()).unwrap_or("").trim();
        if !eyes.is_empty() && !is_safe_svg_path(eyes) {
            return Err(format!("Invalid SVG eyes path in '{id}'"));
        }
        let crest = item.get("crest").and_then(|x| x.as_str()).unwrap_or("").trim();
        if !crest.is_empty() && !is_safe_svg_path(crest) {
            return Err(format!("Invalid SVG crest path in '{id}'"));
        }
        let bname = item
            .get("name")
            .and_then(|x| x.as_str())
            .map(|s| s.trim().chars().take(32).collect::<String>())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| id.to_string());
        let mut entry = json!({ "id": id, "name": bname, "viewBox": vb, "shell": shell, "eyes": eyes, "crest": crest });
        if item.get("fade").and_then(|x| x.as_bool()) == Some(true) {
            entry["fade"] = Value::Bool(true);
        }
        if let Some(ls) = layers {
            entry["layers"] = ls;
        }
        bots.push(entry);
    }
    let mut out = json!({ "name": pack_name, "viewBox": default_vb, "bots": bots });
    if let Some(u) = url.filter(|s| !s.trim().is_empty()) {
        out["url"] = Value::String(u.trim().to_string());
    }
    Ok((out, single_id))
}

fn load_botpack(path: &Path) -> Value {
    type BpCache = Option<(PathBuf, Option<std::time::SystemTime>, u64, Value)>;
    static CACHE: std::sync::OnceLock<std::sync::Mutex<BpCache>> = std::sync::OnceLock::new();
    let meta = fs::metadata(path).ok().map(|m| (m.modified().ok(), m.len()));
    let (mtime, len) = meta.unwrap_or((None, 0));
    let lock = CACHE.get_or_init(|| std::sync::Mutex::new(None));
    if let Ok(g) = lock.lock() {
        if let Some((ref cp, cm, cl, ref cv)) = *g {
            if cp == path && cm == mtime && cl == len {
                return cv.clone();
            }
        }
    }
    let val = if meta.is_some() {
        fs::read_to_string(path)
            .ok()
            .and_then(|raw| {
                parse_botpack_json(&raw, None).ok().map(|(mut v, _)| {
                    if let Ok(orig) = serde_json::from_str::<Value>(&raw) {
                        if let Some(u) = orig.get("url").and_then(|x| x.as_str()) {
                            v["url"] = Value::String(u.to_string());
                        }
                    }
                    v
                })
            })
            .unwrap_or(Value::Null)
    } else {
        Value::Null
    };
    if let Ok(mut g) = lock.lock() {
        *g = Some((path.to_path_buf(), mtime, len, val.clone()));
    }
    val
}

fn save_botpack_atomic(path: &Path, content: &str) -> Result<()> {
    atomic_write(path, content)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(path, fs::Permissions::from_mode(0o600));
    }
    Ok(())
}

fn parse_bot_val(raw: &str) -> Option<u16> {
    let hex = raw.strip_prefix("b:")?;
    if hex.is_empty() || hex.len() > 4 {
        return None;
    }
    u16::from_str_radix(hex, 16).ok().map(|n| n | (1 << 4))
}

#[cfg(test)]
fn sanitize_project_bots(
    obj: &serde_json::Map<String, Value>,
    projects_dir: &Path,
) -> Result<HashMap<String, String>, String> {
    sanitize_project_bots_with_ext(obj, projects_dir, &HashMap::new())
}

fn parse_bot_key(raw: &str) -> Option<(String, bool)> {
    if let Some(m) = parse_bot_val(raw) {
        return Some((format!("b:{m:04x}"), true));
    }
    let slug = raw.strip_prefix("p:")?;
    (is_valid_slug(slug) && slug.len() <= 48).then(|| (format!("p:{slug}"), false))
}

fn sanitize_project_bots_with_ext(
    obj: &serde_json::Map<String, Value>,
    projects_dir: &Path,
    ext_paths: &HashMap<String, String>,
) -> Result<HashMap<String, String>, String> {
    let mut parsed: Vec<(String, String, bool)> = Vec::new();
    for (proj, val) in obj {
        if !is_valid_slug(proj) {
            continue;
        }
        if let Some((key, is_hex)) = val.as_str().and_then(parse_bot_key) {
            parsed.push((proj.clone(), key, is_hex));
        }
    }
    let mut owners: HashMap<String, String> = HashMap::new();
    if parsed.iter().any(|(_, _, h)| *h) {
        if let Ok(rd) = fs::read_dir(projects_dir) {
            for ent in rd.flatten() {
                if !ent.path().is_dir() {
                    continue;
                }
                let Some(name) = ent.file_name().to_str().map(ToString::to_string) else { continue };
                if name.starts_with('.') || parsed.iter().any(|(p, _, _)| p == &name) {
                    continue;
                }
                owners.entry(format!("b:{:04x}", default_bot_mask(&name))).or_insert(name);
            }
        }
        for name in ext_paths.keys() {
            if is_valid_slug(name) && !parsed.iter().any(|(p, _, _)| p == name) {
                owners.entry(format!("b:{:04x}", default_bot_mask(name))).or_insert_with(|| name.clone());
            }
        }
    }
    let mut out = HashMap::new();
    for (proj, key, is_hex) in parsed {
        if is_hex {
            if let Some(prev) = owners.get(&key) {
                if prev != &proj {
                    return Err(format!("RailBot already used by '{prev}'"));
                }
            }
            owners.insert(key.clone(), proj.clone());
        }
        if !is_hex || key != format!("b:{:04x}", default_bot_mask(&proj)) {
            out.insert(proj, key);
        }
    }
    Ok(out)
}

fn sanitize_project_actions(obj: &serde_json::Map<String, Value>) -> HashMap<String, Vec<ActionItem>> {
    let mut out = HashMap::new();
    for (proj, val) in obj {
        if !is_valid_slug(proj) {
            continue;
        }
        let Some(arr) = val.as_array() else {
            continue;
        };
        let mut list: Vec<ActionItem> = Vec::new();
        for item in arr {
            let Some(cmd_raw) = item.get("cmd").and_then(|v| v.as_str()) else {
                continue;
            };
            let desc_raw = item.get("desc").and_then(|v| v.as_str()).unwrap_or("");
            let c = cmd_raw.trim();
            let d = desc_raw.trim();
            if !c.is_empty()
                && c.chars().count() <= 500
                && d.chars().count() <= 60
                && !c.chars().any(char::is_control)
                && !d.chars().any(char::is_control)
                && !list.iter().any(|x| x.cmd == c)
                && list.len() < 16
            {
                list.push(ActionItem { cmd: c.to_string(), desc: d.to_string() });
            }
        }
        out.insert(proj.clone(), list);
    }
    out
}

fn sanitize_project_security(obj: &serde_json::Map<String, Value>) -> HashMap<String, String> {
    let mut out = HashMap::new();
    for (proj, val) in obj {
        if is_valid_slug(proj) {
            if let Some(mode @ ("allow" | "edits" | "zero")) = val.as_str() {
                out.insert(proj.clone(), mode.into());
            }
        }
    }
    out
}

fn sanitize_project_roots(obj: &serde_json::Map<String, Value>) -> HashMap<String, Vec<String>> {
    let mut out = HashMap::new();
    for (proj, val) in obj {
        if !is_valid_slug(proj) {
            continue;
        }
        let Some(arr) = val.as_array() else {
            continue;
        };
        let mut list: Vec<String> = Vec::new();
        for item in arr {
            if let Some(raw) = item.as_str() {
                if let Ok(canon) = validate_extra_root_path_with_scope(raw, RootScope::Extended) {
                    let s = canon.display().to_string();
                    if !list.contains(&s) && list.len() < 16 {
                        list.push(s);
                    }
                }
            }
        }
        if !list.is_empty() {
            out.insert(proj.clone(), list);
        }
    }
    out
}

fn resolve_project_extra_roots(cfg: &RailConfig, project: &str) -> Vec<PathBuf> {
    cfg.project_roots
        .get(project)
        .map(|list| {
            list.iter().filter_map(|raw| validate_extra_root_path_with_scope(raw, RootScope::Extended).ok()).collect()
        })
        .unwrap_or_default()
}

fn resolve_sec_flags(cfg: &RailConfig, project: &str) -> (bool, bool) {
    match cfg.project_security.get(project).map(String::as_str) {
        Some("allow") => (true, true),
        Some("edits") => (true, false),
        Some("zero") => (false, false),
        _ => (true, true),
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RescueMode {
    Button,
    Auto,
    Guide,
    Judge,
}

fn parse_rescue_val(raw: &str) -> Option<(String, RescueMode)> {
    let t = raw.trim();
    let (mode, slug) = if let Some(s) = t.strip_prefix('?') {
        (RescueMode::Button, s.trim())
    } else if let Some(s) = t.strip_prefix('>') {
        (RescueMode::Guide, s.trim())
    } else if let Some(s) = t.strip_prefix('=') {
        (RescueMode::Judge, s.trim())
    } else {
        (RescueMode::Auto, t)
    };
    is_valid_slug(slug).then(|| (slug.to_string(), mode))
}

fn encode_rescue_val(target: &str, mode: RescueMode) -> String {
    match mode {
        RescueMode::Button => format!("?{target}"),
        RescueMode::Auto => target.to_string(),
        RescueMode::Guide => format!(">{target}"),
        RescueMode::Judge => format!("={target}"),
    }
}

fn peer_call_ui_item(
    target: &str,
    brief: &str,
    prefix: &str,
    res: std::result::Result<&PeerCallOutput, &str>,
) -> UiTurnItem {
    match res {
        Ok(out) => {
            let sum = if out.trace.is_empty() {
                format!("{prefix} · {}", out.provider_tag)
            } else {
                format!("{prefix} · {} · {} read(s)", out.provider_tag, out.trace.len())
            };
            let raw_tr = Some(if out.trace.is_empty() {
                format!("Model: {}", out.model_info)
            } else {
                format!("Model: {}\n{}", out.model_info, out.trace.join("\n"))
            });
            UiTurnItem {
                role: "peer_call".into(),
                name: Some(target.to_string()),
                brief: Some(brief.to_string()),
                ok: Some(true),
                summary: Some(sum),
                content: Some(out.synthesis.clone()),
                elapsed_s: Some(out.elapsed_s),
                raw: raw_tr,
                ..Default::default()
            }
        }
        Err(e) => UiTurnItem {
            role: "peer_call".into(),
            name: Some(target.to_string()),
            brief: Some(brief.to_string()),
            ok: Some(false),
            summary: Some(if e.contains("is not active in .env") { e.to_string() } else { format!("{prefix} failed") }),
            content: Some(e.to_string()),
            elapsed_s: Some(0.0),
            ..Default::default()
        },
    }
}

fn sanitize_project_rescue(
    obj: &serde_json::Map<String, Value>,
    root: &Path,
    cfg: &RailConfig,
) -> HashMap<String, String> {
    let mut out = HashMap::new();
    for (proj, val) in obj {
        if !is_valid_slug(proj) {
            continue;
        }
        if let Some((target, mode)) = val.as_str().and_then(parse_rescue_val) {
            if target != *proj && project_dir_in(root, cfg, &target).is_dir() {
                out.insert(proj.clone(), encode_rescue_val(&target, mode));
            }
        }
    }
    out
}

fn build_rescue_context(items: &[UiTurnItem]) -> String {
    let mut lines: Vec<String> = items
        .iter()
        .rev()
        .filter(|it| it.role == "tool_card")
        .take(4)
        .map(|it| {
            let tag = if it.ok == Some(true) { "ok" } else { "err" };
            format!(
                "- {}({}) [{}]: {}",
                it.name.as_deref().unwrap_or("tool"),
                it.brief.as_deref().unwrap_or(""),
                tag,
                it.summary.as_deref().unwrap_or("")
            )
        })
        .collect();
    lines.reverse();
    if lines.is_empty() {
        "Diagnose why the agent stalled and provide 1 concrete fix.".into()
    } else {
        format!(
            "Recent tool calls before stall:\n{}\n\nInspect the workspace read-only if needed, diagnose the root cause, and give 1 concrete step-by-step fix.",
            lines.join("\n")
        )
    }
}

fn norm_model_key(s: &str) -> String {
    let t = s.trim();
    let stripped = t.strip_suffix(".gguf").or_else(|| t.strip_suffix(".GGUF")).unwrap_or(t);
    stripped.replace(['-', '_', ' '], "").to_ascii_lowercase()
}

fn sanitize_model_projects(
    obj: &serde_json::Map<String, Value>,
    root: &Path,
    cfg: &RailConfig,
) -> HashMap<String, String> {
    let mut out = HashMap::new();
    for (model_raw, val) in obj {
        let m = model_raw.trim();
        let Some(proj) = val.as_str().map(str::trim) else { continue };
        if m.is_empty()
            || m.len() > 160
            || m.chars().any(char::is_control)
            || !is_valid_slug(proj)
            || matches!(proj, "chat" | "chatbot")
            || !project_dir_in(root, cfg, proj).is_dir()
        {
            continue;
        }
        out.insert(m.to_string(), proj.to_string());
    }
    out
}

fn sanitize_model_unlinked(raw: &[Value]) -> Vec<String> {
    let mut out: Vec<String> = raw
        .iter()
        .filter_map(|v| v.as_str())
        .filter(|s| is_valid_slug(s) && !matches!(*s, "chat" | "chatbot"))
        .map(ToString::to_string)
        .collect();
    out.sort();
    out.dedup();
    out
}

fn auto_match_project_for_model(root: &Path, cfg: &RailConfig, raw_model: &str) -> Option<(String, String)> {
    let m_norm = norm_model_key(raw_model).replace('.', "");
    if m_norm.len() < 3 {
        return None;
    }
    let profiles_dir = root.join("profiles");
    let hidden: HashSet<&str> = cfg.hidden_projects.iter().map(String::as_str).collect();
    let unlinked: HashSet<&str> = cfg.model_unlinked.iter().map(String::as_str).collect();

    let mut best: Option<(usize, String, String)> = None;
    let mut tie = false;

    for (name, p, _) in list_all_project_dirs(root, cfg) {
        if matches!(name.as_str(), "chat" | "chatbot")
            || hidden.contains(name.as_str())
            || unlinked.contains(name.as_str())
        {
            continue;
        }
        let ws_cfg = resolve_project_cfg(&profiles_dir, &p, &name);
        let desc = cfg
            .project_descriptions
            .get(&name)
            .cloned()
            .or_else(|| profile_tagline_in(&profiles_dir, &ws_cfg.profile_name))
            .unwrap_or_default();

        let mut score = 0usize;
        let mut matched_tok = String::new();
        let d_norm = norm_model_key(&desc).replace('.', "");
        if !d_norm.is_empty() && d_norm.contains(&m_norm) {
            score = m_norm.len() + 200;
            matched_tok = raw_model.trim().to_string();
        } else {
            for raw_w in desc.split_whitespace() {
                let w = raw_w.trim_matches(|c: char| !c.is_ascii_alphanumeric());
                if w.len() >= 4 && w.chars().any(|c| c.is_ascii_alphabetic()) && w.chars().any(|c| c.is_ascii_digit()) {
                    let w_norm = norm_model_key(w).replace('.', "");
                    if w_norm.len() >= 4
                        && (m_norm.contains(&w_norm) || w_norm.contains(&m_norm))
                        && w_norm.len() + 100 > score
                    {
                        score = w_norm.len() + 100;
                        matched_tok = w.to_string();
                    }
                }
            }
        }
        if score == 0 {
            let p_norm = norm_model_key(&name).replace('.', "");
            let prof_stem = ws_cfg.profile_name.split('/').next_back().unwrap_or(&ws_cfg.profile_name);
            let prof_norm = norm_model_key(prof_stem).replace('.', "");
            let parts: Vec<String> =
                name.split(['-', '_']).map(|t| t.to_ascii_lowercase()).filter(|t| t.len() >= 3).collect();
            if p_norm.len() >= 3 && m_norm.contains(&p_norm) {
                score = p_norm.len() + 20;
                matched_tok = name.clone();
            } else if prof_norm.len() >= 3 && m_norm.contains(&prof_norm) {
                score = prof_norm.len() + 10;
                matched_tok = prof_stem.to_string();
            } else if parts.len() > 1 && parts.iter().all(|t| m_norm.contains(t.as_str())) {
                score = parts.iter().map(String::len).sum();
                matched_tok = name.clone();
            }
        }
        if score > 0 {
            match best {
                Some((bs, _, _)) if score > bs => {
                    best = Some((score, name, matched_tok));
                    tie = false;
                }
                Some((bs, _, _)) if score == bs => {
                    tie = true;
                }
                None => {
                    best = Some((score, name, matched_tok));
                    tie = false;
                }
                _ => {}
            }
        }
    }
    if tie {
        None
    } else {
        best.map(|(_, p, tok)| (p, tok))
    }
}

fn resolve_project_for_model(root: &Path, cfg: &RailConfig, raw_model: &str) -> Option<String> {
    let m = raw_model.trim();
    if m.is_empty() || m.eq_ignore_ascii_case("local-model") || m.eq_ignore_ascii_case("default") {
        return None;
    }
    let hidden: HashSet<&str> = cfg.hidden_projects.iter().map(String::as_str).collect();
    let usable =
        |p: &str| !matches!(p, "chat" | "chatbot") && !hidden.contains(p) && project_dir_in(root, cfg, p).is_dir();

    if let Some(p) = cfg.model_projects.get(m).filter(|p| usable(p)) {
        return Some(p.clone());
    }
    if let Some((_, p)) = cfg.model_projects.iter().find(|(k, p)| k.eq_ignore_ascii_case(m) && usable(p)) {
        return Some(p.clone());
    }
    let m_norm = norm_model_key(m);
    let mut best: Option<(usize, String)> = None;
    for (k, p) in &cfg.model_projects {
        if !usable(p) {
            continue;
        }
        let k_norm = norm_model_key(k);
        if !k_norm.is_empty() && (m_norm == k_norm || m_norm.contains(&k_norm) || k_norm.contains(&m_norm)) {
            let score = k_norm.len();
            if best.as_ref().is_none_or(|(len, _)| score > *len) {
                best = Some((score, p.clone()));
            }
        }
    }
    best.map(|(_, p)| p).or_else(|| auto_match_project_for_model(root, cfg, m).map(|(p, _)| p))
}

async fn maybe_switch_project_for_model(app: &AppRuntime, cur_model: &str) {
    let changed = {
        let mut lm = app.last_model.lock().await;
        let ch = lm.as_deref().is_some_and(|prev| prev != cur_model);
        *lm = Some(cur_model.to_string());
        ch
    };
    if !changed {
        return;
    }
    let root_m = app.root.clone();
    let model_c = cur_model.to_string();
    if let Ok(Some(proj)) = tokio::task::spawn_blocking(move || {
        let rcfg = RailConfig::load(&root_m.join("plugins/railbot/config.json"));
        resolve_project_for_model(&root_m, &rcfg, &model_c)
    })
    .await
    {
        set_last_project(&app.root, &proj);
        *app.active_project.lock().await = proj;
    }
}

fn is_valid_provider_slot(slot: &str) -> bool {
    matches!(slot, "DEFAULT" | "LOCAL" | "CUSTOM")
        || DIRECT_PROVIDERS.iter().any(|&(pfx, _, _, _)| pfx == slot)
        || slot.strip_prefix("CUSTOM").and_then(|n| n.parse::<u8>().ok()).is_some_and(|n| (1..=9).contains(&n))
}

fn effective_project_provider(root: &Path, cfg: &RailConfig, project: &str, prof_name: &str) -> Option<String> {
    match cfg.project_providers.get(project).map(String::as_str) {
        Some("DEFAULT") => None,
        Some(s) if !s.is_empty() => Some(s.to_string()),
        _ => find_profile_text_in(&root.join("profiles"), prof_name).as_deref().and_then(parse_profile_provider_raw),
    }
}

#[cfg(test)]
fn sanitize_project_providers(obj: &serde_json::Map<String, Value>, root: &Path) -> HashMap<String, String> {
    sanitize_project_providers_with_cfg(obj, root, &RailConfig::default())
}

fn sanitize_project_providers_with_cfg(
    obj: &serde_json::Map<String, Value>,
    root: &Path,
    cfg: &RailConfig,
) -> HashMap<String, String> {
    let mut out = HashMap::new();
    for (proj, val) in obj {
        if !is_valid_slug(proj) {
            continue;
        }
        let raw = val.as_str().unwrap_or("").trim().to_ascii_uppercase();
        if raw.is_empty() || raw == "DEFAULT" {
            let proj_dir = project_dir_in(root, cfg, proj);
            let prof = resolve_project_cfg(&root.join("profiles"), &proj_dir, proj).profile_name;
            let has_fm = find_profile_text_in(&root.join("profiles"), &prof)
                .as_deref()
                .and_then(parse_profile_provider_raw)
                .is_some();
            if has_fm {
                out.insert(proj.clone(), "DEFAULT".into());
            }
        } else if is_valid_provider_slot(&raw) {
            out.insert(proj.clone(), raw);
        }
    }
    out
}

#[cfg(test)]
fn sanitize_project_collabs(obj: &serde_json::Map<String, Value>, root: &Path) -> HashMap<String, Vec<String>> {
    sanitize_project_collabs_with_cfg(obj, root, &RailConfig::default())
}

fn active_project_collabs(root: &Path, cfg: &RailConfig) -> HashMap<String, Vec<String>> {
    let is_active =
        |slug: &str| !cfg.hidden_projects.iter().any(|h| h == slug) && project_dir_in(root, cfg, slug).is_dir();
    cfg.project_collabs
        .iter()
        .filter(|(proj, _)| is_active(proj))
        .filter_map(|(proj, targets)| {
            let was_empty = targets.is_empty();
            let kept: Vec<String> = targets.iter().filter(|t| *t != proj && is_active(t)).cloned().collect();
            (!kept.is_empty() || was_empty).then(|| (proj.clone(), kept))
        })
        .collect()
}

fn sanitize_project_collabs_with_cfg(
    obj: &serde_json::Map<String, Value>,
    root: &Path,
    cfg: &RailConfig,
) -> HashMap<String, Vec<String>> {
    let mut out = HashMap::new();
    for (proj, val) in obj {
        if !is_valid_slug(proj) || !project_dir_in(root, cfg, proj).is_dir() {
            continue;
        }
        let mut list = Vec::new();
        if let Some(arr) = val.as_array() {
            for item in arr {
                if let Some(s) = item.as_str().map(str::trim) {
                    if is_valid_slug(s)
                        && s != proj
                        && project_dir_in(root, cfg, s).is_dir()
                        && !list.contains(&s.to_string())
                        && list.len() < 8
                    {
                        list.push(s.to_string());
                    }
                }
            }
        }
        if !list.is_empty() {
            out.insert(proj.clone(), list);
        } else {
            let proj_dir = project_dir_in(root, cfg, proj);
            let prof = resolve_project_cfg(&root.join("profiles"), &proj_dir, proj).profile_name;
            let has_fm = find_profile_text_in(&root.join("profiles"), &prof)
                .is_some_and(|r| !parse_profile_collab_raw(&r, proj).0.is_empty());
            if has_fm {
                out.insert(proj.clone(), Vec::new());
            }
        }
    }
    out
}

fn find_profile_text_in(profiles_dir: &Path, profile_name: &str) -> Option<String> {
    if profile_name.starts_with('/') || profile_name.split('/').any(|c| c == "..") {
        return None;
    }
    let direct = profiles_dir.join(format!("{profile_name}.md"));
    if direct.is_file() {
        return fs::read_to_string(&direct).ok();
    }
    let stem = profile_name.split('/').next_back().unwrap_or(profile_name);
    let stem_norm = stem.replace(['-', '_'], "").to_ascii_lowercase();
    if let Ok(rd) = fs::read_dir(profiles_dir) {
        for ent in rd.flatten() {
            let p = ent.path();
            if p.is_dir() && !ent.file_name().to_string_lossy().starts_with('.') {
                let sub = p.join(format!("{stem}.md"));
                if sub.is_file() {
                    return fs::read_to_string(&sub).ok();
                }
            } else if p.extension().and_then(|e| e.to_str()) == Some("md") {
                if let Some(s) = p.file_stem().and_then(|x| x.to_str()) {
                    if s.replace(['-', '_'], "").to_ascii_lowercase() == stem_norm {
                        return fs::read_to_string(&p).ok();
                    }
                }
            }
        }
    }
    None
}

fn split_frontmatter(raw: &str) -> (Vec<(&str, &str)>, &str) {
    let mut lines = raw.split_inclusive('\n');
    let Some(first) = lines.next() else {
        return (Vec::new(), raw);
    };
    if first.trim() != "---" {
        return (Vec::new(), raw);
    }
    let mut kv = Vec::new();
    let mut consumed = first.len();
    for line in lines {
        consumed += line.len();
        let t = line.trim();
        if t == "---" {
            return (kv, &raw[consumed..]);
        }
        if let Some((k, v)) = t.split_once(':') {
            kv.push((k.trim(), strip_inline_comment(v.trim())));
        }
    }
    (Vec::new(), raw)
}

fn profile_tagline_in(profiles_dir: &Path, prof_name: &str) -> Option<String> {
    let raw = find_profile_text_in(profiles_dir, prof_name)?;
    let (fm, _) = split_frontmatter(&raw);
    let picked = fm.into_iter().find_map(|(k, v)| {
        matches!(k, "tagline" | "description").then(|| v.trim_matches(['"', '\'', ' '])).filter(|s| !s.is_empty())
    })?;
    let first = picked
        .split_once(". ")
        .filter(|(head, _)| head.chars().count() >= 16)
        .map(|(head, _)| head)
        .unwrap_or(picked)
        .trim()
        .trim_end_matches('.');
    Some(truncate_chars(first, 84))
}

fn derive_auto_labels_in(root: &Path, cfg: &RailConfig, project: &str, prof_name: &str) -> Vec<String> {
    if project == "chat" {
        return Vec::new();
    }
    let Some(raw) = find_profile_text_in(&root.join("profiles"), prof_name) else {
        return Vec::new();
    };
    let (fm, _) = split_frontmatter(&raw);
    for (k, v) in &fm {
        if matches!(*k, "label" | "labels") {
            let mut list = Vec::new();
            for item in v.trim_matches(['[', ']']).split(',') {
                if let Some(lbl) = sanitize_label(item.trim_matches(['\"', '\'', ' '])) {
                    if !list.contains(&lbl) && list.len() < 8 {
                        list.push(lbl);
                    }
                }
            }
            if !list.is_empty() {
                return list;
            }
        }
    }
    let prof = Profile::parse(&raw);
    let mut list = Vec::new();
    if !prof.mcp_servers.is_empty() {
        list.push("mcp".into());
    } else {
        let is_cloud_provider = cfg
            .project_providers
            .get(project)
            .map(String::as_str)
            .or_else(|| fm.iter().find(|(k, _)| *k == "provider").map(|(_, v)| v.trim().trim_matches(['"', '\''])))
            .map(|p| {
                let u = p.trim().to_ascii_uppercase();
                !u.is_empty() && u != "LOCAL"
            })
            .unwrap_or(false);
        match prof.tier {
            ToolTier::PureBash => list.push("purebash".into()),
            ToolTier::Core4 => list.push("cloud".into()),
            ToolTier::Smol => list.push(if is_cloud_provider { "cloud" } else { "local" }.into()),
        }
    }
    if is_call_linked(root, cfg, project, prof_name) && !list.contains(&"railbot".to_string()) && list.len() < 8 {
        list.push("railbot".into());
    }
    list
}

fn project_collabs_with_cfg(root: &Path, cfg: &RailConfig, project: &str, prof_name: &str) -> Vec<String> {
    let fm_collabs = find_profile_text_in(&root.join("profiles"), prof_name)
        .as_deref()
        .map(|r| parse_profile_collab_raw(r, project).0)
        .unwrap_or_default();
    cfg.project_collabs
        .get(project)
        .cloned()
        .unwrap_or(fm_collabs)
        .into_iter()
        .filter(|s| s != project && project_dir_in(root, cfg, s).is_dir())
        .collect()
}

fn is_inbound_call_linked(root: &Path, cfg: &RailConfig, project: &str) -> bool {
    let profiles_dir = root.join("profiles");
    list_all_project_dirs(root, cfg).into_iter().any(|(other, dir, _)| {
        if other == project || other == "chat" {
            return false;
        }
        let other_prof = resolve_project_cfg(&profiles_dir, &dir, &other).profile_name;
        project_collabs_with_cfg(root, cfg, &other, &other_prof).iter().any(|c| c == project)
    })
}

fn is_call_linked(root: &Path, cfg: &RailConfig, project: &str, prof_name: &str) -> bool {
    !project_collabs_with_cfg(root, cfg, project, prof_name).is_empty() || is_inbound_call_linked(root, cfg, project)
}

fn apply_auto_labels(root: &Path, cfg: &mut RailConfig) -> usize {
    let mut added = 0;
    for (name, p, _) in list_all_project_dirs(root, cfg) {
        if name == "chat" {
            continue;
        }
        let allow_refresh = cfg
            .project_labels
            .get(&name)
            .map(|cur| {
                !cur.is_empty()
                    && cur.iter().all(|l| {
                        matches!(
                            l.as_str(),
                            "mcp" | "purebash" | "cloud" | "local" | "microbot" | "rs-bot" | "rsbot" | "railbot"
                        )
                    })
            })
            .unwrap_or(true);
        if !allow_refresh {
            continue;
        }
        let ws_cfg = resolve_project_cfg(&root.join("profiles"), &p, &name);
        let prof_name = ws_cfg.profile_name.as_str();
        let labels = derive_auto_labels_in(root, cfg, &name, prof_name);
        if !labels.is_empty() && cfg.project_labels.get(&name) != Some(&labels) {
            cfg.project_labels.insert(name, labels);
            added += 1;
        }
    }
    added
}

#[derive(Clone, Serialize, Deserialize)]
struct DiffLine {
    kind: String,
    num: usize,
    text: String,
}

#[derive(Clone, Serialize, Deserialize)]
struct DiffPayload {
    adds: usize,
    rems: usize,
    lines: Vec<DiffLine>,
}

#[derive(Clone, Default, Serialize, Deserialize)]
struct UiTurnItem {
    role: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    content: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    images: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    reasoning: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    brief: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    ok: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    summary: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    elapsed_s: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    diff: Option<DiffPayload>,
    #[serde(skip_serializing_if = "Option::is_none")]
    raw: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    served_model: Option<String>,
}

fn compute_turn_metrics(
    prompt_tokens: usize,
    raw_completion: usize,
    raw_reasoning: usize,
    total_tokens: usize,
    predicted_tps: Option<f64>,
    decode_secs: Option<f64>,
    reply: &str,
    opt_reasoning: Option<&str>,
    llm_elapsed: f64,
) -> (usize, usize, f64) {
    let est_reasoning = opt_reasoning.map(|r| (r.chars().count() / 4).max(1)).unwrap_or(0);
    let (completion_tokens, reasoning_tokens) = if raw_completion > 0 {
        if total_tokens > prompt_tokens + raw_completion {
            // Provider excluded thinking from completion_tokens (e.g. Gemini)
            let hidden = total_tokens - prompt_tokens - raw_completion;
            (raw_completion, raw_reasoning.max(hidden))
        } else {
            // OpenAI / OpenRouter / llama.cpp: completion_tokens already includes reasoning_tokens
            let r = if raw_reasoning > 0 { raw_reasoning } else { est_reasoning.min(raw_completion) };
            (raw_completion.saturating_sub(r), r)
        }
    } else {
        let vis = (reply.chars().count() / 4).max(usize::from(!reply.is_empty()));
        let r = if raw_reasoning > 0 { raw_reasoning } else { est_reasoning };
        (vis, r)
    };

    let gen_toks = completion_tokens + reasoning_tokens;
    let tps = if let Some(hw_tps) = predicted_tps {
        hw_tps
    } else if opt_reasoning.is_none() && reasoning_tokens > 0 {
        // Hidden thinking occurred before first visible delta; use full turn elapsed
        if llm_elapsed > 0.01 {
            gen_toks as f64 / llm_elapsed
        } else {
            0.0
        }
    } else if let Some(dec_s) = decode_secs.filter(|&d| d >= 0.08 && gen_toks >= 8) {
        gen_toks as f64 / dec_s
    } else if llm_elapsed > 0.01 {
        gen_toks as f64 / llm_elapsed
    } else {
        0.0
    };

    (completion_tokens, reasoning_tokens, tps)
}

#[derive(Clone, Serialize, Deserialize)]
struct TurnStats {
    prompt_tokens: usize,
    completion_tokens: usize,
    reasoning_tokens: usize,
    cached_tokens: usize,
    elapsed_s: f64,
    tps: f64,
}

fn rail_hud_summary(prof: &Profile, is_agent: bool) -> String {
    if !is_agent {
        return String::new();
    }
    let mut parts = Vec::new();
    if prof.delegate {
        parts.push("del".to_string());
    }
    if !prof.mcp_servers.is_empty() {
        parts.push("mcp".to_string());
    }
    parts.join(" · ")
}

fn reasoning_to_string(r: &Option<ReasoningSetting>) -> String {
    match r {
        Some(ReasoningSetting::Tokens(n)) => n.to_string(),
        Some(ReasoningSetting::Tier(t)) => t.clone(),
        None => String::new(),
    }
}

struct SessionState {
    project_name: String,
    workspace: PathBuf,
    profile_name: String,
    is_agent: bool,
    adapters: bool,
    delegate: bool,
    tier: ToolTier,
    mcp_servers: Vec<String>,
    mcp_tools: Vec<String>,
    ctx_override: Option<usize>,
    hud_summary: String,
    reasoning: Option<ReasoningSetting>,
    profile_reasoning: Option<ReasoningSetting>,
    active_skills: Vec<String>,
    llm_history: Vec<ChatMessage>,
    ui_history: Vec<UiTurnItem>,
    last_stats: Option<TurnStats>,
    cancel_flag: Arc<AtomicBool>,
    generation: u64,
}

struct AppRuntime {
    root: PathBuf,
    sessions: Mutex<HashMap<String, SessionState>>,
    active_project: Mutex<String>,
    pending_perms: Mutex<HashMap<u64, oneshot::Sender<bool>>>,
    next_perm_id: AtomicU64,
    active_clients: AtomicUsize,
    client_seq: AtomicU64,
    http: reqwest::Client,
    last_model: Mutex<Option<String>>,
    voice_tx: tokio::sync::broadcast::Sender<String>,
    voice_enabled: std::sync::atomic::AtomicBool,
    voice_token: std::sync::OnceLock<String>,
    dispatch_running: Mutex<HashSet<String>>,
    dispatch_io_lock: Mutex<()>,
}

impl AppRuntime {
    fn new() -> Self {
        let root = dirs::home_dir().map(|h| h.join(".config/rs-agent")).unwrap_or_else(|| PathBuf::from("."));
        Self::new_in(root)
    }

    fn new_in(root: PathBuf) -> Self {
        let rcfg = RailConfig::load(&root.join("plugins/railbot/config.json"));
        let (voice_tx, _) = tokio::sync::broadcast::channel(16);
        let initial = rcfg
            .last_project
            .as_ref()
            .filter(|p| {
                is_valid_slug(p) && !rcfg.hidden_projects.contains(p) && project_dir_in(&root, &rcfg, p).is_dir()
            })
            .cloned()
            .unwrap_or_else(|| "chat".into());
        let http = reqwest::Client::builder()
            .timeout(std::time::Duration::from_secs(12))
            .user_agent("railbot")
            .build()
            .unwrap_or_default();
        Self {
            root,
            sessions: Mutex::new(HashMap::new()),
            active_project: Mutex::new(initial),
            pending_perms: Mutex::new(HashMap::new()),
            next_perm_id: AtomicU64::new(1),
            active_clients: AtomicUsize::new(0),
            client_seq: AtomicU64::new(0),
            http,
            last_model: Mutex::new(None),
            voice_tx,
            voice_enabled: std::sync::atomic::AtomicBool::new(rcfg.voice_enabled),
            voice_token: std::sync::OnceLock::new(),
            dispatch_running: Mutex::new(HashSet::new()),
            dispatch_io_lock: Mutex::new(()),
        }
    }

    fn voice_token(&self) -> &str {
        self.voice_token.get_or_init(|| get_or_create_voice_token(&self.root))
    }

    fn load_or_init_session(&self, project: &str) -> SessionState {
        let rcfg = RailConfig::load(&self.root.join("plugins/railbot/config.json"));
        let proj_dir = project_dir_in(&self.root, &rcfg, project);
        let _ = fs::create_dir_all(&proj_dir);
        let mut cfg = resolve_project_cfg(&self.root.join("profiles"), &proj_dir, project);
        let is_agent = cfg.is_agent;

        let saved = state::load_workspace_session(&proj_dir);
        let active_skills: Vec<String> =
            saved.active_skills.into_iter().filter(|sk| Skill::load(sk).is_some()).take(3).collect();
        let loaded_prof = Profile::load(&cfg.profile_name);
        let profile_missing = loaded_prof.is_none();
        let prof = loaded_prof.unwrap_or_else(|| Profile::parse("ROLE: Assistant."));
        if is_agent && !proj_dir.join(".rs/config.json").is_file() {
            cfg.tier = prof.tier.clone();
            cfg.adapters = prof.adapters;
            cfg.delegate = prof.delegate;
            let _ = cfg.save(&proj_dir);
        }
        // Omit profile label in header only when its .md file is missing on disk.
        if profile_missing {
            cfg.profile_name.clear();
        }
        let hud_summary = rail_hud_summary(&prof, cfg.is_agent);
        set_profile_max_tokens(prof.ctx);
        let sys = build_system_prompt(&prof, &proj_dir, cfg.is_agent, &active_skills);
        let final_reasoning = resolve_reasoning(saved.reasoning.as_deref(), &prof.reasoning_budget);

        let mut llm_history = vec![ChatMessage::system(sys)];
        llm_history.extend(saved.messages.clone());
        let ui_history: Vec<UiTurnItem> = saved
            .ui_history
            .and_then(|v| serde_json::from_value(v).ok())
            .unwrap_or_else(|| ui_items_from_messages(&saved.messages));
        let last_stats: Option<TurnStats> = saved.last_stats.and_then(|v| serde_json::from_value(v).ok());

        SessionState {
            project_name: project.into(),
            workspace: proj_dir,
            profile_name: cfg.profile_name,
            is_agent: cfg.is_agent,
            adapters: prof.adapters,
            delegate: prof.delegate,
            tier: prof.tier,
            mcp_servers: prof.mcp_servers,
            mcp_tools: prof.mcp_tools,
            ctx_override: prof.ctx,
            hud_summary,
            reasoning: final_reasoning,
            profile_reasoning: prof.reasoning_budget,
            active_skills,
            llm_history,
            ui_history,
            last_stats,
            cancel_flag: Arc::new(AtomicBool::new(false)),
            generation: 0,
        }
    }
}

fn is_protected_delete_path(rel: &str, target: &Path, root: &Path) -> bool {
    if rel.is_empty() || rel.split(['/', '\\']).any(|s| s == ".git" || s == ".env") {
        return true;
    }
    let is_core_rs = |p: &Path| {
        p == Path::new(".rs/config.json") || p == Path::new(".rs/memory.md") || p == Path::new(".rs/goal.json")
    };
    if target.strip_prefix(root).is_ok_and(is_core_rs) {
        return true;
    }
    if let (Ok(canon_t), Ok(canon_r)) = (target.canonicalize(), root.canonicalize()) {
        if canon_t.strip_prefix(&canon_r).is_ok_and(is_core_rs) {
            return true;
        }
    }
    false
}

fn goal_read_only_tools(tools_opt: Option<&Value>) -> Option<Value> {
    let arr = tools_opt.and_then(|v| v.as_array())?;
    let filtered: Vec<Value> = arr
        .iter()
        .filter(|t| {
            t.get("function").and_then(|f| f.get("name")).and_then(|n| n.as_str()).is_some_and(tools::is_read_only_tool)
        })
        .cloned()
        .collect();
    (!filtered.is_empty()).then_some(Value::Array(filtered))
}

fn finish_denied_batch(history: &mut Vec<ChatMessage>, calls: &[Value], denied_idx: usize, denied_msg: &str) {
    let cid = calls[denied_idx]["id"].as_str().unwrap_or("call_0").to_string();
    history.push(ChatMessage::tool_response(cid, format!("[denied] {denied_msg}")));
    for rem in &calls[denied_idx + 1..] {
        history.push(ChatMessage::tool_response(rem["id"].as_str().unwrap_or("call_0").into(), "[Cancelled]".into()));
    }
}

#[inline]
fn next_stall_count(cur: u8, round_progress: bool) -> u8 {
    if round_progress {
        0
    } else {
        cur.saturating_add(1)
    }
}

#[inline]
fn round_limit_note(is_agent: bool, exited_early: bool, cancelled: bool, max_rounds: usize) -> Option<String> {
    (is_agent && !exited_early && !cancelled && max_rounds < usize::MAX)
        .then(|| format!("Stopped: reached {max_rounds} step limit (`AI_MAX_AGENT_ROUNDS`)."))
}

fn strip_sub_prefix(raw: &str) -> Option<&str> {
    for pfx in ["/sub", "/delegate"] {
        if let Some(rest) = raw.strip_prefix(pfx) {
            if rest.starts_with(char::is_whitespace) {
                let goal = rest.trim();
                if !goal.is_empty() {
                    return Some(goal);
                }
            }
        }
    }
    None
}

fn is_valid_slug(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 48
        && name != "."
        && name != ".."
        && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
}

fn is_chat_profile(name: &str) -> bool {
    name.trim_end_matches(".md") == "chat"
}

fn resolve_project_cfg(profiles_dir: &Path, proj_dir: &Path, project: &str) -> WorkspaceConfig {
    let has_cfg_file = proj_dir.join(".rs/config.json").is_file();
    let mut cfg = WorkspaceConfig::load_or_default(proj_dir);

    let is_chat_slug = project == "chat"
        || project.starts_with("chat-")
        || project.starts_with("chat_")
        || project.starts_with("chatbot")
        || (project.starts_with("chat") && project.as_bytes().get(4).is_some_and(u8::is_ascii_digit));

    if project == "chat" || (has_cfg_file && is_chat_profile(&cfg.profile_name)) || (!has_cfg_file && is_chat_slug) {
        cfg.is_agent = false;
        cfg.profile_name = "chat".into();
        return cfg;
    }

    cfg.is_agent = true;
    let prof_exists = |name: &str| find_profile_text_in(profiles_dir, name).is_some() || Profile::load(name).is_some();
    if is_chat_profile(&cfg.profile_name) || !prof_exists(&cfg.profile_name) {
        if prof_exists(project) {
            cfg.profile_name = project.into();
        } else {
            let avail = Profile::list_available();
            if let Some(first) = Profile::find_workspace_candidates(project, &avail).first() {
                cfg.profile_name = first.clone();
            } else {
                cfg.profile_name.clear();
            }
        }
    }
    cfg
}

fn atomic_write(path: &Path, content: &str) -> Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp = path.with_extension(format!("tmp.{}.{seq}", std::process::id()));
    let mut opts = fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut opts, 0o600);
    std::io::Write::write_all(&mut opts.open(&tmp)?, content.as_bytes())?;
    fs::rename(&tmp, path)?;
    Ok(())
}

fn url_decode(s: &str) -> String {
    let mut bytes = Vec::with_capacity(s.len());
    let raw = s.as_bytes();
    let mut i = 0;
    while i < raw.len() {
        if raw[i] == b'%' && i + 2 < raw.len() {
            if let Ok(hex) = std::str::from_utf8(&raw[i + 1..i + 3]) {
                if let Ok(b) = u8::from_str_radix(hex, 16) {
                    bytes.push(b);
                    i += 3;
                    continue;
                }
            }
        } else if raw[i] == b'+' {
            bytes.push(b' ');
            i += 1;
            continue;
        }
        bytes.push(raw[i]);
        i += 1;
    }
    String::from_utf8_lossy(&bytes).into_owned()
}

fn git_status_brief(dir: &Path) -> (String, bool) {
    let mut cur = Some(dir);
    let mut in_git = false;
    while let Some(d) = cur {
        if d.join(".git").exists() {
            // Do not attribute a parent repo's status to a project without its own .git.
            if (d.join("projects").is_dir() || d.file_name().is_some_and(|n| n == "projects")) && dir != d {
                break;
            }
            in_git = true;
            break;
        }
        if d.file_name().is_some_and(|n| n == "projects") && dir != d {
            break;
        }
        cur = d.parent();
    }
    if !in_git {
        return (String::new(), false);
    }
    let Ok(out) = std::process::Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(["--no-optional-locks", "status", "--porcelain", "-b", "--no-renames"])
        .output()
    else {
        return (String::new(), false);
    };
    if !out.status.success() {
        return (String::new(), false);
    }
    let text = String::from_utf8_lossy(&out.stdout);
    let mut lines = text.lines();
    let head = lines.next().unwrap_or("").trim_start_matches("##").trim();
    let head_clean =
        head.strip_prefix("No commits yet on ").or_else(|| head.strip_prefix("Initial commit on ")).unwrap_or(head);
    let branch = if head_clean.starts_with("HEAD (no branch)") {
        "detached"
    } else {
        head_clean.split("...").next().unwrap_or(head_clean).split_whitespace().next().unwrap_or("detached")
    };
    let dirty = lines.filter(|l| !l.trim().is_empty()).count();
    let label =
        if dirty == 0 { format!("git: {branch} · clean") } else { format!("git: {branch} · {dirty} modified") };
    (label, dirty > 0)
}

fn compute_diff(old_text: &str, new_text: &str) -> DiffPayload {
    let old_lines: Vec<&str> = old_text.lines().collect();
    let new_lines: Vec<&str> = new_text.lines().collect();
    let min_len = old_lines.len().min(new_lines.len());
    let mut prefix = 0;
    while prefix < min_len && old_lines[prefix] == new_lines[prefix] {
        prefix += 1;
    }
    let mut suffix = 0;
    while suffix < (min_len - prefix)
        && old_lines[old_lines.len() - 1 - suffix] == new_lines[new_lines.len() - 1 - suffix]
    {
        suffix += 1;
    }
    let removed = &old_lines[prefix..old_lines.len() - suffix];
    let added = &new_lines[prefix..new_lines.len() - suffix];
    let mut lines = Vec::new();
    if prefix > 0 {
        lines.push(DiffLine { kind: "ctx".into(), num: prefix, text: old_lines[prefix - 1].to_string() });
    }
    // shortcut: cap diff preview lines at 200 per side; true totals remain in adds/rems
    for (i, l) in removed.iter().take(200).enumerate() {
        lines.push(DiffLine { kind: "del".into(), num: prefix + i + 1, text: (*l).to_string() });
    }
    for (i, l) in added.iter().take(200).enumerate() {
        lines.push(DiffLine { kind: "add".into(), num: prefix + i + 1, text: (*l).to_string() });
    }
    if suffix > 0 {
        let idx = old_lines.len() - suffix;
        lines.push(DiffLine { kind: "ctx".into(), num: idx + 1, text: old_lines[idx].to_string() });
    }
    DiffPayload { adds: added.len(), rems: removed.len(), lines }
}

fn extract_quoted_val(line: &str) -> &str {
    if let Some(pos) = line.find('=') {
        let rest = line[pos + 1..].trim();
        if let Some(s) = rest.strip_prefix('"') {
            if let Some(end) = s.find('"') {
                return &s[..end];
            }
        } else if let Some(s) = rest.strip_prefix('\'') {
            if let Some(end) = s.find('\'') {
                return &s[..end];
            }
        } else {
            return strip_inline_comment(rest);
        }
    }
    ""
}

#[derive(Serialize)]
struct EnvSlotView {
    id: String,
    name: String,
    model: String,
    is_active: bool,
}

#[inline]
fn is_env_key(line: &str, key: &str) -> bool {
    line.strip_prefix(key).is_some_and(|r| r.trim_start().starts_with('='))
}

#[inline]
fn is_valid_slot_val(val: &str) -> bool {
    !val.is_empty() && !val.contains("your-key-here") && !val.contains("your_key_here")
}

const DIRECT_PROVIDERS: &[(&str, &str, &str, &str)] = &[
    (
        "GEMINI",
        "Google Gemini",
        "https://generativelanguage.googleapis.com/v1beta/openai/chat/completions",
        "gemini-3.5-flash-lite",
    ),
    (
        "GOOGLE",
        "Google AI",
        "https://generativelanguage.googleapis.com/v1beta/openai/chat/completions",
        "gemini-3.5-flash-lite",
    ),
    ("OPENROUTER", "OpenRouter", "https://openrouter.ai/api/v1/chat/completions", "openrouter/free"),
    ("OPENAI", "OpenAI", "https://api.openai.com/v1/chat/completions", "gpt-4o"),
    ("ANTHROPIC", "Anthropic", "https://api.anthropic.com/v1/chat/completions", "claude-3-5-sonnet-20241022"),
    ("DEEPSEEK", "DeepSeek", "https://api.deepseek.com/chat/completions", "deepseek-chat"),
    ("GROQ", "Groq", "https://api.groq.com/openai/v1/chat/completions", "llama-3.3-70b-versatile"),
];

fn read_env_slots(env_path: &Path) -> (Vec<EnvSlotView>, usize, usize) {
    let raw = fs::read_to_string(env_path).unwrap_or_default();
    let lines: Vec<&str> = raw.lines().collect();
    let mut slots = Vec::new();

    for &(pfx, name, _, def_m) in DIRECT_PROVIDERS {
        let kv = format!("{pfx}_API_KEY");
        let mv = format!("{pfx}_MODEL");
        let mut found = false;
        let mut active = false;
        for l in &lines {
            let t = l.trim();
            let u = t.trim_start_matches('#').trim();
            if is_env_key(u, &kv) && is_valid_slot_val(extract_quoted_val(u)) {
                found = true;
                active = !t.starts_with('#');
                break;
            }
        }
        if found {
            let model = lines
                .iter()
                .find_map(|l| {
                    let t = l.trim();
                    (!t.starts_with('#') && is_env_key(t, &mv))
                        .then(|| extract_quoted_val(t).to_string())
                        .filter(|s| !s.is_empty())
                })
                .or_else(|| {
                    lines.iter().find_map(|l| {
                        let u = l.trim().trim_start_matches('#').trim();
                        is_env_key(u, &mv).then(|| extract_quoted_val(u).to_string()).filter(|s| !s.is_empty())
                    })
                })
                .unwrap_or_else(|| def_m.into());
            slots.push(EnvSlotView { id: pfx.into(), name: name.into(), model, is_active: active });
        }
    }

    for i in 1..=9 {
        let kv = format!("CUSTOM{i}_API_KEY");
        let nv = format!("CUSTOM{i}_NAME");
        let mv = format!("CUSTOM{i}_MODEL");
        let mut found = false;
        let mut active = false;
        let mut name = format!("Custom {i}");
        let mut active_model: Option<String> = None;
        let mut fallback_model: Option<String> = None;
        for l in &lines {
            let t = l.trim();
            let u = t.trim_start_matches('#').trim();
            if is_env_key(u, &kv) && is_valid_slot_val(extract_quoted_val(u)) {
                found = true;
                active = !t.starts_with('#');
            } else if is_env_key(u, &nv) {
                let v = extract_quoted_val(u);
                if !v.is_empty() {
                    name = v.into();
                }
            } else if is_env_key(u, &mv) {
                let v = extract_quoted_val(u);
                if !v.is_empty() {
                    if !t.starts_with('#') {
                        active_model = Some(v.into());
                    } else if fallback_model.is_none() {
                        fallback_model = Some(v.into());
                    }
                }
            }
        }
        if found {
            let model = active_model.or(fallback_model).unwrap_or_else(|| "default".into());
            slots.push(EnvSlotView { id: format!("CUSTOM{i}"), name, model, is_active: active });
        }
    }

    let mut env_tok = 8192;
    let mut env_rnd = 15;
    for l in &lines {
        let t = l.trim();
        if !t.starts_with('#') && is_env_key(t, "AI_MAX_TOKENS") {
            if let Ok(v) = extract_quoted_val(t).parse() {
                env_tok = v;
            }
        } else if !t.starts_with('#') && is_env_key(t, "AI_MAX_AGENT_ROUNDS") {
            if let Ok(v) = extract_quoted_val(t).parse() {
                env_rnd = v;
            }
        }
    }
    (slots, env_tok, env_rnd)
}

fn update_env_file(
    env_path: &Path,
    toggle_slot: Option<&str>,
    select_model: Option<&str>,
    max_tokens: Option<usize>,
    max_rounds: Option<usize>,
) -> Result<()> {
    if let Some(parent) = env_path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    let raw = fs::read_to_string(env_path).unwrap_or_default();
    let mut lines: Vec<String> = raw.lines().map(ToString::to_string).collect();

    if let Some(target) = toggle_slot {
        let target_key = format!("{target}_API_KEY");
        let was_active = lines.iter().any(|l| {
            let t = l.trim();
            !t.starts_with('#') && is_env_key(t, &target_key)
        });
        let wanted_model = select_model.map(str::trim).filter(|m| !m.is_empty());
        let activate = wanted_model.is_some() || !was_active;

        let prefixes: Vec<String> = ["GEMINI", "GOOGLE", "OPENROUTER", "OPENAI", "ANTHROPIC", "DEEPSEEK", "GROQ"]
            .into_iter()
            .map(String::from)
            .chain((1..=9).map(|i| format!("CUSTOM{i}")))
            .collect();

        let disable_all = target.eq_ignore_ascii_case("NONE");
        let is_custom_target = !disable_all && activate && target.starts_with("CUSTOM");
        for line in &mut lines {
            let trimmed = line.trim();
            let was_commented = trimmed.starts_with('#');
            let uncommented = trimmed.trim_start_matches('#').trim_start();
            let mut replacement: Option<String> = None;
            for pfx in &prefixes {
                let kv = format!("{pfx}_API_KEY");
                if is_env_key(uncommented, &kv) {
                    if disable_all {
                        replacement = Some(format!("#{uncommented}"));
                    } else if pfx == target {
                        replacement = Some(if activate && is_valid_slot_val(extract_quoted_val(uncommented)) {
                            uncommented.to_string()
                        } else {
                            format!("#{uncommented}")
                        });
                    }
                    break;
                }
            }
            if replacement.is_none() && is_custom_target && was_commented {
                for suffix in ["_NAME", "_URL", "_MODEL"] {
                    if is_env_key(uncommented, &format!("{target}{suffix}"))
                        && is_valid_slot_val(extract_quoted_val(uncommented))
                    {
                        replacement = Some(uncommented.to_string());
                        break;
                    }
                }
            }
            if let Some(next) = replacement {
                *line = next;
            }
        }
        if let Some(chosen) = wanted_model.filter(|_| !disable_all) {
            let mv = format!("{target}_MODEL");
            let mut updated = false;
            for line in &mut lines {
                let u = line.trim().trim_start_matches('#').trim_start();
                if is_env_key(u, &mv) {
                    let mut list: Vec<String> = vec![chosen.to_string()];
                    for part in extract_quoted_val(u).split(',').map(str::trim) {
                        if !part.is_empty() && !part.eq_ignore_ascii_case(chosen) {
                            list.push(part.to_string());
                        }
                    }
                    *line = format!("{mv}=\"{}\"", list.join(", "));
                    updated = true;
                    break;
                }
            }
            if !updated {
                lines.push(format!("{mv}=\"{chosen}\""));
            }
        }
    }

    for (key, val_opt) in [("AI_MAX_TOKENS", max_tokens), ("AI_MAX_AGENT_ROUNDS", max_rounds)] {
        if let Some(v) = val_opt {
            let mut found = false;
            for l in &mut lines {
                if is_env_key(l.trim().trim_start_matches('#').trim(), key) {
                    *l = format!("{key}=\"{v}\"");
                    found = true;
                    break;
                }
            }
            if !found {
                lines.push(format!("{key}=\"{v}\""));
            }
        }
    }

    let mut out = lines.join("\n");
    if !out.ends_with('\n') {
        out.push('\n');
    }
    let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp = env_path.with_extension(format!("env.tmp.{}.{seq}", std::process::id()));
    fs::write(&tmp, &out)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(&tmp, fs::Permissions::from_mode(0o600));
    }
    fs::rename(&tmp, env_path)?;
    Ok(())
}

fn set_env_kv(env_path: &Path, key: &str, val: Option<&str>) -> Result<()> {
    if let Some(parent) = env_path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    let raw = fs::read_to_string(env_path).unwrap_or_default();
    let mut lines: Vec<String> = raw.lines().map(ToString::to_string).collect();
    let mut found = false;
    for l in &mut lines {
        let u = l.trim().trim_start_matches('#').trim();
        if is_env_key(u, key) {
            *l = match val {
                Some(v) => format!("{key}=\"{v}\""),
                None => format!("#{u}"),
            };
            found = true;
            break;
        }
    }
    if !found {
        if let Some(v) = val {
            lines.push(format!("{key}=\"{v}\""));
        }
    }
    let mut out = lines.join("\n");
    if !out.ends_with('\n') {
        out.push('\n');
    }
    let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp = env_path.with_extension(format!("env.tmp.{}.{seq}", std::process::id()));
    fs::write(&tmp, &out)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(&tmp, fs::Permissions::from_mode(0o600));
    }
    fs::rename(&tmp, env_path)?;
    Ok(())
}

fn read_local_model_env(env_path: &Path) -> Option<String> {
    let raw = fs::read_to_string(env_path).ok()?;
    let lines: Vec<&str> = raw.lines().collect();
    find_env_slot_val(&lines, "LOCAL_MODEL", false)
}

fn validate_local_script(raw: &str) -> std::result::Result<PathBuf, String> {
    let p = expand_user_path(raw);
    if !p.is_absolute() || !p.is_file() {
        return Err("Script file does not exist or is not an absolute path".into());
    }
    let canon = p.canonicalize().map_err(|e| e.to_string())?;
    if is_forbidden_sys_path(&canon) {
        return Err("Script path in restricted system directory".into());
    }
    Ok(canon)
}

async fn run_script_json(script: &Path, args: &[&str]) -> std::result::Result<Value, String> {
    let mut cmd = if script.extension().and_then(|e| e.to_str()) == Some("py") {
        let mut c = tokio::process::Command::new("python3");
        c.arg(script);
        c
    } else {
        tokio::process::Command::new(script)
    };
    cmd.args(args)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true);
    let out = tokio::time::timeout(std::time::Duration::from_secs(6), cmd.output())
        .await
        .map_err(|_| "Local selector script timed out".to_string())?
        .map_err(|e| format!("Failed to run script: {e}"))?;
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    if !out.status.success() {
        let msg = if stdout.trim().is_empty() { stderr.trim() } else { stdout.trim() };
        return Err(format!("Script error: {msg}"));
    }
    serde_json::from_str::<Value>(stdout.trim()).map_err(|e| format!("Invalid script JSON: {e}"))
}

fn parse_local_api_models(v: &Value, env_model: Option<&str>, healthy: bool) -> (bool, Option<String>, Vec<Value>) {
    let arr = v.get("data").and_then(|d| d.as_array()).map(Vec::as_slice).unwrap_or(&[]);
    let has_router = arr.iter().any(|m| m.pointer("/status/value").is_some());
    let active_id = env_model.map(ToString::to_string).or_else(|| pick_active_model_from_list(v));
    let models = arr
        .iter()
        .filter_map(|m| {
            let id = m.get("id").and_then(|x| x.as_str())?;
            let st = m.pointer("/status/value").and_then(|x| x.as_str());
            let ready = match st {
                Some("loaded") => true,
                Some(_) => false,
                None => healthy && active_id.as_deref() == Some(id),
            };
            let running = ready || st == Some("loading");
            Some(json!({ "id": id, "name": id, "alias": id, "exists": true, "running": running, "ready": ready }))
        })
        .collect();
    (has_router, active_id, models)
}

async fn probe_local_api(http: &reqwest::Client, port: u16, env_model: Option<&str>) -> Value {
    let h_url = format!("http://127.0.0.1:{port}/health");
    let m_url = format!("http://127.0.0.1:{port}/v1/models");
    let health_ok = match http.get(&h_url).timeout(std::time::Duration::from_millis(200)).send().await {
        Ok(r) if r.status().is_success() => Some(true),
        Ok(r) if r.status().as_u16() == 503 => Some(false),
        _ => None,
    };
    let parsed = match http.get(&m_url).timeout(std::time::Duration::from_millis(200)).send().await {
        Ok(r) if r.status().is_success() => r.json::<Value>().await.ok(),
        _ => None,
    };
    let healthy = health_ok.unwrap_or(parsed.is_some());
    let (has_router, active, models) = parsed
        .as_ref()
        .map(|v| parse_local_api_models(v, env_model, healthy))
        .unwrap_or((false, env_model.map(ToString::to_string), Vec::new()));
    json!({
        "mode": if has_router { "router" } else { "http" },
        "port": port,
        "local_model": env_model,
        "healthy": healthy,
        "active": active,
        "models": models
    })
}

fn is_light_hex(hex: &str) -> bool {
    let h = hex.trim().trim_start_matches('#');
    if !h.is_ascii() || h.len() < 6 {
        return false;
    }
    let r = u8::from_str_radix(&h[0..2], 16).unwrap_or(0) as u32;
    let g = u8::from_str_radix(&h[2..4], 16).unwrap_or(0) as u32;
    let b = u8::from_str_radix(&h[4..6], 16).unwrap_or(0) as u32;
    (r * 299 + g * 587 + b * 114) / 1000 > 140
}

fn parse_omarchy_toml(dir: &Path) -> Option<Value> {
    let raw = fs::read_to_string(dir.join("colors.toml")).ok()?;
    let mut map: HashMap<String, String> = HashMap::new();
    for line in raw.lines() {
        let t = line.trim();
        if t.is_empty() || t.starts_with('#') {
            continue;
        }
        if let Some((k, v)) = t.split_once('=') {
            let val = strip_inline_comment(v.trim()).trim_matches(['"', '\'']).trim();
            if !val.is_empty() {
                map.insert(k.trim().to_string(), val.to_string());
            }
        }
    }
    let getk = |keys: &[&str]| -> Option<String> { keys.iter().find_map(|k| map.get(*k)).cloned() };
    let panel = getk(&["background", "bg", "dark_background", "dark_bg"])?;
    let bg = getk(&["darker_background", "darker_bg", "dark_background", "dark_bg"]).unwrap_or_else(|| panel.clone());
    let card = getk(&["lighter_background", "lighter_bg"]).unwrap_or_else(|| panel.clone());
    let border = getk(&["selection", "selection_background", "muted", "color8"]).unwrap_or_else(|| "#333842".into());
    let text = getk(&["foreground", "fg", "bright_foreground", "bright_fg"]).unwrap_or_else(|| "#e5e7eb".into());
    let muted = getk(&["dark_foreground", "dark_fg", "muted", "color8"]).unwrap_or_else(|| "#8b92a0".into());
    let accent = getk(&["accent", "color4", "blue", "green", "color2"]).unwrap_or_else(|| "#22c55e".into());
    let cyan = getk(&["cyan", "color6", "blue", "color4"]).unwrap_or_else(|| accent.clone());
    let is_light = dir.join("light.mode").is_file()
        || map.get("mode").is_some_and(|m| m.eq_ignore_ascii_case("light"))
        || is_light_hex(&bg);
    Some(json!({
        "id": "omarchy", "name": "Omarchy", "source": "live",
        "mode": if is_light { "light" } else { "dark" },
        "bg": bg, "panel": panel, "card": card, "border": border,
        "text": text, "muted": muted, "accent": accent, "cyan": cyan
    }))
}

fn parse_theme_json_file(path: &Path) -> Option<Value> {
    let stem = path.file_stem().and_then(|s| s.to_str())?;
    let raw = fs::read_to_string(path).ok()?;
    let v: Value = serde_json::from_str(&raw).ok()?;
    let bg = v.get("bg").and_then(|x| x.as_str())?;
    let accent = v.get("accent").and_then(|x| x.as_str())?;
    let panel = v.get("panel").and_then(|x| x.as_str()).unwrap_or(bg);
    let card = v.get("card").and_then(|x| x.as_str()).unwrap_or(panel);
    let border = v.get("border").and_then(|x| x.as_str()).unwrap_or("#2c303a");
    let text = v.get("text").and_then(|x| x.as_str()).unwrap_or("#e5e7eb");
    let muted = v.get("muted").and_then(|x| x.as_str()).unwrap_or("#8b92a0");
    let cyan = v.get("cyan").and_then(|x| x.as_str()).unwrap_or(accent);
    let name = v.get("name").and_then(|x| x.as_str()).unwrap_or(stem);
    let mode = v.get("mode").and_then(|x| x.as_str()).unwrap_or(if is_light_hex(bg) { "light" } else { "dark" });
    let mut obj = json!({
        "id": format!("custom:{stem}"), "name": name, "source": "custom", "mode": mode,
        "bg": bg, "panel": panel, "card": card, "border": border,
        "text": text, "muted": muted, "accent": accent, "cyan": cyan
    });
    if let Some(map) = v.as_object() {
        for (k, val) in map {
            if matches!(
                k.as_str(),
                "id" | "source"
                    | "name"
                    | "mode"
                    | "bg"
                    | "panel"
                    | "card"
                    | "border"
                    | "text"
                    | "muted"
                    | "accent"
                    | "cyan"
            ) {
                continue;
            }
            match val {
                Value::String(s)
                    if s.len() <= 128
                        && !s.bytes().any(|b| b < 0x20 || matches!(b, b';' | b'{' | b'}' | b'<' | b'>')) =>
                {
                    obj[k] = Value::String(s.clone());
                }
                Value::Bool(b) => obj[k] = Value::Bool(*b),
                _ => {}
            }
        }
    }
    Some(obj)
}

fn ensure_noctalia_wallpaper_template(cfg_dir: &Path, themes_dir: &Path) {
    if !cfg_dir.is_dir() {
        return;
    }
    let tpl_dir = cfg_dir.join("templates");
    let tpl_path = tpl_dir.join("railbot.json");
    let cfg_path = cfg_dir.join("railbot.toml");
    let out_path = themes_dir.join("noctalia.json");
    let tpl_body = concat!(
        "{\n",
        "  \"name\": \"Noctalia\",\n",
        "  \"mode\": \"{{ mode }}\",\n",
        "  \"bg\": \"{{colors.surface.default.hex}}\",\n",
        "  \"panel\": \"{{colors.surface_container_low.default.hex}}\",\n",
        "  \"card\": \"{{colors.surface_container.default.hex}}\",\n",
        "  \"border\": \"{{colors.outline_variant.default.hex}}\",\n",
        "  \"text\": \"{{colors.on_surface.default.hex}}\",\n",
        "  \"muted\": \"{{colors.on_surface_variant.default.hex}}\",\n",
        "  \"accent\": \"{{colors.primary.default.hex}}\",\n",
        "  \"cyan\": \"{{colors.secondary.default.hex}}\",\n",
        "  \"user_bg\": \"{{colors.surface_container.default.hex}}\",\n",
        "  \"user_border\": \"rgba(128, 128, 128, 0.18)\",\n",
        "  \"user_radius\": \"14px\",\n",
        "  \"user_pad\": \"8px 14px\",\n",
        "  \"composer_radius\": \"18px\",\n",
        "  \"icon_color\": \"{{colors.on_surface.default.hex}}\",\n",
        "  \"chat_bubble\": false\n",
        "}\n"
    );
    let toml_body = format!(
        "[theme.templates.user.railbot]\ninput_path = \"{}\"\noutput_path = \"{}\"\n",
        tpl_path.display(),
        out_path.display()
    );
    let _ = fs::create_dir_all(themes_dir);
    let _ = atomic_write(&tpl_path, tpl_body);
    let _ = atomic_write(&cfg_path, &toml_body);
    if let Ok(status) = std::process::Command::new("noctalia").args(["msg", "templates-apply"]).status() {
        if status.success() {
            for _ in 0..6 {
                if out_path.is_file() {
                    break;
                }
                std::thread::sleep(std::time::Duration::from_millis(50));
            }
        }
    }
}

fn load_custom_themes(themes_dir: &Path) -> Vec<Value> {
    type ThemeSig = Vec<(PathBuf, Option<std::time::SystemTime>, u64)>;
    type ThemeCacheEntry = Option<(PathBuf, ThemeSig, Vec<Value>)>;
    static CACHE: std::sync::OnceLock<std::sync::Mutex<ThemeCacheEntry>> = std::sync::OnceLock::new();
    let mut files = Vec::new();
    if let Ok(rd) = fs::read_dir(themes_dir) {
        for ent in rd.flatten() {
            let p = ent.path();
            if p.extension().and_then(|e| e.to_str()) == Some("json")
                && p.file_stem().and_then(|s| s.to_str()) != Some("noctalia")
            {
                let (mt, sz) = fs::metadata(&p).ok().map(|m| (m.modified().ok(), m.len())).unwrap_or((None, 0));
                files.push((p, mt, sz));
            }
        }
    }
    files.sort_by(|a, b| a.0.cmp(&b.0));
    let lock = CACHE.get_or_init(|| std::sync::Mutex::new(None));
    if let Ok(g) = lock.lock() {
        if let Some((ref cd, ref csig, ref cout)) = *g {
            if cd == themes_dir && *csig == files {
                return cout.clone();
            }
        }
    }
    let mut out = Vec::new();
    for (path, _, _) in &files {
        if let Some(obj) = parse_theme_json_file(path) {
            out.push(obj);
        }
    }
    if let Ok(mut g) = lock.lock() {
        *g = Some((themes_dir.to_path_buf(), files, out.clone()));
    }
    out
}

fn load_live_theme(themes_dir: &Path, target: &str) -> Option<Value> {
    match target {
        "omarchy" => {
            let home = dirs::home_dir()?;
            let state_home =
                std::env::var_os("XDG_STATE_HOME").map(PathBuf::from).unwrap_or_else(|| home.join(".local/state"));
            let cfg_home =
                std::env::var_os("XDG_CONFIG_HOME").map(PathBuf::from).unwrap_or_else(|| home.join(".config"));
            parse_omarchy_toml(&state_home.join("omarchy/current/theme"))
                .or_else(|| parse_omarchy_toml(&cfg_home.join("omarchy/current/theme")))
        }
        "noctalia" => parse_noctalia_live_with_themes(themes_dir),
        _ => None,
    }
}

fn is_valid_hex(s: &str) -> bool {
    let b = s.as_bytes();
    b.len() == 7 && b[0] == b'#' && b[1..].iter().all(|c| c.is_ascii_hexdigit())
}

fn hex_rgb(s: &str) -> Option<(u8, u8, u8)> {
    if !is_valid_hex(s) {
        return None;
    }
    let r = u8::from_str_radix(&s[1..3], 16).ok()?;
    let g = u8::from_str_radix(&s[3..5], 16).ok()?;
    let b = u8::from_str_radix(&s[5..7], 16).ok()?;
    Some((r, g, b))
}

fn rel_lum(c: u8) -> f64 {
    let x = c as f64 / 255.0;
    if x <= 0.03928 {
        x / 12.92
    } else {
        ((x + 0.055) / 1.055).powf(2.4)
    }
}

fn contrast_ratio(a: &str, b: &str) -> f64 {
    let (Some((r1, g1, b1)), Some((r2, g2, b2))) = (hex_rgb(a), hex_rgb(b)) else {
        return 1.0;
    };
    let l1 = 0.2126 * rel_lum(r1) + 0.7152 * rel_lum(g1) + 0.0722 * rel_lum(b1);
    let l2 = 0.2126 * rel_lum(r2) + 0.7152 * rel_lum(g2) + 0.0722 * rel_lum(b2);
    let (hi, lo) = if l1 > l2 { (l1, l2) } else { (l2, l1) };
    (hi + 0.05) / (lo + 0.05)
}

fn blend_hex(a: &str, b: &str, t: f64) -> String {
    let (Some((r1, g1, b1)), Some((r2, g2, b2))) = (hex_rgb(a), hex_rgb(b)) else {
        return a.to_string();
    };
    let mix = |x: u8, y: u8| -> u8 { ((x as f64) * (1.0 - t) + (y as f64) * t).round().clamp(0.0, 255.0) as u8 };
    format!("#{:02x}{:02x}{:02x}", mix(r1, r2), mix(g1, g2), mix(b1, b2))
}

fn pick_hex<'a>(v: &'a Value, keys: &[&str]) -> Option<&'a str> {
    keys.iter().find_map(|k| v.get(*k).and_then(|x| x.as_str())).filter(|s| is_valid_hex(s))
}

fn map_noctalia_variant(name: &str, mode: &str, variant: &Value) -> Option<Value> {
    let bg = pick_hex(variant, &["surface", "mSurface"])?;
    let card = pick_hex(variant, &["surface_container", "surfaceVariant", "mSurfaceVariant"]).unwrap_or(bg);
    let panel = pick_hex(variant, &["surface_container_low"])
        .map(ToString::to_string)
        .unwrap_or_else(|| blend_hex(bg, card, 0.5));
    let border = pick_hex(variant, &["outline_variant", "outline", "mOutline"]).unwrap_or("#2c303a");
    let text = pick_hex(variant, &["on_surface", "mOnSurface"]).unwrap_or("#e5e7eb");
    let muted = pick_hex(variant, &["on_surface_variant", "mOnSurfaceVariant"]).unwrap_or("#8b92a0");
    let accent = pick_hex(variant, &["primary", "mPrimary"])?;
    let sec = pick_hex(variant, &["secondary", "mSecondary"]);
    let ter = pick_hex(variant, &["tertiary", "mTertiary"]);
    let cyan = [sec, ter, Some(accent)].into_iter().flatten().find(|c| contrast_ratio(c, bg) >= 3.0).unwrap_or(accent);
    let actual_mode = if mode == "light" { "light" } else { "dark" };
    let user_border = if actual_mode == "light" { "rgba(0, 0, 0, 0.08)" } else { "rgba(255, 255, 255, 0.06)" };
    Some(json!({
        "name": name, "mode": actual_mode,
        "bg": bg, "panel": panel, "card": card, "border": border,
        "text": text, "muted": muted, "accent": accent, "cyan": cyan,
        "user_bg": card, "user_border": user_border,
        "user_radius": "14px", "user_pad": "8px 14px",
        "composer_radius": "18px", "icon_color": text,
        "chat_bubble": false
    }))
}

#[derive(Clone, Copy)]
struct BuiltinColors {
    bg: &'static str,
    panel: &'static str,
    card: &'static str,
    border: &'static str,
    text: &'static str,
    muted: &'static str,
    accent: &'static str,
    cyan: &'static str,
}

impl BuiltinColors {
    fn to_variant_json(self) -> Value {
        json!({
            "surface": self.bg, "surface_container_low": self.panel, "surface_container": self.card,
            "outline_variant": self.border, "on_surface": self.text, "on_surface_variant": self.muted,
            "primary": self.accent, "secondary": self.cyan
        })
    }
}

struct BuiltinPalette {
    name: &'static str,
    dark: BuiltinColors,
    light: BuiltinColors,
}

const BUILTIN_NOCTALIA: &[BuiltinPalette] = &[
    BuiltinPalette {
        name: "Noctalia",
        dark: BuiltinColors {
            bg: "#070722",
            panel: "#0c0c27",
            card: "#11112d",
            border: "#21215f",
            text: "#f3edf7",
            muted: "#7c80b4",
            accent: "#fff59b",
            cyan: "#a9aefe",
        },
        light: BuiltinColors {
            bg: "#f3edf7",
            panel: "#eae3f2",
            card: "#e1d9ec",
            border: "#c5bdd6",
            text: "#070722",
            muted: "#4b4e7d",
            accent: "#3d449b",
            cyan: "#5960b8",
        },
    },
    BuiltinPalette {
        name: "Ayu",
        dark: BuiltinColors {
            bg: "#0b0e14",
            panel: "#131720",
            card: "#1e222a",
            border: "#3d424d",
            text: "#d1d1c7",
            muted: "#8e959e",
            accent: "#ffb454",
            cyan: "#39bae6",
        },
        light: BuiltinColors {
            bg: "#f8f9fa",
            panel: "#eff1f3",
            card: "#e4e6e9",
            border: "#c9cdd2",
            text: "#42474c",
            muted: "#6e757c",
            accent: "#ff8f40",
            cyan: "#55b4d4",
        },
    },
    BuiltinPalette {
        name: "Catppuccin",
        dark: BuiltinColors {
            bg: "#1e1e2e",
            panel: "#272839",
            card: "#313244",
            border: "#585b70",
            text: "#cdd6f4",
            muted: "#a6adc8",
            accent: "#cba6f7",
            cyan: "#89b4fa",
        },
        light: BuiltinColors {
            bg: "#eff1f5",
            panel: "#e6e9ef",
            card: "#ccd0da",
            border: "#9ca0b0",
            text: "#4c4f69",
            muted: "#6c6f85",
            accent: "#8839ef",
            cyan: "#1e66f5",
        },
    },
    BuiltinPalette {
        name: "Dracula",
        dark: BuiltinColors {
            bg: "#282a36",
            panel: "#313443",
            card: "#44475a",
            border: "#6272a4",
            text: "#f8f8f2",
            muted: "#b6bfd9",
            accent: "#bd93f9",
            cyan: "#8be9fd",
        },
        light: BuiltinColors {
            bg: "#fffbeb",
            panel: "#f4efe0",
            card: "#e8e3d5",
            border: "#cfcfde",
            text: "#1f1f1f",
            muted: "#6c664b",
            accent: "#644ac9",
            cyan: "#036a96",
        },
    },
    BuiltinPalette {
        name: "Eldritch",
        dark: BuiltinColors {
            bg: "#212337",
            panel: "#292b40",
            card: "#323449",
            border: "#454759",
            text: "#ebfafa",
            muted: "#a4b1cd",
            accent: "#37f499",
            cyan: "#04d1f9",
        },
        light: BuiltinColors {
            bg: "#eef7f7",
            panel: "#e2eeee",
            card: "#d5e4e4",
            border: "#b3c8c8",
            text: "#212337",
            muted: "#454759",
            accent: "#128a56",
            cyan: "#027a96",
        },
    },
    BuiltinPalette {
        name: "Gruvbox",
        dark: BuiltinColors {
            bg: "#282828",
            panel: "#2d2c2c",
            card: "#32302f",
            border: "#504945",
            text: "#ebdbb2",
            muted: "#a89984",
            accent: "#a9b665",
            cyan: "#7db2ba",
        },
        light: BuiltinColors {
            bg: "#fbf1c7",
            panel: "#f2e5bc",
            card: "#ebdbb2",
            border: "#bdae93",
            text: "#3c3836",
            muted: "#665c54",
            accent: "#79740e",
            cyan: "#427b58",
        },
    },
    BuiltinPalette {
        name: "Kanagawa",
        dark: BuiltinColors {
            bg: "#1f1f28",
            panel: "#252530",
            card: "#2a2a37",
            border: "#54546d",
            text: "#dcd7ba",
            muted: "#9cabca",
            accent: "#7e9cd8",
            cyan: "#7fb4ca",
        },
        light: BuiltinColors {
            bg: "#f2ecbc",
            panel: "#e7e1b1",
            card: "#dcd5a5",
            border: "#b5a67b",
            text: "#545464",
            muted: "#716e61",
            accent: "#4d699b",
            cyan: "#597b75",
        },
    },
    BuiltinPalette {
        name: "Nord",
        dark: BuiltinColors {
            bg: "#2e3440",
            panel: "#353b49",
            card: "#3b4252",
            border: "#4c566a",
            text: "#eceff4",
            muted: "#d8dee9",
            accent: "#88c0d0",
            cyan: "#81a1c1",
        },
        light: BuiltinColors {
            bg: "#eceff4",
            panel: "#e5e9f0",
            card: "#d8dee9",
            border: "#b8c2d1",
            text: "#2e3440",
            muted: "#4c566a",
            accent: "#5e81ac",
            cyan: "#4c7b8b",
        },
    },
    BuiltinPalette {
        name: "Rosé Pine",
        dark: BuiltinColors {
            bg: "#191724",
            panel: "#1f1d2e",
            card: "#26233a",
            border: "#403d52",
            text: "#e0def4",
            muted: "#908caa",
            accent: "#ebbcba",
            cyan: "#9ccfd8",
        },
        light: BuiltinColors {
            bg: "#faf4ed",
            panel: "#fffaf3",
            card: "#f2e9e1",
            border: "#dfdad9",
            text: "#575279",
            muted: "#797593",
            accent: "#d7827e",
            cyan: "#56949f",
        },
    },
    BuiltinPalette {
        name: "Tokyo-Night",
        dark: BuiltinColors {
            bg: "#1a1b26",
            panel: "#1f2335",
            card: "#24283b",
            border: "#414868",
            text: "#c0caf5",
            muted: "#a9b1d6",
            accent: "#7aa2f7",
            cyan: "#7dcfff",
        },
        light: BuiltinColors {
            bg: "#e1e2e7",
            panel: "#d5d6db",
            card: "#c8c9d0",
            border: "#a8aecb",
            text: "#343b58",
            muted: "#6172b0",
            accent: "#2e7de9",
            cyan: "#007197",
        },
    },
];

fn norm_palette_key(s: &str) -> String {
    s.chars()
        .filter_map(|c| match c {
            'é' | 'è' | 'ê' | 'ë' | 'É' | 'È' | 'Ê' | 'Ë' => Some('e'),
            c if c.is_ascii_alphanumeric() => Some(c.to_ascii_lowercase()),
            _ => None,
        })
        .collect()
}

fn read_toml_theme_section(path: &Path, map: &mut HashMap<String, String>) -> bool {
    let Ok(raw) = fs::read_to_string(path) else { return false };
    let mut in_theme = false;
    for line in raw.lines() {
        let t = line.trim();
        if t.is_empty() || t.starts_with('#') {
            continue;
        }
        if t.starts_with('[') && t.ends_with(']') {
            in_theme = t == "[theme]";
            continue;
        }
        if in_theme {
            if let Some((k, v)) = t.split_once('=') {
                let val = strip_inline_comment(v.trim()).trim_matches(['"', '\'']).trim();
                if !val.is_empty() {
                    map.insert(k.trim().to_string(), val.to_string());
                }
            }
        }
    }
    true
}

fn read_noctalia_palette_file(path: &Path, mode: &str) -> Option<Value> {
    let raw = fs::read_to_string(path).ok()?;
    let v: Value = serde_json::from_str(&raw).ok()?;
    let variant = v.get(mode).or_else(|| v.get("dark")).unwrap_or(&v);
    let m = if v.get(mode).is_some() {
        mode
    } else if pick_hex(variant, &["surface", "mSurface"]).is_some_and(is_light_hex) {
        "light"
    } else {
        "dark"
    };
    map_noctalia_variant("Noctalia", m, variant)
}

fn as_live_noctalia(mut theme: Value) -> Value {
    theme["id"] = json!("noctalia");
    theme["source"] = json!("live");
    theme
}

fn parse_noctalia_live_in_with_themes(cfg_dir: &Path, state_dir: &Path, themes_dir: &Path) -> Option<Value> {
    parse_noctalia_live_raw_in(cfg_dir, state_dir, Some(themes_dir)).map(as_live_noctalia)
}

fn parse_noctalia_live_raw_in(cfg_dir: &Path, state_dir: &Path, themes_dir: Option<&Path>) -> Option<Value> {
    // 1. Direct colors.json (Noctalia v4 or v5 user template)
    if let Some(theme) = read_noctalia_palette_file(&cfg_dir.join("colors.json"), "dark") {
        return Some(theme);
    }

    // 2. Noctalia v5 TOML config + state override
    let mut map = HashMap::new();
    let mut found = read_toml_theme_section(&cfg_dir.join("config.toml"), &mut map);
    found |= read_toml_theme_section(&cfg_dir.join("settings.toml"), &mut map);
    found |= read_toml_theme_section(&state_dir.join("settings.toml"), &mut map);
    if !found {
        return None;
    }

    let mode = if map.get("mode").is_some_and(|m| m.eq_ignore_ascii_case("light")) { "light" } else { "dark" };
    let source = map.get("source").map(String::as_str).unwrap_or("builtin");

    if source == "wallpaper" {
        if let Some(td) = themes_dir {
            if let Some(t) = parse_theme_json_file(&td.join("noctalia.json")) {
                return Some(t);
            }
            ensure_noctalia_wallpaper_template(cfg_dir, td);
            if let Some(t) = parse_theme_json_file(&td.join("noctalia.json")) {
                return Some(t);
            }
        }
    } else if source == "community" {
        if let Some(name) = map.get("community_palette") {
            let p1 = state_dir.join("community-palettes").join(format!("{name}.json"));
            let p2 = state_dir.join("community-palettes").join(name).join(format!("{name}.json"));
            if let Some(t) = read_noctalia_palette_file(&p1, mode).or_else(|| read_noctalia_palette_file(&p2, mode)) {
                return Some(t);
            }
        }
    } else if source == "custom" {
        if let Some(name) = map.get("custom_palette") {
            let p = cfg_dir.join("palettes").join(format!("{name}.json"));
            if let Some(t) = read_noctalia_palette_file(&p, mode) {
                return Some(t);
            }
        }
    }

    let wanted = map.get("builtin_palette").or_else(|| map.get("builtin")).map(String::as_str).unwrap_or("Noctalia");
    let wanted_k = norm_palette_key(wanted);
    let b = BUILTIN_NOCTALIA.iter().find(|p| norm_palette_key(p.name) == wanted_k).unwrap_or(&BUILTIN_NOCTALIA[0]);
    let v = if mode == "light" { b.light.to_variant_json() } else { b.dark.to_variant_json() };
    map_noctalia_variant("Noctalia", mode, &v)
}

fn parse_noctalia_live_with_themes(themes_dir: &Path) -> Option<Value> {
    let home = dirs::home_dir()?;
    let cfg_dir = std::env::var_os("NOCTALIA_CONFIG_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("XDG_CONFIG_HOME").map(|p| PathBuf::from(p).join("noctalia")))
        .unwrap_or_else(|| home.join(".config/noctalia"));
    let state_dir = std::env::var_os("NOCTALIA_STATE_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("XDG_STATE_HOME").map(|p| PathBuf::from(p).join("noctalia")))
        .unwrap_or_else(|| home.join(".local/state/noctalia"));
    parse_noctalia_live_in_with_themes(&cfg_dir, &state_dir, themes_dir)
}

fn delete_custom_theme(themes_dir: &Path, id: &str) -> Result<()> {
    let stem = id.strip_prefix("custom:").ok_or_else(|| anyhow::anyhow!("Only custom themes can be deleted"))?;
    if !is_valid_slug(stem) {
        anyhow::bail!("Invalid theme id");
    }
    let themes_canon = themes_dir.canonicalize()?;
    let target = themes_dir.join(format!("{stem}.json"));
    let meta = fs::symlink_metadata(&target)?;
    if meta.file_type().is_symlink() || !meta.is_file() {
        anyhow::bail!("Not a regular theme file");
    }
    if !target.canonicalize()?.starts_with(&themes_canon) {
        anyhow::bail!("Path outside themes directory");
    }
    fs::remove_file(&target)?;
    Ok(())
}

fn count_workspace_files(dir: &Path, count: &mut usize) {
    if *count >= 120 {
        return;
    }
    if let Ok(rd) = fs::read_dir(dir) {
        for ent in rd.flatten() {
            if *count >= 120 {
                break;
            }
            let name = ent.file_name();
            let s = name.to_string_lossy();
            if s.starts_with('.') || s == "target" || s == "node_modules" {
                continue;
            }
            let Ok(ft) = ent.file_type() else { continue };
            if ft.is_symlink() {
                continue;
            }
            if ft.is_dir() {
                count_workspace_files(&ent.path(), count);
            } else if ft.is_file() {
                *count += 1;
            }
        }
    }
}

fn list_workspace_files(dir: &Path, root: &Path, include_rs: bool, out: &mut Vec<String>) {
    if out.len() >= 120 {
        return;
    }
    if let Ok(rd) = fs::read_dir(dir) {
        let mut ents: Vec<_> = rd.flatten().collect();
        ents.sort_by_key(|e| e.file_name());
        for ent in ents {
            if out.len() >= 120 {
                break;
            }
            let name = ent.file_name();
            let s = name.to_string_lossy();
            let keep_dot = include_rs && dir == root && s == ".rs";
            if (!keep_dot && s.starts_with('.')) || s == "target" || s == "node_modules" {
                continue;
            }
            let Ok(ft) = ent.file_type() else { continue };
            if ft.is_symlink() {
                continue;
            }
            if ft.is_dir() {
                list_workspace_files(&ent.path(), root, include_rs, out);
            } else if ft.is_file() {
                let p = ent.path();
                if let Ok(rel) = p.strip_prefix(root) {
                    out.push(rel.to_string_lossy().into_owned());
                }
            }
        }
    }
}

fn run_git_cmd(dir: &Path, args: &[&str]) -> std::result::Result<String, String> {
    let out = std::process::Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .output()
        .map_err(|e| format!("git spawn failed: {e}"))?;
    if out.status.success() {
        Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
    } else {
        let err = String::from_utf8_lossy(&out.stderr).trim().to_string();
        let stdout = String::from_utf8_lossy(&out.stdout).trim().to_string();
        Err(if !err.is_empty() {
            err
        } else if !stdout.is_empty() {
            stdout
        } else {
            format!("git {} failed", args.first().copied().unwrap_or("cmd"))
        })
    }
}

fn ensure_rs_git_excluded(master_dir: &Path) {
    let exclude = master_dir.join(".git/info/exclude");
    if let Some(parent) = exclude.parent() {
        let _ = fs::create_dir_all(parent);
    }
    let cur = fs::read_to_string(&exclude).unwrap_or_default();
    if !cur.lines().any(|l| matches!(l.trim(), ".rs" | ".rs/")) {
        let mut next = cur;
        if !next.is_empty() && !next.ends_with('\n') {
            next.push('\n');
        }
        next.push_str(".rs/\n");
        let _ = atomic_write(&exclude, &next);
    }
}

const MAX_SWARM_WORKERS: usize = 19;

fn collect_swarm_members(rcfg: &RailConfig, master: &str) -> Option<Vec<(String, SwarmLink)>> {
    let is_master = rcfg.project_swarms.get(master).is_some_and(|s| s.branch.is_empty() || s.master == master)
        || rcfg.project_swarms.values().any(|s| !s.branch.is_empty() && s.master == master);
    if !is_master {
        return None;
    }
    let mut workers: Vec<(String, SwarmLink)> = rcfg
        .project_swarms
        .iter()
        .filter(|(k, s)| k.as_str() != master && s.master == master)
        .map(|(k, s)| (k.clone(), s.clone()))
        .collect();
    workers.sort_by(|a, b| a.0.cmp(&b.0));
    Some(workers)
}

fn plan_swarm_workers(
    base: &str,
    master_prof: &str,
    wp_arr: Option<&Vec<Value>>,
) -> std::result::Result<Vec<(String, String, String)>, (u16, String)> {
    let raw_profs: Vec<String> = match wp_arr {
        Some(arr) if !arr.is_empty() => arr.iter().map(|v| v.as_str().unwrap_or("").trim().to_string()).collect(),
        _ => vec![master_prof.to_string()],
    };
    if raw_profs.len() > MAX_SWARM_WORKERS {
        return Err((400, format!("Maximum {MAX_SWARM_WORKERS} workers (20 total) per swarm")));
    }
    let mut workers = Vec::with_capacity(raw_profs.len());
    for (idx, prof) in raw_profs.into_iter().enumerate() {
        let slug = format!("{base}-{}", idx + 1);
        if !is_valid_slug(&slug) {
            return Err((400, "Swarm name too long".into()));
        }
        let branch = format!("swarm/{slug}");
        workers.push((slug, branch, prof));
    }
    Ok(workers)
}

fn swarm_init_master_repo(master_dir: &Path) -> std::result::Result<(), String> {
    fs::create_dir_all(master_dir).map_err(|e| e.to_string())?;
    set_project_git(master_dir, true).map_err(|e| e.to_string())?;
    ensure_rs_git_excluded(master_dir);
    if run_git_cmd(master_dir, &["rev-parse", "--verify", "HEAD"]).is_err() {
        run_git_cmd(
            master_dir,
            &["-c", "user.name=RailBot", "-c", "user.email=railbot@local", "commit", "--allow-empty", "-m", "init"],
        )?;
    }
    Ok(())
}

fn swarm_spawn_worktree(master_dir: &Path, wt_dir: &Path, branch: &str) -> std::result::Result<(), String> {
    run_git_cmd(master_dir, &["worktree", "add", "-b", branch, &wt_dir.display().to_string(), "HEAD"])?;
    Ok(())
}

fn swarm_remove_worktree(master_dir: &Path, wt_dir: &Path, branch: &str) {
    if master_dir.is_dir() {
        let _ = run_git_cmd(master_dir, &["worktree", "remove", "--force", &wt_dir.display().to_string()]);
        if !branch.is_empty() {
            let _ = run_git_cmd(master_dir, &["branch", "-D", branch]);
        }
    }
    if wt_dir.exists() {
        let _ = fs::remove_dir_all(wt_dir);
    }
}

fn swarm_checkpoint_master(master_dir: &Path, master_name: &str) -> std::result::Result<(), (u16, String)> {
    ensure_rs_git_excluded(master_dir);
    let dirty = run_git_cmd(master_dir, &["status", "--porcelain"]).map_err(|e| (500, e))?;
    if !dirty.is_empty() {
        run_git_cmd(master_dir, &["add", "-A"]).map_err(|e| (500, e))?;
        let msg = format!("swarm: checkpoint {master_name}");
        run_git_cmd(master_dir, &["-c", "user.name=RailBot", "-c", "user.email=railbot@local", "commit", "-m", &msg])
            .map_err(|e| (500, e))?;
    }
    Ok(())
}

fn swarm_squash_merge_worker(
    master_dir: &Path,
    wt_dir: &Path,
    worker_name: &str,
    branch: &str,
) -> std::result::Result<(), (u16, String)> {
    ensure_rs_git_excluded(master_dir);
    let wt_dirty = run_git_cmd(wt_dir, &["status", "--porcelain"]).map_err(|e| (500, e))?;
    if !wt_dirty.is_empty() {
        run_git_cmd(wt_dir, &["add", "-A"]).map_err(|e| (500, e))?;
        let msg = format!("swarm: {worker_name}");
        run_git_cmd(wt_dir, &["-c", "user.name=RailBot", "-c", "user.email=railbot@local", "commit", "-m", &msg])
            .map_err(|e| (500, e))?;
    }
    let ahead = run_git_cmd(master_dir, &["rev-list", "--count", &format!("HEAD..{branch}")]).map_err(|e| (500, e))?;
    if ahead.trim() == "0" {
        return Err((400, format!("No changes to merge in '{worker_name}'")));
    }
    let master_name = master_dir.file_name().and_then(|n| n.to_str()).unwrap_or("master");
    swarm_checkpoint_master(&master_dir, master_name)?;
    if let Err(e) = run_git_cmd(master_dir, &["merge", "--squash", branch]) {
        let _ = run_git_cmd(master_dir, &["reset", "--merge"]);
        return Err((409, format!("Merge conflict (master left clean): {e}")));
    }
    let merge_msg = format!("swarm: merge {worker_name}");
    run_git_cmd(master_dir, &["-c", "user.name=RailBot", "-c", "user.email=railbot@local", "commit", "-m", &merge_msg])
        .map_err(|e| (500, e))?;
    Ok(())
}

fn next_swarm_color(cfg: &RailConfig) -> u8 {
    let used: HashSet<u8> = cfg.project_swarms.values().map(|s| s.color % 6).collect();
    (0..6u8).find(|c| !used.contains(c)).unwrap_or((cfg.project_swarms.len() % 6) as u8)
}

fn save_profile_ws_cfg(proj_dir: &Path, prof_name: &str) -> std::result::Result<(), (u16, String)> {
    if prof_name.is_empty() || prof_name.contains("..") {
        return Err((400, "Invalid profile name".into()));
    }
    let Some(prof) = Profile::load(prof_name) else {
        return Err((400, format!("Profile '{prof_name}' not found")));
    };
    let is_agent = !is_chat_profile(prof_name);
    let cfg = WorkspaceConfig {
        profile_name: if is_agent { prof_name.to_string() } else { "chat".into() },
        is_agent,
        tier: prof.tier,
        adapters: prof.adapters,
        delegate: prof.delegate,
    };
    cfg.save(proj_dir).map_err(|e| (500, e.to_string()))
}

fn set_project_git(proj_dir: &Path, enable: bool) -> Result<bool> {
    let git_path = proj_dir.join(".git");
    if enable {
        if git_path.exists() {
            return Ok(true);
        }
        let out = std::process::Command::new("git").arg("-C").arg(proj_dir).arg("init").output()?;
        if !out.status.success() {
            let msg = String::from_utf8_lossy(&out.stderr).trim().to_string();
            anyhow::bail!("{}", if msg.is_empty() { "git init failed".into() } else { msg });
        }
        Ok(true)
    } else {
        match fs::symlink_metadata(&git_path) {
            Ok(meta) => {
                if meta.is_dir() && !meta.file_type().is_symlink() {
                    fs::remove_dir_all(&git_path)?;
                } else {
                    fs::remove_file(&git_path)?;
                }
                Ok(false)
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
            Err(e) => Err(e.into()),
        }
    }
}

fn clean_project_dir(proj_dir: &Path) -> Result<usize> {
    let mut removed = 0;
    if let Ok(rd) = fs::read_dir(proj_dir) {
        for ent in rd.flatten() {
            let s = ent.file_name().to_string_lossy().into_owned();
            if s == ".rs" || s == ".git" {
                continue;
            }
            let p = ent.path();
            let meta = fs::symlink_metadata(&p)?;
            if meta.is_dir() && !meta.file_type().is_symlink() {
                fs::remove_dir_all(&p)?;
            } else {
                fs::remove_file(&p)?;
            }
            removed += 1;
        }
    }
    Ok(removed)
}

fn export_session_markdown(sess: &SessionState) -> Result<(String, String)> {
    let filename = "chat.md";
    let file_path = sess.workspace.join(".rs/transcripts").join(filename);
    let mut md = format!("# Transcript — {}\n\n", sess.project_name);
    for item in &sess.ui_history {
        match item.role.as_str() {
            "user" => {
                let text = item.content.as_deref().unwrap_or("");
                md.push_str(&format!("**User:**\n\n{text}\n\n---\n\n"));
            }
            "assistant" => {
                if let Some(ref r) = item.reasoning {
                    md.push_str(&format!("> *Thinking:* {}\n\n", r.replace('\n', "\n> ")));
                }
                if let Some(ref text) = item.content {
                    md.push_str(&format!("**Assistant:**\n\n{text}\n\n---\n\n"));
                }
            }
            "tool_card" => {
                let name = item.name.as_deref().unwrap_or("tool");
                let brief = item.brief.as_deref().unwrap_or("");
                let sum = item.summary.as_deref().unwrap_or("Done");
                md.push_str(&format!("- `{name}({brief})` → {sum}\n\n"));
                if name == "run_command" {
                    if let Some(raw) = item.raw.as_deref() {
                        let tail = raw.trim_start().strip_prefix(sum).unwrap_or(raw).trim();
                        if !tail.is_empty() {
                            let clipped: String = tail.chars().take(4000).collect();
                            md.push_str(&format!("````text\n{clipped}\n````\n\n"));
                        }
                    }
                }
            }
            "peer_call" => {
                let target = item.name.as_deref().unwrap_or("peer");
                let body = item.content.as_deref().unwrap_or("");
                md.push_str(&format!("**Peer ({target}):**\n\n{body}\n\n---\n\n"));
            }
            _ => {}
        }
    }
    atomic_write(&file_path, &md)?;
    Ok((format!(".rs/transcripts/{filename}"), md))
}

fn ui_items_from_messages(msgs: &[ChatMessage]) -> Vec<UiTurnItem> {
    let mut out = Vec::new();
    let mut i = 0;
    while i < msgs.len() {
        let m = &msgs[i];
        match m.role.as_str() {
            "user" => {
                let (content, images) = match &m.content {
                    Value::String(s) => (if s.is_empty() { None } else { Some(s.clone()) }, None),
                    Value::Array(parts) => {
                        let mut txt = String::new();
                        let mut imgs = Vec::new();
                        for p in parts {
                            if let Some(t) = p.get("text").and_then(|v| v.as_str()) {
                                txt.push_str(t);
                            } else if let Some(u) = p.pointer("/image_url/url").and_then(|v| v.as_str()) {
                                imgs.push(u.to_string());
                            }
                        }
                        (if txt.is_empty() { None } else { Some(txt) }, if imgs.is_empty() { None } else { Some(imgs) })
                    }
                    _ => (None, None),
                };
                out.push(UiTurnItem { role: "user".into(), content, images, ..Default::default() });
            }
            "assistant" => {
                let txt = m.content_as_str();
                if !txt.is_empty() || m.reasoning_content.is_some() {
                    out.push(UiTurnItem {
                        role: "assistant".into(),
                        content: if txt.is_empty() { None } else { Some(txt.to_string()) },
                        reasoning: m.reasoning_content.clone(),
                        ..Default::default()
                    });
                }
                if let Some(calls) = m.tool_calls.as_ref().and_then(|v| v.as_array()) {
                    let mut tool_outputs: HashMap<&str, &str> = HashMap::new();
                    let mut j = i + 1;
                    while j < msgs.len() && msgs[j].role == "tool" {
                        if let Some(id) = msgs[j].tool_call_id.as_deref() {
                            tool_outputs.insert(id, msgs[j].content_as_str());
                        }
                        j += 1;
                    }
                    for c in calls {
                        let cid = c["id"].as_str().unwrap_or("");
                        let cname = c["function"]["name"].as_str().unwrap_or("tool");
                        let raw_a = c["function"]["arguments"].as_str().unwrap_or("{}");
                        let brief = serde_json::from_str::<Value>(raw_a)
                            .ok()
                            .and_then(|v| {
                                v.get("path")
                                    .or_else(|| v.get("command"))
                                    .or_else(|| v.get("pattern"))
                                    .and_then(|x| x.as_str())
                                    .map(ToString::to_string)
                            })
                            .unwrap_or_default();
                        let res_txt = tool_outputs.get(cid).copied().unwrap_or("");
                        let ok = !res_txt.starts_with("[tool error]") && !res_txt.starts_with("[denied]");
                        let summary = res_txt.lines().next().unwrap_or("Done").trim().to_string();
                        out.push(UiTurnItem {
                            role: "tool_card".into(),
                            name: Some(cname.into()),
                            brief: Some(brief),
                            ok: Some(ok),
                            summary: Some(summary),
                            raw: if res_txt.is_empty() { None } else { Some(res_txt.to_string()) },
                            ..Default::default()
                        });
                    }
                    i = j;
                    continue;
                }
            }
            _ => {}
        }
        i += 1;
    }
    out
}

fn save_rail_session(sess: &SessionState) {
    let r_str = sess.reasoning.as_ref().map(|r| match r {
        ReasoningSetting::Tokens(n) => n.to_string(),
        ReasoningSetting::Tier(t) => t.clone(),
    });
    let snap = state::WorkspaceSession {
        messages: sess.llm_history.iter().skip(1).cloned().collect(),
        ui_history: serde_json::to_value(&sess.ui_history).ok(),
        last_stats: sess.last_stats.as_ref().and_then(|s| serde_json::to_value(s).ok()),
        active_skills: sess.active_skills.clone(),
        reasoning: Some(r_str.unwrap_or_default()),
    };
    state::save_workspace_session(&sess.workspace, &snap);
}

fn is_synthetic_user_msg(m: &ChatMessage) -> bool {
    let t = chat_msg_text(m);
    t.starts_with("[Peer check -> @") || t.starts_with("[Auto-Rescue from @") || t.starts_with("[Rescue from @")
}

fn rewind_session_at(sess: &mut SessionState, ui_index: usize) -> std::result::Result<(), &'static str> {
    if ui_index >= sess.ui_history.len() || sess.ui_history[ui_index].role != "user" {
        return Err("Invalid rewind index");
    }
    let users_from_idx = sess.ui_history[ui_index..].iter().filter(|item| item.role == "user").count();
    let mut seen_tail = 0usize;
    let mut llm_cut = None;
    for idx in (1..sess.llm_history.len()).rev() {
        let m = &sess.llm_history[idx];
        if m.role == "user" && !is_synthetic_user_msg(m) {
            seen_tail += 1;
            if seen_tail == users_from_idx {
                llm_cut = Some(idx);
                break;
            }
        }
    }
    let Some(cut) = llm_cut else {
        return Err("Cannot rewind into compacted history; use Reset");
    };
    sess.ui_history.truncate(ui_index);
    sess.llm_history.truncate(cut);
    sess.generation += 1;
    sess.cancel_flag.store(true, Ordering::SeqCst);
    if sess.ui_history.is_empty() {
        sess.last_stats = None;
    } else if let Some(ref mut st) = sess.last_stats {
        let chars: usize = sess.llm_history.iter().map(|m| m.content_as_str().chars().count()).sum();
        st.prompt_tokens = (chars * 10) / 36;
        st.completion_tokens = 0;
    }
    save_rail_session(sess);
    Ok(())
}

fn set_last_project(root: &Path, name: &str) {
    let _guard = RAIL_CFG_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let cfg_path = root.join("plugins/railbot/config.json");
    if let Ok(mut cfg) = RailConfig::load_for_write(&cfg_path) {
        if cfg.last_project.as_deref() != Some(name) {
            cfg.last_project = Some(name.to_string());
            let _ = cfg.save(&cfg_path);
        }
    }
}

fn resolve_req_project(
    root: &Path,
    cfg: &RailConfig,
    requested: Option<&str>,
    fallback: &str,
) -> std::result::Result<String, (u16, String)> {
    let Some(p) = requested.map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok(fallback.to_string());
    };
    if !is_valid_slug(p) || !project_dir_in(root, cfg, p).is_dir() {
        return Err((400, "Invalid or missing project".into()));
    }
    Ok(p.to_string())
}

fn build_user_chat_message(text: &str, images: &[String]) -> ChatMessage {
    if images.is_empty() {
        return ChatMessage::user(text);
    }
    let mut parts = Vec::with_capacity(images.len() + 1);
    if !text.is_empty() {
        parts.push(json!({ "type": "text", "text": text }));
    }
    for url in images {
        parts.push(json!({ "type": "image_url", "image_url": { "url": url } }));
    }
    ChatMessage {
        role: "user".into(),
        content: Value::Array(parts),
        reasoning_content: None,
        tool_calls: None,
        tool_call_id: None,
    }
}

fn filter_read_only_tools(a: Value, b: Value) -> Value {
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    for arr in [a, b] {
        if let Value::Array(items) = arr {
            for item in items {
                if let Some(name) = item.pointer("/function/name").and_then(|v| v.as_str()) {
                    if tools::is_read_only_tool(name) && seen.insert(name.to_string()) {
                        out.push(item);
                    }
                }
            }
        }
    }
    Value::Array(out)
}

fn call_bot_schema(collabs: &[String]) -> Value {
    json!({
        "type": "function",
        "function": {
            "name": "call_bot",
            "description": "Consult a collaborator project bot (strictly read-only on your workspace) for review, verification, or a second opinion.",
            "parameters": {
                "type": "object",
                "properties": {
                    "target": {
                        "type": "string",
                        "enum": collabs,
                        "description": "Target collaborator project name"
                    },
                    "task": {
                        "type": "string",
                        "description": "Specific question or review instruction for the collaborator"
                    },
                    "context": {
                        "type": "string",
                        "description": "Optional brief context or file paths to inspect"
                    }
                },
                "required": ["target", "task"]
            }
        }
    })
}

fn strip_json_fence(raw: &str) -> String {
    let t = raw.trim();
    if let Some(rest) = t.strip_prefix("```") {
        let body = rest.split_once('\n').map(|(_, b)| b).unwrap_or(rest);
        return body.trim_end_matches("```").trim().to_string();
    }
    t.to_string()
}

fn parse_profile_collab_raw(raw: &str, active_project: &str) -> (Vec<String>, String) {
    let (fm, _) = split_frontmatter(raw);
    let mut collabs = Vec::new();
    let mut mode = "last_turn".to_string();
    for (key, val) in fm {
        let clean = val.trim_matches(['[', ']', '"', '\'']);
        if matches!(key, "collaborator" | "collaborators") {
            for item in clean.split(',') {
                let slug = item.trim().trim_matches(['"', '\'']).to_ascii_lowercase();
                if is_valid_slug(&slug) && slug != active_project && !collabs.contains(&slug) && collabs.len() < 8 {
                    collabs.push(slug);
                }
            }
        } else if key == "call_mode" {
            let m = clean.trim().to_ascii_lowercase();
            if matches!(m.as_str(), "full" | "last_turn" | "none") {
                mode = m;
            }
        }
    }
    (collabs, mode)
}

fn parse_profile_provider_raw(raw: &str) -> Option<String> {
    split_frontmatter(raw).0.into_iter().find_map(|(k, v)| {
        (k == "provider")
            .then(|| v.trim_matches(['"', '\'', ' ']))
            .filter(|s| !s.is_empty())
            .map(|s| s.to_ascii_uppercase())
    })
}

fn resolve_collaborators(root: &Path, active_project: &str, prof_name: &str) -> (Vec<String>, String) {
    let cfg = RailConfig::load(&root.join("plugins/railbot/config.json"));
    let (fm_collabs, mode) = find_profile_text_in(&root.join("profiles"), prof_name)
        .as_deref()
        .map(|r| parse_profile_collab_raw(r, active_project))
        .unwrap_or_else(|| (Vec::new(), "last_turn".into()));
    let source = cfg.project_collabs.get(active_project).cloned().unwrap_or(fm_collabs);
    let collabs =
        source.into_iter().filter(|s| s != active_project && project_dir_in(root, &cfg, s).is_dir()).collect();
    (collabs, mode)
}

fn find_env_slot_val(lines: &[&str], key: &str, require_valid_key: bool) -> Option<String> {
    // Only uncommented API keys count as active; commented slots stay disabled.
    let states: &[bool] = if require_valid_key { &[false] } else { &[false, true] };
    for &commented in states {
        for &l in lines {
            let t = l.trim();
            if t.starts_with('#') != commented {
                continue;
            }
            let u = if commented { t.trim_start_matches('#').trim() } else { t };
            if is_env_key(u, key) {
                let val = extract_quoted_val(u).trim();
                if !val.is_empty() && (!require_valid_key || is_valid_slot_val(val)) {
                    return Some(val.to_string());
                }
            }
        }
    }
    None
}

fn normalize_chat_url_rail(url: &str) -> String {
    let trimmed = url.trim().trim_end_matches('/');
    if trimmed.ends_with("/v1") || trimmed.ends_with("/openai") || trimmed.ends_with("/v1beta") {
        format!("{trimmed}/chat/completions")
    } else {
        url.trim().to_string()
    }
}

fn parse_model_list_rail(raw: &str) -> (String, Vec<String>) {
    let mut parts = raw.split(',').map(str::trim).filter(|s| !s.is_empty()).map(ToString::to_string);
    let primary = parts.next().unwrap_or_else(|| "default".to_string());
    (primary, parts.collect())
}

fn resolve_slot_provider_from_env(
    env_content: &str,
    slot: &str,
    max_tokens: usize,
) -> std::result::Result<ProviderConfig, String> {
    resolve_slot_provider_from_env_ex(env_content, slot, max_tokens, true)
}

fn resolve_slot_provider_from_env_ex(
    env_content: &str,
    slot: &str,
    max_tokens: usize,
    require_active_key: bool,
) -> std::result::Result<ProviderConfig, String> {
    let s = slot.trim().to_ascii_uppercase();
    if s == "LOCAL" {
        let lines: Vec<&str> = env_content.lines().collect();
        return Ok(ProviderConfig {
            base_url: format!("http://127.0.0.1:{}/v1/chat/completions", get_local_port()),
            api_key: "not-needed".into(),
            model: find_env_slot_val(&lines, "LOCAL_MODEL", false).unwrap_or_else(|| "local-model".into()),
            fallback_models: Vec::new(),
            max_tokens,
        });
    }

    let lines: Vec<&str> = env_content.lines().collect();
    if let Some(&(_, slot_name, def_url, def_model)) = DIRECT_PROVIDERS.iter().find(|&&(pfx, _, _, _)| pfx == s) {
        let api_key = if require_active_key {
            find_env_slot_val(&lines, &format!("{s}_API_KEY"), true)
                .ok_or_else(|| format!("{slot_name} ({s}) is not active in .env — activate it in Settings"))?
        } else {
            String::new()
        };
        let raw_model = find_env_slot_val(&lines, &format!("{s}_MODEL"), false).unwrap_or_else(|| def_model.into());
        let (model, fallback_models) = parse_model_list_rail(&raw_model);
        let base_url = normalize_chat_url_rail(
            &find_env_slot_val(&lines, &format!("{s}_URL"), false).unwrap_or_else(|| def_url.into()),
        );
        return Ok(ProviderConfig { base_url, api_key, model, fallback_models, max_tokens });
    }

    let custom_idx = if s == "CUSTOM" {
        Some(1)
    } else {
        s.strip_prefix("CUSTOM").and_then(|n| n.parse::<u8>().ok()).filter(|&n| (1..=9).contains(&n))
    };
    if let Some(i) = custom_idx {
        let pfx = format!("CUSTOM{i}");
        let legacy = i == 1;
        let api_key = if require_active_key {
            find_env_slot_val(&lines, &format!("{pfx}_API_KEY"), true)
                .or_else(|| legacy.then(|| find_env_slot_val(&lines, "CUSTOM_API_KEY", true)).flatten())
                .ok_or_else(|| {
                    let label = find_env_slot_val(&lines, &format!("{pfx}_NAME"), false)
                        .map(|n| format!("{n} ({pfx})"))
                        .unwrap_or_else(|| pfx.clone());
                    format!("{label} is not active in .env — activate it in Settings")
                })?
        } else {
            String::new()
        };
        let base_url = normalize_chat_url_rail(
            &find_env_slot_val(&lines, &format!("{pfx}_URL"), false)
                .or_else(|| legacy.then(|| find_env_slot_val(&lines, "CUSTOM_URL", false)).flatten())
                .unwrap_or_else(|| "https://api.deepseek.com/chat/completions".into()),
        );
        let raw_model = find_env_slot_val(&lines, &format!("{pfx}_MODEL"), false)
            .or_else(|| legacy.then(|| find_env_slot_val(&lines, "CUSTOM_MODEL", false)).flatten())
            .unwrap_or_else(|| "default".into());
        let (model, fallback_models) = parse_model_list_rail(&raw_model);
        return Ok(ProviderConfig { base_url, api_key, model, fallback_models, max_tokens });
    }

    Err(format!("Unknown provider slot '{slot}'"))
}

fn apply_ctx_override(mut cfg: ProviderConfig, ctx_override: Option<usize>) -> ProviderConfig {
    if let Some(ctx) = ctx_override {
        cfg.max_tokens = ctx;
    }
    cfg
}

async fn resolve_peer_provider(
    slot_opt: Option<&str>,
    ctx_override: Option<usize>,
) -> std::result::Result<ProviderConfig, String> {
    let eff_max = ctx_override.unwrap_or_else(get_max_tokens);
    let Some(slot) = slot_opt.map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok(apply_ctx_override(ProviderConfig::load().await, ctx_override));
    };
    if slot.eq_ignore_ascii_case("LOCAL") {
        let mut cfg = resolve_slot_provider_from_env("", "LOCAL", eff_max)?;
        if cfg.model == "local-model" {
            let client =
                reqwest::Client::builder().timeout(std::time::Duration::from_millis(150)).build().unwrap_or_default();
            let m_url = format!("http://127.0.0.1:{}/v1/models", get_local_port());
            if let Ok(resp) = client.get(&m_url).send().await {
                if let Ok(json) = resp.json::<Value>().await {
                    if let Some(id) = pick_active_model_from_list(&json) {
                        cfg.model = id;
                    }
                }
            }
        }
        return Ok(cfg);
    }
    let env_content = fs::read_to_string(get_env_path()).unwrap_or_default();
    resolve_slot_provider_from_env(&env_content, slot, eff_max)
}

fn linked_model_for_project(cfg: &RailConfig, project: &str) -> Option<String> {
    cfg.model_projects.iter().find(|(_, p)| p.as_str() == project).map(|(m, _)| m.clone())
}

fn find_cloud_slot_for_model(slots: &[EnvSlotView], model: &str) -> Option<String> {
    let target = model.trim();
    if target.is_empty() {
        return None;
    }
    slots.iter().find(|s| s.model.split(',').any(|m| m.trim().eq_ignore_ascii_case(target))).map(|s| s.id.clone())
}

async fn resolve_active_project_provider(
    root: &Path,
    cfg: &RailConfig,
    project: &str,
    prof_name: &str,
    ctx_override: Option<usize>,
    global_provider: ProviderConfig,
    require_active: bool,
) -> std::result::Result<ProviderConfig, String> {
    let manual_override = cfg.project_providers.get(project).map(String::as_str).filter(|s| !s.is_empty());
    // Explicit project_providers overrides ("DEFAULT" or slot) always beat model_projects.
    if manual_override == Some("DEFAULT") {
        return Ok(apply_ctx_override(global_provider, ctx_override));
    }
    let explicit_slot = effective_project_provider(root, cfg, project, prof_name);
    let linked_model = if manual_override.is_some() { None } else { linked_model_for_project(cfg, project) };

    if explicit_slot.as_deref().is_some_and(|s| s.eq_ignore_ascii_case("LOCAL")) {
        if let Ok(p) = resolve_peer_provider(Some("LOCAL"), ctx_override).await {
            return Ok(p);
        }
        return Ok(apply_ctx_override(global_provider, ctx_override));
    }

    let slot = explicit_slot.or_else(|| {
        let lm = linked_model.as_deref()?;
        let (slots, _, _) = read_env_slots(&get_env_path());
        find_cloud_slot_for_model(&slots, lm)
    });

    if let Some(slot_id) = slot {
        let mut p = if require_active {
            resolve_peer_provider(Some(&slot_id), ctx_override).await?
        } else {
            let eff_max = ctx_override.unwrap_or_else(get_max_tokens);
            let env_content = fs::read_to_string(get_env_path()).unwrap_or_default();
            resolve_slot_provider_from_env_ex(&env_content, &slot_id, eff_max, false)?
        };
        if let Some(lm) = linked_model {
            p.model = lm;
        }
        return Ok(p);
    }

    Ok(apply_ctx_override(global_provider, ctx_override))
}

fn chat_msg_text(m: &ChatMessage) -> String {
    match &m.content {
        Value::String(s) => s.clone(),
        Value::Array(parts) => {
            parts.iter().filter_map(|p| p.get("text").and_then(|v| v.as_str())).collect::<Vec<_>>().join("\n")
        }
        _ => String::new(),
    }
}

fn truncate_chars(s: &str, max_chars: usize) -> String {
    match s.char_indices().nth(max_chars) {
        Some((idx, _)) => format!("{}...[truncated]", &s[..idx]),
        None => s.to_string(),
    }
}

fn peer_reply_cap(ctx: usize) -> usize {
    if ctx >= 65_536 {
        16_000
    } else if ctx >= 16_384 {
        8_000
    } else {
        4_000
    }
}

fn condense_for_caller(s: &str, max_chars: usize) -> String {
    let mut out = String::with_capacity(s.len().min(max_chars));
    let mut blank_run = 0u8;
    for line in s.trim().lines() {
        if line.trim().is_empty() {
            blank_run += 1;
            if blank_run <= 1 && !out.is_empty() {
                out.push('\n');
            }
        } else {
            blank_run = 0;
            if !out.is_empty() {
                out.push('\n');
            }
            out.push_str(line);
        }
    }
    truncate_chars(&out, max_chars)
}

fn build_peer_envelope(
    caller_project: &str,
    mode: &str,
    prompt: &str,
    extra_context: Option<&str>,
    caller_history: &[ChatMessage],
    ws_files: &[String],
) -> String {
    let mut parts = Vec::new();
    parts.push(format!("Caller workspace: {caller_project}"));
    if ws_files.is_empty() {
        parts.push("Workspace files: (none)".into());
    } else {
        let shown: Vec<&str> = ws_files.iter().take(60).map(String::as_str).collect();
        let more = ws_files.len().saturating_sub(shown.len());
        let suffix = if more > 0 { format!(" (+{more} more)") } else { String::new() };
        parts.push(format!("Workspace files: {}{suffix}", shown.join(", ")));
    }

    let turns: Vec<&ChatMessage> = caller_history.iter().filter(|m| m.role != "system").collect();
    if mode == "full" {
        let mut digest = Vec::new();
        let mut total = 0usize;
        for m in turns.iter().rev() {
            let line = match m.role.as_str() {
                "user" => {
                    let t = chat_msg_text(m);
                    if t.trim().is_empty() {
                        continue;
                    }
                    format!("User: {}", truncate_chars(t.trim(), 2000))
                }
                "assistant" => {
                    let t = chat_msg_text(m);
                    let tc_brief = m.tool_calls.as_ref().and_then(|v| v.as_array()).map(|arr| {
                        arr.iter()
                            .filter_map(|c| c.pointer("/function/name").and_then(|x| x.as_str()))
                            .collect::<Vec<_>>()
                            .join(", ")
                    });
                    match (t.trim().is_empty(), tc_brief) {
                        (false, Some(tc)) if !tc.is_empty() => {
                            format!("Assistant [tools: {tc}]: {}", truncate_chars(t.trim(), 3000))
                        }
                        (false, _) => format!("Assistant: {}", truncate_chars(t.trim(), 3000)),
                        (true, Some(tc)) if !tc.is_empty() => format!("Assistant [tools: {tc}]"),
                        _ => continue,
                    }
                }
                "tool" => {
                    let first = m.content_as_str().lines().next().unwrap_or("").trim();
                    if first.is_empty() {
                        continue;
                    }
                    format!("Tool: {}", truncate_chars(first, 180))
                }
                _ => continue,
            };
            if total + line.len() > 20000 && !digest.is_empty() {
                break;
            }
            total += line.len();
            digest.push(line);
        }
        if !digest.is_empty() {
            digest.reverse();
            parts.push(format!("--- Caller Transcript (full mode) ---\n{}", digest.join("\n\n")));
        }
    } else if mode == "last_turn" {
        let last_user = turns.iter().rev().find(|m| m.role == "user").map(|m| chat_msg_text(m)).unwrap_or_default();
        let last_asst = turns
            .iter()
            .rev()
            .find(|m| m.role == "assistant" && !chat_msg_text(m).trim().is_empty())
            .map(|m| chat_msg_text(m))
            .unwrap_or_default();
        let mut ctx_lines = Vec::new();
        if !last_user.trim().is_empty() {
            ctx_lines.push(format!("Last user message: {}", truncate_chars(last_user.trim(), 1500)));
        }
        if !last_asst.trim().is_empty() {
            ctx_lines.push(format!("Caller's last response:\n{}", truncate_chars(last_asst.trim(), 4000)));
        }
        if !ctx_lines.is_empty() {
            parts.push(format!("--- Last Turn Context ---\n{}", ctx_lines.join("\n\n")));
        }
    }

    if let Some(ex) = extra_context.map(str::trim).filter(|s| !s.is_empty()) {
        parts.push(format!("Additional context: {}", truncate_chars(ex, 2000)));
    }
    parts.push(format!("--- Request for You ---\n{}", prompt.trim()));
    parts.join("\n\n")
}

fn validate_peer_target(root: &Path, caller: &str, target: &str) -> std::result::Result<PathBuf, (u16, String)> {
    if !is_valid_slug(target) || target == caller {
        return Err((400, "Invalid target project".into()));
    }
    let rcfg = RailConfig::load(&root.join("plugins/railbot/config.json"));
    let dir = project_dir_in(root, &rcfg, target);
    if !dir.is_dir() {
        return Err((404, "Target project not found".into()));
    }
    Ok(dir)
}

fn short_provider_tag(base_url: &str) -> String {
    if is_local_endpoint(base_url) {
        return "local".into();
    }
    let ep = format_endpoint(base_url).to_ascii_lowercase();
    if ep == "googleapis" || ep.contains("googleapis.com") {
        return "gemini".into();
    }
    ep.trim_start_matches("api.")
        .trim_start_matches("www.")
        .split('.')
        .next()
        .filter(|s| !s.is_empty())
        .unwrap_or("cloud")
        .to_string()
}

struct PeerCallOutput {
    synthesis: String,
    elapsed_s: f64,
    trace: Vec<String>,
    provider_tag: String,
    model_info: String,
}

/// Saved session value wins ("" = model default); no saved value falls back to the profile.
fn resolve_reasoning(saved: Option<&str>, profile: &Option<ReasoningSetting>) -> Option<ReasoningSetting> {
    match saved {
        None => profile.clone(),
        Some(r) if r.is_empty() => None,
        Some(r) => ReasoningSetting::parse(r),
    }
}

async fn run_peer_call(
    root: &Path,
    caller_project: &str,
    caller_workspace: &Path,
    target_project: &str,
    mode: &str,
    prompt: &str,
    extra_context: Option<&str>,
    caller_history: &[ChatMessage],
    cancel_flag: Arc<AtomicBool>,
) -> std::result::Result<PeerCallOutput, String> {
    let target_dir = validate_peer_target(root, caller_project, target_project).map_err(|(_, e)| e)?;
    let t0 = Instant::now();
    let target_cfg = resolve_project_cfg(&root.join("profiles"), &target_dir, target_project);
    let target_is_agent = target_cfg.is_agent;
    let rail_cfg = RailConfig::load(&root.join("plugins/railbot/config.json"));
    let target_raw = find_profile_text_in(&root.join("profiles"), &target_cfg.profile_name);
    let target_provider_slot = effective_project_provider(root, &rail_cfg, target_project, &target_cfg.profile_name);
    let target_prof = target_raw
        .as_deref()
        .map(Profile::parse)
        .or_else(|| Profile::load(&target_cfg.profile_name))
        .unwrap_or_else(|| Profile::parse("ROLE: Assistant."));
    let target_saved = state::load_workspace_session(&target_dir);
    let target_reasoning = resolve_reasoning(target_saved.reasoning.as_deref(), &target_prof.reasoning_budget);

    let mut ws_files = Vec::new();
    list_workspace_files(caller_workspace, caller_workspace, false, &mut ws_files);

    let mut sys = build_system_prompt(&target_prof, caller_workspace, target_is_agent, &[]);
    sys.push_str(&format!(
        "\n\n[Peer Consultation Mode]\nYou ({target_project}) are assisting sibling workspace '{caller_project}' ({}).\n{}\nKeep your answer concise, actionable, and grounded in what you read.",
        caller_workspace.display(),
        if target_is_agent {
            "You have strictly read-only workspace tools (read_file, list_dir, search_code). Inspect files directly on demand; never attempt edits, commands, or recursive bot calls."
        } else {
            "Respond directly from the provided context."
        }
    ));

    let envelope = build_peer_envelope(caller_project, mode, prompt, extra_context, caller_history, &ws_files);
    let mut peer_history = vec![ChatMessage::system(sys), ChatMessage::user(envelope)];

    // Depth=1 guard: target receives only read-only workspace tools and never call_bot.
    let target_tools = if target_is_agent {
        let c4 = tools::get_tools_schema_with_mcp(&ToolTier::Core4, false, &[], &[]).await;
        let sm = tools::get_tools_schema_with_mcp(&ToolTier::Smol, false, &[], &[]).await;
        let ro = filter_read_only_tools(c4, sm);
        if ro.as_array().is_some_and(|a| !a.is_empty()) {
            Some(ro)
        } else {
            None
        }
    } else {
        None
    };

    let provider = resolve_peer_provider(target_provider_slot.as_deref(), target_prof.ctx).await?;
    let provider_tag = short_provider_tag(&provider.base_url);
    let model_info = format!("{} ({})", provider.model, format_endpoint(&provider.base_url));
    let client = LlmClient::new(provider);
    let boundary = SecurityBoundary::new_headless(caller_workspace);
    let max_rounds = if target_is_agent { get_max_rounds().min(8).max(2) } else { 1 };
    let mut trace = Vec::new();
    let mut last_reply = String::new();

    for round in 0..max_rounds {
        if cancel_flag.load(Ordering::SeqCst) {
            return Err("Peer call cancelled".into());
        }
        let tools_for_round = if round + 1 == max_rounds { None } else { target_tools.clone() };
        let res = client
            .stream_chat_raw_with_reasoning(
                &peer_history,
                tools_for_round,
                Some(cancel_flag.clone()),
                Some(target_reasoning.clone()),
                |_, _| {},
            )
            .await;
        let (reply, _reasoning, tool_calls, _stats) = res.map_err(|e| e.to_string())?;
        if !reply.trim().is_empty() {
            last_reply = reply.clone();
        }
        let Some(calls) = tool_calls.filter(|c| !c.is_empty() && target_is_agent && round + 1 < max_rounds) else {
            let synthesis = if reply.trim().is_empty() { last_reply } else { reply };
            if synthesis.trim().is_empty() {
                return Err("Peer bot returned an empty response".into());
            }
            return Ok(PeerCallOutput {
                synthesis,
                elapsed_s: t0.elapsed().as_secs_f64(),
                trace,
                provider_tag: provider_tag.clone(),
                model_info: model_info.clone(),
            });
        };

        let mut asst = ChatMessage::assistant(reply);
        asst.tool_calls = Some(Value::Array(calls.clone()));
        peer_history.push(asst);

        for c in calls {
            if cancel_flag.load(Ordering::SeqCst) {
                return Err("Peer call cancelled".into());
            }
            let cid = c["id"].as_str().unwrap_or("call_0").to_string();
            let cname = c["function"]["name"].as_str().unwrap_or("tool");
            let raw_a = c["function"]["arguments"].as_str().unwrap_or("{}");
            if !tools::is_read_only_tool(cname) {
                trace.push(format!("{cname}: denied (read-only)"));
                peer_history.push(ChatMessage::tool_response(
                    cid,
                    "[denied] Peer bots only have read-only workspace access.".into(),
                ));
                continue;
            }
            let args = if target_prof.adapters { adapter::repair_tool_args(cname, raw_a) } else { raw_a.to_string() };
            let parsed_peer = serde_json::from_str::<Value>(&args).unwrap_or_else(|_| json!({}));
            if tools::is_env_tool_blocked(cname, &parsed_peer, &boundary) {
                trace.push(format!("{cname}: denied (.env is zero-trust)"));
                peer_history.push(ChatMessage::tool_response(cid, "[denied] .env is always zero-trust.".into()));
                continue;
            }
            let brief = parsed_peer
                .get("path")
                .or_else(|| parsed_peer.get("pattern"))
                .and_then(|x| x.as_str())
                .map(ToString::to_string)
                .unwrap_or_default();
            let resp_txt = match tools::execute_tool_with_auth(cname, &args, caller_workspace, &boundary, false).await {
                Ok(o) => {
                    trace.push(format!("{cname}({brief}) -> {} line(s)", o.lines().count()));
                    o
                }
                Err(e) => {
                    trace.push(format!("{cname}({brief}) -> error: {e}"));
                    format!("[tool error] {e}")
                }
            };
            peer_history.push(ChatMessage::tool_response(cid, resp_txt));
        }
    }
    Err("Peer call exceeded max rounds".into())
}

async fn write_http_json(stream: &mut TcpStream, status: u16, body: &Value) -> Result<()> {
    let txt = serde_json::to_string(body)?;
    let hdr = format!(
        "HTTP/1.1 {status} OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        txt.len()
    );
    stream.write_all(hdr.as_bytes()).await?;
    stream.write_all(txt.as_bytes()).await?;
    Ok(())
}

// Cap at 10 MiB raw audio so base64 stays safely under Gemini's 20 MB inline limit.
const MAX_VOICE_AUDIO_BYTES: usize = 10 * 1024 * 1024;

const VOICE_HTML: &str = r##"<!doctype html>
<html lang="en">
<head>
<meta charset="utf-8" />
<meta name="viewport" content="width=device-width,initial-scale=1,maximum-scale=1,user-scalable=no" />
<meta http-equiv="Cache-Control" content="no-cache,no-store,must-revalidate" />
<title>RailBot Voice</title>
<style>
  * { box-sizing: border-box; margin: 0; padding: 0; }
  body { background: #0e1018; color: #ebfafa; font-family: ui-monospace, monospace; display: flex; flex-direction: column; align-items: center; justify-content: center; height: 100dvh; overflow: hidden; user-select: none; -webkit-user-select: none; touch-action: none; }
  .wrap { position: relative; display: flex; align-items: center; justify-content: center; width: 250px; height: 250px; }
  .ring { position: absolute; width: 214px; height: 214px; border-radius: 50%; border: 2px solid #37f499; opacity: 0; transition: transform .05s ease-out, opacity .2s ease; pointer-events: none; }
  button { position: relative; width: 204px; height: 204px; border-radius: 50%; border: 2.5px solid #37f499; background: #161925; color: #37f499; font: inherit; font-size: 16px; font-weight: 700; cursor: pointer; outline: none; touch-action: none; -webkit-touch-callout: none; z-index: 2; transition: background .15s, color .15s, transform .1s; }
  button.rec { background: #37f499; color: #05140a; transform: scale(1.03); }
  #st { margin-top: 28px; font-size: 12px; color: #8c98b5; text-transform: uppercase; letter-spacing: 2px; min-height: 18px; }
  #res { margin-top: 14px; font-size: 15px; color: #ebfafa; text-align: center; max-width: 86%; min-height: 44px; line-height: 1.45; word-break: break-word; }
</style>
</head>
<body>
  <div class="wrap"><div id="ring" class="ring"></div><button id="btn">HOLD TO SPEAK</button></div>
  <div id="st">Ready</div>
  <div id="res"></div>
<script>
const btn = document.getElementById("btn"), ring = document.getElementById("ring"), st = document.getElementById("st"), res = document.getElementById("res");
const q = new URLSearchParams(location.search);
let tok = q.get("token") || localStorage.getItem("rb_voice_tok") || "";
if (q.get("token")) localStorage.setItem("rb_voice_tok", tok);
let mr, chunks = [], actx, analyser, darr, anim = 0, uploading = false, mime = "";
for (const m of ["audio/webm;codecs=opus", "audio/webm", "audio/ogg;codecs=opus", "audio/mp4"]) {
  if (window.MediaRecorder && MediaRecorder.isTypeSupported(m)) { mime = m; break; }
}
navigator.mediaDevices.getUserMedia({ audio: { echoCancellation: true, noiseSuppression: true, autoGainControl: true } }).then((stream) => {
  actx = new (window.AudioContext || window.webkitAudioContext)();
  const src = actx.createMediaStreamSource(stream);
  analyser = actx.createAnalyser(); analyser.fftSize = 64; src.connect(analyser);
  darr = new Uint8Array(analyser.frequencyBinCount);
  mr = mime ? new MediaRecorder(stream, { mimeType: mime }) : new MediaRecorder(stream);
  mime = mr.mimeType || mime || "audio/webm";
  mr.ondataavailable = (e) => { if (e.data.size > 0) chunks.push(e.data); };
  mr.onstop = async () => {
    const blob = new Blob(chunks, { type: mime }); chunks = [];
    if (blob.size < 64) { st.textContent = "Hold longer to speak"; return; }
    if (blob.size > 10 * 1024 * 1024) { st.textContent = "Too long (>10 MB)"; return; }
    uploading = true;
    st.textContent = "Transcribing...";
    try {
      const r = await fetch(`/api/voice/upload?remote=1&token=${encodeURIComponent(tok)}`, {
        method: "POST", headers: { "Content-Type": mime, "X-Voice-Token": tok }, body: blob
      });
      const raw = await r.text();
      let j = {};
      try { j = JSON.parse(raw); } catch {}
      if (r.status === 401) throw new Error("Unauthorized");
      if (!r.ok) throw new Error(j.error || raw || "Upload failed");
      res.textContent = j.text ? `"${j.text}"` : "Silence detected.";
      st.textContent = j.text ? "Sent to RailBot" : "No speech";
    } catch (e) { st.textContent = e.message || "Failed"; }
    finally { uploading = false; }
  };
}).catch(() => { st.textContent = "Mic Blocked (HTTPS needed)"; btn.style.borderColor = "#f87171"; btn.style.color = "#f87171"; });
function viz() {
  if (mr?.state === "recording" && analyser) {
    analyser.getByteFrequencyData(darr);
    let s = 0; for (let i = 0; i < darr.length; i++) s += darr[i];
    const avg = s / darr.length;
    ring.style.transform = `scale(${1 + Math.min(avg / 128, 0.45)})`;
    ring.style.opacity = String(Math.min(avg / 64, 0.9));
    anim = requestAnimationFrame(viz);
  } else { ring.style.transform = "scale(1)"; ring.style.opacity = "0"; }
}
const start = (e) => {
  e?.preventDefault();
  if (uploading) return;
  if (!mr) { st.textContent = "Mic not ready"; return; }
  if (navigator.vibrate) navigator.vibrate(25);
  if (actx?.state === "suspended") actx.resume();
  if (mr.state === "inactive") { chunks = []; mr.start(); st.textContent = "Listening..."; btn.classList.add("rec"); viz(); }
};
const stop = (e) => {
  e?.preventDefault();
  if (mr && mr.state === "recording") {
    if (navigator.vibrate) navigator.vibrate(15);
    mr.stop(); btn.classList.remove("rec");
    if (anim) cancelAnimationFrame(anim);
    ring.style.transform = "scale(1)"; ring.style.opacity = "0";
  }
};
btn.addEventListener("pointerdown", start);
window.addEventListener("pointerup", stop);
window.addEventListener("pointercancel", stop);
window.addEventListener("blur", stop);
document.addEventListener("visibilitychange", () => { if (document.hidden) stop(); });
btn.addEventListener("contextmenu", (e) => { e.preventDefault(); return false; });
</script>
</body>
</html>"##;

fn b64_encode_into(data: &[u8], out: &mut String) {
    const T: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    out.reserve(data.len().div_ceil(3) * 4);
    for c in data.chunks(3) {
        let b0 = c[0] as u32;
        let b1 = if c.len() > 1 { c[1] as u32 } else { 0 };
        let b2 = if c.len() > 2 { c[2] as u32 } else { 0 };
        let n = (b0 << 16) | (b1 << 8) | b2;
        out.push(T[((n >> 18) & 63) as usize] as char);
        out.push(T[((n >> 12) & 63) as usize] as char);
        out.push(if c.len() > 1 { T[((n >> 6) & 63) as usize] as char } else { '=' });
        out.push(if c.len() > 2 { T[(n & 63) as usize] as char } else { '=' });
    }
}

fn query_param(query: &str, key: &str) -> Option<String> {
    query.split('&').find_map(|p| p.split_once('=').filter(|(k, _)| *k == key).map(|(_, v)| url_decode(v)))
}

fn ct_eq(a: &str, b: &str) -> bool {
    let (ab, bb) = (a.as_bytes(), b.as_bytes());
    let mut diff = ab.len() ^ bb.len();
    let max_len = ab.len().max(bb.len());
    for i in 0..max_len {
        diff |= (ab.get(i).copied().unwrap_or(0) ^ bb.get(i).copied().unwrap_or(0)) as usize;
    }
    diff == 0
}

fn get_or_create_voice_token(root: &Path) -> String {
    let tok_path = root.join(".voice_token");
    if let Ok(existing) = fs::read_to_string(&tok_path) {
        let t = existing.trim();
        if t.len() >= 12 {
            return t.to_string();
        }
    }
    let mut bytes = [0u8; 16];
    let ok = fs::File::open("/dev/urandom").and_then(|mut f| std::io::Read::read_exact(&mut f, &mut bytes)).is_ok();
    if !ok {
        let ns = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(1);
        let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed) as u128;
        bytes = (ns ^ (std::process::id() as u128).wrapping_mul(0x9e3779b97f4a7c15) ^ seq).to_le_bytes();
    }
    let token: String = bytes.iter().map(|b| format!("{b:02x}")).collect();
    let _ = fs::create_dir_all(root);
    let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp = root.join(format!(".voice_token.tmp.{}.{seq}", std::process::id()));
    let mut opts = fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    if let Ok(mut f) = opts.open(&tmp) {
        if std::io::Write::write_all(&mut f, token.as_bytes()).is_ok() {
            let _ = fs::rename(&tmp, &tok_path);
        } else {
            let _ = fs::remove_file(&tmp);
        }
    }
    token
}

fn detect_tailscale_https_origin() -> Option<String> {
    let out = std::process::Command::new("tailscale").args(["status", "--json"]).output().ok()?;
    if !out.status.success() {
        return None;
    }
    let v: Value = serde_json::from_slice(&out.stdout).ok()?;
    let dns = v.get("Self")?.get("DNSName")?.as_str()?.trim_end_matches('.');
    if dns.is_empty() {
        None
    } else {
        Some(format!("https://{dns}"))
    }
}

fn clean_transcript(raw: &str) -> String {
    let clean: String = raw.chars().map(|c| if c.is_control() { ' ' } else { c }).collect();
    let t = clean.split_whitespace().collect::<Vec<_>>().join(" ");
    let low = t.trim_matches(|c: char| !c.is_alphanumeric()).to_ascii_lowercase();
    if t.len() < 2 || matches!(low.as_str(), "silence" | "uh" | "um" | "mm" | "thank you") {
        return String::new();
    }
    if t.len() <= 4 && t.bytes().all(|b| b.is_ascii_digit()) {
        return String::new();
    }
    t
}

fn is_blocked_rel_path(rel: &str) -> bool {
    rel.is_empty()
        || rel.split(['/', '\\']).any(|s| s == ".git" || s == ".env" || s.starts_with(".env.") || s == ".voice_token")
}

fn clean_audio_mime(raw_ct: &str) -> String {
    let m = raw_ct.split(';').next().unwrap_or("").trim();
    if m.starts_with("audio/")
        && m.len() <= 64
        && m.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'/' | b'-' | b'+' | b'.'))
    {
        m.to_string()
    } else {
        "audio/webm".to_string()
    }
}

fn find_active_env_val(lines: &[&str], key: &str, require_valid_key: bool, check_proc_env: bool) -> Option<String> {
    for &l in lines {
        let t = l.trim();
        if t.starts_with('#') {
            continue;
        }
        if is_env_key(t, key) {
            let val = extract_quoted_val(t).trim();
            if !val.is_empty() && (!require_valid_key || is_valid_slot_val(val)) {
                return Some(val.to_string());
            }
        }
    }
    if check_proc_env {
        if let Ok(v) = std::env::var(key) {
            let t = v.trim();
            if !t.is_empty() && (!require_valid_key || is_valid_slot_val(t)) {
                return Some(t.to_string());
            }
        }
    }
    None
}

fn parse_upstream_json(
    status: reqwest::StatusCode,
    raw: &str,
    fallback_err: &str,
) -> std::result::Result<Value, String> {
    let parsed = serde_json::from_str::<Value>(raw);
    if !status.is_success() {
        if let Ok(v) = parsed {
            if let Some(msg) = v.pointer("/error/message").and_then(|v| v.as_str()) {
                return Err(msg.to_string());
            }
        }
        let mut plain = String::with_capacity(raw.len().min(200));
        let mut in_tag = false;
        for c in raw.chars() {
            match c {
                '<' => in_tag = true,
                '>' => {
                    in_tag = false;
                    plain.push(' ');
                }
                _ if !in_tag => plain.push(if c.is_control() { ' ' } else { c }),
                _ => {}
            }
        }
        let snippet = plain.split_whitespace().collect::<Vec<_>>().join(" ");
        let short = truncate_chars(&snippet, 180);
        return Err(if short.is_empty() {
            format!("HTTP {status}: {fallback_err}")
        } else {
            format!("HTTP {status}: {short}")
        });
    }
    parsed.map_err(|_| format!("Invalid transcription JSON ({status})"))
}

async fn transcribe_voice_with_lines(
    http: &reqwest::Client,
    audio: Vec<u8>,
    raw_ct: &str,
    lines: &[&str],
    gemini_origin: &str,
    check_proc_env: bool,
) -> std::result::Result<String, String> {
    if audio.is_empty() {
        return Ok(String::new());
    }
    if audio.len() > MAX_VOICE_AUDIO_BYTES {
        return Err("Audio payload too large (max 10 MiB)".into());
    }
    let mime = clean_audio_mime(raw_ct);

    if let Some(vurl) = find_active_env_val(lines, "VOICE_URL", false, check_proc_env) {
        let ext = if mime.contains("mp4") {
            "m4a"
        } else if mime.contains("ogg") {
            "ogg"
        } else if mime.contains("wav") {
            "wav"
        } else if mime.contains("mpeg") {
            "mp3"
        } else if mime.contains("flac") {
            "flac"
        } else {
            "webm"
        };
        let vmodel_raw =
            find_active_env_val(lines, "VOICE_MODEL", false, check_proc_env).unwrap_or_else(|| "whisper-1".into());
        let vmodel: String = vmodel_raw.chars().filter(|&c| !matches!(c, '\r' | '\n' | '"')).collect();
        let vkey = find_active_env_val(lines, "VOICE_API_KEY", true, check_proc_env)
            .or_else(|| find_active_env_val(lines, "OPENAI_API_KEY", true, check_proc_env));
        let boundary = "----rbVoiceBoundary7e2a9c";
        let mut mp = Vec::with_capacity(audio.len() + 512);
        mp.extend_from_slice(
            format!("--{boundary}\r\nContent-Disposition: form-data; name=\"model\"\r\n\r\n{vmodel}\r\n").as_bytes(),
        );
        mp.extend_from_slice(format!("--{boundary}\r\nContent-Disposition: form-data; name=\"file\"; filename=\"audio.{ext}\"\r\nContent-Type: {mime}\r\n\r\n").as_bytes());
        mp.extend_from_slice(&audio);
        drop(audio);
        mp.extend_from_slice(format!("\r\n--{boundary}--\r\n").as_bytes());
        let mut req = http
            .post(&vurl)
            .timeout(std::time::Duration::from_secs(60))
            .header("Content-Type", format!("multipart/form-data; boundary={boundary}"))
            .body(mp);
        if let Some(k) = vkey {
            req = req.bearer_auth(k);
        }
        let resp = req.send().await.map_err(|e| e.to_string())?;
        let status = resp.status();
        let raw_resp = resp.text().await.map_err(|e| e.to_string())?;
        let val = parse_upstream_json(status, &raw_resp, "VOICE_URL transcription failed")?;
        return Ok(clean_transcript(val.get("text").and_then(|v| v.as_str()).unwrap_or("")));
    }

    let gkey = find_active_env_val(lines, "GEM_VOICE", true, check_proc_env)
        .or_else(|| find_active_env_val(lines, "GEMINI_API_KEY", true, check_proc_env))
        .ok_or_else(|| "Set GEM_VOICE, GEMINI_API_KEY, or VOICE_URL in .env for voice transcription".to_string())?;
    let gmodel = find_active_env_val(lines, "GEM_VOICE_MODEL", false, check_proc_env)
        .unwrap_or_else(|| "gemini-2.5-flash".into());
    if gmodel.is_empty() || gmodel.chars().any(|c| matches!(c, '/' | '?' | '#') || c.is_whitespace()) {
        return Err("Invalid GEM_VOICE_MODEL".into());
    }
    let url = format!("{}/v1beta/models/{gmodel}:generateContent", gemini_origin.trim_end_matches('/'));
    let mut payload = String::with_capacity(audio.len().div_ceil(3) * 4 + 256);
    payload.push_str(r#"{"contents":[{"parts":[{"inline_data":{"mime_type":"#);
    payload.push_str(&serde_json::to_string(&mime).unwrap_or_else(|_| "\"audio/webm\"".into()));
    payload.push_str(r#","data":""#);
    b64_encode_into(&audio, &mut payload);
    drop(audio);
    payload.push_str(r#""}},{"text":"Transcribe this audio verbatim. If silent or background noise only, output SILENCE. Output ONLY plain text."}]}]}"#);
    let resp = http
        .post(&url)
        .timeout(std::time::Duration::from_secs(60))
        .header("Content-Type", "application/json")
        .header("x-goog-api-key", gkey)
        .body(payload)
        .send()
        .await
        .map_err(|e| e.to_string())?;
    let status = resp.status();
    let raw_resp = resp.text().await.map_err(|e| e.to_string())?;
    let val = parse_upstream_json(status, &raw_resp, "Gemini transcription failed")?;
    let raw = val.pointer("/candidates/0/content/parts/0/text").and_then(|v| v.as_str()).unwrap_or("");
    Ok(clean_transcript(raw))
}

async fn transcribe_voice_audio(
    http: &reqwest::Client,
    audio: Vec<u8>,
    raw_ct: &str,
) -> std::result::Result<String, String> {
    if audio.is_empty() {
        return Ok(String::new());
    }
    if audio.len() > MAX_VOICE_AUDIO_BYTES {
        return Err("Audio payload too large (max 10 MiB)".into());
    }
    let env_content = fs::read_to_string(get_env_path()).unwrap_or_default();
    let lines: Vec<&str> = env_content.lines().collect();
    transcribe_voice_with_lines(http, audio, raw_ct, &lines, "https://generativelanguage.googleapis.com", true).await
}

async fn write_http_err(stream: &mut TcpStream, status: u16, msg: &str) -> Result<()> {
    let hdr = format!(
        "HTTP/1.1 {status} Error\r\nContent-Type: text/plain\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        msg.len()
    );
    stream.write_all(hdr.as_bytes()).await?;
    stream.write_all(msg.as_bytes()).await?;
    Ok(())
}

fn is_local_host(h: &str) -> bool {
    matches!(h, "127.0.0.1" | "localhost" | "[::1]")
        || h.starts_with("127.0.0.1:")
        || h.starts_with("localhost:")
        || h.starts_with("[::1]:")
}

#[inline]
fn should_shutdown(active_clients: usize, cur_seq: u64, seq_at_drop: u64) -> bool {
    active_clients == 0 && cur_seq == seq_at_drop
}

fn is_local_origin(o: &str) -> bool {
    matches!(o, "http://127.0.0.1" | "http://localhost" | "http://[::1]")
        || o.starts_with("http://127.0.0.1:")
        || o.starts_with("http://localhost:")
        || o.starts_with("http://[::1]:")
}

async fn handle_client(mut stream: TcpStream, app: Arc<AppRuntime>) -> Result<()> {
    let mut buf = Vec::with_capacity(4096);
    let mut tmp = [0u8; 2048];
    let hdr_end;

    loop {
        let n = stream.read(&mut tmp).await?;
        if n == 0 {
            return Ok(());
        }
        buf.extend_from_slice(&tmp[..n]);
        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            hdr_end = pos + 4;
            break;
        }
        if buf.len() > 65536 {
            return Ok(());
        }
    }

    let hdr_str = String::from_utf8_lossy(&buf[..hdr_end]);
    let mut lines = hdr_str.lines();
    let req_line = lines.next().unwrap_or("");
    let mut parts = req_line.split_whitespace();
    let method = parts.next().unwrap_or("");
    let raw_target = parts.next().unwrap_or("/");
    let (path, query) = raw_target.split_once('?').unwrap_or((raw_target, ""));

    let mut content_len = 0usize;
    let mut host_ok = true;
    let mut origin_ok = true;
    let mut fetch_site_ok = true;
    let mut is_json_ct = false;
    let mut has_fwd = false;
    let mut req_ct = String::new();
    let mut x_voice_token = String::new();
    for l in lines {
        let low = l.to_ascii_lowercase();
        if let Some(v) = low.strip_prefix("content-length:") {
            content_len = v.trim().parse().unwrap_or(0);
        } else if let Some(v) = low.strip_prefix("host:") {
            host_ok = is_local_host(v.trim());
        } else if let Some(v) = low.strip_prefix("origin:") {
            origin_ok = is_local_origin(v.trim());
        } else if let Some(v) = low.strip_prefix("sec-fetch-site:") {
            let s = v.trim();
            fetch_site_ok = s == "same-origin" || s == "none";
        } else if let Some(v) = low.strip_prefix("content-type:") {
            req_ct = v.trim().to_string();
            is_json_ct = req_ct.starts_with("application/json");
        } else if low.strip_prefix("x-voice-token:").is_some() {
            let orig_v = l.split_once(':').map(|x| x.1.trim()).unwrap_or("");
            x_voice_token = orig_v.to_string();
        } else if low.starts_with("x-forwarded-") || low.starts_with("forwarded:") {
            has_fwd = true;
        }
    }
    let is_voice_route = app.voice_enabled.load(Ordering::SeqCst)
        && ((method == "GET" && path == "/voice") || (method == "POST" && path == "/api/voice/upload"));
    let local_ok = host_ok && origin_ok && fetch_site_ok && !has_fwd;
    if !local_ok {
        if !is_voice_route {
            return write_http_err(&mut stream, 403, "Forbidden origin/host").await;
        }
        let tok = query_param(query, "token").filter(|t| !t.is_empty()).unwrap_or_else(|| x_voice_token.clone());
        if !ct_eq(&tok, app.voice_token()) {
            return write_http_err(&mut stream, 401, "Unauthorized voice token").await;
        }
    }
    let max_body = if path == "/api/voice/upload" { MAX_VOICE_AUDIO_BYTES } else { 16 * 1024 * 1024 };
    if content_len > max_body {
        return write_http_err(&mut stream, 413, "Payload too large").await;
    }

    let mut body = buf[hdr_end..].to_vec();
    if body.len() < content_len {
        let read_res = tokio::time::timeout(std::time::Duration::from_secs(30), async {
            while body.len() < content_len {
                let need = (content_len - body.len()).min(tmp.len());
                let n = stream.read(&mut tmp[..need]).await?;
                if n == 0 {
                    break;
                }
                body.extend_from_slice(&tmp[..n]);
            }
            Ok::<_, std::io::Error>(())
        })
        .await;
        match read_res {
            Ok(Ok(())) => {}
            Ok(Err(e)) => return Err(e.into()),
            Err(_) => return write_http_err(&mut stream, 408, "Request body timeout").await,
        }
    }
    body.truncate(content_len);

    if method == "GET" && path == "/" {
        app.client_seq.fetch_add(1, Ordering::SeqCst);
        let hdr = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            UI_HTML.len()
        );
        stream.write_all(hdr.as_bytes()).await?;
        stream.write_all(UI_HTML.as_bytes()).await?;
        return Ok(());
    }

    if method == "GET" && path == "/api/health" {
        // Extend pending auto-shutdown grace so quick close/reopen via launch.sh cannot race exit.
        if app.active_clients.load(Ordering::SeqCst) == 0 && app.client_seq.load(Ordering::SeqCst) > 0 {
            let seq = app.client_seq.fetch_add(1, Ordering::SeqCst) + 1;
            let app_exit = Arc::clone(&app);
            tokio::spawn(async move {
                tokio::time::sleep(std::time::Duration::from_secs(5)).await;
                if should_shutdown(
                    app_exit.active_clients.load(Ordering::SeqCst),
                    app_exit.client_seq.load(Ordering::SeqCst),
                    seq,
                ) {
                    std::process::exit(0);
                }
            });
        }
        return write_http_json(&mut stream, 200, &json!({ "status": "ok" })).await;
    }

    if method == "GET" && path == "/voice" {
        if !app.voice_enabled.load(Ordering::SeqCst) {
            return write_http_err(&mut stream, 404, "Voice disabled").await;
        }
        let hdr = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nCache-Control: no-store\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            VOICE_HTML.len()
        );
        stream.write_all(hdr.as_bytes()).await?;
        stream.write_all(VOICE_HTML.as_bytes()).await?;
        return Ok(());
    }

    if method == "GET" && path == "/api/voice/url" {
        if !app.voice_enabled.load(Ordering::SeqCst) {
            return write_http_err(&mut stream, 404, "Voice disabled").await;
        }
        let tok = app.voice_token();
        let rel = format!("/voice?token={tok}");
        let ts_url = tokio::task::spawn_blocking(detect_tailscale_https_origin)
            .await
            .ok()
            .flatten()
            .map(|orig| format!("{orig}{rel}"));
        return write_http_json(&mut stream, 200, &json!({ "path": rel, "tailscale_url": ts_url })).await;
    }

    if method == "POST" && path == "/api/voice/upload" {
        if !app.voice_enabled.load(Ordering::SeqCst) {
            return write_http_err(&mut stream, 404, "Voice disabled").await;
        }
        match transcribe_voice_audio(&app.http, std::mem::take(&mut body), &req_ct).await {
            Ok(txt) => {
                let is_remote = query_param(query, "remote").as_deref() == Some("1");
                if is_remote && !txt.is_empty() {
                    let _ = app.voice_tx.send(txt.clone());
                }
                return write_http_json(&mut stream, 200, &json!({ "ok": true, "text": txt })).await;
            }
            Err(e) => return write_http_json(&mut stream, 400, &json!({ "ok": false, "error": e })).await,
        }
    }

    if method == "GET" && path == "/api/live" {
        let hdr = "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream; charset=utf-8\r\nCache-Control: no-cache\r\nConnection: close\r\n\r\n: ok\n\n";
        stream.write_all(hdr.as_bytes()).await?;
        stream.flush().await?;

        app.active_clients.fetch_add(1, Ordering::SeqCst);
        app.client_seq.fetch_add(1, Ordering::SeqCst);

        let mut voice_rx = app.voice_tx.subscribe();
        let mut ping = tokio::time::interval(std::time::Duration::from_secs(25));
        ping.tick().await;
        loop {
            tokio::select! {
                res = stream.read(&mut tmp) => {
                    match res {
                        Ok(0) | Err(_) => break,
                        Ok(_) => {}
                    }
                }
                res = voice_rx.recv() => {
                    match res {
                        Ok(vtxt) => {
                            let ev = format!("event: voice\ndata: {}\n\n", json!({ "text": vtxt }));
                            if stream.write_all(ev.as_bytes()).await.is_err() || stream.flush().await.is_err() {
                                break;
                            }
                        }
                        Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                        Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                    }
                }
                _ = ping.tick() => {
                    if stream.write_all(b":\n\n").await.is_err() || stream.flush().await.is_err() {
                        break;
                    }
                }
            }
        }

        let seq_at_drop = app.client_seq.load(Ordering::SeqCst);
        if app.active_clients.fetch_sub(1, Ordering::SeqCst) == 1 {
            let app_exit = Arc::clone(&app);
            tokio::spawn(async move {
                tokio::time::sleep(std::time::Duration::from_secs(5)).await;
                if should_shutdown(
                    app_exit.active_clients.load(Ordering::SeqCst),
                    app_exit.client_seq.load(Ordering::SeqCst),
                    seq_at_drop,
                ) {
                    std::process::exit(0);
                }
            });
        }
        return Ok(());
    }

    if method == "GET" && path == "/api/themes" {
        let td = app.root.join("plugins/railbot/themes");
        let sync = query.split('&').find_map(|p| p.strip_prefix("sync=")).unwrap_or("");
        let mut out = Vec::new();
        match sync {
            "omarchy" => {
                if let Some(t) = load_live_theme(&td, "omarchy") {
                    out.push(t);
                }
            }
            "noctalia" => {
                if let Some(t) = load_live_theme(&td, "noctalia") {
                    out.push(t);
                }
            }
            "all" => {
                if let Some(t) = load_live_theme(&td, "omarchy") {
                    out.push(t);
                }
                if let Some(t) = load_live_theme(&td, "noctalia") {
                    out.push(t);
                }
            }
            _ => {}
        }
        out.extend(load_custom_themes(&td));
        return write_http_json(&mut stream, 200, &json!({ "themes": out })).await;
    }

    if method == "GET" && path == "/api/fs/dirs" {
        let raw_p = query.split('&').find_map(|p| p.strip_prefix("path=")).map(url_decode).unwrap_or_default();
        let allow_dot_config = query.split('&').any(|p| p == "extra=1");
        let allow_extended = allow_dot_config && query.split('&').any(|p| p == "extended=1");
        let base = if raw_p.trim().is_empty() {
            dirs::home_dir().unwrap_or_else(|| PathBuf::from("/"))
        } else {
            expand_user_path(&raw_p)
        };
        let Ok(canon) = base.canonicalize() else {
            return write_http_err(&mut stream, 404, "Directory not found").await;
        };
        let canon_allowed = if allow_extended {
            !is_forbidden_extended_sys_path(&canon) || canon == Path::new("/usr")
        } else {
            !is_forbidden_sys_path(&canon)
        };
        if !canon.is_dir() || !canon_allowed {
            return write_http_err(&mut stream, 403, "Restricted directory").await;
        }
        let mut dirs_out = Vec::new();
        if let Ok(rd) = fs::read_dir(&canon) {
            let mut ents: Vec<_> = rd.flatten().collect();
            ents.sort_by_key(|e| e.file_name());
            for ent in ents {
                let name = ent.file_name().to_string_lossy().into_owned();
                if allow_extended {
                    if canon == Path::new("/usr") && name != "share" {
                        continue;
                    }
                } else if name.starts_with('.') && !(allow_dot_config && name == ".config") {
                    continue;
                }
                let p = ent.path();
                let Ok(meta) = fs::symlink_metadata(&p) else { continue };
                let entry_ok = if allow_extended {
                    let Ok(resolved) = p.canonicalize() else { continue };
                    resolved.is_dir()
                        && (!is_forbidden_extended_sys_path(&resolved) || resolved == Path::new("/usr"))
                        && !is_sensitive_home_dir(&resolved)
                } else {
                    !meta.file_type().is_symlink() && meta.is_dir() && !is_forbidden_sys_path(&p)
                };
                if !entry_ok {
                    continue;
                }
                dirs_out.push(json!({
                    "name": name,
                    "path": p.display().to_string(),
                    "has_git": p.join(".git").exists()
                }));
                if dirs_out.len() >= 200 {
                    break;
                }
            }
        }
        let parent = canon
            .parent()
            .filter(|pr| {
                if allow_extended {
                    !is_forbidden_extended_sys_path(pr) || *pr == Path::new("/usr")
                } else {
                    !is_forbidden_sys_path(pr)
                }
            })
            .map(|pr| pr.display().to_string());
        let selectable = validate_external_workspace_path(&canon.display().to_string(), &app.root).is_ok();
        let scope = if allow_extended { RootScope::Extended } else { RootScope::Standard };
        let extra_selectable = validate_extra_root_path_with_scope(&canon.display().to_string(), scope).is_ok();
        return write_http_json(
            &mut stream,
            200,
            &json!({
                "path": canon.display().to_string(),
                "parent": parent,
                "selectable": selectable,
                "extra_selectable": extra_selectable,
                "dirs": dirs_out
            }),
        )
        .await;
    }

    if method == "GET" && path.starts_with("/preview/") {
        let id = path.strip_prefix("/preview/").unwrap_or("");
        let Some((ct, bytes)) = get_preview(id) else {
            return write_http_err(&mut stream, 404, "Preview expired or not found").await;
        };
        let hdr = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: {ct}\r\nX-Content-Type-Options: nosniff\r\nContent-Security-Policy: sandbox allow-scripts\r\nCache-Control: no-store\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            bytes.len()
        );
        stream.write_all(hdr.as_bytes()).await?;
        stream.write_all(&bytes).await?;
        return Ok(());
    }

    if method == "GET" && path.starts_with("/raw/") {
        let rel_raw = path.strip_prefix("/raw/").unwrap_or("");
        let rel = url_decode(rel_raw);
        let active = app.active_project.lock().await.clone();
        let rcfg = RailConfig::load(&app.root.join("plugins/railbot/config.json"));
        let proj_dir = project_dir_in(&app.root, &rcfg, &active);
        let bnd = SecurityBoundary::new_headless(&proj_dir);
        let target = bnd.resolve_path(&rel);
        if is_blocked_rel_path(&rel) || bnd.is_outside(&target) {
            return write_http_err(&mut stream, 403, "Path out of bounds").await;
        }
        let Ok(meta) = fs::symlink_metadata(&target) else {
            return write_http_err(&mut stream, 404, "File not found").await;
        };
        if meta.file_type().is_symlink() || !meta.is_file() || meta.len() > 10 * 1024 * 1024 {
            return write_http_err(&mut stream, 400, "Cannot serve file").await;
        }
        let bytes = fs::read(&target)?;
        let low = rel.to_ascii_lowercase();
        let ct = if low.ends_with(".html") || low.ends_with(".htm") {
            "text/html; charset=utf-8"
        } else if low.ends_with(".svg") {
            "image/svg+xml"
        } else if low.ends_with(".css") {
            "text/css; charset=utf-8"
        } else if low.ends_with(".js") || low.ends_with(".mjs") {
            "application/javascript; charset=utf-8"
        } else if low.ends_with(".json") {
            "application/json"
        } else if low.ends_with(".png") {
            "image/png"
        } else if low.ends_with(".jpg") || low.ends_with(".jpeg") {
            "image/jpeg"
        } else if low.ends_with(".webp") {
            "image/webp"
        } else {
            "text/plain; charset=utf-8"
        };
        let hdr = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: {ct}\r\nX-Content-Type-Options: nosniff\r\nContent-Security-Policy: sandbox allow-scripts\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            bytes.len()
        );
        stream.write_all(hdr.as_bytes()).await?;
        stream.write_all(&bytes).await?;
        return Ok(());
    }

    if method == "GET" && path == "/api/file" {
        let rel = query.split('&').find_map(|p| p.strip_prefix("path=")).map(url_decode).unwrap_or_default();
        let active = app.active_project.lock().await.clone();
        let rcfg = RailConfig::load(&app.root.join("plugins/railbot/config.json"));
        let proj_dir = project_dir_in(&app.root, &rcfg, &active);
        let bnd = SecurityBoundary::new_headless(&proj_dir);
        let target = bnd.resolve_path(&rel);
        if is_blocked_rel_path(&rel) || bnd.is_outside(&target) {
            return write_http_err(&mut stream, 403, "Path out of bounds").await;
        }
        let Ok(meta) = fs::symlink_metadata(&target) else {
            return write_http_err(&mut stream, 404, "File not found").await;
        };
        if meta.file_type().is_symlink() || !meta.is_file() || meta.len() > 512 * 1024 {
            return write_http_err(&mut stream, 400, "Cannot preview file").await;
        }
        let bytes = fs::read(&target)?;
        let Ok(content) = String::from_utf8(bytes) else {
            return write_http_err(&mut stream, 400, "Binary file cannot be previewed").await;
        };
        return write_http_json(&mut stream, 200, &json!({ "path": rel, "content": content })).await;
    }

    if method == "GET" && path == "/api/profile" {
        let name = query.split('&').find_map(|p| p.strip_prefix("name=")).map(url_decode).unwrap_or_default();
        let prof_dir = app.root.join("profiles");
        let bnd = SecurityBoundary::new_headless(&prof_dir);
        if let Some(target) = resolve_profile_file(&prof_dir, &name) {
            if bnd.is_outside(&target) {
                return write_http_err(&mut stream, 403, "Forbidden path").await;
            }
            let content = fs::read_to_string(&target)?;
            let rel = target.strip_prefix(&prof_dir).unwrap_or(&target).display().to_string();
            return write_http_json(&mut stream, 200, &json!({ "name": name, "path": rel, "content": content })).await;
        }
        return write_http_err(&mut stream, 404, "Profile not found").await;
    }

    if method == "GET" && path == "/api/local/status" {
        let rcfg = RailConfig::load(&app.root.join("plugins/railbot/config.json"));
        let port = get_local_port();
        let env_model = read_local_model_env(&get_env_path());
        if let Some(ref script_raw) = rcfg.local_script {
            match validate_local_script(script_raw) {
                Ok(sp) => {
                    let port_s = port.to_string();
                    return match run_script_json(&sp, &["--status", "--port", &port_s]).await {
                        Ok(mut v) => {
                            v["mode"] = json!("script");
                            v["port"] = json!(port);
                            v["script"] = json!(script_raw);
                            v["local_model"] = json!(env_model);
                            write_http_json(&mut stream, 200, &v).await
                        }
                        Err(e) => write_http_err(&mut stream, 500, &e).await,
                    };
                }
                Err(e) => return write_http_err(&mut stream, 400, &e).await,
            }
        }
        let st = probe_local_api(&app.http, port, env_model.as_deref()).await;
        return write_http_json(&mut stream, 200, &st).await;
    }

    if method == "GET" && path == "/api/state" {
        let state_provider = ProviderConfig::load().await;
        let rail_cfg = RailConfig::load(&app.root.join("plugins/railbot/config.json"));
        let explicit_proj =
            query.split('&').find_map(|p| p.strip_prefix("project=")).map(url_decode).filter(|s| !s.is_empty());
        if let Some(sel) = explicit_proj {
            if is_valid_slug(&sel) && project_dir_in(&app.root, &rail_cfg, &sel).is_dir() {
                set_last_project(&app.root, &sel);
                *app.active_project.lock().await = sel;
            }
            let mut lm = app.last_model.lock().await;
            if lm.is_none() {
                *lm = Some(state_provider.model.clone());
            }
        } else {
            maybe_switch_project_for_model(&app, &state_provider.model).await;
        }

        let active_name = app.active_project.lock().await.clone();
        let active_dir = project_dir_in(&app.root, &rail_cfg, &active_name);
        let (active_git, active_dirty) =
            tokio::task::spawn_blocking(move || git_status_brief(&active_dir)).await.unwrap_or_default();
        let profiles_dir = app.root.join("profiles");
        let mut proj_entries = Vec::new();
        let mut active_files = Vec::new();
        let mut inbound_call_linked = false;
        for (name, p, is_external) in list_all_project_dirs(&app.root, &rail_cfg) {
            let cfg = resolve_project_cfg(&app.root.join("profiles"), &p, &name);
            let prof = cfg.profile_name;
            let hud = Profile::load(&prof).map(|pr| rail_hud_summary(&pr, name != "chat")).unwrap_or_default();
            let has_git = p.join(".git").exists();
            let dirty = name == active_name && active_dirty;
            let file_count = if name == active_name {
                list_workspace_files(&p, &p, false, &mut active_files);
                active_files.len()
            } else {
                let mut cnt = 0usize;
                count_workspace_files(&p, &mut cnt);
                cnt
            };
            if rail_cfg.bot_mode
                && !inbound_call_linked
                && name != active_name
                && name != "chat"
                && !rail_cfg.hidden_projects.iter().any(|h| h == &name)
            {
                let hit = match rail_cfg.project_collabs.get(&name) {
                    Some(cols) => cols.iter().any(|c| c == &active_name),
                    None => find_profile_text_in(&profiles_dir, &prof)
                        .as_deref()
                        .is_some_and(|r| parse_profile_collab_raw(r, &name).0.iter().any(|c| c == &active_name)),
                };
                if hit {
                    inbound_call_linked = true;
                }
            }
            let peer_prov = effective_project_provider(&app.root, &rail_cfg, &name, &prof).unwrap_or_default();
            proj_entries.push(json!({
                "name": name,
                "profile_name": prof,
                    "is_agent": cfg.is_agent,
                "hud_summary": hud,
                "peer_provider": peer_prov,
                "has_git": has_git,
                "dirty": dirty,
                "file_count": file_count,
                "external": is_external,
                "path": p.display().to_string()
            }));
        }

        let profiles = Profile::list_available();
        let mut profile_descriptions: HashMap<String, String> =
            profiles.iter().filter_map(|p| profile_tagline_in(&profiles_dir, p).map(|d| (p.clone(), d))).collect();
        if let Some(chat_desc) = profile_tagline_in(&profiles_dir, "chat") {
            profile_descriptions.insert("chat".into(), chat_desc);
        }

        let (sess_val, sess_ctx) = {
            let mut lock = app.sessions.lock().await;
            let sess = lock.entry(active_name.clone()).or_insert_with(|| app.load_or_init_session(&active_name));
            set_profile_max_tokens(sess.ctx_override);
            let task_md = tools::read_task_spec(&sess.workspace);
            let memory = fs::read_to_string(sess.workspace.join(".rs/memory.md")).unwrap_or_default();
            let r_str = reasoning_to_string(&sess.reasoning);
            let pr_str = reasoning_to_string(&sess.profile_reasoning);
            let tagline = rail_cfg
                .project_descriptions
                .get(&sess.project_name)
                .cloned()
                .or_else(|| profile_descriptions.get(&sess.profile_name).cloned());
            (
                json!({
                    "name": sess.project_name,
                    "path": sess.workspace.display().to_string(),
                    "profile_name": sess.profile_name,
                    "is_agent": sess.is_agent,
                    "hud_summary": sess.hud_summary,
                    "tagline": tagline,
                    "git": active_git,
                    "task_md": task_md,
                    "memory": memory,
                    "files": active_files,
                    "reasoning": r_str,
                    "profile_reasoning": pr_str,
                    "collaborators": if rail_cfg.bot_mode { resolve_collaborators(&app.root, &sess.project_name, &sess.profile_name).0 } else { Vec::new() },
                    "inbound_call_linked": inbound_call_linked,
                    "active_skills": sess.active_skills,
                    "mcp_servers": sess.mcp_servers,
                    "history": sess.ui_history,
                    "last_stats": sess.last_stats
                }),
                sess.ctx_override,
            )
        };

        let ap_prof = sess_val["profile_name"].as_str().unwrap_or("chat").to_string();
        let provider = resolve_active_project_provider(
            &app.root,
            &rail_cfg,
            &active_name,
            &ap_prof,
            sess_ctx,
            state_provider.clone(),
            false,
        )
        .await
        .unwrap_or_else(|_| apply_ctx_override(state_provider, sess_ctx));
        let (slots, env_tok, _env_rnd) = read_env_slots(&get_env_path());
        let mcp_map = mcp::load_servers_config();
        let mut mcp_list: Vec<Value> = mcp_map
            .into_iter()
            .map(|(name, cfg)| json!({ "name": name, "command": cfg.command, "args": cfg.args }))
            .collect();
        mcp_list.sort_by(|a, b| a["name"].as_str().cmp(&b["name"].as_str()));
        let max_rounds = match get_max_rounds() {
            usize::MAX => 0,
            r => r,
        };

        return write_http_json(
            &mut stream,
            200,
            &json!({
                "version": env!("CARGO_PKG_VERSION"),
                "projects": proj_entries,
                "active_project": sess_val,
                "profiles": profiles,
                "profile_descriptions": profile_descriptions,
                "skills": Skill::list_available(),
                "providers": slots,
                "provider": {
                    "model": provider.model,
                    "endpoint": format_endpoint(&provider.base_url),
                    "is_local": is_local_endpoint(&provider.base_url),
                    "max_tokens": get_max_tokens(),
                    "env_max_tokens": env_tok,
                    "max_rounds": max_rounds
                },
                "themes": load_custom_themes(&app.root.join("plugins/railbot/themes")),
                "botpack": load_botpack(&botpack_path(&app.root)),
                "mcp_servers": mcp_list,
                "dispatch": load_dispatch_store(&project_dir_in(&app.root, &rail_cfg, &active_name)),
                "dispatch_running": dispatch_running_projects(&app).await,
                "ui_prefs": {
                    "pad": state::get_pad(),
                    "show_right_panel": rail_cfg.show_right_panel,
                    "bot_mode": rail_cfg.bot_mode,
                    "voice_enabled": rail_cfg.voice_enabled,
                    "hidden_projects": rail_cfg.hidden_projects,
                    "project_labels": rail_cfg.project_labels,
                    "project_names": rail_cfg.project_names,
                    "project_descriptions": rail_cfg.project_descriptions,
                    "project_bots": rail_cfg.project_bots,
                    "project_providers": rail_cfg.project_providers,
                    "project_collabs": active_project_collabs(&app.root, &rail_cfg),
                    "project_actions": rail_cfg.project_actions,
                    "project_security": rail_cfg.project_security,
                    "project_roots": rail_cfg.project_roots,
                    "project_rescue": rail_cfg.project_rescue,
                    "project_swarms": rail_cfg.project_swarms,
                    "trust_all": rail_cfg.trust_all,
                    "model_projects": rail_cfg.model_projects,
                    "model_unlinked": rail_cfg.model_unlinked
                }
            }),
        )
        .await;
    }

    if method == "POST" && !body.is_empty() && !is_json_ct {
        return write_http_err(&mut stream, 415, "Content-Type must be application/json").await;
    }
    let payload: Value = serde_json::from_slice(&body).unwrap_or_else(|_| json!({}));

    if method == "POST" && path == "/api/profile/delete" {
        let name = payload.get("name").and_then(|v| v.as_str()).unwrap_or("").trim();
        if !is_safe_profile_name(name) {
            return write_http_err(&mut stream, 400, "Invalid profile name").await;
        }
        if name.eq_ignore_ascii_case("chat") {
            return write_http_err(&mut stream, 403, "Cannot delete base 'chat' profile").await;
        }
        let prof_dir = app.root.join("profiles");
        let bnd = SecurityBoundary::new_headless(&prof_dir);
        let Some(target) = resolve_profile_file(&prof_dir, name) else {
            return write_http_err(&mut stream, 404, "Profile not found").await;
        };
        if bnd.is_outside(&target) {
            return write_http_err(&mut stream, 403, "Forbidden path").await;
        }
        let Ok(meta) = fs::symlink_metadata(&target) else {
            return write_http_err(&mut stream, 404, "Profile not found").await;
        };
        if meta.file_type().is_symlink() || !meta.is_file() {
            return write_http_err(&mut stream, 403, "Forbidden profile target").await;
        }
        let doomed: Vec<String> = {
            let sess_lock = app.sessions.lock().await;
            sess_lock
                .iter()
                .filter(|(_, s)| {
                    s.profile_name == name
                        || resolve_profile_file(&prof_dir, &s.profile_name).as_deref() == Some(target.as_path())
                })
                .map(|(k, _)| k.clone())
                .collect()
        };
        fs::remove_file(&target)?;
        if !doomed.is_empty() {
            let mut sess_lock = app.sessions.lock().await;
            for k in doomed {
                if let Some(s) = sess_lock.remove(&k) {
                    s.cancel_flag.store(true, Ordering::SeqCst);
                }
            }
        }
        return write_http_json(&mut stream, 200, &json!({ "ok": true })).await;
    }

    if method == "POST" && path == "/api/profile/save" {
        let name = payload.get("name").and_then(|v| v.as_str()).unwrap_or("").trim();
        let content = payload.get("content").and_then(|v| v.as_str()).unwrap_or("");
        if !is_safe_profile_name(name) {
            return write_http_err(&mut stream, 400, "Invalid profile name").await;
        }
        let prof_dir = app.root.join("profiles");
        let bnd = SecurityBoundary::new_headless(&prof_dir);
        let target = resolve_profile_file(&prof_dir, name).unwrap_or_else(|| prof_dir.join(format!("{name}.md")));
        if bnd.is_outside(&target) {
            return write_http_err(&mut stream, 403, "Forbidden path").await;
        }
        if let Some(parent) = target.parent() {
            let _ = fs::create_dir_all(parent);
        }
        atomic_write(&target, content)?;
        let loaded = Profile::parse(content);
        set_profile_max_tokens(loaded.ctx);
        let mut lock = app.sessions.lock().await;
        for sess in lock.values_mut().filter(|s| s.profile_name == name) {
            sess.tier = loaded.tier.clone();
            sess.adapters = loaded.adapters;
            sess.delegate = loaded.delegate;
            sess.mcp_servers = loaded.mcp_servers.clone();
            sess.mcp_tools = loaded.mcp_tools.clone();
            sess.ctx_override = loaded.ctx;
            sess.reasoning = loaded.reasoning_budget.clone();
            sess.profile_reasoning = loaded.reasoning_budget.clone();
            sess.hud_summary = rail_hud_summary(&loaded, sess.is_agent);
            let cfg = WorkspaceConfig {
                profile_name: sess.profile_name.clone(),
                is_agent: sess.is_agent,
                tier: sess.tier.clone(),
                adapters: sess.adapters,
                delegate: sess.delegate,
            };
            let _ = cfg.save(&sess.workspace);
            let sys = build_system_prompt(&loaded, &sess.workspace, sess.is_agent, &sess.active_skills);
            if let Some(first) = sess.llm_history.first_mut() {
                first.content = Value::String(sys);
            }
            save_rail_session(sess);
        }
        return write_http_json(&mut stream, 200, &json!({ "ok": true, "name": name })).await;
    }

    if method == "POST" && path == "/api/preview" {
        let lang = payload.get("lang").and_then(|v| v.as_str()).unwrap_or("html").trim();
        let code = payload.get("code").and_then(|v| v.as_str()).unwrap_or("");
        let id = match store_preview(lang, code) {
            Ok(id) => id,
            Err(msg) => return write_http_err(&mut stream, 400, msg).await,
        };
        let rel_url = format!("/preview/{id}");
        let launched = if stream.peer_addr().is_ok_and(|a| a.ip().is_loopback()) {
            stream
                .local_addr()
                .ok()
                .is_some_and(|a| launch_preview_app(&format!("http://127.0.0.1:{}{rel_url}", a.port())))
        } else {
            false
        };
        return write_http_json(&mut stream, 200, &json!({ "ok": true, "url": rel_url, "launched": launched })).await;
    }

    if method == "POST" && path == "/api/file/save" {
        let rel = payload.get("path").and_then(|v| v.as_str()).unwrap_or("").trim();
        let content = payload.get("content").and_then(|v| v.as_str()).unwrap_or("");
        let active = app.active_project.lock().await.clone();
        let rcfg = RailConfig::load(&app.root.join("plugins/railbot/config.json"));
        let proj_dir = project_dir_in(&app.root, &rcfg, &active);
        let bnd = SecurityBoundary::new_headless(&proj_dir);
        let target = bnd.resolve_path(rel);
        if rel.is_empty() || is_blocked_rel_path(rel) || bnd.is_outside(&target) {
            return write_http_err(&mut stream, 403, "Forbidden path").await;
        }
        atomic_write(&target, content)?;
        return write_http_json(&mut stream, 200, &json!({ "ok": true, "path": rel })).await;
    }

    if method == "POST" && path == "/api/botpack/install" {
        let raw_url = payload.get("url").and_then(|v| v.as_str()).unwrap_or("").trim();
        let replace_all = payload.get("replace").and_then(|v| v.as_bool()) == Some(true);
        let candidates = match resolve_botpack_urls(raw_url) {
            Ok(c) => c,
            Err(e) => return write_http_err(&mut stream, 400, &e).await,
        };
        let mut fetched: Option<String> = None;
        let mut last_err = "Failed to fetch botpack".to_string();
        for u in candidates {
            match app.http.get(&u).timeout(std::time::Duration::from_secs(10)).send().await {
                Ok(resp) if resp.status().is_success() => {
                    if resp.content_length().is_some_and(|n| n > 1024 * 1024) {
                        return write_http_err(&mut stream, 413, "Bot pack exceeds 1 MB").await;
                    }
                    match resp.bytes().await {
                        Ok(b) if b.len() <= 1024 * 1024 => {
                            fetched = Some(String::from_utf8_lossy(&b).into_owned());
                            break;
                        }
                        Ok(_) => return write_http_err(&mut stream, 413, "Bot pack exceeds 1 MB").await,
                        Err(e) => last_err = format!("Read error: {e}"),
                    }
                }
                Ok(resp) => last_err = format!("HTTP {}", resp.status()),
                Err(e) => last_err = format!("Request failed: {e}"),
            }
        }
        let Some(body_txt) = fetched else {
            return write_http_err(&mut stream, 400, &last_err).await;
        };
        let (incoming, single_id) = match parse_botpack_json(&body_txt, Some(raw_url)) {
            Ok(v) => v,
            Err(e) => return write_http_err(&mut stream, 400, &e).await,
        };
        let bp = botpack_path(&app.root);
        let mut merged = incoming.clone();
        if !replace_all {
            let existing = load_botpack(&bp);
            if let Some(old_bots) = existing.get("bots").and_then(|x| x.as_array()) {
                let mut list = old_bots.clone();
                if let Some(new_bots) = incoming.get("bots").and_then(|x| x.as_array()) {
                    for nb in new_bots {
                        let nid = nb.get("id").and_then(|x| x.as_str()).unwrap_or("");
                        if let Some(pos) = list.iter().position(|x| x.get("id").and_then(|s| s.as_str()) == Some(nid)) {
                            list[pos] = nb.clone();
                        } else if list.len() < 256 {
                            list.push(nb.clone());
                        }
                    }
                }
                merged["bots"] = Value::Array(list);
                if single_id.is_some() {
                    if let Some(n) = existing.get("name").and_then(|x| x.as_str()) {
                        merged["name"] = Value::String(n.to_string());
                    }
                }
            }
        }
        let serialized = serde_json::to_string_pretty(&merged).unwrap_or_default();
        if let Err(e) = save_botpack_atomic(&bp, &serialized) {
            return write_http_err(&mut stream, 500, &format!("Save failed: {e}")).await;
        }
        return write_http_json(&mut stream, 200, &json!({ "botpack": merged, "single_id": single_id })).await;
    }

    if method == "POST" && path == "/api/botpack/remove" {
        let bp = botpack_path(&app.root);
        if let Some(rm_id) = payload.get("id").and_then(|v| v.as_str()).map(str::trim).filter(|s| !s.is_empty()) {
            let mut cur = load_botpack(&bp);
            if let Some(arr) = cur.get_mut("bots").and_then(|x| x.as_array_mut()) {
                arr.retain(|b| b.get("id").and_then(|s| s.as_str()) != Some(rm_id));
                if arr.is_empty() {
                    let _ = fs::remove_file(&bp);
                } else {
                    let _ = save_botpack_atomic(&bp, &serde_json::to_string_pretty(&cur).unwrap_or_default());
                }
            }
        } else {
            let _ = fs::remove_file(&bp);
        }
        return write_http_json(&mut stream, 200, &json!({ "ok": true })).await;
    }

    if method == "POST" && path == "/api/themes/delete" {
        let id = payload.get("id").and_then(|v| v.as_str()).unwrap_or("");
        return match delete_custom_theme(&app.root.join("plugins/railbot/themes"), id) {
            Ok(()) => write_http_json(&mut stream, 200, &json!({ "ok": true })).await,
            Err(e) => write_http_err(&mut stream, 400, &e.to_string()).await,
        };
    }

    if method == "POST" && path == "/api/authorize" {
        let req_id = payload.get("req_id").and_then(|v| v.as_u64()).unwrap_or(0);
        let allow = payload.get("allow").and_then(|v| v.as_bool()).unwrap_or(false);
        if let Some(tx) = app.pending_perms.lock().await.remove(&req_id) {
            let _ = tx.send(allow);
        }
        return write_http_json(&mut stream, 200, &json!({ "ok": true })).await;
    }

    if method == "POST" && path == "/api/stop" {
        let req_proj = payload
            .get("project")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| is_valid_slug(s))
            .map(ToString::to_string);
        let target = match req_proj {
            Some(p) => p,
            None => app.active_project.lock().await.clone(),
        };
        if let Some(sess) = app.sessions.lock().await.get(&target) {
            sess.cancel_flag.store(true, Ordering::SeqCst);
        }
        return write_http_json(&mut stream, 200, &json!({ "ok": true })).await;
    }

    if method == "POST" && path == "/api/shutdown" {
        let _ = write_http_json(&mut stream, 200, &json!({ "ok": true })).await;
        tokio::spawn(async {
            tokio::time::sleep(std::time::Duration::from_millis(80)).await;
            std::process::exit(0);
        });
        return Ok(());
    }

    if method == "POST" && path == "/api/reset" {
        let rcfg = RailConfig::load(&app.root.join("plugins/railbot/config.json"));
        let fallback = app.active_project.lock().await.clone();
        let active =
            match resolve_req_project(&app.root, &rcfg, payload.get("project").and_then(|v| v.as_str()), &fallback) {
                Ok(p) => p,
                Err((status, msg)) => return write_http_err(&mut stream, status, &msg).await,
            };
        state::clear_workspace_session(&project_dir_in(&app.root, &rcfg, &active));
        let mut lock = app.sessions.lock().await;
        let next_gen = lock
            .get(&active)
            .map(|s| {
                s.cancel_flag.store(true, Ordering::SeqCst);
                s.generation + 1
            })
            .unwrap_or(1);
        let mut fresh = app.load_or_init_session(&active);
        fresh.generation = next_gen;
        lock.insert(active, fresh);
        return write_http_json(&mut stream, 200, &json!({ "ok": true })).await;
    }

    if method == "POST" && path == "/api/rewind" {
        let rcfg = RailConfig::load(&app.root.join("plugins/railbot/config.json"));
        let fallback = app.active_project.lock().await.clone();
        let active =
            match resolve_req_project(&app.root, &rcfg, payload.get("project").and_then(|v| v.as_str()), &fallback) {
                Ok(p) => p,
                Err((status, msg)) => return write_http_err(&mut stream, status, &msg).await,
            };
        let Some(ui_idx) = payload.get("ui_index").and_then(|v| v.as_u64()).map(|n| n as usize) else {
            return write_http_err(&mut stream, 400, "Missing ui_index").await;
        };
        let mut lock = app.sessions.lock().await;
        let sess = lock.entry(active.clone()).or_insert_with(|| app.load_or_init_session(&active));
        return match rewind_session_at(sess, ui_idx) {
            Ok(()) => write_http_json(&mut stream, 200, &json!({ "ok": true })).await,
            Err(msg) => write_http_err(&mut stream, 400, msg).await,
        };
    }

    if method == "POST" && path == "/api/compact" {
        let arg = payload.get("arg").and_then(|v| v.as_str()).unwrap_or("").trim();
        let raw_cmd = if arg.is_empty() { "/com".to_string() } else { format!("/com {arg}") };
        let Some(cmd) = state::parse_compact_cmd(&raw_cmd) else {
            return write_http_err(&mut stream, 400, "Usage: /com [N|on|off]").await;
        };
        let active = app.active_project.lock().await.clone();
        let mut lock = app.sessions.lock().await;
        let sess = lock.entry(active.clone()).or_insert_with(|| app.load_or_init_session(&active));
        let msg = match cmd {
            state::CompactCmd::Now(keep) => {
                let d = state::compact_messages(Some(&sess.workspace), &mut sess.llm_history, keep);
                if d == 0 {
                    format!("Nothing to compact yet (keeping last {keep} turn(s)).")
                } else {
                    let chars: usize = sess.llm_history.iter().map(|m| m.content_as_str().chars().count()).sum();
                    if let Some(ref mut st) = sess.last_stats {
                        st.prompt_tokens = (chars * 10) / 36;
                        st.completion_tokens = 0;
                    }
                    save_rail_session(sess);
                    format!("✓ Compacted {d} older turn(s) -> .rs/history.md (kept last {keep})")
                }
            }
            state::CompactCmd::AutoOn => {
                state::set_auto_compact(true);
                "✓ Auto-compact: on (75% ctx)".to_string()
            }
            state::CompactCmd::AutoOff => {
                state::set_auto_compact(false);
                "✓ Auto-compact: off".to_string()
            }
        };
        return write_http_json(&mut stream, 200, &json!({ "ok": true, "message": msg })).await;
    }

    if method == "POST" && path == "/api/export" {
        let active = app.active_project.lock().await.clone();
        let lock = app.sessions.lock().await;
        let Some(sess) = lock.get(&active) else {
            return write_http_err(&mut stream, 404, "Session not found").await;
        };
        let (rel, content) = export_session_markdown(sess)?;
        return write_http_json(&mut stream, 200, &json!({ "ok": true, "path": rel, "content": content })).await;
    }

    if method == "POST" && path == "/api/dispatch" {
        let rcfg = RailConfig::load(&app.root.join("plugins/railbot/config.json"));
        match handle_dispatch_api(&app, &rcfg, &payload).await {
            Ok(val) => return write_http_json(&mut stream, 200, &val).await,
            Err((code, msg)) => return write_http_err(&mut stream, code, &msg).await,
        }
    }

    if method == "POST" && path == "/api/memory" {
        let content = payload.get("content").and_then(|v| v.as_str()).unwrap_or("");
        let active = app.active_project.lock().await.clone();
        let mut lock = app.sessions.lock().await;
        let sess = lock.entry(active.clone()).or_insert_with(|| app.load_or_init_session(&active));
        atomic_write(&sess.workspace.join(".rs/memory.md"), content)?;
        if let Some(loaded) = Profile::load(&sess.profile_name) {
            let sys = build_system_prompt(&loaded, &sess.workspace, sess.is_agent, &sess.active_skills);
            if let Some(first) = sess.llm_history.first_mut() {
                first.content = Value::String(sys);
            }
        }
        return write_http_json(&mut stream, 200, &json!({ "ok": true })).await;
    }

    if method == "POST" && path == "/api/swarm/create" {
        let base = payload.get("base").and_then(|v| v.as_str()).unwrap_or("").trim().to_ascii_lowercase();
        if !is_valid_slug(&base) || base == "chat" {
            return write_http_err(&mut stream, 400, "Invalid swarm base slug").await;
        }
        let master_prof = payload.get("master_profile").and_then(|v| v.as_str()).unwrap_or("lfm3").trim().to_string();
        let wp_arr = payload.get("worker_profiles").and_then(|v| v.as_array());
        let workers = match plan_swarm_workers(&base, &master_prof, wp_arr) {
            Ok(w) => w,
            Err((status, msg)) => return write_http_err(&mut stream, status, &msg).await,
        };
        let master_dir = app.root.join("projects").join(&base);
        let worker_specs: Vec<(String, PathBuf, String, String)> = workers
            .into_iter()
            .map(|(slug, branch, prof)| {
                let dir = app.root.join("projects").join(&slug);
                (slug, dir, branch, prof)
            })
            .collect();

        let setup_res: std::result::Result<u8, (u16, String)> = (|| {
            let _guard = RAIL_CFG_LOCK.lock().unwrap_or_else(|e| e.into_inner());
            let cfg_path = app.root.join("plugins/railbot/config.json");
            let mut rcfg =
                RailConfig::load_for_write(&cfg_path).map_err(|e| (500, format!("Corrupt rail config: {e}")))?;
            if rcfg.project_paths.contains_key(&base) || master_dir.exists() {
                return Err((409, format!("Project '{base}' already exists")));
            }
            for (slug, w_dir, _, _) in &worker_specs {
                if rcfg.project_paths.contains_key(slug) || w_dir.exists() {
                    return Err((409, format!("Project '{slug}' already exists")));
                }
            }
            if master_prof.is_empty() || master_prof.contains("..") || Profile::load(&master_prof).is_none() {
                return Err((400, format!("Profile '{master_prof}' not found")));
            }
            for (_, _, _, prof_n) in &worker_specs {
                if prof_n.is_empty() || prof_n.contains("..") || Profile::load(prof_n).is_none() {
                    return Err((400, format!("Profile '{prof_n}' not found")));
                }
            }
            let color = next_swarm_color(&rcfg);
            let mut created: Vec<(PathBuf, String)> = Vec::new();
            let rollback = |created: &[(PathBuf, String)]| {
                for (wt_d, br) in created.iter().rev() {
                    swarm_remove_worktree(&master_dir, wt_d, br);
                }
                let _ = fs::remove_dir_all(&master_dir);
            };
            if let Err(e) = swarm_init_master_repo(&master_dir) {
                rollback(&created);
                return Err((500, e));
            }
            if let Err(e) = save_profile_ws_cfg(&master_dir, &master_prof) {
                rollback(&created);
                return Err(e);
            }
            for (_, wt_d, br, pr) in &worker_specs {
                if let Err(e) = swarm_spawn_worktree(&master_dir, wt_d, br) {
                    rollback(&created);
                    return Err((500, e));
                }
                created.push((wt_d.clone(), br.clone()));
                if let Err(e) = save_profile_ws_cfg(wt_d, pr) {
                    rollback(&created);
                    return Err(e);
                }
            }
            rcfg.project_swarms.insert(
                base.clone(),
                SwarmLink { master: base.clone(), branch: String::new(), color, new_swarm: true },
            );
            for (slug, _, br, _) in &worker_specs {
                rcfg.project_swarms.insert(
                    slug.clone(),
                    SwarmLink { master: base.clone(), branch: br.clone(), color, new_swarm: false },
                );
            }
            let grp = "swarm".to_string();
            for slug in std::iter::once(&base).chain(worker_specs.iter().map(|(s, _, _, _)| s)) {
                let entry = rcfg.project_labels.entry(slug.clone()).or_default();
                if !entry.iter().any(|x| x == &grp) {
                    entry.push(grp.clone());
                }
            }
            rcfg.last_project = Some(base.clone());
            rcfg.save(&cfg_path).map_err(|e| (500, e.to_string()))?;
            Ok(color)
        })();
        let color = match setup_res {
            Ok(c) => c,
            Err((status, msg)) => return write_http_err(&mut stream, status, &msg).await,
        };
        {
            let mut lock = app.sessions.lock().await;
            lock.remove(&base);
            for (slug, _, _, _) in &worker_specs {
                lock.remove(slug);
            }
        }
        *app.active_project.lock().await = base.clone();
        let worker_slugs: Vec<String> = worker_specs.into_iter().map(|(s, _, _, _)| s).collect();
        return write_http_json(
            &mut stream,
            200,
            &json!({ "ok": true, "master": base, "workers": worker_slugs, "color": color }),
        )
        .await;
    }

    if method == "POST" && path == "/api/swarm/fork" {
        let master = payload.get("master").and_then(|v| v.as_str()).unwrap_or("").trim().to_string();
        if !is_valid_slug(&master) || master == "chat" {
            return write_http_err(&mut stream, 400, "Invalid master project").await;
        }
        let prof_req = payload.get("profile").and_then(|v| v.as_str()).map(str::trim).unwrap_or("").to_string();

        let fork_res: std::result::Result<(String, u8), (u16, String)> = (|| {
            let _guard = RAIL_CFG_LOCK.lock().unwrap_or_else(|e| e.into_inner());
            let cfg_path = app.root.join("plugins/railbot/config.json");
            let mut rcfg =
                RailConfig::load_for_write(&cfg_path).map_err(|e| (500, format!("Corrupt rail config: {e}")))?;
            if let Some(existing) = rcfg.project_swarms.get(&master) {
                if !existing.branch.is_empty() && existing.master != master {
                    return Err((400, "Cannot fork from a worker worktree; fork from master".into()));
                }
            }
            let master_dir = project_dir_in(&app.root, &rcfg, &master);
            if !master_dir.is_dir() {
                return Err((404, format!("Project '{master}' not found")));
            }
            let prof_name = if prof_req.is_empty() {
                let ws_c = resolve_project_cfg(&app.root.join("profiles"), &master_dir, &master);
                if ws_c.profile_name.is_empty() {
                    "gem35".to_string()
                } else {
                    ws_c.profile_name
                }
            } else {
                prof_req.clone()
            };
            if prof_name.is_empty() || prof_name.contains("..") || Profile::load(&prof_name).is_none() {
                return Err((400, format!("Profile '{prof_name}' not found")));
            }
            let worker = (1..=20)
                .map(|i| format!("{master}-{i}"))
                .find(|s| {
                    is_valid_slug(s)
                        && !rcfg.project_paths.contains_key(s)
                        && !app.root.join("projects").join(s).exists()
                })
                .ok_or_else(|| (409, "No available worker slot for this master".to_string()))?;
            let wt_dir = app.root.join("projects").join(&worker);
            let branch = format!("swarm/{worker}");
            let color = rcfg.project_swarms.get(&master).map(|s| s.color).unwrap_or_else(|| next_swarm_color(&rcfg));

            swarm_init_master_repo(&master_dir).map_err(|e| (500, e))?;
            swarm_checkpoint_master(&master_dir, &master)?;
            if let Err(e) = swarm_spawn_worktree(&master_dir, &wt_dir, &branch) {
                swarm_remove_worktree(&master_dir, &wt_dir, &branch);
                return Err((500, e));
            }
            if let Err(e) = save_profile_ws_cfg(&wt_dir, &prof_name) {
                swarm_remove_worktree(&master_dir, &wt_dir, &branch);
                return Err(e);
            }
            rcfg.project_swarms.entry(master.clone()).or_insert_with(|| SwarmLink {
                master: master.clone(),
                branch: String::new(),
                color,
                new_swarm: false,
            });
            rcfg.project_swarms
                .insert(worker.clone(), SwarmLink { master: master.clone(), branch, color, new_swarm: false });
            let grp = "swarm".to_string();
            for slug in [&master, &worker] {
                let entry = rcfg.project_labels.entry(slug.clone()).or_default();
                if !entry.iter().any(|x| x == &grp) {
                    entry.push(grp.clone());
                }
            }
            rcfg.last_project = Some(worker.clone());
            rcfg.save(&cfg_path).map_err(|e| (500, e.to_string()))?;
            Ok((worker, color))
        })();
        let (worker, color) = match fork_res {
            Ok(v) => v,
            Err((status, msg)) => return write_http_err(&mut stream, status, &msg).await,
        };
        app.sessions.lock().await.remove(&worker);
        *app.active_project.lock().await = worker.clone();
        return write_http_json(
            &mut stream,
            200,
            &json!({ "ok": true, "master": master, "worker": worker, "color": color }),
        )
        .await;
    }

    if method == "POST" && path == "/api/swarm/finish" {
        let name = payload.get("name").and_then(|v| v.as_str()).unwrap_or("").trim();
        let action = payload.get("action").and_then(|v| v.as_str()).unwrap_or("").trim();
        if !is_valid_slug(name) || !matches!(action, "merge" | "discard") {
            return write_http_err(&mut stream, 400, "Invalid swarm action or project").await;
        }
        let rcfg = RailConfig::load(&app.root.join("plugins/railbot/config.json"));
        let Some(sw) = rcfg.project_swarms.get(name).cloned() else {
            return write_http_err(&mut stream, 404, "Not a swarm worktree project").await;
        };
        if sw.branch.is_empty() || sw.master == name {
            return write_http_err(&mut stream, 400, "Cannot merge or discard swarm master").await;
        }
        let master_dir = project_dir_in(&app.root, &rcfg, &sw.master);
        let wt_dir = project_dir_in(&app.root, &rcfg, name);
        if !master_dir.is_dir() || !wt_dir.is_dir() {
            return write_http_err(&mut stream, 404, "Swarm directory missing on disk").await;
        }
        if action == "merge" {
            if let Err((status, msg)) = swarm_squash_merge_worker(&master_dir, &wt_dir, name, &sw.branch) {
                return write_http_err(&mut stream, status, &msg).await;
            }
        }
        swarm_remove_worktree(&master_dir, &wt_dir, &sw.branch);
        let cfg_res: std::result::Result<(), (u16, String)> = (|| {
            let _guard = RAIL_CFG_LOCK.lock().unwrap_or_else(|e| e.into_inner());
            let cfg_path = app.root.join("plugins/railbot/config.json");
            let mut cfg = RailConfig::load_for_write(&cfg_path).map_err(|e| (500, e.to_string()))?;
            let swept = !sweep_rail_config(&app.root, &mut cfg, Some(name)).is_empty();
            let pruned = !prune_orphan_swarms(&mut cfg).is_empty();
            if swept || pruned {
                cfg.save(&cfg_path).map_err(|e| (500, e.to_string()))?;
            }
            Ok(())
        })();
        if let Err((status, msg)) = cfg_res {
            return write_http_err(&mut stream, status, &msg).await;
        }
        if let Some(s) = app.sessions.lock().await.remove(name) {
            s.cancel_flag.store(true, Ordering::SeqCst);
        }
        let mut active = app.active_project.lock().await;
        if *active == name {
            *active = if master_dir.is_dir() { sw.master.clone() } else { "chat".into() };
        }
        return write_http_json(&mut stream, 200, &json!({ "ok": true, "master": sw.master })).await;
    }

    if method == "POST" && path == "/api/swarm/delete" {
        let name = payload.get("name").and_then(|v| v.as_str()).unwrap_or("").trim();
        if !is_valid_slug(name) || name == "chat" {
            return write_http_err(&mut stream, 400, "Invalid or protected project slug").await;
        }
        let rcfg = RailConfig::load(&app.root.join("plugins/railbot/config.json"));
        let Some(workers) = collect_swarm_members(&rcfg, name) else {
            return write_http_err(&mut stream, 404, "Not a swarm master").await;
        };
        if rcfg.project_paths.contains_key(name) || workers.iter().any(|(w, _)| rcfg.project_paths.contains_key(w)) {
            return write_http_err(&mut stream, 403, "Cannot delete an external folder; unlink it instead").await;
        }
        let projects_root = app.root.join("projects").canonicalize()?;
        let check_dir = |dir: &Path| -> std::result::Result<bool, (u16, String)> {
            match fs::symlink_metadata(dir) {
                Err(_) => Ok(false),
                Ok(meta) => {
                    if meta.file_type().is_symlink()
                        || !meta.is_dir()
                        || !dir.canonicalize().is_ok_and(|c| c.starts_with(&projects_root) && c != projects_root)
                    {
                        Err((403, "Forbidden project path".into()))
                    } else {
                        Ok(true)
                    }
                }
            }
        };
        let master_dir = projects_root.join(name);
        if let Err((st, msg)) = check_dir(&master_dir) {
            return write_http_err(&mut stream, st, &msg).await;
        }
        let mut worker_dirs: Vec<(String, PathBuf, SwarmLink)> = Vec::with_capacity(workers.len());
        for (w, sw) in workers {
            let wd = projects_root.join(&w);
            if let Err((st, msg)) = check_dir(&wd) {
                return write_http_err(&mut stream, st, &msg).await;
            }
            worker_dirs.push((w, wd, sw));
        }
        for (_, wd, sw) in &worker_dirs {
            if !sw.branch.is_empty() && master_dir.is_dir() && wd.is_dir() {
                swarm_remove_worktree(&master_dir, wd, &sw.branch);
            }
            if wd.exists() {
                fs::remove_dir_all(wd)?;
            }
        }
        if master_dir.exists() {
            fs::remove_dir_all(&master_dir)?;
        }
        let res: std::result::Result<(), (u16, String)> = (|| {
            let _guard = RAIL_CFG_LOCK.lock().unwrap_or_else(|e| e.into_inner());
            let cfg_path = app.root.join("plugins/railbot/config.json");
            let mut cfg = RailConfig::load_for_write(&cfg_path).map_err(|e| (500, e.to_string()))?;
            let dead = sweep_rail_config(&app.root, &mut cfg, None);
            let had_master = cfg.project_swarms.remove(name).is_some();
            if !dead.is_empty() || had_master {
                cfg.save(&cfg_path).map_err(|e| (500, e.to_string()))?;
            }
            Ok(())
        })();
        if let Err((status, msg)) = res {
            return write_http_err(&mut stream, status, &msg).await;
        }
        let mut deleted = Vec::with_capacity(1 + worker_dirs.len());
        deleted.push(name.to_string());
        for (w, _, _) in worker_dirs {
            deleted.push(w);
        }
        {
            let mut sess = app.sessions.lock().await;
            for slug in &deleted {
                if let Some(s) = sess.remove(slug) {
                    s.cancel_flag.store(true, Ordering::SeqCst);
                }
            }
        }
        let active_now = {
            let mut active = app.active_project.lock().await;
            if deleted.iter().any(|s| s == active.as_str()) {
                *active = "chat".into();
            }
            active.clone()
        };
        return write_http_json(&mut stream, 200, &json!({ "ok": true, "deleted": deleted, "active": active_now }))
            .await;
    }

    if method == "POST" && path == "/api/project/create" {
        let name = payload.get("name").and_then(|v| v.as_str()).unwrap_or("").trim().to_ascii_lowercase();
        let prof_name = payload.get("profile").and_then(|v| v.as_str()).unwrap_or("lfm3").trim();
        let raw_ext = payload.get("path").and_then(|v| v.as_str()).map(str::trim).unwrap_or("");
        if !is_valid_slug(&name) || name == "chat" {
            return write_http_err(&mut stream, 400, "Invalid project slug").await;
        }
        let ext_canon = if raw_ext.is_empty() {
            None
        } else {
            match validate_external_workspace_path(raw_ext, &app.root) {
                Ok(p) => Some(p),
                Err(e) => return write_http_err(&mut stream, 400, &e).await,
            }
        };
        let proj_res: std::result::Result<PathBuf, (u16, String)> = (|| {
            let mut d = app.root.join("projects").join(&name);
            let _guard = RAIL_CFG_LOCK.lock().unwrap_or_else(|e| e.into_inner());
            let cfg_path = app.root.join("plugins/railbot/config.json");
            let mut rcfg =
                RailConfig::load_for_write(&cfg_path).map_err(|e| (500, format!("Corrupt rail config: {e}")))?;
            if let Some(ref canon) = ext_canon {
                let canon_str = canon.display().to_string();
                if rcfg.project_paths.contains_key(&name) || d.exists() {
                    return Err((409, "Project name already exists".into()));
                }
                if let Some((other, _)) = rcfg.project_paths.iter().find(|(_, p)| p.as_str() == canon_str) {
                    return Err((409, format!("Folder already linked as '{other}'")));
                }
                sweep_rail_config(&app.root, &mut rcfg, Some(&name));
                d = canon.clone();
                rcfg.project_paths.insert(name.clone(), canon_str);
                rcfg.last_project = Some(name.clone());
                rcfg.save(&cfg_path).map_err(|e| (500, e.to_string()))?;
            } else if rcfg.project_paths.contains_key(&name) || d.join(".rs/config.json").exists() {
                return Err((409, "Project already exists".into()));
            } else if !sweep_rail_config(&app.root, &mut rcfg, Some(&name)).is_empty() {
                rcfg.save(&cfg_path).map_err(|e| (500, e.to_string()))?;
            }
            Ok(d)
        })();
        let proj_dir = match proj_res {
            Ok(d) => d,
            Err((status, msg)) => return write_http_err(&mut stream, status, &msg).await,
        };
        let prof = Profile::load(prof_name).unwrap_or_else(|| Profile::parse("ROLE: Assistant."));
        let is_agent = !is_chat_profile(prof_name);
        let cfg = WorkspaceConfig {
            profile_name: if is_agent { prof_name.to_string() } else { "chat".into() },
            is_agent,
            tier: prof.tier,
            adapters: prof.adapters,
            delegate: prof.delegate,
        };
        cfg.save(&proj_dir)?;
        if ext_canon.is_none() {
            set_last_project(&app.root, &name);
        }
        app.sessions.lock().await.remove(&name);
        *app.active_project.lock().await = name.clone();
        return write_http_json(&mut stream, 200, &json!({ "name": name })).await;
    }

    if method == "POST" && path == "/api/project/unlink" {
        let name = payload.get("name").and_then(|v| v.as_str()).unwrap_or("").trim();
        if !is_valid_slug(name) {
            return write_http_err(&mut stream, 400, "Invalid project slug").await;
        }
        let unlink_res: std::result::Result<bool, (u16, String)> = (|| {
            let _guard = RAIL_CFG_LOCK.lock().unwrap_or_else(|e| e.into_inner());
            let cfg_path = app.root.join("plugins/railbot/config.json");
            let mut rcfg =
                RailConfig::load_for_write(&cfg_path).map_err(|e| (500, format!("Corrupt rail config: {e}")))?;
            let had = rcfg.project_paths.remove(name).is_some();
            let swept = !sweep_rail_config(&app.root, &mut rcfg, Some(name)).is_empty();
            if had || swept {
                rcfg.save(&cfg_path).map_err(|e| (500, e.to_string()))?;
            }
            Ok(had)
        })();
        let removed = match unlink_res {
            Ok(r) => r,
            Err((status, msg)) => return write_http_err(&mut stream, status, &msg).await,
        };
        if !removed {
            return write_http_err(&mut stream, 404, "External project not found").await;
        }
        app.sessions.lock().await.remove(name);
        let mut active = app.active_project.lock().await;
        if *active == name {
            *active = "chat".into();
        }
        return write_http_json(&mut stream, 200, &json!({ "ok": true })).await;
    }

    if method == "POST" && path == "/api/project/git" {
        let name = payload.get("name").and_then(|v| v.as_str()).unwrap_or("").trim();
        let Some(enable) = payload.get("enable").and_then(|v| v.as_bool()) else {
            return write_http_err(&mut stream, 400, "Missing 'enable' boolean").await;
        };
        if !is_valid_slug(name) {
            return write_http_err(&mut stream, 400, "Invalid project slug").await;
        }
        let rcfg = RailConfig::load(&app.root.join("plugins/railbot/config.json"));
        let is_ext = rcfg.project_paths.contains_key(name);
        if !enable && rcfg.project_swarms.values().any(|s| !s.branch.is_empty() && s.master == name) {
            return write_http_err(&mut stream, 400, "Finish or discard active swarm workers first").await;
        }
        if is_ext && !enable {
            return write_http_err(&mut stream, 403, "Cannot remove .git of an external folder").await;
        }
        let proj_dir = if is_ext {
            project_dir_in(&app.root, &rcfg, name)
        } else {
            let projects_root = app.root.join("projects").canonicalize()?;
            let d = projects_root.join(name);
            if !d.canonicalize().is_ok_and(|c| c.starts_with(&projects_root)) {
                return write_http_err(&mut stream, 404, "Project not found").await;
            }
            d
        };
        if !proj_dir.is_dir() {
            return write_http_err(&mut stream, 404, "Project not found").await;
        }
        let has_git = match set_project_git(&proj_dir, enable) {
            Ok(v) => v,
            Err(e) => return write_http_err(&mut stream, 500, &e.to_string()).await,
        };
        if !has_git && rcfg.project_swarms.contains_key(name) {
            let res: std::result::Result<(), (u16, String)> = (|| {
                let _guard = RAIL_CFG_LOCK.lock().unwrap_or_else(|e| e.into_inner());
                let cfg_path = app.root.join("plugins/railbot/config.json");
                let mut cfg = RailConfig::load_for_write(&cfg_path).map_err(|e| (500, e.to_string()))?;
                if !prune_orphan_swarms(&mut cfg).is_empty() {
                    cfg.save(&cfg_path).map_err(|e| (500, e.to_string()))?;
                }
                Ok(())
            })();
            if let Err((status, msg)) = res {
                return write_http_err(&mut stream, status, &msg).await;
            }
        }
        return write_http_json(&mut stream, 200, &json!({ "ok": true, "has_git": has_git })).await;
    }

    if method == "POST" && path == "/api/project/delete" {
        let name = payload.get("name").and_then(|v| v.as_str()).unwrap_or("").trim();
        if !is_valid_slug(name) || name == "chat" {
            return write_http_err(&mut stream, 400, "Invalid or protected project slug").await;
        }
        let rcfg = RailConfig::load(&app.root.join("plugins/railbot/config.json"));
        if rcfg.project_paths.contains_key(name) {
            return write_http_err(&mut stream, 403, "Cannot delete an external folder; unlink it instead").await;
        }
        let projects_root = app.root.join("projects").canonicalize()?;
        let proj_dir = projects_root.join(name);
        let Ok(meta) = fs::symlink_metadata(&proj_dir) else {
            return write_http_err(&mut stream, 404, "Project not found").await;
        };
        if meta.file_type().is_symlink()
            || !meta.is_dir()
            || !proj_dir.canonicalize().is_ok_and(|c| c.starts_with(&projects_root) && c != projects_root)
        {
            return write_http_err(&mut stream, 403, "Forbidden project path").await;
        }
        if let Some(sw) = rcfg.project_swarms.get(name) {
            if !sw.branch.is_empty() && sw.master != name {
                let mdir = project_dir_in(&app.root, &rcfg, &sw.master);
                swarm_remove_worktree(&mdir, &proj_dir, &sw.branch);
            }
        }
        if proj_dir.exists() {
            fs::remove_dir_all(&proj_dir)?;
        }
        let res: std::result::Result<(), (u16, String)> = (|| {
            let _guard = RAIL_CFG_LOCK.lock().unwrap_or_else(|e| e.into_inner());
            let cfg_path = app.root.join("plugins/railbot/config.json");
            let mut cfg = RailConfig::load_for_write(&cfg_path).map_err(|e| (500, e.to_string()))?;
            let swept = !sweep_rail_config(&app.root, &mut cfg, Some(name)).is_empty();
            let pruned = !prune_orphan_swarms(&mut cfg).is_empty();
            if swept || pruned {
                cfg.save(&cfg_path).map_err(|e| (500, e.to_string()))?;
            }
            Ok(())
        })();
        if let Err((status, msg)) = res {
            return write_http_err(&mut stream, status, &msg).await;
        }
        if let Some(s) = app.sessions.lock().await.remove(name) {
            s.cancel_flag.store(true, Ordering::SeqCst);
        }
        let mut active = app.active_project.lock().await;
        if *active == name {
            *active = "chat".into();
        }
        return write_http_json(&mut stream, 200, &json!({ "ok": true })).await;
    }

    if method == "POST" && path == "/api/project/prune" {
        let dry_run = payload.get("dry_run").and_then(|v| v.as_bool()).unwrap_or(false);
        let cfg_path = app.root.join("plugins/railbot/config.json");
        let stale = if dry_run {
            let mut cfg = RailConfig::load(&cfg_path);
            let mut dead = sweep_rail_config(&app.root, &mut cfg, None);
            for s in prune_orphan_swarms(&mut cfg) {
                dead.push(format!("swarm:{s}"));
            }
            dead
        } else {
            let res: std::result::Result<Vec<String>, (u16, String)> = (|| {
                let _guard = RAIL_CFG_LOCK.lock().unwrap_or_else(|e| e.into_inner());
                let mut cfg = RailConfig::load_for_write(&cfg_path).map_err(|e| (500, e.to_string()))?;
                let mut dead = sweep_rail_config(&app.root, &mut cfg, None);
                let orphans = prune_orphan_swarms(&mut cfg);
                if !dead.is_empty() || !orphans.is_empty() {
                    cfg.save(&cfg_path).map_err(|e| (500, e.to_string()))?;
                }
                for s in orphans {
                    dead.push(format!("swarm:{s}"));
                }
                Ok(dead)
            })();
            match res {
                Ok(dead) => {
                    if !dead.is_empty() {
                        let mut lock = app.sessions.lock().await;
                        for g in &dead {
                            if let Some(s) = lock.remove(g) {
                                s.cancel_flag.store(true, Ordering::SeqCst);
                            }
                        }
                        drop(lock);
                        let mut active = app.active_project.lock().await;
                        if dead.iter().any(|g| g == &*active) {
                            *active = "chat".into();
                        }
                    }
                    dead
                }
                Err((status, msg)) => return write_http_err(&mut stream, status, &msg).await,
            }
        };
        return write_http_json(&mut stream, 200, &json!({ "ok": true, "count": stale.len(), "stale": stale })).await;
    }

    if method == "POST" && path == "/api/project/clean" {
        let name = payload.get("name").and_then(|v| v.as_str()).unwrap_or("").trim();
        if !is_valid_slug(name) {
            return write_http_err(&mut stream, 400, "Invalid project slug").await;
        }
        let rcfg = RailConfig::load(&app.root.join("plugins/railbot/config.json"));
        if rcfg.project_paths.contains_key(name) {
            return write_http_err(&mut stream, 403, "Cannot wipe an external folder; unlink it instead").await;
        }
        let projects_root = app.root.join("projects").canonicalize()?;
        let proj_dir = projects_root.join(name);
        if !proj_dir.is_dir() || !proj_dir.canonicalize().is_ok_and(|c| c.starts_with(&projects_root)) {
            return write_http_err(&mut stream, 404, "Project not found").await;
        }
        let removed = clean_project_dir(&proj_dir)?;
        return write_http_json(&mut stream, 200, &json!({ "ok": true, "removed": removed })).await;
    }

    if method == "POST" && path == "/api/file/delete" {
        let rel = payload.get("path").and_then(|v| v.as_str()).unwrap_or("").trim();
        let active = app.active_project.lock().await.clone();
        let rcfg = RailConfig::load(&app.root.join("plugins/railbot/config.json"));
        let proj_dir = project_dir_in(&app.root, &rcfg, &active);
        let bnd = SecurityBoundary::new_headless(&proj_dir);
        let target = bnd.resolve_path(rel);
        if bnd.is_outside(&target) || is_protected_delete_path(rel, &target, &bnd.root) {
            return write_http_err(&mut stream, 403, "Forbidden path").await;
        }
        let Ok(meta) = fs::symlink_metadata(&target) else {
            return write_http_err(&mut stream, 404, "File not found").await;
        };
        if meta.file_type().is_symlink() || !meta.is_file() {
            return write_http_err(&mut stream, 400, "Not a regular file").await;
        }
        fs::remove_file(&target)?;
        if rel == ".rs/session.json" {
            let mut lock = app.sessions.lock().await;
            let next_gen = lock
                .get(&active)
                .map(|s| {
                    s.cancel_flag.store(true, Ordering::SeqCst);
                    s.generation + 1
                })
                .unwrap_or(1);
            let mut fresh = app.load_or_init_session(&active);
            fresh.generation = next_gen;
            lock.insert(active, fresh);
        }
        if let Some(parent) = target.parent() {
            if parent.file_name().is_some_and(|n| n == "__pycache__")
                && fs::read_dir(parent).is_ok_and(|mut r| r.next().is_none())
            {
                let _ = fs::remove_dir(parent);
            }
        }
        return write_http_json(&mut stream, 200, &json!({ "ok": true })).await;
    }

    if method == "POST" && path == "/api/settings/local" {
        if let Some(p_val) = payload.get("local_port") {
            let port_opt = match p_val.as_u64() {
                Some(n) if (1..=65535).contains(&n) => Some(n.to_string()),
                _ => match p_val.as_str().map(str::trim) {
                    Some("") => None,
                    Some(s) => match s.parse::<u16>() {
                        Ok(n) if n > 0 => Some(n.to_string()),
                        _ => return write_http_err(&mut stream, 400, "Invalid port (1-65535)").await,
                    },
                    None => None,
                },
            };
            set_env_kv(&get_env_path(), "LOCAL_PORT", port_opt.as_deref())?;
        }
        if let Some(m_val) = payload.get("local_model").and_then(|v| v.as_str()) {
            let m = m_val.trim();
            if m.chars().any(char::is_control) {
                return write_http_err(&mut stream, 400, "Invalid model name").await;
            }
            set_env_kv(&get_env_path(), "LOCAL_MODEL", (!m.is_empty()).then_some(m))?;
        }
        let cfg_res: std::result::Result<RailConfig, (u16, String)> = (|| {
            let _guard = RAIL_CFG_LOCK.lock().unwrap_or_else(|e| e.into_inner());
            let cfg_path = app.root.join("plugins/railbot/config.json");
            let mut cfg = RailConfig::load_for_write(&cfg_path).map_err(|e| (500, e.to_string()))?;
            if let Some(raw_scr) = payload.get("local_script").and_then(|v| v.as_str()) {
                let s = raw_scr.trim();
                cfg.local_script = if s.is_empty() {
                    None
                } else {
                    Some(validate_local_script(s).map_err(|e| (400, e))?.display().to_string())
                };
                cfg.save(&cfg_path).map_err(|e| (500, e.to_string()))?;
            }
            Ok(cfg)
        })();
        return match cfg_res {
            Ok(c) => {
                write_http_json(
                    &mut stream,
                    200,
                    &json!({ "ok": true, "local_port": get_local_port(), "local_script": c.local_script }),
                )
                .await
            }
            Err((st, msg)) => write_http_err(&mut stream, st, &msg).await,
        };
    }

    if method == "POST" && path == "/api/local/load" {
        let id = payload.get("id").and_then(|v| v.as_str()).unwrap_or("").trim();
        if id.is_empty() || id.chars().any(char::is_control) {
            return write_http_err(&mut stream, 400, "Missing model id").await;
        }
        let rcfg = RailConfig::load(&app.root.join("plugins/railbot/config.json"));
        let port = get_local_port();
        if let Some(ref script_raw) = rcfg.local_script {
            let sp = match validate_local_script(script_raw) {
                Ok(p) => p,
                Err(e) => return write_http_err(&mut stream, 400, &e).await,
            };
            let port_s = port.to_string();
            return match run_script_json(&sp, &["--load", id, "--port", &port_s]).await {
                Ok(v) if v.get("ok").and_then(|x| x.as_bool()) == Some(true) => {
                    write_http_json(&mut stream, 200, &v).await
                }
                Ok(v) => {
                    write_http_err(
                        &mut stream,
                        400,
                        v.get("error").and_then(|x| x.as_str()).unwrap_or("Failed to load model"),
                    )
                    .await
                }
                Err(e) => write_http_err(&mut stream, 500, &e).await,
            };
        }
        set_env_kv(&get_env_path(), "LOCAL_MODEL", Some(id))?;
        let load_url = format!("http://127.0.0.1:{port}/models/load");
        let router_ok = app
            .http
            .post(&load_url)
            .json(&json!({ "model": id }))
            .timeout(std::time::Duration::from_secs(3))
            .send()
            .await
            .is_ok_and(|r| r.status().is_success());
        return write_http_json(
            &mut stream,
            200,
            &json!({ "ok": true, "routed": if router_ok { "router" } else { "env" } }),
        )
        .await;
    }

    if method == "POST" && path == "/api/local/unload" {
        let rcfg = RailConfig::load(&app.root.join("plugins/railbot/config.json"));
        let port = get_local_port();
        if let Some(ref script_raw) = rcfg.local_script {
            let sp = match validate_local_script(script_raw) {
                Ok(p) => p,
                Err(e) => return write_http_err(&mut stream, 400, &e).await,
            };
            return match run_script_json(&sp, &["--unload"]).await {
                Ok(v) => write_http_json(&mut stream, 200, &v).await,
                Err(e) => write_http_err(&mut stream, 500, &e).await,
            };
        }
        let target = payload
            .get("id")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToString::to_string)
            .or_else(|| read_local_model_env(&get_env_path()));
        set_env_kv(&get_env_path(), "LOCAL_MODEL", None)?;
        if let Some(id) = target {
            let unload_url = format!("http://127.0.0.1:{port}/models/unload");
            let _ = app
                .http
                .post(&unload_url)
                .json(&json!({ "model": id }))
                .timeout(std::time::Duration::from_secs(2))
                .send()
                .await;
        }
        return write_http_json(&mut stream, 200, &json!({ "ok": true })).await;
    }

    if method == "POST" && path == "/api/settings/provider" {
        let toggle = payload.get("toggle_slot").and_then(|v| v.as_str());
        let model = payload.get("model").and_then(|v| v.as_str());
        let max_tok = payload.get("max_tokens").and_then(|v| v.as_u64()).map(|n| n as usize);
        let max_rnd = payload.get("max_rounds").and_then(|v| v.as_u64()).map(|n| n as usize);
        update_env_file(&get_env_path(), toggle, model, max_tok, max_rnd)?;
        if toggle.is_some() || model.is_some() {
            // Prevent the next /api/state poll from auto-switching away from this project.
            let next_model = ProviderConfig::load().await.model;
            *app.last_model.lock().await = Some(next_model);
        }
        return write_http_json(&mut stream, 200, &json!({ "ok": true })).await;
    }

    if method == "POST" && path == "/api/settings/profile" {
        let active = app.active_project.lock().await.clone();
        let mut lock = app.sessions.lock().await;
        let sess = lock.entry(active.clone()).or_insert_with(|| app.load_or_init_session(&active));

        if let Some(new_prof) = payload.get("profile_name").and_then(|v| v.as_str()) {
            if let Some(loaded) = Profile::load(new_prof) {
                let is_agent_now = !is_chat_profile(new_prof);
                sess.is_agent = is_agent_now;
                sess.profile_name = new_prof.to_string();
                sess.tier = loaded.tier.clone();
                sess.adapters = loaded.adapters;
                sess.delegate = loaded.delegate;
                sess.mcp_servers = loaded.mcp_servers.clone();
                sess.mcp_tools = loaded.mcp_tools.clone();
                sess.ctx_override = loaded.ctx;
                sess.reasoning = loaded.reasoning_budget.clone();
                sess.profile_reasoning = loaded.reasoning_budget.clone();
                sess.hud_summary = rail_hud_summary(&loaded, is_agent_now);
                set_profile_max_tokens(loaded.ctx);
                let cfg = WorkspaceConfig {
                    profile_name: sess.profile_name.clone(),
                    is_agent: is_agent_now,
                    tier: sess.tier.clone(),
                    adapters: sess.adapters,
                    delegate: sess.delegate,
                };
                let _ = cfg.save(&sess.workspace);
                let sys = build_system_prompt(&loaded, &sess.workspace, is_agent_now, &sess.active_skills);
                if let Some(first) = sess.llm_history.first_mut() {
                    first.content = Value::String(sys);
                }
            }
        }

        let mut skills_dirty = false;
        if let Some(sk) = payload.get("skill_toggle").and_then(|v| v.as_str()) {
            if let Some(pos) = sess.active_skills.iter().position(|x| x == sk) {
                sess.active_skills.remove(pos);
            } else if Skill::load(sk).is_some() {
                sess.active_skills.push(sk.to_string());
            }
            skills_dirty = true;
        }
        if let Some(arr) = payload.get("skills_set").and_then(|v| v.as_array()) {
            sess.active_skills = arr
                .iter()
                .filter_map(|v| v.as_str())
                .filter(|s| Skill::load(s).is_some())
                .map(ToString::to_string)
                .collect();
            skills_dirty = true;
        }
        if skills_dirty {
            let loaded = Profile::load(&sess.profile_name).unwrap_or_else(|| Profile::parse("ROLE: Assistant."));
            let sys = build_system_prompt(&loaded, &sess.workspace, sess.is_agent, &sess.active_skills);
            if let Some(first) = sess.llm_history.first_mut() {
                first.content = Value::String(sys);
            }
        }

        if let Some(r_raw) = payload.get("reasoning").and_then(|v| v.as_str()) {
            sess.reasoning = if r_raw.is_empty() { None } else { ReasoningSetting::parse(r_raw) };
        }
        save_rail_session(sess);
        return write_http_json(&mut stream, 200, &json!({ "ok": true })).await;
    }

    if method == "POST" && path == "/api/settings/ui" {
        let cfg_res: std::result::Result<RailConfig, (u16, String)> = (|| {
            let _guard = RAIL_CFG_LOCK.lock().unwrap_or_else(|e| e.into_inner());
            let cfg_path = app.root.join("plugins/railbot/config.json");
            let mut cfg =
                RailConfig::load_for_write(&cfg_path).map_err(|e| (500, format!("Corrupt rail config: {e}")))?;
            let mut dirty_cfg = false;
            if let Some(show_rp) = payload.get("show_right_panel").and_then(|v| v.as_bool()) {
                cfg.show_right_panel = show_rp;
                dirty_cfg = true;
            }
            if let Some(bm) = payload.get("bot_mode").and_then(|v| v.as_bool()) {
                cfg.bot_mode = bm;
                dirty_cfg = true;
            }
            if let Some(ve) = payload.get("voice_enabled").and_then(|v| v.as_bool()) {
                cfg.voice_enabled = ve;
                app.voice_enabled.store(ve, Ordering::SeqCst);
                dirty_cfg = true;
            }
            if let Some(arr) = payload.get("hidden_projects").and_then(|v| v.as_array()) {
                cfg.hidden_projects = sanitize_hidden_projects(arr);
                dirty_cfg = true;
            }
            if let Some(obj) = payload.get("project_labels").and_then(|v| v.as_object()) {
                cfg.project_labels = sanitize_project_labels(obj);
                dirty_cfg = true;
            }
            if let Some(obj) = payload.get("project_names").and_then(|v| v.as_object()) {
                cfg.project_names = sanitize_project_names(obj);
                dirty_cfg = true;
            }
            if let Some(obj) = payload.get("project_descriptions").and_then(|v| v.as_object()) {
                cfg.project_descriptions = sanitize_project_descriptions(obj);
                dirty_cfg = true;
            }
            if let Some(obj) = payload.get("project_bots").and_then(|v| v.as_object()) {
                cfg.project_bots = sanitize_project_bots_with_ext(obj, &app.root.join("projects"), &cfg.project_paths)
                    .map_err(|msg| (409, msg))?;
                dirty_cfg = true;
            }
            if let Some(obj) = payload.get("project_providers").and_then(|v| v.as_object()) {
                cfg.project_providers = sanitize_project_providers_with_cfg(obj, &app.root, &cfg);
                dirty_cfg = true;
            }
            if let Some(obj) = payload.get("project_collabs").and_then(|v| v.as_object()) {
                cfg.project_collabs = sanitize_project_collabs_with_cfg(obj, &app.root, &cfg);
                dirty_cfg = true;
            }
            if let Some(obj) = payload.get("project_actions").and_then(|v| v.as_object()) {
                cfg.project_actions = sanitize_project_actions(obj);
                dirty_cfg = true;
            }
            if let Some(obj) = payload.get("project_security").and_then(|v| v.as_object()) {
                cfg.project_security = sanitize_project_security(obj);
                dirty_cfg = true;
            }
            if let Some(obj) = payload.get("project_roots").and_then(|v| v.as_object()) {
                cfg.project_roots = sanitize_project_roots(obj);
                dirty_cfg = true;
            }
            if let Some(obj) = payload.get("project_rescue").and_then(|v| v.as_object()) {
                cfg.project_rescue = sanitize_project_rescue(obj, &app.root, &cfg);
                dirty_cfg = true;
            }
            if let Some(ta) = payload.get("trust_all").and_then(|v| v.as_bool()) {
                cfg.trust_all = ta;
                dirty_cfg = true;
            }
            if let Some(obj) = payload.get("model_projects").and_then(|v| v.as_object()) {
                cfg.model_projects = sanitize_model_projects(obj, &app.root, &cfg);
                dirty_cfg = true;
            }
            if let Some(arr) = payload.get("model_unlinked").and_then(|v| v.as_array()) {
                cfg.model_unlinked = sanitize_model_unlinked(arr);
                dirty_cfg = true;
            }
            if payload.get("auto_label").and_then(|v| v.as_bool()) == Some(true)
                && apply_auto_labels(&app.root, &mut cfg) > 0
            {
                dirty_cfg = true;
            }
            if dirty_cfg {
                cfg.save(&cfg_path).map_err(|e| (500, e.to_string()))?;
            }
            Ok(cfg)
        })();
        let cfg = match cfg_res {
            Ok(c) => c,
            Err((status, msg)) => return write_http_err(&mut stream, status, &msg).await,
        };
        return write_http_json(
            &mut stream,
            200,
            &json!({
                "ok": true,
                "hidden_projects": cfg.hidden_projects,
                "project_labels": cfg.project_labels,
                "project_names": cfg.project_names,
                "project_descriptions": cfg.project_descriptions,
                "project_bots": cfg.project_bots,
                "project_providers": cfg.project_providers,
                "project_collabs": cfg.project_collabs,
                "project_actions": cfg.project_actions,
                "project_security": cfg.project_security,
                "project_roots": cfg.project_roots,
                "project_rescue": cfg.project_rescue,
                "trust_all": cfg.trust_all,
                "model_projects": cfg.model_projects,
                "model_unlinked": cfg.model_unlinked,
                "bot_mode": cfg.bot_mode,
                "voice_enabled": cfg.voice_enabled
            }),
        )
        .await;
    }

    if method == "POST" && path == "/api/settings/mcp" {
        if let Some(srv) = payload.get("inspect").and_then(|v| v.as_str()) {
            match mcp::get_server_tools_schema(srv).await {
                Ok(tools) => return write_http_json(&mut stream, 200, &json!({ "tools": tools })).await,
                Err(e) => return write_http_err(&mut stream, 500, &e).await,
            }
        }
        if let Some(add_obj) = payload.get("add") {
            let name = add_obj.get("name").and_then(|v| v.as_str()).unwrap_or("").trim();
            let command = add_obj.get("command").and_then(|v| v.as_str()).unwrap_or("").trim();
            let args: Vec<String> = add_obj
                .get("args")
                .and_then(|v| v.as_array())
                .map(|a| a.iter().filter_map(|x| x.as_str().map(ToString::to_string)).collect())
                .unwrap_or_default();
            if name.is_empty() || command.is_empty() {
                return write_http_err(&mut stream, 400, "Missing server name or command").await;
            }
            let mcp_path = app.root.join("plugins/mcp/servers.json");
            let mut servers = mcp::load_servers_config();
            servers.insert(name.to_string(), McpServerConfig { command: command.into(), args, env: HashMap::new() });
            atomic_write(&mcp_path, &serde_json::to_string_pretty(&json!({ "servers": servers }))?)?;
            return write_http_json(&mut stream, 200, &json!({ "ok": true })).await;
        }
        return write_http_err(&mut stream, 400, "Unknown MCP request").await;
    }

    if method == "POST" && path == "/api/bot/call" {
        let target = payload.get("target").and_then(|v| v.as_str()).unwrap_or("").trim();
        let mode = match payload.get("mode").and_then(|v| v.as_str()).unwrap_or("last_turn") {
            "full" => "full",
            "none" => "none",
            _ => "last_turn",
        };
        let prompt = payload.get("prompt").and_then(|v| v.as_str()).unwrap_or("").trim();
        if prompt.is_empty() {
            return write_http_err(&mut stream, 400, "Empty prompt").await;
        }
        let rcfg = RailConfig::load(&app.root.join("plugins/railbot/config.json"));
        if !rcfg.bot_mode {
            return write_http_err(&mut stream, 403, "Bot mode is disabled").await;
        }
        let fallback = app.active_project.lock().await.clone();
        let active =
            match resolve_req_project(&app.root, &rcfg, payload.get("project").and_then(|v| v.as_str()), &fallback) {
                Ok(p) => p,
                Err((status, msg)) => return write_http_err(&mut stream, status, &msg).await,
            };
        if let Err((status, msg)) = validate_peer_target(&app.root, &active, target) {
            return write_http_err(&mut stream, status, &msg).await;
        }

        let (caller_ws, history, cancel_flag, start_gen) = {
            let mut lock = app.sessions.lock().await;
            let sess = lock.entry(active.clone()).or_insert_with(|| app.load_or_init_session(&active));
            sess.cancel_flag.store(false, Ordering::SeqCst);
            (sess.workspace.clone(), sess.llm_history.clone(), sess.cancel_flag.clone(), sess.generation)
        };

        return match run_peer_call(
            &app.root,
            &active,
            &caller_ws,
            target,
            mode,
            prompt,
            None,
            &history,
            cancel_flag.clone(),
        )
        .await
        {
            Ok(out) => {
                let item = UiTurnItem {
                    role: "peer_call".into(),
                    name: Some(target.into()),
                    brief: Some(prompt.into()),
                    ok: Some(true),
                    summary: Some({
                        let mode_lbl = match mode {
                            "none" => "prompt only",
                            "full" => "full",
                            _ => "last turn",
                        };
                        if out.trace.is_empty() {
                            format!("{mode_lbl} · {}", out.provider_tag)
                        } else {
                            format!("{mode_lbl} · {} · {} read(s)", out.provider_tag, out.trace.len())
                        }
                    }),
                    content: Some(out.synthesis.clone()),
                    elapsed_s: Some(out.elapsed_s),
                    raw: Some(if out.trace.is_empty() {
                        format!("Model: {}", out.model_info)
                    } else {
                        format!("Model: {}\n{}", out.model_info, out.trace.join("\n"))
                    }),
                    ..Default::default()
                };
                {
                    let mut lock = app.sessions.lock().await;
                    if let Some(sess) = lock.get_mut(&active) {
                        if sess.generation == start_gen {
                            sess.ui_history.push(item.clone());
                            let cap = peer_reply_cap(sess.ctx_override.unwrap_or_else(get_max_tokens));
                            let condensed = condense_for_caller(&out.synthesis, cap);
                            if sess.llm_history.last().is_some_and(|m| m.role == "user") {
                                sess.llm_history
                                    .push(ChatMessage::assistant(format!("[Peer @{target} ({mode})]:\n{condensed}")));
                            } else {
                                sess.llm_history
                                    .push(ChatMessage::user(format!("[Peer check -> @{target} ({mode})]: {prompt}")));
                                sess.llm_history
                                    .push(ChatMessage::assistant(format!("[Peer @{target}]:\n{condensed}")));
                            }
                            save_rail_session(sess);
                        }
                    }
                }
                write_http_json(&mut stream, 200, &json!({ "ok": true, "item": item })).await
            }
            Err(_) if cancel_flag.load(Ordering::SeqCst) => {
                write_http_json(&mut stream, 200, &json!({ "ok": false, "cancelled": true })).await
            }
            Err(e) => write_http_err(&mut stream, 500, &e).await,
        };
    }

    if method == "POST" && path == "/api/chat" {
        let raw_msg = payload.get("message").and_then(|v| v.as_str()).unwrap_or("").trim().to_string();
        let images: Vec<String> = payload
            .get("images")
            .and_then(|v| v.as_array())
            .map(|arr| {
                arr.iter()
                    .filter_map(|x| x.as_str())
                    .filter(|s| s.starts_with("data:image/"))
                    .take(4)
                    .map(ToString::to_string)
                    .collect()
            })
            .unwrap_or_default();
        if raw_msg.is_empty() && images.is_empty() {
            return write_http_err(&mut stream, 400, "Empty message").await;
        }
        let rcfg_req = RailConfig::load(&app.root.join("plugins/railbot/config.json"));
        let fallback = app.active_project.lock().await.clone();
        let active =
            match resolve_req_project(&app.root, &rcfg_req, payload.get("project").and_then(|v| v.as_str()), &fallback)
            {
                Ok(p) => p,
                Err((status, msg)) => return write_http_err(&mut stream, status, &msg).await,
            };
        let rescue_manual = payload
            .get("rescue_target")
            .and_then(|v| v.as_str())
            .and_then(parse_rescue_val)
            .map(|(t, _)| t)
            .filter(|t| t != &active && project_dir_in(&app.root, &rcfg_req, t).is_dir());

        let head = "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream; charset=utf-8\r\nCache-Control: no-cache\r\nConnection: close\r\n\r\n";
        stream.write_all(head.as_bytes()).await?;

        let (tx, mut rx) = mpsc::unbounded_channel::<String>();
        let emit = move |ev: &str, data: Value| -> String { format!("event: {ev}\ndata: {data}\n\n") };
        let req_cancel = {
            let mut lock = app.sessions.lock().await;
            let sess = lock.entry(active.clone()).or_insert_with(|| app.load_or_init_session(&active));
            sess.cancel_flag.store(false, Ordering::SeqCst);
            sess.cancel_flag.clone()
        };

        let app_clone = Arc::clone(&app);
        let rcfg_chat = rcfg_req.clone();
        tokio::spawn(async move {
            let (
                workspace,
                profile_name,
                is_agent,
                adapters,
                delegate,
                tier,
                mcp_servers,
                mcp_tools,
                ctx_override,
                reasoning,
                mut history,
                prior_ui,
                cancel_flag,
                start_gen,
            ) = {
                let mut lock = app_clone.sessions.lock().await;
                let sess = lock.entry(active.clone()).or_insert_with(|| app_clone.load_or_init_session(&active));
                (
                    sess.workspace.clone(),
                    sess.profile_name.clone(),
                    sess.is_agent,
                    sess.adapters,
                    sess.delegate,
                    sess.tier.clone(),
                    sess.mcp_servers.clone(),
                    sess.mcp_tools.clone(),
                    sess.ctx_override,
                    sess.reasoning.clone(),
                    sess.llm_history.clone(),
                    sess.ui_history.clone(),
                    sess.cancel_flag.clone(),
                    sess.generation,
                )
            };

            let goal_cmd = state::parse_goal_cmd(&raw_msg);
            if let Some(ref gcmd) = goal_cmd {
                let immediate_reply: Option<String> = match gcmd {
                    state::GoalCmd::Status => Some(match state::load_goal_state(&workspace) {
                        Some(g) => state::format_goal_status(&g),
                        None => {
                            "No active goal. Start one with `/goal start <objective>` (optionally `| verify: <cmd>`)."
                                .to_string()
                        }
                    }),
                    state::GoalCmd::Stop => Some(match state::load_goal_state(&workspace) {
                        Some(mut g) => {
                            g.paused = true;
                            match state::save_goal_state(&workspace, &g) {
                                Ok(()) => format!("Goal paused.\n\n{}", state::format_goal_status(&g)),
                                Err(e) => format!("Failed to save paused goal: {e}"),
                            }
                        }
                        None => "No saved goal to pause.".to_string(),
                    }),
                    state::GoalCmd::Clear => Some(match state::clear_goal_state(&workspace) {
                        Ok(()) => "Cleared saved goal (`.rs/goal.json`).".to_string(),
                        Err(e) => format!("Failed to clear goal: {e}"),
                    }),
                    state::GoalCmd::Resume => match state::load_goal_state(&workspace) {
                        None => Some(
                            "No saved goal found in `.rs/goal.json`. Start one with `/goal start <objective>`."
                                .to_string(),
                        ),
                        Some(g) if g.completed => {
                            Some(format!("Goal already completed.\n\n{}", state::format_goal_status(&g)))
                        }
                        Some(_) => None,
                    },
                    state::GoalCmd::Start { .. } => None,
                };
                if let Some(msg) = immediate_reply {
                    {
                        let mut lock = app_clone.sessions.lock().await;
                        if let Some(sess) = lock.get_mut(&active) {
                            if sess.generation == start_gen {
                                sess.ui_history.push(UiTurnItem {
                                    role: "user".into(),
                                    content: Some(raw_msg.clone()),
                                    ..Default::default()
                                });
                                sess.ui_history.push(UiTurnItem {
                                    role: "assistant".into(),
                                    content: Some(msg.clone()),
                                    ..Default::default()
                                });
                                save_rail_session(sess);
                            }
                        }
                    }
                    let _ = tx.send(emit("chunk", json!({ "text": msg })));
                    let _ = tx.send(emit("done", json!({})));
                    return;
                }
                if !is_agent {
                    let _ = tx.send(emit("error", json!({ "message": "Goal loop requires an agent profile." })));
                    let _ = tx.send(emit("done", json!({})));
                    return;
                }
            }
            let is_goal_run = matches!(goal_cmd, Some(state::GoalCmd::Start { .. }) | Some(state::GoalCmd::Resume));
            let raw_msg_owned = raw_msg.clone();
            let is_task = raw_msg == "/task" || raw_msg.starts_with("/task ");
            let sub_prompt = if is_agent { strip_sub_prefix(&raw_msg) } else { None };
            let is_sub = sub_prompt.is_some();
            let effective_prompt = if is_goal_run {
                String::new()
            } else if is_task {
                let arg = raw_msg.strip_prefix("/task").unwrap_or("").trim();
                if !arg.is_empty() {
                    arg.to_string()
                } else if let Some(spec) = tools::read_task_spec(&workspace) {
                    spec
                } else {
                    let _ = tx.send(emit("error", json!({ "message": "No goal given and no TASK.md found." })));
                    let _ = tx.send(emit("done", json!({})));
                    return;
                }
            } else if let Some(goal) = sub_prompt {
                goal.to_string()
            } else {
                raw_msg.clone()
            };

            let global_prov = ProviderConfig::load().await;
            let provider = match resolve_active_project_provider(
                &app_clone.root,
                &rcfg_chat,
                &active,
                &profile_name,
                ctx_override,
                global_prov,
                true,
            )
            .await
            {
                Ok(p) => p,
                Err(msg) => {
                    let _ = tx.send(emit("error", json!({ "message": msg })));
                    let _ = tx.send(emit("done", json!({})));
                    return;
                }
            };

            let mut new_ui_items = Vec::new();
            let mut turn_fallback: Option<String> = None;
            let mut rescued_once = false;
            if let Some(ref r_target) = rescue_manual {
                let r_ctx = build_rescue_context(&prior_ui);
                match run_peer_call(
                    &app_clone.root,
                    &active,
                    &workspace,
                    r_target,
                    "last_turn",
                    "Rescue: the local agent stalled. Diagnose why and give 1 concrete fix.",
                    Some(&r_ctx),
                    &history,
                    cancel_flag.clone(),
                )
                .await
                {
                    Ok(out) => {
                        let sum = if out.trace.is_empty() {
                            format!("rescue · {}", out.provider_tag)
                        } else {
                            format!("rescue · {} · {} read(s)", out.provider_tag, out.trace.len())
                        };
                        let raw_tr = Some(if out.trace.is_empty() {
                            format!("Model: {}", out.model_info)
                        } else {
                            format!("Model: {}\n{}", out.model_info, out.trace.join("\n"))
                        });
                        let item = UiTurnItem {
                            role: "peer_call".into(),
                            name: Some(r_target.clone()),
                            brief: Some("Manual Rescue".into()),
                            ok: Some(true),
                            summary: Some(sum),
                            content: Some(out.synthesis.clone()),
                            elapsed_s: Some(out.elapsed_s),
                            raw: raw_tr,
                            ..Default::default()
                        };
                        let _ = tx.send(emit("peer_call", serde_json::to_value(&item).unwrap_or(json!({}))));
                        new_ui_items.push(item);
                        history.push(ChatMessage::user(format!(
                            "[Rescue from @{r_target}]:\n{}\n\nApply this exact fix now.",
                            condense_for_caller(
                                &out.synthesis,
                                peer_reply_cap(ctx_override.unwrap_or_else(get_max_tokens))
                            )
                        )));
                        rescued_once = true;
                    }
                    Err(e) => {
                        let _ = tx.send(emit(
                            "error",
                            json!({ "message": format!("Rescue failed: {e}"), "rolled_back": false }),
                        ));
                        let _ = tx.send(emit("done", json!({})));
                        return;
                    }
                }
            } else {
                {
                    let mut lock = app_clone.sessions.lock().await;
                    if let Some(sess) = lock.get_mut(&active) {
                        if sess.generation == start_gen {
                            sess.ui_history.push(UiTurnItem {
                                role: "user".into(),
                                images: if images.is_empty() { None } else { Some(images.clone()) },
                                content: if raw_msg.is_empty() { None } else { Some(raw_msg) },
                                ..Default::default()
                            });
                        }
                    }
                }
                if !is_goal_run {
                    history.push(build_user_chat_message(&effective_prompt, &images));
                }
            }
            let client = LlmClient::new(provider);
            let rail_cfg_chat = RailConfig::load(&app_clone.root.join("plugins/railbot/config.json"));
            let extra_roots = resolve_project_extra_roots(&rail_cfg_chat, &active);
            let boundary = SecurityBoundary::new_headless(&workspace).with_extra_roots(extra_roots);
            let bot_mode = rail_cfg_chat.bot_mode;
            let rescue_cfg =
                rail_cfg_chat.project_rescue.get(&active).and_then(|s| parse_rescue_val(s)).filter(|(t, mode)| {
                    *mode != RescueMode::Button
                        && t != &active
                        && project_dir_in(&app_clone.root, &rail_cfg_chat, t).is_dir()
                });
            let auto_rescue_target =
                rescue_cfg.as_ref().filter(|(_, m)| *m == RescueMode::Auto).map(|(t, _)| t.clone());
            let guide_target = rescue_cfg.as_ref().filter(|(_, m)| *m == RescueMode::Guide).map(|(t, _)| t.clone());
            let judge_target = rescue_cfg.as_ref().filter(|(_, m)| *m == RescueMode::Judge).map(|(t, _)| t.clone());
            let mut judged_once = false;
            let (allow_edits, allow_cmds) = resolve_sec_flags(&rail_cfg_chat, &active);
            let (collabs, collab_mode) = if is_agent && bot_mode {
                resolve_collaborators(&app_clone.root, &active, &profile_name)
            } else {
                (Vec::new(), "last_turn".to_string())
            };
            let active_tools = if is_agent {
                let enable_delegate = delegate || is_sub;
                let mut base = tools::get_tools_schema_with_mcp(&tier, enable_delegate, &mcp_servers, &mcp_tools).await;
                if !collabs.is_empty() {
                    if let Value::Array(ref mut arr) = base {
                        arr.push(call_bot_schema(&collabs));
                    }
                }
                Some(base)
            } else {
                None
            };
            let max_rounds = if is_agent {
                get_max_rounds()
            } else if judge_target.is_some() {
                2
            } else {
                1
            };

            let mut last_stats = None;
            let mut round0_failed = false;
            let mut exited_early: bool;
            let mut seen_calls: HashSet<(String, String)> = HashSet::new();

            let sys_prompt =
                history.first().cloned().unwrap_or_else(|| ChatMessage::system("You are a helpful coding assistant."));
            let (mut goal_state, mut in_plan_phase, goal_obj, goal_verify) = match &goal_cmd {
                Some(state::GoalCmd::Start { objective, verify_cmd }) => {
                    history = vec![
                        sys_prompt.clone(),
                        ChatMessage::user(state::build_goal_plan_prompt(objective, verify_cmd.as_deref())),
                    ];
                    (None, true, objective.clone(), verify_cmd.clone())
                }
                Some(state::GoalCmd::Resume) => {
                    let mut g = match state::load_goal_state(&workspace) {
                        Some(g) => g,
                        None => {
                            let _ = tx.send(emit("error", json!({ "message": "No saved goal found." })));
                            let _ = tx.send(emit("done", json!({})));
                            return;
                        }
                    };
                    for m in &mut g.milestones {
                        if m.status == state::MilestoneStatus::Failed {
                            m.status = state::MilestoneStatus::Pending;
                            m.attempts = 0;
                        }
                    }
                    g.paused = false;
                    if let Err(e) = state::save_goal_state(&workspace, &g) {
                        let _ = tx.send(emit("chunk", json!({ "text": format!("[Goal save warning: {e}]\n") })));
                    }
                    let total_m = g.milestones.len();
                    if let Some(ms) = g.milestones.iter().find(|m| m.status == state::MilestoneStatus::Pending) {
                        let banner = format!("**[Goal] Resuming Milestone {}/{}: {}**\n", ms.id, total_m, ms.title);
                        let _ = tx.send(emit("chunk", json!({ "text": &banner })));
                        new_ui_items.push(UiTurnItem {
                            role: "assistant".into(),
                            content: Some(banner),
                            ..Default::default()
                        });
                        history = vec![sys_prompt.clone(), ChatMessage::user(state::build_milestone_prompt(&g, ms))];
                    }
                    let obj = g.objective.clone();
                    let vcmd = g.verify_cmd.clone();
                    (Some(g), false, obj, vcmd)
                }
                _ => (None, false, String::new(), None),
            };
            let mut goal_iters: usize = 0;
            const MAX_GOAL_ITERS: usize = 12;

            if rescue_manual.is_none() && !in_plan_phase && !cancel_flag.load(Ordering::SeqCst) {
                if let Some(ref g_target) = guide_target {
                    match run_peer_call(
                        &app_clone.root,
                        &active,
                        &workspace,
                        g_target,
                        "last_turn",
                        "Guide: briefly outline the cleanest approach and key edge cases before the local agent starts.",
                        None,
                        &history,
                        cancel_flag.clone(),
                    )
                    .await
                    {
                        Ok(out) => {
                            let item = peer_call_ui_item(g_target, "Guide before start", "guide", Ok(&out));
                            let _ = tx.send(emit("peer_call", serde_json::to_value(&item).unwrap_or(json!({}))));
                            new_ui_items.push(item);
                            history.push(ChatMessage::user(format!(
                                "[Guide from @{g_target}]:\n{}\n\nUse this guidance as you execute.",
                                condense_for_caller(&out.synthesis, peer_reply_cap(ctx_override.unwrap_or_else(get_max_tokens)))
                            )));
                        }
                        Err(e) => {
                            let item = peer_call_ui_item(g_target, "Guide before start", "guide", Err(&e));
                            let _ = tx.send(emit("peer_call", serde_json::to_value(&item).unwrap_or(json!({}))));
                            new_ui_items.push(item);
                        }
                    }
                }
            }

            'goal: loop {
                let phase_tools =
                    if in_plan_phase { goal_read_only_tools(active_tools.as_ref()) } else { active_tools.clone() };
                let phase_is_task = is_task || (is_goal_run && !in_plan_phase);
                let phase_max_rounds = if in_plan_phase { max_rounds.clamp(2, 5) } else { max_rounds };
                exited_early = false;
                seen_calls.clear();
                let mut stalled_rounds: u8 = 0;
                let mut last_reply = String::new();
                let mut denied_in_round = false;

                'rounds: for round in 0..phase_max_rounds {
                    let mut round_progress = false;
                    if cancel_flag.load(Ordering::SeqCst) {
                        if new_ui_items.is_empty() {
                            round0_failed = true;
                        }
                        exited_early = true;
                        break;
                    }
                    let tx_chunk = tx.clone();
                    let llm_t0 = Instant::now();
                    let think_ms = Arc::new(AtomicU64::new(0));
                    let think_ms_c = Arc::clone(&think_ms);
                    let res = client
                        .stream_chat_raw_with_reasoning(
                            &history,
                            phase_tools.clone(),
                            Some(cancel_flag.clone()),
                            Some(reasoning.clone()),
                            move |slice, is_t| {
                                if is_t {
                                    think_ms_c.store(llm_t0.elapsed().as_millis() as u64, Ordering::Relaxed);
                                }
                                let ev = if is_t { "thinking" } else { "chunk" };
                                let _ = tx_chunk.send(format!("event: {ev}\ndata: {}\n\n", json!({ "text": slice })));
                            },
                        )
                        .await;
                    let llm_elapsed = llm_t0.elapsed().as_secs_f64().max(0.01);

                    let (reply, opt_reasoning, tool_calls, stats) = match res {
                        Ok(v) => v,
                        Err(e) => {
                            let rolled_back = new_ui_items.is_empty();
                            if rolled_back {
                                round0_failed = true;
                            }
                            if !cancel_flag.load(Ordering::SeqCst) {
                                let _ = tx.send(emit(
                                    "error",
                                    json!({ "message": e.to_string(), "rolled_back": rolled_back }),
                                ));
                            }
                            exited_early = true;
                            break;
                        }
                    };
                    last_reply = reply.clone();
                    let round_fallback = client.last_fallback_model();
                    turn_fallback = round_fallback.clone();
                    let prompt_tokens = if stats.prompt_tokens > 0 {
                        stats.prompt_tokens
                    } else {
                        history.iter().map(|m| m.content_as_str().chars().count()).sum::<usize>() / 4
                    };
                    let (completion_tokens, reasoning_tokens, tps) = compute_turn_metrics(
                        prompt_tokens,
                        stats.completion_tokens,
                        stats.reasoning_tokens,
                        stats.total_tokens,
                        stats.predicted_tps,
                        stats.decode_secs,
                        &reply,
                        opt_reasoning.as_deref(),
                        llm_elapsed,
                    );
                    last_stats = Some(TurnStats {
                        prompt_tokens,
                        completion_tokens,
                        reasoning_tokens,
                        cached_tokens: stats.cached_tokens,
                        elapsed_s: llm_elapsed,
                        tps,
                    });
                    if let Some(ref st) = last_stats {
                        let _ = tx.send(emit("stats", json!(st)));
                    }

                    if !reply.is_empty() || opt_reasoning.is_some() {
                        let ms = think_ms.load(Ordering::Relaxed);
                        let think_s = opt_reasoning.as_ref().map(|_| {
                            if ms > 0 {
                                (ms as f64 / 1000.0).max(0.1)
                            } else {
                                llm_elapsed
                            }
                        });
                        new_ui_items.push(UiTurnItem {
                            role: "assistant".into(),
                            content: if reply.is_empty() { None } else { Some(reply.clone()) },
                            reasoning: opt_reasoning.clone(),
                            elapsed_s: think_s,
                            served_model: round_fallback,
                            ..Default::default()
                        });
                    }

                    let Some(calls) = tool_calls.filter(|c| !c.is_empty() && is_agent) else {
                        if cancel_flag.load(Ordering::SeqCst) && reply.is_empty() && opt_reasoning.is_none() {
                            if new_ui_items.is_empty() {
                                round0_failed = true;
                            }
                            exited_early = true;
                            break;
                        }
                        history.push(ChatMessage::assistant_with_reasoning(reply.clone(), opt_reasoning));
                        if cancel_flag.load(Ordering::SeqCst) {
                            exited_early = true;
                            break;
                        }
                        if phase_is_task && !tools::is_task_complete(&reply) {
                            stalled_rounds = stalled_rounds.saturating_add(1);
                            if stalled_rounds >= 3 {
                                exited_early = true;
                                break;
                            }
                            let nudge = if stats.hit_length_limit {
                                "Response hit token limit before emitting a tool call. Be concise and emit the tool call now."
                            } else {
                                "Continue with the next action."
                            };
                            history.push(ChatMessage::user(nudge));
                            let _ = state::auto_compact_if_needed(
                                &workspace,
                                &mut history,
                                prompt_tokens + completion_tokens,
                                ctx_override.unwrap_or_else(get_max_tokens),
                            );
                            continue;
                        }
                        if rescue_manual.is_none()
                            && !in_plan_phase
                            && !judged_once
                            && round + 1 < phase_max_rounds
                            && !reply.trim().is_empty()
                            && !cancel_flag.load(Ordering::SeqCst)
                        {
                            if let Some(ref j_target) = judge_target {
                                judged_once = true;
                                let j_ctx = build_rescue_context(&new_ui_items);
                                match run_peer_call(
                                    &app_clone.root,
                                    &active,
                                    &workspace,
                                    j_target,
                                    "last_turn",
                                    "Judge: review the latest answer and workspace changes for bugs, missing edge cases, or unverified claims. If solid, reply starting with 'LGTM'. Otherwise give 1 concise fix.",
                                    Some(&j_ctx),
                                    &history,
                                    cancel_flag.clone(),
                                )
                                .await
                                {
                                    Ok(out) => {
                                        let item = peer_call_ui_item(j_target, "Judge review", "judge", Ok(&out));
                                        let _ = tx.send(emit("peer_call", serde_json::to_value(&item).unwrap_or(json!({}))));
                                        new_ui_items.push(item);
                                        let approved = out
                                            .synthesis
                                            .trim_start_matches(|c: char| !c.is_ascii_alphanumeric())
                                            .to_ascii_uppercase()
                                            .starts_with("LGTM");
                                        if !approved {
                                            history.push(ChatMessage::user(format!(
                                                "[Judge from @{j_target}]:\n{}\n\nFix these exact issues and give the verified final answer.",
                                                condense_for_caller(&out.synthesis, peer_reply_cap(ctx_override.unwrap_or_else(get_max_tokens)))
                                            )));
                                            stalled_rounds = 0;
                                            seen_calls.clear();
                                            continue 'rounds;
                                        }
                                    }
                                    Err(e) => {
                                        let item = peer_call_ui_item(j_target, "Judge review", "judge", Err(&e));
                                        let _ = tx.send(emit("peer_call", serde_json::to_value(&item).unwrap_or(json!({}))));
                                        new_ui_items.push(item);
                                    }
                                }
                            }
                        }
                        exited_early = true;
                        break;
                    };

                    let mut assistant_msg = ChatMessage::assistant_with_reasoning(reply, opt_reasoning);
                    assistant_msg.tool_calls = Some(Value::Array(calls.clone()));
                    history.push(assistant_msg);

                    let mut idx = 0;
                    while idx < calls.len() {
                        if cancel_flag.load(Ordering::SeqCst) {
                            for rem in &calls[idx..] {
                                history.push(ChatMessage::tool_response(
                                    rem["id"].as_str().unwrap_or("call_0").into(),
                                    "[Cancelled]".into(),
                                ));
                            }
                            exited_early = true;
                            break 'rounds;
                        }

                        let fn_name = calls[idx]["function"]["name"].as_str().unwrap_or("tool");
                        if tools::is_read_only_tool(fn_name) {
                            let mut batch_end = idx + 1;
                            while batch_end < calls.len()
                                && tools::is_read_only_tool(
                                    calls[batch_end]["function"]["name"].as_str().unwrap_or("tool"),
                                )
                            {
                                batch_end += 1;
                            }
                            let mut futs = Vec::new();
                            for c in &calls[idx..batch_end] {
                                let c_id = c["id"].as_str().unwrap_or("call_0").to_string();
                                let c_name = c["function"]["name"].as_str().unwrap_or("tool").to_string();
                                let raw_a = c["function"]["arguments"].as_str().unwrap_or("{}");
                                let args =
                                    if adapters { adapter::repair_tool_args(&c_name, raw_a) } else { raw_a.into() };
                                let parsed_ro = serde_json::from_str::<Value>(&args).unwrap_or_else(|_| json!({}));
                                let brief = parsed_ro
                                    .get("pattern")
                                    .or_else(|| parsed_ro.get("path"))
                                    .and_then(|x| x.as_str())
                                    .map(ToString::to_string)
                                    .unwrap_or_default();
                                let ws = workspace.clone();
                                let bnd = boundary.child(&ws);
                                let env_blocked = tools::is_env_tool_blocked(&c_name, &parsed_ro, &bnd);
                                let is_dup = !seen_calls.insert((c_name.clone(), args.trim().to_string()));
                                futs.push(async move {
                                    let t0 = Instant::now();
                                    let out = if env_blocked {
                                        Err(".env is always zero-trust".into())
                                    } else if is_dup {
                                        Err("Duplicate call skipped (no workspace changes since last run)".into())
                                    } else {
                                        tools::execute_tool_with_auth(&c_name, &args, &ws, &bnd, false).await
                                    };
                                    (c_id, c_name, brief, out, t0.elapsed().as_secs_f64())
                                });
                            }
                            for (c_id, c_name, brief, res, elapsed) in futures_util::future::join_all(futs).await {
                                let (ok, summary, raw_txt, resp_txt) = match res {
                                    Ok(o) => {
                                        round_progress = true;
                                        (true, format!("{} line(s)", o.lines().count()), Some(o.clone()), o)
                                    }
                                    Err(e) => (false, e.clone(), None, format!("[tool error] {e}")),
                                };
                                let item = UiTurnItem {
                                    role: "tool_card".into(),
                                    name: Some(c_name),
                                    brief: Some(brief),
                                    ok: Some(ok),
                                    summary: Some(summary),
                                    elapsed_s: Some(elapsed),
                                    raw: raw_txt,
                                    ..Default::default()
                                };
                                let _ = tx.send(emit("tool_result", serde_json::to_value(&item).unwrap_or(json!({}))));
                                new_ui_items.push(item);
                                history.push(ChatMessage::tool_response(c_id, resp_txt));
                            }
                            idx = batch_end;
                            continue;
                        }

                        let call = &calls[idx];
                        let call_id = call["id"].as_str().unwrap_or("call_0").to_string();
                        let raw_args = call["function"]["arguments"].as_str().unwrap_or("{}");
                        if fn_name == "call_bot" {
                            let mut batch_end = idx + 1;
                            while batch_end < calls.len()
                                && calls[batch_end]["function"]["name"].as_str().unwrap_or("tool") == "call_bot"
                            {
                                batch_end += 1;
                            }
                            let hist_ref = &history;
                            let root_ref = &app_clone.root;
                            let active_ref = &active;
                            let ws_ref = &workspace;
                            let mode_ref = &collab_mode;
                            let collabs_ref = &collabs;
                            let mut futs = Vec::with_capacity(batch_end - idx);
                            for c in &calls[idx..batch_end] {
                                let c_id = c["id"].as_str().unwrap_or("call_0").to_string();
                                let raw_a = c["function"]["arguments"].as_str().unwrap_or("{}");
                                let clean_args = strip_json_fence(raw_a);
                                let parsed: Value = serde_json::from_str(&clean_args).unwrap_or_else(|_| json!({}));
                                let target = parsed
                                    .get("target")
                                    .and_then(|v| v.as_str())
                                    .unwrap_or("")
                                    .trim()
                                    .to_ascii_lowercase();
                                let task = parsed.get("task").and_then(|v| v.as_str()).unwrap_or("").trim().to_string();
                                let extra_owned: Option<String> = parsed
                                    .get("context")
                                    .and_then(|v| v.as_str())
                                    .map(str::trim)
                                    .filter(|s| !s.is_empty())
                                    .map(ToString::to_string);
                                let cancel = cancel_flag.clone();
                                futs.push(async move {
                                    let res = if target.is_empty() || task.is_empty() {
                                        let e = "Missing required 'target' or 'task' argument".to_string();
                                        (false, e.clone(), e.clone(), 0.0, None, format!("[tool error] {e}"))
                                    } else if !collabs_ref.contains(&target) {
                                        let e = format!(
                                            "Target '{target}' is not in collaborators ({})",
                                            collabs_ref.join(", ")
                                        );
                                        (false, e.clone(), e.clone(), 0.0, None, format!("[tool error] {e}"))
                                    } else {
                                        match run_peer_call(
                                            root_ref,
                                            active_ref,
                                            ws_ref,
                                            &target,
                                            mode_ref,
                                            &task,
                                            extra_owned.as_deref(),
                                            hist_ref,
                                            cancel,
                                        )
                                        .await
                                        {
                                            Ok(out) => {
                                                let sum = if out.trace.is_empty() {
                                                    format!("auto · {}", out.provider_tag)
                                                } else {
                                                    format!("auto · {} · {} read(s)", out.provider_tag, out.trace.len())
                                                };
                                                let raw_tr = Some(if out.trace.is_empty() {
                                                    format!("Model: {}", out.model_info)
                                                } else {
                                                    format!("Model: {}\n{}", out.model_info, out.trace.join("\n"))
                                                });
                                                let resp = out.synthesis.clone();
                                                (true, sum, out.synthesis, out.elapsed_s, raw_tr, resp)
                                            }
                                            Err(e) => (
                                                false,
                                                "peer call failed".into(),
                                                e.clone(),
                                                0.0,
                                                None,
                                                format!("[tool error] {e}"),
                                            ),
                                        }
                                    };
                                    (c_id, target, task, res)
                                });
                            }
                            for (c_id, target, task, (ok, summary, synthesis, elapsed_s, raw_trace, tool_resp)) in
                                futures_util::future::join_all(futs).await
                            {
                                if ok {
                                    round_progress = true;
                                }
                                let item = UiTurnItem {
                                    role: "peer_call".into(),
                                    name: Some(if target.is_empty() { "peer".into() } else { target }),
                                    brief: Some(task),
                                    ok: Some(ok),
                                    summary: Some(summary),
                                    content: Some(synthesis),
                                    elapsed_s: Some(elapsed_s),
                                    raw: raw_trace,
                                    ..Default::default()
                                };
                                let _ = tx.send(emit("peer_call", serde_json::to_value(&item).unwrap_or(json!({}))));
                                new_ui_items.push(item);
                                history.push(ChatMessage::tool_response(c_id, tool_resp));
                            }
                            idx = batch_end;
                            continue;
                        }
                        let final_args =
                            if adapters { adapter::repair_tool_args(fn_name, raw_args) } else { raw_args.into() };
                        let parsed_args: Value = serde_json::from_str(&final_args).unwrap_or_else(|_| json!({}));
                        let brief = parsed_args
                            .get("path")
                            .or_else(|| parsed_args.get("command"))
                            .or_else(|| parsed_args.get("goal"))
                            .and_then(|v| v.as_str())
                            .unwrap_or("")
                            .to_string();

                        if !seen_calls.insert((fn_name.to_string(), final_args.trim().to_string())) {
                            let msg = "Duplicate call skipped (no workspace changes since last run)".to_string();
                            let item = UiTurnItem {
                                role: "tool_card".into(),
                                name: Some(fn_name.into()),
                                brief: Some(brief),
                                ok: Some(false),
                                summary: Some(msg.clone()),
                                elapsed_s: Some(0.0),
                                ..Default::default()
                            };
                            let _ = tx.send(emit("tool_result", serde_json::to_value(&item).unwrap_or(json!({}))));
                            new_ui_items.push(item);
                            history.push(ChatMessage::tool_response(call_id, format!("[tool error] {msg}")));
                            idx += 1;
                            continue;
                        }

                        if tools::is_env_tool_blocked(fn_name, &parsed_args, &boundary) {
                            let msg = "Blocked: .env is always zero-trust".to_string();
                            let item = UiTurnItem {
                                role: "tool_card".into(),
                                name: Some(fn_name.into()),
                                brief: Some(brief),
                                ok: Some(false),
                                summary: Some(msg.clone()),
                                elapsed_s: Some(0.0),
                                ..Default::default()
                            };
                            let _ = tx.send(emit("tool_result", serde_json::to_value(&item).unwrap_or(json!({}))));
                            new_ui_items.push(item);
                            history.push(ChatMessage::tool_response(call_id, format!("[denied] {msg}")));
                            idx += 1;
                            continue;
                        }

                        let mut preauthorized = false;
                        let gate_info: Option<(&str, String, bool)> = if fn_name == "run_command" {
                            let cmd_str = parsed_args.get("command").and_then(|v| v.as_str()).unwrap_or("");
                            if let Some(reason) = boundary.check_command(cmd_str) {
                                Some((reason, cmd_str.to_string(), true))
                            } else if !allow_cmds {
                                Some(("Zero Trust: run command", cmd_str.to_string(), false))
                            } else {
                                None
                            }
                        } else if fn_name == "delegate_task" && !allow_cmds {
                            Some(("Zero Trust: delegate sub-agent", brief.clone(), false))
                        } else if !allow_edits && matches!(fn_name, "edit_file" | "write_file") {
                            let title =
                                if fn_name == "edit_file" { "Zero Trust: edit file" } else { "Zero Trust: write file" };
                            Some((title, brief.clone(), false))
                        } else if fn_name.starts_with("mcp_") && !allow_cmds {
                            let detail = if brief.is_empty() { dsp_truncate(&final_args, 160) } else { brief.clone() };
                            Some(("Zero Trust: MCP tool", detail, false))
                        } else {
                            None
                        };

                        if let Some((reason, detail, set_preauth)) = gate_info {
                            let req_id = app_clone.next_perm_id.fetch_add(1, Ordering::SeqCst);
                            let (ptx, prx) = oneshot::channel();
                            app_clone.pending_perms.lock().await.insert(req_id, ptx);
                            let _ = tx.send(emit(
                                "permission",
                                json!({ "req_id": req_id, "tool": fn_name, "title": reason, "detail": detail }),
                            ));
                            let approved = tokio::select! {
                                _ = async {
                                    while !cancel_flag.load(Ordering::Relaxed) {
                                        tokio::time::sleep(std::time::Duration::from_millis(80)).await;
                                    }
                                } => false,
                                r = prx => r.unwrap_or(false),
                            };
                            app_clone.pending_perms.lock().await.remove(&req_id);
                            if !approved {
                                let msg = format!("Denied by user ({reason})");
                                let item = UiTurnItem {
                                    role: "tool_card".into(),
                                    name: Some(fn_name.into()),
                                    brief: Some(brief),
                                    ok: Some(false),
                                    summary: Some(msg.clone()),
                                    elapsed_s: Some(0.0),
                                    ..Default::default()
                                };
                                let _ = tx.send(emit("tool_result", serde_json::to_value(&item).unwrap_or(json!({}))));
                                new_ui_items.push(item);
                                finish_denied_batch(&mut history, &calls, idx, &msg);
                                denied_in_round = true;
                                exited_early = true;
                                break 'rounds;
                            }
                            if set_preauth {
                                preauthorized = true;
                            }
                        }

                        let pre_txt = if (fn_name == "edit_file" || fn_name == "write_file") && !brief.is_empty() {
                            let p = boundary.resolve_path(&brief);
                            if !boundary.is_outside(&p) {
                                fs::read_to_string(&p).ok()
                            } else {
                                None
                            }
                        } else {
                            None
                        };

                        let t0 = Instant::now();
                        let res =
                            tools::execute_tool_with_auth(fn_name, &final_args, &workspace, &boundary, preauthorized)
                                .await;
                        let elapsed = t0.elapsed().as_secs_f64();

                        let (ok, summary, diff, raw_txt, resp_txt) = match res {
                            Ok(o) => {
                                round_progress = true;
                                if matches!(fn_name, "edit_file" | "write_file" | "delegate_task") {
                                    seen_calls.clear();
                                }
                                if fn_name == "edit_file" || fn_name == "write_file" {
                                    let p = boundary.resolve_path(&brief);
                                    let new_txt =
                                        if !boundary.is_outside(&p) { fs::read_to_string(&p).ok() } else { None };
                                    if let Some(nt) = new_txt {
                                        let d = compute_diff(pre_txt.as_deref().unwrap_or(""), &nt);
                                        (true, format!("Updated {} (+{} -{})", brief, d.adds, d.rems), Some(d), None, o)
                                    } else {
                                        (true, format!("Updated {brief}"), None, None, o)
                                    }
                                } else {
                                    let first = o.lines().next().unwrap_or("(no output)").trim().to_string();
                                    (true, first, None, Some(o.clone()), o)
                                }
                            }
                            Err(e) => (false, e.clone(), None, None, format!("[tool error] {e}")),
                        };

                        let item = UiTurnItem {
                            role: "tool_card".into(),
                            name: Some(fn_name.into()),
                            brief: Some(brief),
                            ok: Some(ok),
                            summary: Some(summary),
                            elapsed_s: Some(elapsed),
                            diff,
                            raw: raw_txt,
                            ..Default::default()
                        };
                        let _ = tx.send(emit("tool_result", serde_json::to_value(&item).unwrap_or(json!({}))));
                        new_ui_items.push(item);
                        history.push(ChatMessage::tool_response(call_id, resp_txt));
                        idx += 1;
                    }
                    stalled_rounds = next_stall_count(stalled_rounds, round_progress);
                    if stalled_rounds >= 2 {
                        if !rescued_once && round + 1 < max_rounds {
                            if let Some(ref r_target) = auto_rescue_target {
                                rescued_once = true;
                                let r_ctx = build_rescue_context(&new_ui_items);
                                match run_peer_call(
                                    &app_clone.root,
                                    &active,
                                    &workspace,
                                    r_target,
                                    "last_turn",
                                    "Auto-Rescue: the local agent stalled. Diagnose why and give 1 concrete fix.",
                                    Some(&r_ctx),
                                    &history,
                                    cancel_flag.clone(),
                                )
                                .await
                                {
                                    Ok(out) => {
                                        let sum = if out.trace.is_empty() {
                                            format!("auto-rescue · {}", out.provider_tag)
                                        } else {
                                            format!("auto-rescue · {} · {} read(s)", out.provider_tag, out.trace.len())
                                        };
                                        let raw_tr = Some(if out.trace.is_empty() {
                                            format!("Model: {}", out.model_info)
                                        } else {
                                            format!("Model: {}\n{}", out.model_info, out.trace.join("\n"))
                                        });
                                        let item = UiTurnItem {
                                            role: "peer_call".into(),
                                            name: Some(r_target.clone()),
                                            brief: Some("Auto-Rescue on stall".into()),
                                            ok: Some(true),
                                            summary: Some(sum),
                                            content: Some(out.synthesis.clone()),
                                            elapsed_s: Some(out.elapsed_s),
                                            raw: raw_tr,
                                            ..Default::default()
                                        };
                                        let _ = tx
                                            .send(emit("peer_call", serde_json::to_value(&item).unwrap_or(json!({}))));
                                        new_ui_items.push(item);
                                        history.push(ChatMessage::user(format!(
                                            "[Auto-Rescue from @{r_target}]:\n{}\n\nApply this exact fix now.",
                                            condense_for_caller(
                                                &out.synthesis,
                                                peer_reply_cap(ctx_override.unwrap_or_else(get_max_tokens))
                                            )
                                        )));
                                        stalled_rounds = 0;
                                        seen_calls.clear();
                                        continue 'rounds;
                                    }
                                    Err(e) => {
                                        let item = UiTurnItem {
                                            role: "peer_call".into(),
                                            name: Some(r_target.clone()),
                                            brief: Some("Auto-Rescue failed".into()),
                                            ok: Some(false),
                                            summary: Some("rescue failed".into()),
                                            content: Some(e),
                                            elapsed_s: Some(0.0),
                                            ..Default::default()
                                        };
                                        let _ = tx
                                            .send(emit("peer_call", serde_json::to_value(&item).unwrap_or(json!({}))));
                                        new_ui_items.push(item);
                                    }
                                }
                            }
                        }
                        let note = "Stopped: no progress (repeated errors or duplicate calls).".to_string();
                        let _ = tx.send(emit("chunk", json!({ "text": note })));
                        let _ = tx.send(emit("stalled", json!({})));
                        new_ui_items.push(UiTurnItem {
                            role: "assistant".into(),
                            content: Some(note.clone()),
                            summary: Some("stalled".into()),
                            ..Default::default()
                        });
                        history.push(ChatMessage::assistant(note));
                        exited_early = true;
                        break 'rounds;
                    }
                }

                if !is_goal_run {
                    break 'goal;
                }
                if cancel_flag.load(Ordering::SeqCst) || round0_failed || denied_in_round {
                    if let Some(ref mut g) = goal_state {
                        g.paused = true;
                        if let Err(e) = state::save_goal_state(&workspace, g) {
                            let _ = tx.send(emit("chunk", json!({ "text": format!("\n[Goal save warning: {e}]") })));
                        }
                    }
                    break 'goal;
                }
                if in_plan_phase {
                    in_plan_phase = false;
                    let g = state::parse_goal_plan(&goal_obj, goal_verify.clone(), &last_reply);
                    if let Err(e) = state::save_goal_state(&workspace, &g) {
                        let _ = tx.send(emit("chunk", json!({ "text": format!("\n[Goal save warning: {e}]") })));
                    }
                    let plan_txt = format!("\n\n{}\n", state::format_goal_status(&g));
                    let _ = tx.send(emit("chunk", json!({ "text": &plan_txt })));
                    new_ui_items.push(UiTurnItem {
                        role: "assistant".into(),
                        content: Some(plan_txt),
                        ..Default::default()
                    });
                    goal_state = Some(g);
                } else {
                    let model_claimed_done = tools::is_task_complete(&last_reply) && stalled_rounds < 2;
                    let disc = state::extract_discovery_note(&last_reply);
                    if let Some(ref mut g) = goal_state {
                        if let Some(d) = disc {
                            state::push_goal_discovery(g, d);
                        }
                        let mut pause_now = false;
                        let mut failed_disc: Option<String> = None;
                        if let Some(pos) = g.milestones.iter().position(|m| m.status == state::MilestoneStatus::Pending)
                        {
                            if let Some(ms) = g.milestones.get_mut(pos) {
                                if model_claimed_done {
                                    ms.status = state::MilestoneStatus::Done;
                                    ms.note = None;
                                    let msg = format!("\n\n**[Goal] Milestone {} complete.**\n", ms.id);
                                    let _ = tx.send(emit("chunk", json!({ "text": &msg })));
                                    new_ui_items.push(UiTurnItem {
                                        role: "assistant".into(),
                                        content: Some(msg),
                                        ..Default::default()
                                    });
                                } else {
                                    ms.attempts = ms.attempts.saturating_add(1);
                                    let reason = if stalled_rounds >= 2 {
                                        "stalled on repeated errors".to_string()
                                    } else if !exited_early {
                                        format!("hit {phase_max_rounds} step limit")
                                    } else {
                                        "did not report Task complete".to_string()
                                    };
                                    failed_disc = Some(format!("[M{} attempt {}] {reason}", ms.id, ms.attempts));
                                    ms.note = Some(reason);
                                    if ms.attempts >= 2 {
                                        ms.status = state::MilestoneStatus::Failed;
                                        g.paused = true;
                                        pause_now = true;
                                        let msg = format!(
                                            "\n\n**[Goal paused]** Milestone {} failed after 2 attempts. Run `/goal resume` after checking.\n",
                                            ms.id
                                        );
                                        let _ = tx.send(emit("chunk", json!({ "text": &msg })));
                                        new_ui_items.push(UiTurnItem {
                                            role: "assistant".into(),
                                            content: Some(msg),
                                            ..Default::default()
                                        });
                                    } else {
                                        let msg = format!(
                                            "\n\n**[Goal] Retrying Milestone {} with fresh context (attempt 2/2)...**\n",
                                            ms.id
                                        );
                                        let _ = tx.send(emit("chunk", json!({ "text": &msg })));
                                        new_ui_items.push(UiTurnItem {
                                            role: "assistant".into(),
                                            content: Some(msg),
                                            ..Default::default()
                                        });
                                    }
                                }
                            }
                        }
                        if let Some(fd) = failed_disc {
                            state::push_goal_discovery(g, fd);
                        }
                        if let Err(e) = state::save_goal_state(&workspace, g) {
                            let _ = tx.send(emit("chunk", json!({ "text": format!("\n[Goal save warning: {e}]") })));
                        }
                        if pause_now {
                            break 'goal;
                        }
                    }
                }

                let Some(ref mut g) = goal_state else {
                    break 'goal;
                };
                let next_ms = g.milestones.iter().find(|m| m.status == state::MilestoneStatus::Pending).cloned();
                let ms = match next_ms {
                    Some(ms) => ms,
                    None => {
                        if let Some(vcmd) = g.verify_cmd.clone() {
                            let gate_reason = if let Some(reason) = boundary.check_command(&vcmd) {
                                Some((reason, true))
                            } else if !allow_cmds {
                                Some(("Zero Trust: run goal verify command", false))
                            } else {
                                None
                            };
                            let mut verify_preauth = false;
                            let mut allowed = true;
                            if let Some((reason, set_preauth)) = gate_reason {
                                let req_id = app_clone.next_perm_id.fetch_add(1, Ordering::SeqCst);
                                let (ptx, prx) = oneshot::channel();
                                app_clone.pending_perms.lock().await.insert(req_id, ptx);
                                let _ = tx.send(emit(
                                    "permission",
                                    json!({ "req_id": req_id, "tool": "run_command", "title": reason, "detail": &vcmd }),
                                ));
                                let approved = tokio::select! {
                                    _ = async {
                                        while !cancel_flag.load(Ordering::Relaxed) {
                                            tokio::time::sleep(std::time::Duration::from_millis(80)).await;
                                        }
                                    } => false,
                                    r = prx => r.unwrap_or(false),
                                };
                                app_clone.pending_perms.lock().await.remove(&req_id);
                                if !approved {
                                    allowed = false;
                                } else if set_preauth {
                                    verify_preauth = true;
                                }
                            }
                            if !allowed {
                                g.paused = true;
                                if let Err(e) = state::save_goal_state(&workspace, g) {
                                    let _ = tx
                                        .send(emit("chunk", json!({ "text": format!("\n[Goal save warning: {e}]") })));
                                }
                                let note = "\n\n**[Goal paused]** Verification command denied by user.\n".to_string();
                                let _ = tx.send(emit("chunk", json!({ "text": &note })));
                                new_ui_items.push(UiTurnItem {
                                    role: "assistant".into(),
                                    content: Some(note),
                                    ..Default::default()
                                });
                                break 'goal;
                            }
                            let t0 = Instant::now();
                            let v_args = json!({ "command": &vcmd }).to_string();
                            let v_res = tools::execute_tool_with_auth(
                                "run_command",
                                &v_args,
                                &workspace,
                                &boundary,
                                verify_preauth,
                            )
                            .await;
                            let elapsed = t0.elapsed().as_secs_f64();
                            let (ok, summary, detail, raw_txt) = match &v_res {
                                Ok(out) => {
                                    let passed = state::command_output_succeeded(out);
                                    let first = out.lines().next().unwrap_or("(no output)").trim().to_string();
                                    let snippet = state::truncate_chars(
                                        &out.lines()
                                            .map(str::trim)
                                            .filter(|l| !l.is_empty())
                                            .take(3)
                                            .collect::<Vec<_>>()
                                            .join(" | "),
                                        180,
                                    );
                                    (passed, first, snippet, Some(out.clone()))
                                }
                                Err(e) => (false, e.clone(), state::truncate_chars(e, 180), None),
                            };
                            let item = UiTurnItem {
                                role: "tool_card".into(),
                                name: Some("verify".into()),
                                brief: Some(vcmd.clone()),
                                ok: Some(ok),
                                summary: Some(summary),
                                elapsed_s: Some(elapsed),
                                raw: raw_txt,
                                ..Default::default()
                            };
                            let _ = tx.send(emit("tool_result", serde_json::to_value(&item).unwrap_or(json!({}))));
                            new_ui_items.push(item);

                            if ok {
                                g.completed = true;
                                g.paused = false;
                                if let Err(e) = state::save_goal_state(&workspace, g) {
                                    let _ = tx
                                        .send(emit("chunk", json!({ "text": format!("\n[Goal save warning: {e}]") })));
                                }
                                let done_txt = format!("\n\n**Goal complete (verified):** {}\n", g.objective);
                                let _ = tx.send(emit("chunk", json!({ "text": &done_txt })));
                                new_ui_items.push(UiTurnItem {
                                    role: "assistant".into(),
                                    content: Some(done_txt),
                                    ..Default::default()
                                });
                                break 'goal;
                            }
                            let repair_count =
                                g.milestones.iter().filter(|m| m.title.starts_with("Fix verification failure")).count();
                            if repair_count >= 2 {
                                g.paused = true;
                                if let Err(e) = state::save_goal_state(&workspace, g) {
                                    let _ = tx
                                        .send(emit("chunk", json!({ "text": format!("\n[Goal save warning: {e}]") })));
                                }
                                let fail_txt = format!(
                                    "\n\n**[Goal paused]** Final verification failed after 2 repair passes (`{detail}`). Run `/goal resume` after checking.\n"
                                );
                                let _ = tx.send(emit("chunk", json!({ "text": &fail_txt })));
                                new_ui_items.push(UiTurnItem {
                                    role: "assistant".into(),
                                    content: Some(fail_txt),
                                    ..Default::default()
                                });
                                break 'goal;
                            }
                            let new_id = g.milestones.len() + 1;
                            let repair_ms = state::GoalMilestone {
                                id: new_id,
                                title: format!("Fix verification failure ({vcmd})"),
                                status: state::MilestoneStatus::Pending,
                                attempts: 0,
                                note: Some(detail.clone()),
                            };
                            state::push_goal_discovery(g, format!("[Verify failed] {detail}"));
                            g.milestones.push(repair_ms.clone());
                            if let Err(e) = state::save_goal_state(&workspace, g) {
                                let _ =
                                    tx.send(emit("chunk", json!({ "text": format!("\n[Goal save warning: {e}]") })));
                            }
                            let r_msg = format!(
                                "\n\n**[Goal] Final verification failed (`{detail}`). Starting repair pass...**\n"
                            );
                            let _ = tx.send(emit("chunk", json!({ "text": &r_msg })));
                            new_ui_items.push(UiTurnItem {
                                role: "assistant".into(),
                                content: Some(r_msg),
                                ..Default::default()
                            });
                            repair_ms
                        } else {
                            g.completed = true;
                            g.paused = false;
                            if let Err(e) = state::save_goal_state(&workspace, g) {
                                let _ =
                                    tx.send(emit("chunk", json!({ "text": format!("\n[Goal save warning: {e}]") })));
                            }
                            let done_txt = format!("\n\n**Goal complete:** {}\n", g.objective);
                            let _ = tx.send(emit("chunk", json!({ "text": &done_txt })));
                            new_ui_items.push(UiTurnItem {
                                role: "assistant".into(),
                                content: Some(done_txt),
                                ..Default::default()
                            });
                            break 'goal;
                        }
                    }
                };
                let total_m = g.milestones.len();
                goal_iters += 1;
                if goal_iters > MAX_GOAL_ITERS {
                    g.paused = true;
                    if let Err(e) = state::save_goal_state(&workspace, g) {
                        let _ = tx.send(emit("chunk", json!({ "text": format!("\n[Goal save warning: {e}]") })));
                    }
                    let cap_txt = format!(
                        "\n\n**[Goal paused]** Reached {MAX_GOAL_ITERS} milestone runs. Run `/goal resume` to continue.\n"
                    );
                    let _ = tx.send(emit("chunk", json!({ "text": &cap_txt })));
                    new_ui_items.push(UiTurnItem {
                        role: "assistant".into(),
                        content: Some(cap_txt),
                        ..Default::default()
                    });
                    break 'goal;
                }
                let banner = format!("\n\n**[Goal] Milestone {}/{}: {}**\n", ms.id, total_m, ms.title);
                let _ = tx.send(emit("chunk", json!({ "text": &banner })));
                new_ui_items.push(UiTurnItem { role: "assistant".into(), content: Some(banner), ..Default::default() });
                history = vec![sys_prompt.clone(), ChatMessage::user(state::build_milestone_prompt(g, &ms))];
            }

            if !is_goal_run {
                if let Some(note) =
                    round_limit_note(is_agent, exited_early, cancel_flag.load(Ordering::SeqCst), max_rounds)
                {
                    let _ = tx.send(emit("chunk", json!({ "text": note })));
                    new_ui_items.push(UiTurnItem {
                        role: "assistant".into(),
                        content: Some(note.clone()),
                        ..Default::default()
                    });
                    history.push(ChatMessage::assistant(note));
                }
            }

            if is_goal_run {
                if let Some(ref g) = goal_state {
                    history = vec![
                        sys_prompt,
                        ChatMessage::user(raw_msg_owned),
                        ChatMessage::assistant(state::format_goal_status(g)),
                    ];
                }
            }

            {
                let mut lock = app_clone.sessions.lock().await;
                if let Some(sess) = lock.get_mut(&active) {
                    if sess.generation == start_gen {
                        if round0_failed {
                            if sess.ui_history.last().is_some_and(|m| m.role == "user") {
                                sess.ui_history.pop();
                            }
                        } else {
                            let used_tok =
                                last_stats.as_ref().map(|s| s.prompt_tokens + s.completion_tokens).unwrap_or(0);
                            let _ = state::auto_compact_if_needed(
                                &sess.workspace,
                                &mut history,
                                used_tok,
                                ctx_override.unwrap_or_else(get_max_tokens),
                            );
                            sess.llm_history = history;
                            sess.ui_history.extend(new_ui_items);
                            if last_stats.is_some() {
                                sess.last_stats = last_stats;
                            }
                            save_rail_session(sess);
                        }
                    }
                }
            }
            let done_payload = match turn_fallback.filter(|_| !round0_failed) {
                Some(m) => json!({ "served_model": m }),
                None => json!({}),
            };
            let _ = tx.send(emit("done", done_payload));
        });

        while let Some(chunk) = rx.recv().await {
            if stream.write_all(chunk.as_bytes()).await.is_err() {
                req_cancel.store(true, Ordering::SeqCst);
                break;
            }
            let _ = stream.flush().await;
        }
        let _ = stream.shutdown().await;
        return Ok(());
    }

    write_http_err(&mut stream, 404, "Not found").await
}

fn parse_port_from_env(raw: &str) -> Option<String> {
    for key in ["RAILBOT_PORT", "RS_RAIL_PORT"] {
        for line in raw.lines() {
            let t = line.trim();
            if !t.starts_with('#') && is_env_key(t, key) {
                let val = extract_quoted_val(t).trim();
                if val.parse::<u16>().is_ok_and(|p| p > 0) {
                    return Some(val.to_string());
                }
            }
        }
    }
    None
}

fn resolve_railbot_port(default_port: &str) -> String {
    for key in ["RAILBOT_PORT", "RS_RAIL_PORT"] {
        if let Ok(p) = std::env::var(key) {
            let t = p.trim();
            if !t.is_empty() {
                return t.to_string();
            }
        }
    }
    fs::read_to_string(get_env_path())
        .ok()
        .and_then(|s| parse_port_from_env(&s))
        .unwrap_or_else(|| default_port.to_string())
}

#[tokio::main(worker_threads = 4)]
async fn main() -> Result<()> {
    let port = resolve_railbot_port("24243");
    let addr = format!("127.0.0.1:{port}");
    let listener = TcpListener::bind(&addr).await?;
    println!("● railbot listening on http://{addr}");

    let app = Arc::new(AppRuntime::new());
    tokio::spawn(dispatch_scheduler_loop(Arc::clone(&app)));
    loop {
        let (socket, _) = match listener.accept().await {
            Ok(p) => p,
            Err(_) => continue,
        };
        let _ = socket.set_nodelay(true);
        let app_ref = Arc::clone(&app);
        tokio::spawn(async move {
            let _ = handle_client(socket, app_ref).await;
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_load_or_init_session_recreates_missing_config() {
        let tmp = std::env::temp_dir().join(format!("rs_rail_init_{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(tmp.join("projects/demo")).unwrap();

        let app = AppRuntime::new_in(tmp.clone());
        let sess = app.load_or_init_session("demo");
        assert!(sess.is_agent);
        assert!(tmp.join("projects/demo/.rs/config.json").is_file());

        fs::create_dir_all(tmp.join("projects/missingprof")).unwrap();
        WorkspaceConfig {
            profile_name: "no-such-profile-xyz".into(),
            is_agent: true,
            tier: ToolTier::Smol,
            adapters: false,
            delegate: false,
        }
        .save(tmp.join("projects/missingprof"))
        .unwrap();
        assert!(app.load_or_init_session("missingprof").profile_name.is_empty());
        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn test_valid_slug_rejects_traversal() {
        assert!(is_valid_slug("nemo"));
        assert!(is_valid_slug("qwen38-c"));
        assert!(!is_valid_slug(""));
        assert!(!is_valid_slug(".."));
        assert!(!is_valid_slug("../etc"));
        assert!(!is_valid_slug("a/b"));
    }

    #[test]
    fn test_compute_diff_counts_and_lines() {
        let d = compute_diff("a\nb\nc\n", "a\nx\ny\nc\n");
        assert_eq!(d.adds, 2);
        assert_eq!(d.rems, 1);
    }

    #[test]
    fn test_env_toggle_preserves_keys_and_updates_governors() {
        let tmp = std::env::temp_dir().join(format!("rs_rail_env_{}.env", std::process::id()));
        fs::write(
            &tmp,
            "#GEMINI_API_KEY=\"AIzaTest123\"\nOPENROUTER_API_KEY=\"sk-or-test\"\nAI_MAX_TOKENS=\"8192\"\nAI_MAX_AGENT_ROUNDS=\"10\"\n",
        )
        .unwrap();

        update_env_file(&tmp, Some("GEMINI"), None, Some(65536), Some(20)).unwrap();
        let (slots, tok, rnd) = read_env_slots(&tmp);
        assert!(slots.iter().find(|s| s.id == "GEMINI").unwrap().is_active);
        assert!(slots.iter().find(|s| s.id == "OPENROUTER").unwrap().is_active);
        assert_eq!(tok, 65536);
        assert_eq!(rnd, 20);

        update_env_file(&tmp, Some("OPENROUTER"), None, None, None).unwrap();
        let (slots2, _, _) = read_env_slots(&tmp);
        assert!(slots2.iter().find(|s| s.id == "GEMINI").unwrap().is_active);
        assert!(!slots2.iter().find(|s| s.id == "OPENROUTER").unwrap().is_active);

        update_env_file(&tmp, Some("NONE"), None, None, None).unwrap();
        let (slots3, _, _) = read_env_slots(&tmp);
        let _ = fs::remove_file(&tmp);
        assert!(slots3.iter().all(|s| !s.is_active));
    }

    #[test]
    fn test_env_model_promotion_keeps_slot_active_and_preserves_fallbacks() {
        let tmp = std::env::temp_dir().join(format!("rs_rail_model_{}.env", std::process::id()));
        fs::write(
            &tmp,
            "#CUSTOM2_API_KEY=\"tl-real\"\n#CUSTOM2_URL=\"https://api.tokenlab.amd.com/v1/chat/completions\"\n#CUSTOM2_MODEL=\"DeepSeek-V4.1-Flash, Qwen3.8-27B, Gemma-4-31B-IT\"\n",
        ).unwrap();
        update_env_file(&tmp, Some("CUSTOM2"), Some("Qwen3.8-27B"), None, None).unwrap();
        update_env_file(&tmp, Some("CUSTOM2"), Some("Gemma-4-31B-IT"), None, None).unwrap();
        let (slots, _, _) = read_env_slots(&tmp);
        let _ = fs::remove_file(&tmp);
        assert!(slots[0].is_active);
        assert_eq!(slots[0].model, "Gemma-4-31B-IT, Qwen3.8-27B, DeepSeek-V4.1-Flash");
    }

    #[test]
    fn test_is_env_key_prevents_prefix_collision_and_filters_placeholders() {
        assert!(is_env_key("GEMINI_API_KEY=abc", "GEMINI_API_KEY"));
        assert!(!is_env_key("GEMINI_API_KEY_ALT=abc", "GEMINI_API_KEY"));
        assert!(!is_valid_slot_val("your-key-here"));
        assert!(is_valid_slot_val("sk-real-key"));
    }

    #[test]
    fn test_load_themes_parses_omarchy_noctalia_and_custom_folder() {
        let tmp = std::env::temp_dir().join(format!("rs_rail_themes_{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(tmp.join("themes")).unwrap();
        fs::write(tmp.join("themes/claude.json"), r##"{"name":"Claude","bg":"#141413","accent":"#d97757"}"##).unwrap();
        fs::write(tmp.join("colors.toml"), "background = \"#0a1220\"\naccent = \"#78dce8\" # hex comment\n").unwrap();

        let om = parse_omarchy_toml(&tmp).unwrap();
        assert_eq!(om["accent"], "#78dce8");
        assert_eq!(om["mode"], "dark");

        let custom = load_custom_themes(&tmp.join("themes"));
        assert!(custom.iter().any(|t| t["id"] == "custom:claude" && t["accent"] == "#d97757"));
        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn test_clean_project_dir_preserves_rs_and_removes_files() {
        let tmp = std::env::temp_dir().join(format!("rs_rail_clean_{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(tmp.join(".rs")).unwrap();
        fs::create_dir_all(tmp.join("sub")).unwrap();
        fs::write(tmp.join(".rs/config.json"), "{}").unwrap();
        fs::write(tmp.join("test_calc.py"), "print(1)").unwrap();
        fs::write(tmp.join("sub/a.txt"), "hi").unwrap();

        let removed = clean_project_dir(&tmp).unwrap();
        assert_eq!(removed, 2);
        assert!(tmp.join(".rs/config.json").is_file());
        assert!(!tmp.join("test_calc.py").exists());
        assert!(!tmp.join("sub").exists());
        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn test_build_user_chat_message_supports_multimodal_images() {
        let text_only = build_user_chat_message("hello", &[]);
        assert_eq!(text_only.content, Value::String("hello".into()));

        let mm = build_user_chat_message("look", &["data:image/png;base64,AAAA".into()]);
        let arr = mm.content.as_array().unwrap();
        assert_eq!(arr.len(), 2);
        assert_eq!(arr[1]["image_url"]["url"], "data:image/png;base64,AAAA");
    }

    #[test]
    fn test_list_workspace_files_url_decode_and_export_markdown() {
        let tmp = std::env::temp_dir().join(format!("rs_rail_ws_{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(tmp.join(".rs")).unwrap();
        fs::create_dir_all(tmp.join("src")).unwrap();
        fs::write(tmp.join(".rs/config.json"), "{}").unwrap();
        fs::write(tmp.join("a.py"), "x=1").unwrap();
        fs::write(tmp.join("src/b.rs"), "fn main(){}").unwrap();

        let mut files = Vec::new();
        fs::create_dir_all(tmp.join("__pycache__")).unwrap();
        fs::write(tmp.join("__pycache__/a.pyc"), "pyc").unwrap();
        list_workspace_files(&tmp, &tmp, false, &mut files);
        let mut cnt = 0usize;
        count_workspace_files(&tmp, &mut cnt);
        assert_eq!(cnt, files.len());
        assert_eq!(files, vec!["__pycache__/a.pyc", "a.py", "src/b.rs"]);
        let mut with_rs = Vec::new();
        list_workspace_files(&tmp, &tmp, true, &mut with_rs);
        assert_eq!(with_rs, vec![".rs/config.json", "__pycache__/a.pyc", "a.py", "src/b.rs"]);

        let rcfg_path = tmp.join("rail_cfg.json");
        assert!(!RailConfig::load(&rcfg_path).show_right_panel);
        RailConfig { show_right_panel: true, last_project: Some("ling-tiny".into()), ..Default::default() }
            .save(&rcfg_path)
            .unwrap();
        let loaded_rcfg = RailConfig::load(&rcfg_path);
        assert!(loaded_rcfg.show_right_panel);
        assert_eq!(loaded_rcfg.last_project.as_deref(), Some("ling-tiny"));
        assert_eq!(url_decode("src%2Fb%20c.rs"), "src/b c.rs");

        let sess = SessionState {
            project_name: "demo".into(),
            workspace: tmp.clone(),
            profile_name: "demo".into(),
            is_agent: true,
            adapters: false,
            delegate: false,
            tier: ToolTier::Core4,
            mcp_servers: Vec::new(),
            mcp_tools: Vec::new(),
            ctx_override: None,
            hud_summary: String::new(),
            reasoning: None,
            profile_reasoning: None,
            active_skills: Vec::new(),
            llm_history: Vec::new(),
            ui_history: vec![UiTurnItem { role: "user".into(), content: Some("hi".into()), ..Default::default() }],
            last_stats: None,
            cancel_flag: Arc::new(AtomicBool::new(false)),
            generation: 0,
        };
        let (rel, md) = export_session_markdown(&sess).unwrap();
        assert_eq!(rel, ".rs/transcripts/chat.md");
        assert!(md.contains("# Transcript — "));
        assert!(tmp.join(&rel).is_file());
        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn test_compute_diff_preserves_full_adds_and_more_than_12_lines() {
        let new_txt = (1..=25).map(|i| format!("line {i}")).collect::<Vec<_>>().join("\n");
        let d = compute_diff("", &new_txt);
        assert_eq!(d.adds, 25);
        assert_eq!(d.rems, 0);
        assert_eq!(d.lines.len(), 25);
    }

    #[test]
    fn test_export_session_markdown_includes_run_command_tail_only() {
        let tmp = std::env::temp_dir().join(format!("rs_rail_md_cmd_{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(&tmp).unwrap();
        let sess = SessionState {
            project_name: "demo".into(),
            workspace: tmp.clone(),
            profile_name: "demo".into(),
            is_agent: true,
            adapters: false,
            delegate: false,
            tier: ToolTier::Core4,
            mcp_servers: Vec::new(),
            mcp_tools: Vec::new(),
            ctx_override: None,
            hud_summary: String::new(),
            reasoning: None,
            profile_reasoning: None,
            active_skills: Vec::new(),
            llm_history: Vec::new(),
            ui_history: vec![
                UiTurnItem {
                    role: "tool_card".into(),
                    name: Some("read_file".into()),
                    brief: Some("a.py".into()),
                    summary: Some("2 line(s)".into()),
                    raw: Some("secret_line_1\nsecret_line_2".into()),
                    ..Default::default()
                },
                UiTurnItem {
                    role: "tool_card".into(),
                    name: Some("run_command".into()),
                    brief: Some("python3 a.py".into()),
                    summary: Some("(exit 1)".into()),
                    raw: Some("(exit 1)\nTraceback...\nAssertionError".into()),
                    ..Default::default()
                },
            ],
            last_stats: None,
            cancel_flag: Arc::new(AtomicBool::new(false)),
            generation: 0,
        };
        let (_, md) = export_session_markdown(&sess).unwrap();
        assert!(!md.contains("secret_line_1"));
        assert!(md.contains("AssertionError"));
        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn test_local_host_and_origin_rejects_subdomain_spoofing() {
        assert!(is_local_host("127.0.0.1:24243"));
        assert!(is_local_host("localhost:24243"));
        assert!(is_local_host("[::1]:24243"));
        assert!(!is_local_host("localhost.evil.com:24243"));
        assert!(!is_local_host("127.0.0.1.evil.com"));

        assert!(is_local_origin("http://127.0.0.1:24243"));
        assert!(is_local_origin("http://localhost"));
        assert!(!is_local_origin("http://localhost.evil.com:24243"));
    }

    #[test]
    fn test_env_custom_slot_reads_commented_model_and_skips_placeholders() {
        let tmp = std::env::temp_dir().join(format!("rs_rail_custom_{}.env", std::process::id()));
        fs::write(
            &tmp,
            "#GEMINI_API_KEY=\"AQ.your-key-here\"\n# CUSTOM2_NAME=\"AMD Token Lab\"\n# CUSTOM2_API_KEY=\"tl-real-123\"\n# CUSTOM2_URL=\"https://api.tokenlab.amd.com/v1/chat/completions\"\n# CUSTOM2_MODEL=\"DeepSeek-V4.1-Flash\"\n",
        )
        .unwrap();

        let (slots, _, _) = read_env_slots(&tmp);
        assert_eq!(slots.len(), 1);
        assert_eq!(slots[0].id, "CUSTOM2");
        assert_eq!(slots[0].model, "DeepSeek-V4.1-Flash");

        update_env_file(&tmp, Some("CUSTOM2"), None, None, None).unwrap();
        let saved = fs::read_to_string(&tmp).unwrap();
        let _ = fs::remove_file(&tmp);

        assert!(saved.contains("CUSTOM2_API_KEY=\"tl-real-123\""));
        assert!(saved.contains("CUSTOM2_URL=\"https://api.tokenlab.amd.com/v1/chat/completions\""));
        assert!(saved.contains("#GEMINI_API_KEY=\"AQ.your-key-here\""));
    }

    #[test]
    fn test_should_shutdown_guards_reload_race() {
        assert!(should_shutdown(0, 3, 3));
        assert!(!should_shutdown(1, 4, 3));
        assert!(!should_shutdown(0, 4, 3));
    }

    #[test]
    fn test_ui_items_from_messages_reconstructs_cli_turns() {
        let mut assistant_tc = ChatMessage::assistant("");
        assistant_tc.tool_calls = Some(json!([{
            "id": "call_1",
            "type": "function",
            "function": { "name": "read_file", "arguments": "{\"path\":\"a.py\"}" }
        }]));
        let msgs = vec![
            ChatMessage::user("inspect a.py"),
            assistant_tc,
            ChatMessage::tool_response("call_1".into(), "print(1)\n".into()),
            ChatMessage::assistant_with_reasoning("Looks good.", Some("checked".into())),
        ];
        let items = ui_items_from_messages(&msgs);
        assert_eq!(items.len(), 3);
        assert_eq!(items[0].role, "user");
        assert_eq!(items[1].role, "tool_card");
        assert_eq!(items[1].brief.as_deref(), Some("a.py"));
        assert_eq!(items[2].role, "assistant");
        assert_eq!(items[2].reasoning.as_deref(), Some("checked"));
    }

    #[test]
    fn test_noctalia_live_parses_v4_colors_json_and_v5_settings_toml() {
        let tmp = std::env::temp_dir().join(format!("rs_rail_noc_live_{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        let cfg = tmp.join("cfg");
        let st = tmp.join("state");
        fs::create_dir_all(st.join("community-palettes")).unwrap();
        fs::create_dir_all(&cfg).unwrap();

        // v5 settings.toml + cached community palette
        fs::write(
            st.join("settings.toml"),
            "[theme]\nsource = \"community\"\ncommunity_palette = \"Gruvbox Material\"\nmode = \"light\"\n",
        )
        .unwrap();
        fs::write(
            st.join("community-palettes/Gruvbox Material.json"),
            r##"{"light":{"surface":"#fbf1c7","surface_container":"#f2e5bc","outline_variant":"#bdae93","on_surface":"#3c3836","on_surface_variant":"#665c54","primary":"#6c782e","secondary":"#b47109"}}"##,
        )
        .unwrap();
        let t_v5 = parse_noctalia_live_in_with_themes(&cfg, &st, &cfg).unwrap();
        assert_eq!(t_v5["id"], "noctalia");
        assert_eq!(t_v5["source"], "live");
        assert_eq!(t_v5["mode"], "light");
        assert_eq!(t_v5["bg"], "#fbf1c7");

        // v4 / template colors.json takes precedence
        fs::write(
            cfg.join("colors.json"),
            r##"{"mSurface":"#212337","mSurfaceVariant":"#323449","mOutline":"#454759","mOnSurface":"#ebfafa","mOnSurfaceVariant":"#a4b1cd","mPrimary":"#37f499","mSecondary":"#04d1f9"}"##,
        )
        .unwrap();
        let t_v4 = parse_noctalia_live_in_with_themes(&cfg, &st, &cfg).unwrap();
        assert_eq!(t_v4["mode"], "dark");
        assert_eq!(t_v4["accent"], "#37f499");
        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn test_noctalia_live_wallpaper_uses_template_json() {
        let tmp = std::env::temp_dir().join(format!("rs_rail_noc_wall_{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        let cfg = tmp.join("cfg");
        let st = tmp.join("state");
        let th = tmp.join("themes");
        fs::create_dir_all(&cfg).unwrap();
        fs::create_dir_all(&st).unwrap();
        fs::create_dir_all(&th).unwrap();
        fs::write(st.join("settings.toml"), "[theme]\nsource = \"wallpaper\"\nbuiltin = \"Nord\"\nmode = \"dark\"\n")
            .unwrap();
        fs::write(
            th.join("noctalia.json"),
            r##"{"name":"Noctalia","mode":"dark","bg":"#292714","accent":"#e4d467","cyan":"#a9d65c"}"##,
        )
        .unwrap();
        let t = parse_noctalia_live_in_with_themes(&cfg, &st, &th).unwrap();
        assert_eq!(t["id"], "noctalia");
        assert_eq!(t["source"], "live");
        assert_eq!(t["bg"], "#292714");
        assert_eq!(t["accent"], "#e4d467");
        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn test_delete_custom_theme_enforces_containment() {
        let tmp = std::env::temp_dir().join(format!("rs_rail_del_theme_{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(&tmp).unwrap();
        fs::write(tmp.join("claude.json"), "{}").unwrap();

        assert!(delete_custom_theme(&tmp, "omarchy").is_err());
        assert!(delete_custom_theme(&tmp, "noctalia").is_err());
        assert!(delete_custom_theme(&tmp, "custom:../claude").is_err());
        delete_custom_theme(&tmp, "custom:claude").unwrap();
        assert!(!tmp.join("claude.json").exists());
        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn test_git_status_brief_ignores_parent_rs_agent_repo() {
        let tmp = std::env::temp_dir().join(format!("rs_rail_git_{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(tmp.join(".git")).unwrap();
        fs::create_dir_all(tmp.join("projects/nogit")).unwrap();
        let (lbl, dirty) = git_status_brief(&tmp.join("projects/nogit"));
        assert_eq!(lbl, "");
        assert!(!dirty);
        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn test_auto_labels_and_rail_config_persist_respects_manual_overrides() {
        let tmp = std::env::temp_dir().join(format!("rs_rail_labels_{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(tmp.join("profiles/artcraft")).unwrap();
        fs::create_dir_all(tmp.join("projects/photocraft")).unwrap();
        fs::create_dir_all(tmp.join("projects/nemo")).unwrap();
        fs::create_dir_all(tmp.join("projects/custom")).unwrap();
        fs::create_dir_all(tmp.join("projects/chat")).unwrap();

        fs::write(tmp.join("profiles/artcraft/photocraft.md"), "---\nmcp: photocraft\n---\nhi").unwrap();
        fs::write(tmp.join("profiles/nemo.md"), "---\ncore4: true\n---\nhi").unwrap();
        fs::write(tmp.join("profiles/custom.md"), "---\nlabels: [\"mcp-work\", \"rust\"]\n---\nhi").unwrap();

        WorkspaceConfig {
            profile_name: "artcraft/photocraft".into(),
            is_agent: true,
            tier: ToolTier::Smol,
            adapters: true,
            delegate: false,
        }
        .save(tmp.join("projects/photocraft"))
        .unwrap();
        WorkspaceConfig {
            profile_name: "nemo".into(),
            is_agent: true,
            tier: ToolTier::Core4,
            adapters: false,
            delegate: false,
        }
        .save(tmp.join("projects/nemo"))
        .unwrap();

        let mut cfg = RailConfig::default();
        cfg.project_labels.insert("nemo".into(), vec!["my-cloud".into()]); // manual override must stick
        cfg.project_labels.insert("photocraft".into(), vec!["local".into()]); // stale auto-tag refreshes on profile change
        let added = apply_auto_labels(&tmp, &mut cfg);
        assert_eq!(added, 2);
        assert_eq!(cfg.project_labels.get("photocraft").unwrap(), &vec!["mcp".to_string()]);
        assert_eq!(cfg.project_labels.get("custom").unwrap(), &vec!["mcp-work".to_string(), "rust".to_string()]);
        assert_eq!(cfg.project_labels.get("nemo").unwrap(), &vec!["my-cloud".to_string()]);
        assert!(!cfg.project_labels.contains_key("chat"));

        cfg.hidden_projects = vec!["custom".into()];
        let mut raw_names = serde_json::Map::new();
        raw_names.insert("nemo".into(), json!("Cloud API"));
        raw_names.insert("chat".into(), json!("chat")); // identical to slug -> omitted
        raw_names.insert("../bad".into(), json!("nope"));
        cfg.project_names = sanitize_project_names(&raw_names);
        assert_eq!(cfg.project_names.get("nemo").map(String::as_str), Some("Cloud API"));
        assert!(!cfg.project_names.contains_key("chat"));
        assert!(!cfg.project_names.contains_key("../bad"));

        let cfg_p = tmp.join("config.json");
        cfg.save(&cfg_p).unwrap();
        let reloaded = RailConfig::load(&cfg_p);
        assert_eq!(reloaded.hidden_projects, vec!["custom".to_string()]);
        assert_eq!(reloaded.project_labels.get("photocraft").unwrap(), &vec!["mcp".to_string()]);
        assert_eq!(reloaded.project_names.get("nemo").map(String::as_str), Some("Cloud API"));
        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn test_protected_delete_path_and_empty_labels_cleanup() {
        let tmp = std::env::temp_dir().join(format!("rs_rail_prot_{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(tmp.join(".rs")).unwrap();
        fs::write(tmp.join(".rs/config.json"), "{}").unwrap();
        fs::write(tmp.join("notes.txt"), "hi").unwrap();

        assert_eq!(reasoning_to_string(&Some(ReasoningSetting::Tokens(200))), "200");
        assert_eq!(reasoning_to_string(&None), "");
        assert!(is_protected_delete_path("", &tmp, &tmp));
        assert!(is_protected_delete_path(".rs/config.json", &tmp.join(".rs/config.json"), &tmp));
        assert!(is_protected_delete_path("./.rs/config.json", &tmp.join("./.rs/config.json"), &tmp));
        assert!(is_protected_delete_path(".rs//memory.md", &tmp.join(".rs//memory.md"), &tmp));
        assert!(is_protected_delete_path(".git/HEAD", &tmp.join(".git/HEAD"), &tmp));
        assert!(is_protected_delete_path(".env", &tmp.join(".env"), &tmp));
        assert!(!is_protected_delete_path(".rs/session.json", &tmp.join(".rs/session.json"), &tmp));
        assert!(!is_protected_delete_path("notes.txt", &tmp.join("notes.txt"), &tmp));

        let mut raw = serde_json::Map::new();
        raw.insert("demo".into(), json!([]));
        raw.insert("nemo".into(), json!(["cloud"]));
        let cleaned = sanitize_project_labels(&raw);
        assert!(!cleaned.contains_key("demo"));
        assert_eq!(cleaned.get("nemo").unwrap(), &vec!["cloud".to_string()]);
        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn test_botpack_paper_layers_validation() {
        let ok = r#"{"name":"Paper","viewBox":"0 0 100 100","bots":[{"id":"cube","name":"Cube","layers":[{"z":0,"shapes":[{"d":"M10 10 L90 10 L50 90 Z","fill":"hi","stroke":"cream","sw":0.9,"strokeOpacity":0.4}]}]}]}"#;
        let (parsed, _) = parse_botpack_json(ok, None).unwrap();
        assert_eq!(parsed["bots"][0]["layers"][0]["shapes"][0]["fill"], "hi");
        let single =
            r##"{"id":"owl","layers":[{"z":2,"shapes":[{"d":"M0 0 L10 10 Z","fill":"#3ddc97","opacity":0.8}]}]}"##;
        let (_, sid) = parse_botpack_json(single, None).unwrap();
        assert_eq!(sid.as_deref(), Some("owl"));
        let bad_color =
            r#"{"bots":[{"id":"x","layers":[{"z":0,"shapes":[{"d":"M0 0 L10 10 Z","fill":"url(#evil)"}]}]}]}"#;
        assert!(parse_botpack_json(bad_color, None).is_err());
        let bad_path = r#"{"bots":[{"id":"x","layers":[{"z":0,"shapes":[{"d":"<script>","fill":"mid"}]}]}]}"#;
        assert!(parse_botpack_json(bad_path, None).is_err());
        let empty_layers = r#"{"bots":[{"id":"x","layers":[]}]}"#;
        assert!(parse_botpack_json(empty_layers, None).is_err());
    }

    #[test]
    fn test_botpack_url_svg_and_project_bot_ids() {
        assert_eq!(
            resolve_botpack_urls("https://github.com/j5onrf/railbot-bots").unwrap(),
            vec![
                "https://raw.githubusercontent.com/j5onrf/railbot-bots/main/botpack.json",
                "https://raw.githubusercontent.com/j5onrf/railbot-bots/master/botpack.json",
            ]
        );
        assert!(resolve_botpack_urls("http://127.0.0.1/botpack.json").is_err());
        assert!(parse_botpack_json(r#"{"bots":[{"id":"x","shell":"<script>"}]}"#, None).is_err());
        let (ok, _) = parse_botpack_json(
            r#"{"name":"T","viewBox":"0 0 16 16","bots":[{"id":"grok","shell":"M0 0h16v16H0Z"}]}"#,
            Some("https://github.com/j5onrf/railbot-bots"),
        )
        .unwrap();
        assert_eq!(ok["bots"][0]["id"], "grok");

        let tmp = std::env::temp_dir().join(format!("rs_rail_bp_{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(&tmp).unwrap();
        let shared = serde_json::json!({"a":"p:grok","b":"p:grok"}).as_object().unwrap().clone();
        let clean = sanitize_project_bots(&shared, &tmp).unwrap();
        assert_eq!(clean.get("a").map(String::as_str), Some("p:grok"));
        assert_eq!(clean.get("b").map(String::as_str), Some("p:grok"));
        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn test_sanitize_project_bots_prevents_duplicates() {
        let tmp = std::env::temp_dir().join(format!("rs_rail_bots_{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(tmp.join("flint")).unwrap();
        fs::create_dir_all(tmp.join("nemo")).unwrap();

        let flint_def = format!("b:{:04x}", default_bot_mask("flint"));
        let mut dup = serde_json::Map::new();
        dup.insert("nemo".into(), json!(flint_def));
        assert!(sanitize_project_bots(&dup, &tmp).is_err());

        let unique_mask = (default_bot_mask("flint") ^ 0x0021) | (1 << 4);
        let mut ok_map = serde_json::Map::new();
        ok_map.insert("nemo".into(), json!(format!("b:{unique_mask:04x}")));
        let clean = sanitize_project_bots(&ok_map, &tmp).unwrap();
        assert_eq!(clean.get("nemo").map(String::as_str), Some(format!("b:{unique_mask:04x}").as_str()));

        let mut shared_pack = serde_json::Map::new();
        shared_pack.insert("flint".into(), json!("p:chat-bubble"));
        shared_pack.insert("nemo".into(), json!("p:chat-bubble"));
        let pack_clean = sanitize_project_bots(&shared_pack, &tmp).unwrap();
        assert_eq!(pack_clean.get("flint").map(String::as_str), Some("p:chat-bubble"));
        assert_eq!(pack_clean.get("nemo").map(String::as_str), Some("p:chat-bubble"));
        let _ = fs::remove_dir_all(&tmp);
    }
    #[test]
    fn test_peer_envelope_modes_and_reasoning_isolation() {
        let mut asst_old = ChatMessage::assistant("Old summary");
        asst_old.reasoning_content = Some("SECRET_OLD_THINKING".into());
        let mut asst_last = ChatMessage::assistant("Implemented add and subtract.");
        asst_last.reasoning_content = Some("SECRET_LAST_THINKING".into());
        let history = vec![
            ChatMessage::system("sys"),
            ChatMessage::user("Old prompt"),
            asst_old,
            ChatMessage::user("Write test_calc.py"),
            asst_last,
        ];
        let files = vec!["test_calc.py".into(), "README.md".into()];

        let lt = build_peer_envelope("surogate37", "last_turn", "Check edge cases", None, &history, &files);
        assert!(lt.contains("Workspace files: test_calc.py, README.md"));
        assert!(lt.contains("Write test_calc.py"));
        assert!(lt.contains("Implemented add and subtract."));
        assert!(!lt.contains("Old prompt"));
        assert!(!lt.contains("SECRET_LAST_THINKING"));
        assert!(!lt.contains("SECRET_OLD_THINKING"));

        let full = build_peer_envelope("surogate37", "full", "Full audit", Some("Focus on NaN"), &history, &files);
        assert!(full.contains("Old prompt"));
        assert!(full.contains("Old summary"));
        assert!(full.contains("Focus on NaN"));
        assert!(!full.contains("SECRET_OLD_THINKING"));
        assert!(!full.contains("SECRET_LAST_THINKING"));

        let none = build_peer_envelope("surogate37", "none", "Pure prompt question", None, &history, &files);
        assert!(none.contains("Pure prompt question"));
        assert!(!none.contains("Write test_calc.py"));
        assert!(!none.contains("Implemented add and subtract."));
        assert!(!none.contains("Old prompt"));
    }

    #[test]
    fn test_collaborators_frontmatter_and_target_validation() {
        let tmp = std::env::temp_dir().join(format!("rs_rail_peer_{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(tmp.join("profiles")).unwrap();
        fs::create_dir_all(tmp.join("projects/surogate37")).unwrap();
        fs::create_dir_all(tmp.join("projects/nemo")).unwrap();

        fs::write(
            tmp.join("profiles/surogate37.md"),
            "---\ncollaborators: [nemo, surogate37, missing-bot, ../evil]\ncall_mode: full\n---\nROLE: Coder.",
        )
        .unwrap();

        let (raw_collabs, mode) =
            parse_profile_collab_raw(&fs::read_to_string(tmp.join("profiles/surogate37.md")).unwrap(), "surogate37");
        assert_eq!(raw_collabs, vec!["nemo", "missing-bot"]);
        assert_eq!(mode, "full");

        let (resolved, _) = resolve_collaborators(&tmp, "surogate37", "surogate37");
        assert_eq!(resolved, vec!["nemo"]);

        assert!(validate_peer_target(&tmp, "surogate37", "surogate37").is_err());
        assert!(validate_peer_target(&tmp, "surogate37", "../evil").is_err());
        assert!(validate_peer_target(&tmp, "surogate37", "missing-bot").is_err());
        assert!(validate_peer_target(&tmp, "surogate37", "nemo").is_ok());
        assert_eq!(strip_json_fence("```json\n{\"target\":\"nemo\"}\n```"), "{\"target\":\"nemo\"}");
        assert_eq!(condense_for_caller("a\n\n\nb\n", 10), "a\n\nb");
        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn test_env_slot_provider_resolution_reads_commented_and_custom_slots() {
        let env = concat!(
            "#GEMINI_API_KEY=\"your-key-here\"\n",
            "#GEMINI_API_KEY=\"AIzaRealCloudKey\"\n",
            "#GEMINI_MODEL=\"gemini-2.5-flash\"\n",
            "OPENROUTER_API_KEY=\"sk-or-active\"\n",
            "# CUSTOM2_NAME=\"AMD Token Lab\"\n",
            "# CUSTOM2_API_KEY=\"tl-real-123\"\n",
            "# CUSTOM2_URL=\"https://api.tokenlab.amd.com/v1/\"\n",
            "# CUSTOM2_MODEL=\"DeepSeek-V4.1-Flash, Qwen3.8-27B\"\n",
            "CUSTOM3_API_KEY=\"aq-active-456\"\n",
            "CUSTOM3_URL=\"https://generativelanguage.googleapis.com/v1beta/openai/\"\n",
            "CUSTOM3_MODEL=\"gemini-4-hydrogen\"\n",
        );

        let gem_err = resolve_slot_provider_from_env(env, "gemini", 32768).unwrap_err();
        assert!(gem_err.contains("Google Gemini (GEMINI)"), "got: {gem_err}");
        let c2_err = resolve_slot_provider_from_env(env, "CUSTOM2", 16384).unwrap_err();
        assert!(c2_err.contains("AMD Token Lab (CUSTOM2)"), "got: {c2_err}");

        let or = resolve_slot_provider_from_env(env, "openrouter", 32768).unwrap();
        assert_eq!(or.api_key, "sk-or-active");

        let c2_preview = resolve_slot_provider_from_env_ex(env, "CUSTOM2", 16384, false).unwrap();
        assert_eq!(c2_preview.model, "DeepSeek-V4.1-Flash");

        let c3 = resolve_slot_provider_from_env(env, "CUSTOM3", 16384).unwrap();
        assert_eq!(c3.api_key, "aq-active-456");
        assert_eq!(c3.base_url, "https://generativelanguage.googleapis.com/v1beta/openai/chat/completions");
        assert_eq!(c3.model, "gemini-4-hydrogen");

        let loc = resolve_slot_provider_from_env(env, "local", 8192).unwrap();
        assert_eq!(loc.base_url, "http://127.0.0.1:8080/v1/chat/completions");
        assert!(resolve_slot_provider_from_env(env, "OPENAI", 8192).is_err());

        assert_eq!(
            parse_profile_provider_raw("---\nprovider: gemini # cloud reviewer\n---\nROLE: Reviewer.").as_deref(),
            Some("GEMINI")
        );
        assert_eq!(parse_profile_provider_raw("---\ncore4: true\n---\nROLE: Coder."), None);
    }
    #[test]
    fn test_split_frontmatter_and_truncate_chars_utf8() {
        let crlf = "---\r\ntagline: \"Hello\" # note\r\n---\r\nBody line";
        let (fm, body) = split_frontmatter(crlf);
        assert_eq!(fm, vec![("tagline", "\"Hello\"")]);
        assert_eq!(body, "Body line");

        assert_eq!(split_frontmatter("---\nunclosed: true").0.len(), 0);
        assert_eq!(truncate_chars("αβγδε", 3), "αβγ...[truncated]");
        assert_eq!(truncate_chars("αβγ", 3), "αβγ");
    }
    #[test]
    fn test_profile_tagline_in_reads_frontmatter_only() {
        let tmp = std::env::temp_dir().join(format!("rs_rail_tag_{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(&tmp).unwrap();

        fs::write(
            tmp.join("role_only.md"),
            "---\ncore4: true\n---\n\nROLE: NVIDIA Nemotron Systems Architect. Keep it lean.",
        )
        .unwrap();
        fs::write(tmp.join("plain.md"), "# Conversational Assistant\nExplore ideas.").unwrap();
        fs::write(tmp.join("explicit.md"), "---\ntagline: \"Fast cloud reviewer\"\n---\nROLE: Ignored.").unwrap();

        assert_eq!(profile_tagline_in(&tmp, "role_only"), None);
        assert_eq!(profile_tagline_in(&tmp, "plain"), None);
        assert_eq!(profile_tagline_in(&tmp, "explicit").as_deref(), Some("Fast cloud reviewer"));
        let _ = fs::remove_dir_all(&tmp);
    }
    #[test]
    fn test_rail_config_project_providers_and_collabs_override_frontmatter() {
        let tmp = std::env::temp_dir().join(format!("rs_rail_botcfg_{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(tmp.join("profiles")).unwrap();
        fs::create_dir_all(tmp.join("projects/surogate37")).unwrap();
        fs::create_dir_all(tmp.join("projects/gem35")).unwrap();
        fs::create_dir_all(tmp.join("projects/flint")).unwrap();
        fs::create_dir_all(tmp.join("plugins/railbot")).unwrap();

        fs::write(tmp.join("profiles/gem35.md"), "---\nprovider: GEMINI\n---\nROLE: Reviewer.").unwrap();
        fs::write(tmp.join("profiles/surogate37.md"), "---\ncollaborators: [gem35]\n---\nROLE: Coder.").unwrap();
        WorkspaceConfig {
            profile_name: "gem35".into(),
            is_agent: true,
            tier: ToolTier::Core4,
            adapters: false,
            delegate: false,
        }
        .save(tmp.join("projects/gem35"))
        .unwrap();
        WorkspaceConfig {
            profile_name: "surogate37".into(),
            is_agent: true,
            tier: ToolTier::Smol,
            adapters: true,
            delegate: false,
        }
        .save(tmp.join("projects/surogate37"))
        .unwrap();

        let mut prov_map = serde_json::Map::new();
        prov_map.insert("gem35".into(), json!("DEFAULT"));
        prov_map.insert("flint".into(), json!("custom2"));
        prov_map.insert("bad".into(), json!("INVALID_SLOT"));
        let mut col_map = serde_json::Map::new();
        col_map.insert("surogate37".into(), json!([]));
        col_map.insert("flint".into(), json!(["gem35", "flint", "nope"]));

        let mut cfg = RailConfig::default();
        cfg.project_providers = sanitize_project_providers(&prov_map, &tmp);
        cfg.project_collabs = sanitize_project_collabs(&col_map, &tmp);
        cfg.save(&tmp.join("plugins/railbot/config.json")).unwrap();

        let reloaded = RailConfig::load(&tmp.join("plugins/railbot/config.json"));
        assert_eq!(effective_project_provider(&tmp, &reloaded, "gem35", "gem35"), None);
        assert_eq!(effective_project_provider(&tmp, &reloaded, "flint", "flint").as_deref(), Some("CUSTOM2"));
        assert_eq!(resolve_collaborators(&tmp, "surogate37", "surogate37").0, Vec::<String>::new());
        assert_eq!(resolve_collaborators(&tmp, "flint", "flint").0, vec!["gem35".to_string()]);
        let _ = fs::remove_dir_all(&tmp);
    }
    #[test]
    fn test_rail_config_bot_mode_defaults_false_and_persists_true() {
        let tmp = std::env::temp_dir().join(format!("rs_rail_botmode_{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(tmp.join("profiles")).unwrap();
        fs::create_dir_all(tmp.join("projects/surogate37")).unwrap();
        fs::create_dir_all(tmp.join("projects/gem35")).unwrap();
        fs::create_dir_all(tmp.join("plugins/railbot")).unwrap();

        let p = tmp.join("plugins/railbot/config.json");
        assert!(!RailConfig::load(&p).bot_mode);
        let mut cfg = RailConfig::default();
        cfg.bot_mode = true;
        cfg.save(&p).unwrap();
        assert!(RailConfig::load(&p).bot_mode);
        let _ = fs::remove_dir_all(&tmp);
    }
    #[test]
    fn test_sanitize_project_actions_bounds_and_slugs() {
        let mut map = serde_json::Map::new();
        map.insert(
            "surogate37".into(),
            json!([
                { "cmd": "/call gem35", "desc": "Ask Gemini" },
                { "cmd": "/call gem35", "desc": "Duplicate ignored" },
                { "cmd": "", "desc": "empty" },
                { "cmd": "bad\ncmd", "desc": "ctrl" },
                { "cmd": "Create a handoff" },
                { "cmd": "a".repeat(250), "desc": "é".repeat(60) },
                { "cmd": "x".repeat(501), "desc": "too long" }
            ]),
        );
        map.insert("emptyproj".into(), json!([]));
        map.insert("../bad".into(), json!([]));
        let clean = sanitize_project_actions(&map);
        let items = clean.get("surogate37").unwrap();
        assert_eq!(items.len(), 3);
        assert_eq!(items[0].cmd, "/call gem35");
        assert_eq!(items[1].cmd, "Create a handoff");
        assert_eq!(items[1].desc, "");
        assert_eq!(items[2].cmd.len(), 250);
        assert_eq!(clean.get("emptyproj").unwrap().len(), 0);
        assert!(!clean.contains_key("../bad"));
    }
    #[test]
    fn test_rail_hud_summary_keeps_del_and_mcp_only() {
        let agent = Profile::parse("---\ncore4: true\nadapters: true\nmemory: true\nreasoning_budget: 350\n---\nhi");
        assert_eq!(rail_hud_summary(&agent, true), "");
        let del_mcp = Profile::parse("---\ndelegate: true\nmcp: browser, web\nmemory: true\n---\nhi");
        assert_eq!(rail_hud_summary(&del_mcp, true), "del · mcp");
        let single_mcp = Profile::parse("---\nmcp: web\nadapters: true\n---\nhi");
        assert_eq!(rail_hud_summary(&single_mcp, true), "mcp");
        let chat = Profile::parse("---\ndelegate: true\nmcp: web\nreasoning_budget: 250\n---\nhi");
        assert_eq!(rail_hud_summary(&chat, false), "");
    }
    #[test]
    fn test_active_project_collabs_drops_deleted_and_hidden_projects() {
        let tmp = std::env::temp_dir().join(format!("rs_rail_active_col_{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(tmp.join("projects/gem35")).unwrap();
        fs::create_dir_all(tmp.join("projects/flint")).unwrap();
        fs::create_dir_all(tmp.join("projects/hidden_bot")).unwrap();

        let mut cfg = RailConfig::default();
        cfg.hidden_projects.push("hidden_bot".into());
        cfg.project_collabs.insert("deleted_bot".into(), vec!["gem35".into()]);
        cfg.project_collabs.insert("hidden_bot".into(), vec!["gem35".into()]);
        cfg.project_collabs.insert("flint".into(), vec!["gem35".into(), "deleted_bot".into()]);
        cfg.project_collabs.insert("gem35".into(), Vec::new());

        let active = active_project_collabs(&tmp, &cfg);
        assert!(!active.contains_key("deleted_bot"));
        assert!(!active.contains_key("hidden_bot"));
        assert_eq!(active.get("flint"), Some(&vec!["gem35".to_string()]));
        assert_eq!(active.get("gem35"), Some(&Vec::new()));
        let _ = fs::remove_dir_all(&tmp);
    }
    #[test]
    fn test_swarm_worktree_lifecycle_and_conflict_rollback() {
        let tmp = std::env::temp_dir().join(format!("rs_rail_swarm_{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        let master = tmp.join("projects/app");
        let w1 = tmp.join("projects/app-1");
        let w2 = tmp.join("projects/app-2");
        swarm_init_master_repo(&master).unwrap();
        fs::write(master.join("index.html"), "<h1>hi</h1>\n").unwrap();
        run_git_cmd(&master, &["add", "index.html"]).unwrap();
        run_git_cmd(&master, &["-c", "user.name=t", "-c", "user.email=t@t", "commit", "-m", "base"]).unwrap();

        swarm_spawn_worktree(&master, &w1, "swarm/app-1").unwrap();
        swarm_spawn_worktree(&master, &w2, "swarm/app-2").unwrap();
        fs::create_dir_all(w1.join(".rs")).unwrap();
        fs::write(w1.join(".rs/config.json"), "{}").unwrap();
        fs::write(w1.join("styles.css"), "body { color: red; }\n").unwrap();
        fs::write(w2.join("index.html"), "<h1>conflict-a</h1>\n").unwrap();

        // Worker 1 merges cleanly and .rs/config.json is never committed
        swarm_squash_merge_worker(&master, &w1, "app-1", "swarm/app-1").unwrap();
        swarm_remove_worktree(&master, &w1, "swarm/app-1");
        assert!(master.join("styles.css").is_file());
        assert!(!master.join(".rs/config.json").exists());
        assert!(!w1.exists());

        // Worker 2 conflicts with an overlapping master edit and rolls back cleanly
        fs::write(master.join("index.html"), "<h1>conflict-b</h1>\n").unwrap();
        run_git_cmd(&master, &["add", "index.html"]).unwrap();
        run_git_cmd(&master, &["-c", "user.name=t", "-c", "user.email=t@t", "commit", "-m", "master-edit"]).unwrap();
        let err = swarm_squash_merge_worker(&master, &w2, "app-2", "swarm/app-2").unwrap_err();
        assert_eq!(err.0, 409);
        assert!(run_git_cmd(&master, &["status", "--porcelain"]).unwrap().is_empty());
        swarm_remove_worktree(&master, &w2, "swarm/app-2");
        let _ = fs::remove_dir_all(&tmp);
    }
    #[test]
    fn test_plan_swarm_workers_bounds_and_defaults() {
        let single = plan_swarm_workers("app", "gem4", None).unwrap();
        assert_eq!(single, vec![("app-1".to_string(), "swarm/app-1".to_string(), "gem4".to_string())]);
        let empty = vec![];
        assert_eq!(plan_swarm_workers("app", "gem4", Some(&empty)).unwrap().len(), 1);

        let three = vec![json!("p1"), json!("p2"), json!("p3")];
        let planned = plan_swarm_workers("app", "gem4", Some(&three)).unwrap();
        assert_eq!(planned.len(), 3);
        assert_eq!(planned[2].0, "app-3");
        assert_eq!(planned[2].1, "swarm/app-3");
        assert_eq!(planned[2].2, "p3");

        let max_ok = vec![json!("p"); MAX_SWARM_WORKERS];
        assert_eq!(plan_swarm_workers("app", "gem4", Some(&max_ok)).unwrap().len(), 19);

        let over = vec![json!("p"); MAX_SWARM_WORKERS + 1];
        assert_eq!(plan_swarm_workers("app", "gem4", Some(&over)).unwrap_err().0, 400);
    }

    #[test]
    fn test_collect_swarm_members_finds_sorted_workers() {
        let mut cfg = RailConfig::default();
        assert!(collect_swarm_members(&cfg, "app").is_none());
        cfg.project_swarms
            .insert("app".into(), SwarmLink { master: "app".into(), branch: String::new(), color: 0, new_swarm: true });
        cfg.project_swarms.insert(
            "app-2".into(),
            SwarmLink { master: "app".into(), branch: "swarm/app-2".into(), color: 0, new_swarm: false },
        );
        cfg.project_swarms.insert(
            "app-1".into(),
            SwarmLink { master: "app".into(), branch: "swarm/app-1".into(), color: 0, new_swarm: false },
        );
        let workers = collect_swarm_members(&cfg, "app").unwrap();
        let names: Vec<&str> = workers.iter().map(|(k, _)| k.as_str()).collect();
        assert_eq!(names, vec!["app-1", "app-2"]);
        assert!(collect_swarm_members(&cfg, "app-1").is_none());
    }

    #[test]
    fn test_set_project_git_init_and_remove() {
        let tmp = std::env::temp_dir().join(format!("rs_rail_proj_git_{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(&tmp).unwrap();

        assert!(set_project_git(&tmp, true).unwrap());
        fs::write(tmp.join("a.txt"), "hi").unwrap();
        let (lbl, dirty) = git_status_brief(&tmp);
        assert!(
            dirty && lbl.starts_with("git: ") && !lbl.starts_with("git: No ") && lbl.contains("1 modified"),
            "got: {lbl}"
        );
        assert!(tmp.join(".git").is_dir());
        assert!(set_project_git(&tmp, true).unwrap());

        assert!(!set_project_git(&tmp, false).unwrap());
        assert!(!tmp.join(".git").exists());
        assert!(!set_project_git(&tmp, false).unwrap());
        let _ = fs::remove_dir_all(&tmp);
    }
    #[test]
    fn test_short_provider_tag_maps_googleapis_to_gemini() {
        assert_eq!(short_provider_tag("http://127.0.0.1:8080/v1/chat/completions"), "local");
        assert_eq!(
            short_provider_tag("https://generativelanguage.googleapis.com/v1beta/openai/chat/completions"),
            "gemini"
        );
        assert_eq!(short_provider_tag("https://openrouter.ai/api/v1/chat/completions"), "openrouter");
        assert_eq!(short_provider_tag("https://api.tokenlab.amd.com/v1/chat/completions"), "tokenlab");
    }
    #[test]
    fn test_sanitize_project_descriptions_bounds_and_controls() {
        let mut map = serde_json::Map::new();
        map.insert("surogate37".into(), json!("  This is a bot project  "));
        map.insert("empty".into(), json!("   "));
        map.insert("ctrl".into(), json!("bad\nline"));
        map.insert("toolong".into(), json!("x".repeat(101)));
        map.insert("../bad".into(), json!("nope"));
        let clean = sanitize_project_descriptions(&map);
        assert_eq!(clean.get("surogate37").map(String::as_str), Some("This is a bot project"));
        assert!(!clean.contains_key("empty"));
        assert!(!clean.contains_key("ctrl"));
        assert!(!clean.contains_key("toolong"));
        assert!(!clean.contains_key("../bad"));
    }
    #[test]
    fn test_auto_labels_derives_microbot_for_collaborator_and_provider() {
        let tmp = std::env::temp_dir().join(format!("rs_rail_mb_lbl_{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(tmp.join("profiles")).unwrap();
        fs::create_dir_all(tmp.join("projects/gem35")).unwrap();
        fs::create_dir_all(tmp.join("projects/surogate37")).unwrap();

        fs::write(
            tmp.join("profiles/gem35.md"),
            "---
core4: true
provider: GEMINI
---
hi",
        )
        .unwrap();
        fs::write(
            tmp.join("profiles/surogate37.md"),
            "---
collaborators: [gem35]
---
hi",
        )
        .unwrap();

        fs::create_dir_all(tmp.join("projects/gem4")).unwrap();
        fs::write(
            tmp.join("profiles/gem4.md"),
            "---
core4: true
provider: GEMINI
---
hi",
        )
        .unwrap();
        WorkspaceConfig {
            profile_name: "gem35".into(),
            is_agent: true,
            tier: ToolTier::Core4,
            adapters: false,
            delegate: false,
        }
        .save(tmp.join("projects/gem35"))
        .unwrap();
        WorkspaceConfig {
            profile_name: "surogate37".into(),
            is_agent: true,
            tier: ToolTier::Smol,
            adapters: false,
            delegate: false,
        }
        .save(tmp.join("projects/surogate37"))
        .unwrap();
        WorkspaceConfig {
            profile_name: "gem4".into(),
            is_agent: true,
            tier: ToolTier::Core4,
            adapters: false,
            delegate: false,
        }
        .save(tmp.join("projects/gem4"))
        .unwrap();

        let mut cfg = RailConfig::default();
        cfg.project_providers.insert("gem4".into(), "CUSTOM3".into());
        apply_auto_labels(&tmp, &mut cfg);

        assert_eq!(cfg.project_labels.get("gem35").unwrap(), &vec!["cloud".to_string(), "railbot".to_string()]);
        assert_eq!(cfg.project_labels.get("surogate37").unwrap(), &vec!["local".to_string(), "railbot".to_string()]);
        assert_eq!(cfg.project_labels.get("gem4").unwrap(), &vec!["cloud".to_string()]);
        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn test_prune_orphan_swarms_cleans_empty_master_and_swarm_label() {
        let mut cfg = RailConfig::default();
        cfg.project_swarms.insert(
            "kanban".into(),
            SwarmLink { master: "kanban".into(), branch: String::new(), color: 0, new_swarm: false },
        );
        cfg.project_swarms.insert(
            "kanban-1".into(),
            SwarmLink { master: "kanban".into(), branch: "swarm/kanban-1".into(), color: 0, new_swarm: false },
        );
        cfg.project_labels.insert("kanban".into(), vec!["mcp".into(), "swarm".into()]);

        assert!(prune_orphan_swarms(&mut cfg).is_empty());
        assert!(cfg.project_swarms.contains_key("kanban"));

        cfg.project_swarms.remove("kanban-1");
        assert_eq!(prune_orphan_swarms(&mut cfg), vec!["kanban".to_string()]);
        assert!(!cfg.project_swarms.contains_key("kanban"));
        assert_eq!(cfg.project_labels.get("kanban"), Some(&vec!["mcp".to_string()]));
        assert!(prune_orphan_swarms(&mut cfg).is_empty());
    }

    #[test]
    fn test_sweep_rail_config_drops_deleted_and_preserves_external_paths() {
        let tmp = std::env::temp_dir().join(format!("rs_rail_sweep_{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(tmp.join("projects/chat")).unwrap();
        fs::create_dir_all(tmp.join("projects/gem35")).unwrap();
        fs::create_dir_all(tmp.join("projects/extproj")).unwrap();

        let mut cfg = RailConfig::default();
        cfg.last_project = Some("scaledown".into());
        cfg.project_paths.insert("extproj".into(), tmp.join("projects/extproj").display().to_string());
        cfg.hidden_projects = vec!["scaledown".into(), "extproj".into()];
        cfg.project_labels.insert("scaledown".into(), vec!["cloud".into()]);
        cfg.project_security.insert("scaledown".into(), "allow".into());
        cfg.project_rescue.insert("gem35".into(), "?scaledown".into());
        cfg.project_collabs.insert("gem35".into(), vec!["scaledown".into(), "extproj".into()]);
        cfg.project_actions.insert(
            "gem35".into(),
            vec![
                ActionItem { cmd: "/call".into(), desc: "Picker".into() },
                ActionItem { cmd: "/call scaledown".into(), desc: "Dead".into() },
                ActionItem { cmd: "/call extproj".into(), desc: "Alive".into() },
            ],
        );
        cfg.model_projects.insert("scaledown/toolcall:free".into(), "scaledown".into());

        let dead = sweep_rail_config(&tmp, &mut cfg, None);
        assert_eq!(dead, vec!["scaledown".to_string()]);
        assert_eq!(cfg.last_project.as_deref(), Some("chat"));
        assert_eq!(cfg.hidden_projects, vec!["extproj".to_string()]);
        assert!(!cfg.project_labels.contains_key("scaledown"));
        assert!(!cfg.project_security.contains_key("scaledown"));
        assert!(!cfg.project_rescue.contains_key("gem35"));
        assert_eq!(cfg.project_collabs.get("gem35"), Some(&vec!["extproj".to_string()]));
        let acts: Vec<&str> = cfg.project_actions["gem35"].iter().map(|a| a.cmd.as_str()).collect();
        assert_eq!(acts, vec!["/call", "/call extproj"]);
        assert!(cfg.model_projects.is_empty());

        fs::create_dir_all(tmp.join("projects/scaledown")).unwrap();
        cfg.project_labels.insert("scaledown".into(), vec!["cloud".into()]);
        assert_eq!(sweep_rail_config(&tmp, &mut cfg, Some("scaledown")), vec!["scaledown".to_string()]);
        assert!(!cfg.project_labels.contains_key("scaledown"));
        assert!(sweep_rail_config(&tmp, &mut cfg, None).is_empty());
        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn test_git_status_brief_handles_corrupt_git_and_grandparent_repo() {
        let tmp = std::env::temp_dir().join(format!("rs_rail_git_guard_{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(tmp.join(".git")).unwrap(); // mimics ~/.git outside projects/
        fs::create_dir_all(tmp.join("sub/projects/nogit")).unwrap();
        assert_eq!(git_status_brief(&tmp.join("sub/projects/nogit")), (String::new(), false));

        fs::create_dir_all(tmp.join("sub/projects/broken/.git")).unwrap();
        assert_eq!(git_status_brief(&tmp.join("sub/projects/broken")), (String::new(), false));
        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn test_rail_config_load_for_write_rejects_corrupt_json_and_ctx_override_pure() {
        let tmp = std::env::temp_dir().join(format!("rs_rail_cfg_err_{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(&tmp).unwrap();
        let cfg_p = tmp.join("config.json");
        assert!(RailConfig::load_for_write(&cfg_p).is_ok());

        atomic_write(&cfg_p, "{not valid json").unwrap();
        assert!(RailConfig::load_for_write(&cfg_p).is_err());

        let before = get_max_tokens();
        let p = ProviderConfig {
            base_url: "http://127.0.0.1:8080/v1/chat/completions".into(),
            api_key: "k".into(),
            model: "m".into(),
            fallback_models: Vec::new(),
            max_tokens: 8192,
        };
        assert_eq!(apply_ctx_override(p, Some(32768)).max_tokens, 32768);
        assert_eq!(get_max_tokens(), before);
        assert_eq!(default_bot_mask("chat"), CHAT_BOT_MASK);
        assert_eq!(default_bot_mask("chatbot"), CHAT_BOT_MASK);
        assert_eq!(parse_bot_val("b:8010"), Some(CHAT_BOT_MASK));
        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn test_external_workspace_validation_and_security_root() {
        let tmp = std::env::temp_dir().join(format!("rs_rail_ext_ws_{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        let app_root = tmp.join("rs-agent");
        let ext_dir = tmp.join("my-rust-app");
        let outside = tmp.join("secret.txt");
        fs::create_dir_all(app_root.join("projects")).unwrap();
        fs::create_dir_all(&ext_dir).unwrap();
        fs::write(&outside, "secret").unwrap();

        assert!(validate_external_workspace_path("/", &app_root).is_err());
        assert!(validate_external_workspace_path("/etc", &app_root).is_err());
        assert!(validate_external_workspace_path(&app_root.display().to_string(), &app_root).is_err());
        if let Some(h) = dirs::home_dir() {
            assert!(validate_external_workspace_path(&h.display().to_string(), &app_root).is_err());
        }

        let canon_ext = validate_external_workspace_path(&ext_dir.display().to_string(), &app_root).unwrap();
        let mut cfg = RailConfig::default();
        cfg.project_paths.insert("my-rust-app".into(), canon_ext.display().to_string());
        assert_eq!(project_dir_in(&app_root, &cfg, "my-rust-app"), canon_ext);
        assert!(list_all_project_dirs(&app_root, &cfg).iter().any(|(n, _, ext)| n == "my-rust-app" && *ext));

        let bnd = SecurityBoundary::new_headless(&canon_ext);
        assert!(bnd.is_outside(&bnd.resolve_path("../secret.txt")));
        assert!(!bnd.is_outside(&bnd.resolve_path("src/main.rs")));
        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn test_env_tool_blocked_and_project_security_sanitize() {
        let tmp = std::env::temp_dir().join(format!("rs_rail_env_sec_{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(&tmp).unwrap();
        let bnd = SecurityBoundary::new_headless(&tmp);

        assert!(tools::is_env_tool_blocked("read_file", &json!({ "path": ".env" }), &bnd));
        assert!(tools::is_env_tool_blocked("edit_file", &json!({ "path": "./.env.local" }), &bnd));
        assert!(tools::is_env_tool_blocked("run_command", &json!({ "command": "cat ~/.config/rs-agent/.env" }), &bnd));
        assert!(!tools::is_env_tool_blocked("read_file", &json!({ "path": "src/main.rs" }), &bnd));
        assert!(!tools::is_env_tool_blocked("run_command", &json!({ "command": "cargo test" }), &bnd));

        let mut sec_map = serde_json::Map::new();
        sec_map.insert("flint".into(), json!("allow"));
        sec_map.insert("sage".into(), json!("edits"));
        sec_map.insert("nemo".into(), json!("zero"));
        sec_map.insert("bogus".into(), json!("bogus"));
        sec_map.insert("../bad".into(), json!("allow"));
        let clean = sanitize_project_security(&sec_map);
        assert_eq!(clean.get("flint").map(String::as_str), Some("allow"));
        assert_eq!(clean.get("sage").map(String::as_str), Some("edits"));
        assert_eq!(clean.get("nemo").map(String::as_str), Some("zero"));
        assert!(!clean.contains_key("bogus"));
        assert!(!clean.contains_key("../bad"));

        let mut cfg = RailConfig { trust_all: true, project_security: clean, ..Default::default() };
        assert_eq!(resolve_sec_flags(&cfg, "flint"), (true, true));
        assert_eq!(resolve_sec_flags(&cfg, "sage"), (true, false));
        assert_eq!(resolve_sec_flags(&cfg, "nemo"), (false, false));
        assert_eq!(resolve_sec_flags(&cfg, "other"), (true, true));
        cfg.trust_all = false;
        assert_eq!(resolve_sec_flags(&cfg, "other"), (true, true));
        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn test_validate_extra_root_and_sanitize_project_roots() {
        let tmp = std::env::temp_dir().join(format!("rs_rail_extra_roots_{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        let ws = tmp.join("ws");
        let dir_a = tmp.join("dir_a");
        fs::create_dir_all(&ws).unwrap();
        fs::create_dir_all(&dir_a).unwrap();

        assert!(validate_extra_root_path("/").is_err());
        assert!(validate_extra_root_path("/etc").is_err());
        assert!(validate_extra_root_path("~").is_err());
        assert!(validate_extra_root_path(&tmp.join("missing").display().to_string()).is_err());
        let canon_a = validate_extra_root_path(&dir_a.display().to_string()).unwrap();

        let mut map = serde_json::Map::new();
        map.insert("gem4".into(), json!([dir_a.display().to_string(), dir_a.display().to_string(), "/etc", "~"]));
        map.insert("../bad".into(), json!([dir_a.display().to_string()]));
        let clean = sanitize_project_roots(&map);
        assert_eq!(clean.get("gem4"), Some(&vec![canon_a.display().to_string()]));
        assert!(!clean.contains_key("../bad"));

        let cfg = RailConfig { project_roots: clean, ..Default::default() };
        let bnd = SecurityBoundary::new_headless(&ws).with_extra_roots(resolve_project_extra_roots(&cfg, "gem4"));
        assert!(!bnd.is_outside(&canon_a.join("src/main.rs")));

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn test_extended_root_scope_allows_ro_sys_and_keeps_invariants() {
        assert!(!is_forbidden_extended_sys_path(Path::new("/usr/share/omarchy")));
        assert!(!is_forbidden_extended_sys_path(Path::new("/opt/tools")));
        assert!(is_forbidden_extended_sys_path(Path::new("/usr/share2")));
        assert!(is_forbidden_extended_sys_path(Path::new("/usr")));
        assert!(is_forbidden_extended_sys_path(Path::new("/usr/bin")));
        assert!(is_forbidden_extended_sys_path(Path::new("/etc")));

        assert!(validate_extra_root_path_with_scope("/", RootScope::Extended).is_err());
        assert!(validate_extra_root_path_with_scope("/etc", RootScope::Extended).is_err());
        assert!(validate_extra_root_path_with_scope("~", RootScope::Extended).is_err());
        assert!(validate_extra_root_path_with_scope("/usr", RootScope::Extended).is_err());
        if Path::new("/usr/share").is_dir() {
            assert!(validate_extra_root_path("/usr/share").is_err());
            assert!(validate_extra_root_path_with_scope("/usr/share", RootScope::Extended).is_ok());
        }
        if Path::new("/usr/bin").is_dir() {
            assert!(validate_extra_root_path_with_scope("/usr/bin", RootScope::Extended).is_err());
        }
        if Path::new("/opt").is_dir() {
            assert!(validate_extra_root_path("/opt").is_err());
            assert!(validate_extra_root_path_with_scope("/opt", RootScope::Extended).is_ok());
        }
        if let Some(home) = dirs::home_dir() {
            let ssh = home.join(".ssh");
            if ssh.is_dir() {
                assert!(validate_extra_root_path_with_scope(&ssh.display().to_string(), RootScope::Extended).is_err());
            }
        }
    }

    #[test]
    fn test_strip_sub_prefix_handles_whitespace_and_rejects_empty() {
        assert_eq!(strip_sub_prefix("/sub audit src"), Some("audit src"));
        assert_eq!(strip_sub_prefix("/sub\ncheck tests"), Some("check tests"));
        assert_eq!(strip_sub_prefix("/delegate   inspect"), Some("inspect"));
        assert_eq!(strip_sub_prefix("/sub"), None);
        assert_eq!(strip_sub_prefix("/subdir foo"), None);
    }

    #[test]
    fn test_finish_denied_batch_closes_all_tool_call_ids() {
        let calls = vec![json!({ "id": "call_a" }), json!({ "id": "call_b" })];
        let mut history = Vec::new();
        finish_denied_batch(&mut history, &calls, 0, "Denied by user (Zero Trust)");
        assert_eq!(history.len(), 2);
        assert_eq!(history[0].tool_call_id.as_deref(), Some("call_a"));
        assert_eq!(history[0].content_as_str(), "[denied] Denied by user (Zero Trust)");
        assert_eq!(history[1].tool_call_id.as_deref(), Some("call_b"));
        assert_eq!(history[1].content_as_str(), "[Cancelled]");
    }

    #[test]
    fn test_round_limit_note_only_triggers_when_agent_hits_cap() {
        assert_eq!(
            round_limit_note(true, false, false, 10).as_deref(),
            Some("Stopped: reached 10 step limit (`AI_MAX_AGENT_ROUNDS`).")
        );
        assert_eq!(round_limit_note(false, false, false, 1), None);
        assert_eq!(round_limit_note(true, true, false, 10), None);
        assert_eq!(round_limit_note(true, false, true, 10), None);
        assert_eq!(round_limit_note(true, false, false, usize::MAX), None);
    }

    #[test]
    fn test_parse_port_from_env_skips_comments_and_invalid() {
        assert_eq!(parse_port_from_env("#RAILBOT_PORT=\"24999\"\n"), None);
        assert_eq!(
            parse_port_from_env("RAILBOT_PORT=\"notaport\"\nRS_RAIL_PORT=\"24501\"\n").as_deref(),
            Some("24501")
        );
        assert_eq!(
            parse_port_from_env("RS_RAIL_PORT=\"24501\"\nRAILBOT_PORT=\"24502\" # override\n").as_deref(),
            Some("24502")
        );
        assert_eq!(parse_port_from_env("RAILBOT_PORT=\"0\"\n"), None);
    }

    #[test]
    fn test_next_stall_count_resets_on_progress() {
        assert_eq!(next_stall_count(0, false), 1);
        assert_eq!(next_stall_count(1, false), 2);
        assert_eq!(next_stall_count(1, true), 0);
    }

    #[test]
    fn test_compute_turn_metrics_avoids_double_count_and_recovers_hidden_thinking() {
        // OpenRouter/OpenAI: completion_tokens (150) already includes reasoning_tokens (120)
        let (vis, r, tps) = compute_turn_metrics(1000, 150, 120, 1150, None, Some(1.0), "done", Some("think"), 1.5);
        assert_eq!((vis, r), (30, 120));
        assert!((tps - 150.0).abs() < 0.01);

        // Google Gemini: hidden thinking omitted from completion_tokens (40), included in total_tokens (1240)
        let (vis_g, r_g, tps_g) = compute_turn_metrics(1000, 40, 0, 1240, None, Some(0.1), "ok", None, 2.0);
        assert_eq!((vis_g, r_g), (40, 200));
        assert!((tps_g - 120.0).abs() < 0.01);

        // Local llama.cpp: prefers hardware predicted_tps
        let (_, _, tps_l) = compute_turn_metrics(500, 100, 40, 600, Some(87.4), Some(1.2), "ok", Some("t"), 1.3);
        assert!((tps_l - 87.4).abs() < 0.01);
    }

    #[test]
    fn test_parse_local_api_models_handles_router_and_openai_lists() {
        let router = json!({
            "data": [
                { "id": "a.gguf", "status": { "value": "unloaded" } },
                { "id": "b.gguf", "status": { "value": "loaded" } }
            ]
        });
        let (is_router, active, items) = parse_local_api_models(&router, None, true);
        assert!(is_router);
        assert_eq!(active.as_deref(), Some("b.gguf"));
        assert_eq!(items[0]["ready"], false);
        assert_eq!(items[1]["ready"], true);

        let ollama = json!({ "data": [{ "id": "qwen3:8b" }, { "id": "lfm3:1.7b" }] });
        let (is_r2, act2, it2) = parse_local_api_models(&ollama, Some("lfm3:1.7b"), true);
        assert!(!is_r2);
        assert_eq!(act2.as_deref(), Some("lfm3:1.7b"));
        assert_eq!(it2[1]["ready"], true);
    }

    #[test]
    fn test_auto_match_model_skips_chatbot_and_respects_unlinked() {
        let tmp = std::env::temp_dir().join(format!("rs_rail_auto_mp_{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(tmp.join("profiles")).unwrap();
        fs::create_dir_all(tmp.join("projects/chatbot")).unwrap();
        fs::create_dir_all(tmp.join("projects/ling-tiny")).unwrap();
        fs::write(tmp.join("profiles/lingtiny.md"), "---\ndescription: \"Ling-3.0-tiny Agent\"\n---\nhi").unwrap();
        WorkspaceConfig {
            profile_name: "lingtiny".into(),
            is_agent: true,
            tier: ToolTier::Smol,
            adapters: true,
            delegate: false,
        }
        .save(tmp.join("projects/ling-tiny"))
        .unwrap();

        let mut cfg = RailConfig::default();
        assert_eq!(resolve_project_for_model(&tmp, &cfg, "Ling-3.0-tiny.gguf").as_deref(), Some("ling-tiny"));

        cfg.model_unlinked = vec!["ling-tiny".into()];
        assert_eq!(resolve_project_for_model(&tmp, &cfg, "Ling-3.0-tiny.gguf"), None);

        let mut raw = serde_json::Map::new();
        raw.insert("Ling-3.0-tiny".into(), json!("chatbot"));
        assert!(sanitize_model_projects(&raw, &tmp, &cfg).is_empty());
        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn test_resolve_req_project_validates_slug_and_falls_back() {
        let tmp = std::env::temp_dir().join(format!("rs_rail_req_proj_{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(tmp.join("projects/alpha")).unwrap();
        let cfg = RailConfig::default();

        assert_eq!(resolve_req_project(&tmp, &cfg, None, "chat").unwrap(), "chat");
        assert_eq!(resolve_req_project(&tmp, &cfg, Some(""), "chat").unwrap(), "chat");
        assert_eq!(resolve_req_project(&tmp, &cfg, Some(" alpha "), "chat").unwrap(), "alpha");
        assert!(resolve_req_project(&tmp, &cfg, Some("../evil"), "chat").is_err());
        assert!(resolve_req_project(&tmp, &cfg, Some("missing"), "chat").is_err());
        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn test_sanitize_project_rescue_handles_auto_manual_and_invalid() {
        let tmp = std::env::temp_dir().join(format!("rs_rail_rescue_{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(tmp.join("projects/lfm3")).unwrap();
        fs::create_dir_all(tmp.join("projects/gem35")).unwrap();
        let cfg = RailConfig::default();

        let mut raw = serde_json::Map::new();
        raw.insert("lfm3".into(), json!("gem35"));
        raw.insert("gem35".into(), json!("?lfm3"));
        raw.insert("guidep".into(), json!(">gem35"));
        raw.insert("judgep".into(), json!("=gem35"));
        fs::create_dir_all(tmp.join("projects/guidep")).unwrap();
        fs::create_dir_all(tmp.join("projects/judgep")).unwrap();
        raw.insert("self".into(), json!("self"));
        raw.insert("bad".into(), json!("missing"));
        let clean = sanitize_project_rescue(&raw, &tmp, &cfg);
        assert_eq!(clean.get("lfm3").map(String::as_str), Some("gem35"));
        assert_eq!(clean.get("gem35").map(String::as_str), Some("?lfm3"));
        assert_eq!(clean.get("guidep").map(String::as_str), Some(">gem35"));
        assert_eq!(clean.get("judgep").map(String::as_str), Some("=gem35"));
        assert_eq!(parse_rescue_val(">gem35"), Some(("gem35".into(), RescueMode::Guide)));
        assert_eq!(parse_rescue_val("=gem35"), Some(("gem35".into(), RescueMode::Judge)));
        assert!(!clean.contains_key("self"));
        assert!(!clean.contains_key("bad"));
        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn test_rewind_session_at_preserves_alignment_across_peer_calls() {
        let tmp = std::env::temp_dir().join(format!("rs_rail_rewind_{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(&tmp).unwrap();

        let mut sess = SessionState {
            project_name: "demo".into(),
            workspace: tmp.clone(),
            profile_name: "lfm3".into(),
            is_agent: true,
            adapters: false,
            delegate: false,
            tier: ToolTier::Smol,
            mcp_servers: Vec::new(),
            mcp_tools: Vec::new(),
            ctx_override: None,
            hud_summary: String::new(),
            reasoning: None,
            profile_reasoning: None,
            active_skills: Vec::new(),
            llm_history: vec![
                ChatMessage::system("sys"),
                ChatMessage::user("first"),
                ChatMessage::assistant("ok1"),
                ChatMessage::user("[Peer check -> @gem35 (none)]: check"),
                ChatMessage::assistant("[Peer @gem35]: looks good"),
                ChatMessage::user("second"),
                ChatMessage::assistant("ok2"),
            ],
            ui_history: vec![
                UiTurnItem { role: "user".into(), content: Some("first".into()), ..Default::default() },
                UiTurnItem { role: "assistant".into(), content: Some("ok1".into()), ..Default::default() },
                UiTurnItem { role: "peer_call".into(), name: Some("gem35".into()), ..Default::default() },
                UiTurnItem { role: "user".into(), content: Some("second".into()), ..Default::default() },
                UiTurnItem { role: "assistant".into(), content: Some("ok2".into()), ..Default::default() },
            ],
            last_stats: None,
            cancel_flag: Arc::new(AtomicBool::new(false)),
            generation: 0,
        };

        rewind_session_at(&mut sess, 3).unwrap();
        assert_eq!(sess.ui_history.len(), 3);
        assert_eq!(sess.llm_history.len(), 5);
        assert_eq!(sess.llm_history.last().unwrap().content_as_str(), "[Peer @gem35]: looks good");

        rewind_session_at(&mut sess, 0).unwrap();
        assert!(sess.ui_history.is_empty());
        assert_eq!(sess.llm_history.len(), 1);
        assert!(rewind_session_at(&mut sess, 0).is_err());
        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn test_is_blocked_rel_path_blocks_secrets() {
        assert!(is_blocked_rel_path(""));
        assert!(is_blocked_rel_path(".git/config"));
        assert!(is_blocked_rel_path("sub/.env"));
        assert!(is_blocked_rel_path(".env.local"));
        assert!(is_blocked_rel_path(".voice_token"));
        assert!(!is_blocked_rel_path("threejs_test.html"));
        assert!(!is_blocked_rel_path("src/env_helper.rs"));
    }
}

#[cfg(test)]
mod voice_tests {
    use super::*;

    #[test]
    fn test_clean_transcript_normalizes_whitespace_and_filters_noise() {
        assert_eq!(clean_transcript("fix\nthis\tbug"), "fix this bug");
        assert_eq!(clean_transcript("SILENCE."), "");
        assert_eq!(clean_transcript("[Silence]"), "");
        assert_eq!(clean_transcript("Thank you."), "");
        assert_eq!(clean_transcript("42"), "");
        assert_eq!(clean_transcript("  check cargo test  "), "check cargo test");
    }

    #[test]
    fn test_find_active_env_val_ignores_commented_lines() {
        let lines = ["# VOICE_URL=http://127.0.0.1:9999", "GEM_VOICE=\"AIzaRealKey123456\""];
        assert_eq!(find_active_env_val(&lines, "VOICE_URL", false, false), None);
        assert_eq!(find_active_env_val(&lines, "GEM_VOICE", true, false).as_deref(), Some("AIzaRealKey123456"));
        let active = ["VOICE_URL=http://127.0.0.1:8088/v1/audio/transcriptions"];
        assert_eq!(
            find_active_env_val(&active, "VOICE_URL", false, false).as_deref(),
            Some("http://127.0.0.1:8088/v1/audio/transcriptions")
        );
    }

    #[test]
    fn test_clean_audio_mime_strips_params_and_blocks_header_injection() {
        assert_eq!(clean_audio_mime("audio/webm;codecs=opus"), "audio/webm");
        assert_eq!(clean_audio_mime("audio/mp4"), "audio/mp4");
        assert_eq!(clean_audio_mime("audio/webm\r\nX-Evil: 1"), "audio/webm");
        assert_eq!(clean_audio_mime("text/plain"), "audio/webm");
    }

    #[test]
    fn test_voice_token_creation_is_0600_and_persists() {
        let tmp = std::env::temp_dir().join(format!("rs_rail_vtok_{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(&tmp).unwrap();

        let t1 = get_or_create_voice_token(&tmp);
        let t2 = get_or_create_voice_token(&tmp);
        assert_eq!(t1.len(), 32);
        assert_eq!(t1, t2);
        assert!(ct_eq(&t1, &t2));
        assert!(!ct_eq(&t1, "wrong"));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(tmp.join(".voice_token")).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }
        let _ = fs::remove_dir_all(&tmp);
    }

    #[tokio::test]
    async fn test_transcribe_voice_enforces_cap_and_handles_http_errors_and_success() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let http = reqwest::Client::new();
        assert_eq!(
            transcribe_voice_with_lines(&http, Vec::new(), "audio/webm", &[], "http://127.0.0.1:1", false)
                .await
                .unwrap(),
            ""
        );

        let oversized = vec![0u8; MAX_VOICE_AUDIO_BYTES + 1];
        let cap_err = transcribe_voice_with_lines(&http, oversized, "audio/webm", &[], "http://127.0.0.1:1", false)
            .await
            .unwrap_err();
        assert!(cap_err.contains("10 MiB"));

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let responses = [
                ("502 Bad Gateway", "text/html", "<html><body>Bad Gateway</body></html>"),
                ("200 OK", "application/json", r#"{"text":"hello\nworld"}"#),
                ("200 OK", "application/json", r#"{"candidates":[{"content":{"parts":[{"text":"run tests"}]}}]}"#),
            ];
            for (status, ctype, body) in responses {
                if let Ok((mut sock, _)) = listener.accept().await {
                    let mut buf = [0u8; 4096];
                    let _ = sock.read(&mut buf).await;
                    let hdr = format!(
                        "HTTP/1.1 {status}\r\nContent-Type: {ctype}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = sock.write_all(hdr.as_bytes()).await;
                    let _ = sock.shutdown().await;
                }
            }
        });

        let vurl_line = format!("VOICE_URL=http://{addr}/v1/audio/transcriptions");
        let err = transcribe_voice_with_lines(
            &http,
            b"abc".to_vec(),
            "audio/webm",
            &[&vurl_line],
            "http://127.0.0.1:1",
            false,
        )
        .await
        .unwrap_err();
        assert!(err.contains("502") && err.contains("Bad Gateway"));

        let ok_whisper = transcribe_voice_with_lines(
            &http,
            b"abc".to_vec(),
            "audio/webm;codecs=opus",
            &[&vurl_line],
            "http://127.0.0.1:1",
            false,
        )
        .await
        .unwrap();
        assert_eq!(ok_whisper, "hello world");

        let gem_origin = format!("http://{addr}");
        let lines = ["# VOICE_URL=http://127.0.0.1:1/unused", "GEM_VOICE=AIzaRealTestKey12345"];
        let ok_gem =
            transcribe_voice_with_lines(&http, b"abc".to_vec(), "audio/ogg;codecs=opus", &lines, &gem_origin, false)
                .await
                .unwrap();
        assert_eq!(ok_gem, "run tests");
    }

    #[tokio::test]
    async fn test_voice_auth_blocks_proxy_bypass_and_validates_token() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let tmp = std::env::temp_dir().join(format!("rs_rail_vauth_{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(&tmp).unwrap();

        let app = Arc::new(AppRuntime::new_in(tmp.clone()));
        let send_req = |req: String| {
            let app = Arc::clone(&app);
            async move {
                let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
                let addr = listener.local_addr().unwrap();
                let srv = tokio::spawn(async move {
                    let (sock, _) = listener.accept().await.unwrap();
                    let _ = handle_client(sock, app).await;
                });
                let mut cli = tokio::net::TcpStream::connect(addr).await.unwrap();
                cli.write_all(req.as_bytes()).await.unwrap();
                let mut resp = String::new();
                cli.read_to_string(&mut resp).await.unwrap();
                let _ = srv.await;
                resp
            }
        };

        assert!(send_req("GET /voice HTTP/1.1\r\nHost: 127.0.0.1:24243\r\n\r\n".into())
            .await
            .starts_with("HTTP/1.1 404"));
        assert!(send_req("GET /voice HTTP/1.1\r\nHost: omarchy.ts.net\r\n\r\n".into())
            .await
            .starts_with("HTTP/1.1 403"));
        assert!(!tmp.join(".voice_token").exists());

        app.voice_enabled.store(true, Ordering::SeqCst);
        let tok = app.voice_token().to_string();

        let spoof =
            send_req("GET /voice HTTP/1.1\r\nHost: 127.0.0.1:24243\r\nX-Forwarded-For: 100.64.0.9\r\n\r\n".into())
                .await;
        assert!(spoof.starts_with("HTTP/1.1 401"));

        let leak = send_req(format!("GET /api/voice/url?token={tok} HTTP/1.1\r\nHost: omarchy.ts.net\r\n\r\n")).await;
        assert!(leak.starts_with("HTTP/1.1 403"));

        assert!(send_req("GET /voice?token=bad HTTP/1.1\r\nHost: omarchy.ts.net\r\n\r\n".into())
            .await
            .starts_with("HTTP/1.1 401"));
        assert!(send_req(format!("GET /voice?token={tok} HTTP/1.1\r\nHost: omarchy.ts.net\r\n\r\n"))
            .await
            .starts_with("HTTP/1.1 200"));
        let big = format!(
            "POST /api/voice/upload?token={tok} HTTP/1.1\r\nHost: omarchy.ts.net\r\nContent-Length: {}\r\n\r\n",
            MAX_VOICE_AUDIO_BYTES + 1
        );
        assert!(send_req(big).await.starts_with("HTTP/1.1 413"));

        let _ = fs::remove_dir_all(&tmp);
    }
}

#[cfg(test)]
mod reasoning_resolve_tests {
    use super::*;

    #[test]
    fn saved_wins_empty_is_default_none_uses_profile() {
        let p = Some(ReasoningSetting::Tokens(350));
        assert_eq!(resolve_reasoning(None, &p), p);
        assert_eq!(resolve_reasoning(Some(""), &p), None);
        assert_eq!(resolve_reasoning(Some("250"), &p), Some(ReasoningSetting::Tokens(250)));
        assert_eq!(resolve_reasoning(Some("bogus"), &p), None);
    }
}
#[cfg(test)]
mod chat_cfg_tests {
    use super::*;

    #[test]
    fn resolves_chat_slugs_saved_chat_profile_and_newchat() {
        let tmp = std::env::temp_dir().join(format!("rb_chat_cfg_{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        let profiles = tmp.join("profiles");
        fs::create_dir_all(&profiles).unwrap();
        fs::write(profiles.join("chat.md"), "---\ndescription: Chat\n---\nhi").unwrap();
        fs::write(profiles.join("flint.md"), "---\ndescription: Flint\n---\nhi").unwrap();

        let chat2 = tmp.join("projects/chat2");
        fs::create_dir_all(&chat2).unwrap();
        let c2 = resolve_project_cfg(&profiles, &chat2, "chat2");
        assert!(!c2.is_agent);
        assert_eq!(c2.profile_name, "chat");

        let newchat = tmp.join("projects/newchat");
        fs::create_dir_all(&newchat).unwrap();
        let nc = resolve_project_cfg(&profiles, &newchat, "newchat");
        assert!(nc.is_agent);

        let flint = tmp.join("projects/flint");
        fs::create_dir_all(&flint).unwrap();
        WorkspaceConfig {
            profile_name: "chat".into(),
            is_agent: false,
            tier: ToolTier::Smol,
            adapters: false,
            delegate: false,
        }
        .save(&flint)
        .unwrap();
        let fc = resolve_project_cfg(&profiles, &flint, "flint");
        assert!(!fc.is_agent);
        assert_eq!(fc.profile_name, "chat");

        let _ = fs::remove_dir_all(&tmp);
    }
}

#[cfg(test)]
mod atomic_perm_tests {
    use super::*;

    #[cfg(unix)]
    #[test]
    fn atomic_write_creates_0600() {
        use std::os::unix::fs::PermissionsExt;
        let d = std::env::temp_dir().join(format!("rb_aw_{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        atomic_write(&d.join("x.json"), "{}").unwrap();
        assert_eq!(fs::metadata(d.join("x.json")).unwrap().permissions().mode() & 0o777, 0o600);
        let _ = fs::remove_dir_all(&d);
    }
}

fn is_safe_profile_name(name: &str) -> bool {
    !name.is_empty()
        && !name.starts_with('/')
        && !name.contains('\\')
        && !name.split('/').any(|c| c.is_empty() || c == "." || c == "..")
}

fn norm_profile_key(s: &str) -> String {
    s.chars().filter(|c| *c != '-' && *c != '_').flat_map(|c| c.to_lowercase()).collect()
}

fn find_md_norm(dir: &Path, norm: &str) -> Option<PathBuf> {
    fs::read_dir(dir).ok()?.flatten().map(|e| e.path()).find(|p| {
        p.extension().and_then(|e| e.to_str()) == Some("md")
            && p.file_stem().and_then(|s| s.to_str()).is_some_and(|s| norm_profile_key(s) == norm)
    })
}

fn resolve_profile_file(profiles_dir: &Path, name: &str) -> Option<PathBuf> {
    if !is_safe_profile_name(name) {
        return None;
    }
    let direct = profiles_dir.join(format!("{name}.md"));
    if direct.is_file() {
        return Some(direct);
    }
    if let Some((cat, stem_req)) = name.split_once('/') {
        if stem_req.contains('/') {
            return None;
        }
        let cat_dir = fs::read_dir(profiles_dir).ok()?.flatten().map(|e| e.path()).find(|p| {
            p.is_dir() && p.file_name().and_then(|n| n.to_str()).is_some_and(|n| n.eq_ignore_ascii_case(cat))
        })?;
        return find_md_norm(&cat_dir, &norm_profile_key(stem_req));
    }
    let subdirs: Vec<PathBuf> = fs::read_dir(profiles_dir)
        .ok()
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.is_dir() && !p.file_name().is_some_and(|n| n.to_string_lossy().starts_with('.')))
        .collect();
    if let Some(exact_sub) = subdirs.iter().map(|d| d.join(format!("{name}.md"))).find(|p| p.is_file()) {
        return Some(exact_sub);
    }
    let norm = norm_profile_key(name);
    find_md_norm(profiles_dir, &norm).or_else(|| subdirs.iter().find_map(|d| find_md_norm(d, &norm)))
}

#[cfg(test)]
mod profile_route_tests {
    use super::*;

    #[test]
    fn profile_name_validation_rejects_traversal_and_abs() {
        assert!(is_safe_profile_name("qwen4"));
        assert!(is_safe_profile_name("artcraft/photocraft-l"));
        assert!(!is_safe_profile_name(""));
        assert!(!is_safe_profile_name("/etc/passwd"));
        assert!(!is_safe_profile_name("../secret"));
        assert!(!is_safe_profile_name("artcraft/../secret"));
        assert!(!is_safe_profile_name("artcraft//foo"));
        assert!(!is_safe_profile_name("artcraft\\foo"));
    }

    #[test]
    fn resolve_profile_file_flat_and_one_level_subdir() {
        let root = std::env::temp_dir().join(format!("railbot_prof_test_{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(root.join("artcraft")).unwrap();
        fs::write(root.join("qwen4.md"), "flat").unwrap();
        fs::write(root.join("artcraft/photocraft-l.md"), "sub").unwrap();
        fs::write(root.join("lingtiny.md"), "norm").unwrap();

        assert_eq!(resolve_profile_file(&root, "qwen4").unwrap(), root.join("qwen4.md"));
        assert_eq!(resolve_profile_file(&root, "photocraft-l").unwrap(), root.join("artcraft/photocraft-l.md"));
        assert_eq!(
            resolve_profile_file(&root, "artcraft/photocraft-l").unwrap(),
            root.join("artcraft/photocraft-l.md")
        );
        assert!(resolve_profile_file(&root, "other/photocraft-l").is_none());
        assert_eq!(resolve_profile_file(&root, "ling-tiny").unwrap(), root.join("lingtiny.md"));
        assert_eq!(resolve_profile_file(&root, "photocraftl").unwrap(), root.join("artcraft/photocraft-l.md"));
        assert_eq!(resolve_profile_file(&root, "artcraft/photocraftl").unwrap(), root.join("artcraft/photocraft-l.md"));
        assert!(resolve_profile_file(&root, "/etc/passwd").is_none());

        let _ = fs::remove_dir_all(&root);
    }
}

#[cfg(test)]
mod noctalia_theme_tests {
    use super::*;

    #[test]
    fn map_noctalia_variant_includes_modern_layout_keys() {
        let v = json!({
            "surface": "#131313",
            "surface_container": "#1f1f1f",
            "surface_container_low": "#1b1b1b",
            "outline_variant": "#474747",
            "on_surface": "#e2e2e2",
            "on_surface_variant": "#c6c6c6",
            "primary": "#ffffff"
        });
        let dark = map_noctalia_variant("Test", "dark", &v).unwrap();
        assert_eq!(dark["user_bg"], "#1f1f1f");
        assert_eq!(dark["user_border"], "rgba(255, 255, 255, 0.06)");
        assert_eq!(dark["icon_color"], "#e2e2e2");
        assert_eq!(dark["chat_bubble"], false);

        let light = map_noctalia_variant("Test", "light", &v).unwrap();
        assert_eq!(light["user_border"], "rgba(0, 0, 0, 0.08)");
        assert_eq!(light["composer_radius"], "18px");
    }
}

#[cfg(test)]
mod theme_passthrough_tests {
    use super::*;

    #[test]
    fn parse_theme_forwards_safe_scalars_and_blocks_unsafe() {
        let dir = std::env::temp_dir().join(format!("railbot_theme_test_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let f = dir.join("claude.json");
        fs::write(
            &f,
            json!({
                "id": "spoof",
                "name": "Claude",
                "bg": "#191919",
                "accent": "#d97757",
                "hover": "#303030",
                "composer_border": "rgba(255, 255, 255, 0.10)",
                "composer_highlight": false,
                "composer_mode": "full",
                "hud_pills": true,
                "bad_css": "#000; background: url(x)"
            })
            .to_string(),
        )
        .unwrap();
        let parsed = parse_theme_json_file(&f).unwrap();
        assert_eq!(parsed["id"], "custom:claude");
        assert_eq!(parsed["hover"], "#303030");
        assert_eq!(parsed["composer_border"], "rgba(255, 255, 255, 0.10)");
        assert_eq!(parsed["composer_highlight"], false);
        assert_eq!(parsed["composer_mode"], "full");
        assert_eq!(parsed["hud_pills"], true);
        assert!(parsed.get("bad_css").is_none());
        let _ = fs::remove_dir_all(&dir);
    }
}

#[derive(Clone, Serialize, Deserialize)]
struct DispatchDiff {
    path: String,
    adds: usize,
    dels: usize,
    lines: Vec<DiffLine>,
}

#[derive(Clone, Serialize, Deserialize)]
struct DispatchJob {
    id: String,
    status: String,
    title: String,
    prompt: String,
    schedule: String,
    #[serde(default)]
    isolated: bool,
    #[serde(default)]
    sec_mode: String,
    #[serde(default)]
    last_run_at: u64,
    #[serde(default)]
    last_run_label: String,
    #[serde(default)]
    last_summary: String,
    #[serde(default)]
    diffs: Vec<DispatchDiff>,
}

#[derive(Clone, Serialize, Deserialize, Default)]
struct DispatchStore {
    #[serde(default)]
    enabled: bool,
    #[serde(default)]
    jobs: Vec<DispatchJob>,
}

fn unix_secs_now() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

fn dsp_truncate(s: &str, max_chars: usize) -> String {
    let mut out: String = s.chars().take(max_chars).collect();
    if s.chars().count() > max_chars {
        out.push('…');
    }
    out
}

fn sanitize_schedule(raw: &str) -> &'static str {
    match raw.trim().to_ascii_lowercase().as_str() {
        "1h" | "every 1h" => "1h",
        "6h" | "every 6h" => "6h",
        "daily" | "24h" | "daily 09:00" => "daily",
        _ => "off",
    }
}

fn sanitize_job_status(raw: &str) -> &'static str {
    match raw.trim().to_ascii_lowercase().as_str() {
        "review" => "review",
        "done" => "done",
        _ => "queued",
    }
}

fn schedule_interval_secs(sched: &str) -> Option<u64> {
    match sched {
        "1h" => Some(3600),
        "6h" => Some(6 * 3600),
        "daily" => Some(24 * 3600),
        _ => None,
    }
}

fn is_job_due(job: &DispatchJob, now_secs: u64) -> bool {
    let Some(interval) = schedule_interval_secs(&job.schedule) else {
        return false;
    };
    if !matches!(job.status.as_str(), "queued" | "done") {
        return false;
    }
    if job.last_run_at == 0 {
        return true;
    }
    now_secs.saturating_sub(job.last_run_at) >= interval
}

fn dispatch_tool_allowed(fn_name: &str, allow_edits: bool, allow_cmds: bool) -> std::result::Result<(), String> {
    if tools::is_read_only_tool(fn_name) {
        return Ok(());
    }
    if fn_name == "run_command" && !allow_cmds {
        Err("Unattended dispatch blocked 'run_command' (workspace security requires approval)".into())
    } else if fn_name == "delegate_task" && !allow_cmds {
        Err("Unattended dispatch blocked 'delegate_task' (workspace security requires approval)".into())
    } else if matches!(fn_name, "edit_file" | "write_file") && !allow_edits {
        Err(format!("Unattended dispatch blocked '{fn_name}' (workspace security requires edits/auto)"))
    } else if fn_name.starts_with("mcp_") && !allow_cmds {
        Err(format!("Unattended dispatch blocked '{fn_name}' (workspace security requires auto)"))
    } else {
        Ok(())
    }
}

fn load_dispatch_store(workspace: &Path) -> DispatchStore {
    let p = workspace.join(".rs/dispatch.json");
    let Ok(raw) = fs::read_to_string(p) else {
        return DispatchStore::default();
    };
    serde_json::from_str::<DispatchStore>(&raw).unwrap_or_default()
}

fn clear_oneoff_done(store: &mut DispatchStore) -> usize {
    let before = store.jobs.len();
    store.jobs.retain(|j| !(j.status == "done" && j.schedule == "off"));
    before.saturating_sub(store.jobs.len())
}

fn save_dispatch_store(workspace: &Path, store: &DispatchStore) -> Result<()> {
    let body = serde_json::to_string_pretty(store)?;
    atomic_write(&workspace.join(".rs/dispatch.json"), &body)
}

async fn dispatch_running_projects(app: &AppRuntime) -> Vec<String> {
    let lock = app.dispatch_running.lock().await;
    let mut out: Vec<String> = lock.iter().cloned().collect();
    out.sort();
    out
}

fn next_dispatch_id(jobs: &[DispatchJob]) -> String {
    let mut max_n = 0usize;
    for j in jobs {
        if let Some(n) = j.id.strip_prefix("d-").and_then(|s| s.parse::<usize>().ok()) {
            max_n = max_n.max(n);
        }
    }
    format!("d-{}", max_n + 1)
}

fn recover_stale_dispatch_jobs(ws: &Path) -> usize {
    let mut store = load_dispatch_store(ws);
    let mut changed = 0usize;
    for j in &mut store.jobs {
        if j.status == "running" {
            j.status = "queued".into();
            j.last_run_label = "Interrupted".into();
            changed += 1;
        }
    }
    if changed > 0 {
        if let Err(e) = save_dispatch_store(ws, &store) {
            eprintln!("[dispatch] recovery save error: {e}");
        }
    }
    changed
}

async fn handle_dispatch_api(
    app: &Arc<AppRuntime>,
    rcfg: &RailConfig,
    payload: &Value,
) -> std::result::Result<Value, (u16, String)> {
    let _io_guard = app.dispatch_io_lock.lock().await;
    let fallback = app.active_project.lock().await.clone();
    let project = resolve_req_project(&app.root, rcfg, payload.get("project").and_then(|v| v.as_str()), &fallback)?;
    let ws = project_dir_in(&app.root, rcfg, &project);
    let action = payload.get("action").and_then(|v| v.as_str()).unwrap_or("").trim();
    let mut store = load_dispatch_store(&ws);

    match action {
        "toggle" => {
            let en = payload.get("enabled").and_then(|v| v.as_bool()).unwrap_or(!store.enabled);
            store.enabled = en;
            save_dispatch_store(&ws, &store).map_err(|e| (500, e.to_string()))?;
        }
        "add" => {
            let title = payload.get("title").and_then(|v| v.as_str()).unwrap_or("").trim();
            if title.is_empty() {
                return Err((400, "Job title required".into()));
            }
            if store.jobs.len() >= 64 {
                return Err((400, "Maximum 64 dispatch jobs per workspace".into()));
            }
            let prompt_raw = payload.get("prompt").and_then(|v| v.as_str()).unwrap_or(title).trim();
            let prompt = if prompt_raw.is_empty() { title } else { prompt_raw };
            let job = DispatchJob {
                id: next_dispatch_id(&store.jobs),
                status: "queued".into(),
                title: dsp_truncate(title, 160),
                prompt: dsp_truncate(prompt, 4000),
                schedule: sanitize_schedule(payload.get("schedule").and_then(|v| v.as_str()).unwrap_or("off")).into(),
                isolated: payload.get("isolated").and_then(|v| v.as_bool()).unwrap_or(false),
                sec_mode: String::new(),
                last_run_at: 0,
                last_run_label: "Never run".into(),
                last_summary: String::new(),
                diffs: Vec::new(),
            };
            store.enabled = true;
            store.jobs.insert(0, job);
            save_dispatch_store(&ws, &store).map_err(|e| (500, e.to_string()))?;
        }
        "update" => {
            let id = payload.get("id").and_then(|v| v.as_str()).unwrap_or("").trim();
            let Some(job) = store.jobs.iter_mut().find(|j| j.id == id) else {
                return Err((404, "Job not found".into()));
            };
            if let Some(t) = payload.get("title").and_then(|v| v.as_str()).map(str::trim).filter(|s| !s.is_empty()) {
                job.title = dsp_truncate(t, 160);
            }
            if let Some(p) = payload.get("prompt").and_then(|v| v.as_str()).map(str::trim).filter(|s| !s.is_empty()) {
                job.prompt = dsp_truncate(p, 4000);
            }
            if let Some(s) = payload.get("schedule").and_then(|v| v.as_str()) {
                job.schedule = sanitize_schedule(s).into();
            }
            if let Some(iso) = payload.get("isolated").and_then(|v| v.as_bool()) {
                job.isolated = iso;
            }
            if let Some(st) = payload.get("status").and_then(|v| v.as_str()) {
                let bg_running = app.dispatch_running.lock().await.contains(&project);
                if !bg_running || job.status != "running" {
                    job.status = sanitize_job_status(st).into();
                }
            }
            save_dispatch_store(&ws, &store).map_err(|e| (500, e.to_string()))?;
        }
        "delete" => {
            let id = payload.get("id").and_then(|v| v.as_str()).unwrap_or("").trim();
            store.jobs.retain(|j| j.id != id);
            save_dispatch_store(&ws, &store).map_err(|e| (500, e.to_string()))?;
        }
        "clear_done" => {
            if clear_oneoff_done(&mut store) > 0 {
                save_dispatch_store(&ws, &store).map_err(|e| (500, e.to_string()))?;
            }
        }
        "start_ui" => {
            if app.dispatch_running.lock().await.contains(&project) {
                return Err((409, "An isolated dispatch job is already running in this project".into()));
            }
            let id = payload.get("id").and_then(|v| v.as_str()).unwrap_or("").trim();
            let Some(job) = store.jobs.iter_mut().find(|j| j.id == id) else {
                return Err((404, "Job not found".into()));
            };
            job.status = "running".into();
            job.last_run_label = "Running live…".into();
            save_dispatch_store(&ws, &store).map_err(|e| (500, e.to_string()))?;
        }
        "finish_ui" => {
            let id = payload.get("id").and_then(|v| v.as_str()).unwrap_or("").trim();
            let Some(job) = store.jobs.iter_mut().find(|j| j.id == id) else {
                return Err((404, "Job not found".into()));
            };
            let ok = payload.get("ok").and_then(|v| v.as_bool()).unwrap_or(true);
            let summary = payload.get("summary").and_then(|v| v.as_str()).unwrap_or("");
            let label = payload.get("label").and_then(|v| v.as_str()).unwrap_or("");
            let diffs: Vec<DispatchDiff> =
                payload.get("diffs").and_then(|v| serde_json::from_value(v.clone()).ok()).unwrap_or_default();
            let mut diffs = diffs;
            diffs.truncate(32);
            job.status = if ok { "done" } else { "queued" }.into();
            job.last_run_at = unix_secs_now();
            job.last_run_label = if label.is_empty() {
                if ok {
                    format!("{} diff(s)", diffs.len())
                } else {
                    "Cancelled/Err".into()
                }
            } else {
                dsp_truncate(label, 64)
            };
            job.last_summary = dsp_truncate(summary, 1400);
            if ok {
                job.diffs = diffs;
            }
            save_dispatch_store(&ws, &store).map_err(|e| (500, e.to_string()))?;
        }
        "run" => {
            let target_id = payload
                .get("id")
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToString::to_string)
                .or_else(|| store.jobs.iter().find(|j| j.status == "queued").map(|j| j.id.clone()));
            let Some(jid) = target_id else {
                return Err((400, "No queued job to dispatch".into()));
            };
            if !store.jobs.iter().any(|j| j.id == jid) {
                return Err((404, "Job not found".into()));
            }
            {
                let mut run_lock = app.dispatch_running.lock().await;
                if !run_lock.insert(project.clone()) {
                    return Err((409, "A dispatch job is already running in this project".into()));
                }
            }
            if let Some(j) = store.jobs.iter_mut().find(|j| j.id == jid) {
                j.status = "running".into();
                j.last_run_label = "Running…".into();
            }
            if let Err(e) = save_dispatch_store(&ws, &store) {
                app.dispatch_running.lock().await.remove(&project);
                return Err((500, e.to_string()));
            }
            let app_c = Arc::clone(app);
            let proj_c = project.clone();
            tokio::spawn(async move {
                run_dispatch_job(app_c, proj_c, jid).await;
            });
        }
        _ => return Err((400, "Unknown dispatch action".into())),
    }

    let running = dispatch_running_projects(app).await;
    Ok(json!({ "ok": true, "dispatch": store, "dispatch_running": running }))
}

async fn run_dispatch_job(app: Arc<AppRuntime>, project: String, job_id: String) {
    let rcfg = RailConfig::load(&app.root.join("plugins/railbot/config.json"));
    let workspace = project_dir_in(&app.root, &rcfg, &project);
    let mut store = load_dispatch_store(&workspace);
    let Some(job_snapshot) = store.jobs.iter().find(|j| j.id == job_id).cloned() else {
        app.dispatch_running.lock().await.remove(&project);
        return;
    };

    let (
        profile_name,
        is_agent,
        adapters,
        delegate,
        tier,
        mcp_servers,
        mcp_tools,
        ctx_override,
        reasoning,
        active_skills,
    ) = {
        let mut lock = app.sessions.lock().await;
        let sess = lock.entry(project.clone()).or_insert_with(|| app.load_or_init_session(&project));
        (
            sess.profile_name.clone(),
            sess.is_agent,
            sess.adapters,
            sess.delegate,
            sess.tier.clone(),
            sess.mcp_servers.clone(),
            sess.mcp_tools.clone(),
            sess.ctx_override,
            sess.reasoning.clone(),
            sess.active_skills.clone(),
        )
    };

    let prof = Profile::load(&profile_name).unwrap_or_else(|| Profile::parse("ROLE: Assistant."));
    let sys_prompt = build_system_prompt(&prof, &workspace, is_agent, &active_skills);
    let mut history = vec![
        ChatMessage::system(sys_prompt),
        ChatMessage::user(format!("[Dispatch Job: {}]\n{}", job_snapshot.title, job_snapshot.prompt)),
    ];

    let global_prov = ProviderConfig::load().await;
    let t0 = Instant::now();
    let provider = match resolve_active_project_provider(
        &app.root,
        &rcfg,
        &project,
        &profile_name,
        ctx_override,
        global_prov,
        true,
    )
    .await
    {
        Ok(p) => p,
        Err(msg) => {
            {
                let _io_guard = app.dispatch_io_lock.lock().await;
                store = load_dispatch_store(&workspace);
                if let Some(j) = store.jobs.iter_mut().find(|j| j.id == job_id) {
                    j.status = "review".into();
                    j.last_run_at = unix_secs_now();
                    j.last_run_label = format!("Error · {:.1}s", t0.elapsed().as_secs_f64());
                    j.last_summary = dsp_truncate(&msg, 1200);
                }
                if let Err(e) = save_dispatch_store(&workspace, &store) {
                    eprintln!("[dispatch] save error: {e}");
                }
            }
            app.dispatch_running.lock().await.remove(&project);
            return;
        }
    };

    let client = LlmClient::new(provider);
    let extra_roots = resolve_project_extra_roots(&rcfg, &project);
    let boundary = SecurityBoundary::new_headless(&workspace).with_extra_roots(extra_roots);
    let (allow_edits, allow_cmds) = resolve_sec_flags(&rcfg, &project);
    let active_tools = if is_agent {
        Some(tools::get_tools_schema_with_mcp(&tier, delegate, &mcp_servers, &mcp_tools).await)
    } else {
        None
    };
    let max_rounds = if is_agent { get_max_rounds().min(12) } else { 1 };
    let mut collected_diffs: Vec<DispatchDiff> = Vec::new();
    let mut seen_calls: HashSet<(String, String)> = HashSet::new();
    let mut final_reply = String::new();
    let mut run_err: Option<String> = None;

    'rounds: for _ in 0..max_rounds {
        let res = client
            .stream_chat_raw_with_reasoning(&history, active_tools.clone(), None, Some(reasoning.clone()), |_, _| {})
            .await;
        let (reply, opt_reasoning, tool_calls, _) = match res {
            Ok(v) => v,
            Err(e) => {
                run_err = Some(e.to_string());
                break;
            }
        };
        if !reply.is_empty() {
            final_reply = reply.clone();
        }
        let Some(calls) = tool_calls.filter(|c| !c.is_empty() && is_agent) else {
            history.push(ChatMessage::assistant_with_reasoning(reply, opt_reasoning));
            break;
        };

        let mut assistant_msg = ChatMessage::assistant_with_reasoning(reply, opt_reasoning);
        assistant_msg.tool_calls = Some(Value::Array(calls.clone()));
        history.push(assistant_msg);

        for call in calls {
            let call_id = call["id"].as_str().unwrap_or("call_0").to_string();
            let fn_name = call["function"]["name"].as_str().unwrap_or("tool");
            let raw_args = call["function"]["arguments"].as_str().unwrap_or("{}");
            let final_args = if adapters { adapter::repair_tool_args(fn_name, raw_args) } else { raw_args.into() };
            let parsed_args: Value = serde_json::from_str(&final_args).unwrap_or_else(|_| json!({}));
            let brief = parsed_args
                .get("path")
                .or_else(|| parsed_args.get("command"))
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();

            if !seen_calls.insert((fn_name.to_string(), final_args.trim().to_string())) {
                history.push(ChatMessage::tool_response(call_id, "[tool error] Duplicate call skipped".into()));
                continue;
            }
            if tools::is_env_tool_blocked(fn_name, &parsed_args, &boundary) {
                history.push(ChatMessage::tool_response(call_id, "[denied] .env is always zero-trust".into()));
                continue;
            }
            if let Err(msg) = dispatch_tool_allowed(fn_name, allow_edits, allow_cmds) {
                history.push(ChatMessage::tool_response(call_id, format!("[denied] {msg}")));
                continue;
            }
            if fn_name == "run_command" {
                let cmd_str = parsed_args.get("command").and_then(|v| v.as_str()).unwrap_or("");
                if let Some(reason) = boundary.check_command(cmd_str) {
                    history.push(ChatMessage::tool_response(call_id, format!("[denied] {reason}")));
                    continue;
                }
            }

            let pre_txt = if matches!(fn_name, "edit_file" | "write_file") && !brief.is_empty() {
                let p = boundary.resolve_path(&brief);
                if !boundary.is_outside(&p) {
                    fs::read_to_string(&p).ok()
                } else {
                    None
                }
            } else {
                None
            };

            let resp_txt = match tools::execute_tool_with_auth(fn_name, &final_args, &workspace, &boundary, false).await
            {
                Ok(out) => {
                    if matches!(fn_name, "edit_file" | "write_file") {
                        seen_calls.clear();
                        let p = boundary.resolve_path(&brief);
                        if !boundary.is_outside(&p) {
                            if let Ok(nt) = fs::read_to_string(&p) {
                                let d = compute_diff(pre_txt.as_deref().unwrap_or(""), &nt);
                                collected_diffs.retain(|x| x.path != brief);
                                collected_diffs.push(DispatchDiff {
                                    path: brief.clone(),
                                    adds: d.adds,
                                    dels: d.rems,
                                    lines: d.lines,
                                });
                            }
                        }
                    }
                    out
                }
                Err(e) => format!("[tool error] {e}"),
            };
            history.push(ChatMessage::tool_response(call_id, resp_txt));
            if history.len() > 48 {
                break 'rounds;
            }
        }
    }

    let elapsed = t0.elapsed().as_secs_f64();
    let tot_add: usize = collected_diffs.iter().map(|d| d.adds).sum();
    let tot_del: usize = collected_diffs.iter().map(|d| d.dels).sum();
    let diff_meta =
        if collected_diffs.is_empty() { "0 diffs".to_string() } else { format!("+{} -{}", tot_add, tot_del) };
    let summary_txt = if let Some(ref err) = run_err {
        format!("Error: {err}")
    } else if final_reply.trim().is_empty() {
        "(completed with no text summary)".to_string()
    } else {
        final_reply.trim().to_string()
    };

    if !job_snapshot.isolated {
        let mut lock = app.sessions.lock().await;
        if let Some(sess) = lock.get_mut(&project) {
            let user_txt = format!("[dsp:{}] {}", job_snapshot.title, job_snapshot.prompt);
            sess.ui_history.push(UiTurnItem {
                role: "user".into(),
                content: Some(user_txt.clone()),
                ..Default::default()
            });
            sess.ui_history.push(UiTurnItem {
                role: "assistant".into(),
                content: Some(summary_txt.clone()),
                ..Default::default()
            });
            sess.llm_history.push(ChatMessage::user(user_txt));
            sess.llm_history.push(ChatMessage::assistant(summary_txt.clone()));
            save_rail_session(sess);
        }
    }

    {
        let _io_guard = app.dispatch_io_lock.lock().await;
        store = load_dispatch_store(&workspace);
        if let Some(j) = store.jobs.iter_mut().find(|j| j.id == job_id) {
            j.status = if run_err.is_some() { "review" } else { "done" }.into();
            j.last_run_at = unix_secs_now();
            j.last_run_label = format!("{elapsed:.1}s · {diff_meta}");
            j.last_summary = dsp_truncate(&summary_txt, 1400);
            j.diffs = collected_diffs;
        }
        if let Err(e) = save_dispatch_store(&workspace, &store) {
            eprintln!("[dispatch] save error: {e}");
        }
    }
    app.dispatch_running.lock().await.remove(&project);
}

async fn dispatch_scheduler_loop(app: Arc<AppRuntime>) {
    {
        let _io_guard = app.dispatch_io_lock.lock().await;
        let rcfg = RailConfig::load(&app.root.join("plugins/railbot/config.json"));
        for (_, ws, _) in list_all_project_dirs(&app.root, &rcfg) {
            recover_stale_dispatch_jobs(&ws);
        }
    }

    let mut tick = tokio::time::interval(std::time::Duration::from_secs(30));
    tick.tick().await;
    loop {
        tick.tick().await;

        let rcfg = RailConfig::load(&app.root.join("plugins/railbot/config.json"));
        let dirs = list_all_project_dirs(&app.root, &rcfg);
        let now = unix_secs_now();
        for (proj, ws, _) in dirs {
            let due_id = {
                let _io_guard = app.dispatch_io_lock.lock().await;
                let mut store = load_dispatch_store(&ws);
                if !store.enabled {
                    continue;
                }
                let Some(due_id) = store.jobs.iter().find(|j| is_job_due(j, now)).map(|j| j.id.clone()) else {
                    continue;
                };
                {
                    let mut run_lock = app.dispatch_running.lock().await;
                    if !run_lock.insert(proj.clone()) {
                        continue;
                    }
                }
                if let Some(j) = store.jobs.iter_mut().find(|j| j.id == due_id) {
                    j.status = "running".into();
                    j.last_run_label = "Running…".into();
                }
                if let Err(e) = save_dispatch_store(&ws, &store) {
                    eprintln!("[dispatch] scheduler save error: {e}");
                    app.dispatch_running.lock().await.remove(&proj);
                    continue;
                }
                due_id
            };
            let app_c = Arc::clone(&app);
            tokio::spawn(async move {
                run_dispatch_job(app_c, proj, due_id).await;
            });
        }
    }
}

#[cfg(test)]
mod dispatch_tests {
    use super::*;

    #[test]
    fn dispatch_store_missing_defaults_disabled() {
        let dir = std::env::temp_dir().join(format!("rb_dsp_def_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let st = load_dispatch_store(&dir);
        assert!(!st.enabled);
        assert!(st.jobs.is_empty());
    }

    #[test]
    fn dispatch_store_atomic_0600_roundtrip() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("rb_dsp_rt_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let store = DispatchStore {
            enabled: true,
            jobs: vec![DispatchJob {
                id: "d-1".into(),
                status: "queued".into(),
                title: "Audit tests".into(),
                prompt: "Run cargo test".into(),
                schedule: "6h".into(),
                isolated: true,
                sec_mode: String::new(),
                last_run_at: 100,
                last_run_label: "Never run".into(),
                last_summary: String::new(),
                diffs: Vec::new(),
            }],
        };
        save_dispatch_store(&dir, &store).unwrap();
        let mode = fs::metadata(dir.join(".rs/dispatch.json")).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
        let loaded = load_dispatch_store(&dir);
        assert!(loaded.enabled);
        assert_eq!(loaded.jobs.len(), 1);
        assert_eq!(loaded.jobs[0].id, "d-1");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn dispatch_due_and_security_gates() {
        let mut job = DispatchJob {
            id: "d-1".into(),
            status: "queued".into(),
            title: "t".into(),
            prompt: "p".into(),
            schedule: "1h".into(),
            isolated: false,
            sec_mode: String::new(),
            last_run_at: 1000,
            last_run_label: String::new(),
            last_summary: String::new(),
            diffs: Vec::new(),
        };
        assert!(!is_job_due(&job, 2000));
        assert!(is_job_due(&job, 4600));
        job.status = "review".into();
        assert!(!is_job_due(&job, 9999));
        job.status = "done".into();
        assert!(is_job_due(&job, 9999));

        assert!(dispatch_tool_allowed("read_file", false, false).is_ok());
        assert!(dispatch_tool_allowed("edit_file", false, false).is_err());
        assert!(dispatch_tool_allowed("edit_file", true, false).is_ok());
        assert!(dispatch_tool_allowed("run_command", true, false).is_err());
        assert!(dispatch_tool_allowed("run_command", true, true).is_ok());
        assert!(dispatch_tool_allowed("mcp_browser_open", false, false).is_err());
        assert!(dispatch_tool_allowed("mcp_browser_open", true, false).is_err());
        assert!(dispatch_tool_allowed("mcp_browser_open", true, true).is_ok());
    }

    #[test]
    fn truncate_chars_handles_multibyte() {
        let s = "hello 🚀 world";
        assert_eq!(dsp_truncate(s, 7), "hello 🚀…");
    }

    #[test]
    fn recover_stale_running_jobs_resets_only_running() {
        let dir = std::env::temp_dir().join(format!("rb_dsp_rec_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let store = DispatchStore {
            enabled: true,
            jobs: vec![
                DispatchJob {
                    id: "d-1".into(),
                    status: "running".into(),
                    title: "Stale".into(),
                    prompt: "p".into(),
                    schedule: "off".into(),
                    isolated: false,
                    sec_mode: String::new(),
                    last_run_at: 0,
                    last_run_label: "Running…".into(),
                    last_summary: String::new(),
                    diffs: Vec::new(),
                },
                DispatchJob {
                    id: "d-2".into(),
                    status: "done".into(),
                    title: "Done".into(),
                    prompt: "p".into(),
                    schedule: "off".into(),
                    isolated: false,
                    sec_mode: String::new(),
                    last_run_at: 5,
                    last_run_label: "1.0s".into(),
                    last_summary: String::new(),
                    diffs: Vec::new(),
                },
            ],
        };
        save_dispatch_store(&dir, &store).unwrap();
        assert_eq!(recover_stale_dispatch_jobs(&dir), 1);
        let loaded = load_dispatch_store(&dir);
        assert_eq!(loaded.jobs[0].status, "queued");
        assert_eq!(loaded.jobs[0].last_run_label, "Interrupted");
        assert_eq!(loaded.jobs[1].status, "done");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn clear_oneoff_done_preserves_scheduled_and_queued() {
        let mk = |id: &str, status: &str, schedule: &str| DispatchJob {
            id: id.into(),
            status: status.into(),
            title: id.into(),
            prompt: "p".into(),
            schedule: schedule.into(),
            isolated: false,
            sec_mode: String::new(),
            last_run_at: 0,
            last_run_label: String::new(),
            last_summary: String::new(),
            diffs: Vec::new(),
        };
        let mut store = DispatchStore {
            enabled: true,
            jobs: vec![mk("d-1", "done", "off"), mk("d-2", "done", "1h"), mk("d-3", "queued", "off")],
        };
        assert_eq!(clear_oneoff_done(&mut store), 1);
        let ids: Vec<&str> = store.jobs.iter().map(|j| j.id.as_str()).collect();
        assert_eq!(ids, vec!["d-2", "d-3"]);
    }
}
