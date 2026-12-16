# Architecture

Freehand for Windows is a Rust implementation of the harness described in
[*Freehand: The Bitter Lesson Comes to Agent Harnesses*](https://arxiv.org/abs/2612.02442). It is ported from
[microsoft/FreeHand](https://github.com/microsoft/FreeHand) v0.1.5. Differences from the original are listed in
[Comparison with upstream](upstream-comparison.md).

## The four parts of the design

1. **One `bash` tool** (`tool_specs` in `crates/freehand-core/src/agent.rs`). It runs a command as your Windows user in
   the session's working folder and returns the output, the exit code and the duration. Output over 40,000 characters
   is shortened, and the full text is kept in `log/outputs/`.
2. **A short prompt** (`assets/prompt.md`, 202 words, identical to upstream). Interactive sessions add
   `INTERACTIVE_NOTE`. In the terminal and in `-p` mode, the first message starts with a `<context>` block describing
   the environment, instructions, skills and MCP servers.
3. **A transcript the model can edit** (`transcript.json`, `{"items": [...]}`). Before each request, Freehand compares
   the file's SHA256 and loads any edits the model made.
4. **A meter.** The model gets a `[harness]` status line. The terminal footer shows context use and cost.

## Crates

| Crate | Contents | Depends on |
| :--- | :--- | :--- |
| `freehand-core` | Turn loop, providers, authentication, compaction, traces, Win32 helpers | none of the others |
| `freehand-session` | Sessions, settings, service presets, snapshots, hooks, commands, export, stats | core |
| `freehand-winpty` | ConPTY, clipboard, image attachments, file index, Git helpers | core, session |
| `freehand-mcp` | MCP client and broker, ACP server | core, session |
| `freehand-server` | Local HTTP server and embedded web files | core, session, mcp, winpty |
| `freehand-cli` | The `freehand.exe` binary and the terminal interface | all of the above |

## One turn

1. **Checkpoint.** The terminal and web interfaces record the folder in a private Git store before the turn. `-p` and
   ACP runs do not, so they have no undo.
2. **Transcript sync.** Edits to `transcript.json` are loaded. Items not yet written to the file are kept.
3. **Compaction, if enabled.** It is off by default. See [Compaction](#compaction).
4. **Model request**, streamed. See [Transports](#transports).
5. **Tool calls.** Each command runs in its own Job Object. The default timeout is 120 seconds, and the model can ask
   for up to 86,400.
6. **Repeat** until the model answers without a tool call or reaches a limit. The default limit is 1,000 model calls
   per user message.

## Recovery

| Failure | Response |
| :--- | :--- |
| HTTP 400 or a schema-type 422 while a transcript edit is pending | Restores `.state/transcript.last_good.json`, tells the model, retries |
| Context too long | Compacts the history and retries |
| 408, 409, 5xx, and 429s that are temporary rate limits | Up to 4 retries, starting at 0.2 s and doubling |
| Interrupted stream | Up to 5 retries |
| Lost connection | Retries without limit by default, waiting 5 to 60 s |
| No data for 300 s | Treated as a stalled stream |
| 401 with a ChatGPT or Google sign-in | One token refresh, then one retry |
| Quota, billing, invalid key, unknown model | Stops at once |
| Images or reasoning items rejected | Removes them and retries |

`last_good` is rewritten on every save that has no pending edit. It is the last known-good copy on disk, not proof that
the API accepted it.

## Compaction

Compaction is off unless the session's `config.json` enables it, except when a request fails because the context is too
long. The trigger is an estimate of one token per four characters of transcript. It does not count the prompt, and it
does not use the token counts that the API reports. The cut never separates a tool call from its result. Older history
is archived and replaced with a `<summary>` item.

## Transports

Requests use HTTP/1.1 through one shared `reqwest` client.

| Wire format | `provider` value | Used for |
| :--- | :--- | :--- |
| OpenAI Responses | `openai-responses` | OpenAI, ChatGPT sign-in, Azure OpenAI |
| OpenAI Chat Completions | `openai-chat` | Most other services |
| Anthropic Messages | `anthropic` | Anthropic, Bedrock, Azure Foundry and Vertex Claude |

A WebSocket is used only when all of these are true:

- the interface supports steering (terminal or web, never `-p` or ACP);
- the host is `api.openai.com` and the model is GPT-6 or newer;
- no proxy variable and no `SSL_CERT_FILE` is set.

It sends a ping every 25 seconds. After a transport failure, the session uses HTTP from then on.

## Session files

```text
%FREEHAND_HOME%\sessions\<id>\
  config.json            settings copied when the session was created
  prompt.md              the system prompt
  transcript.json        what is sent to the model
  session.json           title, model and other metadata
  .state\                counters, lock, last_good transcript
  log\journal.jsonl      timeline used by export and resume
  log\outputs\*.txt      full command output
  log\trace\requests.jsonl   one row per model call
```

The trace stores each call's turn, model, duration, response and error. It does **not** store the request. The code can
verify request blobs, but nothing writes them yet, so `freehand trace --verify` reports `Verified 0 request blob(s)`.
