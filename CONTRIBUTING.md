# Contributing to Freehand for Windows

Thank you for helping improve **Freehand for Windows**!

## Development Setup

- **OS:** Windows 10/11 (`x86_64-pc-windows-msvc`)
- **Toolchain:** Rust stable (`rustup` / `cargo`), Git for Windows (`bash.exe` + `git.exe`)

Run checks locally before opening a pull request:

```powershell
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
cargo build --release -p freehand-cli
```

## Guidelines

1. **Preserve the Bitter Lesson design:** Do not add hardcoded planning modes, multi-tool bloat, forced compaction heuristics that override the model unnecessarily, or hidden confirmation prompts (`AGENTS.md` / paper `arXiv:2612.02442`).
2. **Win32 resource hygiene:** Always wrap OS handles (`HANDLE`, `HPCON`) in RAII guards, use Win32 `FileLock` (`LockFileEx`) around persistent state mutations, and isolate child process trees inside Job Objects (`KILL_ON_JOB_CLOSE`).
3. **Never leak secrets:** Never log, commit, or embed credentials, OAuth tokens, or `%USERPROFILE%\.freehand\auth.json` contents in tests or fixtures.
4. **Add tests for every behavior change:** All model/API tests must use offline local mocks (never call live paid APIs from unit/integration tests).

See [docs/development.md](docs/development.md) for the full developer guide.
