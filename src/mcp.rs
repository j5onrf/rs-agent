use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::fs;
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::{Arc, OnceLock};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, Command};
use tokio::sync::Mutex;

#[derive(Deserialize, Serialize, Debug, Clone, PartialEq, Eq)]
pub struct McpServerConfig {
    pub command: String,
    #[serde(default)]
    pub args: Vec<String>,
    #[serde(default)]
    pub env: HashMap<String, String>,
}

#[derive(Deserialize, Debug, Clone)]
struct ServersFile {
    #[serde(default)]
    servers: HashMap<String, McpServerConfig>,
}

fn get_mcp_config_path() -> PathBuf {
    dirs::home_dir()
        .map(|h| h.join(".config/rs-agent/plugins/mcp/servers.json"))
        .unwrap_or_else(|| PathBuf::from("plugins/mcp/servers.json"))
}

pub fn load_servers_config() -> HashMap<String, McpServerConfig> {
    let p = get_mcp_config_path();
    if !p.is_file() {
        return HashMap::new();
    }
    fs::read_to_string(&p)
        .ok()
        .and_then(|c| serde_json::from_str::<ServersFile>(&c).ok())
        .map(|f| f.servers)
        .unwrap_or_default()
}

pub fn expand_env_str(val: &str) -> String {
    let mut out = val.to_string();
    if out == "~" {
        return dirs::home_dir().map(|h| h.to_string_lossy().to_string()).unwrap_or(out);
    }
    if let Some(stripped) = out.strip_prefix("~/") {
        if let Some(h) = dirs::home_dir() {
            return h.join(stripped).to_string_lossy().to_string();
        }
    }

    while let Some(start) = out.find("${") {
        if let Some(end) = out[start..].find('}') {
            let var_name = &out[start + 2..start + end];
            let val = std::env::var(var_name).unwrap_or_default();
            out.replace_range(start..start + end + 1, &val);
            continue;
        }
        break;
    }
    out
}

pub struct McpSession {
    child: Child,
    reader: BufReader<tokio::process::ChildStdout>,
    stderr_buf: Arc<Mutex<String>>,
    req_id: u64,
    last_transport_err: bool,
}

impl McpSession {
    pub async fn spawn(cfg: &McpServerConfig) -> Result<Self> {
        Self::spawn_in_dir(cfg, None).await
    }

    pub async fn spawn_in_dir(cfg: &McpServerConfig, cwd: Option<&std::path::Path>) -> Result<Self> {
        let clean_cmd = expand_env_str(&cfg.command);
        let clean_args: Vec<String> = cfg.args.iter().map(|a| expand_env_str(a)).collect();

        let mut cmd = Command::new(&clean_cmd);
        cmd.args(&clean_args).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped()).kill_on_drop(true);
        if let Some(dir) = cwd {
            cmd.current_dir(dir);
        }

        crate::security::scrub_command_env(&mut cmd);
        for (k, v) in &cfg.env {
            cmd.env(k, expand_env_str(v));
        }

        let mut child = cmd.spawn().with_context(|| format!("Failed to spawn MCP server '{}'", clean_cmd))?;
        let stdout = child.stdout.take().context("No stdout on MCP child")?;
        let reader = BufReader::new(stdout);

        let stderr_buf = Arc::new(Mutex::new(String::new()));
        if let Some(stderr) = child.stderr.take() {
            let buf_ref = Arc::clone(&stderr_buf);
            tokio::spawn(async move {
                let mut err_lines = BufReader::new(stderr).lines();
                while let Ok(Some(line)) = err_lines.next_line().await {
                    let mut guard = buf_ref.lock().await;
                    if guard.len() < 2048 {
                        if !guard.is_empty() {
                            guard.push('\n');
                        }
                        guard.push_str(&line);
                    }
                }
            });
        }

        let mut session = Self { child, reader, stderr_buf, req_id: 0, last_transport_err: false };
        session.initialize().await?;
        Ok(session)
    }

    fn is_alive(&mut self) -> bool {
        matches!(self.child.try_wait(), Ok(None))
    }

    async fn err_with_stderr(&mut self, msg: impl std::fmt::Display) -> anyhow::Error {
        let _ = tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        let raw_detail = self.stderr_buf.lock().await.trim().to_string();
        let detail = crate::security::redact_secrets(&raw_detail);
        if detail.is_empty() {
            anyhow::anyhow!("{}", msg)
        } else {
            anyhow::anyhow!("{} (stderr: {})", msg, detail)
        }
    }

    async fn send_raw(&mut self, payload: &Value) -> Result<()> {
        if let Some(stdin) = self.child.stdin.as_mut() {
            let mut line = serde_json::to_string(payload)?;
            line.push('\n');
            stdin.write_all(line.as_bytes()).await?;
            stdin.flush().await?;
        }
        Ok(())
    }

    async fn send_rpc(&mut self, method: &str, params: Value) -> Result<Option<Value>> {
        self.req_id += 1;
        let id = self.req_id;
        let req = json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params
        });

        self.last_transport_err = false;
        if let Err(e) = self.send_raw(&req).await {
            self.last_transport_err = true;
            return Err(self.err_with_stderr(e).await);
        }

        let mut line = String::new();
        loop {
            line.clear();
            let read_res =
                tokio::time::timeout(std::time::Duration::from_secs(30), self.reader.read_line(&mut line)).await;
            let bytes_read = match read_res {
                Ok(Ok(n)) => n,
                Ok(Err(e)) => {
                    self.last_transport_err = true;
                    return Err(e.into());
                }
                Err(_) => {
                    self.last_transport_err = true;
                    anyhow::bail!("MCP server RPC timed out after 30s");
                }
            };
            if bytes_read == 0 {
                self.last_transport_err = true;
                return Err(self
                    .err_with_stderr(format!("MCP server closed stream before replying to '{}'", method))
                    .await);
            }
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }

            if let Ok(data) = serde_json::from_str::<Value>(trimmed) {
                if data.get("id").and_then(|v| v.as_u64()) == Some(id) {
                    if let Some(err) = data.get("error") {
                        let msg = err.get("message").and_then(|m| m.as_str()).unwrap_or("Unknown MCP error");
                        anyhow::bail!("MCP JSON-RPC error: {}", msg);
                    }
                    return Ok(data.get("result").cloned());
                }
            }
        }
    }

    async fn send_notification(&mut self, method: &str, params: Value) -> Result<()> {
        let notif = json!({
            "jsonrpc": "2.0",
            "method": method,
            "params": params
        });
        if let Err(e) = self.send_raw(&notif).await {
            return Err(self.err_with_stderr(e).await);
        }
        Ok(())
    }

    async fn initialize(&mut self) -> Result<()> {
        let init_params = json!({
            "protocolVersion": "2024-11-05",
            "capabilities": {},
            "clientInfo": { "name": "rs-agent-mcp", "version": "0.4.6" }
        });
        self.send_rpc("initialize", init_params).await?;
        self.send_notification("notifications/initialized", json!({})).await?;
        Ok(())
    }

    pub async fn list_tools(&mut self) -> Result<Vec<Value>> {
        let res = self.send_rpc("tools/list", json!({})).await?;
        let tools = res.and_then(|v| v.get("tools").and_then(|t| t.as_array().cloned())).unwrap_or_default();
        Ok(tools)
    }

    pub async fn call_tool(&mut self, tool_name: &str, arguments: &Value) -> Result<String> {
        let res = self
            .send_rpc(
                "tools/call",
                json!({
                    "name": tool_name,
                    "arguments": arguments
                }),
            )
            .await?;

        let res_val = match res {
            Some(v) => v,
            None => return Ok("[mcp error: No response from server]".to_string()),
        };

        if res_val.get("isError").and_then(|v| v.as_bool()).unwrap_or(false) {
            let err_text = res_val
                .get("content")
                .and_then(|c| c.as_array())
                .and_then(|arr| arr.first())
                .and_then(|item| item.get("text"))
                .and_then(|t| t.as_str())
                .unwrap_or("Execution failed");
            anyhow::bail!("{}", err_text);
        }

        let content_arr = res_val.get("content").and_then(|c| c.as_array());
        if let Some(arr) = content_arr {
            let mut texts = Vec::new();
            for item in arr {
                if item.get("type").and_then(|v| v.as_str()) == Some("text") {
                    if let Some(t) = item.get("text").and_then(|v| v.as_str()) {
                        texts.push(t);
                    }
                }
            }
            if !texts.is_empty() {
                return Ok(texts.join("\n").trim().to_string());
            }
        }

        Ok(serde_json::to_string_pretty(&res_val).unwrap_or_default())
    }
}

type McpSchemaCache = Arc<Mutex<HashMap<String, Vec<Value>>>>;
static SCHEMA_CACHE: OnceLock<McpSchemaCache> = OnceLock::new();

fn get_cache() -> &'static Arc<Mutex<HashMap<String, Vec<Value>>>> {
    SCHEMA_CACHE.get_or_init(|| Arc::new(Mutex::new(HashMap::new())))
}

pub async fn get_server_tools_schema(server_name: &str) -> Result<Vec<Value>, String> {
    {
        let cache = get_cache().lock().await;
        if let Some(cached) = cache.get(server_name) {
            return Ok(cached.clone());
        }
    }

    let servers = load_servers_config();
    let cfg = servers.get(server_name).ok_or_else(|| format!("Unknown MCP server '{}'", server_name))?;

    let mut session = McpSession::spawn(cfg).await.map_err(|e| e.to_string())?;
    let raw_tools = session.list_tools().await.map_err(|e| e.to_string())?;

    let mut schemas = Vec::new();
    for t in raw_tools {
        let orig_name = t.get("name").and_then(|v| v.as_str()).unwrap_or("tool");
        let desc = t.get("description").and_then(|v| v.as_str()).unwrap_or("");
        let params = t.get("inputSchema").cloned().unwrap_or_else(|| json!({ "type": "object", "properties": {} }));

        schemas.push(json!({
            "type": "function",
            "function": {
                "name": format!("mcp_{}_{}", server_name, orig_name),
                "description": format!("[{}] {}", server_name, desc),
                "parameters": params
            }
        }));
    }

    {
        let mut cache = get_cache().lock().await;
        cache.insert(server_name.to_string(), schemas.clone());
    }

    Ok(schemas)
}

pub async fn call_tool(server_name: &str, tool_name: &str, arguments: &Value) -> Result<String, String> {
    call_tool_in_dir(server_name, tool_name, arguments, None).await
}

type PoolKey = (String, Option<PathBuf>);

struct PoolEntry {
    cfg: McpServerConfig,
    session: McpSession,
}

type McpSessionPool = Arc<Mutex<HashMap<PoolKey, Arc<Mutex<Option<PoolEntry>>>>>>;
static SESSION_POOL: OnceLock<McpSessionPool> = OnceLock::new();

fn get_session_pool() -> &'static McpSessionPool {
    SESSION_POOL.get_or_init(|| Arc::new(Mutex::new(HashMap::new())))
}

fn pool_key(server_name: &str, cwd: Option<&std::path::Path>) -> PoolKey {
    let norm_cwd = cwd.map(|p| p.canonicalize().unwrap_or_else(|_| p.to_path_buf()));
    (server_name.to_string(), norm_cwd)
}

async fn call_tool_with_cfg(
    server_name: &str,
    cfg: &McpServerConfig,
    tool_name: &str,
    arguments: &Value,
    cwd: Option<&std::path::Path>,
) -> Result<String, String> {
    let key = pool_key(server_name, cwd);
    let slot_arc = {
        let mut pool = get_session_pool().lock().await;
        Arc::clone(pool.entry(key).or_insert_with(|| Arc::new(Mutex::new(None))))
    };

    let mut slot = slot_arc.lock().await;
    let reused = match slot.as_mut() {
        Some(e) => e.cfg == *cfg && e.session.is_alive(),
        None => false,
    };
    let entry = if reused {
        match slot.as_mut() {
            Some(e) => e,
            None => return Err("MCP session slot unexpectedly empty".into()),
        }
    } else {
        *slot = None;
        let session = McpSession::spawn_in_dir(cfg, cwd).await.map_err(|e| e.to_string())?;
        slot.insert(PoolEntry { cfg: cfg.clone(), session })
    };

    match entry.session.call_tool(tool_name, arguments).await {
        Ok(out) => Ok(out),
        Err(e) if entry.session.last_transport_err => {
            *slot = None;
            if !reused {
                return Err(e.to_string());
            }
            let mut session = McpSession::spawn_in_dir(cfg, cwd).await.map_err(|se| se.to_string())?;
            let retry_res = session.call_tool(tool_name, arguments).await;
            let dead = session.last_transport_err;
            if !dead {
                *slot = Some(PoolEntry { cfg: cfg.clone(), session });
            }
            retry_res.map_err(|re| re.to_string())
        }
        Err(e) => Err(e.to_string()),
    }
}

pub async fn call_tool_in_dir(
    server_name: &str,
    tool_name: &str,
    arguments: &Value,
    cwd: Option<&std::path::Path>,
) -> Result<String, String> {
    let servers = load_servers_config();
    let cfg = servers.get(server_name).ok_or_else(|| format!("Unknown MCP server '{}'", server_name))?;
    call_tool_with_cfg(server_name, cfg, tool_name, arguments, cwd).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn test_spawn_surfaces_stderr_on_early_exit() {
        let cfg = McpServerConfig {
            command: "sh".into(),
            args: vec!["-c".into(), "echo 'bad mcp arg' >&2; exit 2".into()],
            env: HashMap::new(),
        };
        let err = McpSession::spawn(&cfg).await.err().expect("expected error").to_string();
        assert!(err.contains("bad mcp arg"), "unexpected error: {err}");
    }
    #[tokio::test]
    async fn test_spawn_in_dir_sets_cwd() {
        let tmp = std::env::temp_dir().join(format!("railbot_mcp_cwd_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(&tmp).unwrap();
        let cfg = McpServerConfig {
            command: "sh".into(),
            args: vec!["-c".into(), "pwd >&2; exit 2".into()],
            env: HashMap::new(),
        };
        let err = McpSession::spawn_in_dir(&cfg, Some(&tmp)).await.err().expect("expected error").to_string();
        let canon = tmp.canonicalize().unwrap();
        let _ = std::fs::remove_dir_all(&tmp);
        assert!(err.contains(&canon.display().to_string()), "unexpected error: {err}");
    }

    fn fake_stateful_cfg(marker: &std::path::Path) -> McpServerConfig {
        let script = r#"
marker="$1"
n=0
while IFS= read -r line; do
  id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9]*\).*/\1/p')
  case "$line" in
    *'"method":"initialize"'*)
      printf '{"jsonrpc":"2.0","id":%s,"result":{"protocolVersion":"2024-11-05","capabilities":{"tools":{}},"serverInfo":{"name":"fake","version":"0"}}}\n' "$id"
      ;;
    *'"method":"notifications/initialized"'*)
      ;;
    *'"name":"fail"'*)
      printf '{"jsonrpc":"2.0","id":%s,"result":{"isError":true,"content":[{"type":"text","text":"boom"}]}}\n' "$id"
      ;;
    *'"name":"crash_once"'*)
      if [ ! -f "$marker" ]; then
        : > "$marker"
        exit 1
      fi
      printf '{"jsonrpc":"2.0","id":%s,"result":{"content":[{"type":"text","text":"recovered"}]}}\n' "$id"
      ;;
    *'"method":"tools/call"'*)
      n=$((n + 1))
      printf '{"jsonrpc":"2.0","id":%s,"result":{"content":[{"type":"text","text":"%s"}]}}\n' "$id" "$n"
      ;;
  esac
done
"#;
        McpServerConfig {
            command: "sh".into(),
            args: vec!["-c".into(), script.into(), "fake-mcp".into(), marker.to_string_lossy().into_owned()],
            env: HashMap::new(),
        }
    }

    #[tokio::test]
    async fn test_pool_reuses_session_and_keeps_on_app_error() {
        let srv = format!("_test_reuse_{}", std::process::id());
        let marker = std::env::temp_dir().join(format!("{srv}.marker"));
        let _ = std::fs::remove_file(&marker);
        let cfg = fake_stateful_cfg(&marker);

        let r1 = call_tool_with_cfg(&srv, &cfg, "inc", &json!({}), None).await.unwrap();
        let err = call_tool_with_cfg(&srv, &cfg, "fail", &json!({}), None).await.unwrap_err();
        let r2 = call_tool_with_cfg(&srv, &cfg, "inc", &json!({}), None).await.unwrap();

        get_session_pool().lock().await.remove(&pool_key(&srv, None));
        let _ = std::fs::remove_file(&marker);

        assert_eq!(r1, "1");
        assert_eq!(err, "boom");
        assert_eq!(r2, "2");
    }

    #[tokio::test]
    async fn test_pool_respawns_once_on_mid_call_crash() {
        let srv = format!("_test_respawn_{}", std::process::id());
        let marker = std::env::temp_dir().join(format!("{srv}.marker"));
        let _ = std::fs::remove_file(&marker);
        let cfg = fake_stateful_cfg(&marker);

        let r1 = call_tool_with_cfg(&srv, &cfg, "inc", &json!({}), None).await.unwrap();
        let r2 = call_tool_with_cfg(&srv, &cfg, "crash_once", &json!({}), None).await.unwrap();
        let r3 = call_tool_with_cfg(&srv, &cfg, "inc", &json!({}), None).await.unwrap();

        get_session_pool().lock().await.remove(&pool_key(&srv, None));
        let _ = std::fs::remove_file(&marker);

        assert_eq!(r1, "1");
        assert_eq!(r2, "recovered");
        assert_eq!(r3, "1");
    }
}
