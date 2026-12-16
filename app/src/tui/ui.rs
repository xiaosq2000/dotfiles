use super::{
    adapters::{self, PeerVisualState, classify_peer_visual, private},
    cards::{CardRow, ControlCard, State},
};
use crate::network::{
    InterfaceInfo, InterfaceRateState, LatencySeries, MuxState, SparkSampleKind, format_bytes,
    format_ms, format_rate, semantic_route_label, warn_rtt_threshold_ms,
};
use crate::tui::app::{
    AGENT_NAMES, App, MachineListEntry, NetworkItemKind, SafetySection, Tab, ToolItemKind,
    TopologyView,
};
use crate::tui::docs::{MachineDocAvailability, render_markdown_lines};
use crate::tui::theme::{TuiTheme, parse_hex};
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
            "pending" | "off" => self.p.border,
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
            Constraint::Length(header_h), // sleek frameless top nav + hairline underline
            Constraint::Min(0),           // split content area
            Constraint::Length(footer_h), // hairline/toast + keycap footer
        ])
        .split(area);

    render_header(frame, app, ctx, chunks[0]);

    if chunks[1].width > 0 && chunks[1].height > 0 {
        match app.tab {
            Tab::Network => render_network(frame, app, ctx, chunks[1]),
            Tab::Hardware => render_hardware(frame, app, ctx, chunks[1]),
            Tab::Machines => render_machines(frame, app, ctx, chunks[1]),
            Tab::Safety => render_safety(frame, app, ctx, chunks[1]),
            Tab::Tools => render_tools(frame, app, ctx, chunks[1]),
            Tab::Themes => render_themes(frame, app, ctx, chunks[1]),
        }
    }

    render_footer(frame, app, ctx, chunks[2]);

    if app.show_help {
        render_help_modal(frame, app, ctx, area);
    }
}

/// Split main content into `(left_list, right_inspector)` with a subtle 1-cell hairline divider.
fn split_workspace(frame: &mut Frame, ctx: RenderCtx, area: Rect, left_pct: u16) -> (Rect, Rect) {
    if area.width == 0 || area.height == 0 {
        return (Rect::default(), Rect::default());
    }
    if area.width >= 78 {
        let cols = Layout::default()
            .direction(Direction::Horizontal)
            .constraints([
                Constraint::Percentage(left_pct),
                Constraint::Length(1),
                Constraint::Min(0),
            ])
            .split(area);

        // Single thin vertical divider between list and inspector.
        let bar_lines: Vec<Line> = (0..cols[1].height)
            .map(|_| Line::from(Span::styled("│", Style::default().fg(ctx.p.border))))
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
                Style::default().fg(ctx.p.border),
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
    right_hint: &str,
    focused: bool,
) {
    if area.height == 0 || area.width == 0 {
        return;
    }
    let title_color = if focused { ctx.p.primary } else { ctx.p.info };
    let title_w = display_width(title);
    let hint_w = display_width(right_hint);
    let avail = area.width as usize;

    let mut spans = vec![Span::styled(
        title.to_string(),
        Style::default().fg(title_color).add_modifier(Modifier::BOLD),
    )];
    if !right_hint.is_empty() && avail > title_w + hint_w + 2 {
        let gap = avail - title_w - hint_w;
        spans.push(Span::raw(" ".repeat(gap)));
        spans.push(Span::styled(
            right_hint.to_string(),
            Style::default().fg(ctx.p.fg),
        ));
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
    let g = app.glyphs;
    let width = area.width as usize;

    let cz = &app.snapshot.report.checks.chezmoi;
    let sg = &app.snapshot.report.checks.shell_git;
    let ag = &app.snapshot.report.checks.agents;

    let machine = cz.machine.as_deref().unwrap_or("unknown");
    let theme = cz.theme.as_deref().unwrap_or("unknown");

    // Row 0: brand + tabs on the left, responsive host status on the right.
    let mut left_spans: Vec<Span> = vec![
        Span::raw("  "),
        Span::styled(g.brand, Style::default().fg(p.primary).add_modifier(Modifier::BOLD)),
        Span::styled(
            " dotfiles   ",
            Style::default()
                .fg(p.fg_bright)
                .add_modifier(Modifier::BOLD),
        ),
    ];

    let mut left_used: usize = left_spans.iter().map(Span::width).sum();
    let mut active_seg: Option<(usize, usize)> = None;

    let tabs = app.visible_tabs();
    for (i, &tab) in tabs.iter().enumerate() {
        let mut tab_spans: Vec<Span> = Vec::new();
        let is_active = tab == app.tab;
        let num_style = if is_active {
            Style::default().fg(p.primary).add_modifier(Modifier::BOLD)
        } else {
            Style::default().fg(p.border)
        };
        let label_style = if is_active {
            Style::default().fg(p.fg_bright).add_modifier(Modifier::BOLD)
        } else {
            Style::default().fg(p.fg)
        };

        tab_spans.push(Span::styled(format!("{} ", i + 1), num_style));
        if app.has_nerd_icons {
            let icon_style = if is_active {
                Style::default().fg(p.primary)
            } else {
                Style::default().fg(p.fg)
            };
            tab_spans.push(Span::styled(format!("{} ", tab.icon(g)), icon_style));
        }
        tab_spans.push(Span::styled(tab.label(), label_style));

        let seg_w: usize = tab_spans.iter().map(Span::width).sum();
        let start = left_used;
        let end = start + seg_w;
        if end > width {
            break;
        }
        if is_active {
            active_seg = Some((start, end));
        }
        app.visible_tab_bounds.push((tab, start as u16, end as u16));
        left_spans.extend(tab_spans);
        left_used = end;

        if i + 1 < tabs.len() && left_used + 3 <= width {
            left_spans.push(Span::raw("   "));
            left_used += 3;
        }
    }

    // Build right-aligned status chunks progressively according to remaining columns.
    let mut right_spans: Vec<Span> = Vec::new();
    let mut right_w: usize = 0;
    let max_right = width.saturating_sub(left_used + 3);

    let push_right = |spans: &mut Vec<Span>, w: &mut usize, add: Vec<(String, Style)>| {
        let add_w: usize = add.iter().map(|(s, _)| display_width(s)).sum();
        if *w + add_w <= max_right {
            for (s, st) in add {
                spans.push(Span::styled(s, st));
            }
            *w += add_w;
        }
    };

    if app.refreshing {
        let spin = SPINNER[app.tick % SPINNER.len()];
        push_right(
            &mut right_spans,
            &mut right_w,
            vec![(
                format!("{spin} "),
                Style::default().fg(p.warn).add_modifier(Modifier::BOLD),
            )],
        );
    }

    let status_dot = match app.snapshot.report.status.as_str() {
        "ok" => g.on,
        "warn" => g.warn,
        "pending" => g.off,
        _ => g.err,
    };
    let status_col = ctx.status_color(&app.snapshot.report.status);
    push_right(
        &mut right_spans,
        &mut right_w,
        vec![
            (format!("{status_dot} "), Style::default().fg(status_col)),
            (
                machine.to_string(),
                Style::default()
                    .fg(p.fg_bright)
                    .add_modifier(Modifier::BOLD),
            ),
        ],
    );

    if app.is_previewing_other_theme() {
        push_right(
            &mut right_spans,
            &mut right_w,
            vec![
                (" · ".to_string(), Style::default().fg(p.border)),
                (
                    "preview".to_string(),
                    Style::default().fg(p.warn).add_modifier(Modifier::BOLD),
                ),
            ],
        );
    } else {
        push_right(
            &mut right_spans,
            &mut right_w,
            vec![
                (" · ".to_string(), Style::default().fg(p.border)),
                (theme.to_string(), Style::default().fg(p.accent)),
            ],
        );
    }

    if let Some(active_jail) = &ag.active_jail {
        push_right(
            &mut right_spans,
            &mut right_w,
            vec![
                (" · ".to_string(), Style::default().fg(p.border)),
                (format!("jail:{active_jail}"), Style::default().fg(p.ok)),
            ],
        );
    } else if let Some(route) = &sg.sbc_route {
        push_right(
            &mut right_spans,
            &mut right_w,
            vec![
                (" · ".to_string(), Style::default().fg(p.border)),
                (clean_sbc_route(route), Style::default().fg(p.vcs)),
            ],
        );
    }

    if app.mask_ips {
        push_right(
            &mut right_spans,
            &mut right_w,
            vec![
                (" · ".to_string(), Style::default().fg(p.border)),
                (
                    "private".to_string(),
                    Style::default().fg(p.warn).add_modifier(Modifier::BOLD),
                ),
            ],
        );
    }

    if let Some(badge) = adapters::hardware_badge(app) {
        push_right(
            &mut right_spans,
            &mut right_w,
            vec![
                (" · ".to_string(), Style::default().fg(p.border)),
                (badge.to_string(), Style::default().fg(p.ok)),
            ],
        );
    }

    if right_w > 0 && width > left_used + right_w + 2 {
        let pad = width - left_used - right_w - 2;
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

    // Row 1: full-width hairline with active-tab accent underline.
    if area.height >= 2 {
        let row1 = Rect {
            x: area.x,
            y: area.y + 1,
            width: area.width,
            height: 1,
        };
        let mut rule_spans = Vec::new();
        if let Some((start, end)) = active_seg {
            let s = start.min(width);
            let e = end.min(width);
            if s > 0 {
                rule_spans.push(Span::styled("─".repeat(s), Style::default().fg(p.border)));
            }
            if e > s {
                rule_spans.push(Span::styled(
                    "━".repeat(e - s),
                    Style::default().fg(p.primary),
                ));
            }
            if e < width {
                rule_spans.push(Span::styled(
                    "─".repeat(width - e),
                    Style::default().fg(p.border),
                ));
            }
        } else {
            rule_spans.push(Span::styled("─".repeat(width), Style::default().fg(p.border)));
        }
        frame.render_widget(
            Paragraph::new(Line::from(rule_spans)).style(ctx.base_style()),
            row1,
        );
    }
}

fn render_inspector_panel(
    frame: &mut Frame,
    app: &mut App,
    ctx: RenderCtx,
    area: Rect,
    title: &str,
    lines: Vec<Line<'static>>,
) {
    app.inspector_rect = area;
    if area.width == 0 || area.height == 0 {
        app.inspector_max_scroll = 0;
        app.inspector_scroll = 0;
        return;
    }
    let (hdr, body) = split_pane_header(area);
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

    render_pane_header(frame, ctx, hdr, title, &scroll_hint, false);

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
        "off" | "pending" => g.off,
        _ => g.info,
    }
}

fn combine_status(a: &str, b: &str) -> &'static str {
    let rank = |s: &str| -> u8 {
        match s {
            "error" => 3,
            "warn" => 2,
            "pending" => 1,
            _ => 0,
        }
    };
    match rank(a).max(rank(b)) {
        3 => "error",
        2 => "warn",
        1 => "pending",
        _ => "ok",
    }
}

fn render_safety(frame: &mut Frame, app: &mut App, ctx: RenderCtx, area: Rect) {
    let p = ctx.p;
    let (left, right) = split_workspace(frame, ctx, area, 40);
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

    let sec_summary = if sec.status == "pending" {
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
    let sandbox_summary = if ag.status == "pending" {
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

    let drift_status = combine_status(
        combine_status(cz.status.as_str(), rec.status.as_str()),
        sys.status.as_str(),
    );
    let drift_summary =
        if cz.status == "pending" || rec.status == "pending" || sys.status == "pending" {
            "checking...".to_string()
        } else {
            let home_part = if cz.drifted_count == 0 {
                "~ clean".to_string()
            } else {
                format!("~ {} drift", cz.drifted_count)
            };
            let rec_part = if rec.status == "ok" {
                None
            } else if !rec.error_domains.is_empty() {
                Some(format!("reconcile {} err", rec.error_domains.len()))
            } else if !rec.deferred_domains.is_empty() {
                Some(format!("reconcile {} deferred", rec.deferred_domains.len()))
            } else {
                Some(format!("reconcile {} warn", rec.issues.len().max(1)))
            };
            let sys_part = if sys.skipped {
                "/ unmanaged".to_string()
            } else if sys.drifted_files.is_empty()
                && sys.missing_packages.is_empty()
                && sys.prune_files.is_empty()
            {
                format!("/ {} files ok", sys.managed_files)
            } else {
                let n =
                    sys.drifted_files.len() + sys.prune_files.len() + sys.missing_packages.len();
                format!("/ {n} pending")
            };
            match rec_part {
                Some(r) => format!("{home_part} · {r} · {sys_part}"),
                None => format!("{home_part} · {sys_part}"),
            }
        };

    let hygiene_status = if tc.shadow_dotfiles_bin.is_some() {
        combine_status(sg.status.as_str(), "warn")
    } else {
        sg.status.as_str()
    };
    let hygiene_summary = if sg.status == "pending" {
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
    let health_hint = if app.snapshot.report.status == "pending" {
        "checking...".to_string()
    } else {
        format!("{ok_count}/{} ok", sections.len())
    };
    render_pane_header(frame, ctx, lhdr, "SAFETY & INTEGRITY", &health_hint, true);

    let items: Vec<ListItem> = sections
        .iter()
        .map(|(_, name, status, summary)| {
            let icon = glyph_for_status(status, app);
            let col = ctx.status_color(status);
            let sub_col = if *status == "pending" { p.border } else { p.fg };
            ListItem::new(vec![
                Line::from(vec![
                    Span::styled(format!(" {icon}  "), Style::default().fg(col)),
                    Span::styled(
                        *name,
                        Style::default()
                            .fg(p.fg_bright)
                            .add_modifier(Modifier::BOLD),
                    ),
                ]),
                Line::from(vec![
                    Span::raw("    "),
                    Span::styled(summary.clone(), Style::default().fg(sub_col)),
                ]),
            ])
        })
        .collect();

    let mut list_state = ListState::default();
    let selected_idx = app.safety_idx.min(SafetySection::ALL.len() - 1);
    list_state.select(Some(selected_idx));
    let list = List::new(items)
        .style(ctx.base_style())
        .highlight_style(Style::default().fg(p.primary).bg(p.surface))
        .highlight_symbol("▎");
    frame.render_stateful_widget(list, lbody, &mut list_state);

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
                if sec.policy_json_valid {
                    "valid"
                } else {
                    "missing/invalid"
                },
                p,
            ));
            lines.push(kv(
                "Loose SSH Keys",
                &sec.loose_ssh_keys.len().to_string(),
                p,
            ));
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
                    &format!(
                        "{} entries + ~/.ssh private keys",
                        policy.secrets.masked_files.len()
                    ),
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
            "SECRETS & POLICY"
        }
        SafetySection::Sandboxes => {
            if ag.status == "pending" {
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
                                Style::default()
                                    .fg(p.fg_bright)
                                    .add_modifier(Modifier::BOLD),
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
                        lines.push(Line::from(Span::styled(
                            format!("{}  {issue}", app.glyphs.warn),
                            Style::default().fg(p.warn),
                        )));
                    }
                }
            }
            "SANDBOXES & HOOKS"
        }
        SafetySection::Drift => {
            lines.push(section_heading("Home (~ · chezmoi)", p));
            lines.push(kv("Machine", cz.machine.as_deref().unwrap_or("-"), p));
            lines.push(kv("Source", cz.source_path.as_deref().unwrap_or("-"), p));
            lines.push(kv("Theme", cz.theme.as_deref().unwrap_or("-"), p));
            if cz.status == "pending" {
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
            lines.push(section_heading("Runtime Reconciler (dotfiles-reconcile)", p));
            if rec.status == "pending" {
                lines.push(Line::from(Span::styled(
                    "Checking live state...",
                    Style::default().fg(p.fg),
                )));
            } else {
                lines.push(kv(
                    "State Ledger",
                    if rec.state_present {
                        "present"
                    } else {
                        "uninitialized"
                    },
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
                if rec.issues.is_empty() {
                    lines.push(Line::from(Span::styled(
                        format!("{}  Runtime reconciler state and live targets match.", app.glyphs.ok),
                        Style::default().fg(p.ok),
                    )));
                } else {
                    let col = if rec.status == "error" { p.error } else { p.warn };
                    let icon = if rec.status == "error" { app.glyphs.err } else { app.glyphs.warn };
                    for issue in &rec.issues {
                        lines.push(Line::from(Span::styled(
                            format!("{icon}  {issue}"),
                            Style::default().fg(col),
                        )));
                    }
                }
            }

            lines.push(Line::raw(""));
            lines.push(section_heading("System (/ · root-owned)", p));
            if sys.status == "pending" {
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
            "DRIFT · ~ & /"
        }
        SafetySection::Hygiene => {
            if sg.status == "pending" {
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
                    sg.git_diff_external
                        .as_deref()
                        .unwrap_or("(unset — native)"),
                    p,
                ));
                lines.push(kv(
                    "zoxide",
                    sg.zoxide.as_deref().unwrap_or("not installed"),
                    p,
                ));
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
            "SHELL & GIT HYGIENE"
        }
    };

    render_inspector_panel(frame, app, ctx, right, title, lines);
}

fn render_themes(frame: &mut Frame, app: &mut App, ctx: RenderCtx, area: Rect) {
    let p = ctx.p;
    let (left, right) = split_workspace(frame, ctx, area, 42);
    let (lhdr, lbody) = split_pane_header(left);

    render_pane_header(
        frame,
        ctx,
        lhdr,
        "THEME STUDIO",
        &format!("{} variants", app.themes.len()),
        true,
    );

    let items: Vec<ListItem> = app
        .themes
        .iter()
        .map(|item| {
            let marker = if item.active { app.glyphs.star } else { " " };
            let mode_col = if item.spec.appearance == "light" { p.warn } else { p.info };
            ListItem::new(vec![
                Line::from(vec![
                    Span::styled(
                        format!(" {marker} "),
                        Style::default().fg(p.warn).add_modifier(Modifier::BOLD),
                    ),
                    Span::styled(
                        format!("{:<20}", item.slug),
                        Style::default()
                            .fg(p.fg_bright)
                            .add_modifier(Modifier::BOLD),
                    ),
                    Span::styled(item.spec.appearance.clone(), Style::default().fg(mode_col)),
                ]),
                Line::from(vec![
                    Span::raw("   "),
                    Span::styled(item.spec.description.clone(), Style::default().fg(p.fg)),
                ]),
            ])
        })
        .collect();

    let mut state = ListState::default();
    if !app.themes.is_empty() {
        state.select(Some(app.theme_idx));
    }
    let list = List::new(items)
        .style(ctx.base_style())
        .highlight_style(Style::default().fg(p.primary).bg(p.surface))
        .highlight_symbol("▎");
    frame.render_stateful_widget(list, lbody, &mut state);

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
            ("bg", &s.fzf.bg),
            ("surface", &s.fzf.bg_plus),
            ("fg", &s.fzf.fg),
            ("bright", &s.fzf.fg_plus),
            ("primary", &s.starship.primary),
            ("accent", &s.starship.accent),
            ("info", &s.starship.lang),
            ("vcs", &s.starship.vcs),
            ("warn", &s.starship.warn),
            ("error", &s.starship.error),
        ];
        for chunk in swatches.chunks(2) {
            let mut spans = Vec::new();
            for (label, hex) in chunk {
                let col = parse_hex(hex).unwrap_or(p.fg);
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
            Span::styled(user_host, Style::default().fg(p.primary).add_modifier(Modifier::BOLD)),
            Span::styled("~/dotfiles ", Style::default().fg(p.info).add_modifier(Modifier::BOLD)),
            Span::styled("main ", Style::default().fg(p.vcs)),
            Span::styled("pixi ", Style::default().fg(p.accent)),
            Span::styled("❯ ", Style::default().fg(p.primary).add_modifier(Modifier::BOLD)),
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
        "LIVE PREVIEW (UNSAVED)"
    } else {
        "ACTIVE PALETTE"
    };
    render_inspector_panel(frame, app, ctx, right, preview_title, lines);
}

fn render_tools(frame: &mut Frame, app: &mut App, ctx: RenderCtx, area: Rect) {
    let p = ctx.p;
    let (left, right) = split_workspace(frame, ctx, area, 46);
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
    let total_items = AGENT_NAMES.len() + app.toolchain_rows.len();
    let avail_count = app
        .toolchain_rows
        .iter()
        .filter(|r| matches!(r.upgrade_status.as_deref(), Some("available" | "estimated")))
        .count();
    let count_label = if app.upgrade_probe_in_flight {
        "probing updates...".to_string()
    } else if !app.tools_filter.is_empty() {
        format!("{}/{} matching", filtered.len(), total_items)
    } else if avail_count > 0 {
        format!(
            "{} agents · {} pkgs · ↑{}",
            AGENT_NAMES.len(),
            app.toolchain_rows.len(),
            avail_count
        )
    } else {
        format!("{} agents · {} pkgs", AGENT_NAMES.len(), app.toolchain_rows.len())
    };
    render_pane_header(frame, ctx, left_chunks[0], "TOOLS", &count_label, true);

    // Inline filter bar (horizontally scrolled so cursor & newest chars stay visible)
    if left_chunks[1].width > 0 && left_chunks[1].height > 0 {
        let icon_prefix = format!(" {} ", app.glyphs.search);
        let prefix_w = display_width(&icon_prefix);
        let max_q = (left_chunks[1].width as usize).saturating_sub(prefix_w + 1);
        let filter_line = if app.filter_active {
            let visible_q = tail_fitting_width(&app.tools_filter, max_q);
            Line::from(vec![
                Span::styled(
                    icon_prefix,
                    Style::default().fg(p.primary).add_modifier(Modifier::BOLD),
                ),
                Span::styled(visible_q, Style::default().fg(p.fg_bright)),
                Span::styled("▏", Style::default().fg(p.primary)),
            ])
        } else if !app.tools_filter.is_empty() {
            let hint = "  (Esc clear)";
            let q_budget = (left_chunks[1].width as usize)
                .saturating_sub(prefix_w + display_width(hint));
            let visible_q = tail_fitting_width(&app.tools_filter, q_budget.max(4));
            Line::from(vec![
                Span::styled(icon_prefix, Style::default().fg(p.vcs)),
                Span::styled(visible_q, Style::default().fg(p.fg_bright)),
                Span::styled(hint, Style::default().fg(p.fg)),
            ])
        } else {
            Line::from(vec![
                Span::styled(icon_prefix, Style::default().fg(p.border)),
                Span::styled("Press / to filter agents & tools...", Style::default().fg(p.fg)),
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
    let row_w = (left_chunks[2].width as usize).saturating_sub(1);
    let make_group_header = |label: &str, top_gap: bool| -> ListItem<'static> {
        let prefix = format!(" {label} ");
        let rule_len = row_w.saturating_sub(display_width(&prefix) + 1);
        let hdr_line = Line::from(vec![
            Span::styled(
                prefix,
                Style::default().fg(p.info).add_modifier(Modifier::BOLD),
            ),
            Span::styled("─".repeat(rule_len), Style::default().fg(p.border)),
        ]);
        if top_gap {
            ListItem::new(vec![Line::raw(""), hdr_line])
        } else {
            ListItem::new(vec![hdr_line])
        }
    };

    let mut items: Vec<ListItem> = Vec::with_capacity(filtered.len() + 2);
    let mut selected_visual_idx: Option<usize> = None;
    let mut emitted_agents = false;
    let mut emitted_toolchain = false;

    if filtered.is_empty() {
        items.push(ListItem::new(Line::from(Span::styled(
            "  No matching agents or tools.",
            Style::default().fg(p.fg),
        ))));
    } else {
        for (idx, kind) in filtered.iter().enumerate() {
            match kind {
                ToolItemKind::Agent(name) => {
                    if !emitted_agents {
                        items.push(make_group_header("AGENTS", false));
                        emitted_agents = true;
                    }
                    if idx == app.tools_idx {
                        selected_visual_idx = Some(items.len());
                    }
                    let entry = ag.agents.get(*name);
                    let installed = entry.and_then(|e| e.binary.as_ref()).is_some();
                    let notify_ok = entry.and_then(|e| e.notify_configured).unwrap_or(false);
                    let dot = if installed { app.glyphs.on } else { app.glyphs.off };
                    let dot_col = if installed { p.ok } else { p.border };
                    let state_lbl = if installed { "installed" } else { "absent" };
                    items.push(ListItem::new(Line::from(vec![
                        Span::styled(format!(" {dot} "), Style::default().fg(dot_col)),
                        Span::styled(
                            format!("{name:<10}"),
                            Style::default().fg(p.fg_bright).add_modifier(Modifier::BOLD),
                        ),
                        Span::styled(
                            if notify_ok {
                                format!("notify {} ", app.glyphs.ok)
                            } else {
                                format!("notify {} ", app.glyphs.err)
                            },
                            Style::default().fg(if notify_ok { p.vcs } else { p.warn }),
                        ),
                        Span::styled(
                            state_lbl,
                            Style::default().fg(if installed { p.fg } else { p.border }),
                        ),
                    ])));
                }
                ToolItemKind::Toolchain(row_idx) => {
                    if !emitted_toolchain {
                        items.push(make_group_header("TOOLCHAIN", emitted_agents));
                        emitted_toolchain = true;
                    }
                    if idx == app.tools_idx {
                        selected_visual_idx = Some(items.len());
                    }
                    if let Some(row) = app.toolchain_rows.get(*row_idx) {
                        let cat_color = match row.category {
                            "mise" => p.primary,
                            "pixi" => p.info,
                            "fetch" => p.vcs,
                            "zsh" => p.ok,
                            _ => p.accent,
                        };
                        let icon = if row.ok { app.glyphs.ok } else { app.glyphs.warn };
                        let icon_col = if row.ok { p.ok } else { p.warn };
                        let mut spans = vec![
                            Span::styled(format!(" {icon} "), Style::default().fg(icon_col)),
                            Span::styled(
                                format!("{:<6}", row.category),
                                Style::default().fg(cat_color),
                            ),
                            Span::styled(
                                format!("{:<20}", row.id),
                                Style::default()
                                    .fg(p.fg_bright)
                                    .add_modifier(Modifier::BOLD),
                            ),
                        ];
                        if let Some(ust) = row.upgrade_status.as_deref() {
                            match ust {
                                "available" | "estimated" => {
                                    let ver = row.upgrade_new.as_deref().unwrap_or("update");
                                    spans.push(Span::styled(
                                        format!("↑ {ver}"),
                                        Style::default()
                                            .fg(p.primary)
                                            .add_modifier(Modifier::BOLD),
                                    ));
                                }
                                "cooldown" => {
                                    let ver = row.upgrade_new.as_deref().unwrap_or("");
                                    spans.push(Span::styled(
                                        format!("cooldown {ver}"),
                                        Style::default().fg(p.warn),
                                    ));
                                }
                                "pinned" => {
                                    spans.push(Span::styled(
                                        "pinned",
                                        Style::default().fg(p.warn),
                                    ));
                                }
                                "failed" => {
                                    spans.push(Span::styled(
                                        "probe err",
                                        Style::default().fg(p.error),
                                    ));
                                }
                                _ => {
                                    spans.push(Span::styled(
                                        row.status.clone(),
                                        Style::default().fg(if row.ok { p.fg } else { p.warn }),
                                    ));
                                }
                            }
                        } else {
                            spans.push(Span::styled(
                                row.status.clone(),
                                Style::default().fg(if row.ok { p.fg } else { p.warn }),
                            ));
                        }
                        items.push(ListItem::new(Line::from(spans)));
                    }
                }
            }
        }
    }

    let mut state = ListState::default();
    if let Some(vis) = selected_visual_idx {
        state.select(Some(vis));
    }
    let list = List::new(items)
        .style(ctx.base_style())
        .highlight_style(Style::default().fg(p.primary).bg(p.surface))
        .highlight_symbol("▎");
    frame.render_stateful_widget(list, left_chunks[2], &mut state);

    let mut lines: Vec<Line<'static>> = Vec::new();
    let title = match filtered.get(app.tools_idx).copied() {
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
            format!("AGENT · {}", selected_agent.to_ascii_uppercase())
        }
        Some(ToolItemKind::Toolchain(row_idx)) => {
            let tc = &app.snapshot.report.checks.toolchain;
            if let Some(row) = app.toolchain_rows.get(row_idx) {
                lines.push(kv("Package", &format!("{}:{}", row.layer, row.id), p));
                lines.push(kv("Layer", row.layer, p));
                lines.push(kv("Source", &row.detail, p));
                lines.push(kv("Status", &row.status, p));
                if let Some(ust) = row.upgrade_status.as_deref() {
                    let target = row.upgrade_new.as_deref().unwrap_or("-");
                    let bump = row
                        .upgrade_bump
                        .as_deref()
                        .map(|b| format!(" [{b}]"))
                        .unwrap_or_default();
                    lines.push(kv("Upstream", &format!("{ust} → {target}{bump}"), p));
                    if let Some(note) = row.upgrade_note.as_deref()
                        && !note.is_empty()
                    {
                        lines.push(kv("Detail", note, p));
                    }
                }
                if row.category == "mise"
                    && let Some(spec) = app
                        .snapshot
                        .data
                        .as_ref()
                        .and_then(|d| d.mise.get(&row.id))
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
            "PACKAGE DETAIL".to_string()
        }
        None => {
            lines.push(Line::from(Span::styled(
                "No item selected.",
                Style::default().fg(p.fg),
            )));
            "TOOLS".to_string()
        }
    };

    render_inspector_panel(frame, app, ctx, right, &title, lines);
}

fn render_machines(frame: &mut Frame, app: &mut App, ctx: RenderCtx, area: Rect) {
    let p = ctx.p;
    let g = app.glyphs;
    let (left, right) = split_workspace(frame, ctx, area, 34);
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
    render_pane_header(frame, ctx, lhdr, "MACHINES", &right_hint, true);

    let current = app
        .snapshot
        .report
        .checks
        .chezmoi
        .machine
        .as_deref()
        .unwrap_or("");

    let row_w = (lbody.width as usize).saturating_sub(1);
    let make_group_header = |label: &str, top_gap: bool| -> ListItem<'static> {
        let prefix = format!(" {label} ");
        let rule_len = row_w.saturating_sub(display_width(&prefix) + 1);
        let hdr_line = Line::from(vec![
            Span::styled(
                prefix,
                Style::default().fg(p.info).add_modifier(Modifier::BOLD),
            ),
            Span::styled("─".repeat(rule_len), Style::default().fg(p.border)),
        ]);
        if top_gap {
            ListItem::new(vec![Line::raw(""), hdr_line])
        } else {
            ListItem::new(vec![hdr_line])
        }
    };

    let mut items: Vec<ListItem> = Vec::with_capacity(app.machine_entries.len() + 3);
    let mut selected_visual_idx: Option<usize> = None;
    let mut emitted_physical = false;
    let mut emitted_virtual = false;
    let mut emitted_shared = false;

    for (idx, entry) in app.machine_entries.iter().enumerate() {
        match entry {
            MachineListEntry::Host(name) => {
                let spec = app.snapshot.data.as_ref().and_then(|d| d.machines.get(name));
                let is_virtual = spec.is_some_and(|m| m.is_virtual);
                if !is_virtual && !emitted_physical {
                    items.push(make_group_header("MANAGED HOSTS", false));
                    emitted_physical = true;
                } else if is_virtual && !emitted_virtual {
                    items.push(make_group_header("VIRTUAL PROFILES", emitted_physical));
                    emitted_virtual = true;
                }
                if idx == app.machine_idx {
                    selected_visual_idx = Some(items.len());
                }

                let is_cur = name == current;
                let bundle_count = spec.map(|m| m.bundles.len()).unwrap_or(0);
                let doc_badge = match app.machine_docs.get(name) {
                    Some(MachineDocAvailability::Available(pages)) => {
                        (format!("{} docs", pages.len()), p.vcs)
                    }
                    Some(MachineDocAvailability::EncryptedUnavailable) => {
                        ("locked".to_string(), p.border)
                    }
                    _ => (format!("{bundle_count}b"), p.info),
                };
                let mut spans = vec![
                    Span::styled(
                        if is_cur {
                            format!(" {} ", g.star)
                        } else {
                            "   ".to_string()
                        },
                        Style::default().fg(p.warn).add_modifier(Modifier::BOLD),
                    ),
                    Span::styled(
                        format!("{:<12}", truncate_to_width(name, 12)),
                        Style::default()
                            .fg(if is_virtual { p.fg } else { p.fg_bright })
                            .add_modifier(if is_virtual {
                                Modifier::empty()
                            } else {
                                Modifier::BOLD
                            }),
                    ),
                    Span::styled(format!("{} ", doc_badge.0), Style::default().fg(doc_badge.1)),
                ];
                if !is_virtual {
                    spans.push(Span::styled(
                        format!("· {bundle_count}b"),
                        Style::default().fg(p.fg),
                    ));
                }
                items.push(ListItem::new(Line::from(spans)));
            }
            MachineListEntry::SharedNetwork => {
                if !emitted_shared {
                    items.push(make_group_header(
                        "SHARED DOCS",
                        emitted_physical || emitted_virtual,
                    ));
                    emitted_shared = true;
                }
                if idx == app.machine_idx {
                    selected_visual_idx = Some(items.len());
                }
                let doc_badge = match &app.shared_network_docs {
                    MachineDocAvailability::Available(pages) => {
                        (format!("{} docs", pages.len()), p.vcs)
                    }
                    _ => ("locked".to_string(), p.border),
                };
                items.push(ListItem::new(Line::from(vec![
                    Span::styled("   ", Style::default().fg(p.info)),
                    Span::styled(
                        format!("{:<12}", "network"),
                        Style::default()
                            .fg(p.fg_bright)
                            .add_modifier(Modifier::BOLD),
                    ),
                    Span::styled(doc_badge.0, Style::default().fg(doc_badge.1)),
                ])));
            }
        }
    }

    let mut state = ListState::default();
    if let Some(vis) = selected_visual_idx {
        state.select(Some(vis));
    }
    let list = List::new(items)
        .style(ctx.base_style())
        .highlight_style(Style::default().fg(p.primary).bg(p.surface))
        .highlight_symbol("▎");
    frame.render_stateful_widget(list, lbody, &mut state);

    // Right inspector: compact pinned Profile + sub-page tab bar + scrollable Skill Doc reader.
    let Some(entry) = app.selected_machine_entry().cloned() else {
        render_inspector_panel(frame, app, ctx, right, "MACHINE PROFILE", Vec::new());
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
            let t = format!("MACHINE · {}", host_name.to_ascii_uppercase());
            (host_name, s, t)
        }
        MachineListEntry::SharedNetwork => (
            "network".to_string(),
            None,
            "SHARED · NETWORK DOCS".to_string(),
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
            Span::styled("   │   ", Style::default().fg(p.border)),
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

            // Build sub-page pill bar.
            let mut tab_spans: Vec<Span<'static>> = Vec::new();
            for (i, pg) in pages.iter().enumerate() {
                if i > 0 {
                    tab_spans.push(Span::raw(" "));
                }
                if i == active_idx {
                    tab_spans.push(Span::styled(
                        format!(" {} ", pg.label),
                        Style::default()
                            .fg(p.primary)
                            .bg(p.surface)
                            .add_modifier(Modifier::BOLD),
                    ));
                } else {
                    tab_spans.push(Span::styled(
                        format!(" {} ", pg.label),
                        Style::default().fg(p.fg),
                    ));
                }
            }
            if pages.len() > 1 {
                tab_spans.push(Span::styled(
                    "   [/] switch · e edit",
                    Style::default().fg(p.border),
                ));
            } else {
                tab_spans.push(Span::styled("   e edit", Style::default().fg(p.border)));
            }

            // Build scrollable body lines (privacy masked OR live Markdown).
            let mut doc_lines: Vec<Line<'static>> = Vec::new();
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
                    Style::default().fg(p.border),
                )));
            }

            // Pin compact profile + sub-page bar above the scrollable doc viewport when space allows.
            if right.width == 0 || right.height == 0 {
                app.inspector_rect = right;
                app.inspector_max_scroll = 0;
                app.inspector_scroll = 0;
                return;
            }
            if right.height >= 12 {
                let (hdr, rest) = split_pane_header(right);
                let pin_h = (profile_header_lines.len() as u16) + 2; // profile + tabs + hairline
                let pin_clamped = pin_h.min(rest.height.saturating_sub(2));
                let sub_chunks = Layout::default()
                    .direction(Direction::Vertical)
                    .constraints([Constraint::Length(pin_clamped), Constraint::Min(0)])
                    .split(rest);

                let body = sub_chunks[1];
                app.inspector_rect = right;
                let content_h = wrapped_line_count(&doc_lines, body.width);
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
                render_pane_header(frame, ctx, hdr, &title, &scroll_hint, false);

                let mut pinned: Vec<Line<'static>> = profile_header_lines;
                pinned.push(Line::from(tab_spans));
                pinned.push(Line::from(Span::styled(
                    "─".repeat(sub_chunks[0].width as usize),
                    Style::default().fg(p.border),
                )));
                frame.render_widget(
                    Paragraph::new(pinned).style(ctx.base_style()),
                    sub_chunks[0],
                );
                if body.width > 0 && body.height > 0 {
                    frame.render_widget(
                        Paragraph::new(doc_lines)
                            .style(ctx.base_style())
                            .scroll((scroll, 0))
                            .wrap(Wrap { trim: false }),
                        body,
                    );
                }
            } else {
                let mut combined = profile_header_lines;
                combined.push(Line::from(tab_spans));
                combined.push(Line::raw(""));
                combined.extend(doc_lines);
                render_inspector_panel(frame, app, ctx, right, &title, combined);
            }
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
            render_inspector_panel(frame, app, ctx, right, &title, lines);
        }
    }
}

pub(super) fn truncate_to_width(s: &str, max_cols: usize) -> String {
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
        (TopologyView::Layered, true) => "NETWORK TOPOLOGY · GLOBAL · MASKED",
        (TopologyView::Layered, false) => "NETWORK TOPOLOGY · GLOBAL",
        (TopologyView::Local, true) => "NETWORK TOPOLOGY · LOCAL · MASKED",
        (TopologyView::Local, false) => "NETWORK TOPOLOGY · LOCAL",
    };
    let view_hint = match view {
        TopologyView::Layered => "[v] local routes",
        TopologyView::Local => "[v] global map",
    };
    let right_hint = if app.probe_in_flight {
        format!("{} probing · {view_hint}", SPINNER[app.tick % SPINNER.len()])
    } else {
        view_hint.to_string()
    };
    render_pane_header(frame, ctx, hdr, title, &right_hint, true);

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
    let st_col = if iface.up { p.ok } else { p.border };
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

    let bottom_area = if area.height >= 19 && area.width >= 80 {
        let rows = Layout::default()
            .direction(Direction::Vertical)
            .constraints([
                Constraint::Length(app.topology.height(area, app.topology_view)),
                Constraint::Length(1),
                Constraint::Min(0),
            ])
            .split(area);
        render_topology_canvas(frame, app, ctx, rows[0]);
        let rule = "─".repeat(rows[1].width as usize);
        frame.render_widget(
            Paragraph::new(Line::from(Span::styled(
                rule,
                Style::default().fg(p.border),
            )))
            .style(ctx.base_style()),
            rows[1],
        );
        rows[2]
    } else if area.height >= 12 {
        let rows = Layout::default()
            .direction(Direction::Vertical)
            .constraints([
                Constraint::Length(4),
                Constraint::Length(1),
                Constraint::Min(0),
            ])
            .split(area);
        render_topology_canvas(frame, app, ctx, rows[0]);
        let rule = "─".repeat(rows[1].width as usize);
        frame.render_widget(
            Paragraph::new(Line::from(Span::styled(
                rule,
                Style::default().fg(p.border),
            )))
            .style(ctx.base_style()),
            rows[1],
        );
        rows[2]
    } else {
        area
    };

    let (left, right) = split_workspace(frame, ctx, bottom_area, 42);
    let (lhdr, lbody) = split_pane_header(left);

    let net = &app.snapshot.network;
    let live_rate_hint = if app.herdr_probe_in_flight {
        format!("{} probing herdr", SPINNER[app.tick % SPINNER.len()])
    } else {
        net.underlay
            .default_iface
            .as_deref()
            .and_then(|d| app.iface_rates.get(d))
            .filter(|r| r.rx_bps >= 1.0 || r.tx_bps >= 1.0)
            .map(|r| format!("↓{} ↑{}", format_rate(r.rx_bps), format_rate(r.tx_bps)))
            .unwrap_or_default()
    };
    render_pane_header(frame, ctx, lhdr, "NETWORK", &live_rate_hint, true);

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

    let row_w = (lbody.width as usize).saturating_sub(1);
    let content_w = row_w.saturating_sub(1);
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

    let make_group_header = |label: &str, top_gap: bool| -> ListItem<'static> {
        let prefix = format!(" {label} ");
        let rule_len = row_w.saturating_sub(display_width(&prefix) + 1);
        let hdr_line = Line::from(vec![
            Span::styled(
                prefix,
                Style::default().fg(p.info).add_modifier(Modifier::BOLD),
            ),
            Span::styled("─".repeat(rule_len), Style::default().fg(p.border)),
        ]);
        if top_gap {
            ListItem::new(vec![Line::raw(""), hdr_line])
        } else {
            ListItem::new(vec![hdr_line])
        }
    };

    let mut items: Vec<ListItem> = Vec::with_capacity(app.network_items.len() + 3);
    let mut selected_visual_idx: Option<usize> = None;
    let mut emitted_connections = false;
    let mut emitted_herdr = false;
    let mut emitted_hosts = false;

    for (idx, kind) in app.network_items.iter().enumerate() {
        if kind.is_connection() && !emitted_connections {
            items.push(make_group_header("CONNECTIONS", false));
            emitted_connections = true;
        } else if kind.is_herdr() && !emitted_herdr {
            items.push(make_group_header(
                "HERDR FEDERATION",
                emitted_connections && group_top_gap,
            ));
            emitted_herdr = true;
        } else if kind.is_host() && !emitted_hosts {
            items.push(make_group_header(
                "HOSTS",
                (emitted_connections || emitted_herdr) && group_top_gap,
            ));
            emitted_hosts = true;
        }
        if idx == app.network_idx {
            selected_visual_idx = Some(items.len());
        }

        if let NetworkItemKind::HerdrFederation(key) = kind {
            let g = app.glyphs;
            if let Some(entry) = app.snapshot.herdr.entries.iter().find(|e| &e.key == key) {
                let (icon, col, state_lbl) = if !entry.saved {
                    ("+", p.warn, "not added".to_string())
                } else if !entry.enabled {
                    (g.off, p.border, "disabled".to_string())
                } else if let Some(st) = entry.probe_status.as_deref() {
                    match st {
                        "ready" | "connected" | "online" | "ok" => (g.on, p.ok, st.to_string()),
                        "disabled" => (g.off, p.border, st.to_string()),
                        _ => (g.warn, p.warn, st.to_string()),
                    }
                } else {
                    (g.on, p.ok, "enabled".to_string())
                };
                let origin = if entry.declared { "declared" } else { "extra" };
                let prefix = format!(" {icon}  ");
                let prefix_w = display_width(&prefix);
                let right_meta = format!("{state_lbl} · {origin}");
                let right_w = display_width(&right_meta);
                let max_name = content_w.saturating_sub(prefix_w + right_w + 1);
                let name_disp = truncate_to_width(&entry.name, max_name);
                let name_w = display_width(&name_disp);
                let mut spans = vec![
                    Span::styled(prefix, Style::default().fg(col).add_modifier(Modifier::BOLD)),
                    Span::styled(
                        name_disp,
                        Style::default()
                            .fg(if entry.saved && !entry.enabled {
                                p.fg
                            } else {
                                p.fg_bright
                            })
                            .add_modifier(Modifier::BOLD),
                    ),
                ];
                if entry.selected {
                    spans.push(Span::styled(" ★", Style::default().fg(p.accent)));
                }
                let used = prefix_w + name_w + if entry.selected { 2 } else { 0 };
                if content_w >= used + 1 + right_w {
                    spans.push(Span::raw(" ".repeat(content_w - used - right_w)));
                    spans.push(Span::styled(state_lbl, Style::default().fg(col)));
                    spans.push(Span::styled(format!(" · {origin}"), Style::default().fg(p.info)));
                } else if content_w > used + 1 {
                    spans.push(Span::raw(" "));
                    spans.push(Span::styled(
                        truncate_to_width(&state_lbl, content_w - used - 1),
                        Style::default().fg(col),
                    ));
                }
                items.push(ListItem::new(Line::from(spans)));
            } else {
                items.push(ListItem::new(Line::from(Span::styled(
                    format!("   {key}"),
                    Style::default().fg(p.fg),
                ))));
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
                let card = &app.connection_cards[*i];
                let (icon, color) = visual(app, p, card.state);
                (
                    icon,
                    color,
                    card.state_label.clone(),
                    card.title.clone(),
                    card.presentation(app.mask_ips).subtitle.clone(),
                )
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
                            (app.glyphs.off, p.border, String::new())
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
                    (app.glyphs.off, p.border, String::new(), name.clone(), String::new())
                }
            }
        };

        let prefix = format!(" {icon}  ");
        let prefix_w = display_width(&prefix);
        let state_w = display_width(&state_txt);
        let max_title = if state_w == 0 {
            content_w.saturating_sub(prefix_w)
        } else {
            content_w.saturating_sub(prefix_w + state_w + 1)
        };
        let title_disp = truncate_to_width(&title, max_title);
        let title_w = display_width(&title_disp);
        let mut line0 = vec![
            Span::styled(prefix, Style::default().fg(col)),
            Span::styled(
                title_disp,
                Style::default()
                    .fg(p.fg_bright)
                    .add_modifier(Modifier::BOLD),
            ),
        ];
        if !state_txt.is_empty() && content_w >= prefix_w + title_w + 1 + state_w {
            let gap = content_w.saturating_sub(prefix_w + title_w + state_w);
            line0.push(Span::raw(" ".repeat(gap)));
            line0.push(Span::styled(state_txt, Style::default().fg(col)));
        } else if !state_txt.is_empty() && content_w > prefix_w + title_w + 1 {
            line0.push(Span::raw(" "));
            let rem = content_w.saturating_sub(prefix_w + title_w + 1);
            line0.push(Span::styled(
                truncate_to_width(&state_txt, rem),
                Style::default().fg(col),
            ));
        }

        let sub_disp = truncate_to_width(&sub, content_w.saturating_sub(4));
        items.push(ListItem::new(vec![
            Line::from(line0),
            Line::from(vec![
                Span::raw("    "),
                Span::styled(sub_disp, Style::default().fg(p.fg)),
            ]),
        ]));
    }

    let mut list_state = ListState::default();
    if let Some(vis_idx) = selected_visual_idx {
        list_state.select(Some(vis_idx));
    }
    let list = List::new(items)
        .style(ctx.base_style())
        .highlight_style(Style::default().fg(p.primary).bg(p.surface))
        .highlight_symbol("▎");
    frame.render_stateful_widget(list, lbody, &mut list_state);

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
            "LOCAL INTERFACES".to_string()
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
            "PEER TELEMETRY".to_string()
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
                format!("HERDR · {}", entry.name.to_ascii_uppercase())
            } else {
                "HERDR FEDERATION".to_string()
            }
        }
        None => "NETWORK".to_string(),
    };

    render_inspector_panel(frame, app, ctx, right, &title, lines);
}

fn visual(app: &App, p: TuiTheme, state: State) -> (&'static str, Color) {
    let g = app.glyphs;
    match state {
        State::On => (g.on, p.ok),
        State::Off => (g.off, p.fg),
        State::Muted => (g.off, p.border),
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
            CardRow::Dim(s) => Line::styled(s.clone(), Style::default().fg(p.border)),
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
    let (left, right) = split_workspace(frame, ctx, area, 40);
    let (lhdr, lbody) = split_pane_header(left);

    render_pane_header(
        frame,
        ctx,
        lhdr,
        "HARDWARE CONTROLS",
        &format!("{} active", app.hardware_cards.len()),
        true,
    );

    let items: Vec<ListItem> = app
        .hardware_cards
        .iter()
        .map(|card| {
            let (icon, col) = visual(app, p, card.state);
            let title = &card.title;
            let state_txt = card.state_label.as_str();
            let sub = card.presentation(app.mask_ips).subtitle.as_str();
            ListItem::new(vec![
                Line::from(vec![
                    Span::styled(format!(" {icon}  "), Style::default().fg(col)),
                    Span::styled(
                        format!("{title:<18}"),
                        Style::default()
                            .fg(p.fg_bright)
                            .add_modifier(Modifier::BOLD),
                    ),
                    Span::styled(state_txt, Style::default().fg(col)),
                ]),
                Line::from(vec![
                    Span::raw("    "),
                    Span::styled(sub, Style::default().fg(p.fg)),
                ]),
            ])
        })
        .collect();

    let mut state = ListState::default();
    if !app.hardware_cards.is_empty() {
        state.select(Some(app.hardware_idx));
    }
    let list = List::new(items)
        .style(ctx.base_style())
        .highlight_style(Style::default().fg(p.primary).bg(p.surface))
        .highlight_symbol("▎");
    frame.render_stateful_widget(list, lbody, &mut state);

    let mut lines: Vec<Line<'static>> = Vec::new();
    if let Some(card) = app.selected_card() {
        push_card(&mut lines, card, app, p);
        let title = card.heading.clone();
        render_inspector_panel(frame, app, ctx, right, &title, lines);
    }
}

fn render_footer(frame: &mut Frame, app: &App, ctx: RenderCtx, area: Rect) {
    if area.width == 0 || area.height == 0 {
        return;
    }
    let p = ctx.p;
    let width = area.width as usize;

    // Row 0: subtle horizontal hairline with optional transient status toast.
    let row0 = Rect {
        x: area.x,
        y: area.y,
        width: area.width,
        height: 1,
    };
    let toast_line = if app.refreshing {
        let spin = SPINNER[app.tick % SPINNER.len()];
        let msg = app.status_msg.as_deref().unwrap_or("Refreshing...");
        let prefix = format!("── {spin} {msg} ");
        let rem = width.saturating_sub(display_width(&prefix));
        Line::from(vec![
            Span::styled("── ", Style::default().fg(p.border)),
            Span::styled(format!("{spin} "), Style::default().fg(p.warn)),
            Span::styled(format!("{msg} "), Style::default().fg(p.accent)),
            Span::styled("─".repeat(rem), Style::default().fg(p.border)),
        ])
    } else if let Some(msg) = &app.status_msg {
        let prefix = format!("── {} {msg} ", app.glyphs.step);
        let rem = width.saturating_sub(display_width(&prefix));
        Line::from(vec![
            Span::styled("── ", Style::default().fg(p.border)),
            Span::styled(format!("{} ", app.glyphs.step), Style::default().fg(p.primary)),
            Span::styled(format!("{msg} "), Style::default().fg(p.fg_bright)),
            Span::styled("─".repeat(rem), Style::default().fg(p.border)),
        ])
    } else {
        Line::from(Span::styled("─".repeat(width), Style::default().fg(p.border)))
    };
    frame.render_widget(Paragraph::new(toast_line).style(ctx.base_style()), row0);

    if area.height < 2 {
        return;
    }

    // Row 1: modern keycap hints adapting cleanly to width.
    let mut dynamic_pairs: Vec<(&str, &str)> = Vec::new();
    let pairs: &[(&str, &str)] = if app.filter_active {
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
                    ("?", "help"),
                    ("q", "quit"),
                ]);
                &dynamic_pairs
            }
            Tab::Hardware => {
                dynamic_pairs.extend(card_hints(app));
                dynamic_pairs.extend([("r", "refresh"), ("?", "help"), ("q", "quit")]);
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
                dynamic_pairs.extend_from_slice(&[("r", "refresh"), ("?", "help"), ("q", "quit")]);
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
                ("?", "help"),
                ("q", "quit"),
            ],
            Tab::Tools => {
                dynamic_pairs.push(("/", "filter"));
                dynamic_pairs.push(("j/k", "select"));
                match app.selected_tool_item() {
                    Some(ToolItemKind::Agent(_)) => {
                        dynamic_pairs.push(("x", "jail dry-run"));
                        dynamic_pairs.push(("S", "skills"));
                    }
                    Some(ToolItemKind::Toolchain(_)) | None => {
                        dynamic_pairs.push(("u", "probe all"));
                        dynamic_pairs.push(("U", "upgrade"));
                        dynamic_pairs.push(("f", "fetch sync"));
                    }
                }
                dynamic_pairs.extend_from_slice(&[("r", "refresh"), ("?", "help"), ("q", "quit")]);
                &dynamic_pairs
            }
            Tab::Themes => &[
                ("j/k", "preview"),
                ("Enter", "apply"),
                ("p", "dry-run"),
                ("?", "help"),
                ("q", "quit"),
            ],
        }
    };

    let mut spans = vec![Span::raw("  ")];
    let mut used = 2usize;
    for (key, desc) in pairs {
        let chip_w = display_width(key) + 2 + 1 + display_width(desc) + 2;
        if used + chip_w > width.saturating_sub(1) {
            break;
        }
        spans.push(Span::styled(
            format!(" {key} "),
            Style::default()
                .fg(p.fg_bright)
                .bg(p.surface)
                .add_modifier(Modifier::BOLD),
        ));
        spans.push(Span::styled(format!(" {desc}  "), Style::default().fg(p.fg)));
        used += chip_w;
    }

    let row1 = Rect {
        x: area.x,
        y: area.y + 1,
        width: area.width,
        height: 1,
    };
    frame.render_widget(
        Paragraph::new(Line::from(spans)).style(ctx.base_style()),
        row1,
    );
}

fn card_hints(app: &App) -> impl Iterator<Item = (&'static str, &str)> {
    app.selected_card().into_iter().flat_map(|card| {
        card.actions
            .iter()
            .map(|a| (a.key.hint(), a.label.as_str()))
    })
}
fn render_help_modal(frame: &mut Frame, app: &App, ctx: RenderCtx, area: Rect) {
    if area.width < 12 || area.height < 6 {
        return;
    }
    let p = ctx.p;
    let width = area.width.min(72);
    let height = area.height.min(22);
    let rect = Rect {
        x: area.x + area.width.saturating_sub(width) / 2,
        y: area.y + area.height.saturating_sub(height) / 2,
        width,
        height,
    };
    frame.render_widget(Clear, rect);
    let mut lines = vec![
        Line::raw(""),
        kv(
            &format!("1-{} / Tab / h,l", app.visible_tabs().len()),
            "Switch tabs",
            p,
        ),
        kv("j / k / ↑ / ↓", "Move selection (live-previews themes)", p),
        kv(
            "J / K / PgUp,Dn",
            "Scroll right inspector / skill doc panel",
            p,
        ),
        kv(
            "m",
            "Global privacy mask (hide IPs & encrypted machine skill docs)",
            p,
        ),
        kv(
            "r",
            "Async refresh doctor, hardware, network & skill docs",
            p,
        ),
        kv(
            "Space / R / v / e",
            "Network: toggle/probe / restart / topology view / edit",
            p,
        ),
        kv(
            "s / p / R / x",
            "Network (Herdr): sync / probe / reconnect / remove (or reset SSH mux)",
            p,
        ),
        kv(
            "[ / ] / e",
            "Machines: switch skill doc sub-pages / edit active doc in $EDITOR",
            p,
        ),
        kv(
            "x / s / u / d / c",
            "Safety: jail dry-run / sync / update / chezmoi diff / mise check",
            p,
        ),
        kv(
            "/ / x / S",
            "Tools: filter / agent jail dry-run / agent skills",
            p,
        ),
        kv(
            "U / u / f",
            "Tools: upgrade selected (or -i) / probe all layers / fetch sync",
            p,
        ),
        kv(
            "Enter / p",
            "Themes: apply selected theme / dry-run diff",
            p,
        ),
        kv("? / Esc / q", "Close help / Clear filter / Quit", p),
    ];
    if !app.hardware_cards.is_empty() {
        lines.insert(
            8,
            kv(
                "Space / R / e / a",
                "Hardware: toggle / reload / edit config / dotfiles sync",
                p,
            ),
        );
    }
    let modal = Paragraph::new(lines)
        .block(
            Block::default()
                .title(Line::from(Span::styled(
                    " Keybindings ",
                    Style::default().fg(p.primary).add_modifier(Modifier::BOLD),
                )))
                .borders(Borders::ALL)
                .border_type(BorderType::Rounded)
                .border_style(Style::default().fg(p.primary))
                .style(Style::default().bg(p.bg).fg(p.fg)),
        )
        .wrap(Wrap { trim: false });
    frame.render_widget(modal, rect);
}

fn kv(key: &str, val: &str, p: TuiTheme) -> Line<'static> {
    Line::from(vec![
        Span::styled(format!("{key:<16} "), Style::default().fg(p.fg)),
        Span::styled(val.to_string(), Style::default().fg(p.fg_bright)),
    ])
}

fn section_heading(title: &str, p: TuiTheme) -> Line<'static> {
    Line::from(Span::styled(
        title.to_string(),
        Style::default().fg(p.primary).add_modifier(Modifier::BOLD),
    ))
}
