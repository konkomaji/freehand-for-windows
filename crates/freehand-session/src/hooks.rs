//! User lifecycle hooks (`on_session_start`, `pre_bash`, `post_bash`, `post_turn`) executed natively on Windows.

use std::io::Read;
use std::os::windows::process::CommandExt;
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use serde_json::{Map, Value};

use freehand_core::agent::Agent;
use freehand_core::win;

const CREATE_NO_WINDOW: u32 = 0x0800_0000;
const HOOK_TIMEOUT: Duration = Duration::from_secs(30);

fn run_hook_cmd(script: &str, cwd: &Path, extra_env: &[(&str, String)]) -> Result<(i32, String), String> {
    let shell = win::resolve_shell();
    let mut cmd = Command::new(&shell.executable);
    if shell.is_bash {
        cmd.arg("-lc").arg(script);
    } else {
        cmd.args(["-NoLogo", "-NoProfile", "-NonInteractive", "-Command", script]);
    }
    cmd.current_dir(cwd)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .creation_flags(CREATE_NO_WINDOW);
    for (k, v) in extra_env {
        cmd.env(k, v);
    }
    let mut child = cmd.spawn().map_err(|e| e.to_string())?;
    let deadline = Instant::now() + HOOK_TIMEOUT;
    let status = loop {
        if let Some(st) = child.try_wait().map_err(|e| e.to_string())? {
            break st;
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            return Err("hook timed out after 30s".into());
        }
        std::thread::sleep(Duration::from_millis(20));
    };
    let mut out_s = String::new();
    let mut err_s = String::new();
    if let Some(mut s) = child.stdout.take() {
        let _ = s.read_to_string(&mut out_s);
    }
    if let Some(mut s) = child.stderr.take() {
        let _ = s.read_to_string(&mut err_s);
    }
    let code = status.code().unwrap_or(1);
    let combined = format!("{out_s}{err_s}");
    Ok((code, combined.trim().to_string()))
}

pub fn attach(agent: &mut Agent, settings: &Map<String, Value>, cwd: &Path) {
    let Some(hooks) = settings.get("hooks").and_then(Value::as_object) else {
        return;
    };
    let cwd_owned = cwd.to_path_buf();
    let sess_str = agent.dir.to_string_lossy().into_owned();

    if let Some(cmd) = hooks.get("on_session_start").and_then(Value::as_str) {
        let _ = run_hook_cmd(cmd, &cwd_owned, &[("FREEHAND_SESSION", sess_str.clone())]);
    }
    if let Some(cmd) = hooks.get("pre_bash").and_then(Value::as_str).map(ToOwned::to_owned) {
        let dir = cwd_owned.clone();
        let sess = sess_str.clone();
        agent.pre_bash_hook = Some(std::sync::Arc::new(move |bash_cmd| {
            let Ok((code, msg)) = run_hook_cmd(
                &cmd,
                &dir,
                &[
                    ("FREEHAND_SESSION", sess.clone()),
                    ("FREEHAND_COMMAND", bash_cmd.to_string()),
                ],
            ) else {
                return None;
            };
            if code != 0 {
                Some(if msg.is_empty() { format!("exit {code}") } else { msg })
            } else {
                None
            }
        }));
    }
    if let Some(cmd) = hooks.get("post_bash").and_then(Value::as_str).map(ToOwned::to_owned) {
        let dir = cwd_owned.clone();
        let sess = sess_str.clone();
        agent.post_bash_hook = Some(std::sync::Arc::new(move |bash_cmd, rc, dur| {
            let _ = run_hook_cmd(
                &cmd,
                &dir,
                &[
                    ("FREEHAND_SESSION", sess.clone()),
                    ("FREEHAND_COMMAND", bash_cmd.to_string()),
                    ("FREEHAND_EXIT_CODE", rc.to_string()),
                    ("FREEHAND_DURATION_S", format!("{dur:.2}")),
                ],
            );
        }));
    }
    if let Some(cmd) = hooks.get("post_turn").and_then(Value::as_str).map(ToOwned::to_owned) {
        let dir = cwd_owned;
        let sess = sess_str;
        agent.post_turn_hook = Some(std::sync::Arc::new(move |status, summary| {
            let _ = run_hook_cmd(
                &cmd,
                &dir,
                &[
                    ("FREEHAND_SESSION", sess.clone()),
                    ("FREEHAND_STATUS", status.to_string()),
                    ("FREEHAND_SUMMARY", summary.chars().take(1000).collect()),
                ],
            );
        }));
    }
}
