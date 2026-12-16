# Windows internals

How the port replaces the POSIX parts of upstream Freehand.

## Shell selection (`freehand-core/src/win.rs`)

`resolve_shell` uses the first shell it finds:

1. `FREEHAND_BASH`
2. `C:\Program Files\Git\bin\bash.exe`, then `C:\Program Files\Git\usr\bin\bash.exe`
3. `C:\Program Files (x86)\Git\bin\bash.exe`
4. `C:\msys64\usr\bin\bash.exe`
5. `bash.exe` on `PATH`, except `C:\Windows\System32\bash.exe`, which is the WSL launcher
6. `pwsh.exe`, then `powershell.exe`, then `cmd.exe`

Git installed elsewhere is found only if its `bash.exe` is on `PATH`.

## Process trees

Each command starts with `CREATE_NO_WINDOW | CREATE_NEW_PROCESS_GROUP` and is assigned to a Job Object with
`JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE`. A timeout or `Esc` terminates the job and everything in it.

- **Background jobs do not survive.** The job closes when the command returns, so `nohup CMD &` is killed too.
- **Assignment is best effort.** The process starts before it joins the job, and a failed assignment is ignored. A
  grandchild that starts first can escape. If assignment fails, a timeout waits for the command to end by itself.

## File locks and atomic writes

- `FileLock` wraps `LockFileEx` and releases the lock on drop. Locks are separate files, such as `auth.lock` for
  `auth.json` and `config.lock` for `config.json`. They guard writes and token refreshes, not reads.
- `atomic_write` writes a temporary file beside the target, calls `sync_all`, then renames it. It retries when Windows
  briefly denies access, which is common while Defender or the indexer reads a new file.

## Clipboard and images (`freehand-winpty`)

| Format | Support |
| :--- | :--- |
| `CF_DIB` | 24 and 32 bits per pixel, including `BI_BITFIELDS` masks |
| `CF_HDROP` | The first file only, if it is an image |
| `CF_UNICODETEXT` | Text copy and paste |

Input images may be up to 20 MiB. They are scaled to at most 2048 pixels per side with Lanczos3 and compressed towards
`image_max_bytes` (4,000,000 by default). The last fallback is a JPEG at quality 55, which can still exceed that limit.
EXIF rotation is applied to JPEG files. It is lost for images copied from Explorer, which are converted to PNG first.

## ConPTY (`freehand-winpty/src/conpty.rs`)

`ConPtyTerminal` creates a pseudoconsole with `CreatePseudoConsole` and keeps the last 1,000,000 bytes of output. The
shell is `FREEHAND_PTY_SHELL` if set, then `pwsh`, `powershell` or `cmd`. It never picks Git Bash by itself. A character
split across two reads can appear as `�`. This code is for web terminal panels, which do not work yet. See
[Known problems](upstream-comparison.md#known-problems).

## MCP broker (`freehand-mcp/src/mcp.rs`)

`freehand mcp daemon NAME` keeps one stdio MCP server running, in place of upstream's Unix socket. It listens on a
random `127.0.0.1` port and writes its address, token and process id to `%FREEHAND_HOME%\mcp\<hash>.json`. The token is
192 bits and is compared in constant time. The broker exits after 300 idle seconds by default.

## TLS and proxies (`freehand-core/src/auth.rs`)

TLS uses `rustls` with the Mozilla root certificates built in. **The Windows certificate store is not used.** Set
`SSL_CERT_FILE` to a PEM file to add a company root. A missing or invalid file is ignored without a message.

## Console setup

- The console is switched to UTF-8 and virtual terminal processing at startup.
- Mouse capture is on by default, which turns QuickEdit off. `/mouse` switches it.
- Frames are drawn inside synchronized updates (`\x1b[?2026h` to `l`), and only changed rows are written.
- The Braille emblem appears if `WT_SESSION`, `TERM_PROGRAM`, `ConEmuPID` or `TERM` is set. Otherwise the ASCII emblem
  is used. `FREEHAND_ASCII_BANNER=1` forces ASCII.

## Browser and installer

- Links open with `ShellExecuteW`, because `cmd /C start` breaks URLs that contain `&`.
- `freehand install` copies the program to `%LOCALAPPDATA%\Programs\Freehand`, removes its `Zone.Identifier` stream and
  adds the folder to your user `PATH`. `freehand uninstall` removes the program and the `PATH` entry.
