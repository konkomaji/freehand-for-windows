# Changelog

All notable changes to **Freehand for Windows** are documented here.

## [0.1.6] - 2026-12-15

### Fixed
- **First-run onboarding workflow (`Install` -> `Trust` -> `Login` -> `Model`):** Running `freehand.exe` unauthenticated or directly from `Downloads` now guides users cleanly through installing onto User `PATH`, trusting the folder, signing in via ChatGPT OAuth or API key (`Ctrl+V` / paste supported in secret prompts), and choosing a default model.
- **Spurious `401` WebSocket fallback & accidental CLI text at prompt:** Skips WebSocket upgrade attempts when unauthenticated, maps `401`/`403` cleanly without `"WebSocket fallback to HTTP SSE"` retries, intercepts `freehand login` / `freehand install` typed into the `›` prompt to open the interactive modal, and blocks unauthenticated sends with an inline `/login` prompt.
- **Native Windows text selection & cursor flicker:** Mouse capture is now **OFF** by default so click-drag text selection works natively in both Windows Terminal and legacy `conhost.exe` (via explicit `ENABLE_QUICK_EDIT_MODE`, `CP65001` UTF-8 setup, and `ENABLE_VIRTUAL_TERMINAL_PROCESSING`). Frame repaints wrap cursor hiding inside synchronized VT updates (`\x1b[?2026h`..`l`) and ignore idle mouse-move events.
- **Banner alignment & console contrast:** Updated `brand.rs` to exact upstream `brand.py` Braille coordinates with automatic 9-column pure-ASCII emblem fallback in legacy `conhost.exe`, and removed raw-mode startup `OSC 11` query flashing.
- **Self-install & SmartScreen workflow:** Added `freehand install`, `freehand uninstall`, and interactive `/install` to copy `freehand.exe` to `%LOCALAPPDATA%\Programs\Freehand\freehand.exe`, strip `Zone.Identifier` ADS, and register User `PATH`.

### Added
- Optional Authenticode code signing hooks in `.github/workflows/release.yml` (OV/EV `.pfx` via `WINDOWS_CERT_PFX` and Microsoft Azure Trusted Signing via `AZURE_*` secrets) plus Windows SmartScreen & SignPath Foundation documentation in `docs/installation.md`.

## [0.1.5] - 2026-12-15

### Added
- Complete standalone native Windows (`x86_64-pc-windows-msvc`) Rust workspace across 6 crates (`freehand-core`, `freehand-session`, `freehand-winpty`, `freehand-mcp`, `freehand-server`, `freehand-cli`).
- Self-contained vendored `assets/` (`prompt.md`, `model-icons.json`, `model-metadata.json`, and `assets/web/`) embedded into `freehand.exe` with zero external runtime dependencies.
- Full-screen VT interactive CLI harness (`tui.rs`, `render.rs`, `style.rs`, `brand.rs`, `meter.rs`):
  - Sunset braille banner, `dark`/`light`/`auto` (`OSC 11` / `COLORFGBG`) themes, CJK display width wrapping, Markdown/code/diff blocks, and 5,000-line exit scrollback dump.
  - Multiline composer with atomic `[Pasted text #N]` & `[Image #N]` tokens, `Ctrl+V` Win32 clipboard (`CF_DIB`, `BI_BITFIELDS`, `CF_HDROP`, `CF_UNICODETEXT`), `/` & `@` autocompletion, `!`/`!!` live shell runs, `Ctrl+F` search, `Ctrl+R` project history, `Ctrl+G` external editor, `Ctrl+O` expand/fold, `Alt+P`, `/vim`, `/mouse`, `Esc` interrupt, and `Esc Esc` rewind with 3-way Git merge.
- Pooled `reqwest::Client` connection reuse, Win32 Job Object process isolation (`KILL_ON_JOB_CLOSE`), `LockFileEx` locking, NTFS retry backoff in `atomic_write`, ConPTY (`CreatePseudoConsole`), TCP+Token MCP broker, and ACP v1 image/replay support.
