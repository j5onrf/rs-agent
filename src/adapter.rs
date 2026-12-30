fn parse_gutter_line(raw_line: &str) -> Option<(usize, char, usize, &str)> {
    let line = raw_line.strip_suffix('\r').unwrap_or(raw_line);
    let trimmed_start = line.trim_start();
    let leading_ws = line.len() - trimmed_start.len();
    let pos = trimmed_start.find([':', '|'])?;
    let delim = trimmed_start.as_bytes()[pos] as char;
    let prefix = trimmed_start[..pos].trim();
    if prefix.is_empty() || prefix.len() > 6 || !prefix.chars().all(|c| c.is_ascii_digit()) {
        return None;
    }
    let num = prefix.parse::<usize>().ok()?;
    let rest_slice = &trimmed_start[pos + 1..];
    if !rest_slice.starts_with([' ', '\t']) {
        return None;
    }
    let rest = rest_slice.strip_prefix([' ', '\t']).unwrap_or(rest_slice);
    Some((num, delim, leading_ws, rest))
}

fn looks_like_code_literal_line(delim: char, leading_ws: usize, rest: &str) -> bool {
    // Indented file lines copied after a gutter keep leading spaces inside `rest`
    if rest.starts_with([' ', '\t']) {
        return false;
    }
    let t = rest.trim();
    if delim == '|' {
        return t.contains("=>")
            || (t.starts_with(|c: char| c.is_ascii_digit() || c == '_')
                && (t.ends_with(',') || t.ends_with(';') || !t.contains(' ')));
    }
    let starts_with_val = t.starts_with(['"', '\'', '[', '{'])
        || t.starts_with(|c: char| c.is_ascii_digit())
        || matches!(t.trim_end_matches(','), "true" | "false" | "null" | "None" | "True" | "False");
    let no_inner_kv = !t.contains(": ");
    (starts_with_val && t.ends_with(',') && no_inner_kv)
        || (leading_ws > 0 && (starts_with_val || t.ends_with(',')) && no_inner_kv)
}

fn strip_line_gutters_if_changed(text: &str) -> Option<String> {
    // Fast-path: no colons or pipes avoids line parsing and allocation
    if !text.contains([':', '|']) {
        return None;
    }

    let segments: Vec<&str> = text.split_inclusive('\n').collect();
    let mut non_empty_count = 0usize;
    let mut parsed_count = 0usize;
    let mut expected_delim: Option<char> = None;
    let mut prev_num: Option<usize> = None;

    for &seg in &segments {
        let line = seg.strip_suffix('\n').unwrap_or(seg);
        let line = line.strip_suffix('\r').unwrap_or(line);
        if line.trim().is_empty() {
            continue;
        }
        non_empty_count += 1;
        let (num, delim, leading_ws, rest) = parse_gutter_line(line)?;
        if looks_like_code_literal_line(delim, leading_ws, rest) {
            return None;
        }
        if let Some(d) = expected_delim {
            if d != delim {
                return None;
            }
        } else {
            expected_delim = Some(delim);
        }
        if let Some(prev) = prev_num {
            if num <= prev {
                return None;
            }
        }
        prev_num = Some(num);
        parsed_count += 1;
    }

    if parsed_count == 0 || parsed_count != non_empty_count {
        return None;
    }

    let mut out = String::with_capacity(text.len());
    for &seg in &segments {
        let (body, ending) = if let Some(b) = seg.strip_suffix("\r\n") {
            (b, "\r\n")
        } else if let Some(b) = seg.strip_suffix('\n') {
            (b, "\n")
        } else {
            (seg, "")
        };
        if body.trim().is_empty() {
            out.push_str(seg);
        } else if let Some((_, _, _, rest)) = parse_gutter_line(body) {
            out.push_str(rest);
            out.push_str(ending);
        } else {
            out.push_str(seg);
        }
    }
    Some(out)
}

/// Strips copied line gutters (e.g. "12: ", " 42 | ") while preserving timestamps (12:30:00) and code literals.
pub fn strip_line_gutters(text: &str) -> String {
    strip_line_gutters_if_changed(text).unwrap_or_else(|| text.to_string())
}

#[inline]
fn trim_trailing_comma(s: &mut String) {
    let trimmed_len = s.trim_end().len();
    s.truncate(trimmed_len);
    if s.ends_with(',') {
        s.pop();
    }
}

#[inline]
fn alias_to_canonical(key: &str) -> Option<&'static str> {
    match key {
        "filepath" | "file_path" | "filePath" | "filename" | "file" | "target_file" | "source_file" | "search_path"
        | "dir" | "directory" | "folder" => Some("path"),
        "text" | "code" | "body" | "source" | "contents" => Some("content"),
        "cmd" | "shell" | "exec" | "script" | "run" => Some("command"),
        "query" | "regex" | "regex_pattern" | "search" | "find" => Some("pattern"),
        "old" | "old_text" | "oldText" | "old_string" | "oldString" | "oldStr" | "search_str" => Some("old_str"),
        "replace" | "new" | "new_text" | "newText" | "new_string" | "newString" | "newStr" | "replacement"
        | "replace_str" => Some("new_str"),
        "force" => Some("overwrite"),
        "start_line" | "startLine" | "from_line" => Some("line_start"),
        "end_line" | "endLine" | "to_line" => Some("line_end"),
        "task" | "objective" | "prompt" | "instruction" => Some("goal"),
        _ => None,
    }
}

fn normalize_params_inner(map: &mut serde_json::Map<String, serde_json::Value>) -> bool {
    let mut dirty = false;

    // Single O(keys) scan — zero allocations on canonical Qwen4 tool calls
    let mut pending: Vec<(String, &'static str)> = Vec::new();
    for key in map.keys() {
        if let Some(canonical) = alias_to_canonical(key) {
            pending.push((key.clone(), canonical));
        }
    }
    for (alias, canonical) in pending {
        if let Some(val) = map.remove(&alias) {
            dirty = true;
            if val.is_null() {
                continue;
            }
            let needs_canonical = match map.get(canonical) {
                None | Some(serde_json::Value::Null) => true,
                Some(serde_json::Value::String(s)) => s.is_empty(),
                _ => false,
            };
            if needs_canonical {
                map.insert(canonical.to_string(), val);
            }
        }
    }

    // Coerce string/numeric booleans for overwrite ("true", "1", "yes")
    if let Some(v) = map.get("overwrite") {
        let normalized_bool = match v {
            serde_json::Value::Bool(_) => None,
            serde_json::Value::String(s) => match s.trim().to_ascii_lowercase().as_str() {
                "true" | "1" | "yes" => Some(true),
                "false" | "0" | "no" => Some(false),
                _ => None,
            },
            serde_json::Value::Number(n) => Some(n.as_i64() == Some(1)),
            _ => None,
        };
        if let Some(b) = normalized_bool {
            map.insert("overwrite".to_string(), serde_json::Value::Bool(b));
            dirty = true;
        }
    }

    // Coerce stringified line numbers (e.g. "1", "-40") for read_file
    for key in ["line_start", "line_end", "tail"] {
        if let Some(serde_json::Value::String(s)) = map.get(key) {
            if let Ok(n) = s.trim().parse::<i64>() {
                map.insert(key.to_string(), serde_json::Value::Number(n.into()));
                dirty = true;
            }
        }
    }

    // Heal container path hallucinations without corrupting real repo subdirs or system boundary probes
    const PRESERVED_ROOTS: &[&str] =
        &["/tmp", "/home", "/dev", "/etc", "/usr", "/var", "/bin", "/sbin", "/opt", "/root", "/boot", "/sys", "/proc"];
    if let Some(serde_json::Value::String(p)) = map.get_mut("path") {
        let mut s = p.trim();
        if matches!(s, "/workspace" | "/workspace/" | "/app" | "/app/" | "/project" | "/project/") {
            s = ".";
        } else {
            for prefix in &["/workspace/", "/app/", "/project/"] {
                if let Some(stripped) = s.strip_prefix(prefix) {
                    s = stripped;
                    break;
                }
            }
            if s.starts_with('/')
                && !PRESERVED_ROOTS
                    .iter()
                    .any(|r| s == *r || s.strip_prefix(r).is_some_and(|rest| rest.starts_with('/')))
            {
                s = s.trim_start_matches('/');
            }
        }
        if s != p.as_str() {
            *p = s.to_string();
            dirty = true;
        }
    }

    if let Some(serde_json::Value::String(s)) = map.get_mut("old_str") {
        if let Some(stripped) = strip_line_gutters_if_changed(s) {
            *s = stripped;
            dirty = true;
        }
    }
    if let Some(serde_json::Value::String(s)) = map.get_mut("new_str") {
        if let Some(stripped) = strip_line_gutters_if_changed(s) {
            *s = stripped;
            dirty = true;
        }
    }

    dirty
}

pub fn normalize_params(map: &mut serde_json::Map<String, serde_json::Value>) {
    let _ = normalize_params_inner(map);
}

fn strip_outer_wrapper(mut s: &str) -> &str {
    s = s.trim();
    if let Some(after_fence) = s.strip_prefix("```") {
        if let Some(nl) = after_fence.find('\n') {
            s = &after_fence[nl + 1..];
        } else if let Some(start) = after_fence.find(['{', '[']) {
            s = &after_fence[start..];
        } else {
            s = after_fence;
        }
        if let Some(last_fence) = s.rfind("```") {
            if s[last_fence + 3..].trim().is_empty() {
                s = &s[..last_fence];
            }
        }
        return s.trim();
    }
    if !s.starts_with(['{', '[', '"', '\'']) {
        if let Some(start) = s.find(['{', '[']) {
            s = &s[start..];
        }
    }
    s.trim()
}

fn is_valid_unicode_escape(rest: &str) -> bool {
    let mut chars = rest.chars();
    for _ in 0..4 {
        match chars.next() {
            Some(c) if c.is_ascii_hexdigit() => {}
            _ => return false,
        }
    }
    true
}

fn looks_like_object_key_start(s: &str, allow_single: bool) -> bool {
    let mut chars = s.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    if first == '"' || (allow_single && first == '\'') {
        let mut esc = false;
        let mut closed = false;
        for ch in chars.by_ref() {
            if esc {
                esc = false;
            } else if ch == '\\' {
                esc = true;
            } else if ch == first {
                closed = true;
                break;
            } else if matches!(ch, '\n' | '\r') {
                return false;
            }
        }
        return closed && chars.find(|c| !c.is_ascii_whitespace()) == Some(':');
    }
    if first.is_ascii_alphabetic() || first == '_' {
        let tail = s.trim_start_matches(|c: char| c.is_ascii_alphanumeric() || c == '_' || c == '-');
        return tail.trim_start().starts_with(':');
    }
    false
}

fn is_likely_closing_quote(rest: &str, stack: &[char], is_key_str: bool, allow_single: bool) -> bool {
    let after = rest.trim_start();
    let Some(next) = after.chars().next() else {
        return true;
    };
    if is_key_str {
        return next == ':';
    }
    match stack.last() {
        Some('}') => match next {
            ',' => {
                let after_comma = after[1..].trim_start();
                after_comma.is_empty()
                    || after_comma.starts_with('}')
                    || looks_like_object_key_start(after_comma, allow_single)
            }
            '}' => {
                if stack.len() == 1 {
                    let after_brace = after[1..].trim_start();
                    after_brace.is_empty()
                        || after_brace.starts_with("```")
                        || after_brace.starts_with("</")
                        || after_brace.starts_with('{')
                        || after_brace.starts_with('}')
                } else {
                    true
                }
            }
            _ => false,
        },
        Some(']') => match next {
            ']' => true,
            ',' => {
                let after_comma = after[1..].trim_start();
                after_comma.is_empty()
                    || after_comma.starts_with(']')
                    || matches!(
                        after_comma.chars().next(),
                        Some('"' | '\'' | '{' | '[' | '-' | '0'..='9' | 't' | 'f' | 'n' | 'T' | 'F' | 'N')
                    )
            }
            _ => false,
        },
        _ => true,
    }
}

fn push_escaped_str_char(out: &mut String, ch: char) {
    match ch {
        '\n' => out.push_str("\\n"),
        '\r' => out.push_str("\\r"),
        '\t' => out.push_str("\\t"),
        '\x08' => out.push_str("\\b"),
        '\x0c' => out.push_str("\\f"),
        c if (c as u32) < 0x20 => {
            let _ = std::fmt::Write::write_fmt(out, format_args!("\\u{:04x}", c as u32));
        }
        _ => out.push(ch),
    }
}

fn repair_json_pass(s: &str, allow_single: bool, heal_inner_quotes: bool) -> Option<serde_json::Value> {
    let mut balanced = String::with_capacity(s.len() + 16);
    let mut in_str: Option<char> = None;
    let mut escape = false;
    let mut stack: Vec<char> = Vec::new();
    let mut saw_root = false;
    let mut expecting_key = false;
    let mut is_key_str = false;
    let mut just_finished_key = false;

    let mut iter = s.char_indices().peekable();
    while let Some((idx, ch)) = iter.next() {
        if let Some(delim) = in_str {
            if escape {
                escape = false;
                if delim == '\'' && ch == '\'' {
                    balanced.push('\'');
                } else if matches!(ch, '"' | '\\' | '/' | 'b' | 'f' | 'n' | 'r' | 't') {
                    balanced.push('\\');
                    balanced.push(ch);
                } else if ch == 'u' && is_valid_unicode_escape(&s[idx + ch.len_utf8()..]) {
                    balanced.push_str("\\u");
                } else {
                    // Escape invalid JSON escapes (e.g. regex \d, \s, \w, or Windows paths) as literal backslash
                    balanced.push_str("\\\\");
                    push_escaped_str_char(&mut balanced, ch);
                }
                continue;
            }
            if ch == '\\' {
                escape = true;
                continue;
            }
            if ch == delim {
                let rest = &s[idx + ch.len_utf8()..];
                if heal_inner_quotes && !is_likely_closing_quote(rest, &stack, is_key_str, allow_single) {
                    if delim == '"' {
                        balanced.push_str("\\\"");
                    } else {
                        balanced.push('\'');
                    }
                    continue;
                }
                in_str = None;
                just_finished_key = is_key_str;
                is_key_str = false;
                balanced.push('"');
                continue;
            }
            if delim == '\'' && ch == '"' {
                balanced.push_str("\\\"");
                continue;
            }
            push_escaped_str_char(&mut balanced, ch);
            continue;
        }

        match ch {
            '"' => {
                in_str = Some('"');
                is_key_str = expecting_key;
                expecting_key = false;
                just_finished_key = false;
                balanced.push('"');
            }
            '\'' if allow_single => {
                in_str = Some('\'');
                is_key_str = expecting_key;
                expecting_key = false;
                just_finished_key = false;
                balanced.push('"');
            }
            '{' => {
                saw_root = true;
                stack.push('}');
                expecting_key = true;
                just_finished_key = false;
                balanced.push('{');
            }
            '[' => {
                saw_root = true;
                stack.push(']');
                expecting_key = false;
                just_finished_key = false;
                balanced.push('[');
            }
            '}' | ']' => {
                trim_trailing_comma(&mut balanced);
                if ch == '}' {
                    if just_finished_key {
                        balanced.push_str(":null");
                        just_finished_key = false;
                    } else if balanced.trim_end().ends_with(':') {
                        balanced.push_str("null");
                    }
                }
                if stack.last() == Some(&ch) {
                    stack.pop();
                    balanced.push(ch);
                    expecting_key = false;
                    if saw_root && stack.is_empty() {
                        break;
                    }
                }
            }
            ',' => {
                let tail = balanced.trim_end();
                if !tail.ends_with(['{', '[', ',', ':']) {
                    balanced.push(',');
                }
                expecting_key = stack.last() == Some(&'}');
                just_finished_key = false;
            }
            ':' => {
                expecting_key = false;
                just_finished_key = false;
                balanced.push(':');
            }
            c if c.is_ascii_alphabetic() || c == '_' => {
                let start = idx;
                let mut end = idx + c.len_utf8();
                while let Some(&(next_idx, next_ch)) = iter.peek() {
                    if next_ch.is_ascii_alphanumeric() || next_ch == '_' || next_ch == '-' {
                        end = next_idx + next_ch.len_utf8();
                        iter.next();
                    } else {
                        break;
                    }
                }
                let ident = &s[start..end];
                if expecting_key && s[end..].trim_start().starts_with(':') {
                    balanced.push('"');
                    balanced.push_str(ident);
                    balanced.push('"');
                    expecting_key = false;
                    just_finished_key = true;
                } else {
                    just_finished_key = false;
                    match ident {
                        "True" => balanced.push_str("true"),
                        "False" => balanced.push_str("false"),
                        "None" => balanced.push_str("null"),
                        _ => balanced.push_str(ident),
                    }
                }
            }
            _ => {
                if !ch.is_ascii_whitespace() {
                    expecting_key = false;
                    just_finished_key = false;
                }
                balanced.push(ch);
            }
        }
    }

    if in_str.is_some() {
        if escape {
            // Emit valid JSON "\\" for a dangling trailing backslash at EOF
            balanced.push_str("\\\\");
        }
        balanced.push('"');
        just_finished_key = is_key_str;
    }

    trim_trailing_comma(&mut balanced);
    if just_finished_key {
        balanced.push_str(":null");
    } else if balanced.trim_end().ends_with(':') {
        balanced.push_str("null");
    }

    while let Some(close_delim) = stack.pop() {
        trim_trailing_comma(&mut balanced);
        if close_delim == '}' && balanced.trim_end().ends_with(':') {
            balanced.push_str("null");
        }
        balanced.push(close_delim);
    }

    serde_json::from_str::<serde_json::Value>(&balanced).ok()
}

fn unwrap_json_string_tracked(v: serde_json::Value, depth: u8) -> (serde_json::Value, bool) {
    if depth < 2 {
        if let serde_json::Value::String(ref inner) = v {
            let t = inner.trim();
            if t.starts_with('{') || t.starts_with('[') || t.starts_with("```") {
                let (decoded, _) = heal_json_args_tracked(t, depth + 1);
                if decoded.is_object() || decoded.is_array() {
                    return (decoded, true);
                }
            }
        }
    }
    (v, false)
}

fn heal_json_args_tracked(raw_args: &str, depth: u8) -> (serde_json::Value, bool) {
    let trimmed = raw_args.trim();
    if trimmed.is_empty() {
        return (serde_json::json!({}), true);
    }

    if let Ok(v) = serde_json::from_str::<serde_json::Value>(trimmed) {
        return unwrap_json_string_tracked(v, depth);
    }

    let s = strip_outer_wrapper(trimmed);
    if let Ok(v) = serde_json::from_str::<serde_json::Value>(s) {
        let (unwrapped, _) = unwrap_json_string_tracked(v, depth);
        return (unwrapped, true);
    }

    if let Some(v) = repair_json_pass(s, false, false) {
        let (unwrapped, _) = unwrap_json_string_tracked(v, depth);
        return (unwrapped, true);
    }
    if let Some(v) = repair_json_pass(s, false, true) {
        let (unwrapped, _) = unwrap_json_string_tracked(v, depth);
        return (unwrapped, true);
    }
    if s.contains('\'') {
        if let Some(v) = repair_json_pass(s, true, true) {
            let (unwrapped, _) = unwrap_json_string_tracked(v, depth);
            return (unwrapped, true);
        }
    }

    (serde_json::json!({}), true)
}

pub fn heal_json_args(raw_args: &str) -> serde_json::Value {
    heal_json_args_tracked(raw_args, 0).0
}

pub fn repair_tool_args(fn_name: &str, raw_args: &str) -> String {
    let (mut val, healed) = heal_json_args_tracked(raw_args, 0);
    // Preserve MCP tool schemas verbatim; only normalize built-in tools
    let normalized =
        if !fn_name.starts_with("mcp_") { val.as_object_mut().is_some_and(normalize_params_inner) } else { false };
    if !healed && !normalized {
        return raw_args.to_string();
    }
    serde_json::to_string(&val).unwrap_or_else(|_| raw_args.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_strip_line_gutters_preserves_timestamps_and_strips_gutters() {
        let input = "12: fn test() {\n13:     let time = \"12:30:00\";\n14: }\n";
        assert_eq!(strip_line_gutters(input), "fn test() {\n    let time = \"12:30:00\";\n}\n");
    }

    #[test]
    fn test_strip_line_gutters_fast_path_when_clean() {
        let input = "fn hello() -> i32 {\n    42\n}\n";
        assert_eq!(strip_line_gutters(input), input);
        assert!(strip_line_gutters_if_changed(input).is_none());
    }

    #[test]
    fn test_strip_line_gutters_protects_dicts_match_arms_and_preserves_crlf() {
        let py_dict = "statuses = {\n    200: \"OK\",\n    404: \"Not Found\",\n}\n";
        assert_eq!(strip_line_gutters(py_dict), py_dict);

        let standalone_dict = "    1: \"one\",\n    2: \"two\",\n";
        assert_eq!(strip_line_gutters(standalone_dict), standalone_dict);

        let rust_match = "match x {\n    1 | 2 => \"small\",\n    _ => \"big\",\n}\n";
        assert_eq!(strip_line_gutters(rust_match), rust_match);

        let pipe_gutter = " 9 | fn a() {\n 10 |     42\n 11 | }\n";
        assert_eq!(strip_line_gutters(pipe_gutter), "fn a() {\n    42\n}\n");

        assert_eq!(strip_line_gutters("12: a\r\n13: b\r\n"), "a\r\nb\r\n");
        assert_eq!(strip_line_gutters("12: a\n\n"), "a\n\n");
    }

    #[test]
    fn test_normalize_params_cleans_aliases_and_handles_empty_canonical() {
        let mut map = serde_json::Map::new();
        map.insert("path".to_string(), serde_json::Value::String("".to_string()));
        map.insert("filepath".to_string(), serde_json::Value::String("/workspace/src/lib.rs".to_string()));
        map.insert("force".to_string(), serde_json::Value::String("true".to_string()));

        normalize_params(&mut map);
        assert!(!map.contains_key("filepath"));
        assert_eq!(map["path"], "src/lib.rs");
        assert_eq!(map["overwrite"], true);
    }

    #[test]
    fn test_normalize_params_preserves_real_subdirs_and_system_roots() {
        let mut map = serde_json::Map::new();
        map.insert("path".to_string(), serde_json::Value::String("app/page.tsx".to_string()));
        normalize_params(&mut map);
        assert_eq!(map["path"], "app/page.tsx");

        let mut sys_map = serde_json::Map::new();
        sys_map.insert("path".to_string(), serde_json::Value::String("/etc/passwd".to_string()));
        normalize_params(&mut sys_map);
        assert_eq!(sys_map["path"], "/etc/passwd");
    }

    #[test]
    fn test_normalize_params_and_repair_tool_args_slm_aliases_and_mcp_guard() {
        let mut map = serde_json::Map::new();
        map.insert("old_string".to_string(), serde_json::json!("a"));
        map.insert("new_string".to_string(), serde_json::json!("b"));
        map.insert("start_line".to_string(), serde_json::json!("10"));
        map.insert("end_line".to_string(), serde_json::json!("25"));
        map.insert("path".to_string(), serde_json::json!("/workspace"));
        normalize_params(&mut map);
        assert_eq!(map["old_str"], "a");
        assert_eq!(map["new_str"], "b");
        assert_eq!(map["line_start"], 10);
        assert_eq!(map["line_end"], 25);
        assert_eq!(map["path"], ".");

        let mut tail_map = serde_json::Map::new();
        tail_map.insert("path".to_string(), serde_json::json!(" src/lib.rs "));
        tail_map.insert("line_start".to_string(), serde_json::json!("-40"));
        normalize_params(&mut tail_map);
        assert_eq!(tail_map["path"], "src/lib.rs");
        assert_eq!(tail_map["line_start"], -40);

        let mcp_repaired = repair_tool_args("mcp_photocraft_text", r#"{"text":"hi","query":"foo",}"#);
        let mcp_val: serde_json::Value = serde_json::from_str(&mcp_repaired).unwrap();
        assert_eq!(mcp_val["text"], "hi");
        assert_eq!(mcp_val["query"], "foo");
        assert!(mcp_val.get("content").is_none());

        let pi_repaired = repair_tool_args("edit_file", r#"{"path":"a.rs","oldText":"x","newText":"y"}"#);
        let pi_val: serde_json::Value = serde_json::from_str(&pi_repaired).unwrap();
        assert_eq!(pi_val["old_str"], "x");
        assert_eq!(pi_val["new_str"], "y");

        // OpenCode camelCase aliases (filePath, oldString, newString) + startLine/endLine/contents
        let oc_repaired =
            repair_tool_args("edit_file", r#"{"filePath":"src/main.rs","oldString":"foo","newString":"bar"}"#);
        let oc_val: serde_json::Value = serde_json::from_str(&oc_repaired).unwrap();
        assert_eq!(oc_val["path"], "src/main.rs");
        assert_eq!(oc_val["old_str"], "foo");
        assert_eq!(oc_val["new_str"], "bar");

        let wr_repaired = repair_tool_args(
            "write_file",
            r#"{"filePath":"out.txt","contents":"hello","startLine":"1","endLine":"5"}"#,
        );
        let wr_val: serde_json::Value = serde_json::from_str(&wr_repaired).unwrap();
        assert_eq!(wr_val["path"], "out.txt");
        assert_eq!(wr_val["content"], "hello");
        assert_eq!(wr_val["line_start"], 1);
        assert_eq!(wr_val["line_end"], 5);

        // Clean canonical Qwen4 call returns raw_args verbatim (skips re-serialization)
        let clean = r#"{ "path": "a.rs", "old_str": "x", "new_str": "y" }"#;
        assert_eq!(repair_tool_args("edit_file", clean), clean);
    }

    #[test]
    fn test_heal_json_args_handles_nested_trailing_commas_and_fences() {
        let malformed = "```json\n{\"command\": \"cargo test\", \"options\": [1, 2, ], }\n```";
        let healed = heal_json_args(malformed);
        assert_eq!(healed["command"], "cargo test");
        assert_eq!(healed["options"].as_array().unwrap().len(), 2);
    }

    #[test]
    fn test_heal_json_args_handles_raw_multiline_strings() {
        let raw = "{\"content\": \"line 1\nline 2\nline 3\"}";
        let healed = heal_json_args(raw);
        assert_eq!(healed["content"], "line 1\nline 2\nline 3");
    }

    #[test]
    fn test_heal_json_args_handles_single_quoted_json() {
        let raw = "{'path': 'calc.py', 'overwrite': true}";
        let healed = heal_json_args(raw);
        assert_eq!(healed["path"], "calc.py");
        assert_eq!(healed["overwrite"], true);
    }

    #[test]
    fn test_heal_json_args_handles_dangling_escape_in_unterminated_string() {
        let malformed = "{\"path\": \"src\\";
        let healed = heal_json_args(malformed);
        assert_eq!(healed["path"], "src\\");
    }

    #[test]
    fn test_heal_json_args_handles_slm_escapes_inner_quotes_and_wrappers() {
        let bash_q = r#"{"command": "python3 -c "print('hi')""}"#;
        assert_eq!(heal_json_args(bash_q)["command"], r#"python3 -c "print('hi')""#);

        let multi_q = r#"{"content": "def f():\n    return "ok"\n", "path": "f.py"}"#;
        let healed_multi = heal_json_args(multi_q);
        assert_eq!(healed_multi["content"], "def f():\n    return \"ok\"\n");
        assert_eq!(healed_multi["path"], "f.py");

        let regex_esc = r#"{"pattern": "\d+\s+\w+\("}"#;
        assert_eq!(heal_json_args(regex_esc)["pattern"], r"\d+\s+\w+\(");

        let win_uni = r#"{"a": "\u0041", "b": "C:\users\me"}"#;
        let healed_win = heal_json_args(win_uni);
        assert_eq!(healed_win["a"], "A");
        assert_eq!(healed_win["b"], r"C:\users\me");

        assert_eq!(heal_json_args("```json {\"path\": \"a.rs\"} ```")["path"], "a.rs");
        assert_eq!(heal_json_args("Args:\n{\"path\": \"a.rs\"}\n</tool_call>")["path"], "a.rs");
        assert_eq!(heal_json_args(r#"{"path": "demo.py"}{"command": "python3"}"#)["path"], "demo.py");
        assert_eq!(heal_json_args(r#"{"path": "a.rs"}}"#)["path"], "a.rs");
        assert_eq!(heal_json_args(r#""{\"path\": \"a.rs\"}""#)["path"], "a.rs");

        let py_mix = r#"{'path': 'calc.py', 'overwrite': True, 'content': "don't break", 'cmd': 'echo "hi"'}"#;
        let healed_py = heal_json_args(py_mix);
        assert_eq!(healed_py["path"], "calc.py");
        assert_eq!(healed_py["overwrite"], true);
        assert_eq!(healed_py["content"], "don't break");
        assert_eq!(healed_py["cmd"], r#"echo "hi""#);

        let js_keys = r#"{path: "src/lib.rs", overwrite: true}"#;
        assert_eq!(heal_json_args(js_keys)["path"], "src/lib.rs");
        assert_eq!(heal_json_args(js_keys)["overwrite"], true);

        assert_eq!(heal_json_args(r#"{"path": "a.rs", "overw"#)["path"], "a.rs");
        assert_eq!(heal_json_args(r#"{"path": "a.rs", "overwrite":"#)["path"], "a.rs");
    }
}
