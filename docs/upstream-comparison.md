# Comparison with upstream

This page compares the port at commit `13a4e20` with [microsoft/FreeHand](https://github.com/microsoft/FreeHand) at
commit `31462c9`, both checked on 16 December 2026. The port started from upstream v0.1.5. Upstream has 21 commits after
that tag.

Most entries come from reading both code bases. Entries marked **(tested)** were reproduced with a built `freehand.exe`
and a local mock API.

## Known problems

### Core

- **Background jobs are killed when the command returns (tested).** The tool description tells the model to use
  `nohup CMD &`, but the Job Object ends it.
- **A custom `api_base` without `api_key_env` receives `OPENAI_API_KEY` (tested).**
- **Request bodies are not traced (tested).** `trace --verify` always checks 0 requests.
- Certificate errors are reported as network errors and retried without limit.
- `Esc` does not stop a request that is waiting for its first data.
- A tool call with malformed arguments runs an empty command and reports success.
- Non-English text can be damaged when a character is split between two network chunks.
- When compaction runs without explicit settings, its reserve and keep-recent budgets are 0 instead of 16,384 and
  20,000.

### Terminal

- After `/new`, `/fork` or `/resume`, live output and hooks stop working. Restart Freehand with `-c` or `--resume`
  instead.
- A service chosen with `/login` is not saved as the default.
- `/model` can keep the previous service's address and key for a built-in model of another service.
- `/rewind` can cut the conversation at the wrong message with Anthropic models or after a `!` command.
- If `!` is used before the first message, `AGENTS.md` and other context are not sent.
- Prompt history changes `\n` and `\r` inside Windows paths, such as `C:\new`. Do not share one `history` file with the
  Python version.

### Web interface

The page loads, but the browser files and the Rust server use different message formats. Replies do not appear, sessions
that contain commands fail to open, and terminals, Git actions and ChatGPT sign-in do not work. Many routes are missing.

### MCP and ACP

- The model is not told about servers added with `freehand mcp add` **(tested)**. Servers in `mcp.json` are announced but
  cannot be called.
- If a running broker returns an error, the tool call is made a second time.
- `session/cancel` in ACP waits for the turn to finish.

### Files and sessions

- A file over 1 MB excludes every file with the same name from undo.
- `gc` uses the folder's modification time, so it can delete a session you trashed recently.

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
| `31462c9` | Keep the Anthropic cache warm during long commands | No |
| `3c1f8a4` | Do not follow HTTP redirects for MCP servers | No |
| `ad92217` | AI/ML API service | No |
| `70464c2` | Store a copy of attached images for later turns | No |
| `c6cf586` | Send a service's key only to that service | No |
| `036da27` | Time out a stream that carries only keep-alives | No |
| `7011bcc` | Repair Chat requests after transcript edits | No |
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
