pub(crate) use super::widgets::{key_hints, pad_to_width, truncate_to_width};
use super::{
    pages,
    widgets::{RenderCtx, display_width},
};
use crate::tui::app::{App, ClickTarget, Tab};
use crate::tui::theme::TuiTheme;
use ratatui::Frame;
use ratatui::layout::{Constraint, Direction, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, BorderType, Borders, Clear, Paragraph, Wrap};

const SPINNER: [&str; 10] = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];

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
        pages::render(frame, app, ctx, chunks[1]);
    }

    render_footer(frame, app, ctx, chunks[2]);

    if app.show_help {
        render_help_modal(frame, app, ctx, area);
    }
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
        let lead = if width >= 20 {
            2
        } else {
            usize::from(width > 2)
        };
        let window_width = |lo: usize, hi: usize| -> usize {
            let left_mark = if lo > 0 { 2 } else { 0 };
            let right_mark = if hi + 1 < tabs.len() { 2 } else { 0 };
            let tabs_w: usize = (lo..=hi).map(|i| display_width(&labels[i])).sum::<usize>()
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

pub(super) fn tab_rule(width: usize, active: Option<(usize, usize)>, p: TuiTheme) -> Line<'static> {
    let (start, end) = active.unwrap_or_default();
    let start = start.min(width);
    let end = end.min(width);
    Line::from(vec![
        Span::styled("▔".repeat(start), p.rule),
        Span::styled("▔".repeat(end - start), p.primary),
        Span::styled("▔".repeat(width - end), p.rule),
    ])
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
    let pairs = if app.filter_active {
        vec![
            ("Enter", "keep filter"),
            ("Esc", "clear"),
            ("↑/↓", "select"),
        ]
    } else {
        pages::footer_hints(app)
    };

    let right_pairs: &[(&str, &str)] = if app.filter_active {
        &[]
    } else {
        &[("?", "help"), ("q", "quit")]
    };
    let row = Rect {
        y: area.y + 1,
        height: 1,
        ..area
    };
    let hints = key_hints(width, p, &pairs, right_pairs);
    frame.render_widget(Paragraph::new(hints).style(ctx.base_style()), row);
}

fn render_help_modal(frame: &mut Frame, app: &mut App, ctx: RenderCtx, area: Rect) {
    if area.width < 12 || area.height < 6 {
        return;
    }
    let p = ctx.p;
    let width = area.width.min(76);
    let height = area.height.min(23);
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
                Style::default()
                    .fg(p.fg_bright)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled(val.to_string(), Style::default().fg(p.fg)),
        ])
    };
    let tabs = app.visible_tabs();
    let mut lines = vec![
        Line::raw(""),
        help_row(&format!("1-{} / Tab / h,l", tabs.len()), "Switch tabs"),
        help_row(
            "j / k / ↑ / ↓",
            "Move selection (live-previews themes on Themes tab)",
        ),
        help_row("gg / G", "First / last item (Home / End)"),
        help_row(
            "J / K / PgUp,Dn",
            "Scroll right inspector / skill doc panel",
        ),
        help_row(
            "m",
            "Global privacy mask (hide IPs & encrypted machine skill docs)",
        ),
        help_row("r", "Async refresh doctor, hardware, network & skill docs"),
        help_row(
            "Space / R / v / e",
            "Network: toggle/probe · restart · topology view · edit",
        ),
        help_row(
            "s / p / R / x",
            "Network (Herdr): sync · probe · reconnect · remove (or reset mux)",
        ),
        help_row(
            "[ / ] / e",
            "Machines: switch skill doc sub-pages · edit active doc in $EDITOR",
        ),
        help_row(
            "x / s / u / d / c",
            "Safety: jail dry-run · sync · update · chezmoi diff · mise check",
        ),
        help_row("[ / ]", "Software: focus collections / software list"),
        help_row(
            "Enter / za",
            "Software: toggle group · / search across all branches",
        ),
        help_row("zM / zR", "Software: collapse / expand all"),
        help_row("x / S", "Agents: jail dry-run · skills"),
        help_row(
            "Enter/Space/d/R",
            "Agents · Jail Defaults: edit/toggle/remove/reset",
        ),
        help_row(
            "U / u / f",
            "Software: upgrade selected · probe all layers · fetch sync",
        ),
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
