# Architecture & Paper Alignment

Freehand for Windows is a native Rust (`x86_64-pc-windows-msvc`) implementation of **Freehand** ([arXiv:2612.02442](https://arxiv.org/abs/2612.02442) — *Freehand: The Bitter Lesson Comes to Agent Harnesses*).

## 1. The Four Paper Pillars

Instead of multi-tool harnesses with prescriptive planning prompts, Freehand exposes only four minimal primitives and lets capable models orchestrate their own workflow:

1. **One `bash` tool** (`crates/freehand-core/src/agent.rs` -> `tool_specs`): Executes commands as the local user inside `workdir` (`config.json`), returning combined stdout/stderr, exit code, and output log file path.
2. **A ~200-word prompt** (`assets/prompt.md`): Describes where `transcript.json` lives and how to detach background jobs (`nohup CMD > LOG 2>&1 &`), with zero hardcoded task playbooks. Interactive sessions append `INTERACTIVE_NOTE` (`crates/freehand-session/src/session.rs`), and the first user prompt is prefixed with XML `<context>` (`<environment>`, `<user_instructions>`, `<project_instructions>`, `<skills>`, `<mcp>`).
3. **Self-managed transcript memory** (`transcript.json` in `{"items": [...]}` format): The model can read or prune its own `transcript.json` via bash. Before every model request, `Agent::sync_transcript_edits` checks SHA256 changes, preserves unpersisted in-flight items, counts attached images, and logs token deltas. If the API rejects an edited transcript (HTTP `400`/`422`), `Agent::run_turn` automatically restores `.state/transcript.last_good.json`, notifies the model with `[harness]`, and retries.
4. **Post-turn meter** (`Agent::status_line` + TUI footer): Reports turn count, latest context window occupancy (`last_context_tokens / context_window`), cumulative input/cached/output tokens, USD cost, and elapsed time.

---

## 2. Crate Dependency Graph

```text
                freehand-cli (bin: freehand.exe)
              /       |         \          \
  freehand-winpty  freehand-server  freehand-mcp   (crossterm TUI, meter, render)
          \            |            /
           \     freehand-session  /   (presets, snapshots, catalog, stats, export)
            \          |          /
             +---> freehand-core <----+  (ReAct loop, HTTP/WS providers, OAuth, win32)
```

---

## 3. ReAct Turn Execution Lifecycle

1. **Snapshot checkpoint (`freehand-session/src/snapshots.rs`):** Before starting a turn, `Snapshots::checkpoint` syncs `.git` exclude rules (`ALWAYS_LEFT_OUT` + `> 1 MB` files) and writes a parent-chained Git commit into `%FREEHAND_HOME%\snapshots\<name>-<hash>` without touching the repository's real `.git/`.
2. **Pre-call context & compaction (`freehand-core/src/compaction.rs`):**
   - `Agent::sync_transcript_edits` detects mid-turn/between-turn edits to `transcript.json`.
   - When estimated or reported context approaches `threshold(provider, model, context_window)`, `compact_context` computes a safe cut point (`prepare`) that never splits open tool-call/result pairs, summarizes older history, archives compacted history, and replaces earlier items with `<summary>...</summary>`.
3. **Provider transport (`freehand-core/src/providers.rs` & `auth.rs`):**
   - Uses a shared TLS-pooled `reqwest::Client` (`auth::shared_http_client`) across OpenAI Responses (`/responses`), Chat Completions (`/chat/completions`), Anthropic Messages (`/v1/messages`), Amazon Bedrock (`Bearer`), Azure OpenAI / Foundry (`api-key`), and Google Vertex AI (ADC token exchange via `oauth2.googleapis.com/token` + `gcloud print-access-token`, routing Vertex Claude to `publishers/anthropic/models/<model>:streamRawPredict`).
   - Implements full `providers.py::_chat_effort` & `fill_empty` parity for OpenRouter, DeepSeek, Moonshot Kimi, Z.ai / Zhipu GLM (`glm-5.3+` never sends `thinking: disabled`), MiniMax, Alibaba Qwen, Mistral, Groq, Google Gemini, xAI, and OpenAI.
   - For eligible OpenAI GPT-6+ models over `api.openai.com` when authenticated, `steerable == true`, and no `HTTPS_PROXY`/`HTTP_PROXY`/`SSL_CERT_FILE` is active, opens a `tokio-tungstenite` WebSocket connection with `session_id` caching, 25s ping keepalives, and live `response.steer` steering; HTTP `401`/`403` fail fast without fallback retries, and any WebSocket reset marks `ws_disabled` sticky for the session (`http-fallback`) while resetting partial stream buffers cleanly.
4. **Interactive onboarding & TUI state machine (`freehand-cli/src/tui.rs`):**
   - First-run state machine transitions automatically through `InstallToPath` (when launched from `Downloads`) -> `Trust` -> `LoginService` -> `PlaceInput` / `SecretInput` / non-blocking cancellable `OAuthWaiting` -> `Model` picker (`onboarding: true`), plus pre-flight credential checks so unauthenticated prompts open `/login` instead of triggering HTTP 401 errors.
5. **Recovery & retries (`freehand-core/src/agent.rs`):**
   - Handles HTTP `429`/5xx retries (`retry_budget_s`, exponential backoff + jitter), forced compaction on overflow (`413` / `context_length_exceeded`), last-good transcript restore on `400`/`422`, image stripping on vision rejections, reasoning-item stripping, and empty-reply continuation checks.
6. **Tracing & journaling (`freehand-core/src/calltrace.rs`):**
   - Deduplicates request payloads by SHA256 into `log/trace/blobs.jsonl`, appends metadata rows into `log/trace/requests.jsonl`, and writes human/export timeline events into `log/journal.jsonl`.
