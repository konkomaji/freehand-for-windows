# Installation

Freehand for Windows runs on Windows 10 and 11, x64. Install [Git for Windows](https://git-scm.com/downloads/win)
first. Freehand uses its Bash for the model's commands and its Git for undo.

## Option 1: Download a release

1. Download `freehand-v0.1.5-x86_64-pc-windows-msvc.zip` and its `.sha256` file from
   [Releases](https://github.com/konkomaji/freehand-for-windows/releases).
2. Check that the two hashes match:

   ```powershell
   (Get-FileHash .\freehand-v0.1.5-x86_64-pc-windows-msvc.zip -Algorithm SHA256).Hash
   Get-Content .\freehand-v0.1.5-x86_64-pc-windows-msvc.zip.sha256
   ```

3. Unblock, extract and install:

   ```powershell
   Unblock-File .\freehand-v0.1.5-x86_64-pc-windows-msvc.zip
   Expand-Archive .\freehand-v0.1.5-x86_64-pc-windows-msvc.zip -DestinationPath .\freehand
   .\freehand\freehand.exe install
   ```

4. Open a new terminal and check it:

   ```powershell
   freehand --version
   freehand doctor
   ```

`install` copies the program to `%LOCALAPPDATA%\Programs\Freehand` and adds that folder to your user `PATH`. It needs no
administrator rights.

The v0.1.5 download is older than the `main` branch. [CHANGELOG.md](../CHANGELOG.md) lists fixes that are only in
`main`. Build from source to get them.

## Option 2: Build from source

You also need [Rust](https://rustup.rs/) (CI uses 1.96.0) and the Visual Studio C++ Build Tools.

```powershell
git clone https://github.com/konkomaji/freehand-for-windows.git
cd freehand-for-windows
cargo install --path crates/freehand-cli --locked
```

This installs to `%USERPROFILE%\.cargo\bin\freehand.exe`.

## Sign in

| You have | Run |
| :--- | :--- |
| A ChatGPT plan | `freehand login` |
| An API key | `freehand login anthropic --default` |
| Azure OpenAI | `freehand login azure --resource NAME --deployment NAME --default` |
| Claude on Azure Foundry | `freehand login azure-claude --resource NAME --deployment NAME --default` |
| A Bedrock API key | `freehand login bedrock --region us-east-1 --default` |
| Google Vertex AI | `gcloud auth application-default login`, then `freehand login vertex-claude --project ID` |

Without `--default`, the key is saved but new sessions keep using the current service. All services are listed in
[Configuration](configuration.md#services).

Check the result, then start:

```powershell
freehand check --live
cd D:\your\project
freehand
```

## SmartScreen: "Unknown publisher"

Releases are not signed, so Windows may show *Windows protected your PC*. Check the SHA256 hash first. Then run
`Unblock-File .\freehand.exe`, or choose **More info** and **Run anyway**. Signing for maintainers is described in the
[Developer guide](development.md#releasing).

## Update

Install the new version the same way. Close every running Freehand first, because Windows cannot replace a program that
is in use.

## Uninstall

| Installed with | Run |
| :--- | :--- |
| `freehand install` | `freehand uninstall` from another copy of the program, such as the extracted download |
| `cargo install` | `cargo uninstall freehand-cli` |

Windows does not let a running program delete itself. If you have no other copy, delete
`%LOCALAPPDATA%\Programs\Freehand` and remove it from your user `PATH`.

Your sessions and keys stay in `%USERPROFILE%\.freehand`. Delete that folder to remove them.
