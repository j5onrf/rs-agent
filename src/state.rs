use crate::client::ChatMessage;
use serde::{Deserialize, Serialize};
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

fn get_state_path() -> PathBuf {
    dirs::home_dir().map(|h| h.join(".config/rs-agent/state.json")).unwrap_or_else(|| PathBuf::from("state.json"))
}

fn load_state() -> AppState {
    let path = get_state_path();
    fs::read_to_string(path).ok().and_then(|c| serde_json::from_str(&c).ok()).unwrap_or_default()
}

fn save_state(state: &AppState) {
    let path = get_state_path();
    if let Some(parent) = path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    if let Ok(content) = serde_json::to_string_pretty(state) {
        let _ = fs::write(path, content);
    }
}

pub fn get_box_style() -> usize {
    let style = load_state().box_style;
    if (1..=8).contains(&style) {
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
    let dir = workspace.join(".rs");
    if fs::create_dir_all(&dir).is_err() {
        return;
    }
    let Ok(content) = serde_json::to_string(session) else {
        return;
    };
    let final_path = dir.join("session.json");
    let tmp_path = dir.join(format!("session.json.tmp.{}", std::process::id()));
    if fs::write(&tmp_path, content).is_err() {
        return;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(&tmp_path, fs::Permissions::from_mode(0o600));
    }
    let _ = fs::rename(&tmp_path, &final_path);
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
    let mut parts = raw.trim().split_whitespace();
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
    let Ok(mut f) = OpenOptions::new().create(true).append(true).open(dir.join("history.md")) else {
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
                            let _ = writeln!(f, "<details><summary>Reasoning</summary>\n\n{}\n\n</details>\n", r.trim());
                        }
                    }
                    if !body.is_empty() {
                        let _ = writeln!(f, "### Assistant\n{}\n", body);
                    }
                    if let Some(ref tcs) = msg.tool_calls {
                        if let Some(arr) = tcs.as_array() {
                            let names: Vec<&str> = arr
                                .iter()
                                .filter_map(|tc| tc.get("function").and_then(|fn_o| fn_o.get("name")).and_then(|n| n.as_str()))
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
        // shortcut: cap digest to 8 recent dropped turns; full log lives in .rs/history.md
        let digest_start = dropped.len().saturating_sub(8);
        let mut lines = Vec::new();
        if digest_start > 0 {
            lines.push(format!("- (+{} older turns in .rs/history.md)", digest_start));
        }
        for (idx, turn) in dropped[digest_start..].iter().enumerate() {
            let u_raw = turn
                .iter()
                .find(|m| m.role == "user")
                .map(extract_msg_text)
                .unwrap_or_default();
            let u_clean = strip_archive_banner(&u_raw);
            let a_raw = turn
                .iter()
                .rev()
                .find(|m| m.role == "assistant" && !m.content_as_str().trim().is_empty())
                .map(extract_msg_text)
                .unwrap_or_default();
            let u = squeeze_line(u_clean, 80);
            let a = squeeze_line(&a_raw, 80);
            let num = digest_start + idx + 1;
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

pub fn auto_compact_if_needed(
    workspace: &Path,
    history: &mut Vec<ChatMessage>,
    used_tokens: usize,
    max_ctx: usize,
) -> usize {
    if !get_auto_compact() {
        return 0;
    }
    let max_c = max_ctx.max(1);
    let est_tokens = if used_tokens > 0 {
        used_tokens
    } else {
        let chars: usize = history.iter().map(|m| extract_msg_text(m).chars().count()).sum();
        (chars * 10) / 36
    };
    if est_tokens * 4 >= max_c * 3 {
        compact_messages(Some(workspace), history, 2)
    } else {
        0
    }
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
}
