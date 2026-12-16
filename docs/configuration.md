# Configuration

## Home folder

Freehand keeps everything in `%USERPROFILE%\.freehand`. Set `FREEHAND_HOME` to move it.

| Path | Contents |
| :--- | :--- |
| `config.json` | Your settings |
| `auth.json` | ChatGPT tokens and API keys, **in plain text** |
| `AGENTS.md` | Instructions for every session |
| `skills\`, `commands\` | Your skills and slash commands |
| `history` | Prompt history |
| `models.json` | Model data from `freehand models --sync` |
| `sessions\<id>\` | One folder per session. See [Architecture](architecture.md#session-files). |
| `snapshots\` | Git stores used by `/diff`, `/undo` and `/rewind` |
| `trash\` | Deleted sessions, until `freehand gc` |
| `mcp\` | Addresses and tokens of running MCP brokers |
| `workbench.sqlite3`, `scratch\` | State for the web interface |

## `config.json`

These keys set the defaults for **new** sessions. An existing session keeps its own copy in
`sessions\<id>\config.json`.

| Key | Meaning | Default |
| :--- | :--- | :--- |
| `model` | Model name | `gpt-6-astra` |
| `provider` | `openai-responses`, `openai-chat` or `anthropic` | `openai-responses` |
| `api_base` | Service address | `https://api.openai.com/v1` |
| `api_key_env` | Name of the key to use | `OPENAI_API_KEY` |
| `auth` | `auto`, `api_key`, `chatgpt`, `google` or `none` | `auto` |
| `reasoning_effort` | `none` to `max` | `high` |
| `max_turns` | Most model calls per message | `1000` |
| `max_cost_usd` | Stop when the session costs this much. The run also stops if the model's price is unknown. | no limit |
| `gateway` | Route models through one gateway. See [Gateway](#gateway). | none |

> **If you set `api_base`, always set `api_key_env` too.** Otherwise Freehand sends your `OPENAI_API_KEY` to that
> address.

These keys apply to the program itself:

| Key | Meaning |
| :--- | :--- |
| `theme`, `thinking_display` | Saved by `/theme` and `/thinking` |
| `context_bar` | `line` draws a thin context bar |
| `projects` | Folders you have trusted or refused |
| `mcp_servers` | Servers used by `freehand mcp` |
| `hooks` | Commands to run on events. See [Hooks](#hooks). |
| `connections` | Named connections |

Other upstream settings, such as `compaction`, `bash_timeout_s`, `context_window`, `service_tier`, `request_extra` and
`shell_environment_policy`, are ignored here without a message. They work only in a session's own `config.json`.

## Environment variables

| Variable | Effect |
| :--- | :--- |
| `FREEHAND_HOME` | Home folder |
| `FREEHAND_BASH` | Bash to use for the model's commands |
| `FREEHAND_PTY_SHELL` | Shell for web terminal panels |
| `FREEHAND_ASCII_BANNER=1` | Use the ASCII emblem |
| `FREEHAND_NO_BROWSER=1` | Never open a browser |
| `SSL_CERT_FILE` | PEM file with extra root certificates |
| `HTTPS_PROXY`, `HTTP_PROXY`, `ALL_PROXY` | Proxy |
| A key name, such as `ANTHROPIC_API_KEY` | Used instead of the saved key |

## Services

`freehand login SERVICE` saves a key. Add `--default` to also use that service and its default model for new sessions.

| Service | Key name | Default model |
| :--- | :--- | :--- |
| `openai` | `OPENAI_API_KEY` | `gpt-6-astra` |
| `anthropic` | `ANTHROPIC_API_KEY` | `claude-opus-5-5` |
| `openrouter` | `OPENROUTER_API_KEY` | `anthropic/claude-opus-5.5` |
| `gemini` | `GEMINI_API_KEY` | `gemini-4-neon` |
| `deepseek` | `DEEPSEEK_API_KEY` | `deepseek-v4-pro` |
| `kimi`, `kimi-cn` | `MOONSHOT_API_KEY` | `kimi-k3.1-pro` |
| `qwen`, `qwen-cn` | `DASHSCOPE_API_KEY` | `qwen3.8-max` |
| `zai` | `ZAI_API_KEY` | `glm-5.3` |
| `zhipu` | `ZHIPU_API_KEY` | `glm-5.3` |
| `minimax`, `minimax-cn` | `MINIMAX_API_KEY` | `MiniMax-M3` |
| `xai` | `XAI_API_KEY` | `grok-4.7` |
| `groq` | `GROQ_API_KEY` | `openai/gpt-oss-120b` |
| `mistral` | `MISTRAL_API_KEY` | `mistral-large-4` |
| `bedrock` | `AWS_BEARER_TOKEN_BEDROCK` | `global.anthropic.claude-opus-5-5` |
| `bedrock-openai` | `AWS_BEARER_TOKEN_BEDROCK` | `openai.gpt-oss-120b-1:0` |
| `azure` | `AZURE_OPENAI_API_KEY` | your deployment |
| `azure-claude` | `ANTHROPIC_FOUNDRY_API_KEY` | your deployment |
| `vertex` | Google sign-in | `google/gemini-4-neon` |
| `vertex-claude` | Google sign-in | `claude-opus-5-5` |

That is 22 services: 20 use a key and 2 use a Google sign-in. ChatGPT sign-in is separate: `freehand login`.

| Option | Use |
| :--- | :--- |
| `--api-key KEY` | Give the key without a prompt. It may stay in your shell history. |
| `--api-base URL`, `--provider NAME`, `--key-env NAME` | A service that is not listed |
| `--region NAME` | Bedrock. The default is `us-east-1`. |
| `--resource NAME`, `--deployment NAME` | Azure |
| `--project ID` | Vertex |
| `--no-browser` | Print the ChatGPT sign-in link only |

- **Bedrock** needs a Bedrock API key. AWS access keys and profiles are not supported.
- **Vertex** needs `gcloud auth application-default login` first. Service accounts are not supported. Vertex always
  becomes the default service, with or without `--default`.

## Gateway

```json
{
  "model": "claude-opus-5-5",
  "gateway": {
    "api_base": "https://gateway.example/openai/v1",
    "anthropic_api_base": "https://gateway.example/anthropic",
    "api_key_env": "GATEWAY_API_KEY"
  }
}
```

| Model name contains | Wire format | Address |
| :--- | :--- | :--- |
| `claude-` | `anthropic` | `anthropic_api_base`, or `api_base` if absent |
| `gemini-` | `openai-chat` | `api_base` |
| anything else | `openai-responses` | `api_base` |

The route follows the `model` in `config.json`. A `-m` flag changes the model but not the route, so add `--provider` if
the families differ.

## Trust

A project can contain instructions that steer the model, so Freehand asks before it uses them. Trust applies to the
exact folder, not to its parents or subfolders.

| Loaded only in trusted folders | Always loaded |
| :--- | :--- |
| Project `AGENTS.md` or `CLAUDE.md` | `%FREEHAND_HOME%\AGENTS.md` |
| Project skills and commands | Your own skills and commands |
| Names from `.freehand\mcp.json` | **Hooks in your `config.json`** |

Trust does not limit what the model's commands can do. See [SECURITY.md](../SECURITY.md).

Project instructions come from the Git root and from the working folder, one file each. `AGENTS.md` is used before
`CLAUDE.md`. Folders in between are not read.

## Skills and commands

| Kind | Your own | In a trusted project |
| :--- | :--- | :--- |
| Skills (`<name>\SKILL.md`) | `%FREEHAND_HOME%\skills`, `~\.agents\skills` | `.freehand\skills`, `.agents\skills` |
| Commands (`<name>.md`) | `%FREEHAND_HOME%\commands` | `.freehand\commands` |

The model sees each skill's name and description. You can also run one as `/name`. Set
`disable-model-invocation: true` in a skill's front matter to hide it from the model. In a command file, `$ARGUMENTS` is
replaced with what you type after the name.

## Hooks

```json
{ "hooks": { "pre_bash": "python C:\\tools\\check.py" } }
```

| Hook | Runs | Variables besides `FREEHAND_SESSION` |
| :--- | :--- | :--- |
| `on_session_start` | When the interface opens | none |
| `pre_bash` | Before each command. A non-zero exit blocks it, and the model sees the output. | `FREEHAND_COMMAND` |
| `post_bash` | After each command | `FREEHAND_COMMAND`, `FREEHAND_EXIT_CODE`, `FREEHAND_DURATION_S` |
| `post_turn` | After each turn | `FREEHAND_STATUS`, `FREEHAND_SUMMARY` |

- Each value is one command string. Lists and objects are ignored.
- Hooks run in the terminal and web interfaces, not with `-p` or ACP.
- Hooks stop running after `/new`, `/fork` or `/resume`.
- A hook has 30 seconds. **If `pre_bash` times out or cannot start, the command runs anyway.** Do not rely on it as a
  security control.

## MCP

```powershell
freehand mcp add docs --url https://example.com/mcp --header "Authorization=Bearer TOKEN"
freehand mcp add files -- cmd /c npx -y @modelcontextprotocol/server-filesystem D:\projects
freehand mcp list
freehand mcp tools files
freehand mcp call files read_file '{"path":"D:\\projects\\README.md"}'
freehand mcp remove files
```

- Servers are stored under `mcp_servers` in `config.json`.
- Use `cmd /c` for `npx` and other `.cmd` programs.
- Values given to `--header` and `--env` are stored and sent as written. `${NAME}` is not expanded.
- `freehand mcp daemon NAME` keeps a stdio server running in that window. Other `mcp` commands then use it.
  `--persistent` is accepted but does nothing.

> **The model is not told about servers you add this way.** Its context lists only servers named in
> `%FREEHAND_HOME%\mcp.json` or a trusted `.freehand\mcp.json`, and `freehand mcp` cannot call those. Until this is
> fixed, describe the `freehand mcp tools` and `freehand mcp call` commands in your `AGENTS.md`.

## ACP

`freehand acp` speaks Agent Client Protocol version 1 over standard input and output. It supports `initialize`,
`session/new`, `session/load`, `session/prompt` and `session/cancel`, with text, images and embedded resources.

- `session/cancel` takes effect only after the running turn ends.
- MCP servers that the editor sends are named to the model but not connected.
- Snapshots and hooks are not used.
- `AGENTS.md`, skills and environment details are sent only if the editor supplies MCP servers.
