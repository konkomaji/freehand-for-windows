# Changelog

All notable changes to **Freehand for Windows** are documented here.
Release numbering stays aligned with upstream [**microsoft/FreeHand**](https://github.com/microsoft/FreeHand) (`v0.1.5`); earlier Windows preview iterations are archived as **Beta** pre-releases (`beta-1`, `beta-2`).

## [Unreleased]

Changes on `main` since the v0.1.5 release.

### Fixed
- `max_turns` and `max_cost_usd` in `config.json` now apply to new sessions.
- A run with a cost limit stops if the model's price is unknown. Before, the limit was ignored.
- Numeric error codes from gateways are recognised, so rate limits are retried.
- Spaces and line breaks around stored API keys are removed.
- Skills and commands saved with a UTF-8 byte-order mark load correctly.
- Combining marks stay with their letter when the composer wraps.
- In the web files, a code block closes only on a matching bare fence.

### Changed
- Updated `base64`, `crossterm`, `dirs`, `rand`, `rusqlite`, `sha2`, `tokio-tungstenite` and `windows-sys`.
- CI runs the web Markdown test and uses newer GitHub Actions.

### Documentation
- Rewrote every guide against the source code, and added a
  [comparison with upstream](docs/upstream-comparison.md) that lists known problems.
- The 0.1.5 notes below are kept as published. Some of their claims were wrong. Requests use HTTP/1.1, not HTTP/2. The
  web interface does not work. The "120Hz" figure is how often keys are read, not how often the screen is drawn.

## [0.1.5] - 2026-12-15

### Added & Refined (Latest Stable Windows Native Release — Upstream `v0.1.5`)
- **Responsive Resize, Soft-Wrapping Composer & Row-Diff 120Hz Rendering (`tui.rs`, `render.rs`, `style.rs`):**
  - Direct **row-diff** frame painting + batch stdin event draining (`while event::poll(Duration::ZERO)`) inside `\x1b[?2026h`..`l` at 8ms active / 20ms idle polling, eliminating typing latency, `KeyEventKind::Release` delays, streaming stutter, and cursor jumping.
  - Dynamic `LogBlock::Banner` reflow on terminal resize, strict ANSI-aware row clipping (`style::clip_ansi`), and `Clear(ClearType::All)` reset on `Event::Resize` / `Ctrl+L` so stretching or shrinking the terminal window never corrupts layout.
  - Soft-wrapping multiline prompt composer (`wrap_composer_lines`, up to 12 visible rows) tracking cursor visual row/column across long lines instead of horizontal clipping.
  - Faithful upstream `tui.py` layout: edge-to-edge divider rules, clean `"Ask anything · / commands · @ files"` placeholder, and uncluttered `<model>   ? for shortcuts` (left) + `context <bar>   $cost` (flush right) footer.
  - Default mouse wheel scrolling + click-and-drag visual highlight + gutter-stripped clipboard copy (`Shift+Drag` in Windows Terminal or `/mouse` toggles raw terminal selection).
- **Direct Win32 Browser OAuth (`ShellExecuteW`) & Non-Blocking PKCE (`win.rs`, `auth.rs`, `tui.rs`):**
  - Replaced `cmd.exe /C start` across `/login`, `freehand login`, and `freehand web` with Win32 `ShellExecuteW` (`win::open_url`), preserving full `&` query strings cleanly with zero console leakage.
  - Added non-blocking cancellable `OAuthWaiting` modal (`C` copy link, `Esc` cancel) and 3s socket timeout in `wait_for_callback` against browser TCP preconnects.
- **Full 22-Provider Parity & Onboarding (`providers.rs`, `auth.rs`, `agent.rs`, `main.rs`):**
  - Ported `providers.py::_chat_effort` & `fill_empty` across OpenRouter, DeepSeek, Kimi, GLM-5.3+, MiniMax, Qwen, Mistral, Groq, Gemini, xAI, and OpenAI; fixed Vertex AI ADC `oauth2.googleapis.com/token` exchange & `:streamRawPredict`; added Bedrock Bearer & Azure `api-key` headers; automatically bypasses WebSockets under proxies/`SSL_CERT_FILE`, disables WS permanently per session on fallback (`http-fallback` with partial stream reset), adds 25s WS ping keepalives, and short-circuits structured `StreamFailure` / quota / HTTP `401`/`403`/`429` errors with clean actionable messages instead of fallback retries or raw JSON dumps.
  - Automatic first-run setup (`Install` -> `Trust` -> `Login` (`{region}`/`{resource}`/`{project}`, `Ctrl+V` keys) -> `Model`), `freehand install` (`Zone.Identifier` removal + User `PATH`), and CI Authenticode hooks (`SignPath Foundation`, `Azure Trusted Signing`, `WINDOWS_CERT_PFX`).
- **Core Native Architecture (`freehand-core`, `freehand-session`, `freehand-winpty`, `freehand-mcp`, `freehand-server`):**
  - Zero-dependency embedded `assets/`, Win32 Job Objects (`KILL_ON_JOB_CLOSE`), `LockFileEx`, NTFS `atomic_write`, ConPTY (`CreatePseudoConsole`), `CF_DIB`/`BI_BITFIELDS`/`CF_HDROP` clipboard, loopback TCP+Token MCP daemon, ACP v1, and 3-way Git merge snapshots.

## Windows Preview (Beta 2) - 2026-12-15
- Beta pre-release: Win32 `ShellExecuteW` browser dispatch, non-blocking `OAuthWaiting`, Google Vertex ADC token refresh, and 22-provider parity (consolidated into `0.1.5`).

## Windows Preview (Beta 1) - 2026-12-15
- Beta pre-release: First-run onboarding, `freehand install`, aligned banner, synchronized VT framing, and CI Authenticode signing hooks (consolidated into `0.1.5`).
