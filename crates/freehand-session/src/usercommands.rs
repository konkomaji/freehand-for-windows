//! Slash commands (`/init`, `/review`, custom `.freehand/commands/*.md`, and `SKILL.md` skills).

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use regex::Regex;
use serde::{Deserialize, Serialize};

use crate::session;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UserCommand {
    pub name: String,
    pub description: String,
    pub kind: String,
    pub path: String,
}

pub const BUILTIN: &[(&str, &str, &str)] = &[
    (
        "init",
        "write an AGENTS.md for this repository",
        "Look through this repository and write an AGENTS.md at its root for coding agents that work here: how to set it up, build, lint and run the tests (the exact commands), how the code is laid out, and the conventions and rules that matter here. Keep it short and specific to this repository. If there is an AGENTS.md already, improve it rather than starting over.\n\n$ARGUMENTS",
    ),
    (
        "review",
        "review the uncommitted changes",
        "Review my uncommitted changes (`git diff` and `git diff --staged`, and new files) as a careful reviewer would: bugs, missed cases, and anything that does not do what it seems to mean, most important first, each with the file and line. Do not change any file.\n\n$ARGUMENTS",
    ),
];

fn valid_cmd_name(name: &str) -> bool {
    let re = Regex::new(r"^[a-z0-9][a-z0-9_-]{0,39}$").unwrap();
    re.is_match(name)
}

pub fn command_dirs(cwd: &Path, project: bool) -> Vec<PathBuf> {
    let mut dirs = vec![freehand_core::win::home_dir().join("commands")];
    if project {
        if let Some(root) = session::git_root(cwd) {
            if root != cwd {
                dirs.push(root.join(".freehand").join("commands"));
            }
        }
        dirs.push(cwd.join(".freehand").join("commands"));
    }
    dirs
}

fn without_front_matter(text: &str) -> String {
    let text = session::strip_bom(text);
    let lines: Vec<&str> = text.lines().collect();
    if lines.first().map(|l| l.trim()) == Some("---") {
        for (i, line) in lines.iter().enumerate().skip(1) {
            if line.trim() == "---" {
                return lines[i + 1..].join("\n");
            }
        }
    }
    text.to_string()
}

fn first_line(text: &str) -> String {
    for line in without_front_matter(text).lines() {
        let t = line.trim();
        if !t.is_empty() {
            return t.trim_start_matches('#').trim().to_string();
        }
    }
    String::new()
}

pub fn available(cwd: &Path, project: bool, taken: &[&str]) -> Vec<UserCommand> {
    let mut found: BTreeMap<String, UserCommand> = BTreeMap::new();
    for (name, desc, _) in BUILTIN {
        found.insert(
            (*name).to_string(),
            UserCommand {
                name: (*name).to_string(),
                description: (*desc).to_string(),
                kind: "builtin".into(),
                path: String::new(),
            },
        );
    }
    for skill in session::skills(cwd, project) {
        let low = skill.name.to_ascii_lowercase();
        if valid_cmd_name(&low) {
            let desc = if skill.description.is_empty() {
                "a skill".to_string()
            } else {
                skill.description.chars().take(200).collect()
            };
            found.insert(
                low.clone(),
                UserCommand {
                    name: low,
                    description: desc,
                    kind: "skill".into(),
                    path: skill.path,
                },
            );
        }
    }
    for root in command_dirs(cwd, project) {
        if !root.is_dir() {
            continue;
        }
        let Ok(rd) = fs::read_dir(&root) else { continue };
        let mut files: Vec<PathBuf> = rd
            .flatten()
            .map(|e| e.path())
            .filter(|p| p.extension().and_then(|e| e.to_str()) == Some("md"))
            .collect();
        files.sort();
        for f in files {
            let Some(stem) = f.file_stem().and_then(|s| s.to_str()) else { continue };
            let name = stem.to_ascii_lowercase();
            if !valid_cmd_name(&name) {
                continue;
            }
            let Ok(text) = fs::read_to_string(&f) else { continue };
            let fm = session::front_matter(&text);
            let about = fm
                .get("description")
                .cloned()
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| first_line(&text));
            let desc = about.split_whitespace().collect::<Vec<_>>().join(" ");
            found.insert(
                name.clone(),
                UserCommand {
                    name,
                    description: desc.chars().take(200).collect(),
                    kind: "file".into(),
                    path: f.to_string_lossy().into_owned(),
                },
            );
        }
    }
    for t in taken {
        found.remove(t.trim_start_matches('/'));
    }
    found.into_values().collect()
}

pub fn expand(cwd: &Path, text: &str, project: bool, taken: &[&str]) -> Option<String> {
    let trimmed = text.trim();
    let (head, rest) = trimmed.split_once(char::is_whitespace).unwrap_or((trimmed, ""));
    if !head.starts_with('/') {
        return None;
    }
    let name = head[1..].to_ascii_lowercase();
    let args = rest.trim();
    let cmd = available(cwd, project, taken)
        .into_iter()
        .find(|c| c.name == name)?;
    let body = match cmd.kind.as_str() {
        "builtin" => BUILTIN
            .iter()
            .find(|(n, _, _)| *n == name)
            .map(|(_, _, b)| (*b).to_string())?,
        "skill" => format!(
            "Use the `{name}` skill: read {} first and follow it.\n\n$ARGUMENTS",
            cmd.path
        ),
        _ => {
            let raw = fs::read_to_string(&cmd.path).ok()?;
            without_front_matter(&raw)
        }
    };
    let expanded = if body.contains("$ARGUMENTS") {
        body.replace("$ARGUMENTS", args)
    } else if !args.is_empty() {
        format!("{}\n\n{args}", body.trim_end())
    } else {
        body
    };
    Some(expanded.trim().to_string())
}
