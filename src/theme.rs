//! Terminal palettes mapped onto egui `Visuals`, plus per-pane colors.
//!
//! pywal writes `~/.cache/wal/colors.json` (and a plain `colors` file with one
//! `#rrggbb` per line). Palettes from wallpapers are often low-contrast, so every
//! text color here passes through [`ensure_contrast`] against the fill it sits on.

use std::path::{Path, PathBuf};
use std::time::SystemTime;

use eframe::egui::{self, Color32, Stroke};
use serde::{Deserialize, Serialize};

mod presets;

pub use presets::{PaletteSource, THEMES, WAL_THEME};

/// A 16-color terminal palette plus the special colors pywal emits.
#[derive(Clone, Debug, PartialEq)]
pub struct Palette {
    pub background: Color32,
    pub foreground: Color32,
    pub cursor: Color32,
    pub colors: [Color32; 16],
}

/// Top-level config keys for a terminal-style custom palette.
#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(default)]
pub struct CustomColors {
    background: Option<String>,
    foreground: Option<String>,
    cursor: Option<String>,
    color0: Option<String>,
    color1: Option<String>,
    color2: Option<String>,
    color3: Option<String>,
    color4: Option<String>,
    color5: Option<String>,
    color6: Option<String>,
    color7: Option<String>,
    color8: Option<String>,
    color9: Option<String>,
    color10: Option<String>,
    color11: Option<String>,
    color12: Option<String>,
    color13: Option<String>,
    color14: Option<String>,
    color15: Option<String>,
}

impl CustomColors {
    pub fn palette(&self) -> Result<Palette, String> {
        let parse = |key: &str, value: &str| {
            parse_hex(value).ok_or_else(|| format!("{key} needs a hex color such as \"#282a36\"."))
        };
        let mut colors = [Color32::BLACK; 16];
        let values = [
            &self.color0,
            &self.color1,
            &self.color2,
            &self.color3,
            &self.color4,
            &self.color5,
            &self.color6,
            &self.color7,
            &self.color8,
            &self.color9,
            &self.color10,
            &self.color11,
            &self.color12,
            &self.color13,
            &self.color14,
            &self.color15,
        ];
        for (i, (slot, value)) in colors.iter_mut().zip(values).enumerate() {
            let key = format!("color{i}");
            let value = value
                .as_deref()
                .ok_or_else(|| format!("{key} is missing."))?;
            *slot = parse(&key, value)?;
        }
        let special = |key, value: &Option<String>, default| match value {
            Some(value) => parse(key, value),
            None => Ok(default),
        };
        let background = special("background", &self.background, colors[0])?;
        let foreground = special("foreground", &self.foreground, colors[15])?;
        let cursor = special("cursor", &self.cursor, foreground)?;
        Ok(Palette {
            background,
            foreground,
            cursor,
            colors,
        })
    }
}

/// Colors the file panes draw with. Every `*_fg` / text color meets a minimum
/// contrast against the background it is drawn on.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct PaneColors {
    pub dir: Color32,
    pub file: Color32,
    pub exec: Color32,
    pub link: Color32,
    pub hidden: Color32,
    /// Row fill for marked (Insert/Space-selected) entries.
    pub selected_bg: Color32,
    /// Text color on `selected_bg`.
    pub selected_fg: Color32,
    /// Row fill for the cursor row of the active pane.
    pub cursor_bg: Color32,
    /// Text color on `cursor_bg`.
    pub cursor_fg: Color32,
    /// Accent for marked entries when no row fill is drawn (counters, marks).
    pub marked: Color32,
    /// Column header text color.
    pub header: Color32,
    /// Column header fill.
    pub header_bg: Color32,
}

// ---------------------------------------------------------------------------
// Parsing
// ---------------------------------------------------------------------------

/// Parses `#rrggbb`, `rrggbb`, `#rgb` or `#rrggbbaa` (alpha ignored).
pub fn parse_hex(s: &str) -> Option<Color32> {
    let h = s.trim();
    let h = h.strip_prefix('#').unwrap_or(h);
    if !h.chars().all(|c| c.is_ascii_hexdigit()) {
        return None;
    }
    let byte = |i: usize| u8::from_str_radix(&h[i..i + 2], 16).ok();
    match h.len() {
        3 => {
            let nib = |i: usize| u8::from_str_radix(&h[i..i + 1], 16).ok().map(|v| v * 17);
            Some(Color32::from_rgb(nib(0)?, nib(1)?, nib(2)?))
        }
        6 | 8 => Some(Color32::from_rgb(byte(0)?, byte(2)?, byte(4)?)),
        _ => None,
    }
}

/// Parses pywal's `colors.json`. All of `color0`..`color15` are required; the
/// `special` block is optional (missing entries fall back to color0 / color15).
pub fn parse_wal_json(s: &str) -> Option<Palette> {
    let v: serde_json::Value = serde_json::from_str(s).ok()?;
    let colors_obj = v.get("colors")?;
    let mut colors = [Color32::BLACK; 16];
    for (i, slot) in colors.iter_mut().enumerate() {
        *slot = parse_hex(colors_obj.get(format!("color{i}"))?.as_str()?)?;
    }
    let special = |key: &str| {
        v.get("special")
            .and_then(|sp| sp.get(key))
            .and_then(|c| c.as_str())
            .and_then(parse_hex)
    };
    let background = special("background").unwrap_or(colors[0]);
    let foreground = special("foreground").unwrap_or(colors[15]);
    let cursor = special("cursor").unwrap_or(foreground);
    Some(Palette {
        background,
        foreground,
        cursor,
        colors,
    })
}

/// Parses pywal's plain `colors` file: one hex color per line, at least 16.
/// Background is color0, foreground color15 (pywal sets it to the special
/// foreground), cursor equals foreground.
pub fn parse_wal_colors(s: &str) -> Option<Palette> {
    let parsed: Vec<Color32> = s
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .map(parse_hex)
        .collect::<Option<Vec<_>>>()?;
    if parsed.len() < 16 {
        return None;
    }
    let mut colors = [Color32::BLACK; 16];
    colors.copy_from_slice(&parsed[..16]);
    Some(Palette {
        background: colors[0],
        foreground: colors[15],
        cursor: colors[15],
        colors,
    })
}

/// Parses either format, picking by content.
fn parse_any(s: &str) -> Option<Palette> {
    if s.trim_start().starts_with('{') {
        parse_wal_json(s)
    } else {
        parse_wal_colors(s)
    }
}

// ---------------------------------------------------------------------------
// Loading
// ---------------------------------------------------------------------------

/// pywal's cache dir: `$XDG_CACHE_HOME/wal`, else `~/.cache/wal` (pywal does
/// not use the macOS/Windows cache dirs).
fn wal_cache_dir() -> Option<PathBuf> {
    if let Some(x) = std::env::var_os("XDG_CACHE_HOME").filter(|x| !x.is_empty()) {
        return Some(PathBuf::from(x).join("wal"));
    }
    dirs::home_dir().map(|h| h.join(".cache").join("wal"))
}

/// Files to try, in order. An explicit path comes first; if it is named
/// `colors.json` its sibling `colors` is the fallback.
fn candidates(path: Option<&Path>) -> Vec<PathBuf> {
    match path {
        Some(p) => {
            let mut v = vec![p.to_path_buf()];
            if p.file_name().is_some_and(|n| n == "colors.json") {
                v.push(p.with_file_name("colors"));
            }
            v
        }
        None => match wal_cache_dir() {
            Some(d) => vec![d.join("colors.json"), d.join("colors")],
            None => Vec::new(),
        },
    }
}

/// Loads a pywal palette. `path` overrides the default
/// `~/.cache/wal/colors.json`; on failure the plain `colors` file is tried.
/// Returns `None` when nothing parses.
pub fn load_wal(path: Option<&Path>) -> Option<Palette> {
    candidates(path)
        .iter()
        .find_map(|p| std::fs::read_to_string(p).ok().and_then(|s| parse_any(&s)))
}

/// Newest mtime among the candidate wal files. The app polls this and calls
/// [`load_wal`] again when the value changes.
pub fn wal_mtime(path: Option<&Path>) -> Option<SystemTime> {
    candidates(path)
        .iter()
        .filter_map(|p| std::fs::metadata(p).and_then(|m| m.modified()).ok())
        .max()
}

// ---------------------------------------------------------------------------
// Color math
// ---------------------------------------------------------------------------

/// Linear blend in sRGB space: `t = 0` gives `a`, `t = 1` gives `b`. Opaque result.
pub fn blend(a: Color32, b: Color32, t: f32) -> Color32 {
    let t = t.clamp(0.0, 1.0);
    let mix = |x: u8, y: u8| (x as f32 + (y as f32 - x as f32) * t).round() as u8;
    Color32::from_rgb(mix(a.r(), b.r()), mix(a.g(), b.g()), mix(a.b(), b.b()))
}

/// WCAG relative luminance, 0.0 (black) to 1.0 (white).
pub fn luminance(c: Color32) -> f32 {
    let lin = |v: u8| {
        let s = v as f32 / 255.0;
        if s <= 0.04045 {
            s / 12.92
        } else {
            ((s + 0.055) / 1.055).powf(2.4)
        }
    };
    0.2126 * lin(c.r()) + 0.7152 * lin(c.g()) + 0.0722 * lin(c.b())
}

/// WCAG contrast ratio, 1.0 to 21.0.
pub fn contrast(a: Color32, b: Color32) -> f32 {
    let (la, lb) = (luminance(a), luminance(b));
    let (hi, lo) = if la > lb { (la, lb) } else { (lb, la) };
    (hi + 0.05) / (lo + 0.05)
}

/// True if black text reads worse than white text on `bg`.
fn is_dark(bg: Color32) -> bool {
    contrast(bg, Color32::WHITE) >= contrast(bg, Color32::BLACK)
}

/// Moves `fg` toward white (dark bg) or black (light bg) just far enough to
/// reach `min` contrast against `bg`. Keeps the hue as long as possible.
pub fn ensure_contrast(fg: Color32, bg: Color32, min: f32) -> Color32 {
    if contrast(fg, bg) >= min {
        return fg;
    }
    let primary = if is_dark(bg) {
        Color32::WHITE
    } else {
        Color32::BLACK
    };
    for target in [
        primary,
        if primary == Color32::WHITE {
            Color32::BLACK
        } else {
            Color32::WHITE
        },
    ] {
        if contrast(target, bg) < min {
            continue;
        }
        // Binary search the smallest blend factor that passes.
        let (mut lo, mut hi) = (0.0f32, 1.0f32);
        for _ in 0..16 {
            let mid = (lo + hi) / 2.0;
            if contrast(blend(fg, target, mid), bg) >= min {
                hi = mid;
            } else {
                lo = mid;
            }
        }
        return blend(fg, target, hi);
    }
    // `min` is unreachable on this bg: return whichever extreme is best.
    if contrast(Color32::WHITE, bg) > contrast(Color32::BLACK, bg) {
        Color32::WHITE
    } else {
        Color32::BLACK
    }
}

/// HSV-style saturation, 0.0 (gray) to 1.0.
fn saturation(c: Color32) -> f32 {
    let max = c.r().max(c.g()).max(c.b()) as f32;
    let min = c.r().min(c.g()).min(c.b()) as f32;
    if max == 0.0 { 0.0 } else { (max - min) / max }
}

/// Hue in degrees 0..360 (0 for grays).
#[cfg(test)]
fn hue(c: Color32) -> f32 {
    let (r, g, b) = (c.r() as f32, c.g() as f32, c.b() as f32);
    let max = r.max(g).max(b);
    let min = r.min(g).min(b);
    let d = max - min;
    if d == 0.0 {
        return 0.0;
    }
    let h = if max == r {
        ((g - b) / d).rem_euclid(6.0)
    } else if max == g {
        (b - r) / d + 2.0
    } else {
        (r - g) / d + 4.0
    };
    h * 60.0
}

/// Rough perceptual distance, 0 to ~441.
fn distance(a: Color32, b: Color32) -> f32 {
    let d = |x: u8, y: u8| (x as f32 - y as f32).powi(2);
    (d(a.r(), b.r()) + d(a.g(), b.g()) + d(a.b(), b.b())).sqrt()
}

/// The palette's accent: the most colorful of color1..color6 that still
/// stands out from the background. Ties go to color4 (pywal's usual accent).
/// Always at least 3:1 against the background.
fn accent(p: &Palette) -> Color32 {
    let mut best = p.colors[4];
    let mut best_score = score_accent(best, p.background) + 0.001;
    for &c in &p.colors[1..=6] {
        let s = score_accent(c, p.background);
        if s > best_score {
            best = c;
            best_score = s;
        }
    }
    // A palette whose colors all match the background still needs a visible accent.
    ensure_contrast(best, p.background, 3.0)
}

fn score_accent(c: Color32, bg: Color32) -> f32 {
    saturation(c) * contrast(c, bg).min(4.0)
}

/// Picks the first candidate that is at least `min_dist` away from every color
/// in `avoid`; falls back to `fallback`.
fn distinct(
    candidates: &[Color32],
    avoid: &[Color32],
    min_dist: f32,
    fallback: Color32,
) -> Color32 {
    candidates
        .iter()
        .copied()
        .find(|c| avoid.iter().all(|a| distance(*c, *a) >= min_dist))
        .unwrap_or(fallback)
}

// ---------------------------------------------------------------------------
// egui mapping
// ---------------------------------------------------------------------------

/// egui visuals for a terminal palette, or egui's stock dark/light visuals when
/// `p` is `None`. Dark vs light follows the palette background, not `system_dark`.
pub fn visuals(p: Option<&Palette>, system_dark: bool) -> egui::Visuals {
    let Some(p) = p else {
        return if system_dark {
            egui::Visuals::dark()
        } else {
            egui::Visuals::light()
        };
    };

    let bg = p.background;
    let dark = is_dark(bg);
    let mut v = if dark {
        egui::Visuals::dark()
    } else {
        egui::Visuals::light()
    };
    // Fills step toward white on dark themes and toward black on light ones.
    let toward = if dark { Color32::WHITE } else { Color32::BLACK };
    let away = if dark { Color32::BLACK } else { Color32::WHITE };
    let step = |t: f32| blend(bg, toward, t);

    let fg = ensure_contrast(p.foreground, bg, 4.5);
    let strong = ensure_contrast(blend(fg, toward, 0.4), bg, 7.0);
    let accent = accent(p);
    let border = ensure_contrast(blend(bg, fg, 0.25), bg, 1.6);

    v.panel_fill = bg;
    v.window_fill = bg;
    v.window_stroke = Stroke::new(1.0, border);
    v.faint_bg_color = step(0.04);
    v.extreme_bg_color = blend(bg, away, 0.35);
    v.code.bg_color = step(0.08);
    v.hyperlink_color = ensure_contrast(accent, bg, 4.5);
    v.warn_fg_color = ensure_contrast(v.warn_fg_color, bg, 3.0);
    v.error_fg_color = ensure_contrast(v.error_fg_color, bg, 3.0);
    v.text_cursor.stroke = Stroke::new(2.0, ensure_contrast(p.cursor, bg, 3.0));

    let w = &mut v.widgets;
    w.noninteractive.bg_fill = bg;
    w.noninteractive.weak_bg_fill = bg;
    w.noninteractive.bg_stroke = Stroke::new(1.0, border);
    w.noninteractive.fg_stroke = Stroke::new(1.0, fg);

    let inactive_fill = step(0.10);
    w.inactive.weak_bg_fill = inactive_fill;
    w.inactive.bg_fill = step(0.14);
    w.inactive.bg_stroke = Stroke::NONE;
    w.inactive.fg_stroke = Stroke::new(1.0, ensure_contrast(fg, step(0.14), 4.5));

    let hovered_fill = step(0.18);
    w.hovered.weak_bg_fill = hovered_fill;
    w.hovered.bg_fill = step(0.22);
    w.hovered.bg_stroke = Stroke::new(1.0, ensure_contrast(accent, hovered_fill, 2.0));
    w.hovered.fg_stroke = Stroke::new(1.5, ensure_contrast(strong, step(0.22), 4.5));

    let active_fill = step(0.26);
    w.active.weak_bg_fill = active_fill;
    w.active.bg_fill = step(0.30);
    w.active.bg_stroke = Stroke::new(1.0, ensure_contrast(accent, active_fill, 3.0));
    w.active.fg_stroke = Stroke::new(2.0, ensure_contrast(strong, step(0.30), 4.5));

    w.open.weak_bg_fill = step(0.14);
    w.open.bg_fill = bg;
    w.open.bg_stroke = Stroke::new(1.0, border);
    w.open.fg_stroke = Stroke::new(1.0, ensure_contrast(fg, step(0.14), 4.5));

    // Selection fill is a tinted background; its stroke color is also the text
    // color egui uses for selected labels, so it must read well on the fill.
    let sel_bg = blend(bg, accent, 0.55);
    v.selection.bg_fill = sel_bg;
    v.selection.stroke = Stroke::new(1.0, ensure_contrast(strong, sel_bg, 4.5));

    v
}

/// Colors for the file panes. Uses palette slots by their terminal meaning
/// (1 red, 2 green, 3 yellow, 4 blue, 6 cyan) where they differ enough from
/// each other; otherwise falls back to fixed hues.
pub fn pane_colors(p: Option<&Palette>, visuals: &egui::Visuals) -> PaneColors {
    let bg = visuals.panel_fill;
    let dark = is_dark(bg);
    let fg = ensure_contrast(visuals.text_color(), bg, 4.5);
    let toward = if dark { Color32::WHITE } else { Color32::BLACK };

    // Fixed fallback hues, tuned per mode.
    let (fb_dir, fb_exec, fb_link, fb_mark) = if dark {
        (
            Color32::from_rgb(110, 170, 255),
            Color32::from_rgb(120, 220, 120),
            Color32::from_rgb(90, 210, 220),
            Color32::from_rgb(255, 200, 60),
        )
    } else {
        (
            Color32::from_rgb(20, 80, 190),
            Color32::from_rgb(20, 130, 40),
            Color32::from_rgb(0, 125, 140),
            Color32::from_rgb(190, 70, 0),
        )
    };

    let (dir, exec, link, marked) = match p {
        Some(p) => {
            let c = &p.colors;
            let acc = accent(p);
            let dir = ensure_contrast(blend(acc, toward, 0.15), bg, 4.5);
            // Each later role must stand apart from the earlier ones.
            let min_d = 60.0;
            let exec = distinct(
                &[c[2], c[10]].map(|x| ensure_contrast(x, bg, 4.5)),
                &[dir, fg],
                min_d,
                fb_exec,
            );
            let link = distinct(
                &[c[6], c[14]].map(|x| ensure_contrast(x, bg, 4.5)),
                &[dir, fg, exec],
                min_d,
                fb_link,
            );
            let marked = distinct(
                &[c[3], c[11], c[1], c[9]].map(|x| ensure_contrast(x, bg, 4.5)),
                &[dir, fg, exec, link],
                min_d,
                fb_mark,
            );
            (dir, exec, link, marked)
        }
        None => (fb_dir, fb_exec, fb_link, fb_mark),
    };

    let dir = ensure_contrast(dir, bg, 4.5);
    let exec = ensure_contrast(exec, bg, 4.5);
    let link = ensure_contrast(link, bg, 4.5);
    let marked = ensure_contrast(marked, bg, 4.5);
    let hidden = ensure_contrast(blend(fg, bg, 0.45), bg, 2.5);

    let selected_bg = blend(bg, marked, 0.22);
    let selected_fg = ensure_contrast(blend(marked, toward, 0.2), selected_bg, 4.5);

    let cursor_bg = visuals.selection.bg_fill;
    let cursor_fg = ensure_contrast(visuals.selection.stroke.color, cursor_bg, 4.5);

    let header_bg = visuals.faint_bg_color;
    let header = ensure_contrast(blend(fg, dir, 0.3), header_bg, 4.5);

    PaneColors {
        dir,
        file: fg,
        exec,
        link,
        hidden,
        selected_bg,
        selected_fg,
        cursor_bg,
        cursor_fg,
        marked,
        header,
        header_bg,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Copy of the real wal output on the dev machine (dark, muted palette).
    const WAL_JSON: &str = r##"{
    "checksum": "450af13157ecd014aa0ca4ceeac21099",
    "wallpaper": "/home/user/Pictures/wallpapers/wall012.png",
    "alpha": "100",

    "special": {
        "background": "#0d0d20",
        "foreground": "#c2c2c7",
        "cursor": "#c2c2c7"
    },
    "colors": {
        "color0": "#0d0d20",
        "color1": "#5F73A1",
        "color2": "#6679A7",
        "color3": "#906E8D",
        "color4": "#AC7891",
        "color5": "#877CA1",
        "color6": "#C27F94",
        "color7": "#c2c2c7",
        "color8": "#5d5d71",
        "color9": "#5F73A1",
        "color10": "#6679A7",
        "color11": "#906E8D",
        "color12": "#AC7891",
        "color13": "#877CA1",
        "color14": "#C27F94",
        "color15": "#c2c2c7"
    }
}"##;

    const WAL_COLORS: &str = "#0d0d20\n#5F73A1\n#6679A7\n#906E8D\n#AC7891\n#877CA1\n#C27F94\n#c2c2c7\n#5d5d71\n#5F73A1\n#6679A7\n#906E8D\n#AC7891\n#877CA1\n#C27F94\n#c2c2c7\n";

    /// A light palette (pywal -l style).
    const LIGHT_COLORS: &str = "#f4f1ea\n#a33b3b\n#3b7a3b\n#9a7a20\n#3b5ea3\n#7a3b8a\n#2a8a8a\n#3a3a3a\n#8a8a8a\n#a33b3b\n#3b7a3b\n#9a7a20\n#3b5ea3\n#7a3b8a\n#2a8a8a\n#202020\n";

    fn rgb(r: u8, g: u8, b: u8) -> Color32 {
        Color32::from_rgb(r, g, b)
    }

    #[test]
    fn hex_variants() {
        assert_eq!(parse_hex("#0d0d20"), Some(rgb(0x0d, 0x0d, 0x20)));
        assert_eq!(parse_hex("AC7891"), Some(rgb(0xac, 0x78, 0x91)));
        assert_eq!(parse_hex("  #fff "), Some(rgb(255, 255, 255)));
        assert_eq!(parse_hex("#a1b2c3ff"), Some(rgb(0xa1, 0xb2, 0xc3)));
    }

    #[test]
    fn hex_rejects_garbage() {
        for bad in [
            "",
            "#",
            "#12345",
            "#gggggg",
            "zzzzzz",
            "#1234567",
            "#ÿÿÿ",
            "rgb(1,2,3)",
        ] {
            assert_eq!(parse_hex(bad), None, "{bad:?}");
        }
    }

    #[test]
    fn parse_real_json() {
        let p = parse_wal_json(WAL_JSON).unwrap();
        assert_eq!(p.background, rgb(0x0d, 0x0d, 0x20));
        assert_eq!(p.foreground, rgb(0xc2, 0xc2, 0xc7));
        assert_eq!(p.cursor, rgb(0xc2, 0xc2, 0xc7));
        assert_eq!(p.colors[4], rgb(0xac, 0x78, 0x91));
        assert_eq!(p.colors[8], rgb(0x5d, 0x5d, 0x71));
    }

    #[test]
    fn json_without_special_falls_back() {
        let s = WAL_JSON.replace("\"special\"", "\"other\"");
        let p = parse_wal_json(&s).unwrap();
        assert_eq!(p.background, p.colors[0]);
        assert_eq!(p.foreground, p.colors[15]);
        assert_eq!(p.cursor, p.foreground);
    }

    #[test]
    fn json_bad_input() {
        assert!(parse_wal_json("").is_none());
        assert!(parse_wal_json("not json").is_none());
        assert!(parse_wal_json("{}").is_none());
        assert!(parse_wal_json(&WAL_JSON.replace("\"color9\"", "\"colorX\"")).is_none());
        assert!(parse_wal_json(&WAL_JSON.replace("#877CA1", "#nothex")).is_none());
        assert!(parse_wal_json(r#"{"colors": {"color0": 5}}"#).is_none());
    }

    #[test]
    fn parse_real_colors_file() {
        let p = parse_wal_colors(WAL_COLORS).unwrap();
        assert_eq!(p, parse_wal_json(WAL_JSON).unwrap());
    }

    #[test]
    fn colors_file_tolerates_blank_lines_and_crlf() {
        let s = WAL_COLORS.replace('\n', "\r\n\n");
        assert!(parse_wal_colors(&s).is_some());
    }

    #[test]
    fn colors_file_bad_input() {
        assert!(parse_wal_colors("").is_none());
        let short: String = WAL_COLORS
            .lines()
            .take(15)
            .map(|l| format!("{l}\n"))
            .collect();
        assert!(parse_wal_colors(&short).is_none());
        assert!(parse_wal_colors(&WAL_COLORS.replace("#906E8D", "oops")).is_none());
    }

    #[test]
    fn load_wal_json_then_colors_fallback() {
        let dir = tempfile::tempdir().unwrap();
        let json = dir.path().join("colors.json");
        let plain = dir.path().join("colors");

        assert!(load_wal(Some(&json)).is_none());
        assert!(wal_mtime(Some(&json)).is_none());

        std::fs::write(&plain, LIGHT_COLORS).unwrap();
        let p = load_wal(Some(&json)).unwrap();
        assert_eq!(p.background, rgb(0xf4, 0xf1, 0xea));
        assert!(wal_mtime(Some(&json)).is_some());

        std::fs::write(&json, WAL_JSON).unwrap();
        assert_eq!(
            load_wal(Some(&json)).unwrap().background,
            rgb(0x0d, 0x0d, 0x20)
        );

        // A broken json falls through to the plain file.
        std::fs::write(&json, "{ broken").unwrap();
        assert_eq!(
            load_wal(Some(&json)).unwrap().background,
            rgb(0xf4, 0xf1, 0xea)
        );
    }

    #[test]
    fn load_wal_explicit_plain_file() {
        let dir = tempfile::tempdir().unwrap();
        let f = dir.path().join("mytheme.txt");
        std::fs::write(&f, WAL_COLORS).unwrap();
        assert!(load_wal(Some(&f)).is_some());
        let j = dir.path().join("mytheme.json");
        std::fs::write(&j, WAL_JSON).unwrap();
        assert!(load_wal(Some(&j)).is_some());
    }

    #[test]
    fn contrast_math() {
        assert!((contrast(Color32::WHITE, Color32::BLACK) - 21.0).abs() < 0.01);
        assert!((contrast(rgb(1, 2, 3), rgb(1, 2, 3)) - 1.0).abs() < 1e-6);
        assert_eq!(blend(Color32::BLACK, Color32::WHITE, 0.0), Color32::BLACK);
        assert_eq!(blend(Color32::BLACK, Color32::WHITE, 1.0), Color32::WHITE);
        assert_eq!(
            blend(Color32::BLACK, Color32::WHITE, 0.5),
            Color32::from_gray(128)
        );
    }

    #[test]
    fn ensure_contrast_fixes_low_contrast_and_keeps_good() {
        let bg = rgb(0x0d, 0x0d, 0x20);
        let good = rgb(0xc2, 0xc2, 0xc7);
        assert_eq!(ensure_contrast(good, bg, 4.5), good);
        let muddy = rgb(0x30, 0x30, 0x40);
        let fixed = ensure_contrast(muddy, bg, 4.5);
        assert!(contrast(fixed, bg) >= 4.5);
        assert!(luminance(fixed) > luminance(muddy));

        let light = rgb(0xf4, 0xf1, 0xea);
        let fixed = ensure_contrast(rgb(0xe0, 0xe0, 0xe0), light, 4.5);
        assert!(contrast(fixed, light) >= 4.5);
        assert!(luminance(fixed) < 0.3);

        // Mid gray: 7:1 is reachable only with black.
        let mid = Color32::from_gray(128);
        let fixed = ensure_contrast(Color32::from_gray(140), mid, 5.0);
        assert!(contrast(fixed, mid) >= 5.0);
    }

    #[test]
    fn visuals_none_follow_system() {
        assert!(visuals(None, true).dark_mode);
        assert!(!visuals(None, false).dark_mode);
    }

    fn assert_readable(v: &egui::Visuals) {
        let bg = v.panel_fill;
        assert!(contrast(v.text_color(), bg) >= 4.5, "text");
        let w = &v.widgets;
        for (name, wv) in [
            ("inactive", &w.inactive),
            ("hovered", &w.hovered),
            ("active", &w.active),
            ("open", &w.open),
        ] {
            assert!(
                contrast(wv.fg_stroke.color, wv.bg_fill) >= 4.5,
                "{name} bg_fill"
            );
            assert!(
                contrast(wv.fg_stroke.color, wv.weak_bg_fill) >= 4.5,
                "{name} weak"
            );
        }
        assert!(
            contrast(v.selection.stroke.color, v.selection.bg_fill) >= 4.5,
            "selection"
        );
        assert!(contrast(v.hyperlink_color, bg) >= 4.5, "hyperlink");
        assert_ne!(v.selection.bg_fill, bg);
        assert_ne!(w.hovered.weak_bg_fill, w.inactive.weak_bg_fill);
    }

    #[test]
    fn visuals_from_real_dark_palette() {
        let p = parse_wal_json(WAL_JSON).unwrap();
        // Background wins over the system hint.
        let v = visuals(Some(&p), false);
        assert!(v.dark_mode);
        assert_eq!(v.panel_fill, p.background);
        assert_eq!(v.window_fill, p.background);
        assert_readable(&v);
        // Hover fills are lighter than the background on a dark theme.
        assert!(luminance(v.widgets.hovered.bg_fill) > luminance(p.background));
    }

    #[test]
    fn visuals_from_light_palette() {
        let p = parse_wal_colors(LIGHT_COLORS).unwrap();
        let v = visuals(Some(&p), true);
        assert!(!v.dark_mode);
        assert_readable(&v);
        assert!(luminance(v.widgets.hovered.bg_fill) < luminance(p.background));
    }

    #[test]
    fn visuals_rescue_unreadable_palette() {
        // Foreground nearly equal to background.
        let mut p = parse_wal_json(WAL_JSON).unwrap();
        p.foreground = rgb(0x15, 0x15, 0x28);
        p.colors = [p.background; 16];
        let v = visuals(Some(&p), true);
        assert_readable(&v);
        let pc = pane_colors(Some(&p), &v);
        assert_pane_readable(&pc, &v);
    }

    fn assert_pane_readable(pc: &PaneColors, v: &egui::Visuals) {
        let bg = v.panel_fill;
        for (name, c) in [
            ("dir", pc.dir),
            ("file", pc.file),
            ("exec", pc.exec),
            ("link", pc.link),
            ("marked", pc.marked),
        ] {
            assert!(contrast(c, bg) >= 4.5, "{name}");
        }
        assert!(contrast(pc.hidden, bg) >= 2.5, "hidden");
        assert!(contrast(pc.selected_fg, pc.selected_bg) >= 4.5, "selected");
        assert!(contrast(pc.cursor_fg, pc.cursor_bg) >= 4.5, "cursor");
        assert!(contrast(pc.header, pc.header_bg) >= 4.5, "header");
    }

    #[test]
    fn pane_colors_all_modes() {
        let dark = parse_wal_json(WAL_JSON).unwrap();
        let light = parse_wal_colors(LIGHT_COLORS).unwrap();
        for (p, sys) in [
            (Some(&dark), true),
            (Some(&light), true),
            (None, true),
            (None, false),
        ] {
            let v = visuals(p, sys);
            let pc = pane_colors(p, &v);
            assert_pane_readable(&pc, &v);
            assert!(distance(pc.dir, pc.file) > 20.0, "dir vs file");
            assert!(distance(pc.marked, pc.dir) > 20.0, "marked vs dir");
            assert_ne!(pc.selected_bg, v.panel_fill);
        }
    }

    #[test]
    fn hue_and_saturation() {
        assert_eq!(saturation(Color32::from_gray(80)), 0.0);
        assert!((hue(rgb(255, 0, 0)) - 0.0).abs() < 1e-3);
        assert!((hue(rgb(0, 255, 0)) - 120.0).abs() < 1e-3);
        assert!((hue(rgb(0, 0, 255)) - 240.0).abs() < 1e-3);
    }
}
