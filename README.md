<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="docs/assets/readme-header-dark.svg">
    <img src="docs/assets/readme-header-light.svg" alt="Freehand. Give the model a freehand!" width="640">
  </picture>
</p>

<p align="center">
  <a href="https://github.com/konkomaji/freehand-for-windows/actions/workflows/ci.yml"><img alt="Windows Rust CI" src="https://img.shields.io/github/actions/workflow/status/konkomaji/freehand-for-windows/ci.yml?branch=main&style=for-the-badge&logo=githubactions&logoColor=white&labelColor=0B0B0C&label=Windows%20CI"></a>
  <a href="https://arxiv.org/abs/2612.02442"><img alt="arXiv:2612.02442" src="https://img.shields.io/badge/arXiv-2612.02442-FF4A4A?style=for-the-badge&logo=arxiv&logoColor=white&labelColor=0B0B0C"></a>
  <img alt="Platform: Windows x64" src="https://img.shields.io/badge/Windows-x86__64%20MSVC-0E9FD8?style=for-the-badge&logo=windows&logoColor=white&labelColor=0B0B0C">
  <img alt="Language: Rust" src="https://img.shields.io/badge/Rust-v0.1.6-FF8A2A?style=for-the-badge&logo=rust&logoColor=white&labelColor=0B0B0C">
  <a href="LICENSE"><img alt="License: MIT" src="https://img.shields.io/badge/License-MIT-3A78FF?style=for-the-badge&labelColor=0B0B0C"></a>
</p>

<p align="center">
  <b>Built by Konko Maji with Antigravity (Gemini 4 Hydrogen)</b> · December 15, 2026<br>
  <sub>Native Windows Rust port of <a href="https://github.com/microsoft/FreeHand">microsoft/FreeHand</a> and the research paper <a href="https://arxiv.org/abs/2612.02442"><i>Freehand: The Bitter Lesson Comes to Agent Harnesses</i></a></sub>
</p>

---

# Freehand for Windows

**A native Windows (`x86_64-pc-windows-msvc`) Rust rewrite of [Freehand](https://github.com/microsoft/FreeHand)—built directly on Win32 primitives with zero Python, Node.js, or WSL runtime dependencies.**

> *"Give the model a shell, its own memory, and a meter—and let the model decide everything else."*
> — [*Freehand: The Bitter Lesson Comes to Agent Harnesses*](https://arxiv.org/abs/2612.02442) (December 2026)

Traditional agent harnesses bake in prescriptive multi-tool workflows, rigid prompt rules, and automated planning scaffolds. Both upstream benchmarks and the paper show that frontier models achieve higher scores at lower cost and latency when freed from those scaffolding cages. **Freehand for Windows** brings that minimalist philosophy natively to Windows 10 and Windows 11 as a single standalone executable (`freehand.exe`).

<p align="center">
  <img src="docs/assets/harness-overview.png" alt="Freehand harness overview: shell, self-managed transcript.json memory, and live meter" width="840">
</p>

---

## Visual Paper-to-Windows Mapping

Every mechanism from **microsoft/FreeHand (`v0.1.5`)** and **`arXiv:2612.02442`** maps directly onto native Windows subsystems inside this 6-crate Rust workspace:

<p align="center">
  <img src="docs/assets/paper-to-windows.svg" alt="Mapping of the 4 Freehand paper pillars to native Win32 Rust primitives" width="880">
</p>

<p align="center">
  <img src="docs/assets/windows-architecture.svg" alt="Freehand for Windows 6-crate modular architecture" width="880">
</p>

---

## Upstream Research Benchmarks (`arXiv:2612.02442`)

This port faithfully preserves the minimal prompt, single `bash` tool schema, self-managed `transcript.json` protocol, and `[harness]` meter evaluated in the original paper across five benchmarks and three frontier model families:

<p align="center">
  <img src="docs/assets/readme-header-benchmarks.png" alt="Upstream Freehand benchmarks showing 63.2% mean score, $3.41 mean task cost, and 31.7 min mean normalized time" width="840">
</p>

- **Frontier effectiveness:** Averaged across five benchmarks with `GPT-6-astra` and `Claude Opus 5.5` in the original study, Freehand achieved **63.2% mean score**, **$3.41 mean cost per task**, and **31.7 minutes** normalized task time versus first-party harnesses, OpenCode, Pi, and DeepSeek Harness.
- **Boundary condition:** The paper also documents that weaker/lower-tier models still benefit from structured first-party harnesses; use Freehand with frontier reasoning models for best results.

---

## Why Native Windows Rust?

| Upstream POSIX Concept | Native Windows Implementation in This Port |
| :--- | :--- |
| POSIX `bash -lc` + `os.setsid` process groups | **Win32 Job Objects** (`JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE`) cleanly terminating child trees on timeout or `Esc` (`crates/freehand-core/src/win.rs`) |
| `fcntl.flock` advisory locks | **Win32 `LockFileEx` / `UnlockFileEx`** exclusive byte-range locks across `auth.json`, `config.json`, `session.lock`, and snapshots |
| POSIX atomic `os.replace` | **`atomic_write`** with `sync_all()` + bounded backoff retries for NTFS Defender/Indexer sharing violations |
| Unix PTY (`pty.openpty` + `termios`) | **Win32 ConPTY** (`CreatePseudoConsole` / `ResizePseudoConsole`) with 1 MB UTF-8 ring buffer (`crates/freehand-winpty/src/conpty.rs`) |
| `xclip` / `pbpaste` image handling | **Win32 Clipboard** `CF_DIB` (`24bpp`, `32bpp`, `BI_BITFIELDS` masks), Explorer `CF_HDROP`, and UTF-16 `CF_UNICODETEXT` |
| Unix domain sockets (`AF_UNIX`) | **Loopback TCP (`127.0.0.1`) + 256-bit Constant-Time Token** broker (`subtle::ConstantTimeEq`) for persistent MCP daemons |
| System Python package assets | **100% self-contained** embedded `assets/prompt.md`, `model-metadata.json`, `model-icons.json`, and Web UI assets compiled into `freehand.exe` |

---

## Core Capabilities

### 1. ReAct Agent Runtime (`freehand-core`)
- **Single-tool discipline:** Identical `bash` tool specification (`assets/prompt.md` + `tool_specs`), preferring Git Bash / MSYS2 with seamless fallback to `pwsh.exe`, `powershell.exe`, or `cmd.exe`.
- **Self-managed memory & recovery:** `{"items": [...]}` transcripts tracked by SHA256; preserves in-flight items during mid-turn edits; restores `.state/transcript.last_good.json` on HTTP `400`/`422`; recovers from vision rejections (`strip_images`), incompatible reasoning blocks (`strip_reasoning`), and context overflow via forced compaction.
- **Pooled Streaming & WebSocket Steering:** Shared HTTP/2 + TLS `reqwest::Client` (`SSL_CERT_FILE` support for corporate proxies) across OpenAI Responses, Chat Completions, and Anthropic Messages—plus WebSocket `response.steer` mid-turn interruption/steering with automatic HTTP SSE fallback.

### 2. Full-Screen Native VT Terminal Harness (`freehand-cli`)
- **Alternate Screen + Scrollback Preservation:** Renders at up to 30/60 fps with dirty-frame skipping and block-level render caching; restores normal terminal buffer and dumps up to **5,000** lines into Windows Terminal / ConPTY scrollback upon exit.
- **Rich Visual Widgets:** Theme-adaptive `auto` / `dark` / `light` palettes (`COLORFGBG` + `OSC 11` detection), CJK display-width wrapping, Markdown headings/fenced code/tables/blockquotes, shaded unified `/diff` blocks, collapsible tool groups (`Ctrl+O`), and OKLCH shimmer + eighth-cell context bar.
- **Multiline Composer & Native Workflows:**
  - `Ctrl+V` pastes Windows clipboard screenshots (`CF_DIB` / `BI_BITFIELDS`), Explorer-copied images (`CF_HDROP`), or text; large pastes collapse into atomic `[Pasted text #N +L lines]` tokens.
  - `@` workspace file completion (`git ls-files` indexed `FileIndex`), `/` fuzzy slash-command & custom command palette, `!cmd` (share output) / `!!cmd` (local-only) live streamed shell runs.
  - `Ctrl+F` viewport search, `Ctrl+R` project-first prompt history, `Ctrl+G` external editor (`$VISUAL`/`$EDITOR`/`notepad.exe`), `Alt+P` quick model picker, `/vim` Vi composer mode, `/mouse` drag-to-copy toggle, `Esc` interrupt, and `Esc Esc` rewind with 3-way `git merge-file` restore.

### 3. Sessions, Snapshots, MCP, ACP & Web UI
- **22 Built-in Provider Presets & Gateways:** OpenAI, Anthropic, OpenRouter, Gemini, DeepSeek, Kimi, Qwen, Z.ai, Zhipu, MiniMax, xAI, Groq, Mistral, AWS Bedrock, Azure OpenAI / Foundry Claude, Google Vertex AI, plus `gateway` prefix routing.
- **3-Way Merge Git Snapshots (`freehand-session`):** Tracks changes in isolated `%FREEHAND_HOME%\snapshots\` repositories (excluding `node_modules/`, `target/`, nested `.git/`, and `> 1 MB` files) for safe `/diff`, `/undo`, and `/rewind` without cluttering your repo's `.git`.
- **MCP, ACP v1 & Embedded Web UI:** `freehand mcp` (stdio + HTTP/SSE + loopback TCP/Token daemon), `freehand acp` (JSON-RPC v1 with image inputs & session replay), and `freehand web` (loopback Axum server + embedded UI).

---

## Quick Start

### Prerequisites

- **Windows 10 or Windows 11 (`x86_64`)**
- **[Git for Windows](https://git-scm.com/downloads/win)** (`bash.exe` + `git.exe`)
- **[Rust toolchain](https://rustup.rs/)** (`x86_64-pc-windows-msvc`)

### Build from Source

```powershell
git clone https://github.com/konkomaji/freehand-for-windows.git
cd freehand-for-windows

# Verify lints & run full unit + integration test suite
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace

# Build optimized standalone binary -> target\release\freehand.exe
cargo build --release -p freehand-cli
```

### Usage Examples

```powershell
# Check Windows shell, Git, and proxy/CA setup
freehand doctor

# Authenticate via ChatGPT OAuth or any of 22 API key presets
freehand login
freehand login anthropic --default

# Start an interactive terminal session
freehand

# Continue last session in this directory, or resume by ID prefix
freehand -c
freehand --resume 20261215

# Headless execution & Schema 1 NDJSON streaming
freehand -p "Inspect build failures and propose a minimal fix"
freehand -p - --json < task.txt

# Inspect trace hashes, export HTML/Markdown, or check multi-harness cost stats
freehand trace --verify
freehand sessions export <id> --html -o session.html
freehand stats --days 30 --by-model
```

> **Security Note:** Like upstream Freehand, there is no OS sandbox or interactive tool-approval prompt—the model's commands run with your Windows user permissions. Project-local `AGENTS.md`, skills, commands, and hooks stay disabled until you explicitly trust a folder. Read [SECURITY.md](SECURITY.md) before running against untrusted codebases.

---

## Complete Documentation

- [**Documentation Index**](docs/README.md)
- [**Installation Guide**](docs/installation.md) — Prebuilt `freehand.exe` setup, SHA256 verification, building with Cargo, and provider authentication.
- [**Troubleshooting Guide**](docs/troubleshooting.md) — TLS/proxy certs, Git Bash vs WSL `bash.exe`, ConPTY/mouse/theme fixes, and diagnostics.
- [**Architecture & Paper Alignment**](docs/architecture.md) — Core ReAct loop, SHA256 transcript self-editing, compaction, tracing, and crate boundaries.
- [**CLI & Terminal Harness Guide**](docs/cli-and-tui.md) — Flags, subcommands, Schema 1 NDJSON spec, slash commands, `!`/`!!`, `@`, and TUI keybindings.
- [**Windows Native Internals**](docs/windows-internals.md) — Job Objects, `LockFileEx`, NTFS atomic writes, ConPTY, `BI_BITFIELDS` clipboard, and loopback TCP+Token daemons.
- [**Configuration & Integrations**](docs/configuration.md) — `%FREEHAND_HOME%`, 22 presets, gateways, trust, `AGENTS.md`, `SKILL.md`, custom commands, hooks, MCP, and ACP v1.
- [**Developer Guide**](docs/development.md) — Workspace setup, CI checks, trace debugging, and testing policy.

---

## Credits & Acknowledgments

- **Windows Native Rust Port (`freehand-for-windows`):** Built by **Konko Maji** with **Antigravity (Gemini 4 Hydrogen)** — December 15, 2026.
- **Original Upstream Project:** Ported from [**microsoft/FreeHand**](https://github.com/microsoft/FreeHand) (`v0.1.5`) by **Microsoft Corporation**, including borrowed branding SVGs, model metadata catalogs, web frontend assets, and paper benchmark visuals (`docs/assets/`).
- **Research Paper Citation:**

```bibtex
@article{zeng2026freehand,
  title   = {Freehand: The Bitter Lesson Comes to Agent Harnesses},
  author  = {Zeng, Zezi and Zhao, Yuke and Tian, Muzhao and Yang, Yifan and Dai, Qi and Liu, Bei and Qiu, Kai
             and Luo, Zhaoxin and Li, Ji and Fu, Rao and Castro, Carlos and Fu, Shengyu and Zhuang, Bohan
             and Zhu, Jihua and Luo, Chong},
  journal = {arXiv preprint arXiv:2612.02442},
  year    = {2026}
}
```

## Trademarks & License

Microsoft, Windows, PowerShell, ChatGPT, Codex, Claude, Gemini, OpenCode, and related names/logos are trademarks of their respective owners and are referenced strictly to credit upstream work or describe compatibility. This project is not endorsed by OpenAI, Anthropic, or Google.

Licensed under the [**MIT License**](LICENSE).
