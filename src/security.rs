use std::fs;
use std::io::{self, BufRead, IsTerminal, Write};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

const FORBIDDEN_SYS_DIRS: &[&str] =
    &["/etc", "/usr", "/var", "/bin", "/sbin", "/opt", "/root", "/boot", "/sys", "/proc"];

const SYSTEM_DEVICES: &[&str] = &["/dev/tty", "/dev/null", "/dev/urandom", "/dev/zero", "/dev/random"];

const MUTATING_COMMANDS: &[&str] = &[
    "sudo",
    "doas",
    "su",
    "pkexec",
    "pip",
    "pip3",
    "pipx",
    "pacman",
    "yay",
    "paru",
    "apt",
    "apt-get",
    "dnf",
    "yum",
    "systemctl",
    "reboot",
    "shutdown",
    "poweroff",
    "useradd",
    "usermod",
    "userdel",
    "passwd",
    "chroot",
    "mkfs",
    "dd",
    "fdisk",
    "parted",
    "wipefs",
];

static MUTATING_RE: OnceLock<regex::Regex> = OnceLock::new();
static PYTHON_PIP_RE: OnceLock<regex::Regex> = OnceLock::new();

fn get_mutating_re() -> &'static regex::Regex {
    MUTATING_RE.get_or_init(|| {
        let pattern = format!(r"\b({})\b", MUTATING_COMMANDS.join("|"));
        regex::Regex::new(&pattern).expect("Valid mutating commands regex")
    })
}

fn get_python_pip_re() -> &'static regex::Regex {
    PYTHON_PIP_RE.get_or_init(|| {
        regex::Regex::new(r"\bpython[0-9.]*\s+-m\s*(pip|pip3|pipx|ensurepip|venv)\b").expect("Valid python pip regex")
    })
}

#[inline]
fn is_shell_boundary(b: u8) -> bool {
    b.is_ascii_whitespace()
        || matches!(
            b,
            b'=' | b':' | b'"' | b'\'' | b'`' | b';' | b'(' | b')' | b'<' | b'>' | b'&' | b'|' | b'{' | b',' | b'*'
        )
}

fn contains_sys_dir_token(lower: &str, sys_dir: &str) -> bool {
    let bytes = lower.as_bytes();
    for (idx, _) in lower.match_indices(sys_dir) {
        let before_ok = idx == 0 || is_shell_boundary(bytes[idx - 1]);
        let after_idx = idx + sys_dir.len();
        let after_ok = after_idx == bytes.len() || bytes[after_idx] == b'/' || is_shell_boundary(bytes[after_idx]);
        if before_ok && after_ok {
            return true;
        }
    }
    false
}

fn is_outside_path_token(tok: &str) -> bool {
    if tok.is_empty() || tok.contains("://") {
        return false;
    }
    let low = tok.to_ascii_lowercase();
    tok == ".."
        || tok.starts_with("../")
        || tok.ends_with("/..")
        || tok.contains("/../")
        || tok.starts_with("~/")
        || low == "/home"
        || low.starts_with("/home/")
        || low == "/users"
        || low.starts_with("/users/")
        || low == "/tmp"
        || low.starts_with("/tmp/")
        || low.starts_with("/mnt/")
        || low.starts_with("/media/")
        || low.starts_with("/srv/")
        || (tok.starts_with('/') && !tok.starts_with("//") && Path::new(tok).exists())
}

fn contains_outside_path(boundary: &SecurityBoundary, cmd: &str) -> bool {
    for seg in cmd.split([';', '|', '&', '\n', '(', ')', '`', '<', '>']) {
        for raw in seg.split_whitespace() {
            let tok = raw.trim_matches(|c| matches!(c, '\'' | '"' | '`'));
            let candidate = if let Some((_, rhs)) = tok.split_once('=') {
                rhs.trim_matches(|c| matches!(c, '\'' | '"' | '`'))
            } else {
                tok
            };
            if (candidate.starts_with('~') && !candidate.starts_with("~/"))
                || candidate.starts_with("$HOME")
                || candidate.starts_with("${HOME")
                || (is_outside_path_token(candidate) && boundary.is_outside(&boundary.resolve_path(candidate)))
            {
                return true;
            }
        }
    }
    false
}

/// Detection of destructive rm commands across shell separators
fn is_destructive_rm(cmd: &str) -> bool {
    for segment in cmd.split([';', '|', '&', '\n', '(', ')']) {
        let mut iter = segment.split_whitespace();
        while let Some(t) = iter.next() {
            if t == "rm" {
                let mut has_r = false;
                let mut has_f = false;
                let mut has_dangerous_target = false;

                for arg in iter.by_ref() {
                    if arg == "--recursive" || arg == "-r" || arg == "-R" {
                        has_r = true;
                    } else if arg == "--force" || arg == "-f" || arg == "-F" {
                        has_f = true;
                    } else if arg.starts_with('-') && !arg.starts_with("--") {
                        let flags = &arg[1..];
                        if flags.contains('r') || flags.contains('R') {
                            has_r = true;
                        }
                        if flags.contains('f') || flags.contains('F') {
                            has_f = true;
                        }
                    } else if arg == "/"
                        || arg == "~"
                        || arg == "*"
                        || arg.starts_with("/etc")
                        || arg.starts_with("/home")
                        || arg.contains("..")
                    {
                        has_dangerous_target = true;
                    }
                }

                if has_dangerous_target || (has_r && has_f) {
                    return true;
                }
            }
        }
    }
    false
}

pub struct SecurityBoundary {
    pub root: PathBuf,
    pub extra_roots: Vec<PathBuf>,
    pub headless: bool,
}

impl SecurityBoundary {
    pub fn new<P: AsRef<Path>>(workspace: P) -> Self {
        let root = workspace.as_ref().canonicalize().unwrap_or_else(|_| workspace.as_ref().to_path_buf());
        Self { root, extra_roots: Vec::new(), headless: false }
    }

    pub fn new_headless<P: AsRef<Path>>(workspace: P) -> Self {
        let mut b = Self::new(workspace);
        b.headless = true;
        b
    }

    pub fn child<P: AsRef<Path>>(&self, workspace: P) -> Self {
        let mut b = Self::new(workspace);
        b.extra_roots = self.extra_roots.clone();
        b.headless = self.headless;
        b
    }

    pub fn with_extra_roots(mut self, roots: Vec<PathBuf>) -> Self {
        self.extra_roots = roots
            .into_iter()
            .map(|r| r.canonicalize().unwrap_or(r))
            .collect();
        self
    }

    fn in_allowed_roots(&self, path: &Path) -> bool {
        path.starts_with(&self.root) || self.extra_roots.iter().any(|r| path.starts_with(r))
    }

    pub fn resolve_path(&self, target: &str) -> PathBuf {
        let clean = target.trim().trim_matches(|c| c == '\'' || c == '"' || c == '`');
        if let Some(stripped) = clean.strip_prefix("~/") {
            dirs::home_dir().map(|h| h.join(stripped)).unwrap_or_else(|| PathBuf::from(clean))
        } else if clean.starts_with('/') {
            PathBuf::from(clean)
        } else {
            self.root.join(clean)
        }
    }

    /// Walk up to closest existing ancestor to canonicalize.
    /// Strictly inspects symlinks to ensure targets cannot escape workspace root.
    pub fn is_outside(&self, path: &Path) -> bool {
        let path_str = path.to_string_lossy();
        for &dev in SYSTEM_DEVICES {
            if path_str == dev {
                return false;
            }
        }

        let mut curr = path.to_path_buf();
        let mut tail: Vec<Option<std::ffi::OsString>> = Vec::new();

        // Walk ancestors until an entry with metadata is found (symlink_metadata does NOT follow symlinks)
        while fs::symlink_metadata(&curr).is_err() {
            match curr.components().next_back() {
                Some(std::path::Component::ParentDir) => {
                    tail.push(None);
                    if !curr.pop() {
                        break;
                    }
                }
                Some(std::path::Component::Normal(s)) => {
                    tail.push(Some(s.to_os_string()));
                    if !curr.pop() {
                        break;
                    }
                }
                Some(std::path::Component::CurDir) => {
                    if !curr.pop() {
                        break;
                    }
                }
                _ => break,
            }
        }

        // If curr is a symlink, verify its target directly to block dangling symlink escapes
        if let Ok(meta) = fs::symlink_metadata(&curr) {
            if meta.is_symlink() {
                if let Ok(target) = curr.canonicalize() {
                    if !self.in_allowed_roots(&target) {
                        return true; // Resolved symlink target escapes boundary
                    }
                } else if let Ok(link_target) = fs::read_link(&curr) {
                    let resolved = if link_target.is_absolute() {
                        link_target
                    } else {
                        curr.parent().unwrap_or(&self.root).join(link_target)
                    };
                    let mut target_ancestor = resolved;
                    while fs::symlink_metadata(&target_ancestor).is_err() {
                        if let Some(p) = target_ancestor.parent() {
                            if p == target_ancestor {
                                break;
                            }
                            target_ancestor = p.to_path_buf();
                        } else {
                            break;
                        }
                    }
                    if let Ok(canon) = target_ancestor.canonicalize() {
                        if !self.in_allowed_roots(&canon) {
                            return true; // Target ancestor escapes boundary
                        }
                    } else {
                        return true; // Fail closed
                    }
                } else {
                    return true; // Fail closed
                }
            }
        }

        if let Ok(canon) = curr.canonicalize() {
            let canon_str = canon.to_string_lossy();
            for &dev in SYSTEM_DEVICES {
                if canon_str == dev {
                    return false;
                }
            }
            if !self.in_allowed_roots(&canon) {
                return true;
            }
            // Replay uncreated components so non-existent `..` cannot escape root before create_dir_all
            let mut probe = canon;
            for part in tail.into_iter().rev() {
                match part {
                    None => {
                        if !probe.pop() || !self.in_allowed_roots(&probe) {
                            return true;
                        }
                    }
                    Some(seg) => probe.push(seg),
                }
            }
            !self.in_allowed_roots(&probe)
        } else {
            true
        }
    }

    pub fn check_command(&self, cmd: &str) -> Option<&'static str> {
        let lower = cmd.to_lowercase();
        let trimmed = lower.trim();

        // 1. Intercept shell commands targeting protected system trees outside workspace
        for &sys_dir in FORBIDDEN_SYS_DIRS {
            if contains_sys_dir_token(&lower, sys_dir) {
                return Some("system directory access attempt");
            }
        }

        // 1b. Intercept shell paths resolving outside the active workspace
        if contains_outside_path(self, cmd) {
            return Some("outside workspace path");
        }

        // 2. Python -m pip / venv module execution bypass (catches -mpip and -m pip)
        if get_python_pip_re().is_match(trimmed) {
            return Some("python -m pip/venv");
        }

        // 3. Read-only inspection exemptions (ONLY permitted if NO shell chaining or redirection exists)
        let has_chaining = trimmed.contains([';', '|', '&', '`', '$', '\n', '>', '<']);

        if !has_chaining && trimmed.starts_with("systemctl ") {
            let parts: Vec<&str> = trimmed.split_whitespace().collect();
            if parts.len() >= 2 {
                let sub = parts[1];
                let readonly = matches!(
                    sub,
                    "status"
                        | "is-active"
                        | "is-enabled"
                        | "is-failed"
                        | "list-units"
                        | "list-unit-files"
                        | "list-timers"
                        | "list-sockets"
                        | "show"
                        | "cat"
                );
                if readonly {
                    return None;
                }
            }
        }

        if !has_chaining && trimmed.starts_with("pacman ") {
            let parts: Vec<&str> = trimmed.split_whitespace().collect();
            if parts.len() >= 2 {
                let flag = parts[1];
                let readonly = flag.starts_with("-q") || flag == "--query" || flag == "-ss" || flag == "-si";
                if readonly {
                    return None;
                }
            }
        }

        // 4. Mutating binary checks
        let re = get_mutating_re();
        if let Some(mat) = re.find(&lower) {
            let matched = mat.as_str();
            for &mutating in MUTATING_COMMANDS {
                if mutating == matched {
                    return Some(mutating);
                }
            }
        }

        // 5. Destructive rm detection (tokenized flag-cluster analysis)
        if is_destructive_rm(&lower) {
            return Some("destructive rm");
        }

        // 6. Raw disk mutation
        if lower.contains("mkfs") || lower.contains("wipefs") || lower.contains("dd if=") {
            return Some("raw disk mutation");
        }

        None
    }

    pub fn authorize(&self, violation: &str) -> bool {
        if self.headless || !io::stdout().is_terminal() {
            return false;
        }
        if io::stdin().is_terminal() {
            return crate::ui::authorize_prompt(violation);
        }
        print!("\n\x1b[1;31m[SECURITY-ALERT] Authorize: {}? [y/N]: \x1b[0m", violation);
        let _ = io::stdout().flush();

        if let Ok(tty) = fs::File::open("/dev/tty") {
            let mut reader = io::BufReader::new(tty);
            let mut line = String::new();
            if reader.read_line(&mut line).is_ok() {
                let ans = line.trim().to_lowercase();
                return ans == "y" || ans == "yes";
            }
        }
        false
    }
}


#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_check_command_avoids_workspace_false_positives_and_catches_real_escapes() {
        let b = SecurityBoundary::new_headless(".");
        assert_eq!(b.check_command("./.venv/bin/pytest -q"), None);
        assert_eq!(b.check_command("cargo test --manifest-path src/sys/Cargo.toml"), None);
        assert_eq!(b.check_command("node_modules/.bin/tsc --noEmit"), None);
        assert!(b.check_command("cat /etc/passwd").is_some());
        assert!(b.check_command("PATH=/usr/bin:/bin ls").is_some());
        assert!(b.check_command("echo ok;rm -rf .").is_some());
        assert!(!b.authorize("test"));
    }

    #[test]
    fn test_is_outside_blocks_nonexistent_parent_traversal() {
        let tmp = std::env::temp_dir().join(format!("rs_sec_traversal_test_{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(&tmp).unwrap();
        let b = SecurityBoundary::new_headless(&tmp);

        assert!(b.is_outside(&b.resolve_path("nonexistent/../../outside_dir/file.txt")));
        assert!(!b.is_outside(&b.resolve_path("nonexistent/../inside_dir/file.txt")));

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn test_check_command_gates_outside_workspace_paths_and_allows_inside() {
        let tmp = std::env::temp_dir().join(format!("rs_sec_cmd_ws_{}", std::process::id()));
        let ws = tmp.join("projects/ling-tiny");
        let sib = tmp.join("projects/chat");
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(&ws).unwrap();
        fs::create_dir_all(&sib).unwrap();
        let b = SecurityBoundary::new_headless(&ws);

        assert_eq!(b.check_command(&format!("find {} -type f 2>/dev/null", ws.display())), None);
        assert_eq!(b.check_command("python3 -c 'print(1/2)'"), None);
        assert_eq!(b.check_command("curl https://example.com/a/b"), None);
        assert_eq!(b.check_command(&format!("ls -la {}", sib.display())), Some("outside workspace path"));
        assert_eq!(b.check_command("ls ~"), Some("outside workspace path"));
        assert_eq!(b.check_command("ls -la ~/.config/railbot/"), Some("outside workspace path"));
        assert_eq!(b.check_command("ls .."), Some("outside workspace path"));
        assert_eq!(b.check_command("cat /tmp/outside.txt"), Some("outside workspace path"));

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn test_extra_roots_allows_attached_dir_and_blocks_escapes() {
        let tmp = std::env::temp_dir().join(format!("rs_sec_extra_roots_{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        let ws = tmp.join("ws");
        let allowed = tmp.join("allowed");
        let secret = tmp.join("secret");
        fs::create_dir_all(&ws).unwrap();
        fs::create_dir_all(&allowed).unwrap();
        fs::create_dir_all(&secret).unwrap();

        let b = SecurityBoundary::new_headless(&ws).with_extra_roots(vec![allowed.clone()]);
        assert!(!b.is_outside(&allowed.join("file.txt")));
        assert!(b.is_outside(&secret.join("key.txt")));
        assert!(b.is_outside(&allowed.join("nonexistent/../../secret/key.txt")));
        assert_eq!(b.check_command(&format!("ls -la {}", allowed.display())), None);
        assert_eq!(b.check_command(&format!("ls -la {}", secret.display())), Some("outside workspace path"));
        assert_eq!(b.child(&ws).extra_roots.len(), 1);

        let _ = fs::remove_dir_all(&tmp);
    }
}

#[cfg(test)]
mod hardening_tests {
    use super::*;

    #[test]
    fn home_and_tilde_user_tokens_are_outside() {
        let d = std::env::temp_dir().join(format!("rb_sec_home_{}", std::process::id()));
        fs::create_dir_all(&d).unwrap();
        let b = SecurityBoundary::new(&d);
        assert!(b.check_command("cat $HOME/.ssh/id_rsa").is_some());
        assert!(b.check_command("cat ${HOME}/.bashrc").is_some());
        assert!(b.check_command("cat ~root/.bashrc").is_some());
        assert!(b.check_command("ls src").is_none());
        let _ = fs::remove_dir_all(&d);
    }
}
