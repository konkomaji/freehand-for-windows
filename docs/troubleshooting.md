# Troubleshooting Guide

Solutions for common Windows setup, terminal, proxy/TLS, shell, Git snapshot, and provider issues in **Freehand for Windows**.

---

## 1. TLS / Corporate Proxy Certificate Errors (`SEC_E_UNTRUSTED_ROOT` / `UnknownIssuer`)

**Symptom:** Requests fail with TLS certificate validation errors behind a corporate HTTPS inspection proxy or sandbox.

**Fix:**
1. Export your corporate root CA certificate in PEM format.
2. Set `SSL_CERT_FILE` cleanly in your environment:
   ```powershell
   $env:SSL_CERT_FILE = "C:\certs\corp-root-ca.pem"
   # Persist for your user account if needed:
   [Environment]::SetEnvironmentVariable("SSL_CERT_FILE", "C:\certs\corp-root-ca.pem", "User")
   ```
3. Verify `freehand doctor` reports your `SSL_CERT_FILE` under `Proxy/TLS`, then test with `freehand check --live`.
4. If using `git` against HTTPS remotes behind the same CA, tell Git to use OpenSSL + your CA file:
   ```powershell
   $env:GIT_SSL_CAINFO = $env:SSL_CERT_FILE
   git -c http.sslBackend=openssl ls-remote https://github.com/konkomaji/freehand-for-windows.git
   ```

---

## 2. Shell Not Found or Wrong `bash.exe` (WSL `System32\bash.exe` Fallback)

**Symptom:** `freehand doctor` shows `powershell.exe` or `cmd.exe` instead of `bash.exe`, or invokes WSL unexpectedly.

**Cause:** Windows places a legacy WSL launcher at `C:\Windows\System32\bash.exe`. Freehand explicitly skips `System32\bash.exe` and looks for Git for Windows / MSYS2 `bash.exe`.

**Fix:**
- Install **[Git for Windows](https://git-scm.com/downloads/win)** (`C:\Program Files\Git\bin\bash.exe`), **or**
- Point `FREEHAND_BASH` explicitly to your preferred `bash.exe`:
  ```powershell
  $env:FREEHAND_BASH = "C:\Program Files\Git\bin\bash.exe"
  freehand doctor
  ```

---

## 3. Terminal Display Issues, Mouse Selection, Scrolling, or Fonts

- **Scrolling & selecting text:** Mouse wheel scrolling (`3` lines per tick) and **visual click-and-drag highlight + auto-copy** (gutter prefixes stripped automatically) are **enabled by default**. Hold **`Shift` + drag** in Windows Terminal, or type `/mouse` inside a session, to use your terminal's own raw selection instead.
- **Recommended Terminal & Fonts:** For crispest colors, fastest rendering, and Unicode Braille support, run inside **Windows Terminal** with **`Cascadia Mono`**, Google's **`Roboto Mono`** (or `Google Sans Mono`), or **`JetBrains Mono`**. Legacy `conhost.exe` automatically enforces UTF-8 (`CP65001`) + Virtual Terminal processing and falls back to a clean aligned ASCII emblem. Run `/theme` inside a session to switch `auto`, `dark`, or `light`.
- **Accidentally exited / crashed while terminal stayed raw:** Run `reset` (Git Bash) or close/reopen the tab; under normal exit or `Ctrl+C`/`Ctrl+D`, `ScreenGuard` automatically restores the alternate buffer and dumps up to **5,000** lines into native scrollback.

---

## 4. `Ctrl+V` Image Paste Not Attaching

**Symptom:** Pressing `Ctrl+V` pastes text instead of attaching an image, or reports an error.

**Checks & Fixes:**
1. Make sure an actual bitmap (`CF_DIB`, e.g., Win+Shift+S Snipping Tool or browser *Copy Image*) or an image file copied from Windows Explorer (`CF_HDROP`, `.png`/`.jpg`/`.gif`/`.webp`/`.bmp`) is in your clipboard.
2. You can also **drag and drop** or paste an image path (`"C:\Users\...\shot.png"`) directly into the prompt—Freehand extracts up to 8 valid local image paths automatically.
3. Images larger than 20 MB input are rejected before resizing (`attachments::MAX_INPUT_BYTES`); smaller inputs are automatically resized (up to 2048px Lanczos3) and compressed under `image_max_bytes` (default 4 MB).

---

## 5. Git Snapshots (`/undo` / `/rewind`) Disabled or Merge Conflicts

- **`undo is off when working directly in <USERPROFILE>`:** Snapshots are intentionally disabled if you launch `freehand` directly inside your user home root (`%USERPROFILE%`) so massive personal directories are never indexed. Run inside a project subfolder instead.
- **3-way merge conflict on `/undo` or `/rewind`:** You edited the same lines manually *after* Freehand ran a turn. Use the arrow-key prompt to either keep your manual edits (**Cancel**) or **Force restore** if you want the agent's pre-turn file state.
- **Stale lock files after forced power loss / Task Manager kill:** Run `freehand gc` or check `git status`—`Snapshots` automatically cleans stale `index.lock`, and `freehand gc --days 0` prunes expired trash folders cleanly.

---

## 6. Model API / Authentication Failures & SmartScreen

- **Windows Defender SmartScreen (`Unknown publisher`):** Run `Unblock-File .\freehand.exe` in PowerShell (or click **More info -> Run anyway**), then run `.\freehand.exe install` to move it to `%LOCALAPPDATA%\Programs\Freehand` and add it to User `PATH`. See the [Installation Guide](installation.md#windows-defender-smartscreen-unknown-publisher) for code-signing details.
- **HTTP 401 (`Missing API key` / `Not signed in`):**
  Inside an interactive session, type `/login` (with a leading `/`, **not** `freehand login`) to open the sign-in / API-key menu (`Ctrl+V` pastes directly into the key prompt). From PowerShell, run `freehand login` or `freehand check --live`. Saved keys live exclusively under `%FREEHAND_HOME%\auth.json`.
- **WebSocket connection resets / TLS fallback behind corporate proxies (`Connection reset without closing handshake`):**
  Freehand automatically bypasses direct WebSockets whenever `HTTPS_PROXY` / `HTTP_PROXY` / `ALL_PROXY` or `SSL_CERT_FILE` is set so requests go directly over pooled HTTP/2 SSE (`reqwest`), and disables WebSockets for the remainder of the session on any transport reset while resetting partial stream fragments cleanly.
- **ChatGPT subscription usage limit (`subscription_sharing_usage_limit_exceeded` / `insufficient_quota`):**
  Stream and HTTP error codes short-circuit immediately without WebSocket fallback or useless retries; visit [chatgpt.com/settings/usage](https://chatgpt.com/settings/usage) or run `/login` to switch to your own API key provider.
- **HTTP 400/422 after editing `transcript.json`:**
  Freehand automatically restores `.state\transcript.last_good.json`, notifies the model, and continues. Inspect `%FREEHAND_HOME%\sessions\<id>\log\trace\` via `freehand trace --verify` and `freehand trace --request N`.
- **Switching models / effort mismatch (`effort` HTTP 400):**
  Use `/model` inside the interactive session rather than hand-editing `config.json`—`/model` calls `catalog::fit_effort` so `reasoning_effort` automatically adjusts to tiers supported by the target endpoint. Run `freehand models --sync` to refresh remote model capabilities.

---

## 7. Quick Diagnostics Checklist

When opening an issue on [GitHub Issues](https://github.com/konkomaji/freehand-for-windows/issues), run and include (stripping any personal tokens):

```powershell
freehand --version
freehand doctor
freehand status
freehand check
```
