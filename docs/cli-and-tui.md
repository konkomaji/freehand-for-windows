# CLI and terminal guide

## Starting Freehand

```powershell
freehand                          # interactive session in this folder
freehand "fix the failing test"   # interactive, with a first message
freehand -p "explain this repo"   # one answer, then exit
Get-Content task.txt | freehand -p - --json
```

| Flag | Effect |
| :--- | :--- |
| `-p`, `--print PROMPT` | Run one message without the terminal interface. `-` reads it from standard input. |
| `--json` | With `-p`, print events as JSON lines |
| `-c`, `--continue` | Continue the newest session in this folder |
| `--resume ID` | Resume a session by id or the start of one. If several match, the newest wins. |
| `--fork` | With `-c` or `--resume`, work on a copy |
| `-C`, `--dir PATH` | Working folder |
| `-m`, `--model NAME` | Model for a new session |
| `--provider NAME` | `openai-responses`, `openai-chat` or `anthropic`, for a new session |
| `--effort LEVEL` | `none`, `low`, `medium`, `high`, `xhigh` or `max`, for a new session |
| `--max-turns N` | Most model calls per message, for a new session. The default is 1,000. |
| `--allow-project-instructions` | Trust this folder. **The choice is saved.** |
| `--no-project-instructions` | Do not trust this folder. **The choice is saved.** |

`-m`, `--provider`, `--effort` and `--max-turns` have no effect with `-c` or `--resume`.

With `-p`, the exit code is 0 when the run ends normally and 1 on an error. `-p` runs have no undo, hooks or WebSocket
steering.

## Subcommands

| Command | Effect |
| :--- | :--- |
| `login [SERVICE]` | Sign in to ChatGPT (the default) or save a service's key. See [Configuration](configuration.md#services). |
| `logout [SERVICE]` | Remove the ChatGPT sign-in (the default) or a saved key |
| `status` | Version, home folder, shell, default model, sign-in and names of saved keys |
| `models [--provider ID] [--all]` | List the models the service reports |
| `models --sync` | Save model data from models.dev to `models.json`. It currently affects context sizes only. |
| `sessions [--all]` | List sessions for this folder, or for every folder |
| `sessions export ID [--html\|--md] [-o FILE]` | Export a session. HTML is the default. Without `-o` it goes to standard output. |
| `sessions rm ID` | Move a session to the trash folder |
| `trace [ID] [--request N]` | List model calls with model, time and error |
| `trace --verify` | Verify stored request blobs. Requests are not stored yet, so it always finds 0. |
| `skills` | List skills found for this folder |
| `mcp …` | Manage MCP servers. See [Configuration](configuration.md#mcp). |
| `acp` | Serve the Agent Client Protocol on standard input and output |
| `web [--port N] [--no-browser] [--stop]` | Start the local web interface in the foreground. **It is not usable yet.** See [Known problems](upstream-comparison.md#known-problems). |
| `stats [--days N] [--by-model]` | Token use and cost from Freehand, Codex CLI and Claude Code. The default is 7 days. |
| `doctor` | Show the version, home folder, shell, Git, and proxy and certificate variables |
| `gc [--days N] [--dry-run]` | Delete old sessions from the trash folder. The default is 30 days. |
| `check [--live]` | Check that settings parse and a credential exists. `--live` also asks the service for its models. |
| `install`, `uninstall` | Add or remove the program in `%LOCALAPPDATA%\Programs\Freehand` and your user `PATH` |

`gc` judges age by the folder's modification time, not by when you deleted the session. An old session that you trash
today can be removed by the next `gc`.

## JSON output

`freehand -p "task" --json` prints one object per line. Every object has `"schema": 1`.

| `type` | Other fields |
| :--- | :--- |
| `session_start` | `session_id`, `model`, `provider`, `cwd` |
| `model_call` | `turn`, `model` |
| `delta` | `kind` (`text` or `reasoning`), `text` |
| `tool_start` | `call_id`, `name`, `args` |
| `tool_end` | `call_id`, `name`, `result` |
| `compaction` | `tokens_before`, `estimated_after`, `fallback`, `error` |
| `result` | `status`, `summary` |

`status` is `replied` after a normal answer. Other values are `interrupted`, `stopped_max_turns`, `stopped_max_cost`,
`stopped_usage_limit`, `context_full` and `error`. Retries are not reported.

## The terminal interface

### First run

1. If the program is running from a `Downloads` folder and is not installed, it offers to install itself.
2. It asks whether you trust the folder.
3. If there is no usable credential, it opens the sign-in list, then the model list.

A service chosen here applies to this session only. To save it as the default, use `freehand login SERVICE --default`.

### Slash commands

| Command | Effect |
| :--- | :--- |
| `/help` | Commands and keys |
| `/new` | Start a new session |
| `/resume` | Pick from recent sessions, up to 30 |
| `/fork` | Continue in a copy of this session |
| `/rename TITLE` | Rename the session |
| `/export [html\|md\|FILE]` | Export to a file. The default is `freehand-<id>.html` in the working folder. |
| `/diff [all]` | File changes since the last message, or in the whole session |
| `/undo [force]` | Restore files to before the last turn. **It does not ask first.** |
| `/rewind` | Go back to an earlier message, restoring files and conversation together |
| `/model [NAME\|SERVICE]` | Choose a model for this session from a built-in list, or type a name |
| `/effort [LEVEL]` | Reasoning effort for this session |
| `/login`, `/logout` | Add or remove a credential |
| `/copy` | Copy the last reply |
| `/copy code` | Copy the last code block. `/copy N` copies the Nth from last. |
| `/context` | Open `transcript.json` in your editor, then load the changes |
| `/status`, `/usage` | Session, model, tokens and cost. Both show the same page. |
| `/skills`, `/mcp` | List skills, or MCP servers |
| `/theme [auto\|dark\|light]` | Colours. Saved. |
| `/thinking [titles\|full\|off]` | How much reasoning to show. Saved. |
| `/vim` | A few vi keys in the composer: `i a h l 0 $ x`. Not saved. |
| `/mouse` | Switch between in-app mouse handling and the terminal's own selection. Not saved. |
| `/install` | Install the program to `PATH` |
| `/init`, `/review` | Built-in prompts |
| `/quit`, `/exit`, `/q` | Leave |

Your own [commands and skills](configuration.md#skills-and-commands) also appear here. The menu matches from the start
of the name.

### Composer

| Input | Effect |
| :--- | :--- |
| `@name` | Complete a file name. Matching is fuzzy, and the list is cached for 15 seconds. |
| `!command` | Run a command and share up to 16,000 characters of output with the model |
| `!!command` | Run a command without sharing the output |
| `?` then `Enter` | Show the shortcuts |
| An image path | Attach it when you send. Up to 8 are attached. Quote paths that contain spaces. |

`!` commands use the same Bash as the model. Without Bash they run in `cmd.exe`.

### Keys

| Key | Effect |
| :--- | :--- |
| `Enter` | Send, or accept the highlighted completion. During a turn, queue the message. |
| `Shift+Enter`, `Ctrl+J` | New line |
| `Tab`, `Up`, `Down` | Move in the completion menu |
| `Up`, `Down` | Move between lines, then through history |
| `Home`, `End` | Start or end of the whole draft |
| `Ctrl+W` | Delete the previous word |
| `Ctrl+V` | Paste an image, or text. Text of 4 or more lines, or 300 or more bytes, becomes a `[Pasted text]` token. |
| `Ctrl+G` | Edit the draft in `VISUAL`, `EDITOR` or Notepad |
| `Ctrl+R` | Search prompt history |
| `Ctrl+F` | Search the conversation. `Enter` goes to the next match. |
| `Ctrl+O` | Expand or collapse all tool output. Expanded output shows the last 24 lines. |
| `Ctrl+L` | Redraw |
| `Alt+P` | Choose a model |
| `PageUp`, `PageDown` | Scroll half a page |
| Mouse wheel | Scroll 3 lines |
| Mouse drag | Copy whole rows |
| `Esc` | Interrupt a turn. With a completion menu open it **clears the draft**. |
| `Esc` `Esc` | Open `/rewind` |
| `Ctrl+C` | Interrupt, else clear the draft, else quit |
| `Ctrl+D` | Quit if the draft is empty, even during a turn |

In the `/resume` list, `Ctrl+A` shows every folder and `Ctrl+D` moves the selected session to the trash without asking.

### Display

- `auto` reads `COLORFGBG` and otherwise uses the dark theme. If your terminal is light, run `/theme light`.
- The composer wraps and grows to a third of the window, at most 12 rows.
- Replies show headings, lists, quotes and code blocks. Tables appear as plain text.
- On exit, up to 5,000 lines stay in the terminal's scrollback.
