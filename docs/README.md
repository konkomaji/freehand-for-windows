# Documentation

Welcome to the documentation for **Freehand for Windows** (`freehand-for-windows`).

## Guides

- [Installation Guide](installation.md) — Prebuilt GitHub Release download, SHA256 verification, PATH setup, Cargo build from source, and provider sign-in.
- [Troubleshooting Guide](troubleshooting.md) — Solutions for corporate TLS/CA certificates (`SSL_CERT_FILE`), WSL vs Git Bash shell selection, ConPTY/theme/mouse settings, `Ctrl+V` clipboard, and Git snapshots.
- [Architecture & Paper Alignment](architecture.md) — Core design from *Freehand: The Bitter Lesson Comes to Agent Harnesses* (`arXiv:2612.02442`), ReAct loop, `transcript.json` self-editing, compaction, and multi-crate layout.
- [CLI & Terminal Harness Guide](cli-and-tui.md) — Complete CLI flag/subcommand reference, Schema 1 NDJSON headless mode, interactive TUI panels, slash commands, `!`/`!!` shell execution, and keyboard shortcuts.
- [Windows Native Internals](windows-internals.md) — How Freehand maps POSIX concepts natively onto Win32: Job Objects, `LockFileEx`, NTFS atomic writes, ConPTY, clipboard DIB/`BI_BITFIELDS`/`CF_HDROP`, and local TCP+Token MCP daemons.
- [Configuration & Integrations](configuration.md) — `config.json`, `auth.json`, 22 built-in service presets, custom gateways, `AGENTS.md`/`CLAUDE.md` trust, `SKILL.md` skills, custom commands, hooks, MCP, and ACP v1.
- [Developer Guide](development.md) — Workspace build, `cargo clippy -- -D warnings`, unit & mocked integration tests, trace verification, and adding providers or TUI features.
