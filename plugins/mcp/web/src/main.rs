use reqwest::redirect::Policy;
use serde_json::{json, Value};
use std::net::{IpAddr, ToSocketAddrs};
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

const MAX_FETCH_BYTES: usize = 2 * 1024 * 1024;

fn is_forbidden_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => {
            let o = v4.octets();
            let is_cgnat = o[0] == 100 && (o[1] & 0xc0) == 64;
            v4.is_loopback() || v4.is_private() || v4.is_link_local() || v4.is_unspecified() || v4.is_multicast() || v4.is_broadcast() || is_cgnat
        }
        IpAddr::V6(v6) => {
            if let Some(mapped) = v6.to_ipv4_mapped() {
                return is_forbidden_ip(IpAddr::V4(mapped));
            }
            v6.is_loopback()
                || v6.is_unspecified()
                || v6.is_multicast()
                || (v6.segments()[0] & 0xfe00) == 0xfc00
                || (v6.segments()[0] & 0xffc0) == 0xfe80
        }
    }
}

fn check_public_url(raw: &str, allow_local: bool) -> Result<reqwest::Url, String> {
    let url = reqwest::Url::parse(raw).map_err(|e| format!("Invalid URL: {e}"))?;
    if !matches!(url.scheme(), "http" | "https") {
        return Err("Only http:// and https:// URLs are allowed".into());
    }
    let host = url.host_str().ok_or("Missing URL host")?;
    if allow_local {
        return Ok(url);
    }
    if host.eq_ignore_ascii_case("localhost") {
        return Err("Localhost blocked (set WEB_MCP_ALLOW_LOCAL=1 to allow)".into());
    }
    if let Ok(ip) = host.trim_matches(|c| c == '[' || c == ']').parse::<IpAddr>() {
        if is_forbidden_ip(ip) {
            return Err("Private/loopback IP blocked".into());
        }
        return Ok(url);
    }
    let port = url.port_or_known_default().unwrap_or(443);
    let addrs = (host, port).to_socket_addrs().map_err(|e| format!("DNS error: {e}"))?;
    let mut saw_ip = false;
    for a in addrs {
        saw_ip = true;
        if is_forbidden_ip(a.ip()) {
            return Err("Resolved to private/loopback IP".into());
        }
    }
    if !saw_ip {
        return Err("Host resolved to no addresses".into());
    }
    Ok(url)
}

fn decode_entities(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(pos) = rest.find('&') {
        out.push_str(&rest[..pos]);
        rest = &rest[pos..];
        if let Some(end) = rest[..rest.len().min(12)].find(';') {
            let ent = &rest[1..end];
            let rep = match ent {
                "amp" => Some('&'),
                "lt" => Some('<'),
                "gt" => Some('>'),
                "quot" => Some('"'),
                "apos" | "#39" | "#x27" => Some('\''),
                "nbsp" => Some(' '),
                _ if ent.starts_with("#x") || ent.starts_with("#X") => u32::from_str_radix(&ent[2..], 16).ok().and_then(char::from_u32),
                _ if ent.starts_with('#') => ent[1..].parse::<u32>().ok().and_then(char::from_u32),
                _ => None,
            };
            if let Some(ch) = rep {
                out.push(ch);
                rest = &rest[end + 1..];
                continue;
            }
        }
        out.push('&');
        rest = &rest[1..];
    }
    out.push_str(rest);
    out
}

fn html_to_text(html: &str, max_chars: usize) -> String {
    let low = html.to_ascii_lowercase();
    let bytes = html.as_bytes();
    let low_bytes = low.as_bytes();
    let mut raw_text = String::with_capacity(html.len() / 2);
    let mut i = 0;

    while i < bytes.len() {
        if bytes[i] == b'<' {
            let skip_tag = ["<script", "<style", "<noscript", "<svg"]
                .iter()
                .find(|&&t| low_bytes[i..].starts_with(t.as_bytes()));
            if let Some(tag) = skip_tag {
                let close = format!("</{}>", &tag[1..]);
                if let Some(rel) = low[i..].find(&close) {
                    i += rel + close.len();
                    raw_text.push('\n');
                    continue;
                }
            }
            if let Some(rel) = html[i..].find('>') {
                let tag_body = low[i + 1..i + rel].trim();
                let tname = tag_body.trim_start_matches('/').split_whitespace().next().unwrap_or("");
                if matches!(tname, "br" | "p" | "div" | "li" | "tr" | "h1" | "h2" | "h3" | "h4" | "h5" | "h6" | "section" | "article") {
                    raw_text.push('\n');
                } else {
                    raw_text.push(' ');
                }
                i += rel + 1;
                continue;
            }
        }
        if let Some(ch) = html[i..].chars().next() {
            raw_text.push(ch);
            i += ch.len_utf8();
        } else {
            break;
        }
    }

    let decoded = decode_entities(&raw_text);
    let mut out = String::with_capacity(decoded.len().min(max_chars));
    let mut blank_run = 0u8;
    let mut count = 0usize;
    let mut truncated = false;
    for line in decoded.lines() {
        let collapsed: String = line.split_whitespace().collect::<Vec<_>>().join(" ");
        if collapsed.is_empty() {
            blank_run = blank_run.saturating_add(1);
            if blank_run <= 1 && !out.is_empty() {
                out.push('\n');
                count += 1;
            }
        } else {
            blank_run = 0;
            if count >= max_chars {
                truncated = true;
                break;
            }
            out.push_str(&collapsed);
            out.push('\n');
            count += collapsed.chars().count() + 1;
        }
    }
    let trimmed = out.trim();
    if truncated || trimmed.chars().count() > max_chars {
        let clipped: String = trimmed.chars().take(max_chars).collect();
        format!("{clipped}\n...[truncated]")
    } else {
        trimmed.to_string()
    }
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

fn url_encode(s: &str) -> String {
    let mut out = String::with_capacity(s.len() * 2);
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => out.push(b as char),
            b' ' => out.push('+'),
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

fn parse_ddg_html(html: &str, limit: usize) -> Vec<(String, String, String)> {
    let mut results = Vec::new();
    let mut pos = 0;
    while results.len() < limit {
        let Some(rel) = html[pos..].find("result__a") else { break };
        let anchor_start = html[..pos + rel].rfind("<a").unwrap_or(pos + rel);
        let Some(tag_end_rel) = html[anchor_start..].find('>') else { break };
        let tag_hdr = &html[anchor_start..anchor_start + tag_end_rel];
        let href = tag_hdr
            .split("href=\"")
            .nth(1)
            .and_then(|s| s.split('"').next())
            .map(decode_entities)
            .unwrap_or_default();
        let target_url = if let Some(u) = href.split("uddg=").nth(1) {
            url_decode(u.split('&').next().unwrap_or(u))
        } else if href.starts_with("//") {
            format!("https:{href}")
        } else {
            href
        };
        let inner_start = anchor_start + tag_end_rel + 1;
        let Some(close_rel) = html[inner_start..].find("</a>") else { break };
        let title = html_to_text(&html[inner_start..inner_start + close_rel], 300);
        let next_pos = inner_start + close_rel + 4;
        let next_anchor = html[next_pos..].find("result__a").map(|n| next_pos + n).unwrap_or(html.len());
        let chunk = &html[next_pos..next_anchor];
        let snippet = if let Some(sr) = chunk.find("result__snippet") {
            if let Some(gt) = chunk[sr..].find('>') {
                let s0 = sr + gt + 1;
                let s1 = chunk[s0..].find("</").map(|e| s0 + e).unwrap_or(chunk.len());
                html_to_text(&chunk[s0..s1], 400)
            } else {
                String::new()
            }
        } else {
            String::new()
        };
        if !title.is_empty() && (target_url.starts_with("http://") || target_url.starts_with("https://")) {
            results.push((title, target_url, snippet));
        }
        pos = next_pos;
    }
    results
}

async fn fetch_limited(client: &reqwest::Client, url: &str) -> Result<(u16, String), String> {
    let mut resp = client.get(url).send().await.map_err(|e| format!("HTTP error: {e}"))?;
    let status = resp.status().as_u16();
    let mut buf = Vec::new();
    while let Some(chunk) = resp.chunk().await.map_err(|e| format!("Read error: {e}"))? {
        let take = (MAX_FETCH_BYTES - buf.len()).min(chunk.len());
        buf.extend_from_slice(&chunk[..take]);
        if buf.len() >= MAX_FETCH_BYTES {
            break;
        }
    }
    Ok((status, String::from_utf8_lossy(&buf).into_owned()))
}

async fn handle_call(client: &reqwest::Client, allow_local: bool, name: &str, args: &Value) -> Result<String, String> {
    match name {
        "web_search" => {
            let query = args.get("query").and_then(|v| v.as_str()).map(str::trim).filter(|s| !s.is_empty()).ok_or("Missing 'query'")?;
            let limit = args.get("max_results").and_then(|v| v.as_u64()).unwrap_or(6).clamp(1, 12) as usize;
            let url = format!("https://html.duckduckgo.com/html/?q={}", url_encode(query));
            let (status, body) = fetch_limited(client, &url).await?;
            if status >= 400 {
                return Err(format!("DuckDuckGo returned HTTP {status}"));
            }
            let items = parse_ddg_html(&body, limit);
            if items.is_empty() {
                return Ok(if body.to_ascii_lowercase().contains("anomaly") {
                    "DuckDuckGo rate-limited / bot-check triggered; try again or use web_read directly.".into()
                } else {
                    "No search results found.".into()
                });
            }
            let mut out = String::new();
            for (i, (title, link, snip)) in items.iter().enumerate() {
                out.push_str(&format!("{}. {}\n   {}\n", i + 1, title, link));
                if !snip.is_empty() {
                    out.push_str(&format!("   {}\n", snip));
                }
            }
            Ok(out.trim_end().to_string())
        }
        "web_read" => {
            let raw_url = args.get("url").and_then(|v| v.as_str()).map(str::trim).filter(|s| !s.is_empty()).ok_or("Missing 'url'")?;
            let max_chars = args.get("max_chars").and_then(|v| v.as_u64()).unwrap_or(8000).clamp(500, 24000) as usize;
            let checked = check_public_url(raw_url, allow_local)?;
            let (status, body) = fetch_limited(client, checked.as_str()).await?;
            if status >= 400 {
                return Err(format!("HTTP {status} reading {checked}"));
            }
            let text = if body.to_ascii_lowercase().contains("<html") || body.contains("</") {
                html_to_text(&body, max_chars)
            } else {
                body.chars().take(max_chars).collect()
            };
            Ok(text)
        }
        _ => Err(format!("Unknown tool: {name}")),
    }
}

#[tokio::main]
async fn main() {
    let allow_local = std::env::var("WEB_MCP_ALLOW_LOCAL").ok().as_deref() == Some("1");
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(20))
        .user_agent("Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36")
        .redirect(Policy::custom(move |attempt| {
            if attempt.previous().len() >= 5 {
                return attempt.stop();
            }
            match check_public_url(attempt.url().as_str(), allow_local) {
                Ok(_) => attempt.follow(),
                Err(_) => attempt.stop(),
            }
        }))
        .build()
        .unwrap_or_default();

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
                    "serverInfo": { "name": "web-mcp", "version": "0.1.0" }
                }
            }),
            "tools/list" => json!({
                "jsonrpc": "2.0", "id": id,
                "result": { "tools": [
                    {
                        "name": "web_search",
                        "description": "Search the web via DuckDuckGo and return titles, URLs, and snippets.",
                        "inputSchema": {
                            "type": "object",
                            "properties": {
                                "query": { "type": "string", "description": "Search query" },
                                "max_results": { "type": "integer", "description": "Max results (1-12, default 6)" }
                            },
                            "required": ["query"]
                        }
                    },
                    {
                        "name": "web_read",
                        "description": "Fetch an http/https webpage and extract clean readable text.",
                        "inputSchema": {
                            "type": "object",
                            "properties": {
                                "url": { "type": "string", "description": "Webpage URL" },
                                "max_chars": { "type": "integer", "description": "Max output characters (default 8000)" }
                            },
                            "required": ["url"]
                        }
                    }
                ]}
            }),
            "tools/call" => {
                let name = params.get("name").and_then(|v| v.as_str()).unwrap_or("");
                let args = params.get("arguments").cloned().unwrap_or_else(|| json!({}));
                match handle_call(&client, allow_local, name, &args).await {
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
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_ssrf_blocks_private_and_metadata_ips() {
        assert!(is_forbidden_ip("127.0.0.1".parse().unwrap()));
        assert!(is_forbidden_ip("169.254.169.254".parse().unwrap()));
        assert!(is_forbidden_ip("100.64.0.1".parse().unwrap()));
        assert!(is_forbidden_ip("10.0.0.5".parse().unwrap()));
        assert!(is_forbidden_ip("192.168.1.1".parse().unwrap()));
        assert!(is_forbidden_ip("::1".parse().unwrap()));
        assert!(!is_forbidden_ip("1.1.1.1".parse().unwrap()));
        assert!(check_public_url("file:///etc/passwd", false).is_err());
        assert!(check_public_url("http://127.0.0.1:8080", false).is_err());
        assert!(check_public_url("http://127.0.0.1:8080", true).is_ok());
    }

    #[test]
    fn test_html_to_text_and_ddg_parser() {
        let html = "<html><head><style>body{}</style><script>alert(1)</script></head><body><h1>Hello &amp; Welcome</h1><p>Line &lt;1&gt;</p></body></html>";
        assert_eq!(html_to_text(html, 500), "Hello & Welcome\n\nLine <1>");

        let ddg = r#"<div class="result"><a rel="nofollow" class="result__a" href="//duckduckgo.com/l/?uddg=https%3A%2F%2Fexample.com%2Fdocs">Example Docs</a><a class="result__snippet">Read &quot;the&quot; docs.</a></div>"#;
        let parsed = parse_ddg_html(ddg, 5);
        assert_eq!(parsed, vec![("Example Docs".into(), "https://example.com/docs".into(), "Read \"the\" docs.".into())]);
    }
}
