# Troubleshooting

Start with these commands:

```powershell
freehand doctor
freehand status
freehand check --live
```

If the problem is a feature that does nothing, check
[Known problems](upstream-comparison.md#known-problems) first.

## Connection and certificates

**"Network unreachable" that retries forever, behind a company proxy.** The cause is often a certificate that Freehand
does not trust. It has its own root list and does not read the Windows certificate store. Export your company root as a
PEM file, then:

```powershell
$env:SSL_CERT_FILE = "C:\certs\company-root.pem"
freehand check --live
# Keep it for new terminals:
[Environment]::SetEnvironmentVariable("SSL_CERT_FILE", "C:\certs\company-root.pem", "User")
```

A wrong path or an invalid file gives no warning. `freehand doctor` shows the path but does not test it.

## Shell

**`doctor` shows PowerShell or cmd instead of Bash.** Install Git for Windows. If Bash is somewhere else, point to it:

```powershell
$env:FREEHAND_BASH = "D:\tools\Git\bin\bash.exe"
```

**A background server stops as soon as the command ends.** Freehand ends every process that a command started, so
`nohup CMD &` does not survive. Start long-running servers in your own terminal.

## Terminal

| Problem | Fix |
| :--- | :--- |
| Text is hard to read on a light background | `/theme light`. Automatic detection works only if `COLORFGBG` is set. |
| You cannot select text normally | `Shift` and drag in Windows Terminal, or `/mouse` |
| Blank or damaged rows | `Ctrl+L` |
| The emblem looks broken | Set `FREEHAND_ASCII_BANNER=1` |
| The terminal is stuck after a crash | Close the tab, or run `reset` in Git Bash |

Windows Terminal gives the best result.

## Pasting

- **`Ctrl+V` pastes text instead of an image.** The clipboard must hold a bitmap or an image file. If you copied several
  files, only the first is used.
- **The image is rejected.** The limit is 20 MiB.
- **An image path was not attached.** Put quotes around a path that contains spaces.

## Undo and rewind

- **"Nothing to undo".** Undo works only for turns run in the terminal or web interface. It is off when you work directly
  in your user folder.
- **A file was not restored.** Files over 1 MB, files ignored by Git, and folders such as `node_modules`, `target`,
  `dist`, `build` and `.venv` are never recorded. A large file also excludes every other file with the same name.
- **A conflict appears.** You changed the same lines after the turn. Cancel to keep your edits, or force the restore to
  lose them.

## Sign-in and API errors

| Message | Fix |
| :--- | :--- |
| `Missing API key`, `Not signed in`, 401 | `/login` inside a session, or `freehand login` in a terminal |
| Usage limit or `insufficient_quota` | Wait for the limit to reset, or use another service |
| 400 about effort | `/effort` and choose a lower level |
| A service chosen with `/login` is forgotten | `freehand login SERVICE --default` |
| Wrong service after switching models | `freehand login SERVICE --default`, then start a new session |

If an edit to `transcript.json` is rejected, Freehand restores the previous copy and continues. `freehand trace ID` shows
each call's error.

## MCP

- **The model does not use a server you added.** It is not told about it. See
  [Configuration](configuration.md#mcp).
- **An `npx` server does not start.** Use `cmd /c npx …`.

## Reporting a problem

Open an [issue](https://github.com/konkomaji/freehand-for-windows/issues) with the output of `freehand --version`,
`freehand doctor` and `freehand status`. Remove names and paths that you do not want to share.
