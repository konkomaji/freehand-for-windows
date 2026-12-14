# Changelog

All notable changes to **Freehand for Windows** are documented here.

## [0.1.5] - 2026-12-15

### Added
- Complete standalone native Windows (`x86_64-pc-windows-msvc`) Rust workspace across 6 crates (`freehand-core`, `freehand-session`, `freehand-winpty`, `freehand-mcp`, `freehand-server`, `freehand-cli`).
- Self-contained vendored `assets/` (`prompt.md`, `model-icons.json`, `model-metadata.json`, and `assets/web/`) embedded into `freehand.exe` with zero external runtime dependencies.
- Full-screen VT interactive CLI harness (`tui.rs`, `render.rs`, `style.rs`, `brand.rs`, `meter.rs`):
  - Sunset braille banner, `dark`/`light`/`auto` (`OSC 11` / `COLORFGBG`) themes, CJK display width wrapping, Markdown/code/diff blocks, and 5,000-line exit scrollback dump.
  - Multiline composer with atomic `[Pasted text #N]` & `[Image #N]` tokens, `Ctrl+V` Win32 clipboard (`CF_DIB`, `BI_BITFIELDS`, `CF_HDROP`, `CF_UNICODETEXT`), `/` & `@` autocompletion, `!`/`!!` live shell runs, `Ctrl+F` search, `Ctrl+R` project history, `Ctrl+G` external editor, `Ctrl+O` expand/fold, `Alt+P`, `/vim`, `/mouse`, `Esc` interrupt, and `Esc Esc` rewind with 3-way Git merge.
- Pooled `reqwest::Client` connection reuse, Win32 Job Object process isolation (`KILL_ON_JOB_CLOSE`), `LockFileEx` locking, NTFS retry backoff in `atomic_write`, ConPTY (`CreatePseudoConsole`), TCP+Token MCP broker, and ACP v1 image/replay support.
