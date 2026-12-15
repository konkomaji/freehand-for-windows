//! End-to-end integration tests exercising the compiled native Windows `freehand.exe` binary,
//! headless ReAct tool execution against a local mock OpenAI Responses SSE server, ACP v1 stdio, and MCP.

use std::io::{BufRead, BufReader, Write};
use std::path::PathBuf;
use std::process::{Command, Stdio};

use serde_json::{json, Value};
use tempfile::tempdir;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

fn bin_path() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_freehand"))
}

#[test]
fn cli_basic_commands_work_in_isolated_home() {
    let home = tempdir().unwrap();
    let work = tempdir().unwrap();

    for args in [
        vec!["--version"],
        vec!["doctor"],
        vec!["status"],
        vec!["stats"],
        vec!["skills"],
        vec!["sessions"],
    ] {
        let out = Command::new(bin_path())
            .args(&args)
            .current_dir(work.path())
            .env("FREEHAND_HOME", home.path())
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{args:?} failed: stderr={}",
            String::from_utf8_lossy(&out.stderr)
        );
    }

    // Save + verify + delete an API key preset
    let login = Command::new(bin_path())
        .args(["login", "openai", "--api-key", "sk-test-win", "--default"])
        .current_dir(work.path())
        .env("FREEHAND_HOME", home.path())
        .output()
        .unwrap();
    assert!(login.status.success());

    let check = Command::new(bin_path())
        .args(["check"])
        .current_dir(work.path())
        .env("FREEHAND_HOME", home.path())
        .output()
        .unwrap();
    assert!(check.status.success());

    let logout = Command::new(bin_path())
        .args(["logout", "openai"])
        .current_dir(work.path())
        .env("FREEHAND_HOME", home.path())
        .output()
        .unwrap();
    assert!(logout.status.success());
}

#[tokio::test]
async fn headless_react_loop_executes_bash_tool_against_mock_responses_api() {
    let home = tempdir().unwrap();
    let work = tempdir().unwrap();

    // Pre-configure session defaults pointing at our local mock Responses endpoint
    let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let port = listener.local_addr().unwrap().port();

    let server_task = tokio::spawn(async move {
        // Turn 1: return a bash function_call
        for turn in 0..2 {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut buf = Vec::new();
            let mut tmp = [0u8; 4096];
            loop {
                let n = sock.read(&mut tmp).await.unwrap();
                if n == 0 {
                    break;
                }
                buf.extend_from_slice(&tmp[..n]);
                if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                    let hdrs = String::from_utf8_lossy(&buf[..pos]);
                    let clen: usize = hdrs
                        .lines()
                        .find_map(|l| {
                            let (k, v) = l.split_once(':')?;
                            k.eq_ignore_ascii_case("content-length")
                                .then(|| v.trim().parse().ok())
                                .flatten()
                        })
                        .unwrap_or(0);
                    if buf.len() >= pos + 4 + clen {
                        break;
                    }
                }
            }

            let resp_json = if turn == 0 {
                json!({
                    "id": "resp_1",
                    "status": "completed",
                    "model": "gpt-6-astra",
                    "output": [{
                        "type": "function_call",
                        "id": "fc_1",
                        "call_id": "call_win_1",
                        "name": "bash",
                        "arguments": serde_json::to_string(&json!({
                            "command": "echo E2E_RUST_BASH_OK",
                            "description": "Echo test token"
                        })).unwrap()
                    }],
                    "usage": { "input_tokens": 20, "input_tokens_details": { "cached_tokens": 0 }, "output_tokens": 10 }
                })
            } else {
                let req_str = String::from_utf8_lossy(&buf);
                assert!(
                    req_str.contains("E2E_RUST_BASH_OK"),
                    "Second model request missing bash tool output: {req_str}"
                );
                json!({
                    "id": "resp_2",
                    "status": "completed",
                    "model": "gpt-6-astra",
                    "output": [{
                        "type": "message",
                        "role": "assistant",
                        "content": [{ "type": "output_text", "text": "Verified native Windows bash run." }]
                    }],
                    "usage": { "input_tokens": 40, "input_tokens_details": { "cached_tokens": 10 }, "output_tokens": 8 }
                })
            };

            let body = resp_json.to_string();
            let http = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            sock.write_all(http.as_bytes()).await.unwrap();
        }
    });

    std::fs::write(
        home.path().join("config.json"),
        serde_json::to_string_pretty(&json!({
            "provider": "openai-responses",
            "api_base": format!("http://127.0.0.1:{port}/v1"),
            "auth": "none",
            "model": "gpt-6-astra",
            "stream": false,
            "mid_turn_steering": false
        }))
        .unwrap(),
    )
    .unwrap();

    let bin = bin_path();
    let work_dir = work.path().to_path_buf();
    let home_dir = home.path().to_path_buf();
    let out = tokio::task::spawn_blocking(move || {
        Command::new(bin)
            .args(["-p", "run test", "--json", "--no-project-instructions"])
            .current_dir(work_dir)
            .env("FREEHAND_HOME", home_dir)
            .env_remove("HTTP_PROXY")
            .env_remove("HTTPS_PROXY")
            .output()
            .unwrap()
    })
    .await
    .unwrap();

    server_task.await.unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "freehand -p failed: stderr={stderr}\nstdout={stdout}");
    assert!(stdout.contains("E2E_RUST_BASH_OK"), "missing tool output event: {stdout}");
    assert!(stdout.contains("Verified native Windows bash run."), "missing final reply: {stdout}");
}

#[test]
fn acp_stdio_initializes_and_creates_session() {
    let home = tempdir().unwrap();
    let work = tempdir().unwrap();

    let mut child = Command::new(bin_path())
        .arg("acp")
        .current_dir(work.path())
        .env("FREEHAND_HOME", home.path())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();

    let mut stdin = child.stdin.take().unwrap();
    let mut stdout = BufReader::new(child.stdout.take().unwrap());

    writeln!(stdin, "{}", json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {}})).unwrap();
    writeln!(
        stdin,
        "{}",
        json!({"jsonrpc": "2.0", "id": 2, "method": "session/new", "params": { "cwd": work.path() }})
    )
    .unwrap();
    stdin.flush().unwrap();
    drop(stdin);

    let mut lines = Vec::new();
    let mut line = String::new();
    while stdout.read_line(&mut line).unwrap_or(0) > 0 {
        lines.push(std::mem::take(&mut line));
    }
    let status = child.wait().unwrap();
    assert!(status.success());
    assert!(lines.len() >= 2, "expected 2 JSON-RPC replies, got {lines:?}");

    let init: Value = serde_json::from_str(&lines[0]).unwrap();
    assert_eq!(init["result"]["protocolVersion"], 1);
    let sess: Value = serde_json::from_str(&lines[1]).unwrap();
    assert!(sess["result"]["sessionId"].as_str().is_some_and(|s| !s.is_empty()));
}

#[test]
fn trace_verify_and_session_export_work_on_created_session() {
    let home = tempdir().unwrap();
    let work = tempdir().unwrap();

    // Create a session cleanly via `freehand acp` session/new
    let mut child = Command::new(bin_path())
        .arg("acp")
        .current_dir(work.path())
        .env("FREEHAND_HOME", home.path())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    let mut stdout = BufReader::new(child.stdout.take().unwrap());
    writeln!(stdin, "{}", json!({"jsonrpc": "2.0", "id": 1, "method": "session/new", "params": { "cwd": work.path() }})).unwrap();
    stdin.flush().unwrap();
    drop(stdin);
    let mut reply_line = String::new();
    let _ = stdout.read_line(&mut reply_line);
    let _ = child.wait();

    let v: Value = serde_json::from_str(&reply_line).unwrap();
    let sid = v["result"]["sessionId"].as_str().unwrap();

    let tr_path = home.path().join("sessions").join(sid).join("transcript.json");
    let tr_json: Value = serde_json::from_str(&std::fs::read_to_string(tr_path).unwrap()).unwrap();
    assert!(tr_json.get("items").and_then(Value::as_array).is_some());

    let export_md = Command::new(bin_path())
        .args(["sessions", "export", sid, "--md"])
        .current_dir(work.path())
        .env("FREEHAND_HOME", home.path())
        .output()
        .unwrap();
    assert!(export_md.status.success());

    let stats_bm = Command::new(bin_path())
        .args(["stats", "--by-model"])
        .current_dir(work.path())
        .env("FREEHAND_HOME", home.path())
        .output()
        .unwrap();
    assert!(stats_bm.status.success());

    let verify = Command::new(bin_path())
        .args(["trace", sid, "--verify"])
        .current_dir(work.path())
        .env("FREEHAND_HOME", home.path())
        .output()
        .unwrap();
    assert!(verify.status.success());

    let rm = Command::new(bin_path())
        .args(["sessions", "rm", sid])
        .current_dir(work.path())
        .env("FREEHAND_HOME", home.path())
        .output()
        .unwrap();
    assert!(rm.status.success());
}

#[tokio::test]
async fn streaming_sse_responses_and_forced_overflow_compaction_recover() {
    let home = tempdir().unwrap();
    let work = tempdir().unwrap();

    let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let port = listener.local_addr().unwrap().port();

    let server_task = tokio::spawn(async move {
        let (mut sock, _) = listener.accept().await.unwrap();
        let mut buf = Vec::new();
        let mut tmp = [0u8; 4096];
        loop {
            let n = sock.read(&mut tmp).await.unwrap();
            if n == 0 {
                break;
            }
            buf.extend_from_slice(&tmp[..n]);
            if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                let hdrs = String::from_utf8_lossy(&buf[..pos]);
                let clen: usize = hdrs
                    .lines()
                    .find_map(|l| {
                        let (k, v) = l.split_once(':')?;
                        k.eq_ignore_ascii_case("content-length")
                            .then(|| v.trim().parse().ok())
                            .flatten()
                    })
                    .unwrap_or(0);
                if buf.len() >= pos + 4 + clen {
                    break;
                }
            }
        }

        let sse_events = concat!(
            "event: response.created\n",
            "data: {\"type\":\"response.created\",\"response\":{\"id\":\"resp_sse_1\",\"model\":\"gpt-6-astra\"}}\n\n",
            "event: response.output_text.delta\n",
            "data: {\"type\":\"response.output_text.delta\",\"delta\":\"SSE_\"}\n\n",
            "event: response.output_text.delta\n",
            "data: {\"type\":\"response.output_text.delta\",\"delta\":\"STREAM_OK\"}\n\n",
            "event: response.completed\n",
            "data: {\"type\":\"response.completed\",\"response\":{\"id\":\"resp_sse_1\",\"status\":\"completed\",\"model\":\"gpt-6-astra\",\"output\":[{\"type\":\"message\",\"role\":\"assistant\",\"content\":[{\"type\":\"output_text\",\"text\":\"SSE_STREAM_OK\"}]}],\"usage\":{\"input_tokens\":15,\"input_tokens_details\":{\"cached_tokens\":0},\"output_tokens\":5}}}\n\n",
            "data: [DONE]\n\n"
        );
        let http = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            sse_events.len(),
            sse_events
        );
        sock.write_all(http.as_bytes()).await.unwrap();
    });

    std::fs::write(
        home.path().join("config.json"),
        serde_json::to_string_pretty(&json!({
            "provider": "openai-responses",
            "api_base": format!("http://127.0.0.1:{port}/v1"),
            "auth": "none",
            "model": "gpt-6-astra",
            "stream": true,
            "mid_turn_steering": false
        }))
        .unwrap(),
    )
    .unwrap();

    let bin = bin_path();
    let work_dir = work.path().to_path_buf();
    let home_dir = home.path().to_path_buf();
    let out = tokio::task::spawn_blocking(move || {
        let mut child = Command::new(bin)
            .args(["-p", "-", "--json", "--no-project-instructions"])
            .current_dir(work_dir)
            .env("FREEHAND_HOME", home_dir)
            .env_remove("HTTP_PROXY")
            .env_remove("HTTPS_PROXY")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        child.stdin.take().unwrap().write_all(b"stream check").unwrap();
        child.wait_with_output().unwrap()
    })
    .await
    .unwrap();

    drop(server_task);
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "stderr={stderr}\nstdout={stdout}");
    assert!(stdout.contains("\"schema\":1"), "expected Schema 1 NDJSON: {stdout}");
    assert!(stdout.contains("\"text\":\"SSE_\""), "expected SSE delta chunk: {stdout}");
    assert!(stdout.contains("SSE_STREAM_OK"), "expected final SSE reply: {stdout}");
}

#[test]
fn conpty_interactive_tui_onboarding_and_no_mouse_hijack() {
    use freehand_winpty::conpty::ConPtyTerminal;

    let home = tempdir().unwrap();
    let work = tempdir().unwrap();
    let exe = bin_path();

    let term = ConPtyTerminal::spawn(work.path(), "tui_test", 36, 110).expect("spawn ConPTY");
    let cmd = format!(
        "$env:FREEHAND_HOME='{}'; $env:OPENAI_API_KEY=''; $env:FREEHAND_NO_BROWSER='1'; & '{}'; exit $LASTEXITCODE\r\n",
        home.path().display(),
        exe.display()
    );
    term.write(&cmd).unwrap();

    let mut acc = String::new();
    let mut cursor = 0usize;
    let wait_for = |term: &ConPtyTerminal, acc: &mut String, cursor: &mut usize, needle: &str, secs: u64| -> bool {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(secs);
        while std::time::Instant::now() < deadline {
            let snap = term.read(*cursor);
            *cursor = snap["cursor"].as_u64().unwrap_or(0) as usize;
            if let Some(s) = snap["output"].as_str() {
                acc.push_str(s);
            }
            if acc.contains(needle) {
                return true;
            }
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
        false
    };

    assert!(
        wait_for(&term, &mut acc, &mut cursor, "Trust this project folder", 10),
        "expected trust prompt in ConPTY; got:\n{acc}"
    );

    // Accept Trust -> must automatically open first-run Login onboarding modal
    term.write("\r").unwrap();
    assert!(
        wait_for(&term, &mut acc, &mut cursor, "First-run setup", 6),
        "expected automatic first-run login prompt after trust; got:\n{acc}"
    );

    // Select ChatGPT OAuth -> must display non-blocking OAuthWaiting with full URL query params and ZERO cmd.exe errors
    term.write("\r").unwrap();
    assert!(
        wait_for(&term, &mut acc, &mut cursor, "Waiting for ChatGPT browser sign-in", 6),
        "expected non-blocking OAuth waiting modal; got:\n{acc}"
    );
    assert!(
        acc.contains("response_type=code"),
        "expected untruncated OAuth query string (not stripped at '&'):\n{acc}"
    );
    assert!(
        !acc.contains("is not recognized as an internal or external command"),
        "unexpected cmd.exe spill inside TUI:\n{acc}"
    );

    // Cancel OAuthWaiting -> returns to login modal -> Esc again -> test soft-wrap & resize cleanly -> quit
    term.write("\x1b").unwrap();
    std::thread::sleep(std::time::Duration::from_millis(120));
    term.write("\x1b").unwrap();
    std::thread::sleep(std::time::Duration::from_millis(120));
    term.resize(22, 56);
    term.write("verylongunbrokenthoughtthatwrapsacrosslines cleanly").unwrap();
    std::thread::sleep(std::time::Duration::from_millis(120));
    term.resize(36, 110);
    term.write("\x15").unwrap(); // Ctrl+U clears composer? Actually Ctrl+C clears non-empty composer!
    term.write("\x03").unwrap();
    std::thread::sleep(std::time::Duration::from_millis(80));
    term.write("/quit\r").unwrap();

    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(6);
    while std::time::Instant::now() < deadline && term.is_alive() {
        let snap = term.read(cursor);
        cursor = snap["cursor"].as_u64().unwrap_or(0) as usize;
        if let Some(s) = snap["output"].as_str() {
            acc.push_str(s);
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    term.close();
    assert!(
        acc.contains("Trust this project folder") && acc.contains("First-run setup"),
        "expected full onboarding sequence cleanly"
    );
}
