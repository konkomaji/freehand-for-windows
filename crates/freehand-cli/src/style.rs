//! Terminal palettes (`dark`/`light`), OSC 11 / `COLORFGBG` theme detection, CJK display-width (`cwidth`),
//! punctuation-aware word wrapping, and ANSI control-sequence sanitization for Windows ConPTY/Windows Terminal.

use std::io::{self, Read, Write};
use std::time::{Duration, Instant};

use crossterm::terminal;

pub type Rgb = (u8, u8, u8);

#[derive(Debug, Clone, Copy)]
#[allow(dead_code)]
pub struct Palette {
    pub is_dark: bool,
    pub text: Rgb,
    pub muted: Rgb,
    pub dim: Rgb,
    pub rule: Rgb,
    pub bg: Rgb,
    pub surface: Rgb,
    pub user_bg: Rgb,
    pub accent: Rgb,
    pub accent_soft: Rgb,
    pub good: Rgb,
    pub warn: Rgb,
    pub bad: Rgb,
    pub diff_add_bg: Rgb,
    pub diff_add_fg: Rgb,
    pub diff_del_bg: Rgb,
    pub diff_del_fg: Rgb,
    pub code_bg: Rgb,
    pub quote_bar: Rgb,
}

pub const DARK: Palette = Palette {
    is_dark: true,
    text: (235, 235, 240),
    muted: (152, 152, 166),
    dim: (108, 108, 122),
    rule: (62, 62, 74),
    bg: (24, 24, 28),
    surface: (34, 34, 42),
    user_bg: (38, 42, 54),
    accent: (124, 158, 255),
    accent_soft: (90, 118, 198),
    good: (118, 214, 134),
    warn: (242, 186, 84),
    bad: (238, 106, 106),
    diff_add_bg: (26, 54, 34),
    diff_add_fg: (144, 234, 162),
    diff_del_bg: (62, 28, 32),
    diff_del_fg: (242, 138, 142),
    code_bg: (30, 32, 40),
    quote_bar: (96, 108, 138),
};

pub const LIGHT: Palette = Palette {
    is_dark: false,
    text: (30, 32, 38),
    muted: (102, 108, 120),
    dim: (144, 150, 164),
    rule: (208, 212, 222),
    bg: (250, 250, 252),
    surface: (238, 240, 246),
    user_bg: (226, 232, 248),
    accent: (46, 98, 218),
    accent_soft: (88, 128, 224),
    good: (24, 134, 62),
    warn: (178, 108, 14),
    bad: (196, 46, 54),
    diff_add_bg: (226, 246, 232),
    diff_add_fg: (20, 112, 52),
    diff_del_bg: (250, 226, 228),
    diff_del_fg: (176, 38, 46),
    code_bg: (240, 242, 248),
    quote_bar: (156, 166, 188),
};

pub fn palette_for(mode: &str) -> Palette {
    match mode.trim().to_ascii_lowercase().as_str() {
        "light" => LIGHT,
        "dark" => DARK,
        _ => {
            if detect_terminal_dark() {
                DARK
            } else {
                LIGHT
            }
        }
    }
}

pub fn fg(c: Rgb) -> String {
    format!("\x1b[38;2;{};{};{}m", c.0, c.1, c.2)
}

pub fn bg(c: Rgb) -> String {
    format!("\x1b[48;2;{};{};{}m", c.0, c.1, c.2)
}

pub fn reset() -> &'static str {
    "\x1b[0m"
}

/// Checks `COLORFGBG` first, then probes OSC 11 background luminance safely when attached to an interactive VT.
pub fn detect_terminal_dark() -> bool {
    if let Ok(cfg) = std::env::var("COLORFGBG") {
        if let Some(last) = cfg.rsplit(';').next().and_then(|s| s.trim().parse::<u8>().ok()) {
            // Standard ANSI 0-6, 8 are dark; 7, 9-15 are light
            return matches!(last, 0..=6 | 8);
        }
    }
    if let Some(is_dark) = probe_osc11_dark(Duration::from_millis(45)) {
        return is_dark;
    }
    true
}

fn probe_osc11_dark(timeout: Duration) -> Option<bool> {
    if terminal::enable_raw_mode().is_err() {
        return None;
    }
    let res = (|| {
        let mut out = io::stdout();
        let _ = out.write_all(b"\x1b]11;?\x07");
        let _ = out.flush();
        let start = Instant::now();
        let mut buf = Vec::new();
        while start.elapsed() < timeout {
            if crossterm::event::poll(Duration::from_millis(8)).ok() == Some(true) {
                let mut byte = [0u8; 64];
                // Read raw stdin bytes when OSC reply arrives via VT stream
                if let Ok(n) = io::stdin().read(&mut byte) {
                    if n == 0 {
                        break;
                    }
                    buf.extend_from_slice(&byte[..n]);
                    let s = String::from_utf8_lossy(&buf);
                    if let Some(pos) = s.find("rgb:") {
                        let tail = &s[pos + 4..];
                        if tail.contains('\x07') || tail.contains("\x1b\\") {
                            let clean = tail.split(['\x07', '\x1b']).next().unwrap_or("");
                            let parts: Vec<&str> = clean.split('/').collect();
                            if parts.len() == 3 {
                                let parse_chan = |hex: &str| -> Option<f64> {
                                    let v = u32::from_str_radix(hex.trim(), 16).ok()?;
                                    let max = ((1u64 << (hex.trim().len() * 4)) - 1).max(1) as f64;
                                    Some(v as f64 / max)
                                };
                                if let (Some(r), Some(g), Some(b)) =
                                    (parse_chan(parts[0]), parse_chan(parts[1]), parse_chan(parts[2]))
                                {
                                    let lum = 0.2126 * r + 0.7152 * g + 0.0722 * b;
                                    return Some(lum < 0.5);
                                }
                            }
                            break;
                        }
                    }
                }
            }
        }
        None
    })();
    let _ = terminal::disable_raw_mode();
    res
}

/// Terminal column width of a Unicode character (handles CJK wide blocks, combining marks, and emoji).
pub fn char_width(ch: char) -> usize {
    let cp = ch as u32;
    if ch == '\0' || ch.is_control() {
        return 0;
    }
    // Zero-width combining / variation selectors / ZWJ
    if matches!(
        cp,
        0x0300..=0x036F
            | 0x1AB0..=0x1AFF
            | 0x1DC0..=0x1DFF
            | 0x200B..=0x200F
            | 0x202A..=0x202E
            | 0x20D0..=0x20FF
            | 0xFE00..=0xFE0F
            | 0xFE20..=0xFE2F
    ) {
        return 0;
    }
    // Wide East Asian / Emoji blocks
    if matches!(
        cp,
        0x1100..=0x115F
            | 0x2329..=0x232A
            | 0x2E80..=0x303E
            | 0x3040..=0xA4CF
            | 0xAC00..=0xD7A3
            | 0xF900..=0xFAFF
            | 0xFE10..=0xFE19
            | 0xFE30..=0xFE6F
            | 0xFF00..=0xFF60
            | 0xFFE0..=0xFFE6
            | 0x1F300..=0x1FAFF
            | 0x20000..=0x3FFFF
    ) {
        return 2;
    }
    1
}

pub fn str_width(s: &str) -> usize {
    let mut w = 0usize;
    let mut chars = s.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\x1b' {
            // Skip ANSI CSI (`[...m`) or OSC (`]...BEL/ST`)
            match chars.peek() {
                Some('[') => {
                    chars.next();
                    for nc in chars.by_ref() {
                        if ('@'..='~').contains(&nc) {
                            break;
                        }
                    }
                }
                Some(']') => {
                    chars.next();
                    let mut prev_esc = false;
                    for nc in chars.by_ref() {
                        if nc == '\x07' || (prev_esc && nc == '\\') {
                            break;
                        }
                        prev_esc = nc == '\x1b';
                    }
                }
                _ => {}
            }
            continue;
        }
        w += char_width(c);
    }
    w
}

/// Strips unsafe ANSI CSI/OSC sequences and control chars so untrusted text never hijacks the terminal.
pub fn clean_text(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\x1b' {
            match chars.peek() {
                Some('[') => {
                    chars.next();
                    for nc in chars.by_ref() {
                        if ('@'..='~').contains(&nc) {
                            break;
                        }
                    }
                }
                Some(']') => {
                    chars.next();
                    let mut prev_esc = false;
                    for nc in chars.by_ref() {
                        if nc == '\x07' || (prev_esc && nc == '\\') {
                            break;
                        }
                        prev_esc = nc == '\x1b';
                    }
                }
                _ => {}
            }
            continue;
        }
        if c == '\t' {
            out.push_str("    ");
        } else if c == '\n' || !c.is_control() {
            out.push(c);
        }
    }
    out
}

/// Clips a plain string to `max_w` display columns, appending `…` if truncated.
pub fn clip(s: &str, max_w: usize) -> String {
    if max_w == 0 {
        return String::new();
    }
    if str_width(s) <= max_w {
        return s.to_string();
    }
    let mut out = String::new();
    let mut used = 0usize;
    let target = max_w.saturating_sub(1);
    for ch in s.chars() {
        let cw = char_width(ch);
        if used + cw > target {
            break;
        }
        out.push(ch);
        used += cw;
    }
    out.push('…');
    out
}

/// Wraps plain text across `width` display columns, preferring word boundaries and supporting CJK chars.
pub fn wrap_plain(text: &str, width: usize) -> Vec<String> {
    let w = width.max(8);
    let mut lines = Vec::new();
    for para in text.split('\n') {
        if para.is_empty() {
            lines.push(String::new());
            continue;
        }
        let mut cur = String::new();
        let mut cur_w = 0usize;
        let mut word = String::new();
        let mut word_w = 0usize;

        let flush_word = |cur: &mut String, cur_w: &mut usize, word: &mut String, word_w: &mut usize, lines: &mut Vec<String>| {
            if word.is_empty() {
                return;
            }
            if *cur_w > 0 && *cur_w + *word_w > w {
                lines.push(cur.trim_end().to_string());
                cur.clear();
                *cur_w = 0;
            }
            if *word_w <= w {
                cur.push_str(word);
                *cur_w += *word_w;
            } else {
                // Break overlong token at character boundary
                for ch in word.chars() {
                    let cw = char_width(ch);
                    if *cur_w + cw > w && *cur_w > 0 {
                        lines.push(std::mem::take(cur));
                        *cur_w = 0;
                    }
                    cur.push(ch);
                    *cur_w += cw;
                }
            }
            word.clear();
            *word_w = 0;
        };

        for ch in para.chars() {
            let cw = char_width(ch);
            if ch.is_whitespace() {
                flush_word(&mut cur, &mut cur_w, &mut word, &mut word_w, &mut lines);
                if cur_w > 0 && cur_w + cw <= w {
                    cur.push(' ');
                    cur_w += 1;
                } else if cur_w > 0 {
                    lines.push(cur.trim_end().to_string());
                    cur.clear();
                    cur_w = 0;
                }
            } else if cw >= 2 {
                // CJK/wide glyph acts as its own break opportunity
                flush_word(&mut cur, &mut cur_w, &mut word, &mut word_w, &mut lines);
                if cur_w + cw > w && cur_w > 0 {
                    lines.push(cur.trim_end().to_string());
                    cur.clear();
                    cur_w = 0;
                }
                cur.push(ch);
                cur_w += cw;
            } else {
                word.push(ch);
                word_w += cw;
            }
        }
        flush_word(&mut cur, &mut cur_w, &mut word, &mut word_w, &mut lines);
        if !cur.is_empty() || lines.is_empty() {
            lines.push(cur.trim_end().to_string());
        }
    }
    lines
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clean_strips_ansi_and_wraps_cjk() {
        assert_eq!(clean_text("\x1b[31mhello\x1b[0m\x1b]0;evil\x07"), "hello");
        assert_eq!(str_width("\x1b[32mab\x1b[0m中"), 4);
        let wrapped = wrap_plain("hello world example", 10);
        assert_eq!(wrapped, vec!["hello", "world", "example"]);
    }
}
