use crate::tui::theme::TuiTheme;
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};

pub(crate) fn display_width(s: &str) -> usize {
    Span::raw(s).width()
}

/// Keep the trailing suffix of `s` that fits within `max_cols` terminal cells.
pub(crate) fn tail_fitting_width(s: &str, max_cols: usize) -> String {
    if max_cols == 0 || display_width(s) <= max_cols {
        return s.to_string();
    }
    let mut kept: Vec<char> = Vec::new();
    let mut used = 0usize;
    for ch in s.chars().rev() {
        let mut buf = [0u8; 4];
        let w = display_width(ch.encode_utf8(&mut buf));
        if used + w > max_cols {
            break;
        }
        kept.push(ch);
        used += w;
    }
    kept.into_iter().rev().collect()
}

/// Estimate rendered visual rows of `lines` when wrapped at `width` cells.
pub(crate) fn wrapped_line_count(lines: &[Line<'_>], width: u16) -> usize {
    let max_w = width as usize;
    if max_w == 0 {
        return 0;
    }
    let mut total = 0usize;
    for line in lines {
        let raw_w = line.width();
        if raw_w <= max_w {
            total += 1;
            continue;
        }
        // Reconstruct text to simulate whitespace word-wrap conservatively.
        let mut text = String::new();
        for span in &line.spans {
            text.push_str(span.content.as_ref());
        }
        let mut rows = 1usize;
        let mut col = 0usize;
        let mut token = String::new();
        let mut in_ws = false;
        let flush = |tok: &str, col: &mut usize, rows: &mut usize| {
            let tw = display_width(tok);
            if tw == 0 {
                return;
            }
            if *col > 0 && *col + tw > max_w {
                *rows += 1;
                *col = 0;
            }
            if tw <= max_w {
                *col += tw;
            } else {
                // Single token wider than viewport wraps character by character.
                for ch in tok.chars() {
                    let mut buf = [0u8; 4];
                    let cw = display_width(ch.encode_utf8(&mut buf));
                    if *col > 0 && *col + cw > max_w {
                        *rows += 1;
                        *col = 0;
                    }
                    *col += cw;
                }
            }
        };
        for ch in text.chars() {
            let ws = ch.is_whitespace();
            if !token.is_empty() && ws != in_ws {
                flush(&token, &mut col, &mut rows);
                token.clear();
            }
            in_ws = ws;
            token.push(ch);
        }
        if !token.is_empty() {
            flush(&token, &mut col, &mut rows);
        }
        total += rows;
    }
    total
}

pub(crate) fn truncate_to_width(s: &str, max_cols: usize) -> String {
    if max_cols == 0 {
        return String::new();
    }
    if display_width(s) <= max_cols {
        return s.to_string();
    }
    let mut out = String::new();
    let mut used = 0usize;
    for ch in s.chars() {
        let mut buf = [0u8; 4];
        let w = display_width(ch.encode_utf8(&mut buf));
        if used + w > max_cols.saturating_sub(1) {
            out.push('…');
            break;
        }
        out.push(ch);
        used += w;
    }
    out
}

pub(crate) fn pad_to_width(s: &str, target: usize) -> String {
    let trimmed = truncate_to_width(s, target);
    let w = display_width(&trimmed);
    if w >= target {
        trimmed
    } else {
        format!("{trimmed}{}", " ".repeat(target - w))
    }
}

pub(crate) fn fit_spans(line: &mut Line<'static>, mut width: usize) {
    if line.width() <= width {
        return;
    }
    for (i, span) in line.spans.iter_mut().enumerate() {
        if span.width() >= width {
            span.content = truncate_to_width(&span.content, width).into();
            line.spans.truncate(i + 1);
            break;
        }
        width -= span.width();
    }
}

pub(crate) fn kv(key: &str, val: &str, p: TuiTheme) -> Line<'static> {
    Line::from(vec![
        Span::styled(format!("{key:<16} "), Style::default().fg(p.fg_muted)),
        Span::styled(val.to_string(), Style::default().fg(p.fg_bright)),
    ])
}

pub(crate) fn section_heading(title: &str, p: TuiTheme) -> Line<'static> {
    Line::from(Span::styled(
        title.to_string(),
        Style::default()
            .fg(p.fg_bright)
            .add_modifier(Modifier::BOLD),
    ))
}

pub(crate) fn key_hints<'a>(
    width: usize,
    p: TuiTheme,
    pairs: &[(&'a str, &str)],
    right_pairs: &[(&'a str, &str)],
) -> Line<'a> {
    let pair_width = |key: &str, desc: &str| display_width(key) + 1 + display_width(desc);
    let right_w: usize = if right_pairs.is_empty() {
        0
    } else {
        right_pairs
            .iter()
            .map(|(k, d)| pair_width(k, d))
            .sum::<usize>()
            + 3 * right_pairs.len().saturating_sub(1)
    };
    let right_margin = 2usize;
    let show_right = !right_pairs.is_empty() && width >= right_w + right_margin + 2;
    let left_budget = if show_right {
        width.saturating_sub(right_w + right_margin + 3)
    } else {
        width.saturating_sub(2)
    };

    let key_style = Style::default().fg(p.fg_bright);
    let desc_style = Style::default().fg(p.fg_muted);

    let mut spans = vec![Span::raw("  ")];
    let mut used = 2usize;
    let mut first = true;
    for (key, desc) in pairs {
        let sep_w = if first { 0 } else { 3 };
        let pw = pair_width(key, desc);
        if used + sep_w + pw > left_budget {
            break;
        }
        if !first {
            spans.push(Span::raw("   "));
            used += 3;
        }
        spans.push(Span::styled(*key, key_style));
        spans.push(Span::styled(format!(" {desc}"), desc_style));
        used += pw;
        first = false;
    }

    if show_right {
        let pad = width.saturating_sub(used + right_w + right_margin);
        spans.push(Span::raw(" ".repeat(pad)));
        for (i, (key, desc)) in right_pairs.iter().enumerate() {
            if i > 0 {
                spans.push(Span::raw("   "));
            }
            spans.push(Span::styled(*key, key_style));
            spans.push(Span::styled(format!(" {desc}"), desc_style));
        }
        spans.push(Span::raw("  "));
    }
    Line::from(spans)
}

// For editable inspectors; existing read-only pages retain their own masking policy.
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) fn masked_text(text: &str, masked: bool) -> String {
    if masked {
        "[hidden]".to_owned()
    } else {
        text.replace(char::is_control, "")
    }
}

#[cfg_attr(not(test), allow(dead_code))]
pub(crate) fn kv_tail(key: &str, val: &str, p: TuiTheme, width: usize) -> Line<'static> {
    // A standard key occupies 16 cells plus a space. Leave room for the ellipsis.
    if width > 18 && display_width(val) > width - 17 {
        kv(key, &format!("…{}", tail_fitting_width(val, width - 18)), p)
    } else {
        kv(key, val, p)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn masked_text_hides_or_strips_controls() {
        let text = "a\t中\r\nb\u{1b}\u{7f}\u{85} c";
        assert_eq!(masked_text(text, true), "[hidden]");
        assert_eq!(masked_text("", true), "[hidden]");
        assert_eq!(masked_text(text, false), "a中b c");
    }

    #[test]
    fn kv_tail_keeps_the_end_of_deep_paths_in_display_cells() {
        let p = TuiTheme::default();
        let path = "/a/very/deep/path/目录/file";
        let line = kv_tail("Path", path, p, 27);
        assert_eq!(line, kv("Path", "…目录/file", p));
        assert_eq!(line.width(), 27);
        assert_eq!(kv_tail("Path", path, p, 19), kv("Path", "…e", p));
    }

    #[test]
    fn kv_tail_preserves_exact_fits_and_narrow_wrapping() {
        let p = TuiTheme::default();
        for width in [0, 17, 18, 21, 22] {
            assert_eq!(kv_tail("Path", "目录", p, width), kv("Path", "目录", p));
        }
    }
}
