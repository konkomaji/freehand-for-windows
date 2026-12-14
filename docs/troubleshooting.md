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

## 3. Terminal Display Issues, Mouse Selection, or Color Theme Mismatch

- **Cannot select text normally with the mouse:** Freehand captures mouse wheel scroll & drag-to-copy by default. Run `/mouse` inside an interactive session to toggle mouse capture off so your terminal emulator (Windows Terminal, ConPTY, WezTerm) handles native text selection directly.
- **Colors look washed out or wrong background contrast:** Run `/theme` inside the session and choose `dark`, `light`, or `auto` (which queries `COLORFGBG` and terminal `OSC 11` background luminance). Also confirm you are running inside Windows Terminal or modern Windows 10/11 ConPTY rather than legacy `conhost` with Virtual Terminal disabled.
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

## 6. Model API / Authentication Failures

- **HTTP 401 (`Missing API key` / `Not signed in`):**
  Run `freehand check --live` or `freehand login [service]`. Saved keys live exclusively under `%FREEHAND_HOME%\auth.json`.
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
