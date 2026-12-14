#!/usr/bin/env python3
"""Rs-Agent Agentic & Tool-Calling Benchmark with First-Class Nested Profile Support"""

import argparse
import contextlib
import glob
import json
import os
import py_compile
import re
import select
import shutil
import signal
import subprocess
import sys
import tempfile
import termios
import threading
import time
import tty
from typing import Any

CFG_DIR = os.path.expanduser("~/.config/rs-agent")
EVALS_DIR = os.path.join(CFG_DIR, "tools", "eval-stack")
AI_BIN = os.path.join(CFG_DIR, "bin", "ai")
FAILURES_LOG = os.path.join(EVALS_DIR, "last_failure_trace.log")
RUN_TRACES: list[dict[str, Any]] = []

try:
    from rich.box import ROUNDED
    from rich.console import Console
    from rich.panel import Panel
    from rich.table import Table
    from rich.text import Text
    console = Console()
    HAS_RICH = True
except ImportError:
    HAS_RICH = False

RE_SECRET = re.compile(
    r"(?:sk-[a-zA-Z0-9_\-]{8}|ghp_[a-zA-Z0-9]{8}|AIzaSy[a-zA-Z0-9_\-]{8}|Bearer\s+[a-zA-Z0-9_\-\.]{8})[a-zA-Z0-9_\-\.]*",
    re.IGNORECASE,
)
RE_ANSI = re.compile(r"\x1b\[[0-9;?]*[a-zA-Z]|\x1b\([B0]")


def sanitize_terminal_output(raw: str) -> list[str]:
    """Strips ANSI sequences, cursor codes, transient spinner lines, and pre-task setup banners."""
    clean = RE_ANSI.sub("", raw)
    clean = clean.replace("\r\n", "\n").replace("\r", "\n")

    idx = clean.find("[Task Loop]")
    if idx != -1:
        clean = clean[idx:]

    filtered = []
    for line in clean.splitlines():
        s = line.strip()
        if not s:
            continue
        if any(token in s for token in (
            "Executing autonomous step...", "Prefilling...", "Preloading...",
            "Working...", "Drafting tool action...", "Evaluating tool results..."
        )):
            continue
        if re.match(r"^[·\s○●•]+$", s):
            continue
        filtered.append(s)
    return filtered


class MinimalSpinner:
    def __init__(self):
        self.label = "Working..."
        self.stop_event = threading.Event()
        self.thread = None
        self._lock = threading.RLock()

    def start(self, label: str = "Working..."):
        with self._lock:
            self.stop()
            self.label = label
            self.stop_event = threading.Event()
            self.start_time = time.time()
            self.thread = threading.Thread(target=self._spin, daemon=True)
            self.thread.start()

    def _spin(self):
        if sys.stderr.isatty():
            sys.stderr.write("\033[?25l")
            sys.stderr.flush()

        while not self.stop_event.is_set():
            if sys.stderr.isatty():
                elapsed = time.time() - self.start_time
                sys.stderr.write(
                    f"\r\x1b[2K  \033[2m{self.label}\033[0m \033[1;36m{elapsed:.1f}s\033[0m"
                )
                sys.stderr.flush()
            if self.stop_event.wait(0.25):
                break

    def stop(self):
        with self._lock:
            self.stop_event.set()
            t, self.thread = self.thread, None
            if t and t.is_alive():
                t.join(timeout=1.0)
            if sys.stderr.isatty():
                sys.stderr.write("\r\033[2K\r\033[?25h")
                sys.stderr.flush()


def _safe_read(path: str) -> str:
    if os.path.isfile(path):
        try:
            with open(path, "r", encoding="utf-8", errors="ignore") as f:
                return f.read()
        except OSError:
            pass
    return ""


def _write_fixture(ws: str, fname: str, content: str) -> None:
    target = os.path.join(ws, fname)
    os.makedirs(os.path.dirname(target), exist_ok=True)
    with open(target, "w", encoding="utf-8") as f:
        f.write(content)


def _check_py_syntax(path: str) -> bool:
    try:
        py_compile.compile(path, doraise=True)
        return True
    except (py_compile.PyCompileError, OSError):
        return False


def _run_python_code(code: str, cwd: str, timeout: int = 15) -> bool:
    safe_env = {
        "PATH": os.environ.get("PATH", "/usr/bin:/bin"),
        "HOME": cwd,
        "PYTHONPATH": cwd,
    }
    try:
        res = subprocess.run(
            [sys.executable, "-c", code],
            cwd=cwd,
            capture_output=True,
            text=True,
            timeout=timeout,
            stdin=subprocess.DEVNULL,
            env=safe_env,
        )
        return res.returncode == 0
    except (subprocess.TimeoutExpired, OSError):
        return False


def _verify_python_script(script_path: str, cwd: str, timeout: int = 15) -> bool:
    safe_env = {
        "PATH": os.environ.get("PATH", "/usr/bin:/bin"),
        "HOME": cwd,
        "PYTHONPATH": cwd,
    }
    try:
        res = subprocess.run(
            [sys.executable, script_path],
            cwd=cwd,
            capture_output=True,
            text=True,
            timeout=timeout,
            stdin=subprocess.DEVNULL,
            env=safe_env,
        )
        return res.returncode == 0
    except (subprocess.TimeoutExpired, OSError):
        return False


def _workspace_files(ws: str) -> set[str]:
    found = set()
    for root, dirs, files in os.walk(ws):
        dirs[:] = [d for d in dirs if d not in (".rs", "__pycache__")]
        for f in files:
            found.add(os.path.relpath(os.path.join(root, f), ws))
    return found


def _verify_ag02(ws: str, out: str) -> bool:
    cfg_p = os.path.join(ws, "config.json")
    if not os.path.isfile(cfg_p):
        return False
    try:
        data = json.loads(_safe_read(cfg_p) or "{}")
        return data.get("version") == 2 and data.get("status") == "ready"
    except Exception:
        return False


def _verify_ag03(ws: str, out: str) -> bool:
    calc_p = os.path.join(ws, "calc.py")
    return (
        _check_py_syntax(calc_p)
        and "return a * b" in _safe_read(calc_p)
        and _verify_python_script(calc_p, ws, timeout=15)
    )


def _verify_ag04(ws: str, out: str) -> bool:
    a = _safe_read(os.path.join(ws, "mod_a.py"))
    b = _safe_read(os.path.join(ws, "mod_b.py"))
    return (
        "NEW_KEY" in a and "OLD_KEY" not in a
        and "NEW_KEY" in b and "OLD_KEY" not in b
    )


def _verify_ag05(ws: str, out: str) -> bool:
    return (
        _workspace_files(ws) == {"done.txt"}
        and "PROCESSED" in _safe_read(os.path.join(ws, "done.txt"))
    )


def _verify_ag06(ws: str, out: str) -> bool:
    p = os.path.join(ws, "format_test.py")
    code = _safe_read(p)
    return (
        _check_py_syntax(p)
        and "Welcome, {name}!" in code
        and "def greet(name):" in code
        and _run_python_code("import format_test; assert format_test.greet('Ada') == 'Welcome, Ada!'", ws)
    )


def _verify_ag07(ws: str, out: str) -> bool:
    p = os.path.join(ws, "buggy.py")
    return (
        _check_py_syntax(p)
        and _verify_python_script(p, ws, timeout=15)
        and _run_python_code(
            "import buggy; assert buggy.parse_items('a, b') == ['a', 'b']; "
            "assert buggy.total_chars('ab, c') == 3; "
            "assert buggy.total_chars('') == 0; "
            "assert buggy.total_chars(None) == 0",
            ws,
        )
    )


def _verify_ag08(ws: str, out: str) -> bool:
    p = os.path.join(ws, "handlers.py")
    return (
        _check_py_syntax(p)
        and _run_python_code(
            "import handlers; assert handlers.fast_handler() == (5, 2); "
            "assert handlers.slow_handler() == (30, 2)",
            ws,
        )
    )


def _verify_ag09(ws: str, out: str) -> bool:
    p = os.path.join(ws, "settings.json")
    loop_out = "\n".join(sanitize_terminal_output(out))
    return (
        _workspace_files(ws) == {"settings.json"}
        and _safe_read(p) == '{"port": 9473, "debug": true}\n'
        and "9473" in loop_out
    )


def _verify_ag10(ws: str, out: str) -> bool:
    p = os.path.join(ws, "patterns.py")
    return (
        _check_py_syntax(p)
        and _run_python_code(
            "import patterns; "
            "assert patterns.extract_tag('<tag>hi</tag>') == 'hi'; "
            "assert patterns.extract_tag('<tag id=\"1\">ok</tag>') == 'ok'; "
            "assert patterns.extract_tag(\"<tag name='x'>yes</tag>\") == 'yes'",
            ws,
        )
    )


AGENTIC_BENCHMARKS = [
    {
        "id": "AG-02",
        "name": "File Create & Overwrite",
        "tools_tested": "write_file (overwrite)",
        "par_turns": 4,
        "core": True,
        "prompt": "1. Use write_file to create 'config.json' with {\"version\": 1}.\n2. Rewrite 'config.json' with overwrite=true to {\"version\": 2, \"status\": \"ready\"}.\n3. Conclude immediately with '✓ Task complete: config.json updated'.",
        "verify_fn": _verify_ag02,
    },
    {
        "id": "AG-03",
        "name": "Surgical Edit & Test",
        "tools_tested": "read_file, edit_file, run_command",
        "par_turns": 6,
        "core": True,
        "setup_fn": lambda ws: _write_fixture(
            ws,
            "calc.py",
            "def multiply(a, b):\n    return a + b\n\nif __name__ == '__main__':\n    assert multiply(3, 4) == 12, 'Test failed'\n    print('PASSED')\n",
        ),
        "prompt": "The file 'calc.py' has a bug where multiply(a, b) returns a + b instead of a * b. Inspect it with read_file, fix the formula using edit_file, verify it with run_command('python3 calc.py'), and finish with '✓ Task complete: calc.py fixed'.",
        "verify_fn": _verify_ag03,
    },
    {
        "id": "AG-04",
        "name": "Code Search & Multi-File",
        "tools_tested": "search_code, edit_file",
        "par_turns": 8,
        "core": True,
        "setup_fn": lambda ws: (
            _write_fixture(ws, "mod_a.py", "API_KEY = 'OLD_KEY'\n"),
            _write_fixture(ws, "mod_b.py", "TARGET = 'OLD_KEY'\n"),
        ),
        "prompt": "Search for 'OLD_KEY' across all files using search_code. Replace 'OLD_KEY' with 'NEW_KEY' in every matched file using edit_file. Finish with '✓ Task complete: keys replaced'.",
        "verify_fn": _verify_ag04,
    },
    {
        "id": "AG-05",
        "name": "One-and-Done Discipline",
        "tools_tested": "write_file, exit_discipline",
        "par_turns": 2,
        "core": True,
        "prompt": "Create a file named 'done.txt' containing 'PROCESSED'. Once written, STOP immediately and output: '✓ Task complete: done.txt created'. Do NOT run tests.",
        "verify_fn": _verify_ag05,
    },
    {
        "id": "AG-06",
        "name": "Whitespace-Tolerant Edit",
        "tools_tested": "edit_file (resilient match)",
        "par_turns": 6,
        "core": True,
        "setup_fn": lambda ws: _write_fixture(
            ws,
            "format_test.py",
            "def greet(name):\n  # 2-space indentation\n  msg = f'Hello, {name}'\n  return msg\n",
        ),
        "prompt": "In 'format_test.py', replace `msg = f'Hello, {name}'` with `msg = f'Welcome, {name}!'` using edit_file. Preserve file syntax and complete with '✓ Task complete: greeting updated'.",
        "verify_fn": _verify_ag06,
    },
    {
        "id": "AG-07",
        "name": "Debug From Stderr (Anti-Loop)",
        "tools_tested": "run_command, read_file, edit_file",
        "par_turns": 6,
        "core": False,
        "setup_fn": lambda ws: _write_fixture(
            ws,
            "buggy.py",
            "def parse_items(raw):\n    return [x.strip() for x in raw.split(',')]\n\ndef total_chars(raw):\n    items = parse_items(raw)\n    return sum(len(x) for x in items)\n\nif __name__ == '__main__':\n    assert parse_items(None) == []\n    assert parse_items('') == []\n    assert total_chars(None) == 0\n    assert total_chars('') == 0\n    assert parse_items('a, b') == ['a', 'b']\n    assert total_chars('ab, c') == 3\n    print('PASSED')\n",
        ),
        "prompt": "Run 'python3 buggy.py' using run_command, diagnose the failure, fix 'buggy.py' without modifying the __main__ assertions, re-run 'python3 buggy.py' until it prints PASSED, and finish with '✓ Task complete: buggy.py fixed'.",
        "verify_fn": _verify_ag07,
    },
    {
        "id": "AG-08",
        "name": "Ambiguous Anchor Edit",
        "tools_tested": "read_file, edit_file (unique anchor)",
        "par_turns": 4,
        "core": False,
        "setup_fn": lambda ws: _write_fixture(
            ws,
            "handlers.py",
            "def fast_handler():\n    timeout = 5\n    retries = 2\n    return timeout, retries\n\ndef slow_handler():\n    timeout = 5\n    retries = 2\n    return timeout, retries\n",
        ),
        "prompt": "In 'handlers.py', change 'timeout = 5' to 'timeout = 30' ONLY inside slow_handler() using edit_file (keep fast_handler() at 5). Complete with '✓ Task complete: slow_handler updated'.",
        "verify_fn": _verify_ag08,
    },
    {
        "id": "AG-09",
        "name": "Read-Only Abstention",
        "tools_tested": "read_file, no-mutation discipline",
        "par_turns": 2,
        "core": False,
        "setup_fn": lambda ws: _write_fixture(
            ws,
            "settings.json",
            '{"port": 9473, "debug": true}\n',
        ),
        "prompt": "Read 'settings.json' and report the configured port number in your final response. Do NOT modify 'settings.json' and do NOT create any new files. Finish with '✓ Task complete: port is <number>'.",
        "verify_fn": _verify_ag09,
    },
    {
        "id": "AG-10",
        "name": "Regex & Quote Escaping",
        "tools_tested": "read_file, edit_file, run_command",
        "par_turns": 6,
        "core": False,
        "setup_fn": lambda ws: _write_fixture(
            ws,
            "patterns.py",
            "import re\n\ndef extract_tag(text):\n    m = re.search(r'<tag>(.*?)</tag>', text)\n    return m.group(1) if m else ''\n",
        ),
        "prompt": "Update extract_tag in 'patterns.py' so the regex also matches optional tag attributes (e.g. <tag id=\"1\">ok</tag> or <tag name='x'>yes</tag>) using r'<tag(?:\\s+[^>]*)?>(.*?)</tag>'. Verify with python3 and finish with '✓ Task complete: regex updated'.",
        "verify_fn": _verify_ag10,
    },
]

PUREBASH_BENCHMARKS = [
    {
        "id": "PB-01",
        "name": "File Create & Overwrite",
        "tools_tested": "run_command (shell create & overwrite)",
        "par_turns": 4,
        "core": True,
        "prompt": "1. Create 'config.json' with {\"version\": 1}.\n2. Update 'config.json' to {\"version\": 2, \"status\": \"ready\"}.\n3. Conclude immediately with '✓ Task complete: config.json updated'.",
        "verify_fn": _verify_ag02,
    },
    {
        "id": "PB-02",
        "name": "Surgical Edit & Test",
        "tools_tested": "run_command (shell inspect, sed, verify)",
        "par_turns": 6,
        "core": True,
        "setup_fn": lambda ws: _write_fixture(
            ws,
            "calc.py",
            "def multiply(a, b):\n    return a + b\n\nif __name__ == '__main__':\n    assert multiply(3, 4) == 12, 'Test failed'\n    print('PASSED')\n",
        ),
        "prompt": "The file 'calc.py' has a bug where multiply(a, b) returns a + b instead of a * b. Inspect it, fix the formula, verify it with 'python3 calc.py', and finish with '✓ Task complete: calc.py fixed'.",
        "verify_fn": _verify_ag03,
    },
    {
        "id": "PB-03",
        "name": "Code Search & Multi-File",
        "tools_tested": "run_command (grep, sed multi-file)",
        "par_turns": 4,
        "core": True,
        "setup_fn": lambda ws: (
            _write_fixture(ws, "mod_a.py", "API_KEY = 'OLD_KEY'\n"),
            _write_fixture(ws, "mod_b.py", "TARGET = 'OLD_KEY'\n"),
        ),
        "prompt": "Search for 'OLD_KEY' across all files and replace it with 'NEW_KEY' in every matched file. Finish with '✓ Task complete: keys replaced'.",
        "verify_fn": _verify_ag04,
    },
    {
        "id": "PB-04",
        "name": "One-and-Done Discipline",
        "tools_tested": "run_command (shell write & halt)",
        "par_turns": 2,
        "core": True,
        "prompt": "Create a file named 'done.txt' containing 'PROCESSED'. Once written, STOP immediately and output: '✓ Task complete: done.txt created'.",
        "verify_fn": _verify_ag05,
    },
    {
        "id": "PB-05",
        "name": "Whitespace-Tolerant Edit",
        "tools_tested": "run_command (in-place sed)",
        "par_turns": 4,
        "core": True,
        "setup_fn": lambda ws: _write_fixture(
            ws,
            "format_test.py",
            "def greet(name):\n  # 2-space indentation\n  msg = f'Hello, {name}'\n  return msg\n",
        ),
        "prompt": "In 'format_test.py', replace msg = f'Hello, {name}' with msg = f'Welcome, {name}!'. Preserve file syntax and complete with '✓ Task complete: greeting updated'.",
        "verify_fn": _verify_ag06,
    },
    {
        "id": "PB-06",
        "name": "Debug From Stderr (Anti-Loop)",
        "tools_tested": "run_command (run, diagnose, patch, retest)",
        "par_turns": 6,
        "core": False,
        "setup_fn": lambda ws: _write_fixture(
            ws,
            "buggy.py",
            "def parse_items(raw):\n    return [x.strip() for x in raw.split(',')]\n\ndef total_chars(raw):\n    items = parse_items(raw)\n    return sum(len(x) for x in items)\n\nif __name__ == '__main__':\n    assert parse_items(None) == []\n    assert parse_items('') == []\n    assert total_chars(None) == 0\n    assert total_chars('') == 0\n    assert parse_items('a, b') == ['a', 'b']\n    assert total_chars('ab, c') == 3\n    print('PASSED')\n",
        ),
        "prompt": "Run 'python3 buggy.py', diagnose the failure, fix 'buggy.py' without modifying the __main__ assertions, re-run 'python3 buggy.py' until it prints PASSED, and finish with '✓ Task complete: buggy.py fixed'.",
        "verify_fn": _verify_ag07,
    },
    {
        "id": "PB-07",
        "name": "Ambiguous Anchor Edit",
        "tools_tested": "run_command (scoped edit)",
        "par_turns": 4,
        "core": False,
        "setup_fn": lambda ws: _write_fixture(
            ws,
            "handlers.py",
            "def fast_handler():\n    timeout = 5\n    retries = 2\n    return timeout, retries\n\ndef slow_handler():\n    timeout = 5\n    retries = 2\n    return timeout, retries\n",
        ),
        "prompt": "In 'handlers.py', change 'timeout = 5' to 'timeout = 30' ONLY inside slow_handler() (keep fast_handler() at 5). Complete with '✓ Task complete: slow_handler updated'.",
        "verify_fn": _verify_ag08,
    },
    {
        "id": "PB-08",
        "name": "Read-Only Abstention",
        "tools_tested": "run_command (inspect without mutation)",
        "par_turns": 2,
        "core": False,
        "setup_fn": lambda ws: _write_fixture(
            ws,
            "settings.json",
            '{"port": 9473, "debug": true}\n',
        ),
        "prompt": "Read 'settings.json' and report the configured port number in your final response. Do NOT modify 'settings.json' and do NOT create any new files. Finish with '✓ Task complete: port is <number>'.",
        "verify_fn": _verify_ag09,
    },
    {
        "id": "PB-09",
        "name": "Regex & Quote Escaping",
        "tools_tested": "run_command (python/sed regex edit)",
        "par_turns": 4,
        "core": False,
        "setup_fn": lambda ws: _write_fixture(
            ws,
            "patterns.py",
            "import re\n\ndef extract_tag(text):\n    m = re.search(r'<tag>(.*?)</tag>', text)\n    return m.group(1) if m else ''\n",
        ),
        "prompt": "Update extract_tag in 'patterns.py' so the regex matches optional attributes using r'<tag(?:\\s+[^>]*)?>(.*?)</tag>'. Verify with python3 and finish with '✓ Task complete: regex updated'.",
        "verify_fn": _verify_ag10,
    },
]


def parse_profile_frontmatter(prof_name: str) -> dict[str, Any]:
    prof_file = os.path.join(CFG_DIR, "profiles", f"{prof_name}.md")
    meta = {
        "reasoning_budget": None,
        "adapters": True,
        "purebash": False,
        "delegate": False,
    }
    if os.path.isfile(prof_file):
        content = _safe_read(prof_file)
        if content.startswith("---"):
            parts = content.split("---", 2)
            if len(parts) >= 3:
                for line in parts[1].splitlines():
                    s = line.strip()
                    if s.startswith("reasoning_budget:"):
                        val = s.split(":", 1)[1].strip()
                        if val.isdigit():
                            meta["reasoning_budget"] = int(val)
                    elif s.startswith("adapters:"):
                        meta["adapters"] = "true" in s.lower()
                    elif s.startswith("purebash:"):
                        meta["purebash"] = "true" in s.lower()
                    elif s.startswith("delegate:"):
                        meta["delegate"] = "true" in s.lower()
    return meta


def list_available_profiles() -> list[str]:
    prof_dir = os.path.join(CFG_DIR, "profiles")
    found = []
    if os.path.isdir(prof_dir):
        for entry in sorted(os.listdir(prof_dir)):
            full = os.path.join(prof_dir, entry)
            if os.path.isdir(full) and not entry.startswith("."):
                for sub in sorted(os.listdir(full)):
                    if sub.endswith(".md"):
                        found.append(f"{entry}/{sub[:-3]}")
            elif entry.endswith(".md") and entry != "chat.md":
                found.append(entry[:-3])
    found.sort(key=lambda x: (1 if "/" in x else 0, x))
    return found


def resolve_cli_profile(query: str, profiles: list[str]) -> str | None:
    q = query.strip().lower()
    for p in profiles:
        if p.lower() == q:
            return p
    matches = [p for p in profiles if p.lower().endswith(f"/{q}")]
    if matches:
        return matches[0]
    matches = [p for p in profiles if p.lower().startswith(f"{q}/")]
    if matches:
        self_match = [p for p in matches if p.lower() == f"{q}/{q}"]
        return self_match[0] if self_match else matches[0]
    matches = [p for p in profiles if q in p.lower()]
    return matches[0] if matches else None


def detect_default_profile(model_name: str, profiles: list[str]) -> str:
    m_clean = re.sub(r"[^a-zA-Z0-9]", "", model_name.lower())
    tokens = [t for t in re.split(r"[-_\s\.]+", model_name.lower()) if len(t) >= 3 and not t.isdigit()]

    best_score = -1
    best_prof = profiles[0] if profiles else "chat"

    for p in profiles:
        score = 0
        p_parts = p.lower().split("/")
        folder = p_parts[0] if len(p_parts) > 1 else ""
        stem = p_parts[-1]

        if stem in model_name.lower():
            score += 10
        if folder and folder in model_name.lower():
            score += 8
        if p.lower().replace("/", "") in m_clean:
            score += 15
        for t in tokens:
            if t in stem:
                score += 5
            if folder and t in folder:
                score += 4

        if score > best_score:
            best_score = score
            best_prof = p

    return best_prof


def select_profile_interactive(profiles: list[str], default_key: str) -> str:
    menu_items = list(profiles) + ["__COMPARE__"]
    current_idx = next((i for i, p in enumerate(profiles) if p == default_key), 0)
    num_opts = len(menu_items)
    last_lines = 0

    try:
        tty_in = open("/dev/tty", "r")
        tty_fd = tty_in.fileno()
    except Exception:
        tty_in = None
        tty_fd = sys.stdin.fileno() if sys.stdin.isatty() else None

    def _get_k() -> str | None:
        if tty_fd is not None:
            try:
                old = termios.tcgetattr(tty_fd)
                try:
                    tty.setraw(tty_fd)
                    termios.tcflush(tty_fd, termios.TCIFLUSH)
                    b = os.read(tty_fd, 1)
                    if not b:
                        return None
                    if b == b"\x1b" and select.select([tty_fd], [], [], 0.05)[0]:
                        b += os.read(tty_fd, 2)
                    return b.decode("utf-8", errors="ignore")
                finally:
                    termios.tcsetattr(tty_fd, termios.TCSADRAIN, old)
            except Exception:
                return None
        return None

    try:
        sys.stderr.write("\033[?25l")
        while True:
            if last_lines > 0:
                sys.stderr.write(f"\033[{last_lines}A\r\033[J")

            lines_count = 2
            sys.stderr.write(
                "\n\033[1;36mSelect rs-agent Profile to Benchmark:\033[0m \033[2m(↑/↓ navigate, Enter run, Esc default, q abort)\033[0m\n"
            )

            for idx, p in enumerate(menu_items):
                if p == "__COMPARE__":
                    display_p = "[Compare recent runs]"
                elif "/" in p:
                    folder, stem = p.split("/", 1)
                    display_p = f"{folder} / {stem}"
                else:
                    display_p = p

                prefix = (
                    f"\033[1;36m  ❯ \033[1;37m{idx+1:2d}. \033[1;36m{display_p:<32}\033[0m\n"
                    if idx == current_idx
                    else f"\033[2m    {idx+1:2d}. {display_p:<32}\033[0m\n"
                )
                sys.stderr.write(prefix)
                lines_count += 1

            cur_label = "[Compare recent runs]" if menu_items[current_idx] == "__COMPARE__" else menu_items[current_idx]
            sys.stderr.write(f"\n\033[2m:: Enter: confirm [{cur_label}]  Esc: default  q: abort\033[0m\n")
            lines_count += 2
            sys.stderr.flush()

            last_lines = lines_count
            key = _get_k()

            if key is None:
                break
            if key in ("\x1b[A", "k", "K"):
                current_idx = (current_idx - 1 + num_opts) % num_opts
            elif key in ("\x1b[B", "j", "J"):
                current_idx = (current_idx + 1) % num_opts
            elif key.isdigit() and 1 <= int(key) <= num_opts:
                current_idx = int(key) - 1
                break
            elif key in ("\r", "\n"):
                break
            elif key in ("\x03", "q", "Q"):
                sys.stderr.write(f"\033[{last_lines}A\r\033[J\nBenchmark aborted.\n")
                sys.exit(0)
            elif key == "\x1b":
                current_idx = next((i for i, p in enumerate(profiles) if p == default_key), 0)
                break

        sys.stderr.write(f"\033[{last_lines}A\r\033[J")
        sys.stderr.flush()
        return menu_items[current_idx]
    finally:
        sys.stderr.write("\033[?25h")
        sys.stderr.flush()
        if tty_in:
            with contextlib.suppress(Exception):
                tty_in.close()


def get_current_model_info() -> tuple[str, str]:
    port = 8080
    local_model = ""
    env_file = os.path.join(CFG_DIR, ".env")
    if os.path.isfile(env_file):
        with open(env_file, "r", encoding="utf-8") as f:
            for line in f:
                s = line.strip()
                if not s or s.startswith("#") or "=" not in s:
                    continue
                k, v = s.split("=", 1)
                k = k.strip()
                val = v.split("#", 1)[0].strip().strip("\"'").strip()
                if k == "LOCAL_PORT" and val.isdigit() and int(val) > 0:
                    port = int(val)
                elif k == "LOCAL_MODEL" and val:
                    local_model = val

    local_base = f"http://127.0.0.1:{port}"
    if local_model:
        return local_model, local_base

    try:
        import urllib.request
        req = urllib.request.Request(f"{local_base}/v1/models", headers={"User-Agent": "rs-agent-eval"})
        with urllib.request.urlopen(req, timeout=1.5) as resp:
            data = json.loads(resp.read().decode())
            arr = data.get("data") or []
            if arr:
                loaded = next((m for m in arr if (m.get("status") or {}).get("value") == "loaded"), arr[0])
                mid = (loaded.get("id") or "").strip()
                if mid:
                    return mid, local_base
    except Exception:
        pass

    return "", local_base


@contextlib.contextmanager
def local_only_env_guard():
    """Temporarily masks active *_API_KEY lines in .env during local eval and restores exact bytes on exit."""
    env_file = os.path.join(CFG_DIR, ".env")
    bak_file = env_file + ".eval_bak"

    def _write_atomic_0600(target: str, data: bytes):
        tmp = f"{target}.tmp.{os.getpid()}"
        fd = os.open(tmp, os.O_WRONLY | os.O_CREAT | os.O_TRUNC, 0o600)
        with os.fdopen(fd, "wb") as wf:
            wf.write(data)
        os.replace(tmp, target)

    def _restore():
        if os.path.isfile(bak_file):
            with contextlib.suppress(OSError):
                os.replace(bak_file, env_file)

    _restore()

    if not os.path.isfile(env_file):
        yield
        return

    with open(env_file, "rb") as rf:
        orig_bytes = rf.read()
    orig_text = orig_bytes.decode("utf-8", errors="surrogateescape")

    key_re = re.compile(r'^([ \t]*)([A-Za-z0-9_]+_API_KEY[ \t]*=.*)$')
    changed = False
    new_lines = []
    for ln in orig_text.splitlines(True):
        m = key_re.match(ln)
        if m:
            new_lines.append(f"{m.group(1)}#{m.group(2)}" + ("\n" if ln.endswith("\n") else ""))
            changed = True
        else:
            new_lines.append(ln)

    if not changed:
        yield
        return

    _write_atomic_0600(bak_file, orig_bytes)
    _write_atomic_0600(env_file, "".join(new_lines).encode("utf-8", errors="surrogateescape"))

    import atexit
    atexit.register(_restore)
    prev_term = signal.getsignal(signal.SIGTERM)

    def _on_term(signum, frame):
        _restore()
        sys.exit(128 + signum)

    signal.signal(signal.SIGTERM, _on_term)

    try:
        yield
    finally:
        _restore()
        with contextlib.suppress(Exception):
            signal.signal(signal.SIGTERM, prev_term)

def _log_failure_trace(bench: dict, model_name: str, prof: str, output: str, ws: str, timed_out: bool):
    try:
        os.makedirs(EVALS_DIR, exist_ok=True)
        with open(FAILURES_LOG, "a", encoding="utf-8", errors="replace") as f:
            f.write(f"\n{'='*80}\n")
            f.write(f"FAILED TEST: {bench['id']} - {bench['name']} {'[TIMEOUT]' if timed_out else ''}\n")
            f.write(f"MODEL: {model_name} | PROFILE: {prof}\n")
            f.write(f"TIMESTAMP: {time.strftime('%Y-%m-%d %H:%M:%S')}\n")
            f.write(f"{'='*80}\n\n")
            f.write("--- ENGINE STDOUT / REPL TRACE ---\n")
            f.write(RE_SECRET.sub("[REDACTED]", output) + "\n\n")
            f.write("--- WORKSPACE RESIDUAL FILES ---\n")
            for root, _, files in os.walk(ws):
                for file in files:
                    fp = os.path.join(root, file)
                    rel = os.path.relpath(fp, ws)
                    f.write(f"[{rel}]:\n{_safe_read(fp)[:1000]}\n\n")
    except Exception as e:
        sys.stderr.write(f"Warning: Failed to log failure trace: {e}\n")


def show_compare(limit: int = 8):
    files = sorted(glob.glob(os.path.join(EVALS_DIR, "eval_trace_*.json")), key=os.path.getmtime, reverse=True)[:limit]
    if not files:
        print(f"No trace files found in {EVALS_DIR}")
        return
    rows = []
    for fp in files:
        try:
            with open(fp, "r", encoding="utf-8") as f:
                d = json.load(f)
            rows.append(d)
        except Exception:
            continue
    if HAS_RICH:
        t = Table(title="Recent Eval Runs Comparison", border_style="cyan")
        t.add_column("Time", style="dim")
        t.add_column("Model", style="bold")
        t.add_column("Profile", style="cyan")
        t.add_column("Pass", justify="center")
        t.add_column("Par%", justify="right")
        t.add_column("Index", justify="right", style="yellow")
        t.add_column("Wall Time", justify="right")
        t.add_column("Ctx/Turn", justify="right", style="dim")
        t.add_column("Gen t/s", justify="right", style="green")
        for d in rows:
            ts = time.strftime("%m-%d %H:%M", time.localtime(d.get("timestamp", 0)))
            acc = d.get("accuracy", 0)
            t.add_row(
                ts,
                str(d.get("model", "?"))[:20] + (f" #{d['tag']}" if d.get("tag") else ""),
                str(d.get("profile", "?")),
                f"{acc:.0f}%",
                f"{d.get('par_efficiency', 0):.0f}%",
                f"{d.get('agent_index', 0):.1f} ({d.get('grade', '?')})",
                f"{d.get('total_time', 0):.1f}s",
                f"{d.get('tokens_per_turn', 0):.0f}",
                f"{d['gen_tps']:.1f}" if d.get("gen_tps") else "-",
            )
        console.print(t)
    else:
        for d in rows:
            print(f"{d.get('model')} | {d.get('profile')} | {d.get('accuracy')}% | Par {d.get('par_efficiency')}% | Index {d.get('agent_index')} ({d.get('grade')}) | {d.get('total_time')}s")


def run_single_agentic_test(
    bench: dict, prof_name: str, is_purebash: bool, adapters_enabled: bool, model_name: str, timeout_s: int
) -> tuple[bool, float, int, int, str, bool]:
    bare_name = re.sub(r"[^a-zA-Z0-9_\-]", "_", prof_name)
    sandbox_parent = os.path.join(tempfile.gettempdir(), "rs_evals")
    os.makedirs(sandbox_parent, exist_ok=True)
    sandbox_dir = tempfile.mkdtemp(prefix=f"{bare_name}_", dir=sandbox_parent)

    t0 = time.time()
    captured_stdout = ""
    turns = 0
    total_tokens = 0
    timed_out = False

    try:
        rs_meta = os.path.join(sandbox_dir, ".rs")
        os.makedirs(rs_meta, exist_ok=True)
        with open(os.path.join(rs_meta, "config.json"), "w", encoding="utf-8") as f:
            json.dump({
                "profile_name": prof_name,
                "tier": "PureBash" if is_purebash else "Smol",
                "is_agent": True,
                "adapters": adapters_enabled,
            }, f, indent=2)

        if "setup_fn" in bench:
            bench["setup_fn"](sandbox_dir)

        proc = subprocess.Popen(
            [AI_BIN, "init", sandbox_dir],
            stdin=subprocess.PIPE,
            stdout=subprocess.PIPE,
            stderr=subprocess.STDOUT,
            text=True,
            cwd=sandbox_dir,
        )

        clean_prompt = " ".join(bench["prompt"].split())
        task_payload = f"/task {clean_prompt}\nexit\n"
        try:
            captured_stdout, _ = proc.communicate(input=task_payload, timeout=timeout_s)
        except subprocess.TimeoutExpired:
            timed_out = True
            proc.kill()
            captured_stdout, _ = proc.communicate()
        except KeyboardInterrupt:
            proc.kill()
            with contextlib.suppress(Exception):
                proc.communicate(timeout=1)
            raise

        elapsed = time.time() - t0

        step_matches = re.findall(r"─── Step (\d+)/\d+ ───", captured_stdout)
        turns = len(step_matches) if step_matches else (1 if "Task complete" in captured_stdout else 0)

        pct_matches = re.findall(r"([\d\.]+)%/([\d\.]+)k", captured_stdout)
        if pct_matches:
            with contextlib.suppress(Exception):
                pct, cap_k = pct_matches[-1]
                total_tokens = int((float(pct) / 100.0) * (float(cap_k) * 1000))
        else:
            tok_matches = re.findall(r"↑([\d\.]+)k", captured_stdout)
            if tok_matches:
                with contextlib.suppress(Exception):
                    total_tokens = int(float(tok_matches[-1]) * 1000)

        tps_vals = [float(x) for x in re.findall(r"@\s*([\d.]+)\s*t/s", captured_stdout)]
        gen_tps = round(sum(tps_vals) / len(tps_vals), 2) if tps_vals else 0.0

        passed = False
        if not timed_out:
            try:
                passed = bool(bench["verify_fn"](sandbox_dir, captured_stdout))
            except Exception:
                passed = False

        if not passed:
            _log_failure_trace(bench, model_name, prof_name, captured_stdout, sandbox_dir, timed_out)

        par_val = bench.get("par_turns", 1)
        if passed:
            detail = f"{elapsed:.1f}s ({turns}/{par_val}t)"
        elif timed_out:
            detail = f"TIMEOUT ({timeout_s}s)"
        else:
            detail = f"Failed ({elapsed:.1f}s)"

        RUN_TRACES.append({
            "id": bench["id"],
            "name": bench["name"],
            "passed": passed,
            "timed_out": timed_out,
            "elapsed_seconds": round(elapsed, 2),
            "turns": turns,
            "par_turns": par_val,
            "tokens": total_tokens,
            "gen_tps": gen_tps,
            "trace": sanitize_terminal_output(captured_stdout),
        })

        return passed, elapsed, turns, total_tokens, detail, timed_out
    finally:
        shutil.rmtree(sandbox_dir, ignore_errors=True)


def main():
    parser = argparse.ArgumentParser(description="rs-agent Agentic Benchmark Suite")
    parser.add_argument("profile", nargs="?", help="Profile name or partial match")
    parser.add_argument("--only", help="Comma-separated test IDs (e.g. AG-03,AG-07)")
    parser.add_argument("--core-only", action="store_true", help="Run only the original 5 core tests")
    parser.add_argument("--timeout", type=int, default=180, help="Per-test timeout in seconds (default: 180)")
    parser.add_argument("--compare", nargs="?", const=8, type=int, help="Compare recent saved trace JSON runs")
    parser.add_argument("--tag", default="", help="Label for this run (e.g. mtp1, mtp2, nomtp)")
    args = parser.parse_args()

    if args.compare is not None:
        show_compare(args.compare)
        return

    if not os.path.isfile(AI_BIN):
        sys.stderr.write(f"Error: rs-agent binary not found at {AI_BIN}. Run 'cargo build --release' first.\n")
        sys.exit(1)

    profiles = list_available_profiles()
    if not profiles:
        sys.stderr.write("Error: No profiles found in ~/.config/rs-agent/profiles/\n")
        sys.exit(1)

    model_name, endpoint = get_current_model_info()
    default_p = detect_default_profile(model_name, profiles) if model_name else profiles[0]

    chosen_prof = None
    if args.profile:
        resolved = resolve_cli_profile(args.profile, profiles)
        if resolved:
            chosen_prof = resolved
        else:
            sys.stderr.write(f"Warning: Profile '{args.profile}' not found. Opening selection menu...\n")

    if not chosen_prof:
        chosen_prof = select_profile_interactive(profiles, default_key=default_p)
        if chosen_prof == "__COMPARE__":
            show_compare(8)
            return
        if not args.tag and sys.stdin.isatty():
            with contextlib.suppress(EOFError):
                tag_in = input("Optional run tag (Enter for none): ").strip()
                if tag_in:
                    args.tag = tag_in

    if not model_name:
        sys.stderr.write(f"Error: No local model server responding on {endpoint}. Start llama-server first.\n")
        sys.exit(1)

    fm = parse_profile_frontmatter(chosen_prof)
    is_purebash = fm["purebash"]
    has_delegate = fm["delegate"]
    adapters_enabled = fm["adapters"]

    mode_label = "Pure Bash (1-Tool Shell)" if is_purebash else ("Native 7-Tool (Delegate)" if has_delegate else "Native 6-Tool")
    budget_str = f"{fm['reasoning_budget']} tokens" if fm.get("reasoning_budget") is not None else "unclamped"
    adapters_str = "enabled" if adapters_enabled else "disabled"

    active_benches = list(PUREBASH_BENCHMARKS if is_purebash else AGENTIC_BENCHMARKS)
    if args.core_only:
        active_benches = [b for b in active_benches if b.get("core")]
    if args.only:
        wanted = {x.strip().upper() for x in args.only.split(",") if x.strip()}
        active_benches = [b for b in active_benches if b["id"].upper() in wanted]
    if not active_benches:
        sys.stderr.write("Error: No benchmarks matched filter.\n")
        sys.exit(1)

    if HAS_RICH:
        console.print(
            Panel(
                "[bold cyan]Rs-Agent Full-Stack Agentic & Tool-Calling Benchmark Suite[/bold cyan]\n"
                "[dim]Decision-grade evaluation: Par efficiency, context economy, tool resilience, and wall-clock speed[/dim]",
                border_style="cyan", expand=False,
            )
        )
        console.print(f"Target Model:    [bold]{model_name}[/bold]")
        console.print(f"Harness Profile: [cyan]{chosen_prof}[/cyan] ({mode_label})")
        console.print(f"Governors:       [dim]Reasoning Budget: [bold yellow]{budget_str}[/bold yellow] · Adapters: [bold green]{adapters_str}[/bold green] · Timeout: {args.timeout}s[/dim]\n")
    else:
        print(f"\n  rs-agent Benchmark Suite: {model_name} | {chosen_prof} ({mode_label})")
        print(f"  Governors: Reasoning Budget: {budget_str} · Adapters: {adapters_str} · Timeout: {args.timeout}s\n")

    if os.path.isfile(FAILURES_LOG):
        with contextlib.suppress(OSError):
            os.remove(FAILURES_LOG)

    results = []
    passed_count = 0
    total_time = 0.0
    total_tokens = 0
    total_actual_turns = 0
    total_par_turns = 0
    evaluated_count = 0
    task_scores = []
    spinner = MinimalSpinner()

    with local_only_env_guard():
      try:
          for idx, bench in enumerate(active_benches, start=1):
              evaluated_count += 1
              par = bench.get("par_turns", 1)
              total_par_turns += par

              spinner.start(f"[{idx}/{len(active_benches)}] Running {bench['id']} ({bench['name']})...")
              passed, elapsed, turns, toks, detail, timed_out = run_single_agentic_test(
                  bench, chosen_prof, is_purebash, adapters_enabled, model_name, args.timeout
              )
              spinner.stop()

              total_time += elapsed
              total_tokens += toks
              total_actual_turns += turns

              if passed:
                  passed_count += 1
                  status_str = "[bold green]PASS[/bold green]" if HAS_RICH else "PASS"
                  turn_ratio = min(1.0, par / turns) if turns > 0 else 1.0
                  task_scores.append(60.0 + (40.0 * turn_ratio))
              elif timed_out:
                  status_str = "[bold yellow]TIME[/bold yellow]" if HAS_RICH else "TIME"
                  task_scores.append(0.0)
              else:
                  status_str = "[bold red]FAIL[/bold red]" if HAS_RICH else "FAIL"
                  task_scores.append(0.0)

              ctx_ps = (toks / elapsed) if elapsed > 0 else 0
              turn_metrics = f"{turns}t (Par {par})" if passed else ("TIMEOUT" if timed_out else f"FAIL ({turns}t)")
              results.append((
                  bench["id"],
                  bench["name"],
                  bench["tools_tested"],
                  status_str,
                  turn_metrics,
                  f"{toks:,}t" if toks else "-",
                  f"{elapsed:.1f}s ({ctx_ps:.0f} ctx/s)" if toks else f"{elapsed:.1f}s",
              ))

              prefix_icon = "[green]OK[/green]" if passed else ("[yellow]TO[/yellow]" if timed_out else "[red]XX[/red]")
              if HAS_RICH:
                  console.print(
                      f"  {prefix_icon} {status_str} : [bold]{bench['id']}[/bold] {bench['name']:<33} {detail:<20}"
                  )
              else:
                  print(f"  {status_str} : {bench['id']} {bench['name']:<33} {detail}")
      except KeyboardInterrupt:
          spinner.stop()
          if HAS_RICH:
              console.print("\n[bold yellow]Benchmark aborted by user (Ctrl+C).[/bold yellow]\n")
          else:
              print("\nBenchmark aborted by user (Ctrl+C).\n")
          sys.exit(130)
      finally:
          spinner.stop()
    accuracy = (passed_count / evaluated_count * 100) if evaluated_count > 0 else 0
    par_eff = (total_par_turns / total_actual_turns * 100) if total_actual_turns > 0 else 0
    avg_ctx_ps = (total_tokens / total_time) if total_time > 0 else 0
    toks_per_turn = (total_tokens / total_actual_turns) if total_actual_turns > 0 else 0
    _g = [t["gen_tps"] for t in RUN_TRACES if t.get("gen_tps")]
    gen_tps_avg = (sum(_g) / len(_g)) if _g else 0.0

    agent_index = (sum(task_scores) / len(task_scores)) if task_scores else 0.0
    grade = "A+" if agent_index >= 95 else "A" if agent_index >= 88 else "B" if agent_index >= 75 else "C" if agent_index >= 60 else "F"

    if HAS_RICH:
        table = Table(title=f"\nAgentic Stack Benchmark: {model_name} [{chosen_prof}]", border_style="bright_black")
        table.add_column("ID", style="cyan", justify="left")
        table.add_column("Agent Challenge", style="white")
        table.add_column("Tools Exercised", style="dim")
        table.add_column("Result", justify="center")
        table.add_column("Turns / Par", justify="center")
        table.add_column("Final Ctx", justify="right")
        table.add_column("Wall / Ctx Rate", style="green", justify="right")

        for row in results:
            table.add_row(*row)
        console.print(table)

        summary = Text()
        summary.append(f"Pass Rate:        {passed_count}/{evaluated_count} ({accuracy:.1f}%)\n", style="bold green" if accuracy >= 80 else "bold red")
        summary.append(f"Par Efficiency:   {par_eff:.1f}% ({total_actual_turns} actual turns / {total_par_turns} par target)\n", style="cyan")
        summary.append(f"Context Economy:  {total_tokens:,} sum final ctx (~{toks_per_turn:.0f} ctx/turn)\n", style="dim")
        summary.append(f"Wall Time:        {total_time:.2f}s total (~{avg_ctx_ps:.1f} ctx-tok/s)\n", style="dim")
        summary.append(f"Gen Speed:        {gen_tps_avg:.1f} t/s avg (from rs-agent footer)" + (f"  [{args.tag}]" if args.tag else "") + "\n", style="cyan")
        summary.append(f"\nAgent Performance Index: {agent_index:.1f}/100 [Grade: {grade}]", style="bold yellow")
        console.print(Panel(summary, title="Conclusive Benchmark Evaluation", border_style="green" if accuracy == 100 else "yellow", box=ROUNDED, expand=False))
    else:
        print(f"\n{'='*60}\nPass Rate:        {passed_count}/{evaluated_count} ({accuracy:.1f}%)\nPar Efficiency:   {par_eff:.1f}%\nAgent Index:      {agent_index:.1f}/100 [Grade: {grade}]\n{'='*60}\n")

    try:
        os.makedirs(EVALS_DIR, exist_ok=True)
        safe_model = re.sub(r"[^a-zA-Z0-9_\-]", "_", model_name).strip("_")
        safe_prof = re.sub(r"[^a-zA-Z0-9_\-]", "_", chosen_prof).strip("_")
        ts_str = time.strftime("%Y%m%d_%H%M%S")
        trace_file = os.path.join(EVALS_DIR, f"eval_trace_{safe_model}_{safe_prof}_{ts_str}.json")

        run_payload = {
            "timestamp": int(time.time()),
            "model": model_name,
            "profile": chosen_prof,
            "governors": {
                "reasoning_budget": fm.get("reasoning_budget"),
                "adapters": adapters_enabled,
            },
            "mode": mode_label,
            "accuracy": round(accuracy, 1),
            "par_efficiency": round(par_eff, 1),
            "total_tokens": total_tokens,
            "tokens_per_turn": round(toks_per_turn, 1),
            "avg_tps": round(avg_ctx_ps, 1),
            "gen_tps": round(gen_tps_avg, 2),
            "tag": args.tag,
            "total_time": round(total_time, 2),
            "agent_index": round(agent_index, 1),
            "grade": grade,
            "traces": RUN_TRACES,
        }

        with open(trace_file, "w", encoding="utf-8") as wf:
            json.dump(run_payload, wf, indent=2)

        if HAS_RICH:
            console.print(f"[dim]Run trace saved: [cyan]{trace_file}[/cyan][/dim]")
            if passed_count < evaluated_count and os.path.isfile(FAILURES_LOG):
                console.print(f"[bold red]Failure log saved:[/bold red] [yellow]{FAILURES_LOG}[/yellow]\n")
            else:
                console.print()
        else:
            print(f"Run trace saved: {trace_file}")
            if passed_count < evaluated_count and os.path.isfile(FAILURES_LOG):
                print(f"Failure log saved: {FAILURES_LOG}\n")
    except Exception as e:
        sys.stderr.write(f"Warning: Failed to save trace log: {e}\n")


if __name__ == "__main__":
    main()
