use serde_json::{json, Value};
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpStream;
use tokio::process::Child;

static TMP_SEQ: AtomicU64 = AtomicU64::new(0);

struct WsClient {
    stream: TcpStream,
}

impl WsClient {
    async fn connect(host_port: &str, path: &str) -> Result<Self, String> {
        let mut stream = TcpStream::connect(host_port).await.map_err(|e| format!("CDP connect error: {e}"))?;
        let req = format!(
            "GET {path} HTTP/1.1\r\nHost: {host_port}\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\nSec-WebSocket-Version: 13\r\n\r\n"
        );
        stream.write_all(req.as_bytes()).await.map_err(|e| e.to_string())?;
        let mut hdr = Vec::with_capacity(1024);
        let mut b = [0u8; 1];
        loop {
            let n = stream.read(&mut b).await.map_err(|e| e.to_string())?;
            if n == 0 || hdr.len() > 16384 {
                return Err("WebSocket handshake failed".into());
            }
            hdr.push(b[0]);
            if hdr.ends_with(b"\r\n\r\n") {
                break;
            }
        }
        let hs = String::from_utf8_lossy(&hdr);
        if !hs.starts_with("HTTP/1.1 101") {
            return Err(format!("WebSocket upgrade rejected: {}", hs.lines().next().unwrap_or("")));
        }
        Ok(Self { stream })
    }

    async fn send_frame(&mut self, opcode: u8, data: &[u8]) -> Result<(), String> {
        let mask = [0x3a_u8, 0x71, 0xc4, 0x19];
        let mut out = Vec::with_capacity(data.len() + 14);
        out.push(0x80 | opcode);
        let len = data.len();
        if len < 126 {
            out.push(0x80 | (len as u8));
        } else if len <= 65535 {
            out.push(0x80 | 126);
            out.extend_from_slice(&(len as u16).to_be_bytes());
        } else {
            out.push(0x80 | 127);
            out.extend_from_slice(&(len as u64).to_be_bytes());
        }
        out.extend_from_slice(&mask);
        for (i, &b) in data.iter().enumerate() {
            out.push(b ^ mask[i & 3]);
        }
        self.stream.write_all(&out).await.map_err(|e| e.to_string())?;
        self.stream.flush().await.map_err(|e| e.to_string())
    }

    async fn send_text(&mut self, msg: &str) -> Result<(), String> {
        self.send_frame(0x1, msg.as_bytes()).await
    }

    async fn recv_text(&mut self) -> Result<String, String> {
        let mut msg = Vec::new();
        loop {
            let mut h = [0u8; 2];
            self.stream.read_exact(&mut h).await.map_err(|e| format!("CDP read error: {e}"))?;
            let fin = (h[0] & 0x80) != 0;
            let op = h[0] & 0x0f;
            let masked = (h[1] & 0x80) != 0;
            let mut len = (h[1] & 0x7f) as u64;
            if len == 126 {
                let mut b = [0u8; 2];
                self.stream.read_exact(&mut b).await.map_err(|e| e.to_string())?;
                len = u16::from_be_bytes(b) as u64;
            } else if len == 127 {
                let mut b = [0u8; 8];
                self.stream.read_exact(&mut b).await.map_err(|e| e.to_string())?;
                len = u64::from_be_bytes(b);
            }
            if len > 16 * 1024 * 1024 {
                return Err("CDP frame too large".into());
            }
            let mask = if masked {
                let mut m = [0u8; 4];
                self.stream.read_exact(&mut m).await.map_err(|e| e.to_string())?;
                Some(m)
            } else {
                None
            };
            let mut payload = vec![0u8; len as usize];
            self.stream.read_exact(&mut payload).await.map_err(|e| e.to_string())?;
            if let Some(m) = mask {
                for (i, b) in payload.iter_mut().enumerate() {
                    *b ^= m[i & 3];
                }
            }
            match op {
                0x8 => return Err("CDP WebSocket closed".into()),
                0x9 => { let _ = self.send_frame(0xA, &payload).await; }
                0xA => {}
                0x1 | 0x0 => {
                    msg.extend_from_slice(&payload);
                    if fin {
                        return String::from_utf8(msg).map_err(|e| e.to_string());
                    }
                }
                _ => {}
            }
        }
    }
}

async fn http_req_localhost(host_port: &str, method: &str, path: &str) -> Result<String, String> {
    let mut s = TcpStream::connect(host_port).await.map_err(|e| e.to_string())?;
    let req = format!("{method} {path} HTTP/1.1\r\nHost: {host_port}\r\nConnection: close\r\n\r\n");
    s.write_all(req.as_bytes()).await.map_err(|e| e.to_string())?;
    let mut hdr = Vec::with_capacity(512);
    let mut b = [0u8; 1];
    loop {
        let n = s.read(&mut b).await.map_err(|e| e.to_string())?;
        if n == 0 || hdr.len() > 16384 {
            return Err("Incomplete DevTools HTTP response".into());
        }
        hdr.push(b[0]);
        if hdr.ends_with(b"\r\n\r\n") {
            break;
        }
    }
    let hdr_str = String::from_utf8_lossy(&hdr);
    let content_len = hdr_str
        .lines()
        .find_map(|l| l.to_ascii_lowercase().strip_prefix("content-length:").and_then(|v| v.trim().parse::<usize>().ok()));
    if let Some(len) = content_len {
        let mut body = vec![0u8; len.min(4 * 1024 * 1024)];
        s.read_exact(&mut body).await.map_err(|e| e.to_string())?;
        Ok(String::from_utf8_lossy(&body).into_owned())
    } else {
        let mut body = Vec::new();
        let _ = tokio::time::timeout(Duration::from_millis(500), s.read_to_end(&mut body)).await;
        Ok(String::from_utf8_lossy(&body).into_owned())
    }
}

fn find_browser_bin_in(env_bin: Option<&str>, path_var: Option<&str>) -> Option<PathBuf> {
    if let Some(b) = env_bin.map(str::trim).filter(|s| !s.is_empty()) {
        let p = PathBuf::from(b);
        if p.is_file() {
            return Some(p);
        }
    }
    let candidates = ["google-chrome", "google-chrome-stable", "chromium", "chromium-browser", "brave-origin", "brave-browser", "brave"];
    let path_str = path_var?;
    for name in candidates {
        for dir in std::env::split_paths(path_str) {
            let cand = dir.join(name);
            if cand.is_file() {
                return Some(cand);
            }
        }
    }
    None
}

fn find_browser_bin() -> Result<PathBuf, String> {
    let env_bin = std::env::var("BROWSER_BIN").ok();
    let path_env = std::env::var("PATH").ok();
    find_browser_bin_in(env_bin.as_deref(), path_env.as_deref())
        .ok_or_else(|| "No Chrome, Chromium, or Brave binary found in PATH (or set BROWSER_BIN)".into())
}

fn check_browser_url(raw: &str) -> Result<String, String> {
    let u = raw.trim();
    if u.starts_with("http://") || u.starts_with("https://") {
        return Ok(u.to_string());
    }
    if u.starts_with("file://") && std::env::var("BROWSER_ALLOW_FILE").ok().as_deref() == Some("1") {
        return Ok(u.to_string());
    }
    Err("Only http:// and https:// URLs are allowed (set BROWSER_ALLOW_FILE=1 for file://)".into())
}

struct BrowserSession {
    child: Option<Child>,
    _child_stdin: Option<tokio::process::ChildStdin>,
    tmp_dir: Option<PathBuf>,
    ws: Option<WsClient>,
    next_id: u64,
    errors: Vec<String>,
}

impl Drop for BrowserSession {
    fn drop(&mut self) {
        self.close_sync();
    }
}

impl BrowserSession {
    fn new() -> Self {
        Self { child: None, _child_stdin: None, tmp_dir: None, ws: None, next_id: 1, errors: Vec::new() }
    }

    fn close_sync(&mut self) {
        self.ws = None;
        self._child_stdin = None;
        if let Some(d) = self.tmp_dir.take() {
            let pat = format!("user-data-dir={}", d.display());
            let _ = std::process::Command::new("pkill").args(["-TERM", "-f", &pat]).status();
            std::thread::sleep(Duration::from_millis(120));
            let _ = std::process::Command::new("pkill").args(["-KILL", "-f", &pat]).status();
            std::thread::sleep(Duration::from_millis(30));
            let _ = std::fs::remove_dir_all(d);
        }
        if let Some(mut c) = self.child.take() {
            let _ = c.start_kill();
            let _ = c.try_wait();
        }
        self.errors.clear();
    }

    fn push_err(&mut self, msg: String) {
        if self.errors.len() >= 30 {
            self.errors.remove(0);
        }
        self.errors.push(msg);
    }

    fn record_event(&mut self, ev: &Value) {
        let m = ev.get("method").and_then(|v| v.as_str()).unwrap_or("");
        match m {
            "Runtime.consoleAPICalled" => {
                let kind = ev.pointer("/params/type").and_then(|v| v.as_str()).unwrap_or("");
                if kind == "error" {
                    let txt = ev.pointer("/params/args").and_then(|a| a.as_array())
                        .map(|arr| arr.iter().filter_map(|x| x.get("value").and_then(|v| v.as_str()).or_else(|| x.get("description").and_then(|v| v.as_str()))).collect::<Vec<_>>().join(" "))
                        .unwrap_or_default();
                    if !txt.is_empty() {
                        self.push_err(format!("console.error: {txt}"));
                    }
                }
            }
            "Runtime.exceptionThrown" => {
                let txt = ev.pointer("/params/exceptionDetails/exception/description")
                    .or_else(|| ev.pointer("/params/exceptionDetails/text"))
                    .and_then(|v| v.as_str())
                    .unwrap_or("Uncaught JS exception");
                self.push_err(format!("exception: {txt}"));
            }
            "Network.responseReceived" => {
                let status = ev.pointer("/params/response/status").and_then(|v| v.as_u64()).unwrap_or(200);
                if status >= 400 {
                    let u = ev.pointer("/params/response/url").and_then(|v| v.as_str()).unwrap_or("");
                    self.push_err(format!("HTTP {status}: {u}"));
                }
            }
            "Network.loadingFailed" => {
                let err = ev.pointer("/params/errorText").and_then(|v| v.as_str()).unwrap_or("load failed");
                self.push_err(format!("network: {err}"));
            }
            _ => {}
        }
    }

    async fn cdp(&mut self, method: &str, params: Value) -> Result<Value, String> {
        let id = self.next_id;
        self.next_id += 1;
        let req = json!({ "id": id, "method": method, "params": params }).to_string();
        let ws = self.ws.as_mut().ok_or("Browser not connected")?;
        if let Err(e) = ws.send_text(&req).await {
            self.close_sync();
            return Err(e);
        }
        let deadline = tokio::time::Instant::now() + Duration::from_secs(15);
        loop {
            let rem = deadline.saturating_duration_since(tokio::time::Instant::now());
            if rem.is_zero() {
                self.close_sync();
                return Err(format!("CDP timeout waiting for {method}"));
            }
            let raw = match tokio::time::timeout(rem, self.ws.as_mut().unwrap().recv_text()).await {
                Ok(Ok(s)) => s,
                Ok(Err(e)) => { self.close_sync(); return Err(e); }
                Err(_) => { self.close_sync(); return Err(format!("CDP timeout waiting for {method}")); }
            };
            let Ok(v) = serde_json::from_str::<Value>(&raw) else { continue };
            if v.get("id").and_then(|x| x.as_u64()) == Some(id) {
                if let Some(err) = v.get("error") {
                    let msg = err.get("message").and_then(|x| x.as_str()).unwrap_or("CDP error");
                    return Err(msg.to_string());
                }
                return Ok(v.get("result").cloned().unwrap_or_else(|| json!({})));
            }
            self.record_event(&v);
        }
    }

    async fn ensure_connected(&mut self) -> Result<(), String> {
        if self.ws.is_some() {
            return Ok(());
        }
        let bin = find_browser_bin()?;
        let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let tmp = std::env::temp_dir().join(format!("rb-browser-{}-{seq}", std::process::id()));
        std::fs::create_dir_all(&tmp).map_err(|e| e.to_string())?;

        let mut cmd = tokio::process::Command::new("sh");
        cmd.args([
            "-c",
            "td=\"$1\"; bin=\"$2\"; \"$bin\" --headless=new --remote-debugging-port=0 \"--user-data-dir=$td\" --no-first-run --no-default-browser-check --disable-background-networking --disable-sync --disable-extensions about:blank </dev/null >/dev/null & cat >/dev/null 2>&1; pkill -KILL -f \"user-data-dir=$td\" 2>/dev/null || true; sleep 0.05; rm -rf \"$td\" 2>/dev/null || true",
            "rb-reaper",
            &tmp.to_string_lossy(),
            &bin.to_string_lossy(),
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .kill_on_drop(true);

        let mut child = cmd.spawn().map_err(|e| format!("Failed to spawn {}: {e}", bin.display()))?;
        self._child_stdin = child.stdin.take();
        let stderr = child.stderr.take().ok_or("No browser stderr")?;
        let mut lines = BufReader::new(stderr).lines();
        let mut host_port = None;
        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        while tokio::time::Instant::now() < deadline {
            if let Ok(Ok(Some(line))) = tokio::time::timeout(Duration::from_millis(250), lines.next_line()).await {
                if let Some(rest) = line.split("ws://").nth(1) {
                    if let Some(hp) = rest.split('/').next() {
                        host_port = Some(hp.to_string());
                        break;
                    }
                }
            }
            if let Ok(port_file) = std::fs::read_to_string(tmp.join("DevToolsActivePort")) {
                if let Some(port) = port_file.lines().next().and_then(|p| p.trim().parse::<u16>().ok()) {
                    host_port = Some(format!("127.0.0.1:{port}"));
                    break;
                }
            }
        }
        tokio::spawn(async move { while let Ok(Some(_)) = lines.next_line().await {} });

        let Some(hp) = host_port else {
            let _ = child.start_kill();
            let _ = std::fs::remove_dir_all(&tmp);
            return Err("Timed out waiting for headless browser DevTools port".into());
        };
        self.child = Some(child);
        self.tmp_dir = Some(tmp);

        let mut ws_url: Option<String> = None;
        for attempt in 0..15 {
            if let Ok(Ok(raw)) = tokio::time::timeout(Duration::from_secs(2), http_req_localhost(&hp, "GET", "/json/list")).await {
                if let Ok(targets) = serde_json::from_str::<Value>(&raw) {
                    ws_url = targets.as_array()
                        .and_then(|arr| arr.iter().find(|t| t.get("type").and_then(|v| v.as_str()) == Some("page")))
                        .and_then(|t| t.get("webSocketDebuggerUrl").and_then(|v| v.as_str()))
                        .map(str::to_string);
                    if ws_url.is_some() {
                        break;
                    }
                }
            }
            if attempt == 3 {
                if let Ok(Ok(raw)) = tokio::time::timeout(Duration::from_secs(2), http_req_localhost(&hp, "PUT", "/json/new?about:blank")).await {
                    if let Ok(t) = serde_json::from_str::<Value>(&raw) {
                        if let Some(u) = t.get("webSocketDebuggerUrl").and_then(|v| v.as_str()) {
                            ws_url = Some(u.to_string());
                            break;
                        }
                    }
                }
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        let Some(ws_url) = ws_url else {
            self.close_sync();
            return Err("No page target found in browser".into());
        };
        let rest = ws_url.strip_prefix("ws://").unwrap_or(&ws_url);
        let Some(ws_path) = rest.find('/').map(|i| &rest[i..]) else {
            self.close_sync();
            return Err("Unexpected webSocketDebuggerUrl".into());
        };
        match WsClient::connect(&hp, ws_path).await {
            Ok(ws) => self.ws = Some(ws),
            Err(e) => {
                self.close_sync();
                return Err(e);
            }
        }

        self.cdp("Page.enable", json!({})).await?;
        self.cdp("Runtime.enable", json!({})).await?;
        self.cdp("Network.enable", json!({})).await?;
        Ok(())
    }

    async fn eval_json(&mut self, expr: &str) -> Result<Value, String> {
        let res = self.cdp("Runtime.evaluate", json!({
            "expression": expr,
            "returnByValue": true,
            "awaitPromise": true
        })).await?;
        if let Some(desc) = res.pointer("/exceptionDetails/exception/description").or_else(|| res.pointer("/exceptionDetails/text")).and_then(|v| v.as_str()) {
            return Err(format!("JS exception: {desc}"));
        }
        Ok(res.pointer("/result/value").cloned().unwrap_or(Value::Null))
    }

    async fn wait_ready(&mut self, settle_ms: u64) {
        tokio::time::sleep(Duration::from_millis(150)).await;
        for _ in 0..50 {
            if self.eval_json("document.readyState").await.ok().and_then(|v| v.as_str().map(str::to_string)).as_deref() == Some("complete") {
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        if settle_ms > 0 {
            tokio::time::sleep(Duration::from_millis(settle_ms)).await;
        }
    }

    fn format_errors(&self) -> String {
        if self.errors.is_empty() {
            String::new()
        } else {
            format!("\n\n[Runtime/Network Errors]\n- {}", self.errors.join("\n- "))
        }
    }
}

async fn handle_call(st: &mut BrowserSession, name: &str, args: &Value) -> Result<String, String> {
    if name == "browser_close" {
        st.close_sync();
        return Ok("Browser closed.".into());
    }
    st.ensure_connected().await?;

    match name {
        "browser_open" => {
            let raw_url = args.get("url").and_then(|v| v.as_str()).ok_or("Missing 'url'")?;
            let url = check_browser_url(raw_url)?;
            let wait_ms = args.get("wait_ms").and_then(|v| v.as_u64()).unwrap_or(350).min(5000);
            st.errors.clear();
            st.cdp("Page.navigate", json!({ "url": url })).await?;
            st.wait_ready(wait_ms).await;
            let info = st.eval_json(r#"({title: document.title, url: location.href, text: (document.body?.innerText || "").slice(0, 6000)})"#).await?;
            let title = info.get("title").and_then(|v| v.as_str()).unwrap_or("");
            let final_url = info.get("url").and_then(|v| v.as_str()).unwrap_or("");
            let text = info.get("text").and_then(|v| v.as_str()).unwrap_or("");
            Ok(format!("Title: {title}\nURL: {final_url}\n\n{text}{}", st.format_errors()))
        }
        "browser_read" => {
            let sel = args.get("selector").and_then(|v| v.as_str()).unwrap_or("");
            let max_chars = args.get("max_chars").and_then(|v| v.as_u64()).unwrap_or(8000).clamp(500, 24000);
            let sel_js = serde_json::to_string(sel).unwrap_or_else(|_| "\"\"".into());
            let js = format!(r##"(() => {{
  const sel = {sel_js};
  const root = sel ? document.querySelector(sel) : document.body;
  const text = (root ? root.innerText : "").slice(0, {max_chars});
  const cssPath = (el) => {{
    if (el.id) return String.fromCharCode(35) + CSS.escape(el.id);
    if (el.getAttribute("name")) return el.tagName.toLowerCase() + '[name="' + CSS.escape(el.getAttribute("name")) + '"]';
    const parts = [];
    let cur = el;
    while (cur && cur.nodeType === 1 && cur !== document.body && parts.length < 4) {{
      const tag = cur.tagName.toLowerCase();
      const sibs = cur.parentElement ? Array.from(cur.parentElement.children).filter(c => c.tagName === cur.tagName) : [];
      parts.unshift(sibs.length > 1 ? `${{tag}}:nth-of-type(${{sibs.indexOf(cur)+1}})` : tag);
      cur = cur.parentElement;
    }}
    return parts.join(" > ") || el.tagName.toLowerCase();
  }};
  const interactive = Array.from(document.querySelectorAll('a,button,input,textarea,select,[role="button"]'))
    .filter(el => el.offsetParent !== null || el.tagName === "INPUT")
    .slice(0, 35)
    .map(el => `${{cssPath(el)}} :: ${{(el.innerText || el.value || el.getAttribute("aria-label") || el.placeholder || el.tagName).replace(/\s+/g, " ").trim().slice(0, 60)}}`);
  return {{ title: document.title, url: location.href, text, interactive }};
}})()"##);
            let info = st.eval_json(&js).await?;
            let title = info.get("title").and_then(|v| v.as_str()).unwrap_or("");
            let u = info.get("url").and_then(|v| v.as_str()).unwrap_or("");
            let text = info.get("text").and_then(|v| v.as_str()).unwrap_or("");
            let elems = info.get("interactive").and_then(|v| v.as_array())
                .map(|a| a.iter().filter_map(|x| x.as_str()).collect::<Vec<_>>().join("\n"))
                .unwrap_or_default();
            Ok(format!("Title: {title}\nURL: {u}\n\n{text}\n\n[Interactive Elements]\n{elems}{}", st.format_errors()))
        }
        "browser_click" => {
            let sel = args.get("selector").and_then(|v| v.as_str()).ok_or("Missing 'selector'")?;
            let sel_js = serde_json::to_string(sel).unwrap_or_else(|_| "\"\"".into());
            let js = format!(r#"(() => {{ const el = document.querySelector({sel_js}); if (!el) return "NOT_FOUND"; el.scrollIntoView({{block:"center"}}); el.click(); return "OK"; }})()"#);
            let res = st.eval_json(&js).await?;
            if res.as_str() == Some("NOT_FOUND") {
                return Err(format!("Element not found: {sel}"));
            }
            st.wait_ready(200).await;
            let u = st.eval_json("location.href").await.ok().and_then(|v| v.as_str().map(str::to_string)).unwrap_or_default();
            Ok(format!("Clicked {sel} (URL: {u}){}", st.format_errors()))
        }
        "browser_type" => {
            let sel = args.get("selector").and_then(|v| v.as_str()).ok_or("Missing 'selector'")?;
            let text = args.get("text").and_then(|v| v.as_str()).ok_or("Missing 'text'")?;
            let submit = args.get("submit").and_then(|v| v.as_bool()).unwrap_or(false);
            let sel_js = serde_json::to_string(sel).unwrap_or_else(|_| "\"\"".into());
            let txt_js = serde_json::to_string(text).unwrap_or_else(|_| "\"\"".into());
            let js = format!(r#"(() => {{
  const el = document.querySelector({sel_js});
  if (!el) return "NOT_FOUND";
  el.focus();
  const proto = el.tagName === "TEXTAREA" ? HTMLTextAreaElement.prototype : HTMLInputElement.prototype;
  const set = Object.getOwnPropertyDescriptor(proto, "value")?.set;
  if (set) set.call(el, {txt_js}); else el.value = {txt_js};
  el.dispatchEvent(new Event("input", {{ bubbles: true }}));
  el.dispatchEvent(new Event("change", {{ bubbles: true }}));
  if ({submit}) {{
    if (el.form && el.form.requestSubmit) el.form.requestSubmit();
    else el.dispatchEvent(new KeyboardEvent("keydown", {{ key: "Enter", code: "Enter", keyCode: 13, bubbles: true }}));
  }}
  return "OK";
}})()"#);
            let res = st.eval_json(&js).await?;
            if res.as_str() == Some("NOT_FOUND") {
                return Err(format!("Element not found: {sel}"));
            }
            if submit {
                st.wait_ready(200).await;
            }
            Ok(format!("Typed into {sel}{}", st.format_errors()))
        }
        "browser_eval" => {
            let js = args.get("js").and_then(|v| v.as_str()).ok_or("Missing 'js'")?;
            let val = st.eval_json(js).await?;
            Ok(format!("{}{}", serde_json::to_string_pretty(&val).unwrap_or_default(), st.format_errors()))
        }
        _ => Err(format!("Unknown tool: {name}")),
    }
}

#[tokio::main]
async fn main() {
    let mut state = BrowserSession::new();
    let mut lines = BufReader::new(tokio::io::stdin()).lines();
    let mut stdout = tokio::io::stdout();

    while let Ok(Some(line)) = lines.next_line().await {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let Ok(req) = serde_json::from_str::<Value>(trimmed) else { continue };
        let Some(id) = req.get("id").cloned() else { continue };
        let method = req.get("method").and_then(|v| v.as_str()).unwrap_or("");
        let params = req.get("params").cloned().unwrap_or_else(|| json!({}));

        let resp = match method {
            "initialize" => json!({
                "jsonrpc": "2.0", "id": id,
                "result": {
                    "protocolVersion": "2024-11-05",
                    "capabilities": { "tools": {} },
                    "serverInfo": { "name": "browser-mcp", "version": "0.1.0" }
                }
            }),
            "tools/list" => json!({
                "jsonrpc": "2.0", "id": id,
                "result": { "tools": [
                    { "name": "browser_open", "description": "Open http/https URL in headless Chrome/Brave; returns title, text, and JS/HTTP errors.", "inputSchema": { "type": "object", "properties": { "url": { "type": "string" }, "wait_ms": { "type": "integer" } }, "required": ["url"] } },
                    { "name": "browser_read", "description": "Read visible page text and CSS selectors for clickable/input elements.", "inputSchema": { "type": "object", "properties": { "selector": { "type": "string" }, "max_chars": { "type": "integer" } } } },
                    { "name": "browser_click", "description": "Click an element by CSS selector.", "inputSchema": { "type": "object", "properties": { "selector": { "type": "string" } }, "required": ["selector"] } },
                    { "name": "browser_type", "description": "Type text into an input/textarea by CSS selector, optionally submitting.", "inputSchema": { "type": "object", "properties": { "selector": { "type": "string" }, "text": { "type": "string" }, "submit": { "type": "boolean" } }, "required": ["selector", "text"] } },
                    { "name": "browser_eval", "description": "Evaluate JavaScript in the active page and return JSON result.", "inputSchema": { "type": "object", "properties": { "js": { "type": "string" } }, "required": ["js"] } },
                    { "name": "browser_close", "description": "Close the headless browser session and clean up temp profile.", "inputSchema": { "type": "object", "properties": {} } }
                ]}
            }),
            "tools/call" => {
                let name = params.get("name").and_then(|v| v.as_str()).unwrap_or("");
                let args = params.get("arguments").cloned().unwrap_or_else(|| json!({}));
                match handle_call(&mut state, name, &args).await {
                    Ok(txt) => json!({ "jsonrpc": "2.0", "id": id, "result": { "content": [{ "type": "text", "text": txt }] } }),
                    Err(e) => json!({ "jsonrpc": "2.0", "id": id, "result": { "isError": true, "content": [{ "type": "text", "text": e }] } }),
                }
            }
            _ => json!({ "jsonrpc": "2.0", "id": id, "error": { "code": -32601, "message": format!("Method not found: {method}") } }),
        };

        let mut out = serde_json::to_string(&resp).unwrap_or_default();
        out.push('\n');
        if stdout.write_all(out.as_bytes()).await.is_err() || stdout.flush().await.is_err() {
            break;
        }
    }
    state.close_sync();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_find_browser_bin_prefers_chrome_then_brave() {
        let tmp = std::env::temp_dir().join(format!("rb_bmcp_bin_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(&tmp).unwrap();

        std::fs::write(tmp.join("brave-origin"), "").unwrap();
        assert_eq!(find_browser_bin_in(None, Some(tmp.to_str().unwrap())).unwrap(), tmp.join("brave-origin"));

        std::fs::write(tmp.join("google-chrome"), "").unwrap();
        assert_eq!(find_browser_bin_in(None, Some(tmp.to_str().unwrap())).unwrap(), tmp.join("google-chrome"));

        assert_eq!(
            find_browser_bin_in(Some(tmp.join("brave-origin").to_str().unwrap()), Some(tmp.to_str().unwrap())).unwrap(),
            tmp.join("brave-origin")
        );
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn test_check_browser_url_blocks_file_by_default() {
        assert!(check_browser_url("http://127.0.0.1:24243").is_ok());
        assert!(check_browser_url("https://example.com").is_ok());
        assert!(check_browser_url("javascript:alert(1)").is_err());
        assert!(check_browser_url("chrome://settings").is_err());
    }

    #[tokio::test]
    async fn test_loopback_ws_client_roundtrip() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let srv = tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut buf = [0u8; 1024];
            let _ = sock.read(&mut buf).await.unwrap();
            sock.write_all(b"HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n\r\n").await.unwrap();
            let mut hdr = [0u8; 6];
            sock.read_exact(&mut hdr).await.unwrap();
            let len = (hdr[1] & 0x7f) as usize;
            let mask = &hdr[2..6];
            let mut pay = vec![0u8; len];
            sock.read_exact(&mut pay).await.unwrap();
            for (i, b) in pay.iter_mut().enumerate() { *b ^= mask[i & 3]; }
            assert_eq!(String::from_utf8_lossy(&pay), r#"{"id":1}"#);
            let reply = b"{\"id\":1,\"result\":{}}";
            let mut frame = vec![0x81, reply.len() as u8];
            frame.extend_from_slice(reply);
            sock.write_all(&frame).await.unwrap();
        });

        let mut ws = WsClient::connect(&addr.to_string(), "/devtools/page/1").await.unwrap();
        ws.send_text(r#"{"id":1}"#).await.unwrap();
        let got = ws.recv_text().await.unwrap();
        assert_eq!(got, r#"{"id":1,"result":{}}"#);
        srv.await.unwrap();
    }

    #[tokio::test]
    async fn test_http_get_localhost_returns_immediately_on_keepalive() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let _srv = tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut buf = [0u8; 512];
            let _ = sock.read(&mut buf).await;
            let body = r#"[{"type":"page","webSocketDebuggerUrl":"ws://127.0.0.1/devtools/page/1"}]"#;
            let resp = format!("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}", body.len());
            sock.write_all(resp.as_bytes()).await.unwrap();
            tokio::time::sleep(Duration::from_secs(10)).await;
        });
        let res = tokio::time::timeout(Duration::from_secs(1), http_req_localhost(&addr.to_string(), "GET", "/json/list"))
            .await
            .expect("must not wait for keep-alive EOF")
            .unwrap();
        assert!(res.contains("devtools/page/1"));
    }
}
