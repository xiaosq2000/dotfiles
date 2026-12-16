use crate::model::ThemeSpec;
use ratatui::style::Color;

#[derive(Debug, Clone, Copy)]
pub struct TuiTheme {
    pub bg: Color,
    pub surface: Color,
    pub fg: Color,
    pub fg_bright: Color,
    pub fg_muted: Color,
    pub rule: Color,
    pub primary: Color,
    pub accent: Color,
    pub info: Color,
    pub vcs: Color,
    pub warn: Color,
    pub error: Color,
    pub ok: Color,
}

impl Default for TuiTheme {
    fn default() -> Self {
        // Rosé Pine dark fallback
        Self {
            bg: Color::Rgb(0x19, 0x17, 0x24),
            surface: Color::Rgb(0x26, 0x23, 0x3a),
            fg: Color::Rgb(0x90, 0x8c, 0xaa),
            fg_bright: Color::Rgb(0xe0, 0xde, 0xf4),
            fg_muted: Color::Rgb(0x73, 0x70, 0x8a),
            rule: Color::Rgb(0x40, 0x3d, 0x52),
            primary: Color::Rgb(0xc4, 0xa7, 0xe7),
            accent: Color::Rgb(0xeb, 0xbc, 0xba),
            info: Color::Rgb(0x31, 0x74, 0x8f),
            vcs: Color::Rgb(0x9c, 0xcf, 0xd8),
            warn: Color::Rgb(0xf6, 0xc1, 0x77),
            error: Color::Rgb(0xeb, 0x6f, 0x92),
            ok: Color::Rgb(0x9c, 0xcf, 0xd8),
        }
    }
}

pub fn parse_hex(s: &str) -> Option<Color> {
    let hex = s.trim().strip_prefix('#')?;
    if hex.len() != 6 || !hex.is_ascii() {
        return None;
    }
    let r = u8::from_str_radix(&hex[0..2], 16).ok()?;
    let g = u8::from_str_radix(&hex[2..4], 16).ok()?;
    let b = u8::from_str_radix(&hex[4..6], 16).ok()?;
    Some(Color::Rgb(r, g, b))
}

fn to_rgb(c: Color) -> Option<(u8, u8, u8)> {
    match c {
        Color::Rgb(r, g, b) => Some((r, g, b)),
        _ => None,
    }
}

fn blend_rgb(a: (u8, u8, u8), b: (u8, u8, u8), t: f64) -> (u8, u8, u8) {
    let mix = |x: u8, y: u8| -> u8 {
        ((f64::from(x) * t) + (f64::from(y) * (1.0 - t)))
            .round()
            .clamp(0.0, 255.0) as u8
    };
    (mix(a.0, b.0), mix(a.1, b.1), mix(a.2, b.2))
}

fn relative_luminance(rgb: (u8, u8, u8)) -> f64 {
    let linear = |c: u8| -> f64 {
        let s = f64::from(c) / 255.0;
        if s <= 0.03928 {
            s / 12.92
        } else {
            ((s + 0.055) / 1.055).powf(2.4)
        }
    };
    0.2126 * linear(rgb.0) + 0.7152 * linear(rgb.1) + 0.0722 * linear(rgb.2)
}

fn contrast_ratio(a: (u8, u8, u8), b: (u8, u8, u8)) -> f64 {
    let la = relative_luminance(a);
    let lb = relative_luminance(b);
    let (hi, lo) = if la >= lb { (la, lb) } else { (lb, la) };
    (hi + 0.05) / (lo + 0.05)
}

fn blend_until(
    fg: (u8, u8, u8),
    bg: (u8, u8, u8),
    meets: impl Fn((u8, u8, u8)) -> bool,
) -> (u8, u8, u8) {
    let mut lo = 0.0_f64;
    let mut hi = 1.0_f64;
    for _ in 0..14 {
        let mid = (lo + hi) * 0.5;
        if !meets(blend_rgb(fg, bg, mid)) {
            lo = mid;
        } else {
            hi = mid;
        }
    }
    blend_rgb(fg, bg, hi)
}

/// Derive a monotonic 4-step visual hierarchy (`fg_bright > fg > fg_muted > rule`)
/// so both Rosé Pine (low-contrast border on Dawn) and Catppuccin (`fg == fgPlus`)
/// render with crisp, calm typography on dark and light terminals alike.
fn derive_hierarchy(
    bg: Color,
    surface: Color,
    raw_fg: Color,
    fg_bright: Color,
    raw_border: Color,
) -> (Color, Color, Color) {
    let (Some(bg_rgb), Some(raw_fg_rgb), Some(bright_rgb), Some(border_rgb)) = (
        to_rgb(bg),
        to_rgb(raw_fg),
        to_rgb(fg_bright),
        to_rgb(raw_border),
    ) else {
        return (raw_fg, raw_fg, raw_border);
    };

    let is_light = relative_luminance(bg_rgb) > 0.5;

    // 1. Secondary body foreground: step down cleanly when scheme sets fg == fgPlus.
    let fg_rgb = if contrast_ratio(raw_fg_rgb, bright_rgb) < 1.15 {
        let factor = if is_light { 0.78 } else { 0.72 };
        blend_rgb(bright_rgb, bg_rgb, factor)
    } else {
        raw_fg_rgb
    };

    // 2. Tertiary muted foreground: readable (~2.9–4.5:1) yet clearly quieter than `fg`.
    let border_c = contrast_ratio(border_rgb, bg_rgb);
    let floor = if is_light { 2.9 } else { 3.0 };
    let surface_rgb = to_rgb(surface).unwrap_or(bg_rgb);
    let readable =
        |rgb| contrast_ratio(rgb, bg_rgb) >= floor && contrast_ratio(rgb, surface_rgb) >= 2.45;
    let candidate = blend_rgb(fg_rgb, bg_rgb, 0.76);
    let muted_rgb =
        if readable(border_rgb) && border_c <= 4.5 && contrast_ratio(border_rgb, fg_rgb) >= 1.25 {
            border_rgb
        } else if readable(candidate) {
            candidate
        } else {
            blend_until(bright_rgb, bg_rgb, readable)
        };

    // 3. Dedicated hairline rule: quiet structural line (~1.55:1 light, ~1.8:1 dark).
    let rule_rgb = if (1.40..=2.10).contains(&border_c) {
        border_rgb
    } else {
        let target = if is_light { 1.55 } else { 1.80 };
        blend_until(bright_rgb, bg_rgb, |rgb| {
            contrast_ratio(rgb, bg_rgb) >= target
        })
    };

    (
        Color::Rgb(fg_rgb.0, fg_rgb.1, fg_rgb.2),
        Color::Rgb(muted_rgb.0, muted_rgb.1, muted_rgb.2),
        Color::Rgb(rule_rgb.0, rule_rgb.1, rule_rgb.2),
    )
}

impl TuiTheme {
    pub fn from_spec(spec: &ThemeSpec) -> Self {
        let fb = Self::default();
        let bg = parse_hex(&spec.fzf.bg).unwrap_or(fb.bg);
        let raw_fg = parse_hex(&spec.fzf.fg).unwrap_or(fb.fg);
        let fg_bright = parse_hex(&spec.fzf.fg_plus).unwrap_or(fb.fg_bright);
        let surface = parse_hex(&spec.fzf.bg_plus)
            .or_else(|| parse_hex(&spec.starship.surface))
            .unwrap_or(fb.surface);
        let raw_border = parse_hex(&spec.fzf.border).unwrap_or(fb.rule);
        let (fg, fg_muted, rule) = derive_hierarchy(bg, surface, raw_fg, fg_bright, raw_border);

        let ok = parse_hex(&spec.starship.vcs)
            .or_else(|| parse_hex(&spec.fzf.info))
            .unwrap_or(fb.ok);
        Self {
            bg,
            surface,
            fg,
            fg_bright,
            fg_muted,
            rule,
            primary: parse_hex(&spec.starship.primary)
                .or_else(|| parse_hex(&spec.fzf.pointer))
                .unwrap_or(fb.primary),
            accent: parse_hex(&spec.starship.accent)
                .or_else(|| parse_hex(&spec.fzf.hl))
                .unwrap_or(fb.accent),
            info: parse_hex(&spec.starship.lang)
                .or_else(|| parse_hex(&spec.fzf.header))
                .unwrap_or(fb.info),
            vcs: parse_hex(&spec.starship.vcs)
                .or_else(|| parse_hex(&spec.fzf.info))
                .unwrap_or(fb.vcs),
            warn: parse_hex(&spec.starship.warn)
                .or_else(|| parse_hex(&spec.fzf.spinner))
                .unwrap_or(fb.warn),
            error: parse_hex(&spec.starship.error)
                .or_else(|| parse_hex(&spec.fzf.marker))
                .unwrap_or(fb.error),
            ok,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{FzfPalette, StarshipPalette, ThemeSpec};

    fn make_spec(
        appearance: &str,
        bg: &str,
        surface: &str,
        fg: &str,
        fg_plus: &str,
        border: &str,
    ) -> ThemeSpec {
        ThemeSpec {
            scheme: "test".to_string(),
            description: "test".to_string(),
            appearance: appearance.to_string(),
            starship: StarshipPalette {
                surface: surface.to_string(),
                error: "#eb6f92".to_string(),
                warn: "#f6c177".to_string(),
                accent: "#ebbcba".to_string(),
                lang: "#31748f".to_string(),
                vcs: "#9ccfd8".to_string(),
                primary: "#c4a7e7".to_string(),
            },
            fzf: FzfPalette {
                fg: fg.to_string(),
                bg: bg.to_string(),
                hl: "#ebbcba".to_string(),
                fg_plus: fg_plus.to_string(),
                bg_plus: surface.to_string(),
                border: border.to_string(),
                header: "#31748f".to_string(),
                spinner: "#f6c177".to_string(),
                info: "#9ccfd8".to_string(),
                pointer: "#c4a7e7".to_string(),
                marker: "#eb6f92".to_string(),
                prompt: fg.to_string(),
            },
        }
    }

    #[test]
    fn derived_palette_maintains_monotonic_contrast_across_all_repo_themes() {
        let cases = [
            ("rose-pine", "dark", "#191724", "#26233a", "#908caa", "#e0def4", "#403d52"),
            ("rose-pine-moon", "dark", "#232136", "#393552", "#908caa", "#e0def4", "#44415a"),
            ("rose-pine-dawn", "light", "#faf4ed", "#f2e9e1", "#797593", "#575279", "#dfdad9"),
            ("catppuccin-mocha", "dark", "#1e1e2e", "#313244", "#cdd6f4", "#cdd6f4", "#6c7086"),
            ("catppuccin-macchiato", "dark", "#24273a", "#363a4f", "#cad3f5", "#cad3f5", "#6e738d"),
            ("catppuccin-frappe", "dark", "#303446", "#414559", "#c6d0f5", "#c6d0f5", "#737994"),
            ("catppuccin-latte", "light", "#eff1f5", "#ccd0da", "#4c4f69", "#4c4f69", "#9ca0b0"),
        ];

        for (name, app, bg, surf, fg, fgp, brd) in cases {
            let t = TuiTheme::from_spec(&make_spec(app, bg, surf, fg, fgp, brd));
            let bg_rgb = to_rgb(t.bg).unwrap();
            let c_bright = contrast_ratio(to_rgb(t.fg_bright).unwrap(), bg_rgb);
            let c_fg = contrast_ratio(to_rgb(t.fg).unwrap(), bg_rgb);
            let c_muted = contrast_ratio(to_rgb(t.fg_muted).unwrap(), bg_rgb);
            let on_surface =
                contrast_ratio(to_rgb(t.fg_muted).unwrap(), to_rgb(t.surface).unwrap());
            assert!(
                on_surface >= 2.45,
                "{name}: muted on surface {on_surface:.2}"
            );
            let c_rule = contrast_ratio(to_rgb(t.rule).unwrap(), bg_rgb);

            assert!(
                c_bright > c_fg && c_fg > c_muted && c_muted > c_rule,
                "{name}: expected monotonic contrast bright({c_bright:.2}) > fg({c_fg:.2}) > muted({c_muted:.2}) > rule({c_rule:.2})"
            );
            assert!(
                c_muted >= if app == "light" { 2.9 } else { 3.0 },
                "{name}: fg_muted contrast too low ({c_muted:.2})"
            );
            assert!(
                (1.4..=2.1).contains(&c_rule),
                "{name}: rule contrast out of hairline band ({c_rule:.2})"
            );
        }
    }
}
