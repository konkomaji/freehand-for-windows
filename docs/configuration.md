# Configuration & Integrations

## Home Directory (`%FREEHAND_HOME%`)

By default Freehand stores all persistent state under `%USERPROFILE%\.freehand` (override with `FREEHAND_HOME`):

- `auth.json` — OAuth tokens & API keys (locked via `auth.lock`)
- `config.json` — Global defaults (`model`, `provider`, `api_base`, `reasoning_effort`, `theme`, `thinking_display`, `projects` trust registry, `mcp_servers`, `hooks`, `gateway`)
- `history` — Multiline prompt history tagged with timestamp and project path
- `models.json` — Optional metadata synced from `models.dev/api.json` (`freehand models --sync`)
- `sessions\<id>\` — Per-session `config.json`, `prompt.md`, `transcript.json`, `session.json`, `.state/`, and `log/`
- `snapshots\<name>-<hash>\` — Bare Git snapshot stores for `/undo`, `/diff`, and `/rewind`
- `trash\` — Soft-deleted sessions moved cleanly from `sessions\`

---

## Service Presets & Gateways

`freehand login` and `config.json` include 22 built-in presets: `openai`, `anthropic`, `openrouter`, `gemini`, `deepseek`, `kimi`, `kimi-cn`, `qwen`, `qwen-cn`, `zai`, `zhipu`, `minimax`, `minimax-cn`, `xai`, `groq`, `mistral`, `bedrock`, `bedrock-openai`, `azure`, `azure-claude`, `vertex`, and `vertex-claude`.

### Custom Gateway Routing

In `config.json`, setting a `gateway` object routes models dynamically by prefix/family (`claude-*` -> `anthropic` using `anthropic_api_base` if set, `gemini-*` -> `openai-chat`, others -> `openai-responses`):

```json
{
  "model": "claude-opus-5-5",
  "gateway": {
    "api_base": "https://gateway.internal/openai/v1",
    "anthropic_api_base": "https://gateway.internal/anthropic",
    "api_key_env": "GATEWAY_API_KEY"
  }
}
```

---

## Folder Trust, Instructions, Skills & Custom Commands

For security, project-local customizations stay disabled until you trust the folder in the initial TUI prompt or via `--allow-project-instructions`:

- **Instructions:** `%FREEHAND_HOME%\AGENTS.md` (always loaded) + `<git-root-or-cwd>\AGENTS.md` (or `CLAUDE.md`, loaded when trusted).
- **Skills (`SKILL.md`):** Discovered from `%FREEHAND_HOME%\skills`, `~/.agents/skills`, and trusted `<project>\.freehand\skills` or `<project>\.agents\skills`. Skills expose metadata in XML `<skills>` and can also be invoked as `/skill-name [args]` unless `disable-model-invocation: true` is set.
- **Custom Slash Commands:** Markdown files in `%FREEHAND_HOME%\commands\*.md` and trusted `<project>\.freehand\commands\*.md` support YAML front matter (`description:`) and `$ARGUMENTS` expansion. Built-in commands `/init` and `/review` are included automatically.

---

## Lifecycle Hooks

Configured under `"hooks"` in trusted project/global `config.json` (executed silently without a console window, 30s timeout):

- `on_session_start` (`FREEHAND_SESSION`)
- `pre_bash` (`FREEHAND_SESSION`, `FREEHAND_COMMAND` — non-zero exit aborts the bash tool call and returns output to the model)
- `post_bash` (`FREEHAND_SESSION`, `FREEHAND_COMMAND`, `FREEHAND_EXIT_CODE`, `FREEHAND_DURATION_S`)
- `post_turn` (`FREEHAND_SESSION`, `FREEHAND_STATUS`, `FREEHAND_SUMMARY`)

---

## MCP & ACP Integrations

### MCP (`freehand mcp`)

Servers configured in `config.json` (`mcp_servers`) or `.freehand/mcp.json` / `%FREEHAND_HOME%\mcp.json` are surfaced to the model inside `<context><mcp>` cleanly—keeping the model's tool schema focused on `bash`:

```powershell
freehand mcp add github --url https://api.githubcopilot.com/mcp/ --header Authorization="Bearer ..."
freehand mcp add fs -- npx -y @modelcontextprotocol/server-filesystem D:\projects
freehand mcp tools fs
freehand mcp call fs read_file '{"path":"D:\\projects\\README.md"}'
```

### ACP v1 (`freehand acp`)

Runs stdio JSON-RPC (`protocolVersion: 1`) compatible with IDE clients supporting `initialize`, `session/new` (`mcpServers` awareness), `session/load` (replays past messages/tool calls via `session/update`), `session/prompt` (text, base64 images, `resource`, and `resource_link`), and `session/cancel` (`stopReason: "cancelled"`).
