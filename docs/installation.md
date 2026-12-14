# Installation Guide

This guide covers installing and setting up **Freehand for Windows** (`freehand.exe`, `x86_64-pc-windows-msvc`) on Windows 10 and Windows 11.

---

## Option 1: Download Prebuilt Binary (GitHub Releases — Recommended)

1. Go to the [GitHub Releases](https://github.com/konkomaji/freehand-for-windows/releases) page.
2. Download `freehand-v0.1.5-x86_64-pc-windows-msvc.zip` (and optionally `freehand-v0.1.5-x86_64-pc-windows-msvc.zip.sha256`).
3. Verify the SHA256 checksum cleanly in PowerShell:

```powershell
Get-FileHash .\freehand-v0.1.5-x86_64-pc-windows-msvc.zip -Algorithm SHA256
Get-Content .\freehand-v0.1.5-x86_64-pc-windows-msvc.zip.sha256
```

4. Extract `freehand.exe` into a folder on your `PATH`, such as `%LOCALAPPDATA%\Programs\Freehand\`, and add that folder to your User `PATH`:

```powershell
New-Item -ItemType Directory -Force "$env:LOCALAPPDATA\Programs\Freehand" | Out-Null
Expand-Archive .\freehand-v0.1.5-x86_64-pc-windows-msvc.zip -DestinationPath "$env:LOCALAPPDATA\Programs\Freehand" -Force
$cur = [Environment]::GetEnvironmentVariable("Path", "User")
$binDir = "$env:LOCALAPPDATA\Programs\Freehand"
if ($cur -notlike "*$binDir*") {
  [Environment]::SetEnvironmentVariable("Path", "$cur;$binDir", "User")
}
```

5. Open a new Windows Terminal / PowerShell window and verify:

```powershell
freehand --version
freehand doctor
```

---

## Option 2: Build from Source with Cargo

### Prerequisites

- **Windows 10 or Windows 11 (64-bit `x86_64`)**
- **[Git for Windows](https://git-scm.com/downloads/win)** — provides `git.exe` (for private `/undo`/`/rewind` snapshots) and `bash.exe` (preferred shell for the model's `bash` tool).
- **[Rust toolchain (`x86_64-pc-windows-msvc`)](https://rustup.rs/)** (tested cleanly on Rust `1.96.0`) and **Visual Studio C++ Build Tools** (Desktop development with C++ / Windows SDK).

### Build & Install

```powershell
git clone https://github.com/konkomaji/freehand-for-windows.git
cd freehand-for-windows
cargo install --path crates/freehand-cli --locked
```

This compiles and installs `freehand.exe` directly into `%USERPROFILE%\.cargo\bin\freehand.exe`.

---

## Initial Setup & Authentication

### 1. Recommended Environment Check

Run `freehand doctor` to inspect your resolved shell, Git availability, `%FREEHAND_HOME%`, and corporate proxy/CA settings:

```powershell
freehand doctor
```

### 2. Sign In to a Model Provider

- **ChatGPT Plus / Pro (OpenAI Responses OAuth PKCE):**
  ```powershell
  freehand login
  ```
- **API Key Presets (Anthropic, OpenAI, Gemini, DeepSeek, OpenRouter, xAI, Groq, Mistral, Qwen, Kimi, etc.):**
  ```powershell
  freehand login anthropic --default
  freehand login openrouter
  ```
- **Cloud Endpoints (Azure OpenAI / Foundry Claude, AWS Bedrock, Google Vertex AI):**
  ```powershell
  freehand login azure --resource my-azure-res --deployment gpt-6-astra --default
  freehand login azure-claude --resource my-foundry-res --deployment claude-opus-5-5 --default
  freehand login bedrock --region us-east-1 --default
  # For Vertex AI, authenticate first via Google Cloud SDK:
  gcloud auth application-default login
  freehand login vertex-claude --project my-gcp-project --default
  ```

### 3. Verify Credentials & Launch

```powershell
freehand check
cd D:\your\project
freehand
```

---

## Uninstalling

Remove `freehand.exe` from your `PATH` folder (or run `cargo uninstall freehand-cli`) and optionally delete `%USERPROFILE%\.freehand` (your stored credentials, sessions, and snapshots).
