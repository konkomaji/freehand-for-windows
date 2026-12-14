# CLI & Terminal Harness Guide

## Global Flags (`freehand.exe`)

| Flag | Description |
| :--- | :--- |
| `-p, --print <PROMPT\|->` | Run headlessly for one user turn (`-` reads prompt from `stdin`) |
| `--json` | Emit Schema 1 NDJSON event stream in `-p` mode |
| `-c, --continue` | Continue the most recent session in the current folder |
| `--resume <ID>` | Resume a session by ID or unique prefix |
| `--fork` | Fork the resumed/continued session before starting |
| `-C, --dir <PATH>` | Override working directory |
| `-m, --model <MODEL>` | Override default model |
| `--provider <NAME>` | Override wire format (`openai-responses`, `openai-chat`, `anthropic`) |
| `--effort <TIER>` | Override reasoning effort (`none`, `low`, `medium`, `high`, `xhigh`, `max`) |
| `--allow-project-instructions` | Trust `AGENTS.md` / `CLAUDE.md`, skills, and hooks in `--dir` |
| `--no-project-instructions` | Explicitly run without loading project-level instructions/hooks |
| `--max-turns <N>` | Limit agent loop iterations for the session |

---

## Subcommands

- `freehand login [service]` (`chatgpt`, `anthropic`, `openai`, `openrouter`, `gemini`, `deepseek`, `bedrock`, `azure`, `azure-claude`, `vertex`, etc.)
  - Supports `--api-key`, `--key-env`, `--api-base`, `--provider`, `--region`, `--resource`, `--deployment`, `--project`, `--no-browser`, and `--default`. Interactive prompts hide pasted API keys cleanly via raw console input.
- `freehand logout [service]` — Remove ChatGPT OAuth session or saved API key.
- `freehand status` — Show Freehand version, home path, resolved shell, default model/provider, and credential summary.
- `freehand models [--all] [--provider ID] [--sync]` — Query live `/models` endpoint or sync remote metadata from `models.dev/api.json` into `%FREEHAND_HOME%\models.json`.
- `freehand sessions [--all]`
  - `freehand sessions export <id> [--html|--md] [-o FILE]` — Export HTML (dark/light responsive CSS) or Markdown transcript.
  - `freehand sessions rm <id>` — Move session directory safely to `%FREEHAND_HOME%\trash\` under `session.lock`.
- `freehand trace [session_id] [--request N] [--verify]` — Inspect traced API calls or verify SHA256 integrity of `blobs.jsonl`.
- `freehand skills` — List discovered `SKILL.md` skills across global and trusted project roots.
- `freehand mcp [list|add|remove|tools|call|daemon]` — Manage MCP servers (`--url`, `--header K=V`, `--env K=V`, `-- Command Args...`) and inspect or invoke tools directly (optionally backed by a loopback TCP+Token daemon).
- `freehand acp` — Run Agent Client Protocol v1 over stdio JSON-RPC (`initialize`, `session/new`, `session/load` history replay, `session/prompt` text+images+resources, `session/cancel`).
- `freehand web [--port N] [--no-browser] [--stop]` — Launch or stop the local Axum HTTP UI (`127.0.0.1`).
- `freehand stats [--days N] [--by-model]` — Aggregate Freehand, Codex CLI, and Claude Code local usage and costs.
- `freehand doctor` — Verify resolved shell (`bash.exe` / `pwsh.exe`), `git --version`, proxy/CA env (`SSL_CERT_FILE`), and home directory.
- `freehand gc [--days N] [--dry-run]` — Clean expired trashed sessions older than `N` days.
- `freehand check [--live]` — Validate `config.json` and credentials (or probe live `/models` with `--live`).

---

## Headless JSON Stream (Schema 1)

Running `freehand -p "task" --json` writes newline-delimited JSON objects to `stdout`:

- `{"schema": 1, "type": "session_start", "session_id": "...", "model": "...", "provider": "...", "cwd": "..."}`
- `{"schema": 1, "type": "model_call", "turn": 1, "model": "..."}`
- `{"schema": 1, "type": "delta", "kind": "text" | "reasoning", "text": "..."}`
- `{"schema": 1, "type": "tool_start", "call_id": "...", "name": "bash", "args": {...}}`
- `{"schema": 1, "type": "tool_end", "call_id": "...", "name": "bash", "result": "..."}`
- `{"schema": 1, "type": "compaction", "tokens_before": ..., "estimated_after": ..., "fallback": false, "error": null}`
- `{"schema": 1, "type": "result", "status": "completed", "summary": "..."}`

---

## Interactive Terminal Harness

Launching `freehand` enters an alternate-screen `crossterm` VT workspace featuring:

- **Exit Scrollback Preservation:** Leaving Freehand restores the main buffer and writes up to **5,000** rendered lines back to Windows Terminal / ConPTY stdout so full history remains scrollable natively.
- **Themes & Layout:** `DARK`, `LIGHT`, and `auto` (reads `COLORFGBG` or probes terminal luminance over `OSC 11`), CJK-aware width calculation/wrapping, sanitized ANSI rendering, unified colored diffs (`/diff`), collapsible grouped tool blocks (`Ctrl+O`), and OKLCH shimmer + `Slam` milestone stages.
- **Composer Inputs:**
  - **Bracketed & Image Paste (`Ctrl+V`):** Multi-line pastes (`>= 4` lines or `>= 300` chars) collapse into atomic `[Pasted text #N +L lines]` tokens; clipboard screenshots (`CF_DIB` / `BI_BITFIELDS` / Explorer `CF_HDROP`) attach automatically as `[Image #N]`. Dragged/quoted Windows image paths (`"C:\...\shot.png"`) are automatically prepared via Lanczos resize to fit `image_max_bytes`.
  - **File Mentions (`@`):** Live fuzzy/prefix completion backed by `git ls-files` (`FileIndex`, 15s cache).
  - **Inline Shell (`!cmd` / `!!cmd`):** Streams command output live inside the log (`!` attaches output as context for the model; `!!` stays local).
  - **Editor & History:** `Ctrl+G` opens `$VISUAL` / `$EDITOR` / `notepad.exe`; `Up`/`Down` walks multiline drafts cleanly before cycling project-first `history`; `Ctrl+R` opens interactive reverse search; `/vim` enables Vi normal/insert composer bindings; `/mouse` toggles between wheel/drag-copy capture and native terminal selection.
