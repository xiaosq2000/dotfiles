use super::text::{
    display_width, fit_spans, kv, section_heading, tail_fitting_width, truncate_to_width,
    wrapped_line_count,
};
use crate::tui::app::{App, ClickTarget};
use crate::tui::cards::{CardRow, ControlCard, State};
use crate::tui::theme::TuiTheme;
use ratatui::Frame;
use ratatui::layout::{Constraint, Direction, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{List, ListItem, ListState, Paragraph, Wrap};

#[derive(Clone, Copy)]
pub(crate) struct RenderCtx {
    pub(crate) p: TuiTheme,
    pub(crate) canvas: Color,
}

impl RenderCtx {
    pub(crate) fn base_style(self) -> Style {
        Style::default().bg(self.canvas).fg(self.p.fg)
    }

    pub(crate) fn status_color(self, status: &str) -> Color {
        match status {
            "ok" | "on" => self.p.ok,
            "warn" => self.p.warn,
            "error" => self.p.error,
            "loading" | "off" => self.p.fg_muted,
            _ => self.p.fg,
        }
    }
}

/// Split main content into `(left_list, right_inspector)` with a subtle 1-cell hairline divider.
pub(crate) fn split_workspace(frame: &mut Frame, ctx: RenderCtx, area: Rect) -> (Rect, Rect) {
    if area.width == 0 || area.height == 0 {
        return (Rect::default(), Rect::default());
    }
    if area.width >= 78 {
        let left_w = ((area.width as usize * 42) / 100).min(48) as u16;
        let cols = Layout::default()
            .direction(Direction::Horizontal)
            .constraints([
                Constraint::Length(left_w),
                Constraint::Length(1),
                Constraint::Min(0),
            ])
            .split(area);

        // Single thin vertical divider between list and inspector.
        let bar_lines: Vec<Line> = (0..cols[1].height)
            .map(|_| Line::from(Span::styled("│", Style::default().fg(ctx.p.rule))))
            .collect();
        frame.render_widget(Paragraph::new(bar_lines).style(ctx.base_style()), cols[1]);

        let left = inset_horizontal(cols[0], 1, 1);
        let right = inset_horizontal(cols[2], 2, 1);
        (left, right)
    } else if area.height >= 3 {
        // Narrow split pane (e.g., Herdr vertical split): stack cleanly.
        let rows = Layout::default()
            .direction(Direction::Vertical)
            .constraints([
                Constraint::Percentage(44),
                Constraint::Length(1),
                Constraint::Min(0),
            ])
            .split(area);

        let rule = "─".repeat(rows[1].width as usize);
        frame.render_widget(
            Paragraph::new(Line::from(Span::styled(
                rule,
                Style::default().fg(ctx.p.rule),
            )))
            .style(ctx.base_style()),
            rows[1],
        );

        let top = inset_horizontal(rows[0], 1, 1);
        let bottom = inset_horizontal(rows[2], 1, 1);
        (top, bottom)
    } else {
        (inset_horizontal(area, 1, 1), Rect::default())
    }
}

pub(crate) fn inset_horizontal(rect: Rect, left: u16, right: u16) -> Rect {
    let total = left.saturating_add(right);
    if rect.width <= total {
        return rect;
    }
    Rect {
        x: rect.x + left,
        y: rect.y,
        width: rect.width - total,
        height: rect.height,
    }
}

/// Split a pane into `(header_row, body_area)` with 1-row quiet title header.
pub(crate) fn split_pane_header(area: Rect) -> (Rect, Rect) {
    if area.height == 0 {
        return (Rect::default(), Rect::default());
    }
    let hdr_h = if area.height >= 3 { 2 } else { 1 };
    let rows = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Length(hdr_h), Constraint::Min(0)])
        .split(area);
    (rows[0], rows[1])
}

pub(crate) fn render_pane_header(
    frame: &mut Frame,
    ctx: RenderCtx,
    area: Rect,
    title: &str,
    right_hint: impl Into<Line<'static>>,
) {
    if area.height == 0 || area.width == 0 {
        return;
    }
    let right_hint = right_hint.into();
    let title_w = display_width(title);
    let hint_w = right_hint.width();
    let avail = area.width as usize;

    let mut spans = vec![Span::styled(
        title.to_string(),
        Style::default()
            .fg(ctx.p.fg_bright)
            .add_modifier(Modifier::BOLD),
    )];
    if hint_w > 0 && avail > title_w + hint_w + 2 {
        spans.push(Span::raw(" ".repeat(avail - title_w - hint_w)));
        spans.extend(right_hint.spans.into_iter().map(|mut span| {
            span.style = Style::default().fg(ctx.p.fg_muted).patch(span.style);
            span
        }));
    }
    let header_area = Rect {
        x: area.x,
        y: area.y,
        width: area.width,
        height: 1,
    };
    frame.render_widget(
        Paragraph::new(Line::from(spans)).style(ctx.base_style()),
        header_area,
    );
}

pub(crate) fn split_filter_pane(area: Rect) -> [Rect; 3] {
    let header = area.height.min(2);
    let filter = area.height.saturating_sub(header).min(2);
    Layout::vertical([
        Constraint::Length(header),
        Constraint::Length(filter),
        Constraint::Min(0),
    ])
    .areas(area)
}

/// Scroll the query horizontally so the cursor and newest characters stay visible.
pub(crate) fn render_filter_bar(
    frame: &mut Frame,
    app: &App,
    ctx: RenderCtx,
    area: Rect,
    query: &str,
    placeholder: &str,
) {
    if area.width == 0 || area.height == 0 {
        return;
    }
    let p = ctx.p;
    let icon_prefix = format!(" {} ", app.glyphs.search);
    let prefix_w = display_width(&icon_prefix);
    let max_q = (area.width as usize).saturating_sub(prefix_w + 1);
    let filter_line = if app.filter_active {
        let visible_q = tail_fitting_width(query, max_q);
        Line::from(vec![
            Span::styled(
                icon_prefix,
                Style::default().fg(p.accent).add_modifier(Modifier::BOLD),
            ),
            Span::styled(visible_q, Style::default().fg(p.fg_bright)),
            Span::styled("▏", Style::default().fg(p.accent)),
        ])
    } else if !query.is_empty() {
        let hint = "  (Esc clear)";
        let q_budget = (area.width as usize).saturating_sub(prefix_w + display_width(hint));
        let visible_q = tail_fitting_width(query, q_budget.max(4));
        Line::from(vec![
            Span::styled(icon_prefix, Style::default().fg(p.vcs)),
            Span::styled(visible_q, Style::default().fg(p.fg_bright)),
            Span::styled(hint, Style::default().fg(p.fg)),
        ])
    } else {
        Line::from(vec![
            Span::styled(icon_prefix, Style::default().fg(p.fg_muted)),
            Span::styled(placeholder, Style::default().fg(p.fg_muted)),
        ])
    };
    frame.render_widget(
        Paragraph::new(filter_line).style(if app.filter_active {
            Style::default().bg(p.surface).fg(p.fg_bright)
        } else {
            ctx.base_style()
        }),
        Rect { height: 1, ..area },
    );
}

/// Keep the logical index separate from the visual index (which includes headings).
pub(crate) struct ListRow {
    index: Option<usize>,
    lines: Vec<Line<'static>>,
}

impl ListRow {
    pub(crate) fn message(text: &'static str) -> Self {
        Self {
            index: None,
            lines: vec![Line::raw(text)],
        }
    }
}

#[derive(Clone, Copy)]
pub(crate) struct ListLayout {
    width: usize,
    p: TuiTheme,
}

impl ListLayout {
    pub(crate) fn new(area: Rect, p: TuiTheme) -> Self {
        Self {
            width: area.width as usize,
            p,
        }
    }

    pub(crate) fn group_header(self, label: &str, top_gap: bool) -> ListRow {
        let prefix = format!("  {label} ");
        let rest = self.width.saturating_sub(display_width(&prefix) + 1);
        let mut lines = Vec::new();
        if top_gap {
            lines.push(Line::raw(""));
        }
        lines.push(Line::from(vec![
            Span::styled(prefix, self.p.fg_muted),
            Span::styled("─".repeat(rest), self.p.rule),
        ]));
        ListRow { index: None, lines }
    }

    // Reserve one cell for the gutter, three for the icon and one for right padding.
    pub(crate) fn content_width(self) -> usize {
        self.width.saturating_sub(5)
    }

    pub(crate) fn title(self, text: &str) -> Span<'static> {
        Span::styled(
            text.to_owned(),
            Style::default()
                .fg(self.p.fg_bright)
                .add_modifier(Modifier::BOLD),
        )
    }

    pub(crate) fn single_line_row(
        self,
        index: usize,
        icon: (&str, Color),
        title: impl Into<Line<'static>>,
        status: impl Into<Line<'static>>,
    ) -> ListRow {
        let width = self.content_width();
        let mut title = title.into();
        let mut status = status.into();
        // Long versions and probe messages must not crowd out the identifier.
        fit_spans(&mut status, width.saturating_sub(title.width().min(8) + 2));
        fit_spans(
            &mut title,
            if status.width() == 0 {
                width
            } else {
                width.saturating_sub(status.width() + 2)
            },
        );
        let mut spans = vec![Span::styled(format!(" {} ", icon.0), icon.1)];
        let gap = width.saturating_sub(title.width() + status.width());
        spans.extend(title.spans);
        spans.push(Span::raw(" ".repeat(gap)));
        spans.extend(status.spans);
        spans.push(Span::raw(" "));
        ListRow {
            index: Some(index),
            lines: vec![Line::from(spans)],
        }
    }

    pub(crate) fn two_line_card(
        self,
        index: usize,
        icon: (&str, Color),
        title: &str,
        status: impl Into<Line<'static>>,
        subtitle: (&str, Color),
    ) -> ListRow {
        let mut row = self.single_line_row(index, icon, self.title(title), status);
        row.lines.push(Line::from(vec![
            Span::raw("   "),
            Span::styled(
                truncate_to_width(subtitle.0, self.content_width()),
                subtitle.1,
            ),
        ]));
        row
    }

    pub(crate) fn control_card(self, index: usize, card: &ControlCard, app: &App) -> ListRow {
        let (icon, color) = visual(app, self.p, card.state);
        self.two_line_card(
            index,
            (icon, color),
            card.title(app.mask_ips),
            Span::styled(card.state_label.clone(), color),
            (&card.presentation(app.mask_ips).subtitle, self.p.fg),
        )
    }
}

pub(crate) fn render_selectable_list(
    frame: &mut Frame,
    targets: &mut Vec<(Rect, ClickTarget)>,
    ctx: RenderCtx,
    area: Rect,
    rows: Vec<ListRow>,
    selected: usize,
) {
    let mut state = ListState::default();
    state.select(rows.iter().position(|row| row.index == Some(selected)));
    let mut geometry = Vec::with_capacity(rows.len());
    let items = rows.into_iter().map(|mut row| {
        geometry.push((row.index, row.lines.len() as u16));
        if let Some(idx) = row.index {
            let gutter = if idx == selected {
                Span::styled("▎", ctx.p.primary)
            } else {
                Span::raw(" ")
            };
            for line in &mut row.lines {
                line.spans.insert(0, gutter.clone());
            }
        }
        ListItem::new(row.lines)
    });
    let list = List::new(items)
        .style(ctx.base_style())
        .highlight_style(Style::default().bg(ctx.p.surface));
    frame.render_stateful_widget(list, area, &mut state);

    // Ratatui computes the offset during rendering and displays only whole items.
    let mut y = area.y;
    for (index, height) in geometry.into_iter().skip(state.offset()) {
        if height > area.bottom().saturating_sub(y) {
            break;
        }
        if let Some(idx) = index {
            targets.push((Rect { y, height, ..area }, ClickTarget::Row(idx)));
        }
        y += height;
    }
}

pub(crate) fn render_inspector_panel(
    frame: &mut Frame,
    app: &mut App,
    ctx: RenderCtx,
    area: Rect,
    title: &str,
    pinned: Vec<Line<'static>>,
    lines: Vec<Line<'static>>,
) {
    app.inspector_rect = area;
    if area.width == 0 || area.height == 0 {
        app.inspector_max_scroll = 0;
        app.inspector_scroll = 0;
        return;
    }
    let (hdr, mut body) = split_pane_header(area);
    if !pinned.is_empty() {
        let height = (pinned.len() as u16).min(body.height);
        frame.render_widget(
            Paragraph::new(pinned).style(ctx.base_style()),
            Rect { height, ..body },
        );
        body.y += height;
        body.height -= height;
    }
    let content_h = wrapped_line_count(&lines, body.width);
    let view_h = body.height as usize;
    let max_scroll = content_h.saturating_sub(view_h).min(u16::MAX as usize) as u16;
    app.inspector_max_scroll = max_scroll;
    app.inspector_scroll = app.inspector_scroll.min(max_scroll);
    let scroll = app.inspector_scroll;

    let scroll_hint = if max_scroll == 0 {
        String::new()
    } else if scroll == 0 {
        "↓ J/K scroll".to_string()
    } else if scroll >= max_scroll {
        "↑ J/K scroll".to_string()
    } else {
        "↕ J/K scroll".to_string()
    };

    render_pane_header(frame, ctx, hdr, title, scroll_hint);

    if body.width > 0 && body.height > 0 {
        let panel = Paragraph::new(lines)
            .style(ctx.base_style())
            .scroll((scroll, 0))
            .wrap(Wrap { trim: false });
        frame.render_widget(panel, body);
    }
}

pub(crate) fn glyph_for_status<'a>(status: &str, app: &App) -> &'a str {
    let g = app.glyphs;
    match status {
        "ok" => g.ok,
        "warn" => g.warn,
        "error" => g.err,
        "on" => g.on,
        "off" | "loading" => g.off,
        _ => g.info,
    }
}

pub(crate) fn combine_status(a: &str, b: &str) -> &'static str {
    let rank = |s: &str| -> u8 {
        match s {
            "error" => 3,
            "warn" => 2,
            "loading" => 1,
            _ => 0,
        }
    };
    match rank(a).max(rank(b)) {
        3 => "error",
        2 => "warn",
        1 => "loading",
        _ => "ok",
    }
}

pub(crate) fn visual(app: &App, p: TuiTheme, state: State) -> (&'static str, Color) {
    let g = app.glyphs;
    match state {
        State::On => (g.on, p.ok),
        State::Off => (g.off, p.fg),
        State::Muted => (g.off, p.fg_muted),
        State::Warn => (g.warn, p.warn),
        State::Error => (g.warn, p.error),
        State::Info => (g.ok, p.info),
    }
}

pub(crate) fn push_rows(lines: &mut Vec<Line<'static>>, rows: &[CardRow], app: &App, p: TuiTheme) {
    for row in rows {
        lines.push(match row {
            CardRow::Kv(k, v) => kv(k, v, p),
            CardRow::Section(title) => section_heading(title, p),
            CardRow::Text(s) => Line::styled(s.clone(), Style::default().fg(p.fg)),
            CardRow::Dim(s) => Line::styled(s.clone(), Style::default().fg(p.fg_muted)),
            CardRow::Warn(s) | CardRow::Error(s) => Line::styled(
                format!("{}  {s}", app.glyphs.warn),
                Style::default().fg(if matches!(row, CardRow::Error(_)) {
                    p.error
                } else {
                    p.warn
                }),
            ),
            CardRow::Device {
                id,
                name,
                status,
                state,
                hint,
            } => {
                let (_, color) = visual(app, p, *state);
                Line::from(vec![
                    Span::styled(format!("{} ", app.glyphs.on), Style::default().fg(color)),
                    Span::styled(
                        format!("{id} "),
                        Style::default().fg(p.accent).add_modifier(Modifier::BOLD),
                    ),
                    Span::styled(name.clone(), Style::default().fg(p.fg_bright)),
                    Span::styled(format!("  {status}"), Style::default().fg(color)),
                    Span::styled(hint.clone(), Style::default().fg(p.fg)),
                ])
            }
        });
    }
}

pub(crate) fn push_card(
    lines: &mut Vec<Line<'static>>,
    card: &ControlCard,
    app: &App,
    p: TuiTheme,
) {
    push_rows(lines, &card.presentation(app.mask_ips).rows, app, p);
}

pub(crate) fn card_hints(app: &App) -> impl Iterator<Item = (&'static str, &str)> {
    app.selected_card().into_iter().flat_map(|card| {
        card.actions
            .iter()
            .map(|a| (a.key.hint(), a.label.as_str()))
    })
}
