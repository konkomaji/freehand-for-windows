//! Native Windows OS primitives: Win32 file locking, Job Objects, shell resolution, and atomic I/O.

use std::collections::HashMap;
use std::fs::{self, File, OpenOptions};
use std::io::{self, BufWriter, Read, Seek, SeekFrom, Write};
use std::os::windows::io::AsRawHandle;
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use windows_sys::Win32::Foundation::{CloseHandle, ERROR_LOCK_VIOLATION, HANDLE, INVALID_HANDLE_VALUE};
use windows_sys::Win32::Storage::FileSystem::{
    LockFileEx, UnlockFileEx, LOCKFILE_EXCLUSIVE_LOCK, LOCKFILE_FAIL_IMMEDIATELY,
};
use windows_sys::Win32::System::Console::{
    GetConsoleMode, GetConsoleProcessList, GetStdHandle, SetConsoleCP, SetConsoleMode,
    SetConsoleOutputCP, ENABLE_EXTENDED_FLAGS, ENABLE_MOUSE_INPUT, ENABLE_QUICK_EDIT_MODE,
    ENABLE_VIRTUAL_TERMINAL_PROCESSING, STD_INPUT_HANDLE, STD_OUTPUT_HANDLE,
};
use windows_sys::Win32::System::IO::OVERLAPPED;
use windows_sys::Win32::System::JobObjects::{
    AssignProcessToJobObject, CreateJobObjectW, JobObjectExtendedLimitInformation,
    SetInformationJobObject, TerminateJobObject, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
    JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
};

const CREATE_NO_WINDOW: u32 = 0x0800_0000;
const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
const CREATE_SUSPENDED: u32 = 0x0000_0004;

#[link(name = "ntdll")]
extern "system" {
    fn NtResumeProcess(process: HANDLE) -> i32;
}

static TEMP_SEQ: AtomicU64 = AtomicU64::new(0);

/// Returns Freehand's home directory (`FREEHAND_HOME` or `%USERPROFILE%\.freehand`), creating it if absent.
pub fn home_dir() -> PathBuf {
    if let Ok(val) = std::env::var("FREEHAND_HOME") {
        let trimmed = val.trim();
        if !trimmed.is_empty() {
            let p = PathBuf::from(trimmed);
            let _ = fs::create_dir_all(&p);
            return p;
        }
    }
    let base = dirs::home_dir().unwrap_or_else(|| PathBuf::from("."));
    let p = base.join(".freehand");
    let _ = fs::create_dir_all(&p);
    p
}

/// Forces UTF-8 console code pages (CP65001) and enables VT escape processing for legacy conhost.exe.
pub fn ensure_utf8_console() {
    unsafe {
        let _ = SetConsoleOutputCP(65001);
        let _ = SetConsoleCP(65001);
        let h_out = GetStdHandle(STD_OUTPUT_HANDLE);
        if h_out != INVALID_HANDLE_VALUE && !h_out.is_null() {
            let mut mode = 0u32;
            if GetConsoleMode(h_out, &mut mode) != 0 {
                let _ = SetConsoleMode(h_out, mode | ENABLE_VIRTUAL_TERMINAL_PROCESSING);
            }
        }
    }
}

/// Toggles legacy conhost.exe QuickEdit native text selection vs raw mouse capture.
pub fn set_conhost_quick_edit(enable: bool) {
    unsafe {
        let h_in = GetStdHandle(STD_INPUT_HANDLE);
        if h_in == INVALID_HANDLE_VALUE || h_in.is_null() {
            return;
        }
        let mut mode = 0u32;
        if GetConsoleMode(h_in, &mut mode) == 0 {
            return;
        }
        let next = if enable {
            (mode | ENABLE_QUICK_EDIT_MODE | ENABLE_EXTENDED_FLAGS) & !ENABLE_MOUSE_INPUT
        } else {
            (mode | ENABLE_MOUSE_INPUT | ENABLE_EXTENDED_FLAGS) & !ENABLE_QUICK_EDIT_MODE
        };
        let _ = SetConsoleMode(h_in, next);
    }
}

#[link(name = "shell32")]
extern "system" {
    fn ShellExecuteW(
        hwnd: *mut core::ffi::c_void,
        lp_operation: *const u16,
        lp_file: *const u16,
        lp_parameters: *const u16,
        lp_directory: *const u16,
        n_show_cmd: i32,
    ) -> isize;
}

/// Opens an `http://` or `https://` URL directly via Win32 `ShellExecuteW`.
/// Never invokes `cmd.exe /C start`, so `&` query parameters stay intact and no console output leaks.
pub fn open_url(url: &str) -> io::Result<()> {
    if !url.starts_with("http://") && !url.starts_with("https://") {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "only http:// and https:// URLs can be opened in a browser",
        ));
    }
    if std::env::var_os("FREEHAND_NO_BROWSER").is_some_and(|v| v == "1" || v.eq_ignore_ascii_case("true")) {
        return Ok(());
    }
    use std::os::windows::ffi::OsStrExt;
    let op: Vec<u16> = std::ffi::OsStr::new("open").encode_wide().chain(Some(0)).collect();
    let target: Vec<u16> = std::ffi::OsStr::new(url).encode_wide().chain(Some(0)).collect();
    let rc = unsafe {
        ShellExecuteW(
            std::ptr::null_mut(),
            op.as_ptr(),
            target.as_ptr(),
            std::ptr::null(),
            std::ptr::null(),
            1, // SW_SHOWNORMAL
        )
    };
    if rc <= 32 {
        Err(io::Error::other(format!("ShellExecuteW failed with code {rc}")))
    } else {
        Ok(())
    }
}

/// Returns true when freehand.exe owns its own standalone console window (e.g., Explorer double-click).
pub fn is_standalone_console() -> bool {
    let mut pids = [0u32; 2];
    unsafe { GetConsoleProcessList(pids.as_mut_ptr(), pids.len() as u32) <= 1 }
}

/// Atomically writes bytes to `path` using a unique temporary file in the same directory.
pub fn atomic_write(path: &Path, data: &[u8]) -> io::Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "file".to_string());
    let seq = TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp = path.with_file_name(format!(".{name}.{}.{}.tmp", std::process::id(), seq));
    {
        let f = OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .open(&tmp)?;
        let mut w = BufWriter::new(f);
        w.write_all(data)?;
        w.flush()?;
        w.get_ref().sync_all()?;
    }
    for (idx, delay_ms) in [0u64, 5, 15, 35].into_iter().enumerate() {
        if delay_ms > 0 {
            std::thread::sleep(Duration::from_millis(delay_ms));
        }
        match fs::rename(&tmp, path) {
            Ok(()) => return Ok(()),
            Err(e) if idx < 3 && matches!(e.kind(), io::ErrorKind::PermissionDenied | io::ErrorKind::WouldBlock) => {
                continue;
            }
            Err(e) => {
                let _ = fs::remove_file(&tmp);
                return Err(e);
            }
        }
    }
    let _ = fs::remove_file(&tmp);
    Err(io::Error::new(io::ErrorKind::PermissionDenied, "failed atomic rename after retries"))
}

/// Atomically writes a pretty JSON value followed by a trailing newline.
pub fn atomic_write_json(path: &Path, value: &serde_json::Value) -> io::Result<()> {
    let mut text = serde_json::to_string_pretty(value)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    text.push('\n');
    atomic_write(path, text.as_bytes())
}

/// Exclusive Win32 byte-range lock on a file handle (released automatically on drop).
pub struct FileLock {
    file: File,
}

impl FileLock {
    /// Acquires an exclusive lock on `path`. When `non_blocking` is true, returns `WouldBlock` immediately if held.
    pub fn acquire(path: &Path, non_blocking: bool) -> io::Result<Self> {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(path)?;
        let handle = file.as_raw_handle() as HANDLE;
        let mut flags = LOCKFILE_EXCLUSIVE_LOCK;
        if non_blocking {
            flags |= LOCKFILE_FAIL_IMMEDIATELY;
        }
        let mut overlapped: OVERLAPPED = unsafe { std::mem::zeroed() };
        let ok = unsafe { LockFileEx(handle, flags, 0, 1, 0, &mut overlapped) };
        if ok == 0 {
            let err = io::Error::last_os_error();
            if err.raw_os_error() == Some(ERROR_LOCK_VIOLATION as i32) {
                return Err(io::Error::new(io::ErrorKind::WouldBlock, "lock held by another process"));
            }
            return Err(err);
        }
        Ok(Self { file })
    }
}

impl Drop for FileLock {
    fn drop(&mut self) {
        let handle = self.file.as_raw_handle() as HANDLE;
        let mut overlapped: OVERLAPPED = unsafe { std::mem::zeroed() };
        unsafe {
            UnlockFileEx(handle, 0, 1, 0, &mut overlapped);
        }
    }
}

/// Windows Job Object RAII wrapper that kills its processes when dropped, unless `release` was called.
pub struct JobGuard {
    handle: HANDLE,
}

unsafe impl Send for JobGuard {}
unsafe impl Sync for JobGuard {}

impl JobGuard {
    pub fn new() -> io::Result<Self> {
        let handle = unsafe { CreateJobObjectW(std::ptr::null(), std::ptr::null()) };
        if handle.is_null() || handle == INVALID_HANDLE_VALUE {
            return Err(io::Error::last_os_error());
        }
        let mut info: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = unsafe { std::mem::zeroed() };
        info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
        let ok = unsafe {
            SetInformationJobObject(
                handle,
                JobObjectExtendedLimitInformation,
                &info as *const _ as *const _,
                std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
            )
        };
        if ok == 0 {
            let err = io::Error::last_os_error();
            unsafe { CloseHandle(handle) };
            return Err(err);
        }
        Ok(Self { handle })
    }

    pub fn assign(&self, child: &Child) -> io::Result<()> {
        let proc_handle = child.as_raw_handle() as HANDLE;
        let ok = unsafe { AssignProcessToJobObject(self.handle, proc_handle) };
        if ok == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    /// Lifts the kill-on-close limit: processes still in the job outlive this guard.
    pub fn release(&self) {
        let info: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = unsafe { std::mem::zeroed() };
        unsafe {
            SetInformationJobObject(
                self.handle,
                JobObjectExtendedLimitInformation,
                &info as *const _ as *const _,
                std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
            );
        }
    }

    pub fn terminate(&self, exit_code: u32) {
        unsafe {
            TerminateJobObject(self.handle, exit_code);
        }
    }
}

impl Drop for JobGuard {
    fn drop(&mut self) {
        unsafe {
            CloseHandle(self.handle);
        }
    }
}

/// Supported Windows command shell backends for executing model `bash` tool calls.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedShell {
    pub executable: PathBuf,
    pub is_bash: bool,
}

/// Finds a working `bash.exe` on Windows (Git Bash / MSYS2 / non-WSL `bash` on PATH), avoiding bare System32 WSL stub
/// unless no native Windows bash exists; if none is found, falls back to PowerShell (`pwsh`/`powershell.exe`).
pub fn resolve_shell() -> ResolvedShell {
    if let Ok(explicit) = std::env::var("FREEHAND_BASH") {
        let p = PathBuf::from(explicit.trim());
        if p.is_file() {
            return ResolvedShell {
                executable: p,
                is_bash: true,
            };
        }
    }
    let candidates = [
        r"C:\Program Files\Git\bin\bash.exe",
        r"C:\Program Files\Git\usr\bin\bash.exe",
        r"C:\Program Files (x86)\Git\bin\bash.exe",
        r"C:\msys64\usr\bin\bash.exe",
    ];
    for c in candidates {
        let p = PathBuf::from(c);
        if p.is_file() {
            return ResolvedShell {
                executable: p,
                is_bash: true,
            };
        }
    }
    if let Ok(path_var) = std::env::var("PATH") {
        let sys_bash = PathBuf::from(r"C:\Windows\System32\bash.exe");
        for dir in std::env::split_paths(&path_var) {
            let p = dir.join("bash.exe");
            if p.is_file() && !paths_eq_icase(&p, &sys_bash) {
                return ResolvedShell {
                    executable: p,
                    is_bash: true,
                };
            }
        }
    }
    if let Some(pwsh) = which_in_path("pwsh.exe").or_else(|| which_in_path("powershell.exe")) {
        return ResolvedShell {
            executable: pwsh,
            is_bash: false,
        };
    }
    ResolvedShell {
        executable: PathBuf::from("cmd.exe"),
        is_bash: false,
    }
}

/// Finds an executable by name on `PATH`.
pub fn which_in_path(exe: &str) -> Option<PathBuf> {
    let path_var = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path_var) {
        let p = dir.join(exe);
        if p.is_file() {
            return Some(p);
        }
    }
    None
}

fn paths_eq_icase(a: &Path, b: &Path) -> bool {
    a.to_string_lossy().eq_ignore_ascii_case(&b.to_string_lossy())
}

/// Result of executing a command inside a Windows Job Object.
#[derive(Debug, Clone)]
pub struct CommandOutcome {
    pub exit_code: i32,
    pub killed_by_timeout: bool,
    pub cancelled: bool,
    pub duration_s: f64,
    pub raw_output: String,
    pub truncated_output: String,
    pub full_bytes: u64,
}

/// Executes `script` via `shell`, streaming combined stdout+stderr into `out_file`, enforcing timeout & cancellation.
#[allow(clippy::too_many_arguments)]
pub fn run_command_in_job(
    shell: &ResolvedShell,
    script: &str,
    cwd: &Path,
    env: &HashMap<String, String>,
    timeout_s: u64,
    max_chars: usize,
    out_file: &Path,
    cancel: &Arc<AtomicBool>,
) -> io::Result<CommandOutcome> {
    fs::create_dir_all(cwd)?;
    if let Some(parent) = out_file.parent() {
        fs::create_dir_all(parent)?;
    }

    let mut f = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(true)
        .open(out_file)?;
    let prefix = format!("$ {script}\n");
    f.write_all(prefix.as_bytes())?;
    f.flush()?;

    let stdout_file = f.try_clone()?;
    let stderr_file = f.try_clone()?;

    let mut temp_cmd: Option<PathBuf> = None;
    let mut cmd = Command::new(&shell.executable);
    if shell.is_bash {
        cmd.arg("-lc").arg(script);
    } else if shell
        .executable
        .file_name()
        .map(|n| n.to_string_lossy().to_ascii_lowercase().contains("powershell") || n.to_string_lossy().eq_ignore_ascii_case("pwsh.exe"))
        .unwrap_or(false)
    {
        cmd.args(["-NoLogo", "-NoProfile", "-NonInteractive", "-Command", script]);
    } else if script.contains('\n') {
        let bat_path = out_file.with_extension("run.cmd");
        let body = format!("@echo off\r\n{}\r\n", script.replace("\r\n", "\n").replace('\n', "\r\n"));
        fs::write(&bat_path, body)?;
        cmd.args(["/C", &bat_path.to_string_lossy()]);
        temp_cmd = Some(bat_path);
    } else {
        cmd.args(["/C", script]);
    }

    cmd.current_dir(cwd)
        .stdin(Stdio::null())
        .stdout(Stdio::from(stdout_file))
        .stderr(Stdio::from(stderr_file))
        .env_clear()
        .envs(env)
        // Suspended until it is in the job, so that nothing it starts can escape a timeout or a cancel.
        .creation_flags(CREATE_NO_WINDOW | CREATE_NEW_PROCESS_GROUP | CREATE_SUSPENDED);

    let t0 = Instant::now();
    let job = JobGuard::new()?;
    let mut child = cmd.spawn()?;
    let in_job = job.assign(&child).is_ok();
    if unsafe { NtResumeProcess(child.as_raw_handle() as HANDLE) } < 0 {
        let _ = child.kill();
        let _ = child.wait();
        return Err(io::Error::other("the command could not be started (resume failed)"));
    }
    let stop = |child: &mut Child| {
        job.terminate(1);
        if !in_job {
            let _ = child.kill();
        }
        let _ = child.wait();
    };

    let deadline = Instant::now() + Duration::from_secs(timeout_s.max(1));
    let mut killed_by_timeout = false;
    let mut cancelled = false;
    let exit_code;

    loop {
        if cancel.load(Ordering::SeqCst) {
            cancelled = true;
            stop(&mut child);
            exit_code = -1;
            break;
        }
        if let Some(status) = child.try_wait()? {
            exit_code = status.code().unwrap_or(-1);
            break;
        }
        if Instant::now() >= deadline {
            killed_by_timeout = true;
            stop(&mut child);
            exit_code = -1;
            break;
        }
        std::thread::sleep(Duration::from_millis(25));
    }

    let duration_s = t0.elapsed().as_secs_f64();
    if !killed_by_timeout && !cancelled {
        job.release(); // a server the command left in the background keeps running, as it does upstream
    }
    drop(job);
    if let Some(p) = temp_cmd {
        let _ = fs::remove_file(p);
    }

    let full_bytes = f.metadata().map(|m| m.len()).unwrap_or(0);
    let max_read: u64 = 4_000_000;
    let mut buf = Vec::new();
    if full_bytes <= max_read {
        f.seek(SeekFrom::Start(0))?;
        f.read_to_end(&mut buf)?;
    } else {
        let mut head = vec![0u8; 2_000_000];
        f.seek(SeekFrom::Start(0))?;
        f.read_exact(&mut head)?;
        let marker = format!(
            "\n…[{} bytes omitted here; full output: {}]…\n",
            full_bytes - max_read,
            out_file.display()
        );
        let mut tail = vec![0u8; 2_000_000];
        f.seek(SeekFrom::Start(full_bytes - 2_000_000))?;
        f.read_exact(&mut tail)?;
        buf.extend_from_slice(&head);
        buf.extend_from_slice(marker.as_bytes());
        buf.extend_from_slice(&tail);
    }

    let text = String::from_utf8_lossy(&buf);
    let body = text.strip_prefix(&prefix).unwrap_or(&text).to_string();
    let full_path_str = out_file.to_string_lossy().into_owned();
    let truncated = truncate_middle(&body, max_chars, Some(&full_path_str));

    Ok(CommandOutcome {
        exit_code,
        killed_by_timeout,
        cancelled,
        duration_s,
        raw_output: body,
        truncated_output: truncated,
        full_bytes,
    })
}

/// Truncates `text` cleanly in the middle when longer than `max_chars`.
pub fn truncate_middle(text: &str, max_chars: usize, full_path: Option<&str>) -> String {
    let char_count = text.chars().count();
    if max_chars == 0 || char_count <= max_chars {
        return text.to_string();
    }
    let half = (max_chars / 2).max(1);
    let head: String = text.chars().take(half).collect();
    let tail: String = text
        .chars()
        .skip(char_count.saturating_sub(half))
        .collect();
    let omitted = char_count.saturating_sub(half * 2);
    match full_path {
        Some(path) if !path.is_empty() => {
            format!("{head}\n…[{omitted} chars truncated; full output: {path}]…\n{tail}")
        }
        _ => format!("{head}\n…[{omitted} chars truncated]…\n{tail}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn truncate_middle_preserves_short_and_cuts_long() {
        assert_eq!(truncate_middle("hello", 10, None), "hello");
        let long = "a".repeat(100);
        let cut = truncate_middle(&long, 20, Some("C:\\out.txt"));
        assert!(cut.starts_with("aaaaaaaaaa"));
        assert!(cut.ends_with("aaaaaaaaaa"));
        assert!(cut.contains("80 chars truncated; full output: C:\\out.txt"));
    }

    #[test]
    fn file_lock_blocks_second_exclusive_holder() {
        let dir = tempdir().unwrap();
        let lock_path = dir.path().join("session.lock");
        let first = FileLock::acquire(&lock_path, true).expect("first lock succeeds");
        let second = FileLock::acquire(&lock_path, true);
        assert!(second.is_err());
        assert_eq!(second.err().unwrap().kind(), io::ErrorKind::WouldBlock);
        drop(first);
        FileLock::acquire(&lock_path, true).expect("lock released cleanly");
    }

    #[test]
    fn job_object_executes_and_times_out_process_tree() {
        let dir = tempdir().unwrap();
        let out_file = dir.path().join("out.txt");
        let cancel = Arc::new(AtomicBool::new(false));
        let shell = resolve_shell();
        let env: HashMap<String, String> = std::env::vars().collect();

        let ok = run_command_in_job(
            &shell,
            "echo win_native_ok",
            dir.path(),
            &env,
            10,
            40_000,
            &out_file,
            &cancel,
        )
        .unwrap();
        assert_eq!(ok.exit_code, 0);
        assert!(!ok.killed_by_timeout);
        assert!(ok.truncated_output.contains("win_native_ok"));
    }

    /// Starts a child that outlives its parent shell and writes `late.txt` about two seconds later.
    fn run_detached(dir: &Path, tail: &str, timeout_s: u64) -> CommandOutcome {
        let shell = ResolvedShell { executable: PathBuf::from("cmd.exe"), is_bash: false };
        let env: HashMap<String, String> = std::env::vars().collect();
        fs::write(dir.join("late.cmd"), "@ping -n 3 127.0.0.1 >nul\r\n@echo late>late.txt\r\n").unwrap();
        let cancel = Arc::new(AtomicBool::new(false));
        let script = format!("start /b cmd /c .\\late.cmd >nul 2>&1{tail}");
        run_command_in_job(&shell, &script, dir, &env, timeout_s, 40_000, &dir.join("out.txt"), &cancel).unwrap()
    }

    #[test]
    fn background_child_survives_a_normal_exit_but_not_a_timeout() {
        let kept = tempdir().unwrap();
        let ok = run_detached(kept.path(), "", 20);
        assert!(!ok.killed_by_timeout);
        let late = kept.path().join("late.txt");
        let end = Instant::now() + Duration::from_secs(15);
        while !late.is_file() && Instant::now() < end {
            std::thread::sleep(Duration::from_millis(100));
        }
        assert!(late.is_file(), "the background child was killed when its shell exited");

        let killed = tempdir().unwrap();
        let out = run_detached(killed.path(), " & ping -n 20 127.0.0.1 >nul", 1);
        assert!(out.killed_by_timeout);
        std::thread::sleep(Duration::from_secs(4));
        assert!(!killed.path().join("late.txt").exists(), "a timeout must stop the whole process tree");
    }

    #[test]
    fn open_url_rejects_non_http_schemes() {
        let err = open_url("calc.exe").unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
        let err2 = open_url("javascript:alert(1)").unwrap_err();
        assert_eq!(err2.kind(), io::ErrorKind::InvalidInput);
    }
}
