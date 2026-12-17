//! The person's own lifecycle hooks: `on_session_start`, `pre_bash`, `post_bash`, `post_turn` under `hooks` in
//! `config.json`. A repository cannot add one.
//!
//! An event holds a command, an object `{"command": ..., "timeout_s": ...}`, or a list of them. Each hook receives the
//! event as JSON on stdin and the main fields as `FREEHAND_*` variables. `pre_bash` blocks the command when it exits
//! non-zero, times out or cannot run; the other hooks only observe.

use std::fs::File;
use std::io::{Read, Seek, Write};
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant};

use serde_json::{json, Map, Value};

use freehand_core::agent::Agent;
use freehand_core::win;

const CREATE_NO_WINDOW: u32 = 0x0800_0000;
const DEFAULT_TIMEOUT_S: f64 = 15.0;
const MAX_TIMEOUT_S: f64 = 120.0;

#[derive(Clone)]
struct Hook {
    command: String,
    timeout: Duration,
}

fn configured(settings: &Map<String, Value>, event: &str) -> Vec<Hook> {
    let Some(entry) = settings.get("hooks").and_then(|h| h.get(event)) else {
        return Vec::new();
    };
    let list = entry.as_array().cloned().unwrap_or_else(|| vec![entry.clone()]);
    list.iter()
        .filter_map(|item| {
            let command = item.as_str().or_else(|| item.get("command")?.as_str())?.trim().to_string();
            let secs = item.get("timeout_s").and_then(Value::as_f64).unwrap_or(DEFAULT_TIMEOUT_S);
            let timeout = Duration::from_secs_f64(secs.clamp(1.0, MAX_TIMEOUT_S));
            (!command.is_empty()).then_some(Hook { command, timeout })
        })
        .collect()
}

/// Runs one hook. Returns why it counts as a refusal, or None when it succeeded.
fn run_hook(hook: &Hook, cwd: &Path, event: &Value, env: &[(&str, String)]) -> Option<String> {
    let run = || -> std::io::Result<Option<String>> {
        // Files, not pipes: a full pipe would stall the hook, and a process it leaves behind would hold a pipe open.
        let mut stdin = tempfile::tempfile()?;
        writeln!(stdin, "{event}")?;
        stdin.rewind()?;
        let (mut out, mut err) = (tempfile::tempfile()?, tempfile::tempfile()?);

        let shell = win::resolve_shell();
        let mut cmd = Command::new(&shell.executable);
        let exe = shell.executable.file_name().unwrap_or_default().to_string_lossy().to_ascii_lowercase();
        if shell.is_bash {
            cmd.arg("-lc").arg(&hook.command);
        } else if exe == "cmd.exe" {
            cmd.arg("/C").raw_arg(&hook.command);
        } else {
            cmd.args(["-NoLogo", "-NoProfile", "-NonInteractive", "-Command", &hook.command]);
        }
        cmd.current_dir(cwd)
            .stdin(Stdio::from(stdin))
            .stdout(Stdio::from(out.try_clone()?))
            .stderr(Stdio::from(err.try_clone()?))
            .creation_flags(CREATE_NO_WINDOW)
            .envs(env.iter().map(|(k, v)| (*k, v.as_str())));
        let job = win::JobGuard::new()?;
        let mut child = cmd.spawn()?;
        let _ = job.assign(&child);
        let deadline = Instant::now() + hook.timeout;
        let status = loop {
            if let Some(st) = child.try_wait()? {
                break st;
            }
            if Instant::now() >= deadline {
                job.terminate(1);
                let _ = child.kill();
                let _ = child.wait();
                return Ok(Some(format!("hook timed out after {}s", hook.timeout.as_secs_f64())));
            }
            std::thread::sleep(Duration::from_millis(20));
        };
        job.release(); // what the hook started in the background keeps running
        if status.success() {
            return Ok(None);
        }
        let reason = read_start(&mut err)?;
        let reason = if reason.is_empty() { read_start(&mut out)? } else { reason };
        Ok(Some(if reason.is_empty() {
            format!("hook exited with status {}", status.code().unwrap_or(-1))
        } else {
            reason
        }))
    };
    run().unwrap_or_else(|e| Some(format!("hook could not run ({e})")))
}

fn read_start(file: &mut File) -> std::io::Result<String> {
    file.rewind()?;
    let mut raw = Vec::new();
    file.take(64 * 1024).read_to_end(&mut raw)?;
    Ok(String::from_utf8_lossy(&raw).trim().chars().take(1000).collect())
}

/// The hooks of one event, with what every one of them is told.
struct Event {
    name: &'static str,
    hooks: Vec<Hook>,
    session_dir: PathBuf,
    cwd: PathBuf,
}

impl Event {
    fn run(&self, fields: Value, env: &[(&str, String)]) -> Option<String> {
        let id = self.session_dir.file_name().unwrap_or_default().to_string_lossy();
        let mut body = json!({ "event": self.name, "session": id, "cwd": self.cwd.to_string_lossy() });
        for (k, v) in fields.as_object().into_iter().flatten() {
            body[k.as_str()] = v.clone();
        }
        let mut env = env.to_vec();
        env.push(("FREEHAND_SESSION", self.session_dir.to_string_lossy().into_owned()));
        let mut refusal = None;
        for hook in &self.hooks {
            refusal = refusal.or(run_hook(hook, &self.cwd, &body, &env));
            if refusal.is_some() && self.name == "pre_bash" {
                break;
            }
        }
        refusal
    }
}

/// Wires the person's hooks to `agent` and runs `on_session_start`. Every way to run a session calls this.
pub fn attach(agent: &mut Agent, settings: &Map<String, Value>, cwd: &Path) {
    let session_dir = agent.dir.clone();
    let event = |name: &'static str| {
        let hooks = configured(settings, name);
        (!hooks.is_empty()).then(|| Event { name, hooks, session_dir: session_dir.clone(), cwd: cwd.to_path_buf() })
    };
    if let Some(ev) = event("on_session_start") {
        ev.run(json!({}), &[]);
    }
    agent.pre_bash_hook = event("pre_bash").map(|ev| {
        Arc::new(move |command: &str| {
            ev.run(json!({ "command": command }), &[("FREEHAND_COMMAND", command.to_string())])
        }) as _
    });
    agent.post_bash_hook = event("post_bash").map(|ev| {
        Arc::new(move |command: &str, code: i32, secs: f64| {
            ev.run(
                json!({ "command": command, "exit_code": code, "duration_s": (secs * 1000.0).round() / 1000.0 }),
                &[
                    ("FREEHAND_COMMAND", command.to_string()),
                    ("FREEHAND_EXIT_CODE", code.to_string()),
                    ("FREEHAND_DURATION_S", format!("{secs:.2}")),
                ],
            );
        }) as _
    });
    agent.post_turn_hook = event("post_turn").map(|ev| {
        Arc::new(move |status: &str, summary: &str| {
            let short: String = summary.chars().take(1000).collect();
            ev.run(
                json!({ "status": status, "summary": short }),
                &[("FREEHAND_STATUS", status.to_string()), ("FREEHAND_SUMMARY", short.clone())],
            );
        }) as _
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hook(command: &str, secs: u64) -> Hook {
        Hook { command: command.into(), timeout: Duration::from_secs(secs) }
    }

    #[test]
    fn every_documented_form_is_read() {
        let s = json!({ "hooks": { "pre_bash": ["a", { "command": "b", "timeout_s": 500 }, 7], "post_turn": "c" } });
        let s = s.as_object().unwrap();
        let got = configured(s, "pre_bash");
        assert_eq!(got.iter().map(|h| h.command.as_str()).collect::<Vec<_>>(), ["a", "b"]);
        assert_eq!(got[1].timeout.as_secs(), 120);
        assert_eq!(configured(s, "post_turn").len(), 1);
        assert!(configured(s, "post_bash").is_empty());
    }

    #[test]
    fn a_hook_that_fails_hangs_or_cannot_start_refuses() {
        let dir = tempfile::tempdir().unwrap();
        let event = json!({ "command": "rm -rf x" });
        assert_eq!(run_hook(&hook("exit 0", 10), dir.path(), &event, &[]), None);
        assert_eq!(run_hook(&hook("echo no; exit 3", 10), dir.path(), &event, &[]).as_deref(), Some("no"));
        let t0 = Instant::now();
        let late = run_hook(&hook("ping -n 20 127.0.0.1", 1), dir.path(), &event, &[]);
        assert!(late.unwrap().contains("timed out") && t0.elapsed() < Duration::from_secs(10));
        assert!(run_hook(&hook("exit 0", 5), Path::new("Z:/no/such/folder"), &event, &[]).is_some());
    }
}
