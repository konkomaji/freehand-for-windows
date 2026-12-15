# Installation Guide

This guide covers installing and setting up **Freehand for Windows** (`freehand.exe`, `x86_64-pc-windows-msvc`) on Windows 10 and Windows 11.

---

## Option 1: Download Prebuilt Binary (GitHub Releases — Recommended)

1. Go to the [GitHub Releases](https://github.com/konkomaji/freehand-for-windows/releases) page.
2. Download `freehand-v0.1.7-x86_64-pc-windows-msvc.zip` (and optionally `freehand-v0.1.7-x86_64-pc-windows-msvc.zip.sha256`).
3. **Unblock the downloaded file** before extracting so Windows Defender SmartScreen clears the Internet Zone mark cleanly:

```powershell
Unblock-File .\freehand-v0.1.7-x86_64-pc-windows-msvc.zip
Get-FileHash .\freehand-v0.1.7-x86_64-pc-windows-msvc.zip -Algorithm SHA256
Get-Content .\freehand-v0.1.7-x86_64-pc-windows-msvc.zip.sha256
```

4. **One-step install onto `PATH`:** Either extract and run `.\freehand.exe install`, or double-click `freehand.exe` in `Downloads` and choose **"Yes, install & add to PATH"** in the first-run prompt (copies `freehand.exe` to `%LOCALAPPDATA%\Programs\Freehand\`, clears `Zone.Identifier`, and adds it to your User `PATH`). Manual PowerShell install also works:

```powershell
New-Item -ItemType Directory -Force "$env:LOCALAPPDATA\Programs\Freehand" | Out-Null
Expand-Archive .\freehand-v0.1.7-x86_64-pc-windows-msvc.zip -DestinationPath "$env:LOCALAPPDATA\Programs\Freehand" -Force
Unblock-File "$env:LOCALAPPDATA\Programs\Freehand\freehand.exe"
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

---

## Windows Defender SmartScreen (`Unknown publisher`)

Because unsigned community builds do not carry a paid commercial Authenticode certificate yet, Windows Defender SmartScreen may display:

> *Windows protected your PC — Publisher: Unknown publisher*

**To clear it safely after verifying the SHA256 checksum:**
- **SmartScreen dialog:** Click **More info** -> **Run anyway**.
- **PowerShell (clears the downloaded Internet Mark-of-the-Web):**
  ```powershell
  Unblock-File .\freehand.exe
  # And install cleanly onto User PATH:
  .\freehand.exe install
  ```

---

## Code Signing for Maintainers (Eliminating SmartScreen Permanently)

`.github/workflows/release.yml` automatically signs `freehand.exe` before packaging releases when maintainer signing credentials are configured via any of the three supported paths:

1. **SignPath Foundation (Free for Eligible Open-Source Repositories):**
   Apply via [signpath.io](https://signpath.io/Foundation) and connect `konkomaji/freehand-for-windows` so release artifacts are signed automatically with SignPath's trusted OSS certificate upon approval.
2. **Microsoft Azure Trusted Signing:**
   Set these GitHub Actions repository secrets and `.github/workflows/release.yml` runs `azure/trusted-signing-action@v0` automatically:
   - `AZURE_TENANT_ID`, `AZURE_CLIENT_ID`, `AZURE_CLIENT_SECRET`
   - `AZURE_TRUSTED_SIGNING_ENDPOINT`, `AZURE_CODE_SIGNING_ACCOUNT_NAME`, `AZURE_CERT_PROFILE_NAME`
3. **OV / EV Code Signing Certificate (`.pfx`):**
   Base64-encode your `.pfx` (`[Convert]::ToBase64String([IO.File]::ReadAllBytes("cert.pfx"))`) and add these GitHub Actions secrets:
   - `WINDOWS_CERT_PFX`
   - `WINDOWS_CERT_PASSWORD`

`.github/workflows/release.yml` signs with `signtool.exe /fd SHA256 /tr http://timestamp.digicert.com /td SHA256` and verifies the signature before publishing the zip & checksum.

---

## Uninstalling

Run the built-in uninstaller (`freehand uninstall` or `cargo uninstall freehand-cli`) to remove `%LOCALAPPDATA%\Programs\Freehand\freehand.exe` and clean User `PATH`, then optionally delete `%USERPROFILE%\.freehand`.
