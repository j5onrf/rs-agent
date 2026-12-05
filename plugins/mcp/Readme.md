# MCP plugins (`plugins/mcp/`)

`rs-agent` runs external MCP servers over stdio on demand, keeping core code untouched.

## Built-in Rust plugins

- `web`: DuckDuckGo search (`web_search`) and HTTP page text extraction (`web_read`, blocking private and loopback IPs unless `WEB_MCP_ALLOW_LOCAL=1`).
- `browser`: Lazy headless Chrome, Chromium, or Brave Origin control over CDP (`browser_open`, `browser_read`, `browser_click`, `browser_type`, `browser_eval`, `browser_close`). Set `BROWSER_BIN` to override browser detection.

## Registering a server

Add server entries to `~/.config/rs-agent/plugins/mcp/servers.json`. Commands, arguments, and `env` values expand `~` and `${VAR}`.

```json
{
  "servers": {
    "web": {
      "command": "${HOME}/.config/rs-agent/plugins/mcp/web/target/release/web-mcp",
      "args": [],
      "env": {}
    },
    "browser": {
      "command": "${HOME}/.config/rs-agent/plugins/mcp/browser/target/release/browser-mcp",
      "args": [],
      "env": {}
    },
    "photocraft": {
      "command": "${HOME}/.config/rs-agent/plugins/mcp/photocraft/mcp-bridge.sh",
      "args": [],
      "env": { "PHOTOCRAFT_AUTOSTART": "1" }
    }
  }
}
```

## Attaching servers to profiles

Servers are opt-in per profile via YAML frontmatter in `profiles/*.md`:

```yaml
---
description: "Web and browser assistant"
mcp: web, browser
mcp_tools: web_search, web_read, browser_open, browser_read
---
ROLE: Assistant with web and browser tools.
```

Omit `mcp_tools` to load every tool a server exports. Provide a comma-separated list to load only those tools and trim descriptions to their first sentence (`<= 120` chars), keeping small-model prompts short. The status bar displays `mcp:<server>` when unfiltered or `mcp:<server>(count)` when filtered.

## CLI inspection

```bash
ai mcp list                 # List configured servers and status
ai mcp list browser         # List tools exported by a server
ai mcp call web web_read '{"url":"https://example.com"}'
ai mcp schema web           # Export OpenAI-compatible tool schemas
```
