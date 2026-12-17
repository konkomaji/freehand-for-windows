# Comparison with upstream

This page compares the port at commit `13a4e20`, with the fixes listed below, with
[microsoft/FreeHand](https://github.com/microsoft/FreeHand) at commit `31462c9`, both checked on 16 December 2026. The
port started from upstream v0.1.5. Upstream has 21 commits after that tag.

Most entries come from reading both code bases. Entries marked **(tested)** were reproduced with a built `freehand.exe`
and a local mock API.

## Known problems

### Web interface

The page loads, and session history now arrives in the shapes the page expects. Replies, terminals, Git actions and
ChatGPT sign-in have not been checked in a browser since the fixes, and some routes are still missing.

### MCP

- Servers in `mcp.json` are announced but cannot be called.

## Fixed on this branch

These problems were in the list above at commit `97696af`. Each fix has a test unless noted.

- Background jobs started with `nohup CMD &` survive a normal command exit. A timeout still ends them.
- A custom `api_base` without `api_key_env` no longer receives `OPENAI_API_KEY`.
- Request bodies are traced, so `trace --verify` checks them.
- Certificate errors are reported as certificate errors and are not retried. An unusable `SSL_CERT_FILE` is an error.
- `Esc` stops a request that is waiting for its first data.
- A tool call with malformed arguments reaches the model as an error instead of running an empty command.
- A character split between two network chunks stays whole.
- Compaction without explicit settings uses reserve and keep-recent budgets of 16,384 and 20,000.
- Live output and hooks keep working after `/new`, `/fork` and `/resume` (no test; checked in the code).
- A service chosen with `/login` is saved as the default, if its credentials work.
- `/model` no longer keeps the previous service's address and key for a built-in model of another service.
- `/rewind` cuts only at the person's messages.
- `AGENTS.md` and other context are sent with the first message, even after an early `!` command.
- Prompt history keeps Windows paths such as `C:\new` and uses the shared format.
- The model is told about servers added with `freehand mcp add`.
- If a running broker returns an error, the tool call is not made a second time.
- `session/cancel` in ACP returns without waiting for the turn.
- A file over 1 MB excludes only itself from undo.
- `gc` uses the time a session was trashed, not the folder's modification time.
- A trash id that points outside the trash is refused.

## Upstream features that are missing

| Area | Missing here |
| :--- | :--- |
| Services | GitHub Copilot, live model lists in `/model` |
| Terminal | `/clear`, `/branch`, `/diff PATH`, confirmation and choice of files or conversation in undo and rewind, full vim and Emacs keys, light or dark detection by asking the terminal |
| Web | Background server, worktree sessions, file and HTML previews, suggestions, usage limits |
| MCP | `${NAME}` in settings, brokers started on demand, image results, timeouts for stdio servers |
| ACP | Connecting the editor's MCP servers, live command output, snapshots, hooks |
| Hooks | JSON input, lists, a timeout per hook |
| Model requests | WebSocket through a proxy, extra Anthropic cache points, several fixes for single vendors |
| Trust | Upstream remembers the Git root. The port remembers the exact folder. |

The desktop app, the Python package and the container tools are not part of this port.

## Upstream changes after v0.1.5

| Upstream commit | Change | In the port |
| :--- | :--- | :--- |
| `31462c9` | Keep the Anthropic cache warm during long commands | Yes |
| `3c1f8a4` | Do not follow HTTP redirects for MCP servers | Yes |
| `ad92217` | AI/ML API service | No |
| `70464c2` | Store a copy of attached images for later turns | No |
| `c6cf586` | Send a service's key only to that service | Yes |
| `036da27` | Time out a stream that carries only keep-alives | Yes |
| `7011bcc` | Repair Chat requests after transcript edits | Yes |
| `ec4a24b` | Shrink large images | Has its own version with other limits |
| `2bcb41f` | Tidy a stopped turn while the lock is held | Already equivalent |
| `0b42bc5` | Rewind with glob-like file names | Not affected |
| `25f2c75` | Copilot context window | Not applicable |
| `5f69ac9`, `11ec6a0`, `2ff184f`, `a5e3ebe`, `b5d7ffa` | Web interface changes | Not compared one by one |

The rest are documentation, desktop, headless-session and workbench changes that were not compared in detail.

## What is the same

- The system prompt is identical.
- The transcript format and the `<context>` block follow upstream.
- The web files differ from current upstream only in `app.js`, `app.css`, `i18n.js` and `md.js`.
