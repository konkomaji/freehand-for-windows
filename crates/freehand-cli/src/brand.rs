//! Sunset-spectrum braille `f` banner matching upstream `brand.py`.

use freehand_core::agent::VERSION;

use crate::style::{self, Palette, Rgb};

const MARK: &[&str] = &[
    "   ⣠⣾⣿⣿⣷",
    "  ⢰⣿⡟⠁  ⠁",
    " ⣠⣼⣿⣧⣄   ",
    "  ⢸⣿⡏    ",
    "  ⢸⣿⡇    ",
    "  ⠸⠿⠃    ",
];

const SUNSET: &[Rgb] = &[
    (255, 198, 108),
    (255, 152, 92),
    (246, 108, 128),
    (216, 88, 168),
    (168, 108, 232),
    (124, 158, 255),
];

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

    let eff = if effort.is_empty() { "default" } else { effort };
    let right = [
        format!(
            "{}\x1b[1mFreehand\x1b[0m {}v{VERSION}{}",
            style::fg(pal.text),
            style::fg(pal.muted),
            style::reset(),
        ),
        format!(
            "{}\x1b[3mGive the model a freehand!\x1b[0m{}",
            style::fg(pal.muted),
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

    let mut out = Vec::with_capacity(MARK.len() + 1);
    for (idx, glyph) in MARK.iter().enumerate() {
        let c = SUNSET[idx.min(SUNSET.len() - 1)];
        let w = style::str_width(glyph);
        let pad = " ".repeat(14usize.saturating_sub(w));
        out.push(format!(
            "  {}{glyph}{}{pad}{}",
            style::fg(c),
            style::reset(),
            right[idx]
        ));
    }
    out
}
