//! Markdown, diff, grouped command, thinking, replay, and keyboard-shortcut renderers
//! matching upstream `ui.py` & `tui.py` layout fidelity.

use serde_json::Value;

use crate::meter;
use crate::style::{self, Palette};

#[derive(Debug, Clone)]
pub enum LogBlock {
    Banner {
        model: String,
        effort: String,
        provider: String,
        cwd: String,
        session_id: String,
    },
    User {
        text: String,
        images: usize,
    },
    Assistant {
        text: String,
    },
    Thinking {
        title: String,
        body: String,
    },
    CommandGroup {
        items: Vec<CommandEntry>,
    },
    Diff {
        title: String,
        patch: String,
    },
    ShellRun {
        /// Its output arrives while other blocks are added, so it is found by this and not by position.
        id: u64,
        command: String,
        shared: bool,
        lines: Vec<String>,
        exit_code: Option<i32>,
    },
    Note {
        text: String,
        warn: bool,
    },
    Error {
        text: String,
    },
}

#[derive(Debug, Clone)]
pub struct CommandEntry {
    pub command: String,
    pub description: String,
    pub output: String,
    pub exit_code: Option<i32>,
    pub done: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GroupKind {
    Reading,
    Searching,
    Listing,
    Running,
}

pub fn classify_command(cmd: &str) -> GroupKind {
    let first = cmd
        .trim_start()
        .split(|c: char| c.is_whitespace() || c == ';')
        .next()
        .unwrap_or("")
        .to_ascii_lowercase();
    let base = first.rsplit(['/', '\\']).next().unwrap_or(&first);
    match base {
        "cat" | "head" | "tail" | "sed" | "less" | "more" | "type" | "get-content" | "bat" => {
            GroupKind::Reading
        }
        "rg" | "grep" | "ag" | "fd" | "find" | "select-string" | "findstr" | "where" => {
            GroupKind::Searching
        }
        "ls" | "dir" | "tree" | "get-childitem" | "pwd" => GroupKind::Listing,
        _ => GroupKind::Running,
    }
}

pub fn past_tense(desc: &str) -> String {
    let d = desc.trim();
    if d.is_empty() {
        return "Ran command".into();
    }
    let Some((first, rest)) = d.split_once(' ').or(Some((d, ""))) else {
        return d.to_string();
    };
    let past = match first.to_ascii_lowercase().as_str() {
        "list" => "Listed",
        "read" => "Read",
        "check" => "Checked",
        "show" => "Showed",
        "search" => "Searched",
        "find" => "Found",
        "run" => "Ran",
        "test" => "Tested",
        "build" => "Built",
        "compile" => "Compiled",
        "install" => "Installed",
        "update" => "Updated",
        "create" => "Created",
        "write" => "Wrote",
        "edit" => "Edited",
        "delete" => "Deleted",
        "remove" => "Removed",
        "inspect" => "Inspected",
        "verify" => "Verified",
        "fetch" => "Fetched",
        "format" => "Formatted",
        "lint" => "Linted",
        "parse" => "Parsed",
        "compare" => "Compared",
        _ => return d.to_string(),
    };
    if rest.is_empty() {
        past.to_string()
    } else {
        format!("{past} {rest}")
    }
}

pub fn group_summary(items: &[CommandEntry]) -> String {
    if items.len() == 1 {
        let e = &items[0];
        let base = if !e.description.trim().is_empty() {
            &e.description
        } else {
            &e.command
        };
        return if e.done {
            past_tense(base)
        } else {
            base.to_string()
        };
    }
    let done = items.iter().all(|i| i.done);
    let mut kinds = items.iter().map(|i| classify_command(&i.command));
    let first = kinds.next().unwrap_or(GroupKind::Running);
    let uniform = kinds.all(|k| k == first);
    let verb = match (uniform, first, done) {
        (true, GroupKind::Reading, false) => "Reading",
        (true, GroupKind::Reading, true) => "Read",
        (true, GroupKind::Searching, false) => "Searching",
        (true, GroupKind::Searching, true) => "Searched",
        (true, GroupKind::Listing, false) => "Listing",
        (true, GroupKind::Listing, true) => "Listed",
        (_, _, false) => "Running",
        (_, _, true) => "Ran",
    };
    let noun = if items.len() == 1 { "command" } else { "commands" };
    let noun_specific = match (uniform, first) {
        (true, GroupKind::Reading) => "files",
        (true, GroupKind::Searching) => "searches",
        (true, GroupKind::Listing) => "locations",
        _ => noun,
    };
    format!("{verb} {} {noun_specific}", items.len())
}

/// Renders one `LogBlock` into terminal-width-wrapped ANSI lines, collecting any fenced code snippets.
pub fn render_block(
    block: &LogBlock,
    cols: usize,
    expanded: bool,
    thinking_mode: &str,
    pal: &Palette,
    code_snippets: &mut Vec<String>,
) -> Vec<String> {
    let inner_w = cols.saturating_sub(4).max(20);
    match block {
        LogBlock::Banner {
            model,
            effort,
            provider,
            cwd,
            session_id,
        } => {
            let lines = crate::brand::banner_lines(cols, model, effort, provider, cwd, session_id, pal);
            let mut v = Vec::with_capacity(lines.len() + 2);
            v.push(String::new());
            v.extend(lines);
            v.push(String::new());
            v
        }
        LogBlock::User { text, images } => {
            let mut out = Vec::new();
            let clean = style::clean_text(text);
            let mut lines = style::wrap_plain(&clean, inner_w.saturating_sub(2));
            if *images > 0 {
                let tag = if *images == 1 {
                    "[1 image attached]".to_string()
                } else {
                    format!("[{images} images attached]")
                };
                lines.push(tag);
            }
            out.push(String::new());
            for (idx, l) in lines.into_iter().enumerate() {
                let prefix = if idx == 0 { "› " } else { "  " };
                let used = style::str_width(prefix) + style::str_width(&l);
                let fill = cols.saturating_sub(2 + used);
                out.push(format!(
                    " {}{}{prefix}{}{}{}{} ",
                    style::bg(pal.user_bg),
                    style::fg(pal.accent),
                    style::fg(pal.text),
                    l,
                    " ".repeat(fill),
                    style::reset(),
                ));
            }
            out
        }
        LogBlock::Assistant { text } => {
            let clean = style::clean_text(text);
            let mut out = Vec::new();
            out.push(String::new());
            out.extend(render_markdown(&clean, inner_w, pal, code_snippets));
            out
        }
        LogBlock::Thinking { title, body } => {
            if thinking_mode == "off" {
                return Vec::new();
            }
            let mut out = Vec::new();
            let clean_title = style::clean_text(title);
            let head = if clean_title.is_empty() {
                "Thinking".to_string()
            } else {
                clean_title
            };
            out.push(format!(
                "  {}\x1b[3m· {}\x1b[0m{}",
                style::fg(pal.dim),
                style::clip(&head, inner_w),
                style::reset()
            ));
            if (expanded || thinking_mode == "full") && !body.trim().is_empty() {
                for l in style::wrap_plain(&style::clean_text(body), inner_w.saturating_sub(2)) {
                    out.push(format!(
                        "    {}\x1b[3m{l}\x1b[0m{}",
                        style::fg(pal.muted),
                        style::reset()
                    ));
                }
            }
            out
        }
        LogBlock::CommandGroup { items } => {
            let mut out = Vec::new();
            if items.is_empty() {
                return out;
            }
            let all_done = items.iter().all(|i| i.done);
            let any_fail = items.iter().any(|i| i.exit_code.is_some_and(|c| c != 0));
            let bullet_c = if !all_done {
                pal.accent
            } else if any_fail {
                pal.bad
            } else {
                pal.good
            };
            let glyph = if !all_done {
                "◐"
            } else if any_fail {
                "✗"
            } else {
                "✓"
            };
            let sum = group_summary(items);
            let fold_hint = if !expanded && items.len() > 1 {
                format!("  {}(Ctrl+O to expand){}", style::fg(pal.dim), style::reset())
            } else {
                String::new()
            };
            out.push(format!(
                "  {}{glyph}{} {}{}{}{fold_hint}",
                style::fg(bullet_c),
                style::reset(),
                style::fg(pal.muted),
                style::clip(&sum, inner_w.saturating_sub(18)),
                style::reset(),
            ));

            for entry in items {
                let failed = entry.exit_code.is_some_and(|c| c != 0);
                if expanded || items.len() == 1 || failed {
                    let st_glyph = if !entry.done {
                        "…"
                    } else if failed {
                        "!"
                    } else {
                        "$"
                    };
                    let cmd_clean = style::clean_text(&entry.command);
                    let one_line = cmd_clean.replace('\n', " ");
                    out.push(format!(
                        "    {}{st_glyph} {}{}",
                        style::fg(if failed { pal.bad } else { pal.dim }),
                        style::clip(&one_line, inner_w.saturating_sub(6)),
                        style::reset(),
                    ));
                }
                if expanded || failed {
                    let body = style::clean_text(&entry.output);
                    let tail_limit = if expanded { 24 } else { 6 };
                    let raw_lines: Vec<&str> = body.lines().collect();
                    let start = raw_lines.len().saturating_sub(tail_limit);
                    if start > 0 {
                        out.push(format!(
                            "      {}… ({} earlier lines){}",
                            style::fg(pal.dim),
                            start,
                            style::reset()
                        ));
                    }
                    for l in &raw_lines[start..] {
                        out.push(format!(
                            "      {}{}{}",
                            style::fg(if failed { pal.bad } else { pal.dim }),
                            style::clip(l, inner_w.saturating_sub(8)),
                            style::reset()
                        ));
                    }
                }
            }
            out
        }
        LogBlock::Diff { title, patch } => render_diff(title, patch, cols, pal),
        LogBlock::ShellRun {
            command,
            shared,
            lines,
            exit_code,
            ..
        } => {
            let mut out = Vec::new();
            let mode = if *shared { "! " } else { "!! " };
            out.push(format!(
                "  {}{mode}{}{}{}",
                style::fg(pal.warn),
                style::fg(pal.text),
                style::clip(command, inner_w.saturating_sub(6)),
                style::reset()
            ));
            let max_show = if expanded { 100 } else { 14 };
            let start = lines.len().saturating_sub(max_show);
            if start > 0 {
                out.push(format!(
                    "    {}… ({start} earlier lines){}",
                    style::fg(pal.dim),
                    style::reset()
                ));
            }
            for l in &lines[start..] {
                out.push(format!(
                    "    {}{}{}",
                    style::fg(pal.muted),
                    style::clip(&style::clean_text(l), inner_w.saturating_sub(4)),
                    style::reset()
                ));
            }
            if let Some(code) = exit_code {
                let c = if *code == 0 { pal.good } else { pal.bad };
                let what = if *code == freehand_winpty::inputs::STOPPED && !*shared {
                    "stopped".to_string()
                } else {
                    format!("exit {code}{}", if *shared { " · shared with model" } else { "" })
                };
                out.push(format!("    {}[{what}]{}", style::fg(c), style::reset()));
            }
            out
        }
        LogBlock::Note { text, warn } => {
            let c = if *warn { pal.warn } else { pal.dim };
            style::wrap_plain(&style::clean_text(text), inner_w)
                .into_iter()
                .map(|l| format!("  {}{l}{}", style::fg(c), style::reset()))
                .collect()
        }
        LogBlock::Error { text } => {
            let mut out = vec![String::new()];
            for l in style::wrap_plain(&style::clean_text(text), inner_w) {
                out.push(format!("  {}{l}{}", style::fg(pal.bad), style::reset()));
            }
            out
        }
    }
}

pub fn render_diff(title: &str, patch: &str, cols: usize, pal: &Palette) -> Vec<String> {
    let mut out = Vec::new();
    let w = cols.saturating_sub(4).max(20);
    out.push(String::new());
    out.push(format!(
        "  {}\x1b[1m{}\x1b[0m{}",
        style::fg(pal.accent),
        style::clip(title, w),
        style::reset()
    ));
    for line in patch.lines() {
        let clean = style::clean_text(line);
        let clipped = style::clip(&clean, w);
        let pad = " ".repeat(w.saturating_sub(style::str_width(&clipped)));
        if clean.starts_with("+++") || clean.starts_with("---") || clean.starts_with("diff ") {
            out.push(format!(
                "  {}\x1b[1m{clipped}\x1b[0m{}",
                style::fg(pal.text),
                style::reset()
            ));
        } else if clean.starts_with("@@") {
            out.push(format!("  {}{clipped}{}", style::fg(pal.accent_soft), style::reset()));
        } else if clean.starts_with('+') {
            out.push(format!(
                "  {}{}{clipped}{pad}{}",
                style::bg(pal.diff_add_bg),
                style::fg(pal.diff_add_fg),
                style::reset()
            ));
        } else if clean.starts_with('-') {
            out.push(format!(
                "  {}{}{clipped}{pad}{}",
                style::bg(pal.diff_del_bg),
                style::fg(pal.diff_del_fg),
                style::reset()
            ));
        } else {
            out.push(format!("  {}{clipped}{}", style::fg(pal.muted), style::reset()));
        }
    }
    out
}

/// Renders Markdown cleanly into terminal lines (fenced code blocks, headings, lists, blockquotes, tables, hr).
pub fn render_markdown(
    src: &str,
    width: usize,
    pal: &Palette,
    code_snippets: &mut Vec<String>,
) -> Vec<String> {
    let w = width.max(20);
    let mut out = Vec::new();
    let mut in_code = false;
    let mut code_lang = String::new();
    let mut code_buf = String::new();
    let mut table: Vec<&str> = Vec::new();

    for raw_line in src.lines() {
        let is_row = !in_code && raw_line.trim().starts_with('|');
        if is_row {
            table.push(raw_line.trim());
            continue;
        }
        if !table.is_empty() {
            out.extend(render_table(&std::mem::take(&mut table), w, pal));
        }
        let trimmed = raw_line.trim_start();
        if let Some(fence_rest) = trimmed.strip_prefix("```") {
            if !in_code {
                in_code = true;
                code_lang = fence_rest.trim().to_string();
                code_buf.clear();
                let hdr = if code_lang.is_empty() {
                    "code".to_string()
                } else {
                    code_lang.clone()
                };
                out.push(format!(
                    "  {}{hdr}{}",
                    style::fg(pal.dim),
                    style::reset()
                ));
            } else {
                in_code = false;
                if !code_buf.trim().is_empty() {
                    code_snippets.push(code_buf.trim_end().to_string());
                }
                code_lang.clear();
                code_buf.clear();
            }
            continue;
        }
        if in_code {
            code_buf.push_str(raw_line);
            code_buf.push('\n');
            let clean = style::clip(raw_line, w.saturating_sub(2));
            let pad = " ".repeat(w.saturating_sub(style::str_width(&clean) + 1));
            out.push(format!(
                "  {}{}{clean}{pad}{}",
                style::bg(pal.code_bg),
                style::fg(pal.text),
                style::reset()
            ));
            continue;
        }

        if trimmed == "---" || trimmed == "***" || trimmed == "___" {
            out.push(format!(
                "  {}{}{}",
                style::fg(pal.rule),
                "─".repeat(w.min(60)),
                style::reset()
            ));
            continue;
        }

        if let Some(h) = trimmed.strip_prefix("### ") {
            for l in style::wrap_plain(h, w) {
                out.push(format!(
                    "  {}\x1b[1m{l}\x1b[0m{}",
                    style::fg(pal.accent_soft),
                    style::reset()
                ));
            }
            continue;
        }
        if let Some(h) = trimmed.strip_prefix("## ").or_else(|| trimmed.strip_prefix("# ")) {
            if !out.is_empty() {
                out.push(String::new());
            }
            for l in style::wrap_plain(h, w) {
                out.push(format!(
                    "  {}\x1b[1m{l}\x1b[0m{}",
                    style::fg(pal.accent),
                    style::reset()
                ));
            }
            continue;
        }
        if let Some(q) = trimmed.strip_prefix("> ") {
            for l in style::wrap_plain(&render_inline_md(q, pal), w.saturating_sub(3)) {
                out.push(format!(
                    "  {}▎ {}{l}{}",
                    style::fg(pal.quote_bar),
                    style::fg(pal.muted),
                    style::reset()
                ));
            }
            continue;
        }

        if let Some(item) = trimmed.strip_prefix("- ").or_else(|| trimmed.strip_prefix("* ")) {
            let wrapped = style::wrap_plain(item, w.saturating_sub(4));
            for (idx, l) in wrapped.into_iter().enumerate() {
                let pfx = if idx == 0 { "• " } else { "  " };
                let styled = render_inline_md(&l, pal);
                out.push(format!(
                    "  {}{pfx}{}{styled}{}",
                    style::fg(pal.accent),
                    style::fg(pal.text),
                    style::reset()
                ));
            }
            continue;
        }
        if raw_line.trim().is_empty() {
            out.push(String::new());
            continue;
        }
        for l in style::wrap_plain(raw_line, w) {
            let styled = render_inline_md(&l, pal);
            out.push(format!("  {}{styled}{}", style::fg(pal.text), style::reset()));
        }
    }
    if in_code && !code_buf.trim().is_empty() {
        code_snippets.push(code_buf.trim_end().to_string());
    }
    if !table.is_empty() {
        out.extend(render_table(&table, w, pal));
    }
    out
}

/// The cells of a `| a | b |` row. `\|` is a bar inside a cell.
fn table_cells(row: &str) -> Vec<String> {
    let row = row.trim().trim_start_matches('|');
    let row = row.strip_suffix('|').filter(|r| !r.ends_with('\\')).unwrap_or(row);
    let hidden = row.replace("\\|", "\u{0}");
    hidden.split('|').map(|c| c.trim().replace('\u{0}', "|")).collect()
}

/// Draws a Markdown table with its columns lined up, wrapping cells when it is wider than `w`. Rows without the
/// `| --- |` line under the first are not a table and stay as they are.
fn render_table(rows: &[&str], w: usize, pal: &Palette) -> Vec<String> {
    const GAP: usize = 3;
    let ruled = rows.get(1).is_some_and(|r| r.contains('-') && r.chars().all(|c| "|-: ".contains(c)));
    let cells: Vec<Vec<String>> =
        rows.iter().enumerate().filter(|(i, _)| *i != 1).map(|(_, r)| table_cells(r)).collect();
    let cols = cells.iter().map(Vec::len).max().unwrap_or(0);
    // A column is at least 8 wide when wrapped; with no room for that, plain lines are easier to read.
    if !ruled || cols * (8 + GAP) > w + GAP {
        let line = |r: &&str| format!("  {}{}{}", style::fg(pal.text), style::clip(r, w), style::reset());
        return rows.iter().map(line).collect();
    }
    let shown_width = |cell: &str| style::str_width(&render_inline_md(cell, pal));
    let mut widths: Vec<usize> = (0..cols)
        .map(|c| cells.iter().filter_map(|r| r.get(c)).map(|cell| shown_width(cell)).max().unwrap_or(0).max(1))
        .collect();
    while widths.iter().sum::<usize>() + GAP * (cols - 1) > w {
        let widest = (0..cols).max_by_key(|c| widths[*c]).unwrap_or(0);
        widths[widest] -= 1;
    }
    let mut out = Vec::new();
    for (i, row) in cells.iter().enumerate() {
        let wrapped: Vec<Vec<String>> = (0..cols)
            .map(|c| match row.get(c) {
                Some(cell) if shown_width(cell) > widths[c] => style::wrap_plain(cell, widths[c]),
                cell => vec![cell.cloned().unwrap_or_default()],
            })
            .collect();
        for l in 0..wrapped.iter().map(Vec::len).max().unwrap_or(0) {
            let mut line = format!("  {}{}", style::fg(pal.text), if i == 0 { "\x1b[1m" } else { "" });
            for (c, parts) in wrapped.iter().enumerate() {
                let text = render_inline_md(parts.get(l).map_or("", String::as_str), pal);
                let pad = " ".repeat(widths[c].saturating_sub(style::str_width(&text)) + if c + 1 < cols { GAP } else { 0 });
                line.push_str(&format!("{text}{pad}"));
            }
            out.push(format!("{}{}", line.trim_end(), style::reset()));
        }
        if i == 0 {
            let rule = widths.iter().map(|n| "─".repeat(*n)).collect::<Vec<_>>().join(&" ".repeat(GAP));
            out.push(format!("  {}{rule}{}", style::fg(pal.rule), style::reset()));
        }
    }
    out
}

/// Applies inline bold (`**x**`), italic (`*x*`), and inline code (`` `x` ``) ANSI styling cleanly.
fn render_inline_md(s: &str, pal: &Palette) -> String {
    let mut out = String::with_capacity(s.len() + 16);
    let chars: Vec<char> = s.chars().collect();
    let mut i = 0usize;
    while i < chars.len() {
        if chars[i] == '`' {
            if let Some(end) = chars[i + 1..].iter().position(|&c| c == '`') {
                let inner: String = chars[i + 1..i + 1 + end].iter().collect();
                out.push_str(&style::fg(pal.accent));
                out.push_str(&inner);
                out.push_str(&style::fg(pal.text));
                i += end + 2;
                continue;
            }
        }
        if i + 1 < chars.len() && chars[i] == '*' && chars[i + 1] == '*' {
            if let Some(rel) = chars[i + 2..].windows(2).position(|w| w == ['*', '*']) {
                let inner: String = chars[i + 2..i + 2 + rel].iter().collect();
                out.push_str("\x1b[1m");
                out.push_str(&inner);
                out.push_str("\x1b[22m");
                i += rel + 4;
                continue;
            }
        }
        out.push(chars[i]);
        i += 1;
    }
    out
}

/// Reconstructs recent interactive `LogBlock` entries from `export::timeline(session_dir)` for `--resume` / `-c`.
pub fn replay_blocks(timeline: &[Value], max_entries: usize) -> Vec<LogBlock> {
    let start = timeline.len().saturating_sub(max_entries);
    let mut blocks: Vec<LogBlock> = Vec::new();
    for entry in &timeline[start..] {
        let kind = entry.get("kind").and_then(Value::as_str).unwrap_or("");
        match kind {
            "user" => {
                let txt = entry.get("text").and_then(Value::as_str).unwrap_or("").to_string();
                if entry.get("context_only").and_then(Value::as_bool) == Some(true) {
                    blocks.push(LogBlock::Note { text: txt, warn: false }); // a shared `!command`
                    continue;
                }
                let imgs = entry.get("images").and_then(Value::as_u64).unwrap_or(0) as usize;
                blocks.push(LogBlock::User { text: txt, images: imgs });
            }
            "assistant" => {
                let txt = entry.get("text").and_then(Value::as_str).unwrap_or("").to_string();
                if !txt.trim().is_empty() {
                    blocks.push(LogBlock::Assistant { text: txt });
                }
            }
            "bash" => {
                let cmd = entry
                    .get("args")
                    .and_then(|a| a.get("command"))
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                let desc = entry
                    .get("args")
                    .and_then(|a| a.get("description"))
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                let exit = entry
                    .get("result")
                    .and_then(|r| r.get("exit_code"))
                    .and_then(Value::as_i64)
                    .map(|c| c as i32);
                let out_txt = entry
                    .get("result")
                    .map(|r| freehand_session::export::bash_output_text(r, 8000))
                    .unwrap_or_default();
                let ce = CommandEntry {
                    command: cmd,
                    description: desc,
                    output: out_txt,
                    exit_code: exit,
                    done: true,
                };
                if let Some(LogBlock::CommandGroup { items }) = blocks.last_mut() {
                    items.push(ce);
                } else {
                    blocks.push(LogBlock::CommandGroup { items: vec![ce] });
                }
            }
            "compaction" => {
                let before = entry.get("tokens_before").and_then(Value::as_u64).unwrap_or(0);
                let after = entry.get("estimated_after").and_then(Value::as_u64).unwrap_or(0);
                blocks.push(LogBlock::Note {
                    text: format!(
                        "Compacted context ({} -> {} tok)",
                        meter::format_tokens(before),
                        meter::format_tokens(after)
                    ),
                    warn: false,
                });
            }
            _ => {}
        }
    }
    blocks
}

pub fn shortcuts_card() -> &'static str {
    "Keyboard shortcuts:\n\
     \n\
     Composer:\n\
       Enter           Send message (accepts / or @ completion when menu open)\n\
       Shift+Enter / Alt+Enter / Ctrl+J / \\ then Enter   Insert newline\n\
       Up / Down       Move cursor or browse history; on an empty draft, Up takes a queued message back\n\
       Ctrl+R          Reverse-search input history\n\
       Ctrl+V          Paste image or text from Windows clipboard\n\
       Ctrl+G          Edit draft in $VISUAL / $EDITOR / notepad.exe\n\
       Alt+P           Quick switch model\n\
       !cmd / !!cmd    Run shell command (!! stays local, ! shares with model); Esc stops it\n\
     \n\
     Transcript & Navigation:\n\
       PageUp / Down   Scroll conversation history (mouse wheel when /mouse on)\n\
       Ctrl+F          Search conversation log (Enter older, Down newer)\n\
       Ctrl+O          Expand / collapse command groups and thinking blocks\n\
       Esc             Close the completion menu, or stop the model or a running !cmd\n\
       Esc Esc         Clear the draft; when it is empty, rewind conversation & files\n\
       Ctrl+C          Stop, else clear the draft, else quit on a second press\n\
       Ctrl+D          Quit Freehand (preserves scrollback on exit)"
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn groups_commands_and_extracts_fenced_code() {
        assert_eq!(past_tense("List workspace files"), "Listed workspace files");
        let cmds = vec![
            CommandEntry {
                command: "cat Cargo.toml".into(),
                description: "Read Cargo".into(),
                output: String::new(),
                exit_code: Some(0),
                done: true,
            },
            CommandEntry {
                command: "head src/main.rs".into(),
                description: "Read main".into(),
                output: String::new(),
                exit_code: Some(0),
                done: true,
            },
        ];
        assert_eq!(group_summary(&cmds), "Read 2 files");

        let mut snippets = Vec::new();
        let lines = render_markdown(
            "## Title\nHere is `x`:\n```rust\nfn hi() {}\n```\n",
            80,
            &style::DARK,
            &mut snippets,
        );
        assert!(lines.iter().any(|l| l.contains("Title")));
        assert_eq!(snippets, vec!["fn hi() {}"]);
    }

    #[test]
    fn tables_line_up_and_wrap() {
        let draw = |src: &str, w: usize| -> Vec<String> {
            let lines = render_markdown(src, w, &style::DARK, &mut Vec::new());
            lines.iter().map(|l| style::clean_text(l).trim_end().to_string()).collect()
        };
        let src = "| Name | What |\n|:--|---|\n| `a` | one \\| two |\n| 漢字 | **x** |\nafter";
        assert_eq!(
            draw(src, 60),
            ["  Name   What", "  ────   ─────────", "  a      one | two", "  漢字   x", "  after"]
        );
        let wide = format!("| k | v |\n|---|---|\n| id | {} |", "word ".repeat(20));
        let lines = draw(&wide, 40);
        assert!(lines.len() > 4 && lines.iter().all(|l| style::str_width(l) <= 42), "{lines:?}");
        // Half a table while a reply streams in, and a plain line that starts with a bar.
        assert_eq!(draw("| Name | What |", 40), ["  | Name | What |"]);
    }
}
