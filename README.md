<h1><img alt="" src="assets/logo.svg" width="36" height="36" /> Rs-Agent</h1>

<p>
  <a href="https://github.com/j5onrf/rs-agent"><img src="https://shieldcn.dev/badge/version-v0.9.8.svg?variant=secondary" alt="Version"></a>
  <a href="https://github.com/j5onrf/rs-agent"><img src="https://shieldcn.dev/badge/Rust.svg?variant=branded&brand=rust" alt="Language"></a>
  <a href="https://github.com/j5onrf/rs-agent/blob/main/LICENSE"><img src="https://shieldcn.dev/badge/license-MIT.svg?variant=secondary" alt="License"></a>
  <a href="https://github.com/j5onrf/rs-agent"><img src="https://shieldcn.dev/badge/status-beta.svg?variant=secondary" alt="Status"></a>
  <a href="https://j5onrf.github.io/railbot/"><img src="https://shieldcn.dev/badge/demo-live-22c55e.svg?variant=secondary" alt="Live Demo"></a>
</p>

<p>
  <strong>Sub-millisecond native Rust AI harness and shared core behind <a href="https://github.com/j5onrf/railbot">RailBot</a>.</strong><br />
  Direct streaming &nbsp;•&nbsp; Parallel 6-tool kernel &nbsp;•&nbsp; 3-stage resilient edits &nbsp;•&nbsp; Symlink sandbox &nbsp;•&nbsp; ACP &amp; Web&nbsp;UI
</p>

<p>
  <code>gguf</code> &nbsp;•&nbsp; <code>llama.cpp</code> &nbsp;•&nbsp; <code>railbot</code> &nbsp;•&nbsp; <code>t3code</code> &nbsp;•&nbsp; <code>local-first</code>
</p>

---

## <img alt="" src="assets/prompt.svg" width="24" height="24" /> One Core, Three Surfaces

`rs-agent` shares its core runtime modules directly with **RailBot** (both the built-in `24243` plugin and the standalone `railbot` crate) and **T3 Code**:

| Surface | Entrypoint | Purpose |
| :--- | :--- | :--- |
| **Shell Teleport** | `[shortcut]` (`lfm`, `ling`, …) | Sub-`0.2ms` workspace & profile router via `rs-context.md` |
| **Interactive CLI** | `ai` / `ai init [path]` | Terminal REPL (`~180t` pure chat default, or workspace agent with tools) |
| **RailBot Desktop/Web** | `rr` · `rail` · `rr web` | Single-binary desktop app & browser UI on `http://127.0.0.1:24243` ([Live Demo](https://j5onrf.github.io/railbot/)) |
| **T3 Code ADE** | `/t3` · `/t3 web` · `ai --bridge` | Stdio JSON-RPC 2.0 (ACP) bridge with diff gates, `$skills`, & `thought_level` |

**In-Session CLI Commands:**
`/p` profile • `/ms` model/keys • `/task` goal loop • `/t3` ADE • `/s` skills • `/b [1-7]` box theme • `/pad` spacing • `/tk` thinking view • `/com` compact • `/r` reset

---

## <img alt="" src="assets/prompt.svg" width="24" height="24" /> How the Core Works

```text
Input (CLI / RailBot HTTP+SSE / T3 ACP)
  ├── config.rs & profile.rs  ──▶ .env providers, AI_MAX_TOKENS ceilings, workspace auto-scaffold
  ├── skill.rs & mcp.rs       ──▶ nested skills/**/*.md + stdio MCP plugins (per-profile allowlist)
  ├── client.rs               ──▶ raw HTTP/SSE, wire reasoning strip, 2x retry, 15s model fallback
  ├── adapter.rs              ──▶ µs JSON/regex repair, path fix & gutter strip (2/3/4-bit quants)
  ├── tools.rs                ──▶ parallel read-only tools, 3-stage fuzzy edit, 30s shell timeout
  ├── security.rs             ──▶ symlink-canonicalized sandbox, extra_roots, .env & command gates
  └── state.rs                ──▶ 75% auto-compaction -> 0600 .rs/history.md (KV prefix preserved)
```

| Module | Core Responsibility |
| :--- | :--- |
| **`client.rs`** | Direct OpenAI/Gemini/Anthropic SSE without an external SDK. Strips prior-turn `reasoning_content` on the wire to keep `llama-server` KV prefix caches warm, retries transient errors (`Retry-After`), falls back across comma-separated `*_MODEL` lists after `15s` (`↳ <model>`), and aborts `<30ms` on cancel. |
| **`tools.rs`** | Dispatches read-only tools (`read_file`, `list_dir`, `search_code`) in parallel, applies edits via Exact $\rightarrow$ Indent-Delta $\rightarrow$ Levenshtein fuzzy match (5s guard) with inline diffs, blocks `.env` (including symlinks), and enforces a `30s` command timeout. |
| **`security.rs`** | Canonicalizes paths (even through nonexistent ancestors) to keep reads/writes inside the workspace + explicit `extra_roots`, catches `$HOME`/`~user` escapes, and gates risky shell commands (`rm`, `pip`, `sudo`). |
| **`adapter.rs`** | Opt-in (`adapters: true`) tool-call repair for 2-bit, 3-bit, and 4-bit quantized or small local models: in microseconds before tool execution, strips copied line gutters (`12: `), normalizes `/workspace/` paths and param aliases, and heals broken JSON/regex escapes (omit on cloud models). |
| **`state.rs`** | Auto-compacts older turns at 75% of `AI_MAX_TOKENS` / `ctx` (`/com [N\|on\|off]`), archiving verbatim turns to `0600` `.rs/history.md` while keeping the system prompt stable. |
| **`profile.rs` & `skill.rs`** | Resolves workspaces (`chat.md` sets `is_agent: false` with 0 tools; agent profiles enable tool tiers), auto-scaffolds new models, and loads flat or nested `skills/**/*.md` safely inside the skills root. |

---

## <img alt="" src="assets/railbot-button-e.svg" width="25" height="25" /> RailBot Surface

[<img alt="RailBot — Local-First Desktop & Web UI" src="assets/railbot-demo.png" />](https://j5onrf.github.io/railbot)

* **Multi-Project & Peer Calls:** Run independent workspaces concurrently with background streaming, `/sub <goal>` delegation, and `/call` read-only peer consultations (`→`/`←`/`⇄` links in the topbar, per-bot providers in **Settings → Projects**).
* **Themes & Bot Packs:** Built-in `Eldritch`, extensible `themes/*.json` presets (`Aistudio`, `Claude`, `Claude Light`, `Gemini`, `ChatGPT`, `Perplexity`, `T3dark`, `Noctalia`) with full CSS token pass-through (`chat_bubble: false`, `composer_highlight: false`, `composer_border`, `hover`, `icon_color`), live `+ Noctalia` catalog (`Dark`/`Light`) & wallpaper sync, `Geist`/`Inter`/`JetBrains Mono` fonts, and installable Bot Packs (`Vector` default / `Plush` / `Rail` / `Bot`, with `Off` default or `Blink`/`Pulse`/`Scan`/`Dash`/`Nod` hover animations).

---

## <img alt="" src="assets/prompt.svg" width="24" height="24" /> Efficiency, Profiles & Context Scaling

### Tool Tiers (`profiles/*.md`)

| Operational Tier | Frontmatter | Schema Cost | Workload |
| :--- | :--- | :---: | :--- |
| **Pure Chat** (`chat.md`) | *(or `ai`)* | **~180t** | Pure conversation, 0 tools, `Enter` submits in RailBot |
| **Pure Bash** | `purebash: true` | **~95t** | Single-tool shell dispatch (`run_command`) |
| **Core 4-Tool** | `core4: true` | **~480t** | 27B+ LLMs & cloud (`read`, `edit`, `write`, `run_command`) |
| **Native 6-Tool** | *(default)* | **~680t** | Full local code exploration (`+ list_dir`, `search_code`) |
| **+ Sub-Agent** | `delegate: true` | **+ ~100t** | Attaches isolated `delegate_task` sub-agent |

### Context Ceilings (`AI_MAX_TOKENS`)

Overflows spill to `.rs/scratchpad.log`; older turns compact to `.rs/history.md` at 75%:

| `AI_MAX_TOKENS` | `read_file` Ceiling | `run_command` Cap | `search_code` Cap |
| :--- | :---: | :---: | :---: |
| **`<= 16k`** | 250 lines | 20,000 chars | 30 matches |
| **`32k`** | 1,000 lines | 45,000 chars | 50 matches |
| **`64k`** | 2,000 lines | 90,000 chars | 75 matches |
| **`>= 128k`** | 4,000 lines | 180,000 chars | 100 matches |

<details>
<summary><b>Example Profile Frontmatter (<code>profiles/*.md</code>) &amp; Skills (<code>skills/**/*.md</code>)</b></summary>

```yaml
---
description: "High-Speed Coding & Systems Engineer"
adapters: true          # Heal JSON/regex, paths & gutters (2/3/4-bit quants & SLMs; omit on cloud)
core4: true             # Minimal 4-tool schema (~480t) for 27B+ / cloud (omit for 6-tool)
ctx: 65536              # Optional context ceiling override (defaults to AI_MAX_TOKENS)
reasoning_budget: 500   # Local: 0-10000 tokens (0 = off) | Cloud: low, medium, high, xhigh
memory: true            # Inject project-isolated rules from .rs/memory.md
purebash: true          # Single run_command tool (~95t). Omit for Core 4 / Native 6
delegate: true          # Attach isolated delegate_task sub-agent (+~100t)
mcp: photocraft         # Attach stdio MCP server(s)
mcp_tools: doc_new, doc_save  # Optional allowlist to keep local prefill low
---
```
* **Skills (`skills/**/*.md`):** Modular directives (flat or nested by category) toggled via `/s`, RailBot Settings, or T3 Code's `$` picker.
* **Global Rules (`system_instructions.md`):** Universal rules injected across all workspaces.

</details>

---

## <img alt="" src="assets/prompt.svg" width="24" height="24" /> Tested Models, Endpoints & Evals

| Tier | Tested Models | Workload |
| :--- | :--- | :--- |
| **Sub-27B** *(SLM)* | `Ling-3.0-tiny*` · `LFM3-1.7B` · `MiniCPM5-2B` | Tool calling, fast refactoring, single-turn edits |
| **27B+** *(LLM)* | `Qwen4-35B-A3B*` · `Inkling-2-Mini` · `Flint-v1.1-40B-A2.5B` · `Qwen4.0-27B` · `Qwen3.8-Flash` · `DeepSeek-V4.1` | Deep reasoning, complex logic, multi-turn loops |

*\* Primary edge baselines • Auto-discovers local `llama-server` on `http://127.0.0.1:8080`*

<details>
<summary><b>Agent Evaluation (<code>eva</code> 9-Stage Benchmark — Qwen4 100%, Flint 98.5%)</b></summary>

9-stage local benchmark (`AG-02`–`AG-10`): file CRUD, test verify, multi-file edit, exit discipline, whitespace match, stderr debug, ambiguous anchors, read-only abstention, and regex escaping.

| Rank | Model | Pass Rate | Par Efficiency | Agent Index |
| :---: | :--- | :---: | :---: | :---: |
| **1** | **Qwen4-35B-A3B** *(MTP)* | **100.0%** | **163.7%** | **100.0 (A+)** |
| **2** | **Flint-v1.1-40B-A2.5B** | **100.0%** | **112.8%** | **98.5 (A+)** |
| **—** | **Inkling-2-Mini** / **Ling-3.0-tiny** / **LFM3-1.7B** | *queued* | — | — |

Archived 5-Stage Baseline (Saturated at `100.0 A+`): `Inkling-2-Mini` (`185.7%`), `Surogate3.7-35B-A3B` (`185.7%`), `Flint-40B-A2.5B` (`185.7%`), `LFM3-1.7B` (`173.3%`), `Groot-19B-A3B` (`162.5%`), `Ling-3.0-tiny` (`162.5%`), `Sage-A1.5-35B` (`111.1%`).

</details>

<details>
<summary><b>CLI Box Themes (<code>/b [1-7]</code>) &amp; Thinking Display (<code>/tk</code>)</b></summary>

* **`/box 1–6`:** Compact header, `❯ ` prompt, `│ ` thinking gutter, dense layout (`pad: false`).
* **`/box 7` *(default)*:** 2-column profile HUD, ruled `────` composer, `/` menu, `∴` expanded thinking, spaced layout (`pad: true`).
* **`/think`:** Cycle between expanded `∴` italic (Box 7 default), `│ ` gutter (Boxes 1–6 default), or collapsed `∴ Thought for Xs` (`"showThinkingSummaries"` in `state.json`).

```yaml
╭─ ○ ────────────────────────────────────────╮
│  LFM3-1.7B                                 │
│  chat                                      │
╰────────────────────────────────────────────╯

· · ○ · · · · · · · · · · · · · · · · · · · · ·
·  LFM3-1.7B  · · · · · · · · · · · · · · · · ·
·  chat       · · · · · · · · · · · · · · · · ·
· · · · · · · · · · · · · · · · · · · · · · · ·

·  LFM3-1.7B  · · · · · · · · · · · · · · · · ·
·  chat       · · · · · · · · · · · · · · · · ·

╭─ ○ ────────────────────────────────────────╮
│  ╭────╮  LFM3-1.7B                         │
│  │ LF │  chat                              │
│  ╰────╯  git: master · clean               │
╰────────────────────────────────────────────╯

  ╭────╮  LFM3-1.7B
  │ LF │  chat · 2
  ╰────╯  git: master · clean

· · ○ · · · · · · · · · · · · · · · · · · · · ·
·  ╭────╮  LFM3-1.7B                · · · · · ·
·  │ LF │  lfm3                     · · · · · ·
·  ╰────╯  git: main · 6 modified   · · · · · ·
· · · · · · · · · · · · · · · · · · · · · · · ·

╭─── rs-agent v0.9.8 ──────────────────────────────────────────────────────────────────────╮
│   ╭────╮  Ling-3.0-tiny                    │ purebash · t256 · adp · mcp:photocraft(7)   │
│   │ Li │  artcraft/photocraft-l            │ Type / for commands · Tab completes         │
│   ╰────╯  git: main · clean                │ ─────────────────────────────────────────── │
│   ~/.config/rs-agent/projects/ling-tiny    │ ctx 8.2k · 15 steps · local                 │
╰──────────────────────────────────────────────────────────────────────────────────────────╯
```

</details>

---

## <img alt="" src="assets/prompt.svg" width="24" height="24" /> Setup & Developer Tools

### <img alt="" src="assets/prompt2.svg" width="18" height="18" /> Quick Start (Linux x86_64)

```bash
git clone https://github.com/j5onrf/rs-agent.git ~/.config/rs-agent
echo 'source ~/.config/rs-agent/rs-hook.sh' >> ~/.bashrc
source ~/.config/rs-agent/rs-hook.sh
```

<details>
<summary><b>Build from Source &amp; Developer Tools (<code>ms</code>, <code>newp</code>, <code>idx</code>, <code>ta</code>, <code>eva</code>)</b></summary>

```bash
cd ~/.config/rs-agent
cargo build --release --workspace
mkdir -p bin ~/.local/bin
cp target/release/ai bin/ai
cp target/release/ai bin/rs-agent
cp target/release/model-select bin/ms
ln -sf ~/.config/rs-agent/bin/ms ~/.local/bin/ms

echo 'source ~/.config/rs-agent/rs-hook.sh' >> ~/.zshrc
source ~/.config/rs-agent/rs-hook.sh
```

| Binary | Tool | Purpose |
| :--- | :--- | :--- |
| `ms` | **Model Select** | TUI for provider slots, `AI_MAX_TOKENS` (`4k`–`1M`), and round limits |
| `newp` | **New Project** | Scaffolds workspace, `.rs/config.json`, profile, and `rs-context.md` aliases |
| `idx` | **Index Map** | Generates token-dense Rust AST codebase maps (`index-map.txt`) |
| `ta` | **Test Agent** | 10-pass live suite verifying tools, sandbox, UI, and `--bridge` ACP |
| `eva` | **Eval Benchmark** | Full-stack `eval-stack` model evaluation runner |

</details>

<details>
<summary><b>Provider Cascade &amp; Governors (<code>~/.config/rs-agent/.env</code>)</b></summary>

* **Add keys:** Uncomment `*_API_KEY` lines in `~/.config/rs-agent/.env` (`CUSTOM1`..`CUSTOM9` for extra OpenAI-compatible endpoints).
* **CLI (`ai`):** Toggle active keys with `ms` or `/ms` (uses first uncommented key; all commented = local `:8080`).
* **RailBot (`rr` / `rail`):** Keep multiple keys active at once in **Settings → Providers** and assign per-project providers in **Settings → Projects**.

```env
# Rs-Agent Providers (.env)
# Leave all *_API_KEY lines commented with '#' to use local llama-server (:8080).

# ── 1. Google Gemini ──────────────────────────────────────────────────────────
#GEMINI_API_KEY="AQ.your-key-here"
GEMINI_MODEL="gemini-3.5-flash-lite, gemini-4-hydrogen, gemini-3.8-flash, gemini-decision-1"

# ── 2. OpenRouter ─────────────────────────────────────────────────────────────
#OPENROUTER_API_KEY="sk-or-v1-your-key-here"
OPENROUTER_MODEL="nvidia/nemotron-3.5-lightning:free, nvidia/nemotron-3.5-super-vl:free, nvidia/nemotron-3-ultra-550b-a55b:free, baidu/ernie-5.5-flash-preview:free, openrouter/free"

# ── 3. Custom Direct (CUSTOM1..CUSTOM9) ───────────────────────────────────────
#CUSTOM1_API_KEY="thk_live_your-key-here"
CUSTOM1_NAME="TokenHarbor"
CUSTOM1_URL="https://tokenharbor.ai/v1/chat/completions"
CUSTOM1_MODEL="deepseek-v4.1-flash:free, mimo-v2.6-flash:free"

#CUSTOM2_API_KEY="tl-your-key-here"
CUSTOM2_NAME="AMD Token Lab"
CUSTOM2_URL="https://api.tokenlab.amd.com/v1/chat/completions"
CUSTOM2_MODEL="DeepSeek-V4.1-Flash, DeepSeek-V4-Flash, Qwen3.8-27B, Gemma-4-31B-IT, MiniCPM-V-4.7-35B-A3B"

# ── 4. MCP & Runtime Governors ────────────────────────────────────────────────
#FIRECRAWL_API_KEY="fc-your-actual-api-key"
#RAILBOT_PORT="24243"
#LOCAL_PORT="8080"
#LOCAL_MODEL=""
AI_MAX_TOKENS="8192"
AI_MAX_AGENT_ROUNDS="10"
```

</details>

---

<div align="center">
  <a href="LICENSE">MIT License</a>
</div>
