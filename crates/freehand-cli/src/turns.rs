//! Where the person's messages stand in the transcript: what rewind cuts, and whether the context block was sent.

use std::path::Path;

use serde_json::{json, Value};

use freehand_core::{auth, providers, win};

/// How a shared `!command` reads in the transcript. It is a user item, but not a message that started a turn.
const SHELL_NOTE: &str = "I ran this command in ";

pub fn shell_note(cwd: &Path, command: &str, output: &str, code: i32) -> String {
    format!("{SHELL_NOTE}{}.\n$ {command}\n{output}\n[exit {code}]", cwd.display())
}

/// What the person wrote in a user item, without the context block; None for tool results, notes and other roles.
pub fn message_text(item: &Value) -> Option<String> {
    let has_image_or_text = |c: &Value| {
        c.is_string()
            || c.as_array().is_some_and(|parts| parts.iter().any(|p| p.get("type").and_then(Value::as_str) != Some("tool_result")))
    };
    if item.get("role").and_then(Value::as_str) != Some("user") || !item.get("content").is_some_and(has_image_or_text) {
        return None;
    }
    let text = providers::user_item_text(item);
    if text.starts_with("[harness]") || (text.starts_with(SHELL_NOTE) && text.contains("\n$ ")) {
        return None;
    }
    Some(match text.strip_prefix("<context>").and_then(|t| t.split_once("</context>\n\n")) {
        Some((_, message)) => message.to_string(),
        None => text,
    })
}

/// The first line of a message, as snapshots are labelled.
pub fn label(text: &str) -> String {
    text.trim().lines().next().unwrap_or("turn").to_string()
}

/// True until a message has been sent: shared `!` output and harness notes do not carry the context block.
pub fn needs_context(items: &[Value]) -> bool {
    items.iter().all(|item| match item.get("role").and_then(Value::as_str) {
        Some("user") => message_text(item).is_none() && !providers::user_item_text(item).is_empty(),
        role => role == Some("developer"),
    })
}

/// Where the transcript is cut to go back to before a message: at `at`, where it stood when the message was sent, if
/// the message is still there, else at the message labelled `name` that has `later` others of that label after it.
/// None when the message is no longer in the transcript.
pub fn cut_point(items: &[Value], at: Option<usize>, name: &str, later: usize) -> Option<usize> {
    let found: Vec<usize> = items
        .iter()
        .enumerate()
        .filter(|(_, item)| message_text(item).is_some_and(|t| label(&t) == name))
        .map(|(i, _)| i)
        .collect();
    if let Some(at) = at {
        // Up to two notes may have been sent with it.
        if found.iter().any(|i| (at..=at + 2).contains(i)) {
            return Some(at);
        }
    }
    found.len().checked_sub(later + 1).map(|i| found[i])
}

fn records_path(session: &Path) -> std::path::PathBuf {
    session.join("messages.json")
}

/// `messages.json`, as upstream keeps it: for each message, where the transcript stood and the files' checkpoint.
pub fn records(session: &Path) -> Vec<Value> {
    std::fs::read_to_string(records_path(session))
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default()
}

pub fn record(session: &Path, items: usize, commit: Option<&str>, text: &str) {
    let mut list = records(session);
    let text: String = text.chars().take(4000).collect();
    list.push(json!({ "items": items, "commit": commit, "text": text, "time": auth::now_epoch() }));
    let _ = win::atomic_write_json(&records_path(session), &Value::Array(list));
}

/// The transcript position recorded with a checkpoint.
pub fn recorded_at(session: &Path, commit: &str) -> Option<usize> {
    let list = records(session);
    let record = list.iter().find(|r| r["commit"].as_str() == Some(commit))?;
    record["items"].as_u64().map(|n| n as usize)
}

/// Drops the record of a checkpoint and those after it.
pub fn forget_from(session: &Path, commit: &str) {
    let mut list = records(session);
    if let Some(i) = list.iter().position(|r| r["commit"].as_str() == Some(commit)) {
        list.truncate(i);
        let _ = win::atomic_write_json(&records_path(session), &Value::Array(list));
    }
}

/// Splits the end of a command's result off its output: `[exit 1, 0.3s]` or `[killed after 120s timeout]`.
pub fn tool_result(result: &str) -> (Option<i32>, &str) {
    let (body, last) = result.rsplit_once('\n').unwrap_or(("", result));
    if let Some(code) = last.strip_prefix("[exit ").and_then(|t| t.split([',', ']']).next()).and_then(|c| c.parse().ok()) {
        return (Some(code), body);
    }
    if last.starts_with("[killed after ") {
        return (Some(124), result);
    }
    (result.starts_with("bash: ").then_some(1), result)
}

/// The sections of a Git patch for one file or folder, given relative to the folder the patch is for.
pub fn patch_for(patch: &str, path: &str) -> String {
    let want = path.replace('\\', "/");
    let want = want.trim_start_matches("./").trim_matches('/').to_lowercase();
    let mut out = String::new();
    let mut keep = false;
    for line in patch.split_inclusive('\n') {
        if let Some(names) = line.strip_prefix("diff --git ") {
            let names = names.trim_end().replace('"', "").to_lowercase();
            keep = names.ends_with(&format!(" b/{want}")) || names.contains(&format!(" b/{want}/"));
        }
        if keep {
            out.push_str(line);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use freehand_core::providers::{assistant_said_item, note_item, tool_result_item, user_item, ProviderKind};

    const KINDS: [ProviderKind; 3] = [ProviderKind::Responses, ProviderKind::Anthropic, ProviderKind::Chat];

    #[test]
    fn only_the_persons_messages_are_cut_at() {
        for kind in KINDS {
            let user = |t: &str| user_item(kind, t, &[]);
            let items = vec![
                user(&shell_note(Path::new("D:\\p"), "dir", "again", 0)),
                user("<context>\nrules\n</context>\n\nfirst\nmore"),
                tool_result_item(kind, "c1", "again\n[exit 0, 0.1s]"),
                note_item(kind, "[harness] turn 1 | context"),
                assistant_said_item(kind, "done"),
                user("again"),
                tool_result_item(kind, "c2", "ok"),
                user(&shell_note(Path::new("D:\\p"), "echo", "x", 0)),
                note_item(kind, "[harness] the user interrupted your previous turn."),
                user("again"),
            ];
            assert_eq!(cut_point(&items, None, "first", 0), Some(1), "{kind:?}");
            assert_eq!(cut_point(&items, None, "again", 1), Some(5));
            assert_eq!(cut_point(&items, None, "again", 0), Some(9));
            // The note sent with the message goes with it.
            assert_eq!(cut_point(&items, Some(8), "again", 0), Some(8));
            // A position that an edit has made wrong is not used.
            assert_eq!(cut_point(&items, Some(2), "again", 0), Some(9));
            assert_eq!(cut_point(&items, None, "gone", 0), None);
            assert_eq!(cut_point(&items, None, "again", 2), None);
            assert_eq!(message_text(&items[1]).as_deref(), Some("first\nmore"));
        }
    }

    #[test]
    fn the_context_block_waits_for_the_first_message() {
        for kind in KINDS {
            let mut items = Vec::new();
            assert!(needs_context(&items));
            items.push(user_item(kind, &shell_note(Path::new("D:\\p"), "dir", "", 0), &[]));
            items.push(note_item(kind, "[harness] the person switched the model"));
            assert!(needs_context(&items), "{kind:?}");
            items.push(user_item(kind, "<conversation-summary>", &[]));
            assert!(!needs_context(&items));
        }
        assert!(!needs_context(&[assistant_said_item(ProviderKind::Chat, "hi")]));
        assert!(!needs_context(&[tool_result_item(ProviderKind::Anthropic, "c", "x")]));
    }

    #[test]
    fn records_point_at_the_transcript_and_are_forgotten_by_rewind() {
        let dir = tempfile::tempdir().unwrap();
        record(dir.path(), 0, Some("aaa"), "one");
        record(dir.path(), 4, None, "two");
        record(dir.path(), 9, Some("ccc"), "three");
        assert_eq!(recorded_at(dir.path(), "ccc"), Some(9));
        forget_from(dir.path(), "ccc");
        assert_eq!(records(dir.path()).len(), 2);
        assert_eq!(recorded_at(dir.path(), "ccc"), None);
    }

    #[test]
    fn a_commands_exit_code_and_output_are_read_from_its_result() {
        assert_eq!(tool_result("a\nb\n[exit 3, 0.2s]"), (Some(3), "a\nb"));
        assert_eq!(tool_result("[exit 0, 0.0s]"), (Some(0), ""));
        assert_eq!(tool_result("x\n[killed after 5s timeout]").0, Some(124));
        assert_eq!(tool_result("bash: blocked by hook: no").0, Some(1));
        assert_eq!(tool_result("[interrupted]"), (None, "[interrupted]"));
    }

    #[test]
    fn a_patch_is_narrowed_to_a_file_or_folder() {
        let patch = "diff --git a/src/a.rs b/src/a.rs\n+++ b/src/a.rs\n+one\ndiff --git a/src/ab.rs b/src/ab.rs\n+two\n\
                     diff --git a/doc/x y.md b/doc/x y.md\n+three\n";
        assert!(patch_for(patch, "src\\a.rs").contains("+one") && !patch_for(patch, "src/a.rs").contains("+two"));
        assert!(patch_for(patch, ".\\SRC\\").contains("+two") && !patch_for(patch, "src").contains("+three"));
        assert!(patch_for(patch, "doc/x y.md").ends_with("+three\n"));
        assert_eq!(patch_for(patch, "a.rs"), "");
    }
}
