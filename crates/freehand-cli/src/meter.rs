//! OKLCH color interpolation, shimmer animation, context usage bar (`line`/`wide`/`block`),
//! and 4-row Slam spark/wobble stage matching upstream `meter.py`.

use std::f64::consts::PI;

use crate::style::{self, Palette, Rgb};

#[allow(dead_code)]
pub const FPS: u32 = 30;
#[allow(dead_code)]
pub const ARM: u32 = 16;
#[allow(dead_code)]
pub const GO: u32 = 30;
pub const HIT: u32 = 44;
pub const END: u32 = 90;
#[allow(dead_code)]
pub const TRAVEL: u32 = 10;
#[allow(dead_code)]
pub const WAIT: u32 = 60;
#[allow(dead_code)]
pub const HOLD: u32 = 45;
pub const STAGE_ROWS: usize = 4;

fn srgb_to_linear(c: u8) -> f64 {
    let x = c as f64 / 255.0;
    if x <= 0.04045 {
        x / 12.92
    } else {
        ((x + 0.055) / 1.055).powf(2.4)
    }
}

fn linear_to_srgb(x: f64) -> u8 {
    let c = x.clamp(0.0, 1.0);
    let s = if c <= 0.0031308 {
        c * 12.92
    } else {
        1.055 * c.powf(1.0 / 2.4) - 0.055
    };
    (s * 255.0).round().clamp(0.0, 255.0) as u8
}

#[derive(Clone, Copy)]
struct Oklch {
    l: f64,
    c: f64,
    h: f64,
}

fn rgb_to_oklch(rgb: Rgb) -> Oklch {
    let r = srgb_to_linear(rgb.0);
    let g = srgb_to_linear(rgb.1);
    let b = srgb_to_linear(rgb.2);

    let l_ = (0.4122214708 * r + 0.5363325363 * g + 0.0514459929 * b).cbrt();
    let m_ = (0.2119034982 * r + 0.6806995451 * g + 0.1073969566 * b).cbrt();
    let s_ = (0.0883024619 * r + 0.2817188376 * g + 0.6299787005 * b).cbrt();

    let l = 0.2104542553 * l_ + 0.7936177850 * m_ - 0.0040720468 * s_;
    let a = 1.9779984951 * l_ - 2.4285922050 * m_ + 0.4505937099 * s_;
    let b2 = 0.0259040371 * l_ + 0.7827717662 * m_ - 0.8086757660 * s_;

    let c = (a * a + b2 * b2).sqrt();
    let mut h = b2.atan2(a);
    if h < 0.0 {
        h += 2.0 * PI;
    }
    Oklch { l, c, h }
}

fn oklch_to_rgb(x: Oklch) -> Rgb {
    let a = x.c * x.h.cos();
    let b = x.c * x.h.sin();

    let l_ = x.l + 0.3963377774 * a + 0.2158037573 * b;
    let m_ = x.l - 0.1055613458 * a - 0.0638541728 * b;
    let s_ = x.l - 0.0894841775 * a - 1.2914855480 * b;

    let l = l_ * l_ * l_;
    let m = m_ * m_ * m_;
    let s = s_ * s_ * s_;

    let r = 4.0767416621 * l - 3.3077115913 * m + 0.2309699292 * s;
    let g = -1.2684380046 * l + 2.6097574011 * m - 0.3413193965 * s;
    let b2 = -0.0041960863 * l - 0.7034186147 * m + 1.7076147010 * s;

    (linear_to_srgb(r), linear_to_srgb(g), linear_to_srgb(b2))
}

pub fn lerp_oklch(c1: Rgb, c2: Rgb, t: f64) -> Rgb {
    let t = t.clamp(0.0, 1.0);
    let a = rgb_to_oklch(c1);
    let b = rgb_to_oklch(c2);
    let mut dh = b.h - a.h;
    if dh > PI {
        dh -= 2.0 * PI;
    } else if dh < -PI {
        dh += 2.0 * PI;
    }
    let h = if a.c < 1e-4 {
        b.h
    } else if b.c < 1e-4 {
        a.h
    } else {
        (a.h + dh * t).rem_euclid(2.0 * PI)
    };
    oklch_to_rgb(Oklch {
        l: a.l + (b.l - a.l) * t,
        c: a.c + (b.c - a.c) * t,
        h,
    })
}

/// Applies a traveling highlight shimmer across text while streaming/running tools.
pub fn shimmer(text: &str, phase: f64, base: Rgb, peak: Rgb) -> String {
    let chars: Vec<char> = text.chars().collect();
    let n = chars.len().max(1) as f64;
    let center = (phase % 1.0) * (n + 8.0) - 4.0;
    let mut out = String::new();
    for (idx, ch) in chars.into_iter().enumerate() {
        let dist = ((idx as f64) - center).abs();
        let boost = (1.0 - dist / 5.0).clamp(0.0, 1.0);
        let c = lerp_oklch(base, peak, boost * boost);
        out.push_str(&style::fg(c));
        out.push(ch);
    }
    out.push_str(style::reset());
    out
}

pub fn format_tokens(n: u64) -> String {
    if n >= 1_000_000 {
        format!("{:.1}M", n as f64 / 1_000_000.0)
    } else if n >= 1_000 {
        format!("{:.0}k", (n as f64 / 1_000.0).round())
    } else {
        n.to_string()
    }
}

/// Renders fractional eighth-cell or thin line context meter.
pub fn context_bar(used: u64, window: Option<u64>, width: usize, bar_style: &str, pal: &Palette) -> String {
    let Some(win) = window.filter(|&w| w > 0) else {
        return format!(
            "{}{} tok{}",
            style::fg(pal.muted),
            format_tokens(used),
            style::reset()
        );
    };
    let ratio = (used as f64 / win as f64).clamp(0.0, 1.0);
    let pct = (ratio * 100.0).round() as u64;
    let fill_rgb = if ratio < 0.65 {
        lerp_oklch(pal.good, pal.warn, (ratio / 0.65).powf(1.5))
    } else {
        lerp_oklch(pal.warn, pal.bad, ((ratio - 0.65) / 0.35).clamp(0.0, 1.0))
    };

    let w = width.max(6);
    let bar = match bar_style {
        "line" => {
            let filled = ((ratio * w as f64).round() as usize).min(w);
            let mut s = String::new();
            s.push_str(&style::fg(fill_rgb));
            s.push_str(&"━".repeat(filled));
            s.push_str(&style::fg(pal.rule));
            s.push_str(&"─".repeat(w.saturating_sub(filled)));
            s.push_str(style::reset());
            s
        }
        _ => {
            // Eighth-cell precision (`wide` / `block`)
            let partials = [' ', '▏', '▎', '▍', '▌', '▋', '▊', '▉'];
            let total_eighths = (ratio * (w * 8) as f64).round() as usize;
            let full = (total_eighths / 8).min(w);
            let rem = total_eighths % 8;
            let mut s = String::new();
            s.push_str(&style::fg(fill_rgb));
            s.push_str(&"█".repeat(full));
            if full < w {
                if rem > 0 {
                    s.push(partials[rem]);
                } else {
                    s.push_str(&style::fg(pal.rule));
                    s.push('░');
                }
                let empty = w.saturating_sub(full + 1);
                if empty > 0 {
                    s.push_str(&style::fg(pal.rule));
                    s.push_str(&"░".repeat(empty));
                }
            }
            s.push_str(style::reset());
            s
        }
    };

    format!(
        "{bar} {}{} / {} ({pct}%){}",
        style::fg(pal.muted),
        format_tokens(used),
        format_tokens(win),
        style::reset()
    )
}

#[derive(Debug, Clone, Default)]
pub struct SlamStage {
    pub active: bool,
    pub frame: u32,
    pub message: String,
}

impl SlamStage {
    pub fn trigger(&mut self, msg: impl Into<String>) {
        self.active = true;
        self.frame = 0;
        self.message = msg.into();
    }

    pub fn tick(&mut self) {
        if !self.active {
            return;
        }
        self.frame += 1;
        if self.frame >= END {
            self.active = false;
        }
    }

    /// Renders up to `STAGE_ROWS` spark/wobble milestone stage rows when active.
    pub fn render(&self, cols: usize, pal: &Palette) -> Vec<String> {
        if !self.active || cols < 24 {
            return Vec::new();
        }
        let f = self.frame;
        let t = (f as f64) / (END as f64);
        let wobble = ((f as f64) * 0.45).sin();
        let spark_chars = ["✦", "✧", "•", "·"];
        let color = lerp_oklch(pal.accent, pal.good, t);

        let mut rows = Vec::with_capacity(STAGE_ROWS);
        let spread = if f < HIT {
            ((f as f64) / (HIT as f64)) * 12.0
        } else {
            12.0 + ((f - HIT) as f64) * 0.35
        };
        let off = (spread.round() as usize).min(cols / 3);
        let pad_l = " ".repeat(off.saturating_sub((wobble.abs() * 2.0) as usize));
        rows.push(format!(
            "  {}{}{} {}{}",
            style::fg(color),
            pad_l,
            spark_chars[(f as usize) % spark_chars.len()],
            spark_chars[((f as usize) + 2) % spark_chars.len()],
            style::reset(),
        ));
        rows.push(format!(
            "  {}\x1b[1m{}\x1b[0m{}",
            style::fg(color),
            style::clip(&self.message, cols.saturating_sub(6)),
            style::reset(),
        ));
        rows
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn context_bar_formats_percentages_and_oklch_lerp_bounds() {
        let bar = context_bar(50_000, Some(200_000), 10, "block", &style::DARK);
        assert!(bar.contains("50k / 200k (25%)"));
        let mid = lerp_oklch((0, 0, 0), (255, 255, 255), 0.5);
        assert!(mid.0 > 60 && mid.0 < 200);
    }
}
