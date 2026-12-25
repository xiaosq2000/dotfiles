//! Focus and rendering for editable inspectors. The owner handles activation
//! (Enter/Space while focused) and decides how to persist a changed row.

use super::text::{display_width, tail_fitting_width, truncate_to_width};
use crate::tui::theme::TuiTheme;
use crossterm::event::KeyCode;
use ratatui::style::Stylize;
use ratatui::text::{Line, Span};

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) struct FocusList {
    pub focused: bool,
    pub index: usize,
}

#[cfg_attr(not(test), allow(dead_code))]
impl FocusList {
    pub(crate) fn enter(&mut self) {
        self.focused = true;
    }

    pub(crate) fn leave(&mut self) {
        self.focused = false;
    }

    pub(crate) fn clamp(&mut self, len: usize) {
        self.index = self.index.min(len.saturating_sub(1));
    }

    pub(crate) fn move_down(&mut self, len: usize) {
        self.index = self.index.saturating_add(1);
        self.clamp(len);
    }

    pub(crate) fn move_up(&mut self) {
        self.index = self.index.saturating_sub(1);
    }

    pub(crate) fn handle_nav(&mut self, code: KeyCode, len: usize) -> bool {
        match (self.focused, code) {
            (false, KeyCode::Enter | KeyCode::Char(' ' | ']')) => self.enter(),
            (true, KeyCode::Esc | KeyCode::Char('[')) => self.leave(),
            (true, KeyCode::Char('j') | KeyCode::Down) => self.move_down(len),
            (true, KeyCode::Char('k') | KeyCode::Up) => self.move_up(),
            _ => return false,
        }
        self.clamp(len);
        true
    }
}

#[cfg_attr(not(test), allow(dead_code))]
pub(crate) struct CheckRow<'a> {
    pub label: &'a str,
    pub detail: &'a str,
    pub checked: bool,
    pub warning: Option<&'a str>,
    pub tail_truncate_detail: bool,
}

#[cfg_attr(not(test), allow(dead_code))]
pub(crate) fn render_check_row(
    row: &CheckRow<'_>,
    selected: bool,
    width: usize,
    p: TuiTheme,
) -> Line<'static> {
    let mark = if row.checked { "[x]" } else { "[ ]" };
    let mut line = Line::from(Span::styled(
        truncate_to_width(mark, width),
        if row.checked { p.ok } else { p.fg_muted },
    ));
    if selected {
        line = line.bg(p.surface);
    }
    // Reserve the warning before fitting detail so a long path cannot hide it.
    let warning = row.warning.filter(|s| !s.is_empty()).unwrap_or_default();
    let warning_width = if warning.is_empty() {
        0
    } else {
        display_width(warning) + 1
    };
    let label_width = width.saturating_sub(4 + warning_width);
    if label_width > 0 {
        line.push_span(Span::styled(
            format!(" {}", truncate_to_width(row.label, label_width)),
            p.fg_bright,
        ));
    }
    let available = width.saturating_sub(line.width() + warning_width + 1);
    if available > 0 && !row.detail.is_empty() {
        let detail =
            if row.tail_truncate_detail && display_width(row.detail) > available && available > 1 {
                format!("…{}", tail_fitting_width(row.detail, available - 1))
            } else {
                truncate_to_width(row.detail, available)
            };
        line.push_span(Span::styled(format!(" {detail}"), p.fg_muted));
    }
    let remaining = width.saturating_sub(line.width() + 1);
    if remaining > 0 && !warning.is_empty() {
        line.push_span(Span::styled(
            format!(" {}", truncate_to_width(warning, remaining)),
            p.warn,
        ));
    }
    line
}

#[cfg_attr(not(test), allow(dead_code))]
pub(crate) fn clamp_scroll_to_row(scroll: &mut u16, row_idx: usize, viewport_height: u16) {
    if viewport_height == 0 {
        return;
    }
    let row = u16::try_from(row_idx).unwrap_or(u16::MAX);
    *scroll = (*scroll).clamp(row.saturating_sub(viewport_height - 1), row);
}

#[cfg(test)]
mod tests {
    use super::*;
    use KeyCode::{Char, Down, Enter, Esc, Up};

    #[test]
    fn focus_navigation_leaves_activation_to_the_owner() {
        let mut list = FocusList::default();
        for key in [Char('j'), Down, Char('k'), Up, Esc, Char('[')] {
            assert!(!list.handle_nav(key, 3));
        }
        for key in [Enter, Char(' '), Char(']')] {
            assert!(list.handle_nav(key, 3));
            assert!(list.focused);
            assert!(!list.handle_nav(Enter, 3));
            assert!(!list.handle_nav(Char(' '), 3));
            assert!(list.handle_nav(Esc, 3));
            assert!(!list.focused);
        }
        list.enter();
        for (key, index) in [
            (Down, 1),
            (Char('j'), 2),
            (Down, 2),
            (Up, 1),
            (Char('k'), 0),
            (Up, 0),
        ] {
            assert!(list.handle_nav(key, 3));
            assert_eq!(list.index, index);
        }
        assert!(list.handle_nav(Char('['), 3));
        assert!(!list.focused);
    }

    #[test]
    fn focus_survives_reentry_and_clamps_to_changed_lengths() {
        let mut list = FocusList::default();
        list.enter();
        list.move_down(3);
        list.leave();
        list.enter();
        assert_eq!(list.index, 1);
        list.move_down(3);
        list.clamp(2);
        assert_eq!(list.index, 1);
        list.clamp(0);
        list.move_down(0);
        list.move_up();
        assert_eq!(list.index, 0);
    }

    #[test]
    fn row_shows_check_highlight_detail_and_warning() {
        let p = TuiTheme::default();
        let mut row = CheckRow {
            label: "Cache",
            detail: "shared",
            checked: true,
            warning: Some("review"),
            tail_truncate_detail: false,
        };
        let line = render_check_row(&row, true, 40, p);
        assert_eq!(line.to_string(), "[x] Cache shared review");
        assert_eq!(line.style.bg, Some(p.surface));
        assert_eq!(line.spans[2].style.fg, Some(p.fg_muted));
        assert_eq!(line.spans[3].style.fg, Some(p.warn));
        row.checked = false;
        row.detail = "";
        row.warning = None;
        let line = render_check_row(&row, false, 40, p);
        assert_eq!(line.to_string(), "[ ] Cache");
        assert_eq!(line.style.bg, None);
    }

    #[test]
    fn narrow_row_keeps_the_path_tail_and_warning_without_wrapping() {
        let p = TuiTheme::default();
        let row = CheckRow {
            label: "Dir",
            detail: "/long/path/目录",
            checked: false,
            warning: Some("!"),
            tail_truncate_detail: true,
        };
        assert_eq!(
            render_check_row(&row, false, 15, p).to_string(),
            "[ ] Dir …目录 !"
        );
        for width in 0..20 {
            assert!(render_check_row(&row, true, width, p).width() <= width);
        }
    }

    #[test]
    fn scrolling_only_moves_as_far_as_needed() {
        let mut scroll = 4;
        for (idx, height, expected) in [
            (6, 3, 4),
            (7, 3, 5),
            (1, 3, 1),
            (8, 1, 8),
            (5, 0, 8),
            (usize::MAX, 1, u16::MAX),
        ] {
            clamp_scroll_to_row(&mut scroll, idx, height);
            assert_eq!(scroll, expected);
        }
    }
}
