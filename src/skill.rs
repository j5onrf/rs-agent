use crossterm::event::{self, Event, KeyCode, KeyEventKind, KeyModifiers};
use crossterm::terminal::{disable_raw_mode, enable_raw_mode};
use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};

#[derive(Debug, Clone)]
pub struct Skill {
    pub name: String,
    pub content: String,
}

#[derive(Debug, Clone)]
pub enum SkillAction {
    Attach(String),
    Detach(String),
    DetachAll,
}

struct RawModeGuard;

impl Drop for RawModeGuard {
    fn drop(&mut self) {
        let _ = disable_raw_mode();
        print!("\x1b[?25h");
        let _ = io::stdout().flush();
    }
}

fn collect_skill_files(root: &Path, dir: &Path, out: &mut Vec<(String, PathBuf)>) {
    let Ok(entries) = fs::read_dir(dir) else { return };
    for entry in entries.flatten() {
        let path = entry.path();
        let name = entry.file_name();
        if name.to_string_lossy().starts_with('.') {
            continue;
        }
        if path.is_dir() {
            collect_skill_files(root, &path, out);
        } else if path.is_file() && path.extension().and_then(|e| e.to_str()) == Some("md") {
            let Some(stem) = path.file_stem().and_then(|s| s.to_str()) else { continue };
            let lower = stem.to_lowercase();
            if matches!(lower.as_str(), "readme" | "system_instructions" | "instructions") {
                continue;
            }
            if let Ok(rel) = path.strip_prefix(root) {
                let id = rel.with_extension("").to_string_lossy().replace('\\', "/");
                out.push((id, path));
            }
        }
    }
}

impl Skill {
    pub fn parse(name: &str, raw_content: &str) -> Self {
        let mut body = raw_content.to_string();

        let trimmed = raw_content.trim_start();
        if trimmed.starts_with("---") {
            let parts: Vec<&str> = trimmed.splitn(3, "---").collect();
            if parts.len() >= 3 {
                body = parts[2].trim().to_string();
            }
        }

        Self { name: name.to_string(), content: body }
    }

    pub fn skill_dirs() -> Vec<PathBuf> {
        dirs::home_dir()
            .map(|h| vec![h.join(".config/rs-agent/skills")])
            .unwrap_or_default()
            .into_iter()
            .filter(|p| p.is_dir())
            .collect()
    }

    fn list_in(dirs: &[PathBuf]) -> Vec<String> {
        let mut seen = std::collections::HashSet::new();
        let mut list = Vec::new();
        for dir in dirs {
            let mut found = Vec::new();
            collect_skill_files(dir, dir, &mut found);
            for (id, _) in found {
                if seen.insert(id.clone()) {
                    list.push(id);
                }
            }
        }
        list.sort_by(|a, b| a.contains('/').cmp(&b.contains('/')).then_with(|| a.cmp(b)));
        list
    }

    pub fn list_available() -> Vec<String> {
        Self::list_in(&Self::skill_dirs())
    }

    fn load_in(dirs: &[PathBuf], skill_name: &str) -> Option<Self> {
        if skill_name.is_empty()
            || skill_name.starts_with('/')
            || skill_name.contains('\\')
            || skill_name.split('/').any(|c| c.is_empty() || c == "." || c == "..")
        {
            return None;
        }
        for dir in dirs {
            let Ok(root_c) = dir.canonicalize() else { continue };
            let direct = dir.join(format!("{}.md", skill_name));
            if direct.is_file() {
                if let Ok(file_c) = direct.canonicalize() {
                    if file_c.starts_with(&root_c) {
                        if let Ok(content) = fs::read_to_string(&file_c) {
                            return Some(Self::parse(skill_name, &content));
                        }
                    }
                }
            }
            let mut found = Vec::new();
            collect_skill_files(dir, dir, &mut found);
            for (id, path) in &found {
                let stem = path.file_stem().and_then(|s| s.to_str()).unwrap_or("");
                let matched = id.eq_ignore_ascii_case(skill_name)
                    || (!skill_name.contains('/') && stem.eq_ignore_ascii_case(skill_name));
                if matched {
                    if let Ok(file_c) = path.canonicalize() {
                        if file_c.starts_with(&root_c) {
                            if let Ok(content) = fs::read_to_string(&file_c) {
                                return Some(Self::parse(id, &content));
                            }
                        }
                    }
                }
            }
        }
        None
    }

    pub fn load(skill_name: &str) -> Option<Self> {
        Self::load_in(&Self::skill_dirs(), skill_name)
    }

    pub fn select_interactive(active_skills: &[String]) -> Option<SkillAction> {
        let all_skills = Self::list_available();
        if all_skills.is_empty() {
            return None;
        }

        let mut query = String::new();
        let mut sel_idx: usize = 0;
        let max_visible: usize = 8;
        let mut last_rendered_lines: usize = 0;

        let _ = enable_raw_mode();
        let _raw_guard = RawModeGuard;
        let mut stdout = io::stdout();
        print!("\x1b[?25l");

        loop {
            let q_lower = query.to_lowercase();
            let mut filtered: Vec<String> =
                all_skills.iter().filter(|s| s.to_lowercase().contains(&q_lower)).cloned().collect();

            let has_detach_all =
                !active_skills.is_empty() && (q_lower.is_empty() || "detach all clear".contains(&q_lower));
            if has_detach_all {
                filtered.push("__DETACH_ALL__".to_string());
            }

            if sel_idx >= filtered.len() && !filtered.is_empty() {
                sel_idx = filtered.len() - 1;
            }

            if last_rendered_lines > 0 {
                print!("\x1b[{}A\r", last_rendered_lines);
            }

            let visible_count = filtered.len().min(max_visible);
            let start = if sel_idx >= visible_count { sel_idx + 1 - visible_count } else { 0 };
            let end = (start + visible_count).min(filtered.len());

            let active_count = active_skills.len();
            print!("\r\x1b[2K\x1b[1;36m[ai skill]\x1b[0m Manage Skills \x1b[2m({} active):\x1b[0m\r\n", active_count);
            print!("\r\x1b[2K  \x1b[2mSearch:\x1b[0m \x1b[1;37m{}\x1b[0m\x1b[1;36m_\x1b[0m\r\n", query);
            print!("\r\x1b[2K\r\n");

            let item_lines = if filtered.is_empty() {
                print!("\r\x1b[2K    \x1b[2m(no matching skills found)\x1b[0m\r\n");
                1
            } else {
                for (i, item) in filtered[start..end].iter().enumerate() {
                    let actual_idx = start + i;
                    let is_selected = actual_idx == sel_idx;

                    if item == "__DETACH_ALL__" {
                        if is_selected {
                            print!(
                                "\r\x1b[2K\x1b[1;31m  ❯ \x1b[1;37m{:2}. \x1b[1;31m✕ Detach all skills ({})\x1b[0m\r\n",
                                actual_idx + 1,
                                active_count
                            );
                        } else {
                            print!(
                                "\r\x1b[2K\x1b[2m    {:2}. \x1b[31m✕ Detach all skills ({})\x1b[0m\r\n",
                                actual_idx + 1,
                                active_count
                            );
                        }
                    } else {
                        let is_active = active_skills.contains(item);
                        let badge = if is_active { " \x1b[32m[active - enter to remove]\x1b[0m" } else { "" };

                        if is_selected {
                            print!(
                                "\r\x1b[2K\x1b[1;36m  ❯ \x1b[1;37m{:2}. \x1b[1;36m{:<20}\x1b[0m{}\r\n",
                                actual_idx + 1,
                                item,
                                badge
                            );
                        } else {
                            print!("\r\x1b[2K\x1b[2m    {:2}. {:<20}\x1b[0m{}\r\n", actual_idx + 1, item, badge);
                        }
                    }
                }
                visible_count
            };

            print!("\r\x1b[2K\r\n");
            print!(
                "\r\x1b[2K  \x1b[2m:: Enter: toggle/select | ↑/↓: navigate | Type: filter | Esc: cancel\x1b[0m\x1b[J"
            );
            let _ = stdout.flush();

            last_rendered_lines = item_lines + 4;

            let ev = match event::read() {
                Ok(e) => e,
                Err(_) => return None,
            };
            if let Event::Key(key_event) = ev {
                if key_event.kind != KeyEventKind::Press {
                    continue;
                }

                match key_event.code {
                    KeyCode::Up if !filtered.is_empty() => {
                        sel_idx = (sel_idx + filtered.len() - 1) % filtered.len();
                    }
                    KeyCode::Down if !filtered.is_empty() => {
                        sel_idx = (sel_idx + 1) % filtered.len();
                    }
                    KeyCode::Enter => {
                        print!("\x1b[{}A\r\x1b[J\x1b[?25h", last_rendered_lines);
                        let _ = stdout.flush();
                        let _ = disable_raw_mode();
                        if !filtered.is_empty() {
                            let chosen = &filtered[sel_idx];
                            if chosen == "__DETACH_ALL__" {
                                return Some(SkillAction::DetachAll);
                            } else if active_skills.contains(chosen) {
                                return Some(SkillAction::Detach(chosen.clone()));
                            } else {
                                return Some(SkillAction::Attach(chosen.clone()));
                            }
                        }
                        return None;
                    }
                    KeyCode::Backspace => {
                        query.pop();
                        sel_idx = 0;
                    }
                    KeyCode::Char(c) => {
                        if c == 'c' && key_event.modifiers.contains(KeyModifiers::CONTROL) {
                            print!("\x1b[{}A\r\x1b[J\x1b[?25h", last_rendered_lines);
                            let _ = stdout.flush();
                            let _ = disable_raw_mode();
                            return None;
                        }
                        query.push(c);
                        sel_idx = 0;
                    }
                    KeyCode::Esc => {
                        print!("\x1b[{}A\r\x1b[J\x1b[?25h", last_rendered_lines);
                        let _ = stdout.flush();
                        let _ = disable_raw_mode();
                        return None;
                    }
                    _ => {}
                }
            }
        }
    }
}
#[cfg(test)]
mod nested_skill_tests {
    use super::*;

    #[test]
    fn lists_and_loads_nested_skills_and_blocks_traversal() {
        let tmp = std::env::temp_dir().join(format!("rs_nested_skills_{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(tmp.join("rust/sub")).unwrap();
        fs::create_dir_all(tmp.join(".hidden")).unwrap();
        fs::write(tmp.join("flat.md"), "---\ndescription: flat\n---\nflat body").unwrap();
        fs::write(tmp.join("README.md"), "skip").unwrap();
        fs::write(tmp.join(".hidden/secret.md"), "skip").unwrap();
        fs::write(tmp.join("rust/async.md"), "async body").unwrap();
        fs::write(tmp.join("rust/sub/pin.md"), "pin body").unwrap();

        let dirs = vec![tmp.clone()];
        assert_eq!(Skill::list_in(&dirs), vec!["flat", "rust/async", "rust/sub/pin"]);
        assert_eq!(Skill::load_in(&dirs, "rust/async").unwrap().content, "async body");
        assert_eq!(Skill::load_in(&dirs, "Rust/Sub/Pin").unwrap().content, "pin body");
        assert_eq!(Skill::load_in(&dirs, "async").unwrap().name, "rust/async");
        assert!(Skill::load_in(&dirs, "../flat").is_none());
        assert!(Skill::load_in(&dirs, "rust/../flat").is_none());
        assert!(Skill::load_in(&dirs, "/etc/passwd").is_none());
        assert!(Skill::load_in(&dirs, "rust\\async").is_none());
        assert!(Skill::load_in(&dirs, "").is_none());

        #[cfg(unix)]
        {
            let outside = std::env::temp_dir().join(format!("rs_skill_outside_{}.md", std::process::id()));
            fs::write(&outside, "secret").unwrap();
            std::os::unix::fs::symlink(&outside, tmp.join("rust/escape.md")).unwrap();
            assert!(Skill::load_in(&dirs, "rust/escape").is_none());
            let _ = fs::remove_file(&outside);
        }

        let _ = fs::remove_dir_all(&tmp);
    }
}
