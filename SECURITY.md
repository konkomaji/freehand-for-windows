# Security Policy

## Credential Storage & Isolation

- OAuth tokens and API keys are stored under `%FREEHAND_HOME%\auth.json` (default `%USERPROFILE%\.freehand\auth.json`) protected by exclusive Win32 `LockFileEx` locks (`crates/freehand-core/src/win.rs`).
- Shell commands execute with filtered environment variables (`crates/freehand-core/src/shellenv.rs`) honoring allow/exclude policies so ambient secrets are not exposed unintentionally.
- Local MCP daemons (`crates/freehand-mcp/src/mcp.rs`) bind strictly to loopback `127.0.0.1` and require a per-process 256-bit constant-time-verified authentication token (`subtle::ConstantTimeEq`).
- The embedded Web UI server (`crates/freehand-server`) binds to `127.0.0.1`, enforces loopback `Host`/`Origin` checks, and uses bearer/ticket authentication.
- Project-level instructions (`AGENTS.md`, `CLAUDE.md`), project skills, `.freehand/commands/`, `.freehand/mcp.json`, and lifecycle hooks are disabled by default until you explicitly trust a folder.

## Reporting a Vulnerability

Please report security issues privately using **GitHub Security Advisories** (`Security` tab -> `Report a vulnerability`) rather than opening a public issue. Include reproduction steps, affected crate/version, and impact.
