# Security

## What Freehand does not protect you from

- **There is no sandbox and no approval prompt.** The model's commands run with your Windows permissions.
- **Commands see your environment variables by default**, including API keys. Filtering exists, but it works only through
  `shell_environment_policy` in a single session's `config.json`.
- **Keys are stored in plain text** in `%FREEHAND_HOME%\auth.json`. Freehand does not change the file's permissions.
- **Session files can contain secrets.** Transcripts, command output and traces are saved under
  `%FREEHAND_HOME%\sessions`.
- **A custom address can receive your OpenAI key.** If you set `api_base` without `api_key_env`, Freehand sends
  `OPENAI_API_KEY` there. Always set both.
- **`pre_bash` hooks are not a security control.** If the hook times out or cannot start, the command still runs. Hooks
  also stop after `/new`, `/fork` and `/resume`.

Use a virtual machine or a separate Windows account for code you do not trust.

## What it does protect

- **Project files that steer the model** (`AGENTS.md`, `CLAUDE.md`, project skills, commands and `.freehand\mcp.json`)
  are ignored until you trust the folder. Hooks come only from your own `config.json`, so a project cannot add one.
- **The web server** listens on `127.0.0.1` only, checks the `Host` and `Origin` headers, and requires a token for its
  API. Static files and icons need no token.
- **The MCP broker** listens on `127.0.0.1` only and requires a random 192-bit token, compared in constant time.

## Report a vulnerability

Use **Security → Report a vulnerability** on
[GitHub](https://github.com/konkomaji/freehand-for-windows/security), not a public issue. Include the version, the steps
and the effect.
