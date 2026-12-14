# Developer Guide

## Prerequisites

- Windows 10/11 (`x86_64`)
- Rust toolchain targeting `x86_64-pc-windows-msvc`
- Git for Windows (`git.exe` + `bash.exe`)

> Note: All Rust dependencies are pinned cleanly in `Cargo.lock`. Embedded static files live inside `assets/` so building requires no parent directories or Python installation.

---

## Common Commands

```powershell
# Lint entire workspace with strict warnings-as-errors
cargo clippy --workspace --all-targets -- -D warnings

# Run all unit tests + native Windows integration tests (ConPTY, Win32 locks, Job Objects, mock SSE/ACP)
cargo test --workspace

# Run a single crate or targeted integration test quickly
cargo test -p freehand-core
cargo test -p freehand-cli --test integration

# Build optimized single-file release executable -> target\release\freehand.exe
cargo build --release -p freehand-cli
```

If dependencies are already cached locally (e.g. CI cache or air-gapped build), add `--offline` to any `cargo` command.

---

## Inspecting Session Artifacts & Traces

Every session writes inspectable artifacts to `%FREEHAND_HOME%\sessions\<id>\`:

- `transcript.json`: Exact items array (`{"items": [...]}`) sent to/received from model APIs.
- `.state/transcript.last_good.json`: Last accepted payload used for automatic `400`/`422` rollback.
- `log/trace/blobs.jsonl` & `requests.jsonl`: SHA256-deduplicated full HTTP payloads + per-call timings (`freehand trace <id> --request 1` / `freehand trace <id> --verify`).
- `log/journal.jsonl`: Structured turn/tool/compaction/edit/rewind timeline used by `freehand sessions export` and `--resume` replay.
- `log/outputs/*.txt`: Full untruncated stdout+stderr captures from `bash` tool runs.

---

## Adding Providers, Models, or CLI Commands

1. **Model Pricing & Windows:** Update `lookup_pricing` in `crates/freehand-core/src/agent.rs` and `context_window` / `services()` in `crates/freehand-session/src/session.rs`, or refresh embedded `assets/model-metadata.json`.
2. **Provider Wire Protocols:** Add or adjust payload translators in `crates/freehand-core/src/providers.rs` (`convert_transcript`, `pair_calls`, SSE parsers) and add round-trip unit tests.
3. **Interactive TUI:** Rendering widgets live in `crates/freehand-cli/src/render.rs`, `style.rs`, `brand.rs`, and `meter.rs`; input handling and modals live in `crates/freehand-cli/src/tui.rs`. All rendering should respect `style::clean_text` (no unescaped ANSI injection from untrusted tool output) and update `cached_blocks_len` only when blocks mutate.

---

## Testing Policy

- Never call real external LLM APIs from tests. Use loopback `TcpListener` HTTP/SSE or JSON-RPC harnesses (see `crates/freehand-cli/tests/integration.rs`).
- Never store API keys or `%FREEHAND_HOME%\auth.json` fixtures in git.
- Ensure any new Win32 handle wrapper implements `Drop` cleanly (`CloseHandle` / `ClosePseudoConsole` / `TerminateJobObject`).
