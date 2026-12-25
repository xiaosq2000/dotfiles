use super::{
    adapters::{self, PeerVisualState, classify_peer_visual, private},
    cards::{CardRow, ControlCard, State},
};
use crate::model::{JailOverrides, JailOverridesSummary};
use crate::network::{
    InterfaceInfo, InterfaceRateState, LatencySeries, MuxState, SparkSampleKind, format_bytes,
    format_ms, format_rate, semantic_route_label, warn_rtt_threshold_ms,
};
use crate::tui::app::{
    AGENT_NAMES, App, ClickTarget, JAIL_PATH_START, JailPathInput, MachineListEntry,
    NetworkItemKind, SafetySection, Tab, ToolItemKind, TopologyView, jail_paths,
};
use crate::tui::docs::{MachineDocAvailability, MachineDocPage, render_markdown_lines};
use crate::tui::theme::TuiTheme;
use crate::ui::{clean_mode, clean_sbc_route};
use ratatui::Frame;
use ratatui::layout::{Constraint, Direction, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{
    Block, BorderType, Borders, Clear, List, ListItem, ListState, Paragraph, Wrap,
};

const SPINNER: [&str; 10] = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];

fn display_width(s: &str) -> usize {
    Span::raw(s).width()
}

/// Keep the trailing suffix of `s` that fits within `max_cols` terminal cells.
fn tail_fitting_width(s: &str, max_cols: usize) -> String {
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
fn wrapped_line_count(lines: &[Line<'_>], width: u16) -> usize {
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

#[derive(Clone, Copy)]
struct RenderCtx {
    p: TuiTheme,
    canvas: Color,
}

impl RenderCtx {
    fn base_style(self) -> Style {
        Style::default().bg(self.canvas).fg(self.p.fg)
    }

    fn status_color(self, status: &str) -> Color {
        match status {
            "ok" | "on" => self.p.ok,
            "warn" => self.p.warn,
            "error" => self.p.error,
            "loading" | "off" => self.p.fg_muted,
            _ => self.p.fg,
        }
    }
}

pub fn render(frame: &mut Frame, app: &mut App) {
    let p = app.active_palette();
    let canvas = if app.is_previewing_other_theme() {
        p.bg
    } else {
        Color::Reset
    };
    let ctx = RenderCtx { p, canvas };
    let area = frame.area();
    app.visible_tab_bounds.clear();
    app.expire_toast();
    app.click_targets.clear();
    app.help_modal_rect = Rect::default();
    app.inspector_rect = Rect::default();
    app.topology_rect = Rect::default();
    if area.width == 0 || area.height == 0 {
        app.inspector_max_scroll = 0;
        app.inspector_scroll = 0;
        return;
    }

    frame.render_widget(Block::default().style(ctx.base_style()), area);

    let header_h = area.height.min(2);
    let footer_h = area.height.saturating_sub(header_h).min(2);
    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(header_h), // minimalist top nav + top-aligned hairline
            Constraint::Min(0),           // split content area
            Constraint::Length(footer_h), // hairline/toast + quiet typographic footer
        ])
        .split(area);

    render_header(frame, app, ctx, chunks[0]);

    if chunks[1].width > 0 && chunks[1].height > 0 {
        match app.tab {
            Tab::Network => render_network(frame, app, ctx, chunks[1]),
            Tab::Hardware => render_hardware(frame, app, ctx, chunks[1]),
            Tab::Machines => render_machines(frame, app, ctx, chunks[1]),
            Tab::Safety => render_safety(frame, app, ctx, chunks[1]),
            Tab::Software | Tab::Agents => render_tools(frame, app, ctx, chunks[1]),
            Tab::Themes => render_themes(frame, app, ctx, chunks[1]),
        }
    }

    render_footer(frame, app, ctx, chunks[2]);

    if app.show_help {
        render_help_modal(frame, app, ctx, area);
    }
}

/// Split main content into `(left_list, right_inspector)` with a subtle 1-cell hairline divider.
fn split_workspace(frame: &mut Frame, ctx: RenderCtx, area: Rect) -> (Rect, Rect) {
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
        frame.render_widget(
            Paragraph::new(bar_lines).style(ctx.base_style()),
            cols[1],
        );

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

fn inset_horizontal(rect: Rect, left: u16, right: u16) -> Rect {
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
fn split_pane_header(area: Rect) -> (Rect, Rect) {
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

fn render_pane_header(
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

fn render_header(frame: &mut Frame, app: &mut App, ctx: RenderCtx, area: Rect) {
    if area.width == 0 || area.height == 0 {
        return;
    }
    let p = ctx.p;
    let width = area.width as usize;

    let cz = &app.snapshot.report.checks.chezmoi;
    let ag = &app.snapshot.report.checks.agents;
    let machine = cz.machine.as_deref().unwrap_or("unknown");

    // Row 0: clean numbered tabs on the left (no redundant app title), calm status on the right.
    let tabs = app.visible_tabs();
    let active_vis = tabs
        .iter()
        .position(|&tab| tab == app.tab)
        .unwrap_or_default();
    let labels: Vec<_> = tabs
        .iter()
        .enumerate()
        .map(|(i, tab)| format!("{} {}", i + 1, tab.label()))
        .collect();
    let tab_gap = 2usize;
    let all_tabs_w = labels.iter().map(|s| display_width(s)).sum::<usize>()
        + tab_gap * tabs.len().saturating_sub(1);

    let mut left_spans: Vec<Span> = Vec::new();
    let mut left_used: usize = 0;
    let mut active_seg: Option<(usize, usize)> = None;

    let push_tab = |spans: &mut Vec<Span>,
                    used: &mut usize,
                    active_seg: &mut Option<(usize, usize)>,
                    bounds: &mut Vec<(Tab, u16, u16)>,
                    vis_idx: usize| {
        let start = *used;
        let label = &labels[vis_idx];
        let end = start + display_width(label);
        let style = if vis_idx == active_vis {
            *active_seg = Some((start, end));
            Style::default().fg(p.primary).add_modifier(Modifier::BOLD)
        } else {
            Style::default().fg(p.fg_muted)
        };
        spans.push(Span::styled(label.clone(), style));
        bounds.push((tabs[vis_idx], start as u16, end as u16));
        *used = end;
    };

    if width >= all_tabs_w + 4 {
        left_spans.push(Span::raw("  "));
        left_used = 2;
        for i in 0..tabs.len() {
            if i > 0 {
                left_spans.push(Span::raw(" ".repeat(tab_gap)));
                left_used += tab_gap;
            }
            push_tab(
                &mut left_spans,
                &mut left_used,
                &mut active_seg,
                &mut app.visible_tab_bounds,
                i,
            );
        }
    } else {
        // Narrow pane: sliding window anchored on the active tab so it stays visible and clickable.
        let narrow_gap = 2usize;
        let lead = if width >= 20 { 2 } else { usize::from(width > 2) };
        let window_width = |lo: usize, hi: usize| -> usize {
            let left_mark = if lo > 0 { 2 } else { 0 };
            let right_mark = if hi + 1 < tabs.len() { 2 } else { 0 };
            let tabs_w: usize = (lo..=hi)
                .map(|i| display_width(&labels[i]))
                .sum::<usize>()
                + narrow_gap * hi.saturating_sub(lo);
            lead + left_mark + tabs_w + right_mark
        };

        if window_width(active_vis, active_vis) <= width {
            let mut lo = active_vis;
            let mut hi = active_vis;
            loop {
                let mut expanded = false;
                if hi + 1 < tabs.len() && window_width(lo, hi + 1) <= width {
                    hi += 1;
                    expanded = true;
                }
                if lo > 0 && window_width(lo - 1, hi) <= width {
                    lo -= 1;
                    expanded = true;
                }
                if !expanded {
                    break;
                }
            }
            if lead > 0 {
                left_spans.push(Span::raw(" ".repeat(lead)));
                left_used += lead;
            }
            if lo > 0 {
                app.click_targets.push((
                    Rect::new(area.x + left_used as u16, area.y, 1, 1),
                    ClickTarget::Tab(tabs[(active_vis + tabs.len() - 1) % tabs.len()]),
                ));
                left_spans.push(Span::styled("‹ ", Style::default().fg(p.fg_muted)));
                left_used += 2;
            }
            for idx in lo..=hi {
                if idx > lo {
                    left_spans.push(Span::raw("  "));
                    left_used += narrow_gap;
                }
                push_tab(
                    &mut left_spans,
                    &mut left_used,
                    &mut active_seg,
                    &mut app.visible_tab_bounds,
                    idx,
                );
            }
            if hi + 1 < tabs.len() && left_used + 2 <= width {
                app.click_targets.push((
                    Rect::new(area.x + left_used as u16 + 1, area.y, 1, 1),
                    ClickTarget::Tab(tabs[(active_vis + 1) % tabs.len()]),
                ));
                left_spans.push(Span::styled(" ›", Style::default().fg(p.fg_muted)));
                left_used += 2;
            }
        } else {
            // Ultra-narrow terminal (e.g. 10 cols): show active tab label without overflowing.
            let label = truncate_to_width(app.tab.label(), width);
            let seg_w = display_width(&label);
            if seg_w > 0 {
                active_seg = Some((0, seg_w));
                if label == app.tab.label() {
                    app.visible_tab_bounds.push((app.tab, 0, seg_w as u16));
                }
                left_spans.push(Span::styled(
                    label,
                    Style::default().fg(p.primary).add_modifier(Modifier::BOLD),
                ));
                left_used = seg_w;
            }
        }
    }

    // Minimalist right status: persistent `● host` plus transient badges only when active.
    let status_dot = match app.snapshot.report.status.as_str() {
        "ok" => app.glyphs.on,
        "warn" => app.glyphs.warn,
        "loading" => app.glyphs.off,
        _ => app.glyphs.err,
    };
    let status_col = ctx.status_color(&app.snapshot.report.status);
    let core_spans = vec![
        Span::styled(format!("{status_dot} "), Style::default().fg(status_col)),
        Span::styled(machine.to_string(), Style::default().fg(p.fg)),
    ];
    let core_w: usize = core_spans.iter().map(Span::width).sum();

    let right_margin = 2usize;
    let min_gap = 3usize;
    let avail_right = width.saturating_sub(left_used + min_gap + right_margin);

    if app.refreshing && avail_right < core_w + 3 && width >= left_used + right_margin + 2 {
        left_spans.push(Span::raw(" ".repeat(width - left_used - right_margin - 1)));
        left_spans.push(Span::styled(SPINNER[app.tick % SPINNER.len()], p.warn));
    } else if core_w <= avail_right {
        let mut candidates: Vec<Span> = Vec::new();
        if app.refreshing {
            let spin = SPINNER[app.tick % SPINNER.len()];
            candidates.push(Span::styled(
                spin.to_string(),
                Style::default().fg(p.warn).add_modifier(Modifier::BOLD),
            ));
        }
        if app.is_previewing_other_theme() {
            candidates.push(Span::styled(
                "preview",
                Style::default().fg(p.warn).add_modifier(Modifier::BOLD),
            ));
        }
        if app.mask_ips {
            candidates.push(Span::styled(
                "private",
                Style::default().fg(p.warn).add_modifier(Modifier::BOLD),
            ));
        }
        if let Some(active_jail) = &ag.active_jail {
            candidates.push(Span::styled(
                format!("jail:{active_jail}"),
                Style::default().fg(p.ok),
            ));
        }

        let mut right_spans: Vec<Span> = Vec::new();
        let mut right_w = core_w;
        for badge in candidates {
            let bw = badge.width();
            if right_w + bw + 2 <= avail_right {
                right_spans.push(badge);
                right_spans.push(Span::raw("  "));
                right_w += bw + 2;
            }
        }
        right_spans.extend(core_spans);

        let pad = width - left_used - right_w - right_margin;
        left_spans.push(Span::raw(" ".repeat(pad)));
        left_spans.extend(right_spans);
        left_spans.push(Span::raw("  "));
    }

    let row0 = Rect {
        x: area.x,
        y: area.y,
        width: area.width,
        height: 1,
    };
    frame.render_widget(
        Paragraph::new(Line::from(left_spans)).style(ctx.base_style()),
        row0,
    );

    // Row 1: top-aligned hairline (`▔`) sits snug beneath tab text while its lower 7/8
    // naturally provides breathing room above pane headers.
    if area.height >= 2 {
        let row1 = Rect {
            x: area.x,
            y: area.y + 1,
            width: area.width,
            height: 1,
        };
        frame.render_widget(
            Paragraph::new(tab_rule(width, active_seg, p)).style(ctx.base_style()),
            row1,
        );
    }
}

fn tab_rule(width: usize, active: Option<(usize, usize)>, p: TuiTheme) -> Line<'static> {
    let (start, end) = active.unwrap_or_default();
    let start = start.min(width);
    let end = end.min(width);
    Line::from(vec![
        Span::styled("▔".repeat(start), p.rule),
        Span::styled("▔".repeat(end - start), p.primary),
        Span::styled("▔".repeat(width - end), p.rule),
    ])
}

/// Keep the logical index separate from the visual index (which includes headings).
struct ListRow {
    index: Option<usize>,
    lines: Vec<Line<'static>>,
}

impl ListRow {
    fn message(text: &'static str) -> Self {
        Self {
            index: None,
            lines: vec![Line::raw(text)],
        }
    }
}

#[derive(Clone, Copy)]
struct ListLayout {
    width: usize,
    p: TuiTheme,
}

impl ListLayout {
    fn new(area: Rect, p: TuiTheme) -> Self {
        Self {
            width: area.width as usize,
            p,
        }
    }

    fn group_header(self, label: &str, top_gap: bool) -> ListRow {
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
    fn content_width(self) -> usize {
        self.width.saturating_sub(5)
    }

    fn title(self, text: &str) -> Span<'static> {
        Span::styled(
            text.to_owned(),
            Style::default()
                .fg(self.p.fg_bright)
                .add_modifier(Modifier::BOLD),
        )
    }

    fn single_line_row(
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

    fn two_line_card(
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

    fn control_card(self, index: usize, card: &ControlCard, app: &App) -> ListRow {
        let (icon, color) = visual(app, self.p, card.state);
        self.two_line_card(
            index,
            (icon, color),
            &card.title,
            Span::styled(card.state_label.clone(), color),
            (&card.presentation(app.mask_ips).subtitle, self.p.fg),
        )
    }
}

fn fit_spans(line: &mut Line<'static>, mut width: usize) {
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

fn render_selectable_list(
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

fn render_inspector_panel(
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

fn glyph_for_status<'a>(status: &str, app: &App) -> &'a str {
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

fn combine_status(a: &str, b: &str) -> &'static str {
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

fn jail_controls(ov: &JailOverrides) -> [(&'static str, &'static str, bool); JAIL_PATH_START] {
    [
        (
            "SSH",
            "SSH_AUTH_SOCK + ~/.ssh public metadata",
            ov.allow_ssh,
        ),
        ("Herdr", "HERDR_SOCKET_PATH", ov.allow_herdr),
        ("X11", "DISPLAY + /tmp/.X11-unix", ov.allow_x11),
        (
            "gh-agent PAT",
            "~/.config/gh-agent scoped token",
            !ov.mask_gh,
        ),
    ]
}

fn jail_detail(text: &str, masked: bool) -> String {
    if masked {
        return "[hidden]".into();
    }
    text.replace(char::is_control, "�")
}

fn jail_error(summary: &JailOverridesSummary, masked: bool) -> String {
    jail_detail(
        summary.error.as_deref().unwrap_or("invalid overrides"),
        masked,
    )
}

fn push_jail_summary(lines: &mut Vec<Line<'static>>, app: &App, p: TuiTheme, width: usize) {
    let summary = &app.snapshot.report.checks.agents.jail_overrides;
    let ov = &summary.overrides;
    let (value, color) = match summary.status.as_str() {
        "relaxed" => (
            format!("relaxed ({})", summary.active_relaxations.join(" ")),
            p.warn,
        ),
        "error" => (
            format!("error ({})", jail_error(summary, app.mask_ips)),
            p.error,
        ),
        _ => ("strict".into(), p.ok),
    };
    lines.push(Line::from(vec![
        Span::styled(format!("{:<16} ", "Jail Defaults"), p.fg_muted),
        Span::styled(value, color),
    ]));
    if summary.status != "relaxed" {
        return;
    }
    lines.push(Line::raw(""));
    lines.push(section_heading(
        "Local Overrides (dotfiles/jail/overrides.json)",
        p,
    ));
    for (label, _, enabled) in jail_controls(ov).into_iter().take(3) {
        if enabled {
            lines.push(kv(label, "enabled", p));
        }
    }
    if ov.mask_gh {
        lines.push(kv("gh-agent PAT", "masked", p));
    }
    let room = width.saturating_sub(17); // kv label and separator
    for (rw, entry) in jail_paths(ov).filter(|(_, e)| e.enabled) {
        let mut detail = jail_detail(&entry.path, app.mask_ips);
        if room > 1 && display_width(&detail) > room {
            detail = format!("…{}", tail_fitting_width(&detail, room - 1));
        }
        lines.push(kv(if rw { "Extra RW" } else { "Extra RO" }, &detail, p));
    }
}

fn render_safety(frame: &mut Frame, app: &mut App, ctx: RenderCtx, area: Rect) {
    let p = ctx.p;
    let (left, right) = split_workspace(frame, ctx, area);
    let (lhdr, lbody) = split_pane_header(left);

    let checks = &app.snapshot.report.checks;
    let sec = &checks.secrets;
    let ag = &checks.agents;
    let cz = &checks.chezmoi;
    let rec = &checks.reconcile;
    let sys = &checks.system;
    let sg = &checks.shell_git;
    let tc = &checks.toolchain;
    let sandbox = adapters::sandbox(app);

    let sec_summary = if sec.status == "loading" {
        "checking...".to_string()
    } else if !sec.loose_ssh_keys.is_empty() {
        format!(
            "age {} · {} loose SSH key(s)",
            sec.age_identity_mode
                .as_deref()
                .map(clean_mode)
                .unwrap_or("absent"),
            sec.loose_ssh_keys.len()
        )
    } else {
        format!(
            "age {} · policy {}",
            sec.age_identity_mode
                .as_deref()
                .map(clean_mode)
                .unwrap_or("absent"),
            if sec.policy_json_valid { "valid" } else { "err" }
        )
    };

    let notify_ok_count = AGENT_NAMES
        .iter()
        .filter(|name| {
            ag.agents
                .get(**name)
                .is_some_and(|e| e.notify_configured.unwrap_or(false))
        })
        .count();
    let sandbox_status = if sandbox.as_ref().is_some_and(|(ok, _, _)| !*ok) {
        combine_status(ag.status.as_str(), "warn")
    } else {
        ag.status.as_str()
    };
    let sandbox_summary = if ag.status == "loading" {
        "checking...".to_string()
    } else {
        let backends = if ag.agent_jail_backends.is_empty() {
            "none".to_string()
        } else {
            ag.agent_jail_backends.join(", ")
        };
        if let Some((_, summary, _)) = &sandbox {
            format!("jail {backends} · {notify_ok_count}/4 notify · {summary}")
        } else {
            format!("jail {backends} · {notify_ok_count}/4 notify")
        }
    };

    let has_upgrade_pending = tc
        .pending_markers
        .iter()
        .any(|m| m == "upgrade-pending.json");
    let mut drift_status = combine_status(
        combine_status(cz.status.as_str(), rec.status.as_str()),
        sys.status.as_str(),
    );
    if has_upgrade_pending {
        drift_status = combine_status(drift_status, "warn");
    }
    let drift_summary =
        if cz.status == "loading" || rec.status == "loading" || sys.status == "loading" {
            "checking...".to_string()
        } else {
            let home_part = if cz.drifted_count == 0 {
                "~ clean".to_string()
            } else {
                format!("~ {} drift", cz.drifted_count)
            };
            let pending_n = rec.deferred_domains.len() + usize::from(has_upgrade_pending);
            let setup_part = if !rec.error_domains.is_empty() {
                Some(format!("{} failed", rec.error_domains.len()))
            } else if pending_n > 0 {
                Some(format!("{pending_n} pending"))
            } else if rec.status != "ok" {
                Some(format!("{} warn", rec.issues.len().max(1)))
            } else {
                None
            };
            let sys_part = if sys.skipped {
                "/ unmanaged".to_string()
            } else if sys.drifted_files.is_empty()
                && sys.missing_packages.is_empty()
                && sys.prune_files.is_empty()
            {
                if sys.needs_initramfs {
                    "/ initramfs pending".to_string()
                } else if sys.manifest_needs_update {
                    "/ manifest pending".to_string()
                } else {
                    format!("/ {} files ok", sys.managed_files)
                }
            } else {
                let n =
                    sys.drifted_files.len() + sys.prune_files.len() + sys.missing_packages.len();
                format!("/ {n} pending")
            };
            match setup_part {
                Some(r) => format!("{home_part} · {r} · {sys_part}"),
                None => format!("{home_part} · {sys_part}"),
            }
        };

    let hygiene_status = if tc.shadow_dotfiles_bin.is_some() {
        combine_status(sg.status.as_str(), "warn")
    } else {
        sg.status.as_str()
    };
    let hygiene_summary = if sg.status == "loading" {
        "checking...".to_string()
    } else if tc.shadow_dotfiles_bin.is_some() {
        "shadow dotfiles bin on PATH".to_string()
    } else {
        match &sg.sbc_route {
            Some(r) => format!(
                "diff {} · sbc {}",
                sg.git_diff_algorithm.as_deref().unwrap_or("?"),
                clean_sbc_route(r)
            ),
            None => format!(
                "diff {} · zoxide {}",
                sg.git_diff_algorithm.as_deref().unwrap_or("?"),
                if sg.zoxide.is_some() { "on" } else { "off" }
            ),
        }
    };

    let sections = [
        (SafetySection::Secrets, "Secrets & Policy", sec.status.as_str(), sec_summary),
        (SafetySection::Sandboxes, "Sandboxes & Hooks", sandbox_status, sandbox_summary),
        (SafetySection::Drift, "Drift (~ & /)", drift_status, drift_summary),
        (SafetySection::Hygiene, "Shell & Git Hygiene", hygiene_status, hygiene_summary),
    ];

    let ok_count = sections.iter().filter(|(_, _, s, _)| *s == "ok").count();
    let health_hint = if app.snapshot.report.status == "loading" {
        "checking...".to_string()
    } else {
        format!("{ok_count}/{} ok", sections.len())
    };
    render_pane_header(frame, ctx, lhdr, "Safety & Integrity", health_hint);

    let selected_idx = app.safety_idx.min(SafetySection::ALL.len() - 1);
    let layout = ListLayout::new(lbody, p);
    let items = sections
        .iter()
        .enumerate()
        .map(|(i, (_, name, status, summary))| {
            let icon = glyph_for_status(status, app);
            let col = ctx.status_color(status);
            let sub_col = if *status == "loading" {
                p.fg_muted
            } else {
                p.fg
            };
            layout.two_line_card(i, (icon, col), name, "", (summary, sub_col))
        })
        .collect();
    render_selectable_list(
        frame,
        &mut app.click_targets,
        ctx,
        lbody,
        items,
        selected_idx,
    );

    let mut lines: Vec<Line<'static>> = Vec::new();
    let title = match SafetySection::ALL[selected_idx] {
        SafetySection::Secrets => {
            let age_val = if sec.age_identity_present {
                sec.age_identity_mode
                    .as_deref()
                    .map(clean_mode)
                    .unwrap_or("present")
            } else {
                "absent"
            };
            lines.push(kv("Age Identity", age_val, p));
            lines.push(kv(
                "policy.json",
                if sec.policy_json_valid { "valid" } else { "missing/invalid" },
                p,
            ));
            lines.push(kv("Loose SSH Keys", &sec.loose_ssh_keys.len().to_string(), p));
            for lk in &sec.loose_ssh_keys {
                lines.push(Line::from(vec![
                    Span::styled("│ ", Style::default().fg(p.error)),
                    Span::styled(
                        format!("{} (mode {})", lk.name, clean_mode(&lk.mode)),
                        Style::default().fg(p.error),
                    ),
                ]));
            }
            if let Some(policy) = &app.snapshot.policy {
                lines.push(Line::raw(""));
                lines.push(section_heading("Secret Masking Policy (policy.json)", p));
                lines.push(kv("Age Key Rel", &policy.secrets.age_identity, p));
                lines.push(kv("Masked Dirs", &policy.secrets.masked_dirs.join(", "), p));
                lines.push(kv(
                    "Masked Files",
                    &format!("{} entries + ~/.ssh private keys", policy.secrets.masked_files.len()),
                    p,
                ));
            }
            lines.push(Line::raw(""));
            lines.push(section_heading("Findings", p));
            if sec.issues.is_empty() {
                lines.push(Line::from(Span::styled(
                    format!(
                        "{}  Secret permissions and policy file look healthy.",
                        app.glyphs.ok
                    ),
                    Style::default().fg(p.ok),
                )));
            } else {
                for issue in &sec.issues {
                    lines.push(Line::from(Span::styled(
                        format!("{}  {issue}", app.glyphs.err),
                        Style::default().fg(p.error),
                    )));
                }
            }
            "Secrets & Policy"
        }
        SafetySection::Sandboxes => {
            if ag.status == "loading" {
                push_jail_summary(&mut lines, app, p, right.width as usize);
                lines.push(Line::from(Span::styled(
                    "Checking live state...",
                    Style::default().fg(p.fg),
                )));
            } else {
                lines.push(kv(
                    "Active Jail",
                    ag.active_jail.as_deref().unwrap_or("not inside jail"),
                    p,
                ));
                lines.push(kv(
                    "Jail Backends",
                    &if ag.agent_jail_backends.is_empty() {
                        "none".to_string()
                    } else {
                        ag.agent_jail_backends.join(", ")
                    },
                    p,
                ));
                lines.push(kv("agent-notify.py", if ag.agent_notify { "ok" } else { "missing" }, p));
                lines.push(kv(
                    "gh-agent PAT",
                    if ag.gh_agent_configured {
                        "~/.config/gh-agent/hosts.yml (token present)"
                    } else {
                        "unset (fail-closed)"
                    },
                    p,
                ));
                push_jail_summary(&mut lines, app, p, right.width as usize);
                if let Some((_, _, rows)) = &sandbox {
                    push_rows(&mut lines, rows, app, p);
                }
                lines.push(Line::raw(""));
                lines.push(section_heading("4-Agent Sandbox Coverage", p));
                let jail_ready = !ag.agent_jail_backends.is_empty();
                for name in AGENT_NAMES {
                    if let Some(info) = ag.agents.get(name) {
                        let installed = info.binary.is_some();
                        let notify_ok = info.notify_configured.unwrap_or(false);
                        let dot = if installed { app.glyphs.on } else { app.glyphs.off };
                        let col = if installed { p.ok } else { p.fg };
                        let jail_lbl = if jail_ready {
                            "agent-jail ready"
                        } else {
                            "agent-jail unavailable"
                        };
                        let notify_lbl = if notify_ok {
                            "notify ok"
                        } else {
                            "notify missing"
                        };
                        let cov_lbl = format!("{jail_lbl} · {notify_lbl}");
                        lines.push(Line::from(vec![
                            Span::styled(format!("{dot} "), Style::default().fg(col)),
                            Span::styled(
                                format!("{name:<8} "),
                                Style::default().fg(p.fg_bright).add_modifier(Modifier::BOLD),
                            ),
                            Span::styled(
                                cov_lbl,
                                Style::default().fg(if jail_ready && notify_ok { p.vcs } else { p.warn }),
                            ),
                        ]));
                    }
                }
                if let Some(policy) = &app.snapshot.policy {
                    lines.push(Line::raw(""));
                    lines.push(section_heading("Jail Boundaries (policy.json)", p));
                    if !policy.jail.hide_system_dirs.is_empty() {
                        lines.push(kv("Hidden Sys", &policy.jail.hide_system_dirs.join(", "), p));
                    }
                    lines.push(kv("Common RW", &policy.jail.common_rw_dirs.join(", "), p));
                    if !policy.jail.machine_rw_dirs.is_empty() {
                        lines.push(kv("Pixi RW", &policy.jail.machine_rw_dirs.join(", "), p));
                    }
                }
                if !ag.issues.is_empty() {
                    lines.push(Line::raw(""));
                    lines.push(section_heading("Findings", p));
                    for issue in &ag.issues {
                        let issue = if app.mask_ips && issue.starts_with("jail/overrides.json: ") {
                            "jail/overrides.json: [hidden]"
                        } else {
                            issue
                        };
                        lines.push(Line::from(Span::styled(
                            format!("{}  {issue}", app.glyphs.warn),
                            Style::default().fg(p.warn),
                        )));
                    }
                }
            }
            "Sandboxes & Hooks"
        }
        SafetySection::Drift => {
            lines.push(section_heading("Home (~ · chezmoi)", p));
            lines.push(kv("Machine", cz.machine.as_deref().unwrap_or("-"), p));
            lines.push(kv("Source", cz.source_path.as_deref().unwrap_or("-"), p));
            lines.push(kv("Theme", cz.theme.as_deref().unwrap_or("-"), p));
            if cz.status == "loading" {
                lines.push(Line::from(Span::styled(
                    "Checking live state...",
                    Style::default().fg(p.fg),
                )));
            } else if cz.drifted.is_empty() {
                lines.push(Line::from(Span::styled(
                    format!("{}  All managed ~ targets match source state.", app.glyphs.ok),
                    Style::default().fg(p.ok),
                )));
            } else {
                for item in &cz.drifted {
                    lines.push(Line::from(vec![
                        Span::styled("│ ", Style::default().fg(p.warn)),
                        Span::styled(item.clone(), Style::default().fg(p.fg_bright)),
                    ]));
                }
            }
            for nested in &cz.nested_chezmoidata {
                lines.push(Line::from(Span::styled(
                    format!("{}  unexpected nested .chezmoidata: {nested}", app.glyphs.warn),
                    Style::default().fg(p.warn),
                )));
            }

            lines.push(Line::raw(""));
            lines.push(section_heading("Setup & Sync", p));
            if rec.status == "loading" {
                lines.push(Line::from(Span::styled(
                    "Checking live state...",
                    Style::default().fg(p.fg),
                )));
            } else {
                lines.push(kv(
                    "State Ledger",
                    if rec.state_present { "present" } else { "uninitialized" },
                    p,
                ));
                push_rows(&mut lines, &[adapters::process_status(app)], app, p);
                lines.push(kv(
                    "zotero-cli Skill",
                    if rec.zotero_skill_stale { "stale" } else { "in sync" },
                    p,
                ));
                if !rec.shadowed_mise_bins.is_empty() {
                    lines.push(kv("Shadowed Bins", &rec.shadowed_mise_bins.join(", "), p));
                }

                let mut rendered_domain_keys: Vec<&str> = Vec::new();
                let mut not_selected_areas: Vec<String> = Vec::new();
                for (name, dom) in crate::model::ordered_domain_entries(&rec.domains) {
                    let state = crate::model::project_domain_state(dom);
                    let area = crate::model::domain_display_name(name);
                    if state == crate::model::SetupState::NotSelected {
                        not_selected_areas.push(area.into_owned());
                        continue;
                    }
                    let (icon, col) = match state {
                        crate::model::SetupState::Ready => (app.glyphs.ok, p.ok),
                        crate::model::SetupState::Pending => (app.glyphs.warn, p.warn),
                        crate::model::SetupState::Unsupported => (app.glyphs.off, p.fg_muted),
                        crate::model::SetupState::Failed => (app.glyphs.err, p.error),
                        crate::model::SetupState::NotSelected => unreachable!(),
                    };
                    let detail = if dom.summary.is_empty() {
                        String::new()
                    } else {
                        format!(" · {}", dom.summary)
                    };
                    lines.push(Line::from(vec![
                        Span::styled(format!("{icon} "), Style::default().fg(col)),
                        Span::styled(
                            format!("{area:<16} "),
                            Style::default()
                                .fg(p.fg_bright)
                                .add_modifier(Modifier::BOLD),
                        ),
                        Span::styled(state.label(), Style::default().fg(col)),
                        Span::styled(detail, Style::default().fg(p.fg)),
                    ]));
                    if matches!(
                        state,
                        crate::model::SetupState::Pending | crate::model::SetupState::Failed
                    ) {
                        rendered_domain_keys.push(name);
                        let (dom_issues, more_issues) = crate::model::unique_domain_issues(dom, 4);
                        for iss in dom_issues {
                            lines.push(Line::from(vec![
                                Span::styled("  │ ", Style::default().fg(col)),
                                Span::styled(iss.to_string(), Style::default().fg(col)),
                            ]));
                        }
                        if more_issues > 0 {
                            lines.push(Line::from(vec![
                                Span::styled("  │ ", Style::default().fg(p.fg_muted)),
                                Span::styled(
                                    format!("... ({more_issues} more)"),
                                    Style::default().fg(p.fg_muted),
                                ),
                            ]));
                        }
                        if let Some(hint) = dom
                            .retry_hint
                            .as_deref()
                            .map(str::trim)
                            .filter(|h| !h.is_empty())
                        {
                            lines.push(Line::from(vec![
                                Span::styled("  │ ", Style::default().fg(col)),
                                Span::styled(hint.to_string(), Style::default().fg(p.fg)),
                            ]));
                        }
                    }
                }

                if !not_selected_areas.is_empty() {
                    lines.push(Line::from(vec![
                        Span::styled(
                            format!("{} ", app.glyphs.off),
                            Style::default().fg(p.fg_muted),
                        ),
                        Span::styled(
                            format!("{:<16} ", "Not selected"),
                            Style::default().fg(p.fg_muted),
                        ),
                        Span::styled(
                            not_selected_areas.join(", "),
                            Style::default().fg(p.fg_muted),
                        ),
                    ]));
                }

                if has_upgrade_pending {
                    lines.push(Line::from(vec![
                        Span::styled(
                            format!("{} ", app.glyphs.warn),
                            Style::default().fg(p.warn),
                        ),
                        Span::styled(
                            format!("{:<16} ", "Upgrade recovery"),
                            Style::default()
                                .fg(p.fg_bright)
                                .add_modifier(Modifier::BOLD),
                        ),
                        Span::styled("Pending", Style::default().fg(p.warn)),
                        Span::styled(
                            " · run `dotfiles upgrade --recover`",
                            Style::default().fg(p.fg),
                        ),
                    ]));
                }

                let extra_issues: Vec<&String> = rec
                    .issues
                    .iter()
                    .filter(|issue| {
                        !rendered_domain_keys
                            .iter()
                            .any(|k| issue.starts_with(&format!("{k}: ")))
                    })
                    .collect();

                let has_unresolved_domain = rec.domains.values().any(|d| {
                    matches!(
                        crate::model::project_domain_state(d),
                        crate::model::SetupState::Failed | crate::model::SetupState::Pending
                    )
                });

                if !rec.state_present {
                    lines.push(Line::from(Span::styled(
                        format!(
                            "{}  Setup state not recorded yet — run `dotfiles sync`.",
                            app.glyphs.info
                        ),
                        Style::default().fg(p.fg_muted),
                    )));
                    if !extra_issues.is_empty() {
                        let col = if rec.status == "error" { p.error } else { p.warn };
                        let icon = if rec.status == "error" {
                            app.glyphs.err
                        } else {
                            app.glyphs.warn
                        };
                        for issue in extra_issues {
                            lines.push(Line::from(Span::styled(
                                format!("{icon}  {issue}"),
                                Style::default().fg(col),
                            )));
                        }
                    }
                } else if rec.issues.is_empty() && !has_upgrade_pending && !has_unresolved_domain {
                    lines.push(Line::from(Span::styled(
                        format!("{}  All selected setup tasks are ready.", app.glyphs.ok),
                        Style::default().fg(p.ok),
                    )));
                } else if !extra_issues.is_empty() {
                    let col = if rec.status == "error" { p.error } else { p.warn };
                    let icon = if rec.status == "error" { app.glyphs.err } else { app.glyphs.warn };
                    for issue in extra_issues {
                        lines.push(Line::from(Span::styled(
                            format!("{icon}  {issue}"),
                            Style::default().fg(col),
                        )));
                    }
                }
            }

            lines.push(Line::raw(""));
            lines.push(section_heading("System (/ · root-owned)", p));
            if sys.status == "loading" {
                lines.push(Line::from(Span::styled(
                    "Checking live state...",
                    Style::default().fg(p.fg),
                )));
            } else if sys.skipped {
                lines.push(kv(
                    "Mode",
                    &format!("{} (skipped)", sys.skip_reason.as_deref().unwrap_or("unmanaged")),
                    p,
                ));
            } else {
                lines.push(kv("Managed Files", &sys.managed_files.to_string(), p));
                lines.push(kv("Drifted Files", &sys.drifted_files.len().to_string(), p));
                lines.push(kv("Prune Pending", &sys.prune_files.len().to_string(), p));
                lines.push(kv("Missing Pkgs", &sys.missing_packages.len().to_string(), p));
                lines.push(kv(
                    "Manifest",
                    if sys.manifest_needs_update { "needs update" } else { "synced" },
                    p,
                ));
                if sys.needs_initramfs {
                    lines.push(kv("Initramfs", "rebuild queued", p));
                }
                if sys.issues.is_empty() {
                    lines.push(Line::from(Span::styled(
                        format!(
                            "{}  All system/ files and system_packages match.",
                            app.glyphs.ok
                        ),
                        Style::default().fg(p.ok),
                    )));
                } else {
                    for issue in &sys.issues {
                        lines.push(Line::from(Span::styled(
                            format!("{}  {issue}", app.glyphs.warn),
                            Style::default().fg(p.warn),
                        )));
                    }
                }
            }
            "Drift · ~ & /"
        }
        SafetySection::Hygiene => {
            if sg.status == "loading" {
                lines.push(Line::from(Span::styled(
                    "Checking live state...",
                    Style::default().fg(p.fg),
                )));
            } else {
                lines.push(kv("env.sh", if sg.env_sh { "deployed" } else { "missing" }, p));
                lines.push(kv(
                    "XDG git/config",
                    if sg.git_xdg_config { "deployed" } else { "missing" },
                    p,
                ));
                lines.push(kv(
                    "diff.algorithm",
                    sg.git_diff_algorithm.as_deref().unwrap_or("-"),
                    p,
                ));
                lines.push(kv(
                    "diff.external",
                    sg.git_diff_external.as_deref().unwrap_or("(unset — native)"),
                    p,
                ));
                lines.push(kv("zoxide", sg.zoxide.as_deref().unwrap_or("not installed"), p));
                let sbc_display = sg.sbc_route.as_deref().map(clean_sbc_route);
                lines.push(kv("sbc route", sbc_display.as_deref().unwrap_or("-"), p));
                lines.push(kv(
                    "Shadow CLI",
                    tc.shadow_dotfiles_bin
                        .as_deref()
                        .unwrap_or("none (clean PATH)"),
                    p,
                ));
                if !tc.pending_markers.is_empty() {
                    lines.push(kv("Pending Markers", &tc.pending_markers.join(", "), p));
                }
                if !sg.issues.is_empty() {
                    lines.push(Line::raw(""));
                    lines.push(section_heading("Findings", p));
                    for issue in &sg.issues {
                        lines.push(Line::from(Span::styled(
                            format!("{}  {issue}", app.glyphs.warn),
                            Style::default().fg(p.warn),
                        )));
                    }
                }
            }
            "Shell & Git Hygiene"
        }
    };

    render_inspector_panel(frame, app, ctx, right, title, Vec::new(), lines);
}

fn render_themes(frame: &mut Frame, app: &mut App, ctx: RenderCtx, area: Rect) {
    let p = ctx.p;
    let (left, right) = split_workspace(frame, ctx, area);
    let (lhdr, lbody) = split_pane_header(left);

    render_pane_header(
        frame,
        ctx,
        lhdr,
        "Theme Studio",
        format!("{} variants", app.themes.len()),
    );

    let layout = ListLayout::new(lbody, p);
    let items = app
        .themes
        .iter()
        .enumerate()
        .map(|(i, item)| {
            let marker = if item.active { app.glyphs.on } else { " " };
            let mode = &item.spec.appearance;
            let mode_col = if mode == "light" { p.warn } else { p.info };
            layout.two_line_card(
                i,
                (marker, p.ok),
                &item.slug,
                Span::styled(mode.clone(), mode_col),
                (&item.spec.description, p.fg),
            )
        })
        .collect();
    render_selectable_list(
        frame,
        &mut app.click_targets,
        ctx,
        lbody,
        items,
        app.theme_idx,
    );

    let mut lines: Vec<Line<'static>> = Vec::new();
    if let Some(item) = app.themes.get(app.theme_idx) {
        let s = &item.spec;
        lines.push(kv("Variant", &item.slug, p));
        lines.push(kv("Scheme", &s.scheme, p));
        lines.push(kv("Appearance", &s.appearance, p));
        lines.push(kv(
            "Targets",
            "kitty · tmux · fzf · starship · nvim · btop · zathura · herdr",
            p,
        ));
        lines.push(Line::raw(""));
        lines.push(section_heading("Palette", p));

        let swatches = [
            ("bg", p.bg),
            ("surface", p.surface),
            ("bright", p.fg_bright),
            ("fg", p.fg),
            ("muted", p.fg_muted),
            ("rule", p.rule),
            ("primary", p.primary),
            ("accent", p.accent),
            ("info", p.info),
            ("vcs", p.vcs),
            ("warn", p.warn),
            ("error", p.error),
        ];
        for chunk in swatches.chunks(2) {
            let mut spans = Vec::new();
            for &(label, col) in chunk {
                let Color::Rgb(r, g, b) = col else { continue };
                let hex = format!("#{r:02x}{g:02x}{b:02x}");
                spans.push(Span::styled("███ ", Style::default().fg(col)));
                spans.push(Span::styled(
                    format!("{label:<8}"),
                    Style::default().fg(p.fg_bright),
                ));
                spans.push(Span::styled(
                    format!("{hex:<10}"),
                    Style::default().fg(p.fg),
                ));
            }
            lines.push(Line::from(spans));
        }

        lines.push(Line::raw(""));
        lines.push(section_heading("Prompt Preview", p));
        let user_host = format!(
            "{}@{} ",
            app.preview_user,
            app.snapshot
                .report
                .checks
                .chezmoi
                .machine
                .as_deref()
                .unwrap_or("host")
        );
        lines.push(Line::from(vec![
            Span::styled(
                user_host,
                Style::default().fg(p.accent).add_modifier(Modifier::BOLD),
            ),
            Span::styled(
                "~/dotfiles ",
                Style::default().fg(p.info).add_modifier(Modifier::BOLD),
            ),
            Span::styled("main ", Style::default().fg(p.vcs)),
            Span::styled("pixi ", Style::default().fg(p.accent)),
            Span::styled(
                "❯ ",
                Style::default().fg(p.accent).add_modifier(Modifier::BOLD),
            ),
            Span::styled("dotfiles doctor", Style::default().fg(p.fg_bright)),
        ]));

        lines.push(Line::raw(""));
        lines.push(section_heading("CLI Sample", p));
        lines.push(Line::from(vec![
            Span::styled(format!("{}  ", app.glyphs.ok), Style::default().fg(p.ok)),
            Span::styled("chezmoi     ", Style::default().fg(p.fg_bright).add_modifier(Modifier::BOLD)),
            Span::styled("clean", Style::default().fg(p.fg)),
        ]));
        lines.push(Line::from(vec![
            Span::styled(format!("{}  ", app.glyphs.warn), Style::default().fg(p.warn)),
            Span::styled("toolchain   ", Style::default().fg(p.warn).add_modifier(Modifier::BOLD)),
            Span::styled("1 update available", Style::default().fg(p.fg)),
        ]));
        lines.push(Line::from(vec![
            Span::styled(format!("{}  ", app.glyphs.err), Style::default().fg(p.error)),
            Span::styled("secrets     ", Style::default().fg(p.error).add_modifier(Modifier::BOLD)),
            Span::styled("permission check", Style::default().fg(p.fg)),
        ]));
    } else {
        lines.push(Line::from(Span::styled(
            "No theme metadata loaded from chezmoi.",
            Style::default().fg(p.warn),
        )));
    }

    let preview_title = if app.is_previewing_other_theme() {
        "Live Preview (Unsaved)"
    } else {
        "Active Palette"
    };
    render_inspector_panel(frame, app, ctx, right, preview_title, Vec::new(), lines);
}

fn render_collections(frame: &mut Frame, app: &mut App, ctx: RenderCtx, area: Rect) {
    let (header, body) = split_pane_header(area);
    let tree = &app.library;
    render_pane_header(
        frame,
        ctx,
        header,
        "Collections",
        if tree.focused { "●" } else { "[" },
    );
    let layout = ListLayout::new(body, ctx.p);
    let rows = tree
        .visible()
        .into_iter()
        .map(|id| {
            let group = &tree.groups[id];
            let arrow = if !group.branch {
                " "
            } else if tree.open(id) {
                "▾"
            } else {
                "▸"
            };
            let label = group.path.rsplit(" › ").next().unwrap_or_default();
            let title = format!("{}{arrow} {label}", "  ".repeat(group.depth));
            layout.single_line_row(
                id,
                (" ", ctx.p.accent),
                layout.title(&title),
                Span::styled(group.members.len().to_string(), ctx.p.fg_muted),
            )
        })
        .collect();
    let start = app.click_targets.len();
    let active = if app.software.query.trim().is_empty() {
        tree.current
    } else {
        0
    };
    render_selectable_list(frame, &mut app.click_targets, ctx, body, rows, active);
    for (_, target) in &mut app.click_targets[start..] {
        if let ClickTarget::Row(i) = *target {
            *target = ClickTarget::Collection(i);
        }
    }
}

fn jail_editor(
    input: &JailPathInput,
    masked: bool,
    width: usize,
    p: TuiTheme,
) -> Vec<Line<'static>> {
    let prefix = if input.writable {
        "Add RW dir: "
    } else {
        "Add RO dir: "
    };
    let text = jail_detail(&input.text, masked);
    let visible = tail_fitting_width(&text, width.saturating_sub(prefix.len() + 1));
    let mut lines = vec![Line::from(vec![
        Span::styled(prefix, p.accent),
        Span::styled(visible, p.fg_bright),
        Span::styled("▏", p.accent),
    ])];
    if let Some(error) = &input.error {
        let error = jail_detail(error, masked);
        lines.push(Line::styled(truncate_to_width(&error, width), p.error));
    }
    if !masked {
        for candidate in input.completions.iter().take(5) {
            let text = jail_detail(candidate, false);
            lines.push(Line::styled(tail_fitting_width(&text, width), p.vcs));
        }
    }
    lines.push(Line::styled(
        "Enter save · Tab complete · Esc cancel",
        p.fg_muted,
    ));
    lines.push(Line::raw(""));
    lines
}

fn render_jail_panel(frame: &mut Frame, app: &mut App, ctx: RenderCtx, area: Rect) {
    let p = ctx.p;
    let width = area.width as usize;
    let summary = &app.snapshot.report.checks.agents.jail_overrides;
    let ov = &summary.overrides;
    let mut lines = Vec::new();
    let pinned = app
        .jail_path_input
        .as_ref()
        .map(|input| jail_editor(input, app.mask_ips, width, p))
        .unwrap_or_default();
    if !pinned.is_empty() && area.height <= 4 {
        // Leave room for feedback even in a short, stacked workspace.
        app.inspector_rect = area;
        app.inspector_scroll = 0;
        app.inspector_max_scroll = 0;
        frame.render_widget(Paragraph::new(pinned).style(ctx.base_style()), area);
        return;
    }
    if summary.status == "error" {
        lines.push(Line::styled(
            format!("Error: {}", jail_error(summary, app.mask_ips)),
            p.error,
        ));
        lines.push(Line::styled(
            "Press R to reset overrides or fix permissions",
            p.error,
        ));
        lines.push(Line::raw(""));
    }

    let focused = app.jail_panel_focused && app.jail_path_input.is_none();
    let mut checkbox = |idx: usize, label: &str, enabled: bool, detail: &str, missing: bool| {
        let selected = focused && idx == app.jail_panel_idx;
        let mark = if enabled { "[x]" } else { "[ ]" };
        let suffix = if missing { " (missing)" } else { "" };
        let mut row = Line::from(vec![
            Span::styled(if selected { "▎ " } else { "  " }, p.primary),
            Span::styled(format!("{mark} "), if enabled { p.vcs } else { p.fg_muted }),
            Span::styled(format!("{label}  "), p.fg_bright),
        ]);
        // Retain the directory name when several mounts share a long prefix.
        let room = width.saturating_sub(row.width() + suffix.len());
        let detail = if idx >= JAIL_PATH_START && room > 1 && display_width(detail) > room {
            format!("…{}", tail_fitting_width(detail, room - 1))
        } else {
            detail.to_owned()
        };
        row.spans.push(Span::styled(detail, p.fg_muted));
        fit_spans(&mut row, width.saturating_sub(suffix.len()));
        if missing {
            row.spans.push(Span::styled(suffix, p.warn));
        }
        if selected {
            row = row.style(Style::default().bg(p.surface).add_modifier(Modifier::BOLD));
        }
        lines.push(row);
    };
    for (idx, (label, detail, enabled)) in jail_controls(ov).into_iter().enumerate() {
        let label = if idx == 3 && !enabled {
            "gh-agent PAT (masked)"
        } else {
            label
        };
        checkbox(idx, label, enabled, detail, false);
    }
    for (i, (rw, entry)) in jail_paths(ov).enumerate() {
        checkbox(
            JAIL_PATH_START + i,
            if rw { "Extra RW" } else { "Extra RO" },
            entry.enabled,
            &jail_detail(&entry.path, app.mask_ips),
            app.jail_missing.get(i).copied().unwrap_or(false),
        );
    }
    lines.push(Line::raw(""));
    lines.push(section_heading("Always Enforced (Locked)", p));
    lines.push(Line::styled(
        "$HOME allowlist · secret masks · .git/{hooks,config} RO · TCP 23001",
        p.fg_muted,
    ));

    // Each checkbox fits one line, so the focused row can follow a small viewport.
    if focused && summary.status != "error" {
        let height = split_pane_header(area).1.height.max(1);
        let cursor = app.jail_panel_idx.min(u16::MAX as usize) as u16;
        app.inspector_scroll = app
            .inspector_scroll
            .clamp(cursor.saturating_sub(height - 1), cursor);
    }
    render_inspector_panel(frame, app, ctx, area, "Jail Defaults", pinned, lines);
}

fn render_tools(frame: &mut Frame, app: &mut App, ctx: RenderCtx, area: Rect) {
    let p = ctx.p;
    let agents = app.tab == Tab::Agents;
    let (left, right) = if !agents && area.width >= 112 {
        let [tree, divider, rest] =
            Layout::horizontal([Constraint::Length(32), Constraint::Length(1), Constraint::Min(0)])
                .areas(area);
        render_collections(frame, app, ctx, inset_horizontal(tree, 1, 1));
        frame.render_widget(
            Paragraph::new("│\n".repeat(area.height.into())).style(Style::default().fg(p.rule)),
            divider,
        );
        split_workspace(frame, ctx, rest)
    } else if app.browsing_collections() {
        let (tree, list) = split_workspace(frame, ctx, area);
        render_collections(frame, app, ctx, tree);
        (list, Rect::default())
    } else {
        split_workspace(frame, ctx, area)
    };
    let hdr_h = left.height.min(2);
    let filter_h = left.height.saturating_sub(hdr_h).min(2);
    let left_chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(hdr_h),    // header
            Constraint::Length(filter_h), // live filter input
            Constraint::Min(0),           // unified AGENTS + TOOLCHAIN list
        ])
        .split(left);

    let filtered = app.filtered_tool_items();
    let list = app.browser();
    let selected = list.index;
    let count_label: String = if !agents && app.upgrade_probe_in_flight {
        "checking…".into()
    } else {
        let total = if agents {
            AGENT_NAMES.len() + 1
        } else {
            app.toolchain_rows.len()
        };
        format!("{}/{}", filtered.len(), total)
    };
    let heading = if agents {
        "Agents"
    } else if app.library.focused {
        "Software  ]"
    } else {
        "Software  ●"
    };
    render_pane_header(frame, ctx, left_chunks[0], heading, count_label);

    // Inline filter bar (horizontally scrolled so cursor & newest chars stay visible)
    if left_chunks[1].width > 0 && left_chunks[1].height > 0 {
        let icon_prefix = format!(" {} ", app.glyphs.search);
        let prefix_w = display_width(&icon_prefix);
        let max_q = (left_chunks[1].width as usize).saturating_sub(prefix_w + 1);
        let filter_line = if app.filter_active {
            let visible_q = tail_fitting_width(&list.query, max_q);
            Line::from(vec![
                Span::styled(
                    icon_prefix,
                    Style::default().fg(p.accent).add_modifier(Modifier::BOLD),
                ),
                Span::styled(visible_q, Style::default().fg(p.fg_bright)),
                Span::styled("▏", Style::default().fg(p.accent)),
            ])
        } else if !list.query.is_empty() {
            let hint = "  (Esc clear)";
            let q_budget = (left_chunks[1].width as usize)
                .saturating_sub(prefix_w + display_width(hint));
            let visible_q = tail_fitting_width(&list.query, q_budget.max(4));
            Line::from(vec![
                Span::styled(icon_prefix, Style::default().fg(p.vcs)),
                Span::styled(visible_q, Style::default().fg(p.fg_bright)),
                Span::styled(hint, Style::default().fg(p.fg)),
            ])
        } else {
            Line::from(vec![
                Span::styled(icon_prefix, Style::default().fg(p.fg_muted)),
                Span::styled(if agents { "Press / to filter agents..." } else {
                    &app.library.groups[app.library.current].path
                }.to_owned(), Style::default().fg(p.fg_muted)),
            ])
        };
        let filter_area = Rect {
            x: left_chunks[1].x,
            y: left_chunks[1].y,
            width: left_chunks[1].width,
            height: 1,
        };
        frame.render_widget(
            Paragraph::new(filter_line).style(if app.filter_active {
                Style::default().bg(p.surface).fg(p.fg_bright)
            } else {
                ctx.base_style()
            }),
            filter_area,
        );
    }

    let ag = &app.snapshot.report.checks.agents;
    let layout = ListLayout::new(left_chunks[2], p);
    let mut items = Vec::with_capacity(filtered.len() + 2);
    let mut emitted_agents = false;

    if filtered.is_empty() {
        items.push(ListRow::message("  No matches."));
    } else {
        for (idx, kind) in filtered.iter().enumerate() {
            match kind {
                ToolItemKind::JailDefaults => {
                    items.push(layout.group_header("Sandbox", false));
                    let summary = &ag.jail_overrides;
                    let (icon, color, badge) = match summary.status.as_str() {
                        "relaxed" => (
                            app.glyphs.warn,
                            p.warn,
                            format!("relaxed · {}", summary.active_relaxations.join(" ")),
                        ),
                        "error" => (app.glyphs.err, p.error, "error".into()),
                        _ => (app.glyphs.ok, p.ok, "strict".into()),
                    };
                    let label = "Jail Defaults";
                    let room = layout.content_width().saturating_sub(label.len() + 2);
                    items.push(layout.single_line_row(
                        idx,
                        (icon, color),
                        layout.title(label),
                        Span::styled(truncate_to_width(&badge, room.max(7)), color),
                    ));
                }
                ToolItemKind::Agent(name) => {
                    if !emitted_agents {
                        items.push(layout.group_header("Agents", false));
                        emitted_agents = true;
                    }
                    let entry = ag.agents.get(*name);
                    let installed = entry.and_then(|e| e.binary.as_ref()).is_some();
                    let notify_ok = entry.and_then(|e| e.notify_configured).unwrap_or(false);
                    let dot = if installed { app.glyphs.on } else { app.glyphs.off };
                    let dot_col = if installed { p.ok } else { p.fg_muted };
                    let state_lbl = if installed { "installed" } else { "absent" };
                    let mut status = Vec::new();
                    if layout.content_width()
                        >= display_width(name) + 2 + 10 + display_width(state_lbl)
                    {
                        let mark = if notify_ok {
                            app.glyphs.ok
                        } else {
                            app.glyphs.err
                        };
                        status.push(Span::styled(
                            format!("notify {mark}  "),
                            if notify_ok { p.vcs } else { p.warn },
                        ));
                    }
                    status.push(Span::styled(
                        state_lbl,
                        if installed { p.fg } else { p.fg_muted },
                    ));
                    items.push(layout.single_line_row(
                        idx,
                        (dot, dot_col),
                        layout.title(name),
                        Line::from(status),
                    ));
                }
                ToolItemKind::Toolchain(row_idx) => {
                    if let Some(row) = app.toolchain_rows.get(*row_idx) {
                        let (icon, icon_col) = if row.status == "unverified" {
                            ("?", p.fg_muted)
                        } else if row.ok {
                            (app.glyphs.ok, p.ok)
                        } else {
                            (app.glyphs.warn, p.warn)
                        };
                        let title = Line::from(vec![
                            layout.title(&row.id),
                            Span::styled(format!("  {}", row.layer), p.fg_muted),
                        ]);
                        let version = row.upgrade.as_ref().and_then(|it| it.new.as_deref());
                        let status = match row.upgrade_status() {
                            Some("available" | "estimated") => {
                                let ver = version.unwrap_or("update");
                                Span::styled(format!("↑ {ver}"), p.ok)
                            }
                            Some("cooldown") => {
                                let ver = version.unwrap_or("");
                                Span::styled(
                                    format!("cooldown {ver}").trim_end().to_owned(),
                                    p.warn,
                                )
                            }
                            Some("pinned") => Span::styled("pinned", p.warn),
                            Some("failed") => Span::styled("probe err", p.error),
                            _ => {
                                Span::styled(row.status.clone(), if row.ok { p.fg } else { p.warn })
                            }
                        };
                        items.push(layout.single_line_row(idx, (icon, icon_col), title, status));
                    }
                }
            }
        }
    }

    render_selectable_list(
        frame,
        &mut app.click_targets,
        ctx,
        left_chunks[2],
        items,
        selected,
    );

    let mut lines: Vec<Line<'static>> = Vec::new();
    let title = match filtered.get(selected).copied() {
        Some(ToolItemKind::JailDefaults) => return render_jail_panel(frame, app, ctx, right),
        Some(ToolItemKind::Agent(selected_agent)) => {
            if let Some(entry) = ag.agents.get(selected_agent) {
                lines.push(kv(
                    "Binary",
                    entry.binary.as_deref().unwrap_or("not installed"),
                    p,
                ));
                lines.push(kv(
                    "AGENTS.md",
                    if entry.instructions { "linked" } else { "missing" },
                    p,
                ));
                lines.push(kv(
                    "Wrapper",
                    "agent-jail --wrap ($HOME allowlist; escape: unjail <agent>)",
                    p,
                ));
                if selected_agent == "codex" {
                    lines.push(kv(
                        "Default Flags",
                        "-s danger-full-access --no-daemon + gh.rules",
                        p,
                    ));
                } else if selected_agent == "agy" {
                    lines.push(kv(
                        "Default Flags",
                        "--dangerously-skip-permissions inside agent-jail",
                        p,
                    ));
                }
            }

            lines.push(Line::raw(""));
            lines.push(section_heading("OS Sandbox (agent-jail)", p));
            lines.push(kv(
                "Backends",
                &if ag.agent_jail_backends.is_empty() {
                    "none".to_string()
                } else {
                    ag.agent_jail_backends.join(", ")
                },
                p,
            ));
            if let Some(policy) = &app.snapshot.policy {
                if let Some(pa) = policy.jail.agents.get(selected_agent) {
                    lines.push(kv("Agent RW dirs", &pa.rw_dirs.join(", "), p));
                    if !pa.rw_files.is_empty() {
                        lines.push(kv("Agent RW files", &pa.rw_files.join(", "), p));
                    }
                    let own = if pa.own_auth_files.is_empty() {
                        "(none)".to_string()
                    } else {
                        pa.own_auth_files.join(", ")
                    };
                    lines.push(kv("Own Auth", &own, p));
                }
                lines.push(kv("Common RW", &policy.jail.common_rw_dirs.join(", "), p));
                if !policy.jail.machine_rw_dirs.is_empty() {
                    lines.push(kv("Pixi RW", &policy.jail.machine_rw_dirs.join(", "), p));
                }
                lines.push(kv("Masked Dirs", &policy.secrets.masked_dirs.join(", "), p));
                lines.push(kv(
                    "Masked Files",
                    &format!(
                        "{} entries + ~/.ssh private keys",
                        policy.secrets.masked_files.len()
                    ),
                    p,
                ));
            }
            format!("Agent · {selected_agent}")
        }
        Some(ToolItemKind::Toolchain(row_idx)) => {
            let tc = &app.snapshot.report.checks.toolchain;
            if let Some(row) = app.toolchain_rows.get(row_idx) {
                lines.push(kv("Package", &format!("{}:{}", row.layer, row.id), p));
                for (label, values) in row.tags.fields() {
                    if !values.is_empty() {
                        lines.push(kv(label, &values.join(", "), p));
                    }
                }
                for group in app
                    .library
                    .groups
                    .iter()
                    .skip(1)
                    .filter(|g| !g.heading && g.members.contains(&row_idx))
                {
                    lines.push(kv("Collection", &group.path, p));
                }
                lines.push(kv("Layer", row.layer, p));
                lines.push(kv("Source", &row.detail, p));
                lines.push(kv("Status", &row.status, p));
                for name in app.inventory.plugins(row) {
                    lines.push(kv("Declared plugin", name, p));
                }
                if row.managed_by_sync() {
                    lines.push(kv("Managed by", "dotfiles sync", p));
                }
                if let Some(upgrade) = &row.upgrade {
                    let ust = &upgrade.status;
                    let target = upgrade.new.as_deref().unwrap_or("-");
                    let bump = upgrade
                        .bump
                        .as_deref()
                        .map(|b| format!(" [{b}]"))
                        .unwrap_or_default();
                    lines.push(kv("Upstream", &format!("{ust} → {target}{bump}"), p));
                    if let Some(note) = upgrade.note.as_deref()
                        && !note.is_empty()
                    {
                        lines.push(kv("Detail", note, p));
                    }
                }
                if row.category == "mise"
                    && let Some(spec) = app.snapshot.data.as_ref().and_then(|d| d.mise.get(&row.id))
                    && !spec.description.is_empty()
                {
                    lines.push(kv("Notes", &spec.description, p));
                }
            }
            lines.push(Line::raw(""));
            lines.push(section_heading("Managers", p));
            lines.push(kv("pixi", tc.pixi.as_deref().unwrap_or("missing"), p));
            lines.push(kv("mise", tc.mise.as_deref().unwrap_or("missing"), p));
            if let Some(sum) = app.upgrade_probe_summary.as_deref() {
                lines.push(kv("Probe", sum, p));
            }
            "Package Detail".to_string()
        }
        None => {
            lines.push(Line::from(Span::styled(
                "No item selected.",
                Style::default().fg(p.fg),
            )));
            app.tab.label().to_string()
        }
    };

    render_inspector_panel(frame, app, ctx, right, &title, Vec::new(), lines);
}

fn machine_page_tabs(
    area: Rect,
    pages: &[MachineDocPage],
    active_idx: usize,
    targets: &mut Vec<(Rect, ClickTarget)>,
    p: TuiTheme,
) -> [Line<'static>; 2] {
    let mut tabs = Line::default();
    let mut active = None;
    let mut first = active_idx;
    let mut used = display_width(&pages[first].label);
    while first > 0 {
        used += 2 + display_width(&pages[first - 1].label);
        if used > area.width as usize {
            break;
        }
        first -= 1;
    }
    for (i, pg) in pages.iter().enumerate().skip(first) {
        if i > first {
            tabs.push_span("  ");
        }
        let start = tabs.width();
        let end = start + display_width(&pg.label);
        let style = if i == active_idx {
            active = Some((start, end));
            Style::default().fg(p.primary).add_modifier(Modifier::BOLD)
        } else {
            Style::default().fg(p.fg_muted)
        };
        tabs.push_span(Span::styled(pg.label.clone(), style));
        if start < area.width as usize {
            let width = end.min(area.width as usize) - start;
            targets.push((
                Rect::new(area.x + start as u16, area.y, width as u16, 2),
                ClickTarget::MachinePage(i),
            ));
        }
    }
    let mut hint = Line::default();
    if pages.len() > 1 {
        hint.push_span(Span::styled("[/]", p.fg_bright));
        hint.push_span(Span::styled(" page   ", p.fg_muted));
    }
    hint.push_span(Span::styled("e", p.fg_bright));
    hint.push_span(Span::styled(" edit", p.fg_muted));
    let gap = (area.width as usize).saturating_sub(tabs.width() + hint.width());
    if gap >= 3 {
        tabs.push_span(" ".repeat(gap));
        tabs.spans.extend(hint.spans);
    }
    [tabs, tab_rule(area.width as usize, active, p)]
}

fn render_machines(frame: &mut Frame, app: &mut App, ctx: RenderCtx, area: Rect) {
    let p = ctx.p;
    let g = app.glyphs;
    let (left, right) = split_workspace(frame, ctx, area);
    let (lhdr, lbody) = split_pane_header(left);

    let physical_count = app
        .machine_names
        .iter()
        .filter(|name| {
            app.snapshot
                .data
                .as_ref()
                .and_then(|d| d.machines.get(*name))
                .is_none_or(|m| !m.is_virtual)
        })
        .count();
    let virtual_count = app.machine_names.len().saturating_sub(physical_count);
    let right_hint = if virtual_count > 0 {
        format!("{physical_count} hosts · {virtual_count} virtual")
    } else {
        format!("{physical_count} hosts")
    };
    render_pane_header(frame, ctx, lhdr, "Machines", right_hint);

    let current = app
        .snapshot
        .report
        .checks
        .chezmoi
        .machine
        .as_deref()
        .unwrap_or("");

    let layout = ListLayout::new(lbody, p);
    let mut items = Vec::with_capacity(app.machine_entries.len() + 3);
    let mut emitted_physical = false;
    let mut emitted_virtual = false;
    let mut emitted_shared = false;

    for (idx, entry) in app.machine_entries.iter().enumerate() {
        match entry {
            MachineListEntry::Host(name) => {
                let spec = app.snapshot.data.as_ref().and_then(|d| d.machines.get(name));
                let is_virtual = spec.is_some_and(|m| m.is_virtual);
                if !is_virtual && !emitted_physical {
                    items.push(layout.group_header("Managed Hosts", false));
                    emitted_physical = true;
                } else if is_virtual && !emitted_virtual {
                    items.push(layout.group_header("Virtual Profiles", emitted_physical));
                    emitted_virtual = true;
                }

                let is_cur = name == current;
                let bundle_count = spec.map(|m| m.bundles.len()).unwrap_or(0);
                let mut status = match app.machine_docs.get(name) {
                    Some(MachineDocAvailability::Available(pages)) => {
                        vec![Span::styled(format!("{} docs", pages.len()), p.vcs)]
                    }
                    Some(MachineDocAvailability::EncryptedUnavailable) => {
                        vec![Span::styled("locked", p.fg_muted)]
                    }
                    _ => Vec::new(),
                };
                if status.is_empty() {
                    status.push(Span::styled(format!("{bundle_count}b"), p.info));
                } else if !is_virtual {
                    status.push(Span::styled(format!(" · {bundle_count}b"), p.fg));
                }
                let title = if is_virtual {
                    Span::styled(name.clone(), p.fg)
                } else {
                    layout.title(name)
                };
                let icon = if is_cur { "◉" } else { " " };
                items.push(layout.single_line_row(idx, (icon, p.ok), title, Line::from(status)));
            }
            MachineListEntry::SharedNetwork => {
                if !emitted_shared {
                    items.push(
                        layout.group_header("Shared Docs", emitted_physical || emitted_virtual),
                    );
                    emitted_shared = true;
                }

                let doc_badge = match &app.shared_network_docs {
                    MachineDocAvailability::Available(pages) => {
                        (format!("{} docs", pages.len()), p.vcs)
                    }
                    _ => ("locked".to_string(), p.fg_muted),
                };
                items.push(layout.single_line_row(
                    idx,
                    (" ", p.info),
                    layout.title("network"),
                    Span::styled(doc_badge.0, doc_badge.1),
                ));
            }
        }
    }

    render_selectable_list(
        frame,
        &mut app.click_targets,
        ctx,
        lbody,
        items,
        app.machine_idx,
    );

    // Right inspector: compact pinned Profile + sub-page tab bar + scrollable Skill Doc reader.
    let Some(entry) = app.selected_machine_entry().cloned() else {
        render_inspector_panel(
            frame,
            app,
            ctx,
            right,
            "Machine Profile",
            Vec::new(),
            Vec::new(),
        );
        return;
    };
    let (name, spec, title) = match entry {
        MachineListEntry::Host(host_name) => {
            let s = app
                .snapshot
                .data
                .as_ref()
                .and_then(|d| d.machines.get(&host_name))
                .cloned();
            let t = format!("Machine · {host_name}");
            (host_name, s, t)
        }
        MachineListEntry::SharedNetwork => (
            "network".to_string(),
            None,
            "Shared · Network Docs".to_string(),
        ),
    };
    let availability = app.selected_machine_docs();

    // Compact profile summary metadata chips.
    let mut profile_header_lines: Vec<Line<'static>> = Vec::new();
    if let Some(ref s) = spec {
        if !s.description.is_empty() {
            profile_header_lines.push(Line::from(Span::styled(
                s.description.clone(),
                Style::default().fg(p.fg_bright),
            )));
        }
        let mut meta: Vec<String> = Vec::new();
        meta.push(if s.sudo { "sudo".to_string() } else { "rootless".to_string() });
        if s.manage_system {
            meta.push("manage /".to_string());
        }
        adapters::machine_tags(s, &mut meta);
        if !s.herdr_machines.is_empty() {
            meta.push(format!("herdr:{}", s.herdr_machines.join(",")));
        }
        let bundles_txt = if s.bundles.is_empty() {
            "(none)".to_string()
        } else {
            s.bundles.join(" · ")
        };
        profile_header_lines.push(Line::from(vec![
            Span::styled(meta.join(" · "), Style::default().fg(p.info)),
            Span::styled("   │   ", Style::default().fg(p.rule)),
            Span::styled(bundles_txt, Style::default().fg(p.vcs)),
        ]));
    } else if name == "network" {
        profile_header_lines.push(Line::from(Span::styled(
            "Cross-machine routes, network channels and proxy configuration",
            Style::default().fg(p.fg_bright),
        )));
    }

    match availability {
        MachineDocAvailability::Available(pages) if !pages.is_empty() => {
            let active_idx = app.machine_doc_tab_idx.min(pages.len() - 1);
            let active_page = &pages[active_idx];

            let (_, body) = split_pane_header(right);
            let mut pinned = Vec::new();
            // Keep the page selector visible even when the profile has to scroll.
            if body.height as usize >= profile_header_lines.len() + 4 {
                pinned.append(&mut profile_header_lines);
            }
            if body.height >= 3 {
                let bar = Rect {
                    y: body.y + pinned.len() as u16,
                    height: 2,
                    ..body
                };
                pinned.extend(machine_page_tabs(
                    bar,
                    &pages,
                    active_idx,
                    &mut app.click_targets,
                    p,
                ));
            }

            // Build scrollable body lines (privacy masked OR live Markdown).
            let mut doc_lines = profile_header_lines;
            if app.mask_ips {
                doc_lines.push(Line::raw(""));
                doc_lines.push(Line::from(vec![
                    Span::styled(
                        format!("{}  Privacy mode is ON ", g.warn),
                        Style::default().fg(p.warn).add_modifier(Modifier::BOLD),
                    ),
                    Span::styled("(press m to show)", Style::default().fg(p.fg)),
                ]));
                doc_lines.push(Line::raw(""));
                doc_lines.push(Line::from(Span::styled(
                    format!(
                        "Encrypted skill docs for `{name}` are hidden while screen-sharing."
                    ),
                    Style::default().fg(p.fg_bright),
                )));
                let page_names: Vec<&str> = pages.iter().map(|pg| pg.label.as_str()).collect();
                doc_lines.push(kv("Available Pages", &page_names.join(" · "), p));
                doc_lines.push(kv("Active Source", &active_page.rel_path, p));
            } else {
                match app.machine_doc_cache.get(&active_page.abs_path) {
                    None => doc_lines.push(Line::raw("Loading document…")),
                    Some(Ok(content)) => {
                        doc_lines.extend(render_markdown_lines(content, p, g));
                    }
                    Some(Err(err)) => {
                        doc_lines.push(Line::from(Span::styled(
                            format!("{}  Failed to read {}: {err}", g.warn, active_page.rel_path),
                            Style::default().fg(p.warn),
                        )));
                    }
                }
                if let Some(ref s) = spec
                    && (!s.pixi.cache_dir.is_empty()
                        || !s.pixi.detached_environments.is_empty())
                {
                    doc_lines.push(Line::raw(""));
                    doc_lines.push(section_heading("Pixi Relocations (RW in agent-jail)", p));
                    if !s.pixi.cache_dir.is_empty() {
                        doc_lines.push(kv("cacheDir", &s.pixi.cache_dir, p));
                    }
                    if !s.pixi.detached_environments.is_empty() {
                        doc_lines.push(kv("detachedEnvs", &s.pixi.detached_environments, p));
                    }
                    if !s.pixi.repodata_dir.is_empty() {
                        doc_lines.push(kv("repodataDir", &s.pixi.repodata_dir, p));
                    }
                }
                doc_lines.push(Line::raw(""));
                doc_lines.push(Line::from(Span::styled(
                    format!("Source: ~/{}  (edit with `e`, then `chezmoi re-add`)", active_page.rel_path),
                    Style::default().fg(p.fg_muted),
                )));
            }

            render_inspector_panel(frame, app, ctx, right, &title, pinned, doc_lines);
        }
        other => {
            let mut lines: Vec<Line<'static>> = Vec::new();
            if let Some(ref s) = spec {
                lines.push(kv("Machine", &name, p));
                lines.push(kv(
                    "Kind",
                    if s.is_virtual {
                        "virtual / CI profile"
                    } else {
                        "physical / managed host"
                    },
                    p,
                ));
                lines.push(kv("Role", &s.description, p));
                lines.push(kv("Sudo", if s.sudo { "yes" } else { "no (rootless)" }, p));
                push_rows(&mut lines, &adapters::machine_rows(s), app, p);
                if !s.herdr_machines.is_empty() {
                    lines.push(kv("Herdr Peers", &s.herdr_machines.join(" · "), p));
                }
                if !s.docs.is_empty() {
                    lines.push(kv("Skill Doc", &s.docs, p));
                }
                lines.push(Line::raw(""));
                lines.push(section_heading("Selected Bundles", p));
                lines.push(Line::from(Span::styled(
                    if s.bundles.is_empty() {
                        "(none)".to_string()
                    } else {
                        s.bundles.join(" · ")
                    },
                    Style::default().fg(p.vcs),
                )));
                if !s.pixi.cache_dir.is_empty() || !s.pixi.detached_environments.is_empty() {
                    lines.push(Line::raw(""));
                    lines.push(section_heading("Pixi Relocations (RW in agent-jail)", p));
                    if !s.pixi.cache_dir.is_empty() {
                        lines.push(kv("cacheDir", &s.pixi.cache_dir, p));
                    }
                    if !s.pixi.detached_environments.is_empty() {
                        lines.push(kv("detachedEnvs", &s.pixi.detached_environments, p));
                    }
                    if !s.pixi.repodata_dir.is_empty() {
                        lines.push(kv("repodataDir", &s.pixi.repodata_dir, p));
                    }
                }
            }
            if matches!(other, MachineDocAvailability::EncryptedUnavailable) {
                lines.push(Line::raw(""));
                lines.push(section_heading("Skill Reference Docs", p));
                lines.push(Line::from(Span::styled(
                    format!(
                        "{}  Encrypted skill docs are unavailable on this host (no age key deployed).",
                        g.info
                    ),
                    Style::default().fg(p.fg),
                )));
            }
            render_inspector_panel(frame, app, ctx, right, &title, Vec::new(), lines);
        }
    }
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

fn render_topology_canvas(frame: &mut Frame, app: &mut App, ctx: RenderCtx, area: Rect) {
    app.topology_rect = area;
    if area.width == 0 || area.height == 0 {
        return;
    }
    let p = ctx.p;
    let inner = inset_horizontal(area, 1, 1);
    if inner.width == 0 || inner.height == 0 {
        return;
    }

    let (hdr, body) = split_pane_header(inner);
    let view = app.topology.view(app.topology_view, body);
    let title = match (view, app.mask_ips) {
        (TopologyView::Layered, true) => "Topology · Global · Masked",
        (TopologyView::Layered, false) => "Topology · Global",
        (TopologyView::Local, true) => "Topology · Local · Masked",
        (TopologyView::Local, false) => "Topology · Local",
    };
    let view_hint = match view {
        TopologyView::Layered => " local routes",
        TopologyView::Local => " global map",
    };
    let mut hint = Line::default();
    if app.probe_in_flight {
        hint.push_span("probing · ");
    }
    hint.push_span(Span::styled("v", p.fg_bright));
    hint.push_span(Span::styled(view_hint, p.fg_muted));
    render_pane_header(frame, ctx, hdr, title, hint);
    app.topology.draw(frame.buffer_mut(), body, app, p, view);
}

fn push_latency_block(
    lines: &mut Vec<Line<'static>>,
    title: &str,
    series: Option<&LatencySeries>,
    paused_note: Option<&str>,
    warn_ms: f64,
    p: TuiTheme,
) {
    lines.push(Line::raw(""));
    lines.push(section_heading(title, p));
    if let Some(note) = paused_note {
        lines.push(Line::from(Span::styled(
            format!("  {note}"),
            Style::default().fg(p.fg),
        )));
        return;
    }
    let Some(s) = series.filter(|ser| !ser.samples.is_empty()) else {
        lines.push(Line::from(Span::styled(
            "  collecting live samples...",
            Style::default().fg(p.fg),
        )));
        return;
    };
    let st = s.stats();
    let spark = s.sparkline(34, warn_ms);
    let mut spark_spans = vec![Span::raw("  ")];
    for (ch, kind) in spark {
        let col = match kind {
            SparkSampleKind::Ok => p.ok,
            SparkSampleKind::Warn => p.warn,
            SparkSampleKind::Loss => p.error,
        };
        spark_spans.push(Span::styled(ch.to_string(), Style::default().fg(col)));
    }
    let latest_str = match st.latest_ms {
        Some(ms) => format!("  {}", format_ms(ms)),
        None => "  timeout".to_string(),
    };
    let latest_col = match st.latest_ms {
        Some(ms) if ms >= warn_ms => p.warn,
        Some(_) => p.ok,
        None => p.error,
    };
    spark_spans.push(Span::styled(
        latest_str,
        Style::default().fg(latest_col).add_modifier(Modifier::BOLD),
    ));
    lines.push(Line::from(spark_spans));

    let fmt_opt = |v: Option<f64>| v.map(format_ms).unwrap_or_else(|| "-".to_string());
    let jitter_str = st
        .jitter_ms
        .map(|j| format!("±{}", format_ms(j)))
        .unwrap_or_else(|| "-".to_string());
    lines.push(kv(
        "Min / Avg / Max",
        &format!(
            "{} / {} / {}",
            fmt_opt(st.min_ms),
            fmt_opt(st.avg_ms),
            fmt_opt(st.max_ms)
        ),
        p,
    ));
    lines.push(kv(
        "Jitter / Loss",
        &format!(
            "{jitter_str} · {:.1}% ({}/{} ok)",
            st.loss_pct, st.received, st.total
        ),
        p,
    ));
}

fn push_interface_block(
    lines: &mut Vec<Line<'static>>,
    iface: &InterfaceInfo,
    rate: Option<&InterfaceRateState>,
    mask_ips: bool,
    p: TuiTheme,
) {
    let ip_str = iface
        .ipv4
        .as_deref()
        .map(|ip| private(ip, mask_ips))
        .unwrap_or_else(|| "no ipv4".to_string());
    let mtu_str = iface.mtu.map(|m| format!(" · MTU {m}")).unwrap_or_default();
    let st_col = if iface.up { p.ok } else { p.fg_muted };
    lines.push(Line::from(vec![
        Span::styled(
            format!("{} ", if iface.up { "●" } else { "○" }),
            Style::default().fg(st_col),
        ),
        Span::styled(
            iface.name.clone(),
            Style::default()
                .fg(p.fg_bright)
                .add_modifier(Modifier::BOLD),
        ),
        Span::styled(
            format!(" ({})  {ip_str}{mtu_str}", iface.kind),
            Style::default().fg(p.fg),
        ),
    ]));
    let (rx_rate, tx_rate, rx_spark, tx_spark) = match rate {
        Some(r) => (
            format_rate(r.rx_bps),
            format_rate(r.tx_bps),
            InterfaceRateState::sparkline_bytes(&r.rx_history, 16),
            InterfaceRateState::sparkline_bytes(&r.tx_history, 16),
        ),
        None => (
            "0 B/s".to_string(),
            "0 B/s".to_string(),
            String::new(),
            String::new(),
        ),
    };
    lines.push(Line::from(vec![
        Span::styled("  RX ", Style::default().fg(p.ok)),
        Span::styled(format!("{rx_rate:<12} "), Style::default().fg(p.fg_bright)),
        Span::styled(format!("{rx_spark:<16} "), Style::default().fg(p.ok)),
        Span::styled(format!("total {}", format_bytes(iface.rx_bytes)), Style::default().fg(p.fg)),
    ]));
    lines.push(Line::from(vec![
        Span::styled("  TX ", Style::default().fg(p.info)),
        Span::styled(format!("{tx_rate:<12} "), Style::default().fg(p.fg_bright)),
        Span::styled(format!("{tx_spark:<16} "), Style::default().fg(p.info)),
        Span::styled(format!("total {}", format_bytes(iface.tx_bytes)), Style::default().fg(p.fg)),
    ]));
}

fn render_network(frame: &mut Frame, app: &mut App, ctx: RenderCtx, area: Rect) {
    if area.width == 0 || area.height == 0 {
        return;
    }
    let p = ctx.p;
    let bottom_area = if area.height >= 12 {
        let height = if area.height >= 19 && area.width >= 80 {
            app.topology.height(area, app.topology_view)
        } else {
            4
        };
        let [canvas, divider, workspace] = Layout::vertical([
            Constraint::Length(height),
            Constraint::Length(1),
            Constraint::Min(0),
        ])
        .areas(area);
        render_topology_canvas(frame, app, ctx, canvas);
        frame.render_widget(
            Span::styled("─".repeat(divider.width as usize), p.rule),
            divider,
        );
        workspace
    } else {
        area
    };
    let (left, right) = split_workspace(frame, ctx, bottom_area);
    let (lhdr, lbody) = split_pane_header(left);

    let net = &app.snapshot.network;
    let live_rate_hint = if app.herdr_probe_in_flight {
        "probing herdr".to_string()
    } else {
        net.underlay
            .default_iface
            .as_deref()
            .and_then(|d| app.iface_rates.get(d))
            .filter(|r| r.rx_bps >= 1.0 || r.tx_bps >= 1.0)
            .map(|r| format!("↓{} ↑{}", format_rate(r.rx_bps), format_rate(r.tx_bps)))
            .unwrap_or_default()
    };
    render_pane_header(frame, ctx, lhdr, "Network", live_rate_hint);

    let machine = if net.machine.is_empty() {
        app.snapshot
            .report
            .checks
            .chezmoi
            .machine
            .as_deref()
            .unwrap_or("host")
    } else {
        net.machine.as_str()
    };

    let layout = ListLayout::new(lbody, p);
    let has_connections = app.network_items.iter().any(NetworkItemKind::is_connection);
    let has_herdr = app.network_items.iter().any(NetworkItemKind::is_herdr);
    let has_hosts = app.network_items.iter().any(NetworkItemKind::is_host);
    let est_rows: usize = app
        .network_items
        .iter()
        .map(|k| if k.is_herdr() { 1 } else { 2 })
        .sum::<usize>()
        + usize::from(has_connections)
        + usize::from(has_herdr)
        + usize::from(has_hosts);
    let group_top_gap = est_rows + 2 <= lbody.height as usize;

    let mut items = Vec::with_capacity(app.network_items.len() + 3);
    let mut emitted_connections = false;
    let mut emitted_herdr = false;
    let mut emitted_hosts = false;

    for (idx, kind) in app.network_items.iter().enumerate() {
        if kind.is_connection() && !emitted_connections {
            items.push(layout.group_header("Connections", false));
            emitted_connections = true;
        } else if kind.is_herdr() && !emitted_herdr {
            items.push(
                layout.group_header("Herdr Federation", emitted_connections && group_top_gap),
            );
            emitted_herdr = true;
        } else if kind.is_host() && !emitted_hosts {
            items.push(layout.group_header(
                "Hosts",
                (emitted_connections || emitted_herdr) && group_top_gap,
            ));
            emitted_hosts = true;
        }

        if let NetworkItemKind::HerdrFederation(key) = kind {
            let g = app.glyphs;
            if let Some(entry) = app.snapshot.herdr.entries.iter().find(|e| &e.key == key) {
                let (icon, col, state_lbl) = if !entry.saved {
                    ("+", p.warn, "not added".to_string())
                } else if !entry.enabled {
                    (g.off, p.fg_muted, "disabled".to_string())
                } else if let Some(st) = entry.probe_status.as_deref() {
                    match st {
                        "ready" | "connected" | "online" | "ok" => (g.on, p.ok, st.to_string()),
                        "disabled" => (g.off, p.fg_muted, st.to_string()),
                        _ => (g.warn, p.warn, st.to_string()),
                    }
                } else {
                    (g.on, p.ok, "enabled".to_string())
                };
                let origin = if entry.declared { "declared" } else { "extra" };
                let mut status = vec![Span::styled(state_lbl, col)];
                if layout.content_width() >= 2 + 8 + status[0].width() + 3 + display_width(origin) {
                    status.push(Span::styled(format!(" · {origin}"), p.info));
                }
                let icon = if entry.selected && entry.saved && entry.enabled {
                    "◉"
                } else {
                    icon
                };
                items.push(layout.single_line_row(
                    idx,
                    (icon, col),
                    layout.title(&entry.name),
                    Line::from(status),
                ));
            } else {
                items.push(layout.single_line_row(idx, (" ", p.fg), layout.title(key), ""));
            }
            continue;
        }

        let (icon, col, state_txt, title, sub) = match kind {
            NetworkItemKind::HerdrFederation(_) => unreachable!(),
            NetworkItemKind::LocalHost => {
                let rate_txt = net
                    .underlay
                    .default_iface
                    .as_deref()
                    .and_then(|d| app.iface_rates.get(d))
                    .filter(|r| r.rx_bps >= 1.0 || r.tx_bps >= 1.0)
                    .map(|r| {
                        format!(
                            "this host · ↓{} ↑{}",
                            format_rate(r.rx_bps),
                            format_rate(r.tx_bps)
                        )
                    })
                    .unwrap_or_else(|| "this host · local interfaces".to_string());
                let (st_lbl, c) = match net.underlay.mode.as_str() {
                    "offline" => ("offline", p.warn),
                    "campus-lan" => ("campus lan", p.ok),
                    _ => ("online", p.ok),
                };
                (
                    "◉",
                    c,
                    st_lbl.to_string(),
                    machine.to_string(),
                    rate_txt,
                )
            }
            NetworkItemKind::Connection(i) => {
                items.push(layout.control_card(idx, &app.connection_cards[*i], app));
                continue;
            }
            NetworkItemKind::Peer(name) => {
                if let Some(peer) = net.peers.iter().find(|pr| pr.name == *name) {
                    let (st, rtt) = classify_peer_visual(app, peer);
                    let (ic, col, state_s) = match st {
                        PeerVisualState::Live => {
                            (app.glyphs.on, p.ok, rtt.map(format_ms).unwrap_or_default())
                        }
                        PeerVisualState::Warn => (
                            app.glyphs.on,
                            p.warn,
                            rtt.map(format_ms).unwrap_or_default(),
                        ),
                        PeerVisualState::Unreachable => {
                            (app.glyphs.warn, p.warn, "unreachable".to_string())
                        }
                        PeerVisualState::Unrouted | PeerVisualState::Pending => {
                            (app.glyphs.off, p.fg_muted, String::new())
                        }
                    };
                    let mut badges: Vec<String> = Vec::new();
                    let route_lbl = semantic_route_label(net, &peer.route_kind);
                    if !route_lbl.is_empty() {
                        badges.push(route_lbl.to_string());
                    }
                    match peer.mux_state {
                        MuxState::Alive { .. } => badges.push("ssh mux".to_string()),
                        MuxState::Stale => badges.push("ssh mux!".to_string()),
                        MuxState::None => {}
                    }
                    if !peer.mosh_pids.is_empty() {
                        badges.push(if peer.mosh_pids.len() == 1 {
                            "mosh".to_string()
                        } else {
                            format!("mosh×{}", peer.mosh_pids.len())
                        });
                    }
                    (ic, col, state_s, peer.name.clone(), badges.join(" · "))
                } else {
                    (app.glyphs.off, p.fg_muted, String::new(), name.clone(), String::new())
                }
            }
        };

        items.push(layout.two_line_card(
            idx,
            (icon, col),
            &title,
            Span::styled(state_txt, col),
            (&sub, p.fg),
        ));
    }
    render_selectable_list(
        frame,
        &mut app.click_targets,
        ctx,
        lbody,
        items,
        app.network_idx,
    );

    let mut lines: Vec<Line<'static>> = Vec::new();
    let title = match app.network_items.get(app.network_idx) {
        Some(NetworkItemKind::LocalHost) => {
            lines.push(kv("Host", machine, p));
            lines.push(kv("Access Mode", &net.underlay.mode, p));
            lines.push(kv(
                "Default Route",
                net.underlay.default_iface.as_deref().unwrap_or("none"),
                p,
            ));
            if let Some(row) = adapters::service(app, machine, true) {
                push_rows(&mut lines, &[row], app, p);
            }
            lines.push(Line::raw(""));
            lines.push(section_heading("Interfaces & Live Throughput (/proc/net/dev)", p));
            if net.underlay.interfaces.is_empty() {
                lines.push(Line::from(Span::styled(
                    "  No active network interfaces detected.",
                    Style::default().fg(p.fg),
                )));
            } else {
                for iface in &net.underlay.interfaces {
                    push_interface_block(
                        &mut lines,
                        iface,
                        app.iface_rates.get(&iface.name),
                        app.mask_ips,
                        p,
                    );
                }
            }
            "Local Interfaces".to_string()
        }
        Some(NetworkItemKind::Connection(i)) => {
            let card = &app.connection_cards[*i];
            push_card(&mut lines, card, app, p);
            card.heading.clone()
        }
        Some(NetworkItemKind::Peer(name)) => {
            if let Some(peer) = net.peers.iter().find(|pr| pr.name == *name) {
                lines.push(kv("SSH Alias", &peer.alias, p));
                lines.push(kv(
                    "Endpoint",
                    &format!("{}:{}", private(&peer.hostname, app.mask_ips), peer.port),
                    p,
                ));
                push_rows(&mut lines, &adapters::peer_rows(peer, app.mask_ips), app, p);
                if let Some(fb) = &peer.fallback_alias {
                    lines.push(kv(
                        "Fallback Alias",
                        if app.mask_ips { "***" } else { fb },
                        p,
                    ));
                }
                if let Some(row) = adapters::service(app, &peer.name, false) {
                    push_rows(&mut lines, &[row], app, p);
                }

                let paused_note = if peer.is_campus && net.underlay.mode == "off-campus" {
                    Some("campus route unavailable")
                } else if peer.probe_ip.is_none() {
                    Some("indirect route (no direct L3 ICMP probe IP)")
                } else {
                    None
                };
                push_latency_block(
                    &mut lines,
                    "Live RTT Latency",
                    app.latency_history.get(&peer.name),
                    paused_note,
                    warn_rtt_threshold_ms(peer.is_campus),
                    p,
                );

                lines.push(Line::raw(""));
                lines.push(section_heading("Active Sessions (SSH Mux & Mosh)", p));
                let mux_str = match &peer.mux_state {
                    MuxState::Alive { pid: Some(pid) } => {
                        format!("active (pid {pid}) — press 'x' to close")
                    }
                    MuxState::Alive { pid: None } => "active — press 'x' to close".to_string(),
                    MuxState::Stale => "stale socket detected — press 'x' to clean".to_string(),
                    MuxState::None => "none".to_string(),
                };
                lines.push(kv("ControlMaster", &mux_str, p));
                if let Some(cp) = &peer.control_path {
                    lines.push(kv("ControlPath", if app.mask_ips { "***" } else { cp }, p));
                }
                let mosh_str = if peer.mosh_pids.is_empty() {
                    "none".to_string()
                } else {
                    let pids = peer
                        .mosh_pids
                        .iter()
                        .map(u32::to_string)
                        .collect::<Vec<_>>()
                        .join(", ");
                    format!("{} active (pid {pids})", peer.mosh_pids.len())
                };
                lines.push(kv("Mosh Clients", &mosh_str, p));
            }
            "Peer Telemetry".to_string()
        }
        Some(NetworkItemKind::HerdrFederation(key)) => {
            if let Some(entry) = app.snapshot.herdr.entries.iter().find(|e| &e.key == key) {
                lines.push(section_heading("Herdr SSH Federation", p));
                lines.push(kv("Label", &entry.name, p));
                lines.push(kv("SSH Target", &entry.target, p));
                lines.push(kv("Remote Session", &entry.session, p));
                lines.push(kv(
                    "Origin",
                    if entry.declared {
                        "declared in machines.toml (herdrMachines)"
                    } else {
                        "manual / extra saved machine"
                    },
                    p,
                ));
                let state_desc = if !entry.saved {
                    "not added (press Space to add, or s to sync all)"
                } else if entry.enabled {
                    "saved · enabled"
                } else {
                    "saved · disabled (preserved by sync)"
                };
                lines.push(kv("State", state_desc, p));
                if let Some(id) = &entry.profile_id {
                    lines.push(kv("Profile ID", id, p));
                }
                if entry.selected {
                    lines.push(kv("Client Focus", "currently selected endpoint", p));
                }
                if let Some(st) = &entry.probe_status {
                    lines.push(kv("Reachability", st, p));
                } else if entry.saved {
                    lines.push(kv("Reachability", "not probed (press p to probe)", p));
                }
                if let Some(err) = &entry.probe_error {
                    lines.push(Line::from(vec![
                        Span::styled(format!("{:<16} ", "Probe Error"), Style::default().fg(p.fg)),
                        Span::styled(err.clone(), Style::default().fg(p.warn)),
                    ]));
                }

                let h = &app.snapshot.herdr.health;
                lines.push(Line::raw(""));
                lines.push(section_heading("Local Herdr Health", p));
                lines.push(kv(
                    "~/.local/bin",
                    if h.local_bin_symlink_ok {
                        h.local_bin_target
                            .as_deref()
                            .unwrap_or("ok (executable)")
                    } else {
                        "missing or broken (run dotfiles sync)"
                    },
                    p,
                ));
                lines.push(kv(
                    "Nav/SB Plugin",
                    if h.plugin_linked && h.plugin_enabled && h.plugin_scrollback_overlay {
                        "dotfiles.herdr-nav enabled (overlay ready)"
                    } else if !h.plugin_linked {
                        "not linked (run dotfiles sync)"
                    } else if !h.plugin_enabled {
                        "disabled"
                    } else {
                        "outdated (run dotfiles sync)"
                    },
                    p,
                ));

                if let Some(spec) = app
                    .snapshot
                    .data
                    .as_ref()
                    .and_then(|d| d.machines.get(&entry.target))
                {
                    lines.push(Line::raw(""));
                    lines.push(section_heading("Peer Machine Profile", p));
                    lines.push(kv("Role", &spec.description, p));
                    lines.push(kv("Sudo", if spec.sudo { "yes" } else { "no (rootless)" }, p));
                    lines.push(kv("Bundles", &spec.bundles.join(" · "), p));
                    if !spec.docs.is_empty() {
                        lines.push(kv("Skill Doc", &spec.docs, p));
                    }
                }
                format!("Herdr · {}", entry.name)
            } else {
                "Herdr Federation".to_string()
            }
        }
        None => "Network".to_string(),
    };

    render_inspector_panel(frame, app, ctx, right, &title, Vec::new(), lines);
}

fn visual(app: &App, p: TuiTheme, state: State) -> (&'static str, Color) {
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

fn push_rows(lines: &mut Vec<Line<'static>>, rows: &[CardRow], app: &App, p: TuiTheme) {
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

fn push_card(lines: &mut Vec<Line<'static>>, card: &ControlCard, app: &App, p: TuiTheme) {
    push_rows(lines, &card.presentation(app.mask_ips).rows, app, p);
    if let Some(key) = &card.latency_key {
        push_latency_block(
            lines,
            card.latency_title.as_deref().unwrap_or("RTT"),
            app.latency_history.get(key),
            card.latency_paused_msg.as_deref(),
            card.latency_warn_ms.unwrap_or(f64::INFINITY),
            p,
        );
    }
    if let Some((kind, title)) = &card.interface
        && let Some(iface) = app
            .snapshot
            .network
            .underlay
            .interfaces
            .iter()
            .find(|i| i.kind == *kind)
    {
        lines.push(Line::raw(""));
        lines.push(section_heading(title, p));
        push_interface_block(
            lines,
            iface,
            app.iface_rates.get(&iface.name),
            app.mask_ips,
            p,
        );
    }
}

fn render_hardware(frame: &mut Frame, app: &mut App, ctx: RenderCtx, area: Rect) {
    let p = ctx.p;
    let (left, right) = split_workspace(frame, ctx, area);
    let (lhdr, lbody) = split_pane_header(left);

    render_pane_header(
        frame,
        ctx,
        lhdr,
        "Hardware Controls",
        format!("{} active", app.hardware_cards.len()),
    );

    let layout = ListLayout::new(lbody, p);
    let items = app
        .hardware_cards
        .iter()
        .enumerate()
        .map(|(idx, card)| layout.control_card(idx, card, app))
        .collect();
    render_selectable_list(
        frame,
        &mut app.click_targets,
        ctx,
        lbody,
        items,
        app.hardware_idx,
    );

    let mut lines: Vec<Line<'static>> = Vec::new();
    if let Some(card) = app.selected_card() {
        push_card(&mut lines, card, app, p);
        let title = card.heading.clone();
        render_inspector_panel(frame, app, ctx, right, &title, Vec::new(), lines);
    }
}

fn card_hints(app: &App) -> impl Iterator<Item = (&'static str, &str)> {
    app.selected_card().into_iter().flat_map(|card| {
        card.actions
            .iter()
            .map(|a| (a.key.hint(), a.label.as_str()))
    })
}

fn render_footer(frame: &mut Frame, app: &App, ctx: RenderCtx, area: Rect) {
    if area.width == 0 || area.height == 0 {
        return;
    }
    let p = ctx.p;
    let width = area.width as usize;

    // Row 0: subtle horizontal hairline with optional transient status toast (zero PUA glyphs).
    let row0 = Rect {
        x: area.x,
        y: area.y,
        width: area.width,
        height: 1,
    };
    let toast_line = if let Some(raw) = app
        .status_msg
        .as_deref()
        .filter(|s| !s.is_empty() && width >= 8)
    {
        let msg = truncate_to_width(raw, width - 7);
        let rem = width.saturating_sub(display_width(&msg) + 6);
        Line::from(vec![
            Span::styled("── ", p.rule),
            Span::styled(format!("{} ", app.glyphs.step), p.accent),
            Span::styled(format!("{msg} "), p.fg_bright),
            Span::styled("─".repeat(rem), p.rule),
        ])
    } else {
        Line::from(Span::styled("─".repeat(width), Style::default().fg(p.rule)))
    };
    frame.render_widget(Paragraph::new(toast_line).style(ctx.base_style()), row0);

    if area.height < 2 {
        return;
    }

    // Row 1: quiet typographic hints on the left, global `? help   q quit` anchored on the right.
    let mut dynamic_pairs: Vec<(&str, &str)> = Vec::new();
    let pairs: &[(&str, &str)] = if app.jail_path_input.is_some() {
        &[("Enter", "save"), ("Tab", "complete"), ("Esc", "cancel")]
    } else if app.filter_active {
        &[("Enter", "keep filter"), ("Esc", "clear"), ("↑/↓", "select")]
    } else {
        match app.tab {
            Tab::Network => {
                dynamic_pairs.push(("j/k", "select"));
                match app.network_items.get(app.network_idx) {
                    Some(NetworkItemKind::Connection(_)) => dynamic_pairs.extend(card_hints(app)),
                    Some(NetworkItemKind::HerdrFederation(_)) => {
                        if let Some(entry) = app.selected_herdr_entry() {
                            if !entry.saved {
                                dynamic_pairs.push(("Space", "add"));
                                dynamic_pairs.push(("s", "sync"));
                            } else {
                                dynamic_pairs.push((
                                    "Space",
                                    if entry.enabled { "disable" } else { "enable" },
                                ));
                                dynamic_pairs.push(("p", "probe"));
                                dynamic_pairs.push(("R", "reconnect"));
                                dynamic_pairs.push(("s", "sync"));
                                dynamic_pairs.push(("x", "remove"));
                            }
                        }
                    }
                    Some(NetworkItemKind::LocalHost | NetworkItemKind::Peer(_)) | None => {
                        dynamic_pairs.push(("Space", "probe"));
                        if app.selected_peer_has_mux() {
                            dynamic_pairs.push(("x", "reset ssh"));
                        }
                    }
                }
                dynamic_pairs.extend_from_slice(&[
                    ("v", "view"),
                    ("m", if app.mask_ips { "unmask" } else { "mask" }),
                    ("r", "refresh"),
                ]);
                &dynamic_pairs
            }
            Tab::Hardware => {
                dynamic_pairs.push(("j/k", "select"));
                dynamic_pairs.extend(card_hints(app));
                dynamic_pairs.push(("r", "refresh"));
                &dynamic_pairs
            }
            Tab::Machines => {
                dynamic_pairs.push(("j/k", "select"));
                match app.selected_machine_docs() {
                    MachineDocAvailability::Available(pages) => {
                        if pages.len() > 1 {
                            dynamic_pairs.push(("[/]", "page"));
                        }
                        dynamic_pairs.push(("J/K", "scroll"));
                        dynamic_pairs.push(("e", "edit doc"));
                        dynamic_pairs.push(("m", if app.mask_ips { "show" } else { "hide" }));
                    }
                    _ => {
                        dynamic_pairs.push(("J/K", "scroll"));
                    }
                }
                dynamic_pairs.push(("r", "refresh"));
                &dynamic_pairs
            }
            Tab::Safety => &[
                ("j/k", "select"),
                ("x", "jail dry-run"),
                ("s", "sync"),
                ("u", "update"),
                ("d", "diff"),
                ("c", "check"),
                ("r", "refresh"),
            ],
            Tab::Agents if app.selected_tool_item() == Some(ToolItemKind::JailDefaults) => {
                let action = if app.jail_panel_focused { "toggle" } else { "edit" };
                dynamic_pairs.extend([
                    ("Enter/Space", action), ("a/A", "add RO/RW"), ("d", "remove"),
                    ("R", "reset"), ("x", "dry-run"), ("S", "skills"),
                ]);
                if app.jail_panel_focused {
                    dynamic_pairs.push(("Esc", "back"));
                }
                &dynamic_pairs
            }
            Tab::Software | Tab::Agents => {
                dynamic_pairs.push(("/", "filter"));
                dynamic_pairs.push(("j/k", "select"));
                if app.tab == Tab::Agents {
                    dynamic_pairs.push(("x", "jail dry-run"));
                    dynamic_pairs.push(("S", "skills"));
                } else if app.library.focused {
                    dynamic_pairs.push(("]", "software"));
                    dynamic_pairs.push(("Enter", "open"));
                    dynamic_pairs.push(("zM/zR", "fold/unfold"));
                } else {
                    dynamic_pairs.push(("[", "collections"));
                    dynamic_pairs.push(("u", "probe all"));
                    if let Some(ToolItemKind::Toolchain(i)) = app.selected_tool_item()
                        && !app.toolchain_rows[i].managed_by_sync() {
                        dynamic_pairs.push(("U", "upgrade"));
                    }
                    dynamic_pairs.push(("f", "fetch sync"));
                }
                dynamic_pairs.push(("r", "refresh"));
                &dynamic_pairs
            }
            Tab::Themes => &[
                ("j/k", "preview"),
                ("Enter", "apply"),
                ("p", "dry-run"),
                ("r", "refresh"),
            ],
        }
    };

    let right_pairs: &[(&str, &str)] = if app.filter_active || app.jail_path_input.is_some() {
        &[]
    } else {
        &[("?", "help"), ("q", "quit")]
    };
    let row = Rect {
        y: area.y + 1,
        height: 1,
        ..area
    };
    let hints = key_hints(width, p, pairs, right_pairs);
    frame.render_widget(Paragraph::new(hints).style(ctx.base_style()), row);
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
        right_pairs.iter().map(|(k, d)| pair_width(k, d)).sum::<usize>()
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

fn render_help_modal(frame: &mut Frame, app: &mut App, ctx: RenderCtx, area: Rect) {
    if area.width < 12 || area.height < 6 {
        return;
    }
    let p = ctx.p;
    let width = area.width.min(76);
    let height = area.height.min(30);
    let rect = Rect {
        x: area.x + area.width.saturating_sub(width) / 2,
        y: area.y + area.height.saturating_sub(height) / 2,
        width,
        height,
    };
    app.help_modal_rect = rect;
    frame.render_widget(Clear, rect);
    let help_row = |key: &str, val: &str| -> Line<'static> {
        Line::from(vec![
            Span::raw("  "),
            Span::styled(
                format!("{key:<18}  "),
                Style::default().fg(p.fg_bright).add_modifier(Modifier::BOLD),
            ),
            Span::styled(val.to_string(), Style::default().fg(p.fg)),
        ])
    };
    let tabs = app.visible_tabs();
    let mut lines = vec![
        Line::raw(""),
        help_row(&format!("1-{} / Tab / h,l", tabs.len()), "Switch tabs"),
        help_row("j / k / ↑ / ↓", "Move selection (live-previews themes on Themes tab)"),
        help_row("gg / G", "First / last item (Home / End)"),
        help_row("J / K / PgUp,Dn", "Scroll right inspector / skill doc panel"),
        help_row("m", "Privacy mask: hide IPs, skill docs and jail paths"),
        help_row("r", "Async refresh doctor, hardware, network & skill docs"),
        help_row("Space / R / v / e", "Network: toggle/probe · restart · topology view · edit"),
        help_row("s / p / R / x", "Network (Herdr): sync · probe · reconnect · remove (or reset mux)"),
        help_row("[ / ] / e", "Machines: switch skill doc sub-pages · edit active doc in $EDITOR"),
        help_row("x / s / u / d / c", "Safety: jail dry-run · sync · update · chezmoi diff · mise check"),
        help_row("Enter/Space / Esc", "Agents: edit Jail Defaults · toggle · back"),
        help_row("a / A / d / R", "Jail Defaults: add RO / RW · remove · reset"),
        help_row("x / S", "Agents: jail dry-run · skills"),
        help_row("[ / ]", "Software: focus collections / software list"),
        help_row("Enter / za", "Software: toggle group · / search across all branches"),
        help_row("zM / zR", "Software: collapse / expand all"),
        help_row("U / u / f", "Software: upgrade selected · probe all layers · fetch sync"),
        help_row("Enter / p", "Themes: apply selected theme · dry-run diff"),
        Line::raw(""),
        Line::from(vec![
            Span::raw("  "),
            Span::styled("Esc / ? / q", Style::default().fg(p.fg_bright)),
            Span::styled(" close", Style::default().fg(p.fg_muted)),
        ]),
    ];
    if tabs.contains(&Tab::Hardware) {
        lines.insert(
            8,
            help_row(
                "Space / R / e / a",
                "Hardware: toggle · reload · edit config · dotfiles sync",
            ),
        );
    }
    let modal = Paragraph::new(lines)
        .block(
            Block::default()
                .title(Line::from(Span::styled(
                    " Keybindings ",
                    Style::default()
                        .fg(p.fg_bright)
                        .add_modifier(Modifier::BOLD),
                )))
                .borders(Borders::ALL)
                .border_type(BorderType::Rounded)
                .border_style(Style::default().fg(p.fg_muted))
                .style(Style::default().bg(p.surface).fg(p.fg)),
        )
        .wrap(Wrap { trim: false });
    frame.render_widget(modal, rect);
}

fn kv(key: &str, val: &str, p: TuiTheme) -> Line<'static> {
    Line::from(vec![
        Span::styled(format!("{key:<16} "), Style::default().fg(p.fg_muted)),
        Span::styled(val.to_string(), Style::default().fg(p.fg_bright)),
    ])
}

fn section_heading(title: &str, p: TuiTheme) -> Line<'static> {
    Line::from(Span::styled(
        title.to_string(),
        Style::default()
            .fg(p.fg_bright)
            .add_modifier(Modifier::BOLD),
    ))
}
