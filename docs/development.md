# Developer guide

## Requirements

- Windows 10 or 11, x64
- Rust with the `x86_64-pc-windows-msvc` target. CI uses 1.96.0.
- Visual Studio C++ Build Tools
- Git for Windows
- Node.js, only for the web test

## Commands

```powershell
cargo clippy --workspace --locked --all-targets -- -D warnings
cargo test --workspace --locked
node --test tests/web/md_fence.test.js
cargo build --release --locked -p freehand-cli      # target\release\freehand.exe
```

CI runs the same four commands, then starts the program with `--version`, `doctor` and `status`.

For a faster loop, test one crate or the integration file:

```powershell
cargo test -p freehand-core
cargo test -p freehand-cli --test integration
```

## Where things live

| To change | Look in |
| :--- | :--- |
| Turn loop, retries, limits, prices (`lookup_pricing`) | `crates/freehand-core/src/agent.rs` |
| Wire formats and stream parsing | `crates/freehand-core/src/providers.rs` |
| Sign-in, keys, HTTP client | `crates/freehand-core/src/auth.rs` |
| Service presets, which settings a new session copies | `services()`, `config_from_settings()` in `crates/freehand-session/src/session.rs` |
| Flags and subcommands | `crates/freehand-cli/src/main.rs` |
| Slash commands and keys | `crates/freehand-cli/src/tui.rs` |
| Drawing and themes | `render.rs`, `style.rs`, `brand.rs` and `meter.rs` beside it |
| HTTP routes | `crates/freehand-server/src/server.rs` |
| Prompt, model data, web files | `assets/`, compiled into the program |

A new session copies only the keys that `config_from_settings()` names. Add new settings there, or `config.json` will
ignore them.

## Testing against a throwaway home

```powershell
$env:FREEHAND_HOME = "$env:TEMP\freehand-test"
cargo run -p freehand-cli -- doctor
```

## Rules

- Tests never call a real model API. Use a loopback `TcpListener`, as `crates/freehand-cli/tests/integration.rs` does.
- A change in behaviour comes with a test.
- Wrap Win32 handles in a type that releases them on drop.
- Clean untrusted text with `style::clean_text` before drawing it.
- Never commit keys, tokens or `auth.json`.
- If behaviour changes, update the matching guide and [Comparison with upstream](upstream-comparison.md).

## Releasing

1. Set `version` in `Cargo.toml` and run a build so `Cargo.lock` follows. The program reads its version from there.
2. Update `CHANGELOG.md` and the download names in `README.md` and `docs/installation.md`.
3. Push a tag that starts with `v`.

`.github/workflows/release.yml` builds the program, signs it if signing secrets exist, and publishes the zip, its SHA256
file and `freehand.exe`. The release workflow does not run the tests, so check that CI passed first.

| Signing method | Repository secrets |
| :--- | :--- |
| Certificate file | `WINDOWS_CERT_PFX` (base64), `WINDOWS_CERT_PASSWORD` |
| Azure Trusted Signing | `AZURE_TENANT_ID`, `AZURE_CLIENT_ID`, `AZURE_CLIENT_SECRET`, `AZURE_TRUSTED_SIGNING_ENDPOINT`, `AZURE_CODE_SIGNING_ACCOUNT_NAME`, `AZURE_CERT_PROFILE_NAME` |

Without these secrets the release is unsigned. The workflow has no SignPath step.
