//! Pure Win32 ConPTY (`CreatePseudoConsole` / `ResizePseudoConsole` / `ClosePseudoConsole`) pseudo-terminal.

use std::ffi::OsStr;
use std::io;
use std::os::windows::ffi::OsStrExt;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::{json, Value};
use uuid::Uuid;
use windows_sys::Win32::Foundation::{CloseHandle, HANDLE, INVALID_HANDLE_VALUE};
use windows_sys::Win32::Storage::FileSystem::{ReadFile, WriteFile};
use windows_sys::Win32::System::Console::{
    ClosePseudoConsole, CreatePseudoConsole, ResizePseudoConsole, COORD, HPCON,
};
use windows_sys::Win32::System::Pipes::CreatePipe;
use windows_sys::Win32::System::Threading::{
    CreateProcessW, DeleteProcThreadAttributeList, GetExitCodeProcess, InitializeProcThreadAttributeList,
    TerminateProcess, UpdateProcThreadAttribute, WaitForSingleObject, EXTENDED_STARTUPINFO_PRESENT,
    PROCESS_INFORMATION, STARTUPINFOEXW, STARTUPINFOW,
};

use freehand_core::win;

const PROC_THREAD_ATTRIBUTE_PSEUDOCONSOLE: usize = 0x0002_0016;
const STILL_ACTIVE_CODE: u32 = 259;
const STARTF_USESTDHANDLES: u32 = 0x0000_0100;

fn wide_null(s: &OsStr) -> Vec<u16> {
    s.encode_wide().chain(std::iter::once(0)).collect()
}

struct HandleGuard(HANDLE);
unsafe impl Send for HandleGuard {}
unsafe impl Sync for HandleGuard {}
impl Drop for HandleGuard {
    fn drop(&mut self) {
        if !self.0.is_null() && self.0 != INVALID_HANDLE_VALUE {
            unsafe { CloseHandle(self.0) };
        }
    }
}

struct ConPtyInner {
    output: String,
    offset: usize,
    exit_code: Option<i32>,
}

pub struct ConPtyTerminal {
    pub id: String,
    pub owner: String,
    pub cwd: String,
    pub name: String,
    pub started: f64,
    hpc: Arc<Mutex<Option<HPCON>>>,
    write_pipe: Arc<Mutex<Option<HandleGuard>>>,
    proc_guard: Arc<HandleGuard>,
    inner: Arc<Mutex<ConPtyInner>>,
}

unsafe impl Send for ConPtyTerminal {}
unsafe impl Sync for ConPtyTerminal {}

impl ConPtyTerminal {
    /// Spawns an interactive Windows pseudo-terminal running `powershell.exe` / `pwsh.exe` (or `FREEHAND_PTY_SHELL`).
    pub fn spawn(cwd: &Path, owner: &str, rows: i16, cols: i16) -> io::Result<Self> {
        let mut pty_in_read: HANDLE = std::ptr::null_mut();
        let mut pty_in_write: HANDLE = std::ptr::null_mut();
        let mut pty_out_read: HANDLE = std::ptr::null_mut();
        let mut pty_out_write: HANDLE = std::ptr::null_mut();

        unsafe {
            if CreatePipe(&mut pty_in_read, &mut pty_in_write, std::ptr::null(), 0) == 0 {
                return Err(io::Error::last_os_error());
            }
            if CreatePipe(&mut pty_out_read, &mut pty_out_write, std::ptr::null(), 0) == 0 {
                CloseHandle(pty_in_read);
                CloseHandle(pty_in_write);
                return Err(io::Error::last_os_error());
            }
        }

        let size = COORD {
            X: cols.clamp(10, 500),
            Y: rows.clamp(2, 200),
        };
        let mut hpc: HPCON = 0;
        let hr = unsafe { CreatePseudoConsole(size, pty_in_read, pty_out_write, 0, &mut hpc) };
        unsafe {
            CloseHandle(pty_in_read);
            CloseHandle(pty_out_write);
        }
        if hr != 0 {
            unsafe {
                CloseHandle(pty_in_write);
                CloseHandle(pty_out_read);
            }
            return Err(io::Error::from_raw_os_error(hr));
        }

        let shell_cmd = default_interactive_shell();
        let mut cmd_w = wide_null(OsStr::new(&shell_cmd));
        let cwd_w = wide_null(cwd.as_os_str());

        let mut attr_size: usize = 0;
        unsafe {
            InitializeProcThreadAttributeList(std::ptr::null_mut(), 1, 0, &mut attr_size);
        }
        let mut attr_buf = vec![0u8; attr_size];
        let attr_list = attr_buf.as_mut_ptr() as *mut _;
        unsafe {
            if InitializeProcThreadAttributeList(attr_list, 1, 0, &mut attr_size) == 0 {
                let err = io::Error::last_os_error();
                ClosePseudoConsole(hpc);
                CloseHandle(pty_in_write);
                CloseHandle(pty_out_read);
                return Err(err);
            }
            if UpdateProcThreadAttribute(
                attr_list,
                0,
                PROC_THREAD_ATTRIBUTE_PSEUDOCONSOLE,
                hpc as *const _,
                std::mem::size_of::<HPCON>(),
                std::ptr::null_mut(),
                std::ptr::null(),
            ) == 0
            {
                let err = io::Error::last_os_error();
                DeleteProcThreadAttributeList(attr_list);
                ClosePseudoConsole(hpc);
                CloseHandle(pty_in_write);
                CloseHandle(pty_out_read);
                return Err(err);
            }
        }

        let mut si_ex: STARTUPINFOEXW = unsafe { std::mem::zeroed() };
        si_ex.StartupInfo.cb = std::mem::size_of::<STARTUPINFOEXW>() as u32;
        si_ex.StartupInfo.dwFlags = STARTF_USESTDHANDLES;
        si_ex.StartupInfo.hStdInput = INVALID_HANDLE_VALUE;
        si_ex.StartupInfo.hStdOutput = INVALID_HANDLE_VALUE;
        si_ex.StartupInfo.hStdError = INVALID_HANDLE_VALUE;
        si_ex.lpAttributeList = attr_list;
        let mut pi: PROCESS_INFORMATION = unsafe { std::mem::zeroed() };

        let ok = unsafe {
            CreateProcessW(
                std::ptr::null(),
                cmd_w.as_mut_ptr(),
                std::ptr::null(),
                std::ptr::null(),
                0,
                EXTENDED_STARTUPINFO_PRESENT,
                std::ptr::null(),
                cwd_w.as_ptr(),
                &si_ex as *const _ as *const STARTUPINFOW,
                &mut pi,
            )
        };
        unsafe {
            DeleteProcThreadAttributeList(attr_list);
        }
        if ok == 0 {
            let err = io::Error::last_os_error();
            unsafe {
                ClosePseudoConsole(hpc);
                CloseHandle(pty_in_write);
                CloseHandle(pty_out_read);
            }
            return Err(err);
        }
        unsafe {
            CloseHandle(pi.hThread);
        }

        let inner = Arc::new(Mutex::new(ConPtyInner {
            output: String::new(),
            offset: 0,
            exit_code: None,
        }));
        let inner_rd = inner.clone();
        let proc_guard = Arc::new(HandleGuard(pi.hProcess));
        let proc_rd = proc_guard.clone();
        let read_guard = HandleGuard(pty_out_read);
        let hpc_arc = Arc::new(Mutex::new(Some(hpc)));
        let hpc_rd = hpc_arc.clone();

        thread::spawn(move || {
            let _keep_read = read_guard;
            let mut buf = [0u8; 16384];
            let mut pending: Vec<u8> = Vec::new();
            loop {
                let mut n: u32 = 0;
                let ok = unsafe {
                    ReadFile(
                        _keep_read.0,
                        buf.as_mut_ptr() as *mut _,
                        buf.len() as u32,
                        &mut n,
                        std::ptr::null_mut(),
                    )
                };
                if ok == 0 || n == 0 {
                    break;
                }
                pending.extend_from_slice(&buf[..n as usize]);
                let text = take_utf8(&mut pending);
                let mut g = inner_rd.lock().unwrap();
                g.output.push_str(&text);
                if g.output.len() > 1_000_000 {
                    let cut = g.output.len() - 1_000_000;
                    // Advance to valid UTF-8 boundary
                    let safe_cut = (cut..g.output.len())
                        .find(|idx| g.output.is_char_boundary(*idx))
                        .unwrap_or(g.output.len());
                    g.output.drain(..safe_cut);
                    g.offset += safe_cut;
                }
            }
            let _ = hpc_rd.lock().unwrap().take().map(|h| unsafe { ClosePseudoConsole(h) });
            unsafe { WaitForSingleObject(proc_rd.0, 2000) };
            let mut code: u32 = 0;
            unsafe { GetExitCodeProcess(proc_rd.0, &mut code) };
            inner_rd.lock().unwrap().exit_code = Some(code as i32);
        });

        let started = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs_f64())
            .unwrap_or(0.0);

        Ok(Self {
            id: Uuid::new_v4().simple().to_string(),
            owner: owner.to_string(),
            cwd: cwd.to_string_lossy().into_owned(),
            name: String::new(),
            started,
            hpc: hpc_arc,
            write_pipe: Arc::new(Mutex::new(Some(HandleGuard(pty_in_write)))),
            proc_guard,
            inner,
        })
    }

    pub fn is_alive(&self) -> bool {
        let mut code: u32 = 0;
        let ok = unsafe { GetExitCodeProcess(self.proc_guard.0, &mut code) };
        if ok == 0 {
            return false;
        }
        code == STILL_ACTIVE_CODE
    }

    pub fn read(&self, after: usize) -> Value {
        let mut g = self.inner.lock().unwrap();
        if g.exit_code.is_none() && !self.is_alive() {
            let mut code: u32 = 0;
            unsafe { GetExitCodeProcess(self.proc_guard.0, &mut code) };
            g.exit_code = Some(code as i32);
        }
        let reset = after < g.offset;
        let start = after.saturating_sub(g.offset).min(g.output.len());
        let safe_start = (start..=g.output.len())
            .find(|i| g.output.is_char_boundary(*i))
            .unwrap_or(g.output.len());
        let slice = g.output[safe_start..].to_string();
        let cursor = g.offset + g.output.len();
        json!({
            "id": self.id,
            "cwd": self.cwd,
            "owner": self.owner,
            "started": self.started,
            "name": self.name,
            "output": slice,
            "reset": reset,
            "cursor": cursor,
            "exit": g.exit_code
        })
    }

    pub fn write(&self, text: &str) -> Result<(), String> {
        if !self.is_alive() {
            return Err("This terminal has exited. Start a new terminal.".into());
        }
        let bytes = text.as_bytes();
        if bytes.len() > 65536 {
            return Err("Terminal input is limited to 64 KB.".into());
        }
        let guard = self.write_pipe.lock().unwrap();
        let Some(handle) = guard.as_ref() else {
            return Err("This terminal has closed.".into());
        };
        let mut offset = 0usize;
        while offset < bytes.len() {
            let mut written: u32 = 0;
            let ok = unsafe {
                WriteFile(
                    handle.0,
                    bytes[offset..].as_ptr() as *const _,
                    (bytes.len() - offset) as u32,
                    &mut written,
                    std::ptr::null_mut(),
                )
            };
            if ok == 0 {
                return Err("This terminal has closed.".into());
            }
            offset += written as usize;
        }
        Ok(())
    }

    pub fn resize(&self, rows: i16, cols: i16) {
        if let Some(h) = *self.hpc.lock().unwrap() {
            let size = COORD {
                X: cols.clamp(10, 500),
                Y: rows.clamp(2, 200),
            };
            unsafe {
                ResizePseudoConsole(h, size);
            }
        }
    }

    pub fn close(&self) {
        *self.write_pipe.lock().unwrap() = None;
        if let Some(h) = self.hpc.lock().unwrap().take() {
            unsafe { ClosePseudoConsole(h) };
        }
        if self.is_alive() {
            unsafe { TerminateProcess(self.proc_guard.0, 0) };
        }
    }
}

impl Drop for ConPtyTerminal {
    fn drop(&mut self) {
        self.close();
    }
}

/// Takes the text out of `pending`, leaving the start of a character whose other bytes are still to come.
fn take_utf8(pending: &mut Vec<u8>) -> String {
    let mut out = String::with_capacity(pending.len());
    let mut keep = 0;
    for chunk in pending.utf8_chunks() {
        out.push_str(chunk.valid());
        let bad = chunk.invalid();
        if std::str::from_utf8(bad).is_err_and(|e| e.error_len().is_none()) {
            keep = bad.len();
        } else if !bad.is_empty() {
            out.push(char::REPLACEMENT_CHARACTER);
        }
    }
    pending.drain(..pending.len() - keep);
    out
}

fn default_interactive_shell() -> String {
    if let Ok(explicit) = std::env::var("FREEHAND_PTY_SHELL") {
        let t = explicit.trim();
        if !t.is_empty() {
            return t.to_string();
        }
    }
    if let Some(pwsh) = win::which_in_path("pwsh.exe") {
        return format!("\"{}\" -NoLogo", pwsh.display());
    }
    if let Some(ps) = win::which_in_path("powershell.exe") {
        return format!("\"{}\" -NoLogo", ps.display());
    }
    "cmd.exe".to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn a_character_split_between_reads_stays_whole() {
        let text = "a é 漢 🦀 z";
        for cut in 0..=text.len() {
            let (a, b) = text.as_bytes().split_at(cut);
            let mut pending = a.to_vec();
            let mut got = take_utf8(&mut pending);
            pending.extend_from_slice(b);
            got.push_str(&take_utf8(&mut pending));
            assert_eq!(got, text, "cut at {cut}");
            assert!(pending.is_empty());
        }
        // Bytes that can never become a character are replaced, not held back.
        let mut pending = b"x\xffy\xe6\xbc".to_vec();
        assert_eq!(take_utf8(&mut pending), "x\u{fffd}y");
        assert_eq!(pending, b"\xe6\xbc");
    }

    #[test]
    fn conpty_spawns_runs_command_and_closes_cleanly() {
        let dir = tempdir().unwrap();
        let term = ConPtyTerminal::spawn(dir.path(), "test", 30, 100).expect("ConPTY spawn");
        term.resize(40, 120);
        term.write("echo CONPTY_WIN_OK\r\nexit\r\n").unwrap();

        let mut acc = String::new();
        let mut cursor = 0;
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(8);
        while std::time::Instant::now() < deadline {
            let snap = term.read(cursor);
            cursor = snap["cursor"].as_u64().unwrap_or(0) as usize;
            if let Some(s) = snap["output"].as_str() {
                acc.push_str(s);
            }
            if acc.contains("CONPTY_WIN_OK") {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
        assert!(acc.contains("CONPTY_WIN_OK"), "captured ConPTY output: {acc}");
    }
}
