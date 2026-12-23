use crate::adapter::heal_json_args;
use crate::client::ChatMessage;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CompactCmd {
    Now(usize),
    AutoOn,
    AutoOff,
}

fn default_true() -> bool {
    true
}

#[derive(Serialize, Deserialize)]
pub struct AppState {
    pub box_style: usize,
    #[serde(default)]
    pub pad: bool,
    #[serde(default, rename = "showThinkingSummaries", skip_serializing_if = "Option::is_none")]
    pub show_thinking_summaries: Option<bool>,
    #[serde(default = "default_true")]
    pub auto_compact: bool,
}

// =============================================================================
// THE SINGLE SOURCE FOR DEFAULTS:
// =============================================================================
impl Default for AppState {
    fn default() -> Self {
        Self {
            box_style: 7,
            pad: true, // Default: Box 7 spaced layout (/box 1-6 disables pad; /pad overrides)
            show_thinking_summaries: Some(true),
            auto_compact: true,
        }
    }
}

fn atomic_write_0600(final_path: &Path, content: &str) -> std::io::Result<()> {
    let Some(dir) = final_path.parent() else {
        return Err(std::io::Error::new(std::io::ErrorKind::InvalidInput, "missing parent directory"));
    };
    fs::create_dir_all(dir)?;
    static TMP_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let seq = TMP_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let name = final_path.file_name().and_then(|n| n.to_str()).unwrap_or("state");
    let tmp_path = dir.join(format!(".{name}.tmp.{}.{seq}", std::process::id()));

    let write_res = (|| -> std::io::Result<()> {
        let mut opts = OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        let mut f = opts.open(&tmp_path)?;
        f.write_all(content.as_bytes())?;
        f.sync_all()?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&tmp_path, fs::Permissions::from_mode(0o600))?;
        }
        fs::rename(&tmp_path, final_path)?;
        Ok(())
    })();

    if write_res.is_err() {
        let _ = fs::remove_file(&tmp_path);
    }
    write_res
}

fn get_state_path() -> PathBuf {
    dirs::home_dir().map(|h| h.join(".config/rs-agent/state.json")).unwrap_or_else(|| PathBuf::from("state.json"))
}

fn load_state() -> AppState {
    let path = get_state_path();
    fs::read_to_string(path).ok().and_then(|c| serde_json::from_str(&c).ok()).unwrap_or_default()
}

fn save_state(state: &AppState) {
    let path = get_state_path();
    if let Ok(content) = serde_json::to_string_pretty(state) {
        let _ = atomic_write_0600(&path, &content);
    }
}

pub fn get_box_style() -> usize {
    let style = load_state().box_style;
    if (1..=7).contains(&style) {
        style
    } else {
        AppState::default().box_style
    }
}

fn apply_box_style(state: &mut AppState, style: usize) {
    state.box_style = style;
    state.pad = style == 7 || style == 8;
    state.show_thinking_summaries = if style == 7 || style == 8 { Some(true) } else { None };
}

pub fn set_box_style(style: usize) {
    let mut state = load_state();
    apply_box_style(&mut state, style);
    save_state(&state);
}

pub fn get_pad() -> bool {
    load_state().pad
}

pub fn set_pad(pad: bool) {
    let mut state = load_state();
    state.pad = pad;
    save_state(&state);
}

pub fn get_show_thinking_summaries() -> Option<bool> {
    load_state().show_thinking_summaries
}

pub fn set_show_thinking_summaries(val: Option<bool>) {
    let mut state = load_state();
    state.show_thinking_summaries = val;
    save_state(&state);
}

#[derive(Default, Serialize, Deserialize)]
pub struct WorkspaceSession {
    #[serde(default)]
    pub messages: Vec<ChatMessage>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ui_history: Option<serde_json::Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_stats: Option<serde_json::Value>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub active_skills: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning: Option<String>,
}

pub fn load_workspace_session(workspace: &Path) -> WorkspaceSession {
    fs::read_to_string(workspace.join(".rs/session.json"))
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default()
}

pub fn save_workspace_session(workspace: &Path, session: &WorkspaceSession) {
    if let Ok(content) = serde_json::to_string(session) {
        let _ = atomic_write_0600(&workspace.join(".rs/session.json"), &content);
    }
}

pub fn clear_workspace_session(workspace: &Path) {
    let _ = fs::remove_file(workspace.join(".rs/session.json"));
}

pub fn get_auto_compact() -> bool {
    load_state().auto_compact
}

pub fn set_auto_compact(enabled: bool) {
    let mut state = load_state();
    state.auto_compact = enabled;
    save_state(&state);
}

pub fn parse_compact_cmd(raw: &str) -> Option<CompactCmd> {
    let mut parts = raw.split_whitespace();
    let head = parts.next()?;
    if head != "/com" && head != "/compact" {
        return None;
    }
    match parts.next() {
        None => Some(CompactCmd::Now(1)),
        Some("on") | Some("auto") => Some(CompactCmd::AutoOn),
        Some("off") => Some(CompactCmd::AutoOff),
        Some(n) => n.parse::<usize>().ok().map(CompactCmd::Now),
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MilestoneStatus {
    Pending,
    Done,
    Failed,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GoalMilestone {
    pub id: usize,
    pub title: String,
    pub status: MilestoneStatus,
    #[serde(default)]
    pub attempts: u8,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GoalState {
    pub objective: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub verify_cmd: Option<String>,
    #[serde(default)]
    pub milestones: Vec<GoalMilestone>,
    #[serde(default)]
    pub discoveries: Vec<String>,
    #[serde(default)]
    pub paused: bool,
    #[serde(default)]
    pub completed: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GoalCmd {
    Start { objective: String, verify_cmd: Option<String> },
    Resume,
    Status,
    Stop,
    Clear,
}

pub fn goal_file_path(workspace: &Path) -> PathBuf {
    workspace.join(".rs/goal.json")
}

pub fn load_goal_state(workspace: &Path) -> Option<GoalState> {
    fs::read_to_string(goal_file_path(workspace)).ok().and_then(|s| serde_json::from_str(&s).ok())
}

pub fn save_goal_state(workspace: &Path, goal: &GoalState) -> std::io::Result<()> {
    let json =
        serde_json::to_string_pretty(goal).map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
    atomic_write_0600(&goal_file_path(workspace), &json)
}

pub fn clear_goal_state(workspace: &Path) -> std::io::Result<()> {
    match fs::remove_file(goal_file_path(workspace)) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e),
    }
}

fn split_goal_verify(body: &str) -> (String, Option<String>) {
    let lower = body.to_ascii_lowercase();
    for marker in ["| verify:", "--verify ", "verify:"] {
        if let Some(pos) = lower.find(marker) {
            if body.is_char_boundary(pos) && body.is_char_boundary(pos + marker.len()) {
                let obj = body.get(..pos).unwrap_or("").trim().trim_end_matches('|').trim().to_string();
                let cmd = body.get(pos + marker.len()..).unwrap_or("").trim().to_string();
                return (obj, (!cmd.is_empty()).then_some(cmd));
            }
        }
    }
    (body.trim().to_string(), None)
}

pub fn parse_goal_cmd(raw: &str) -> Option<GoalCmd> {
    let trimmed = raw.trim();
    let after = trimmed.strip_prefix("/goal")?;
    if !after.is_empty() && !after.starts_with(char::is_whitespace) {
        return None;
    }
    let arg = after.trim();
    if arg.is_empty() || arg.eq_ignore_ascii_case("status") {
        return Some(GoalCmd::Status);
    }
    if arg.eq_ignore_ascii_case("resume") {
        return Some(GoalCmd::Resume);
    }
    if arg.eq_ignore_ascii_case("stop") || arg.eq_ignore_ascii_case("pause") {
        return Some(GoalCmd::Stop);
    }
    if arg.eq_ignore_ascii_case("clear") || arg.eq_ignore_ascii_case("reset") {
        return Some(GoalCmd::Clear);
    }
    let body = arg
        .strip_prefix("start")
        .filter(|s| s.is_empty() || s.starts_with(char::is_whitespace))
        .map(str::trim)
        .unwrap_or(arg);
    if body.is_empty() {
        return Some(GoalCmd::Status);
    }
    let (objective, verify_cmd) = split_goal_verify(body);
    if objective.is_empty() {
        return Some(GoalCmd::Status);
    }
    Some(GoalCmd::Start { objective, verify_cmd })
}

fn strip_list_prefix(line: &str) -> Option<&str> {
    let t = line.trim();
    if let Some(rest) = t.strip_prefix("- [ ] ").or_else(|| t.strip_prefix("- ")).or_else(|| t.strip_prefix("* ")) {
        return Some(rest.trim());
    }
    let digits = t.bytes().take_while(|b| b.is_ascii_digit()).count();
    if digits > 0 {
        let after = t.get(digits..)?;
        if let Some(rest) = after.strip_prefix(". ").or_else(|| after.strip_prefix(") ")) {
            return Some(rest.trim());
        }
    }
    None
}

pub fn parse_goal_plan(objective: &str, user_verify: Option<String>, raw_reply: &str) -> GoalState {
    let mut detected_verify: Option<String> = None;
    let mut in_milestones = false;
    let mut saw_header = false;
    let mut titles: Vec<String> = Vec::new();

    for line in raw_reply.lines() {
        let t = line.trim();
        let low = t.to_ascii_lowercase();
        if let Some(vrest) = low.strip_prefix("verify:") {
            let v = t.get(t.len().saturating_sub(vrest.len())..).unwrap_or("").trim().trim_matches('`');
            if !v.is_empty()
                && !v.eq_ignore_ascii_case("none")
                && !v.eq_ignore_ascii_case("n/a")
                && !v.eq_ignore_ascii_case("null")
            {
                detected_verify = Some(v.to_string());
            }
            continue;
        }
        if low.starts_with("milestones:") {
            in_milestones = true;
            saw_header = true;
            continue;
        }
        if in_milestones || !saw_header {
            if let Some(item) = strip_list_prefix(t) {
                let clean = item.trim_matches('*').trim();
                if !clean.is_empty() && titles.len() < 8 {
                    titles.push(clean.to_string());
                }
            }
        }
    }

    if titles.is_empty() {
        titles.push(objective.trim().to_string());
    }
    let milestones = titles
        .into_iter()
        .enumerate()
        .map(|(i, title)| GoalMilestone { id: i + 1, title, status: MilestoneStatus::Pending, attempts: 0, note: None })
        .collect();

    GoalState {
        objective: objective.trim().to_string(),
        verify_cmd: user_verify.or(detected_verify),
        milestones,
        discoveries: Vec::new(),
        paused: false,
        completed: false,
    }
}

pub fn build_goal_plan_prompt(objective: &str, user_verify: Option<&str>) -> String {
    let verify_line = match user_verify {
        Some(cmd) => format!("VERIFY command is already fixed to: `{cmd}`"),
        None => "VERIFY: <single test/build command to verify work, or 'none'>".to_string(),
    };
    format!(
        "PLANNING PHASE ONLY (read-only). Do NOT edit or write any files.\n\
         Objective: {objective}\n\
         Inspect at most 1-2 key files if needed, then output strictly:\n\
         {verify_line}\n\
         MILESTONES:\n\
         1. <concrete milestone 1>\n\
         2. <concrete milestone 2>\n\
         (Break into 2-5 implementation/test milestones; final verification runs automatically.)"
    )
}

pub fn build_milestone_prompt(goal: &GoalState, current: &GoalMilestone) -> String {
    let mut out = format!("GOAL: {}\n", goal.objective);
    if let Some(ref cmd) = goal.verify_cmd {
        out.push_str(&format!("VERIFY CMD: {cmd}\n"));
    }
    out.push_str("MILESTONES:\n");
    for m in &goal.milestones {
        let mark = if m.id == current.id {
            ">"
        } else {
            match m.status {
                MilestoneStatus::Done => "x",
                MilestoneStatus::Failed => "!",
                MilestoneStatus::Pending => " ",
            }
        };
        let tag = if m.id == current.id { " (CURRENT)" } else { "" };
        out.push_str(&format!("[{mark}] {}. {}{tag}\n", m.id, m.title));
    }
    if !goal.discoveries.is_empty() {
        out.push_str("DISCOVERIES / DEAD-ENDS:\n");
        let start = goal.discoveries.len().saturating_sub(6);
        for d in goal.discoveries.get(start..).unwrap_or(&[]) {
            out.push_str(&format!("- {d}\n"));
        }
    }
    out.push_str(&format!(
        "CURRENT MILESTONE (#{}): {}\n\
         Complete ONLY this milestone now. If you hit a key constraint or dead-end, \
         include one line 'DISCOVERY: <concise note>' before 'Task complete: <summary>'.",
        current.id, current.title
    ));
    out
}

pub fn extract_discovery_note(reply: &str) -> Option<String> {
    for line in reply.lines() {
        let t = line.trim();
        let low = t.to_ascii_lowercase();
        if let Some(rest) = low.strip_prefix("discovery:") {
            let note = t.get(t.len().saturating_sub(rest.len())..).unwrap_or("").trim();
            if !note.is_empty() {
                return Some(truncate_chars(note, 200));
            }
        }
    }
    None
}

pub fn truncate_chars(s: &str, max_chars: usize) -> String {
    let mut out: String = s.chars().take(max_chars).collect();
    if s.chars().count() > max_chars {
        out.push_str("...");
    }
    out
}

pub fn command_output_succeeded(out: &str) -> bool {
    let t = out.trim_start();
    if t.starts_with("(terminated abnormally)") || t.starts_with("(killed by signal ") {
        return false;
    }
    if let Some(rest) = t.strip_prefix("(exit ") {
        return rest.starts_with("0)") || rest.starts_with("0,");
    }
    true
}

pub fn push_goal_discovery(goal: &mut GoalState, note: String) {
    let clean = truncate_chars(note.trim(), 200);
    if !clean.is_empty() && !goal.discoveries.iter().any(|d| d == &clean) {
        goal.discoveries.push(clean);
        if goal.discoveries.len() > 8 {
            let drop_n = goal.discoveries.len() - 8;
            goal.discoveries.drain(..drop_n);
        }
    }
}

pub fn format_goal_status(goal: &GoalState) -> String {
    let state_lbl = if goal.completed {
        "completed"
    } else if goal.paused {
        "paused"
    } else {
        "active"
    };
    let mut out = format!("**Goal ({state_lbl}):** {}\n", goal.objective);
    if let Some(ref cmd) = goal.verify_cmd {
        out.push_str(&format!("**Verify:** `{cmd}`\n"));
    }
    for m in &goal.milestones {
        let box_s = match m.status {
            MilestoneStatus::Done => "[x]",
            MilestoneStatus::Failed => "[!]",
            MilestoneStatus::Pending => "[ ]",
        };
        let extra = m.note.as_deref().map(|n| format!(" — _{n}_")).unwrap_or_default();
        out.push_str(&format!("- {box_s} {}. {}{extra}\n", m.id, m.title));
    }
    if !goal.discoveries.is_empty() {
        out.push_str("**Discoveries:**\n");
        for d in &goal.discoveries {
            out.push_str(&format!("- {d}\n"));
        }
    }
    out
}

const ARCHIVE_PREFIX: &str = "[Earlier turns archived in .rs/history.md";

fn extract_msg_text(msg: &ChatMessage) -> String {
    if let Some(s) = msg.content.as_str() {
        return s.to_string();
    }
    if let Some(arr) = msg.content.as_array() {
        let parts: Vec<&str> = arr
            .iter()
            .filter_map(|p| {
                if p.get("type").and_then(|t| t.as_str()) == Some("text") {
                    p.get("text").and_then(|t| t.as_str())
                } else {
                    None
                }
            })
            .collect();
        return parts.join("\n");
    }
    String::new()
}

fn estimate_msg_chars(msg: &ChatMessage) -> usize {
    let mut n = extract_msg_text(msg).chars().count();
    if let Some(ref tc) = msg.tool_calls {
        n += tc.to_string().chars().count();
    }
    if let Some(ref r) = msg.reasoning_content {
        n += r.chars().count();
    }
    n
}

fn strip_archive_banner(s: &str) -> &str {
    if s.starts_with(ARCHIVE_PREFIX) {
        s.split_once("]\n\n").map(|(_, rest)| rest).unwrap_or(s)
    } else {
        s
    }
}

fn squeeze_line(s: &str, max_chars: usize) -> String {
    let flat: String = s.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut out: String = flat.chars().take(max_chars).collect();
    if flat.chars().count() > max_chars {
        out.push('…');
    }
    out
}

fn append_turns_history_md(workspace: &Path, turns: &[Vec<ChatMessage>]) {
    if turns.is_empty() {
        return;
    }
    let dir = workspace.join(".rs");
    if fs::create_dir_all(&dir).is_err() {
        return;
    }
    let mut opts = OpenOptions::new();
    opts.create(true).append(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let Ok(mut f) = opts.open(dir.join("history.md")) else {
        return;
    };
    for turn in turns {
        let _ = writeln!(f, "---");
        for msg in turn {
            let raw = extract_msg_text(msg);
            let body = strip_archive_banner(raw.trim()).trim();
            match msg.role.as_str() {
                "user" => {
                    let _ = writeln!(f, "### User\n{}\n", body);
                }
                "assistant" => {
                    if let Some(ref r) = msg.reasoning_content {
                        if !r.trim().is_empty() {
                            let _ =
                                writeln!(f, "<details><summary>Reasoning</summary>\n\n{}\n\n</details>\n", r.trim());
                        }
                    }
                    if !body.is_empty() {
                        let _ = writeln!(f, "### Assistant\n{}\n", body);
                    }
                    if let Some(ref tcs) = msg.tool_calls {
                        if let Some(arr) = tcs.as_array() {
                            let names: Vec<&str> = arr
                                .iter()
                                .filter_map(|tc| {
                                    tc.get("function").and_then(|fn_o| fn_o.get("name")).and_then(|n| n.as_str())
                                })
                                .collect();
                            if !names.is_empty() {
                                let _ = writeln!(f, "> Tool calls: {}\n", names.join(", "));
                            }
                        }
                    }
                }
                "tool" => {
                    let id = msg.tool_call_id.as_deref().unwrap_or("tool");
                    let _ = writeln!(f, "### Tool ({})\n```\n{}\n```\n", id, body);
                }
                other => {
                    let _ = writeln!(f, "### {}\n{}\n", other, body);
                }
            }
        }
    }
}

fn prepend_banner_to_user(msg: &mut ChatMessage, banner: &str) {
    if let Some(s) = msg.content.as_str() {
        let clean = strip_archive_banner(s);
        msg.content = serde_json::Value::String(format!("{}{}", banner, clean));
        return;
    }
    if let Some(arr) = msg.content.as_array_mut() {
        for part in arr.iter_mut() {
            if part.get("type").and_then(|t| t.as_str()) == Some("text") {
                if let Some(t) = part.get("text").and_then(|v| v.as_str()) {
                    let clean = strip_archive_banner(t).to_string();
                    part["text"] = serde_json::Value::String(format!("{}{}", banner, clean));
                    return;
                }
            }
        }
        arr.insert(0, serde_json::json!({ "type": "text", "text": banner.trim_end() }));
    }
}

#[derive(Default)]
struct ArchiveCarry {
    prior_turns: usize,
    goal: Option<String>,
    files: Vec<String>,
    failures: Vec<(String, String)>,
}

fn command_key(cmd: &str) -> String {
    let seg = cmd.rsplit("&&").next().unwrap_or(cmd).rsplit(';').next().unwrap_or(cmd);
    let mut parts = seg.split_whitespace();
    let Some(first) = parts.next() else {
        return String::new();
    };
    if matches!(first, "cargo" | "npm" | "npx" | "pnpm" | "yarn" | "uv" | "pip" | "git" | "python" | "python3") {
        if let Some(second) = parts.next() {
            return format!("{first} {second}");
        }
    }
    first.to_string()
}

fn is_tool_failure(out: &str) -> bool {
    let t = out.trim_start();
    (t.starts_with("(exit ") && !t.starts_with("(exit 0"))
        || t.starts_with("[error]")
        || t.starts_with("[denied]")
        || t.starts_with("(killed")
        || t.starts_with("(terminated")
        || t.starts_with("Command timed out")
        || t.starts_with("Target 'old_str' not found")
        || t.starts_with("File not found:")
}

fn pick_failure_line(out: &str) -> String {
    let mut fallback: Option<&str> = None;
    for raw in out.lines() {
        let l = raw.trim();
        if l.is_empty() {
            continue;
        }
        if fallback.is_none() && !l.starts_with("(exit ") {
            fallback = Some(l);
        }
        let low = l.to_ascii_lowercase();
        if low.contains("failed") || low.contains("error") || low.contains("panicked") || low.contains("traceback") {
            return squeeze_line(l, 90);
        }
    }
    squeeze_line(fallback.unwrap_or(out.trim()), 90)
}

fn push_unique_capped(vec: &mut Vec<String>, item: String, cap: usize) {
    if item.is_empty() {
        return;
    }
    if let Some(pos) = vec.iter().position(|x| x == &item) {
        vec.remove(pos);
    }
    vec.push(item);
    if vec.len() > cap {
        vec.drain(..vec.len() - cap);
    }
}

fn parse_prior_banner(raw: &str) -> ArchiveCarry {
    let mut carry = ArchiveCarry::default();
    if !raw.starts_with(ARCHIVE_PREFIX) {
        return carry;
    }
    let Some((header, _)) = raw.split_once("]\n\n") else {
        return carry;
    };
    let mut t1_fallback: Option<String> = None;
    let mut listed_turns = 0usize;
    let mut older_count = 0usize;

    for line in header.lines().skip(1) {
        let l = line.trim();
        if let Some(g) = l.strip_prefix("- Goal: ") {
            if !g.trim().is_empty() {
                carry.goal = Some(g.trim().to_string());
            }
        } else if let Some(fs) = l.strip_prefix("- Files: ") {
            for p in fs.split(',').map(str::trim).filter(|p| !p.is_empty()) {
                push_unique_capped(&mut carry.files, p.to_string(), 12);
            }
        } else if let Some(errs) = l.strip_prefix("- Open failures: ") {
            for entry in errs.split(" | ").map(str::trim).filter(|e| !e.is_empty()) {
                let key = entry.split(':').next().map(command_key).unwrap_or_default();
                carry.failures.push((key, entry.to_string()));
            }
        } else if let Some(rest) = l.strip_prefix("- (+") {
            if let Some(num_str) = rest.split_whitespace().next() {
                older_count = num_str.parse::<usize>().unwrap_or(0);
            }
        } else if let Some(rest) = l.strip_prefix("- T") {
            listed_turns += 1;
            if t1_fallback.is_none() {
                if let Some((_, body)) = rest.split_once(": ") {
                    let u_part = body.split(" -> ").next().unwrap_or(body).trim();
                    if !u_part.is_empty() {
                        t1_fallback = Some(u_part.to_string());
                    }
                }
            }
        }
    }
    carry.prior_turns = older_count + listed_turns;
    if carry.goal.is_none() {
        carry.goal = t1_fallback;
    }
    carry
}

fn collect_turn_telemetry(turn: &[ChatMessage], carry: &mut ArchiveCarry) {
    let mut call_meta: HashMap<String, (String, serde_json::Value)> = HashMap::new();
    for msg in turn {
        if msg.role == "assistant" {
            if let Some(arr) = msg.tool_calls.as_ref().and_then(|v| v.as_array()) {
                for tc in arr {
                    let id = tc.get("id").and_then(|v| v.as_str()).unwrap_or("").to_string();
                    let name = tc
                        .get("function")
                        .and_then(|f| f.get("name"))
                        .and_then(|n| n.as_str())
                        .unwrap_or("")
                        .to_string();
                    let args = match tc.get("function").and_then(|f| f.get("arguments")) {
                        Some(serde_json::Value::String(s)) => heal_json_args(s),
                        Some(v) if v.is_object() => v.clone(),
                        _ => serde_json::json!({}),
                    };
                    if !id.is_empty() && !name.is_empty() {
                        call_meta.insert(id, (name, args));
                    }
                }
            }
        } else if msg.role == "tool" {
            let out = extract_msg_text(msg);
            let failed = is_tool_failure(&out);
            let id = msg.tool_call_id.as_deref().unwrap_or("");
            if let Some((name, args)) = call_meta.get(id) {
                match name.as_str() {
                    "write_file" | "edit_file" => {
                        if !failed {
                            if let Some(p) = args.get("path").and_then(|v| v.as_str()) {
                                push_unique_capped(&mut carry.files, p.to_string(), 12);
                            }
                        }
                    }
                    "run_command" => {
                        let cmd = args.get("command").and_then(|v| v.as_str()).unwrap_or("");
                        let key = command_key(cmd);
                        if failed {
                            let summary = format!("{}: {}", squeeze_line(cmd, 40), pick_failure_line(&out));
                            carry.failures.retain(|(k, _)| k != &key);
                            carry.failures.push((key, summary));
                            if carry.failures.len() > 3 {
                                carry.failures.drain(..carry.failures.len() - 3);
                            }
                        } else if !key.is_empty() {
                            carry.failures.retain(|(k, _)| k != &key);
                        }
                    }
                    _ if failed => {
                        let summary = format!("{name}: {}", pick_failure_line(&out));
                        carry.failures.retain(|(k, _)| k != name);
                        carry.failures.push((name.clone(), summary));
                        if carry.failures.len() > 3 {
                            carry.failures.drain(..carry.failures.len() - 3);
                        }
                    }
                    _ => {}
                }
            } else if failed {
                let summary = format!("tool: {}", pick_failure_line(&out));
                carry.failures.push((String::new(), summary));
                if carry.failures.len() > 3 {
                    carry.failures.drain(..carry.failures.len() - 3);
                }
            }
        }
    }
}

/// Deterministically keeps `history[0]` (KV prefix) + last `keep_turns` turn groups; archives dropped turns to `.rs/history.md`.
pub fn compact_messages(workspace: Option<&Path>, history: &mut Vec<ChatMessage>, keep_turns: usize) -> usize {
    if history.len() <= 1 {
        return 0;
    }
    let sys = history[0].clone();
    let tail = &history[1..];

    let mut turns: Vec<Vec<ChatMessage>> = Vec::new();
    let mut start = 0;
    for (i, m) in tail.iter().enumerate() {
        if i > 0 && m.role == "user" {
            turns.push(tail[start..i].to_vec());
            start = i;
        }
    }
    turns.push(tail[start..].to_vec());

    if turns.len() <= keep_turns {
        return 0;
    }

    let drop_count = turns.len() - keep_turns;
    let dropped = &turns[..drop_count];
    if let Some(ws) = workspace {
        append_turns_history_md(ws, dropped);
    }

    let mut kept = turns[drop_count..].to_vec();
    for turn in &mut kept {
        for m in turn.iter_mut() {
            m.reasoning_content = None;
        }
    }

    let mut rebuilt = Vec::with_capacity(1 + kept.iter().map(Vec::len).sum::<usize>());
    rebuilt.push(sys);

    if keep_turns > 0 {
        let first_dropped_user =
            dropped.first().and_then(|t| t.iter().find(|m| m.role == "user")).map(extract_msg_text).unwrap_or_default();
        let mut carry = parse_prior_banner(&first_dropped_user);

        for turn in dropped {
            if carry.goal.is_none() {
                let u_raw = turn.iter().find(|m| m.role == "user").map(extract_msg_text).unwrap_or_default();
                let u_sq = squeeze_line(strip_archive_banner(&u_raw), 120);
                if !u_sq.is_empty() {
                    carry.goal = Some(u_sq);
                }
            }
            collect_turn_telemetry(turn, &mut carry);
        }

        // shortcut: cap digest to 8 recent dropped turns; full log lives in .rs/history.md
        let digest_start = dropped.len().saturating_sub(8);
        let older_total = carry.prior_turns + digest_start;
        let mut lines = Vec::new();
        if older_total > 0 {
            if let Some(ref goal) = carry.goal {
                lines.push(format!("- Goal: {}", squeeze_line(goal, 120)));
            }
        }
        if !carry.files.is_empty() {
            lines.push(format!("- Files: {}", carry.files.join(", ")));
        }
        if !carry.failures.is_empty() {
            let errs: Vec<&str> = carry.failures.iter().map(|(_, msg)| msg.as_str()).collect();
            lines.push(format!("- Open failures: {}", errs.join(" | ")));
        }
        if older_total > 0 {
            lines.push(format!("- (+{} older turns in .rs/history.md)", older_total));
        }
        for (idx, turn) in dropped[digest_start..].iter().enumerate() {
            let u_raw = turn.iter().find(|m| m.role == "user").map(extract_msg_text).unwrap_or_default();
            let u_clean = strip_archive_banner(&u_raw);
            let a_raw = turn
                .iter()
                .rev()
                .find(|m| m.role == "assistant" && !m.content_as_str().trim().is_empty())
                .map(extract_msg_text)
                .unwrap_or_default();
            let u = squeeze_line(u_clean, 80);
            let a = squeeze_line(&a_raw, 80);
            let num = carry.prior_turns + digest_start + idx + 1;
            if a.is_empty() {
                lines.push(format!("- T{}: {}", num, u));
            } else {
                lines.push(format!("- T{}: {} -> {}", num, u, a));
            }
        }
        if let Some(first_user) = kept.first_mut().and_then(|t| t.iter_mut().find(|m| m.role == "user")) {
            let banner = format!(
                "{} — use read_file/search_code if exact details are needed:\n{}\n]\n\n",
                ARCHIVE_PREFIX,
                lines.join("\n")
            );
            prepend_banner_to_user(first_user, &banner);
        }
        for turn in kept {
            rebuilt.extend(turn);
        }
    }

    *history = rebuilt;
    drop_count
}

fn should_auto_compact(history: &[ChatMessage], used_tokens: usize, max_ctx: usize) -> bool {
    let max_c = max_ctx.max(1);
    let est_tokens = if used_tokens > 0 {
        used_tokens
    } else {
        let chars: usize = history.iter().map(estimate_msg_chars).sum();
        (chars * 10) / 36
    };
    est_tokens * 4 >= max_c * 3
}

pub fn auto_compact_if_needed(
    workspace: &Path,
    history: &mut Vec<ChatMessage>,
    used_tokens: usize,
    max_ctx: usize,
) -> usize {
    if !get_auto_compact() || !should_auto_compact(history, used_tokens, max_ctx) {
        return 0;
    }
    compact_messages(Some(workspace), history, 2)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_box7_and_compact_defaults() {
        let mut s = AppState::default();
        assert_eq!(s.box_style, 7);
        assert!(s.pad);
        assert_eq!(s.show_thinking_summaries, Some(true));

        apply_box_style(&mut s, 4);
        assert!(!s.pad);
        assert_eq!(s.show_thinking_summaries, None);

        apply_box_style(&mut s, 7);
        assert!(s.pad);
        assert_eq!(s.show_thinking_summaries, Some(true));

        apply_box_style(&mut s, 8);
        assert!(s.pad);
        assert_eq!(s.show_thinking_summaries, Some(true));
    }

    #[test]
    fn test_workspace_session_roundtrip_and_clear() {
        let tmp = std::env::temp_dir().join(format!("rs_agent_sess_{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(&tmp).unwrap();

        assert!(load_workspace_session(&tmp).messages.is_empty());

        let snap = WorkspaceSession {
            messages: vec![ChatMessage::user("hello"), ChatMessage::assistant("hi")],
            active_skills: vec!["ponytail".into()],
            reasoning: Some("250".into()),
            ..Default::default()
        };
        save_workspace_session(&tmp, &snap);
        let loaded = load_workspace_session(&tmp);
        assert_eq!(loaded.messages.len(), 2);
        assert_eq!(loaded.messages[0].content_as_str(), "hello");
        assert_eq!(loaded.active_skills, vec!["ponytail"]);
        assert_eq!(loaded.reasoning.as_deref(), Some("250"));

        clear_workspace_session(&tmp);
        assert!(load_workspace_session(&tmp).messages.is_empty());
        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn test_atomic_write_0600_sets_permissions_and_cleans_tmp() {
        let tmp = std::env::temp_dir().join(format!("rs_agent_atomic_{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        let target = tmp.join("state.json");

        atomic_write_0600(&target, "{\"auto_compact\":true}").unwrap();
        assert_eq!(fs::read_to_string(&target).unwrap(), "{\"auto_compact\":true}");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(&target).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }
        let leftover_tmp =
            fs::read_dir(&tmp).unwrap().flatten().any(|e| e.file_name().to_string_lossy().contains(".tmp."));
        assert!(!leftover_tmp);

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn test_compact_messages_archives_on_prune_and_preserves_pairs() {
        let tmp = std::env::temp_dir().join(format!("rs_agent_compact_{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(&tmp).unwrap();

        let mut t1_asst = ChatMessage::assistant_with_reasoning("", Some("old think".into()));
        t1_asst.tool_calls = Some(serde_json::json!([
            { "id": "c1", "type": "function", "function": { "name": "read_file", "arguments": "{}" } }
        ]));
        let mut hist = vec![
            ChatMessage::system("sys"),
            ChatMessage::user("first"),
            t1_asst,
            ChatMessage::tool_response("c1".into(), "file output".into()),
            ChatMessage::assistant("done1"),
            ChatMessage::user("second"),
            ChatMessage::assistant_with_reasoning("done2", Some("t2".into())),
        ];
        assert!(!tmp.join(".rs/history.md").exists());

        let dropped = compact_messages(Some(&tmp), &mut hist, 1);
        assert_eq!(dropped, 1);
        assert_eq!(hist[0].content_as_str(), "sys");
        assert!(hist[1].content_as_str().starts_with(ARCHIVE_PREFIX));
        assert!(hist[1].content_as_str().ends_with("second"));
        assert!(hist[2].reasoning_content.is_none());

        let md = fs::read_to_string(tmp.join(".rs/history.md")).unwrap();
        assert!(md.contains("first") && md.contains("file output") && md.contains("old think"));

        assert_eq!(compact_messages(Some(&tmp), &mut hist, 0), 1);
        assert_eq!(hist.len(), 1);
        assert_eq!(parse_compact_cmd("/compact"), Some(CompactCmd::Now(1)));
        assert_eq!(parse_compact_cmd("/compact 3"), Some(CompactCmd::Now(3)));
        assert_eq!(parse_compact_cmd("/com off"), Some(CompactCmd::AutoOff));
        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn test_compact_messages_retains_files_failures_and_goal_across_rounds() {
        let tmp = std::env::temp_dir().join(format!("rs_agent_compact_meta_{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(&tmp).unwrap();

        let mut t1_calls = ChatMessage::assistant("");
        t1_calls.tool_calls = Some(serde_json::json!([
            { "id": "w1", "type": "function", "function": { "name": "write_file", "arguments": "{\"path\":\"src/auth.rs\"}" } },
            { "id": "r1", "type": "function", "function": { "name": "run_command", "arguments": "{\"command\":\"cargo test --lib\"}" } }
        ]));
        let mut t2_calls = ChatMessage::assistant("");
        t2_calls.tool_calls = Some(serde_json::json!([
            { "id": "e1", "type": "function", "function": { "name": "edit_file", "arguments": "{\"path\":\"src/missing.rs\"}" } },
            { "id": "r2", "type": "function", "function": { "name": "run_command", "arguments": "{\"command\":\"cargo test\"}" } },
            { "id": "r3", "type": "function", "function": { "name": "run_command", "arguments": "{\"command\":\"cargo clippy\"}" } }
        ]));

        let mut hist = vec![
            ChatMessage::system("sys-kv-prefix"),
            ChatMessage::user("implement auth"),
            t1_calls,
            ChatMessage::tool_response("w1".into(), "✓ File written to src/auth.rs.".into()),
            ChatMessage::tool_response("r1".into(), "(exit 101)\nthread panicked at auth_test".into()),
            ChatMessage::assistant("wrote auth"),
            ChatMessage::user("fix auth test"),
            t2_calls,
            ChatMessage::tool_response("e1".into(), "File not found: 'src/missing.rs'".into()),
            ChatMessage::tool_response("r2".into(), "test result: ok. 2 passed".into()),
            ChatMessage::tool_response("r3".into(), "(exit 1)\nerror: unused variable".into()),
            ChatMessage::assistant("tests pass, clippy failed"),
            ChatMessage::user("continue"),
            ChatMessage::assistant("ready"),
        ];

        assert_eq!(compact_messages(Some(&tmp), &mut hist, 1), 2);
        assert_eq!(hist[0].content_as_str(), "sys-kv-prefix");
        let banner1 = hist[1].content_as_str();
        assert!(banner1.contains("- Files: src/auth.rs"));
        assert!(!banner1.contains("src/missing.rs"));
        assert!(banner1.contains("cargo clippy: error: unused variable"));
        assert!(!banner1.contains("auth_test"));

        // Second compaction round must preserve Goal, Files, Open failures, and turn numbering
        hist.push(ChatMessage::user("wrap up"));
        hist.push(ChatMessage::assistant("done"));
        assert_eq!(compact_messages(Some(&tmp), &mut hist, 1), 1);
        assert_eq!(hist[0].content_as_str(), "sys-kv-prefix");
        let banner2 = hist[1].content_as_str();
        assert!(banner2.contains("- Goal: implement auth"));
        assert!(banner2.contains("- Files: src/auth.rs"));
        assert!(banner2.contains("cargo clippy: error: unused variable"));
        assert!(banner2.contains("- (+2 older turns in .rs/history.md)"));
        assert!(banner2.contains("- T3: continue -> ready"));
        assert!(banner2.ends_with("wrap up"));

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn test_should_auto_compact_counts_tool_calls_when_used_tokens_zero() {
        let mut msg = ChatMessage::assistant("");
        msg.tool_calls = Some(serde_json::json!([
            { "id": "w1", "type": "function", "function": { "name": "write_file", "arguments": "x".repeat(6000) } }
        ]));
        let hist = vec![ChatMessage::system("sys"), ChatMessage::user("write big file"), msg];
        assert!(should_auto_compact(&hist, 0, 2000));
        assert!(!should_auto_compact(&hist, 0, 10_000));
    }
}

#[cfg(test)]
mod history_perm_tests {
    use super::*;

    #[cfg(unix)]
    #[test]
    fn history_md_is_created_0600() {
        use std::os::unix::fs::PermissionsExt;
        let d = std::env::temp_dir().join(format!("rb_hist_{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        append_turns_history_md(&d, &[vec![ChatMessage::user("hi")]]);
        let mode = fs::metadata(d.join(".rs/history.md")).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
        let _ = fs::remove_dir_all(&d);
    }
}

#[cfg(test)]
mod goal_tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn parse_goal_cmd_variants() {
        assert_eq!(parse_goal_cmd("/goal"), Some(GoalCmd::Status));
        assert_eq!(parse_goal_cmd("/goal status"), Some(GoalCmd::Status));
        assert_eq!(parse_goal_cmd("/goal resume"), Some(GoalCmd::Resume));
        assert_eq!(parse_goal_cmd("/goal stop"), Some(GoalCmd::Stop));
        assert_eq!(parse_goal_cmd("/goal clear"), Some(GoalCmd::Clear));
        assert_eq!(parse_goal_cmd("/goals"), None);
        assert_eq!(
            parse_goal_cmd("/goal start Refactor auth | verify: cargo test"),
            Some(GoalCmd::Start { objective: "Refactor auth".into(), verify_cmd: Some("cargo test".into()) })
        );
        assert_eq!(
            parse_goal_cmd("/goal Add tests"),
            Some(GoalCmd::Start { objective: "Add tests".into(), verify_cmd: None })
        );
    }

    #[test]
    fn parse_goal_plan_extracts_and_falls_back() {
        let g =
            parse_goal_plan("Ship feature", None, "VERIFY: `cargo test`\nMILESTONES:\n1. Add types\n2. Wire loop\n");
        assert_eq!(g.verify_cmd.as_deref(), Some("cargo test"));
        assert_eq!(g.milestones.len(), 2);
        assert_eq!(g.milestones[0].title, "Add types");

        let fallback = parse_goal_plan("Fix bug", Some("pytest".into()), "No list here");
        assert_eq!(fallback.verify_cmd.as_deref(), Some("pytest"));
        assert_eq!(fallback.milestones.len(), 1);
        assert_eq!(fallback.milestones[0].title, "Fix bug");
    }

    #[test]
    fn goal_state_roundtrip_0600_and_helpers() {
        let dir = std::env::temp_dir().join(format!("railbot_goal_t_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();

        let mut g = parse_goal_plan("Migrate", Some("cargo check".into()), "1. Step one\n2. Step two");
        push_goal_discovery(&mut g, "Old API removed".into());
        save_goal_state(&dir, &g).unwrap();

        let mode = fs::metadata(goal_file_path(&dir)).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);

        let loaded = load_goal_state(&dir).unwrap();
        assert_eq!(loaded.milestones.len(), 2);
        assert_eq!(loaded.discoveries, vec!["Old API removed"]);
        assert!(build_milestone_prompt(&loaded, &loaded.milestones[0]).contains("Old API removed"));

        clear_goal_state(&dir).unwrap();
        assert!(load_goal_state(&dir).is_none());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn command_output_exit_detection() {
        assert!(command_output_succeeded("(exit 0, no output)"));
        assert!(command_output_succeeded("test result: ok."));
        assert!(!command_output_succeeded("(exit 1)\nerror"));
        assert!(!command_output_succeeded("(killed by signal 9)\nout"));
        assert!(!command_output_succeeded("(terminated abnormally)\nout"));
    }

    #[test]
    fn discovery_extraction_works() {
        let r = "DISCOVERY: needs cargo fmt\nTask complete: updated state";
        assert_eq!(extract_discovery_note(r).as_deref(), Some("needs cargo fmt"));
        assert_eq!(extract_discovery_note("Task complete: ok"), None);
    }
}
