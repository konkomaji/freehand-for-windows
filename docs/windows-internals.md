# Windows Native Internals

This document details how Unix/POSIX mechanisms from upstream Freehand are re-implemented natively on Win32 in Rust.

## 1. Shell Resolution & Process-Tree Isolation (`freehand-core/src/win.rs`)

- **Shell Discovery (`resolve_shell`):** Checks `FREEHAND_BASH`, then probes `C:\Program Files\Git\bin\bash.exe`, `C:\Program Files\Git\usr\bin\bash.exe`, `C:\Program Files (x86)\Git\bin\bash.exe`, `C:\msys64\usr\bin\bash.exe`, and `PATH` entries for non-WSL `bash.exe` (skipping `C:\Windows\System32\bash.exe`). Falls back cleanly to `pwsh.exe`, `powershell.exe`, or `cmd.exe` (wrapping multiline `cmd` scripts in temporary `.run.cmd` files).
- **Win32 Job Objects (`JobGuard`):** Every `bash` invocation spawns with `CREATE_NO_WINDOW | CREATE_NEW_PROCESS_GROUP` and is attached to an anonymous Win32 Job Object configured with `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE`. When a timeout or `Esc` cancellation triggers, `TerminateJobObject` kills the entire child process tree—including background subshells or test runners—with zero orphaned processes.

## 2. File Locking & NTFS Atomic Writes (`freehand-core/src/win.rs`)

- **`FileLock`:** Uses Win32 `LockFileEx` (`LOCKFILE_EXCLUSIVE_LOCK`, plus `LOCKFILE_FAIL_IMMEDIATELY` for non-blocking locks) and `UnlockFileEx` on Drop across `auth.json`, `config.json`, `session.lock`, and `snapshots/freehand.lock`.
- **`atomic_write`:** Writes to `.filename.<pid>.<seq>.tmp`, flushes & `sync_all()`s to disk, and renames atomically with bounded backoff retries on transient NTFS `PermissionDenied` / `WouldBlock` errors (common when Windows Defender or Search Indexer inspects new files). Unlinks temporary files automatically on failure.

## 3. Native Win32 Clipboard & Image Preprocessing (`freehand-winpty`)

- **Text Copy/Paste (`clipboard.rs`):** Encodes/decodes UTF-16LE (`CF_UNICODETEXT`) via `OpenClipboard` / `GlobalAlloc(GMEM_MOVEABLE)` / `GlobalLock`.
- **Image Paste (`read_image_png`):**
  - Decodes `CF_DIB` (`24bpp` & `32bpp`), including `BI_BITFIELDS` (`biCompression == 3`) custom RGB masks produced by Windows Snipping Tool and browsers.
  - Supports `CF_HDROP` (`DROPFILES` UTF-16/ANSI path parsing) when image files are copied directly from Windows Explorer.
- **Resize & Orientation (`attachments.rs`):** Validates input up to 20 MB, applies EXIF TIFF orientation, downscales via Lanczos3 up to `2048px`, and compresses PNG/JPEG down to `image_max_bytes` (default `4 MB`).

## 4. Native Win32 ConPTY (`freehand-winpty/src/conpty.rs`)

Used by `freehand web` interactive terminal panels (`freehand-server`), `ConPtyTerminal::spawn` calls Windows 10/11 `CreatePseudoConsole` cleanly:

- Allocates paired pipes for pseudoconsole input/output and binds `PROC_THREAD_ATTRIBUTE_PSEUDOCONSOLE` via `InitializeProcThreadAttributeList` + `CreateProcessW(EXTENDED_STARTUPINFO_PRESENT)`.
- Streams output continuously into a 1 MB UTF-8-boundary-safe ring buffer tracked by monotonically increasing byte cursors.
- Supports live `ResizePseudoConsole` and safe handle cleanup (`ClosePseudoConsole` + `DeleteProcThreadAttributeList` + RAII `HandleGuard`).

## 5. Loopback TCP+Token MCP Broker (`freehand-mcp/src/mcp.rs`)

Because `AF_UNIX` domain socket permissions and behavior differ across Windows builds, persistent MCP daemons (`freehand mcp daemon`) bind to `127.0.0.1:0`, write a random `auth_token` + `port` state file under `%FREEHAND_HOME%\mcp-daemons\<name>.json`, and authenticate requests with SHA256-safe constant-time comparison (`subtle::ConstantTimeEq`).

## 6. TLS & Corporate Proxies (`freehand-core/src/auth.rs`)

`shared_http_client()` initializes a pooled `reqwest::Client` (reusing HTTP/2 connections and TLS session state across turns) and automatically loads custom PEM certificates from `SSL_CERT_FILE` when set.

## 7. Direct Win32 Browser Dispatch, `conhost.exe` Selection & PATH Installer

- **Browser URL Launch (`win::open_url`):** Calls `ShellExecuteW(..., "open", url, ..., SW_SHOWNORMAL)` directly in-process via `shell32.dll` rather than `cmd.exe /C start`. Because `cmd.exe` splits unquoted `&` query strings (which previously truncated ChatGPT OAuth URLs at `?client_id=dynamic_agent_client` and leaked errors into raw mode), `ShellExecuteW` preserves full OAuth URLs cleanly with zero console leakage. `wait_for_callback` also uses a 3-second socket read timeout so Chrome/Edge preconnect sockets cannot block loopback sign-in.
- **Console Host (`conhost.exe`) & Synchronized VT Painting (`win.rs`, `tui.rs`, `brand.rs`):** Enforces UTF-8 (`SetConsoleOutputCP(65001)` / `SetConsoleCP(65001)`) and `ENABLE_VIRTUAL_TERMINAL_PROCESSING` on startup; disables mouse capture by default (`ENABLE_QUICK_EDIT_MODE` preserved in raw mode via `set_conhost_quick_edit`) so native text selection works in both Windows Terminal and `conhost.exe` (`/mouse` toggles optional in-app scroll/drag-copy); renders frames inside `\x1b[?2026h`..`l` synchronized updates with cursor hiding before `MoveTo(0, 0)`; and switches `brand.rs` to an aligned 9-column ASCII emblem when legacy `conhost.exe` is detected.
- **Self-Contained Installer (`freehand install` / `freehand uninstall`):** Copies `freehand.exe` into `%LOCALAPPDATA%\Programs\Freehand\freehand.exe`, removes the NTFS `Zone.Identifier` ADS tag, and registers `%LOCALAPPDATA%\Programs\Freehand` in User `PATH`.
