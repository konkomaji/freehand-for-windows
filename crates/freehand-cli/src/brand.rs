//! Sunset-spectrum script `f` banner matching upstream `brand.py`, with automatic pure-ASCII alignment
//! fallback when running directly in legacy Windows `conhost.exe` (e.g., double-clicking `freehand.exe`).

use freehand_core::agent::VERSION;

use crate::meter;
use crate::style::{self, Palette, Rgb};

const MARK_BRAILLE: &[&str] = &[
    "   ⢰⠋⢳",
    "   ⢸ ⡼",
    "   ⣼⠞⠁",
    "⣠⠴⠚⣇⣠⠤⠖⠒⠂",
    " ⡴⢋⡇",
    " ⢧⡼",
];

const ALONG_BRAILLE: &[&str] = &[
    "   eca",
    "   g 7",
    "   i55",
    "123wwxyzz",
    " tvv",
    " ro",
];

// Clean 9-column pure-ASCII script `f` for legacy Windows Console Host fonts that lack Braille cell metrics
const MARK_ASCII: &[&str] = &[
    "   .---. ",
    "  / .--' ",
    " _| |_   ",
    "(_   _)  ",
    "  | |    ",
    "  |_|    ",
];

const SUNSET: &[Rgb] = &[
    (255, 198, 108),
    (255, 152, 92),
    (246, 108, 128),
    (216, 88, 168),
    (168, 108, 232),
    (124, 158, 255),
];

const SCALE: &str = "0123456789abcdefghijklmnopqrstuvwxyz";
const MARK_WIDTH: usize = 9;
const MARK_GAP: usize = 3;

fn supports_braille_terminal() -> bool {
    if std::env::var("FREEHAND_ASCII_BANNER").is_ok_and(|v| v == "1" || v.eq_ignore_ascii_case("true")) {
        return false;
    }
    // Windows Terminal (`WT_SESSION`), VS Code, WezTerm, ConEmu, or explicit TERM render Unicode Braille uniformly.
    // Bare `conhost.exe` (e.g., double-clicking `freehand.exe` from Explorer) often uses Consolas without Braille metrics.
    std::env::var_os("WT_SESSION").is_some()
        || std::env::var_os("TERM_PROGRAM").is_some()
        || std::env::var_os("ConEmuPID").is_some()
        || std::env::var_os("TERM").is_some()
}

fn colorize_mark_row(row_idx: usize, use_braille: bool) -> String {
    if !use_braille {
        let cells = MARK_ASCII[row_idx];
        let c = SUNSET[row_idx.min(SUNSET.len() - 1)];
        let char_len = cells.chars().count();
        let pad = " ".repeat((MARK_WIDTH + MARK_GAP).saturating_sub(char_len));
        return format!("{}{cells}{}{pad}", style::fg(c), style::reset());
    }

    let cells = MARK_BRAILLE[row_idx];
    let along = ALONG_BRAILLE[row_idx];
    let mut out = String::new();
    let max_idx = (SCALE.len() - 1) as f64;
    let mut count = 0usize;
    for (ch, at) in cells.chars().zip(along.chars()) {
        count += 1;
        if ch == ' ' {
            out.push(' ');
        } else {
            let pos = SCALE.find(at).unwrap_or(0) as f64 / max_idx;
            let c = spectrum_at(pos);
            out.push_str(&style::fg(c));
            out.push(ch);
        }
    }
    out.push_str(style::reset());
    out.push_str(&" ".repeat((MARK_WIDTH + MARK_GAP).saturating_sub(count)));
    out
}

fn spectrum_at(t: f64) -> Rgb {
    let t = t.clamp(0.0, 1.0);
    let segs = (SUNSET.len() - 1) as f64;
    let scaled = t * segs;
    let i = (scaled.floor() as usize).min(SUNSET.len() - 2);
    let frac = scaled - (i as f64);
    meter::lerp_oklch(SUNSET[i], SUNSET[i + 1], frac)
}

/// Renders the width-adaptive header lines shown at the top of an interactive session.
pub fn banner_lines(
    cols: usize,
    model: &str,
    effort: &str,
    provider_label: &str,
    cwd_display: &str,
    session_id: &str,
    pal: &Palette,
) -> Vec<String> {
    if cols < 54 {
        return vec![
            format!(
                "  {}\x1b[1mFreehand\x1b[0m {}v{VERSION}{}  {}·  {}{}",
                style::fg(SUNSET[1]),
                style::fg(pal.muted),
                style::reset(),
                style::fg(pal.dim),
                style::fg(pal.accent),
                style::clip(model, cols.saturating_sub(24)),
            ) + style::reset(),
            format!(
                "  {}\x1b[3mGive the model a freehand!\x1b[0m  {}{}",
                style::fg(pal.muted),
                style::fg(pal.dim),
                style::clip(cwd_display, cols.saturating_sub(32)),
            ) + style::reset(),
        ];
    }

    let use_braille = supports_braille_terminal();
    let eff = if effort.is_empty() { "default" } else { effort };
    let right = [
        String::new(),
        format!(
            "{}\x1b[1mFreehand\x1b[0m  {}v{VERSION}{}",
            style::fg(pal.text),
            style::fg(pal.muted),
            style::reset(),
        ),
        format!(
            "{}\x1b[3mGive the model a freehand!\x1b[0m{}",
            style::fg(pal.dim),
            style::reset(),
        ),
        String::new(),
        format!(
            "{}model  {}{model}{}  {}({eff} · {provider_label}){}",
            style::fg(pal.dim),
            style::fg(pal.accent),
            style::reset(),
            style::fg(pal.muted),
            style::reset(),
        ),
        format!(
            "{}dir    {}{}{}",
            style::fg(pal.dim),
            style::fg(pal.text),
            style::clip(cwd_display, cols.saturating_sub(28)),
            style::reset(),
        ),
        format!(
            "{}sess   {}{session_id}{}  {}(/help · ? shortcuts){}",
            style::fg(pal.dim),
            style::fg(pal.muted),
            style::reset(),
            style::fg(pal.dim),
            style::reset(),
        ),
    ];

    let total_rows = MARK_BRAILLE.len().max(right.len());
    let blank_mark = " ".repeat(MARK_WIDTH + MARK_GAP);
    let mut out = Vec::with_capacity(total_rows);
    for (idx, r) in right.iter().enumerate().take(total_rows) {
        let mark_col = if idx < MARK_BRAILLE.len() {
            colorize_mark_row(idx, use_braille)
        } else {
            blank_mark.clone()
        };
        if r.is_empty() {
            out.push(format!("  {}", mark_col.trim_end()));
        } else {
            out.push(format!("  {mark_col}{r}"));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn banner_rows_align_right_column_uniformly() {
        for braille in [true, false] {
            let mut cols = Vec::new();
            for i in 0..MARK_BRAILLE.len() {
                let s = format!("  {}X", colorize_mark_row(i, braille));
                let plain = style::clean_text(&s);
                let byte_idx = plain.find('X').unwrap();
                cols.push(style::str_width(&plain[..byte_idx]));
            }
            assert!(
                cols.iter().all(|&c| c == 2 + MARK_WIDTH + MARK_GAP),
                "misaligned banner columns for braille={braille}: {cols:?}"
            );
        }
    }
}
