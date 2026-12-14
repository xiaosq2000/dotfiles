use crate::network::{
    CAMPUS_WARN_RTT_MS, InterfaceInfo, InterfaceRateState, LatencySeries, MuxState, PeerStatus,
    SparkSampleKind, WAN_WARN_RTT_MS, format_bytes, format_ms, format_rate,
    mask_client_device_name, mask_sensitive_addr, semantic_route_label,
    tunnel_is_running_or_retrying, tunnel_state_label, warn_rtt_threshold_ms,
};
use crate::tui::app::{
    AGENT_NAMES, App, HardwareControlKind, MachineListEntry, NetworkItemKind, SafetySection, Tab,
    ToolItemKind, TopologyView,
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
        render_help_modal(frame, ctx, area);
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
            Style::default().fg(p.fg_bright).add_modifier(Modifier::BOLD),
        ),
    ];

    let mut left_used: usize = left_spans.iter().map(Span::width).sum();
    let mut active_seg: Option<(usize, usize)> = None;

    for (i, &tab) in Tab::ALL.iter().enumerate() {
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

        tab_spans.push(Span::styled(format!("{} ", tab.number()), num_style));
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

        if i + 1 < Tab::ALL.len() && left_used + 3 <= width {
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
                Style::default().fg(p.fg_bright).add_modifier(Modifier::BOLD),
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

    if app.snapshot.host.keymap.installed && app.snapshot.host.keymap.active {
        push_right(
            &mut right_spans,
            &mut right_w,
            vec![
                (" · ".to_string(), Style::default().fg(p.border)),
                ("hhkb".to_string(), Style::default().fg(p.ok)),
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
    let alma = app.snapshot.network.alma.as_ref();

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
    let alma_sandbox_warn = alma.is_some_and(|a| !a.sandbox_present);
    let sandbox_status = if alma_sandbox_warn {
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
        if let Some(a) = alma {
            format!(
                "jail {backends} · {notify_ok_count}/4 notify · alma {}",
                if a.sandbox_present { "bwrap" } else { "missing" }
            )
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
                        Style::default().fg(p.fg_bright).add_modifier(Modifier::BOLD),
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
                if let Some(a) = alma {
                    lines.push(Line::raw(""));
                    lines.push(section_heading("Alma Mobile Relay Sandbox", p));
                    lines.push(kv(
                        "bwrap Wrapper",
                        if a.sandbox_present {
                            "~/.local/libexec/dotfiles/alma-server-sandbox (ok)"
                        } else {
                            "missing (run dotfiles sync)"
                        },
                        p,
                    ));
                    lines.push(kv(
                        "Service",
                        &format!("{} ({} · {})", a.state, a.role, a.service_state),
                        p,
                    ));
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
                    if rec.state_present { "present" } else { "uninitialized" },
                    p,
                ));
                lines.push(kv(
                    "Alma Process",
                    if rec.alma_running_stale { "stale binary" } else { "current / inactive" },
                    p,
                ));
                lines.push(kv(
                    "zotero-cli Skill",
                    if rec.zotero_skill_stale { "stale" } else { "in sync" },
                    p,
                ));
                lines.push(kv(
                    "Zotero Plugins",
                    if rec.zotero_plugins_stale { "stale" } else { "in sync" },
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
                        Style::default().fg(p.fg_bright).add_modifier(Modifier::BOLD),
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
            std::env::var("USER").unwrap_or_else(|_| "user".to_string()),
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
                            "fetch" | "plugin" => p.vcs,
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
                                Style::default().fg(p.fg_bright).add_modifier(Modifier::BOLD),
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
                        Style::default().fg(p.fg_bright).add_modifier(Modifier::BOLD),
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
        if s.wg {
            meta.push("wg".to_string());
        }
        if s.alma {
            meta.push("alma".to_string());
        }
        if !s.vpns.is_empty() {
            meta.push(format!("vpn:{}", s.vpns.join(",")));
        }
        if !s.tunnels.is_empty() {
            meta.push(format!("tunnel:{}", s.tunnels.join(",")));
        }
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
            "Cross-machine SSH routes, WireGuard mesh, Alma relay, AI proxy, and university VPN",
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
                if !s.tunnels.is_empty() {
                    lines.push(kv("Tunnels", &s.tunnels.join(" · "), p));
                }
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

fn truncate_to_width(s: &str, max_cols: usize) -> String {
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

fn pad_to_width(s: &str, target: usize) -> String {
    let trimmed = truncate_to_width(s, target);
    let w = display_width(&trimmed);
    if w >= target {
        trimmed
    } else {
        format!("{trimmed}{}", " ".repeat(target - w))
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum PeerVisualState {
    Live,
    Warn,
    Unrouted,
    Unreachable,
    Pending,
}

fn classify_peer_visual(app: &App, peer: &PeerStatus) -> (PeerVisualState, Option<f64>) {
    let latest = app
        .latency_history
        .get(&peer.name)
        .and_then(|s| s.stats().latest_ms)
        .or(peer.rtt_ms);
    if let Some(ms) = latest {
        let st = if ms >= warn_rtt_threshold_ms(peer.is_campus) {
            PeerVisualState::Warn
        } else {
            PeerVisualState::Live
        };
        return (st, Some(ms));
    }
    let net = &app.snapshot.network;
    let unrouted = (peer.is_campus && net.underlay.mode == "off-campus")
        || (peer.route_kind == "wg0" && !net.wg.as_ref().is_some_and(|w| w.active))
        || (peer.probe_ip.is_none() && peer.route_kind != "ssh-tunnel");
    if unrouted {
        return (PeerVisualState::Unrouted, None);
    }
    if peer.route_kind == "ssh-tunnel" {
        let campus_up = net.underlay.mode != "off-campus" && net.underlay.mode != "offline";
        return (
            if campus_up {
                PeerVisualState::Live
            } else {
                PeerVisualState::Unrouted
            },
            None,
        );
    }
    let has_samples = app
        .latency_history
        .get(&peer.name)
        .is_some_and(|s| !s.samples.is_empty());
    if has_samples {
        (PeerVisualState::Unreachable, None)
    } else {
        (PeerVisualState::Pending, None)
    }
}

fn render_topology_canvas(frame: &mut Frame, app: &mut App, ctx: RenderCtx, area: Rect) {
    app.topology_rect = area;
    if area.width == 0 || area.height == 0 {
        return;
    }
    let p = ctx.p;
    let g = app.glyphs;
    let net = &app.snapshot.network;
    let inner = inset_horizontal(area, 1, 1);
    if inner.width == 0 || inner.height == 0 {
        return;
    }

    let (hdr, body) = split_pane_header(inner);
    let title = match (app.topology_view, app.mask_ips) {
        (TopologyView::Layered, true) => "NETWORK TOPOLOGY · GLOBAL · MASKED",
        (TopologyView::Layered, false) => "NETWORK TOPOLOGY · GLOBAL",
        (TopologyView::Local, true) => "NETWORK TOPOLOGY · LOCAL · MASKED",
        (TopologyView::Local, false) => "NETWORK TOPOLOGY · LOCAL",
    };
    let view_hint = match app.topology_view {
        TopologyView::Layered => "[v] local routes",
        TopologyView::Local => "[v] global map",
    };
    let right_hint = if app.probe_in_flight {
        format!("{} probing · {view_hint}", SPINNER[app.tick % SPINNER.len()])
    } else {
        view_hint.to_string()
    };
    render_pane_header(frame, ctx, hdr, title, &right_hint, true);

    if body.width < 12 || body.height == 0 {
        return;
    }

    let selected = app.network_items.get(app.network_idx);
    let sel_local = matches!(selected, Some(NetworkItemKind::LocalHost));
    let sel_vpn = matches!(selected, Some(NetworkItemKind::Vpn));
    let sel_wg = matches!(selected, Some(NetworkItemKind::Wg));
    let sel_tunnel = matches!(selected, Some(NetworkItemKind::Tunnel));
    let sel_alma = matches!(selected, Some(NetworkItemKind::Alma));
    let sel_peer = |name: &str| matches!(selected, Some(NetworkItemKind::Peer(n)) if n == name);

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

    let vpn_entry = net.vpn.as_ref().and_then(|v| v.entries.first());
    let vpn_state = vpn_entry.map(|e| e.state.as_str()).unwrap_or("off");
    let vpn_degraded = vpn_entry.is_some_and(|e| {
        e.state == "on" && e.transport.as_deref() == Some("tls")
            || matches!(e.state.as_str(), "stalled" | "needs-auth")
    });
    let wg_active = net.wg.as_ref().is_some_and(|w| w.active);
    let tunnel_active = net
        .tunnel
        .as_ref()
        .is_some_and(|t| t.entries.iter().any(|e| e.active))
        || (machine == "laptop"
            && net
                .peers
                .iter()
                .any(|pr| pr.name == "workstation" && pr.route_kind == "ssh-tunnel")
            && matches!(vpn_state, "on" | "standby"));

    let on_campus_host = matches!(machine, "workstation" | "imrl" | "sicc");
    let vpn_active = machine == "laptop" && vpn_state == "on";
    let laptop_on_campus = machine == "laptop" && vpn_state == "standby";
    let campus_active = on_campus_host || vpn_active || laptop_on_campus;
    let alma_ready = net
        .alma
        .as_ref()
        .is_some_and(|a| matches!(a.state.as_str(), "on" | "standby"));
    let alma_warn = net
        .alma
        .as_ref()
        .is_some_and(|a| matches!(a.state.as_str(), "starting" | "degraded" | "unpaired"));
    let find_alma_prov_state = |host: &str| -> Option<&str> {
        let a = net.alma.as_ref()?;
        if let Some(pr) = a.providers.iter().find(|pr| pr.machine == host) {
            return Some(pr.state.as_str());
        }
        (machine == host).then_some(a.state.as_str())
    };
    let ws_prov_st = find_alma_prov_state("workstation");
    let lap_prov_st = find_alma_prov_state("laptop");
    let ws_ready = matches!(ws_prov_st, Some("on" | "standby"));
    let ws_warn = matches!(ws_prov_st, Some("starting" | "degraded" | "unpaired"));
    let lap_ready = matches!(lap_prov_st, Some("on" | "standby"));
    let lap_warn = matches!(lap_prov_st, Some("starting" | "degraded" | "unpaired"));
    let any_prov_ready = ws_ready
        || lap_ready
        || alma_ready
        || net.alma.as_ref().is_some_and(|a| {
            a.providers
                .iter()
                .any(|pr| matches!(pr.state.as_str(), "on" | "standby"))
        });
    let any_prov_warn = ws_warn
        || lap_warn
        || alma_warn
        || net.alma.as_ref().is_some_and(|a| {
            a.providers
                .iter()
                .any(|pr| matches!(pr.state.as_str(), "starting" | "degraded" | "unpaired"))
        });
    let any_prov_unpaired = matches!(ws_prov_st, Some("unpaired"))
        || matches!(lap_prov_st, Some("unpaired"))
        || net.alma.as_ref().is_some_and(|a| {
            a.state == "unpaired" || a.providers.iter().any(|pr| pr.state == "unpaired")
        });

    let find_peer = |name: &str| net.peers.iter().find(|pr| pr.name == name);

    // Compact summary fallback for narrow (<78 inner cols) or short (<7 body rows) panes.
    if body.width < 78 || body.height < 7 {
        let mut row0: Vec<Span<'static>> = vec![Span::styled(
            format!("{} {machine}", g.star),
            Style::default()
                .fg(if sel_local { p.primary } else { p.fg_bright })
                .add_modifier(Modifier::BOLD),
        )];
        for peer in net.peers.iter().take(4) {
            let (st, rtt) = classify_peer_visual(app, peer);
            let is_s = sel_peer(&peer.name);
            let (dot, col) = match st {
                PeerVisualState::Live => (g.on, p.ok),
                PeerVisualState::Warn => (g.on, p.warn),
                PeerVisualState::Unreachable => (g.warn, p.warn),
                PeerVisualState::Unrouted | PeerVisualState::Pending => (g.off, p.border),
            };
            row0.push(Span::styled("  ", Style::default().fg(p.border)));
            let label = match rtt {
                Some(ms) => format!("{dot} {} {}", peer.name, format_ms(ms)),
                None => format!("{dot} {}", peer.name),
            };
            row0.push(Span::styled(
                label,
                Style::default()
                    .fg(if is_s { p.primary } else { col })
                    .add_modifier(if is_s { Modifier::BOLD } else { Modifier::empty() }),
            ));
        }
        let mut compact = vec![Line::from(row0)];
        if body.height >= 2 {
            let mut active_channels: Vec<&str> = Vec::new();
            if vpn_active {
                active_channels.push("um vpn");
            } else if campus_active {
                active_channels.push("campus lan");
            }
            if wg_active {
                active_channels.push("imrl mesh");
            }
            if tunnel_active {
                active_channels.push("ssh tunnel");
            }
            if any_prov_ready {
                active_channels.push("alma relay");
            }
            if !active_channels.is_empty() {
                compact.push(Line::from(Span::styled(
                    format!("  {}", active_channels.join(" · ")),
                    Style::default().fg(p.fg),
                )));
            }
        }
        frame.render_widget(Paragraph::new(compact).style(ctx.base_style()), body);
        return;
    }

    // Dual-view 7-row Network Topology canvas:
    //   - TopologyView::Layered (Plan B): planar 3-column fleet map with zero crossed edges
    //       Col 1 (Edge/Mobile): iPhone · Alma / vps
    //       Col 2 (Personal):    workstation / laptop
    //       Col 3 (Campus/Hub):  imrl / sicc
    //   - TopologyView::Local (Plan A): ego-centric active route table from ★ <this-host>
    let wide = body.width >= 96;
    let alma_rtt = net
        .alma
        .as_ref()
        .filter(|a| a.active)
        .and_then(|a| {
            app.latency_history
                .get("alma-relay")
                .and_then(|s| s.stats().latest_ms)
                .or(a.rtt_ms)
        });

    let all_clients: Vec<&crate::alma::AlmaClientDevice> = net
        .alma
        .as_ref()
        .map(|a| a.clients.iter().collect())
        .unwrap_or_default();
    let live_clients: Vec<&crate::alma::AlmaClientDevice> = all_clients
        .iter()
        .copied()
        .filter(|c| c.connected)
        .collect();

    let max_name_w = if wide { 14usize } else { 12usize };
    let (alma_dot, alma_col, alma_name, alma_r) = if !live_clients.is_empty() {
        let first = mask_client_device_name(&live_clients[0].name, 0, app.mask_ips);
        let label = if live_clients.len() > 1 {
            let suffix = format!(" +{}", live_clients.len() - 1);
            let max_first = max_name_w.saturating_sub(display_width(&suffix));
            format!("{}{suffix}", truncate_to_width(&first, max_first))
        } else {
            truncate_to_width(&first, max_name_w)
        };
        (
            g.on,
            p.ok,
            label,
            alma_rtt.map(format_ms).unwrap_or_default(),
        )
    } else if any_prov_ready {
        let label = if let Some(first) = all_clients.first() {
            truncate_to_width(
                &mask_client_device_name(&first.name, 0, app.mask_ips),
                max_name_w,
            )
        } else {
            "ios · standby".to_string()
        };
        (
            g.ok,
            p.info,
            label,
            alma_rtt.map(format_ms).unwrap_or_else(|| "idle".to_string()),
        )
    } else if any_prov_warn {
        let label = if any_prov_unpaired {
            "alma · unpaired".to_string()
        } else {
            "ios · alma".to_string()
        };
        (g.warn, p.warn, label, String::new())
    } else {
        (g.off, p.border, "ios · alma".to_string(), String::new())
    };
    let alma_bc = if sel_alma { p.primary } else { alma_col };
    let alma_tc = if sel_alma {
        p.primary
    } else if !live_clients.is_empty() || any_prov_ready || any_prov_warn {
        p.fg_bright
    } else {
        p.fg
    };
    let alma_l = format!("{alma_dot} {alma_name}");

    if app.topology_view == TopologyView::Local {
        let total_w = body.width as usize;
        let ego_w = if wide { 24 } else { 20 };
        let trunk_len = 3usize;
        let spine_col = ego_w + trunk_len;
        let right_w = total_w.saturating_sub(spine_col + 1);
        let route_w = if wide { 24 } else { 18 }.min(right_w.saturating_sub(12));
        let rtt_w = 8usize;
        let target_w = right_w.saturating_sub(route_w + rtt_w + 1);

        let ego_bcol = if sel_local { p.primary } else { p.accent };
        let ego_bst = Style::default()
            .fg(ego_bcol)
            .add_modifier(if sel_local { Modifier::BOLD } else { Modifier::empty() });

        let host_role = if machine == "workstation" {
            "always-on"
        } else if machine == "laptop" {
            "on-demand"
        } else if machine == "imrl"
            && net.wg_topology.as_ref().is_some_and(|t| t.hub == "imrl")
        {
            "mesh hub"
        } else {
            "host"
        };
        let underlay_short = match net.underlay.mode.as_str() {
            "campus-lan" => "campus",
            "vpn" => "um vpn",
            "off-campus" => "off-campus",
            "offline" => "offline",
            other if !other.is_empty() => other,
            _ => "local",
        };
        let ego_meta = format!("{host_role} · {underlay_short}");
        let ego_addr = if wg_active {
            if let Some(ip) = net
                .wg
                .as_ref()
                .and_then(|w| w.address.as_deref())
                .or_else(|| {
                    net.wg_topology
                        .as_ref()
                        .and_then(|t| t.peers.get(machine))
                        .map(|wp| wp.ip.as_str())
                })
            {
                format!("wg0 {}", ip.split('/').next().unwrap_or(ip))
            } else {
                "wg0 active".to_string()
            }
        } else if let Some(iface) = net
            .underlay
            .default_iface
            .as_deref()
            .and_then(|d| net.underlay.interfaces.iter().find(|i| i.name == d))
            .or_else(|| {
                net.underlay
                    .interfaces
                    .iter()
                    .find(|i| i.up && i.ipv4.is_some())
            })
        {
            match iface.ipv4.as_deref() {
                Some(ip) => format!("{} {}", iface.name, mask_sensitive_addr(ip, app.mask_ips)),
                None => iface.name.clone(),
            }
        } else {
            "no active ipv4".to_string()
        };

        let render_ego_row = |row: usize| -> Vec<Span<'static>> {
            let inner_w = ego_w.saturating_sub(2);
            match row {
                1 => vec![Span::styled(format!("╭{}╮", "─".repeat(inner_w)), ego_bst)],
                2 => {
                    let lbl = truncate_to_width(&format!(" {} {machine}", g.star), inner_w);
                    vec![
                        Span::styled("│", ego_bst),
                        Span::styled(
                            pad_to_width(&lbl, inner_w),
                            Style::default()
                                .fg(if sel_local { p.primary } else { p.fg_bright })
                                .add_modifier(Modifier::BOLD),
                        ),
                        Span::styled("│", ego_bst),
                    ]
                }
                3 => {
                    let lbl = truncate_to_width(&format!("   {ego_meta}"), inner_w);
                    vec![
                        Span::styled("│", ego_bst),
                        Span::styled(pad_to_width(&lbl, inner_w), Style::default().fg(p.fg)),
                        Span::styled("│", ego_bst),
                    ]
                }
                4 => {
                    let lbl = truncate_to_width(&format!("   {ego_addr}"), inner_w);
                    vec![
                        Span::styled("│", ego_bst),
                        Span::styled(
                            pad_to_width(&lbl, inner_w),
                            Style::default().fg(if wg_active { p.ok } else { p.info }),
                        ),
                        Span::styled("│", ego_bst),
                    ]
                }
                5 => vec![Span::styled(format!("╰{}╯", "─".repeat(inner_w)), ego_bst)],
                _ => vec![Span::raw(" ".repeat(ego_w))],
            }
        };

        struct LocalBranch {
            route_lbl: String,
            inbound: bool,
            active: bool,
            edge_col: Color,
            target_lbl: String,
            target_col: Color,
            rtt_lbl: String,
            rtt_col: Color,
            bold: bool,
        }

        let mut branches: Vec<LocalBranch> = Vec::with_capacity(5);
        if net.alma.is_some() {
            let remote_host = (!alma_ready && any_prov_ready).then(|| {
                net.alma
                    .as_ref()
                    .and_then(|a| {
                        a.providers
                            .iter()
                            .find(|pr| !pr.is_local && matches!(pr.state.as_str(), "on" | "standby"))
                            .map(|pr| pr.machine.as_str())
                    })
                    .unwrap_or("peer")
            });
            let route_lbl = if let Some(rh) = remote_host {
                format!("alma via {rh}")
            } else if !live_clients.is_empty() {
                "alma relay".to_string()
            } else if any_prov_ready {
                "alma standby".to_string()
            } else if any_prov_unpaired {
                "alma unpaired".to_string()
            } else {
                "alma off".to_string()
            };
            let active = !live_clients.is_empty() || any_prov_ready;
            let edge_col = if sel_alma {
                p.primary
            } else if !live_clients.is_empty() {
                p.ok
            } else if any_prov_ready {
                p.info
            } else if any_prov_warn {
                p.warn
            } else {
                p.border
            };
            branches.push(LocalBranch {
                route_lbl,
                inbound: true,
                active,
                edge_col,
                target_lbl: alma_l.clone(),
                target_col: alma_tc,
                rtt_lbl: alma_r.clone(),
                rtt_col: edge_col,
                bold: sel_alma,
            });
        }

        let peer_limit = 5usize.saturating_sub(branches.len());
        for peer in net.peers.iter().take(peer_limit) {
            let (st, rtt) = classify_peer_visual(app, peer);
            let route_lbl = match peer.route_kind.as_str() {
                "wg0" => {
                    if wide {
                        "imrl mesh (wg0)"
                    } else {
                        "imrl mesh"
                    }
                }
                "ssh-tunnel" => "ssh tunnel",
                "vpn0" => "um vpn",
                "campus-lan" => "campus lan",
                "wan" => "direct",
                _ => "unrouted",
            }
            .to_string();
            let is_sel_branch = sel_peer(&peer.name)
                || (sel_wg && peer.route_kind == "wg0")
                || (sel_vpn && peer.route_kind == "vpn0")
                || (sel_tunnel && peer.route_kind == "ssh-tunnel");
            let (dot, base_col, active) = match st {
                PeerVisualState::Live => (g.on, p.ok, true),
                PeerVisualState::Warn => (g.on, p.warn, true),
                PeerVisualState::Unreachable => (g.warn, p.warn, false),
                PeerVisualState::Unrouted | PeerVisualState::Pending => (g.off, p.border, false),
            };
            let edge_col = if is_sel_branch { p.primary } else { base_col };
            let mut badges = String::new();
            if matches!(peer.mux_state, MuxState::Alive { .. }) {
                badges.push_str(" · mux");
            }
            if !peer.mosh_pids.is_empty() {
                badges.push_str(" · mosh");
            }
            let target_lbl = format!("{dot} {}{badges}", peer.name);
            let target_col = if is_sel_branch {
                p.primary
            } else if active {
                p.fg_bright
            } else {
                p.fg
            };
            branches.push(LocalBranch {
                route_lbl,
                inbound: false,
                active,
                edge_col,
                target_lbl,
                target_col,
                rtt_lbl: rtt.map(format_ms).unwrap_or_default(),
                rtt_col: edge_col,
                bold: is_sel_branch,
            });
        }

        let branch_rows: Vec<usize> = match branches.len() {
            0 => Vec::new(),
            1 => vec![3],
            2 => vec![2, 4],
            3 => vec![2, 3, 4],
            4 => vec![1, 2, 3, 4],
            _ => vec![1, 2, 3, 4, 5],
        };
        let min_br = branch_rows.first().copied().unwrap_or(3);
        let max_br = branch_rows.last().copied().unwrap_or(3);
        let any_active_branch = branches.iter().any(|b| b.active);
        let spine_st = Style::default().fg(if sel_local {
            p.primary
        } else if any_active_branch {
            p.accent
        } else {
            p.border
        });

        let mut lines: Vec<Line<'static>> = Vec::with_capacity(7);
        for row in 0..6 {
            let mut spans = render_ego_row(row);
            if branches.is_empty() {
                if row == 3 {
                    spans.push(Span::styled("   no configured peers", Style::default().fg(p.fg)));
                }
                lines.push(Line::from(spans));
                continue;
            }
            if row == 3 {
                spans.push(Span::styled(
                    if any_active_branch { "━━━" } else { "───" },
                    spine_st,
                ));
            } else {
                spans.push(Span::raw(" ".repeat(trunk_len)));
            }
            let br_idx = branch_rows.iter().position(|&r| r == row);
            let junction = if row == 3 {
                let above = min_br < 3;
                let below = max_br > 3;
                match (above, below, br_idx.is_some()) {
                    (true, true, true) => '╋',
                    (true, true, false) => '┫',
                    (true, false, true) => '┻',
                    (true, false, false) => '┛',
                    (false, true, true) => '┳',
                    (false, true, false) => '┓',
                    (false, false, _) => '━',
                }
            } else if row < min_br || row > max_br {
                ' '
            } else if row == min_br && row < 3 {
                '╭'
            } else if row == max_br && row > 3 {
                '╰'
            } else if br_idx.is_some() {
                '├'
            } else {
                '│'
            };
            spans.push(Span::styled(junction.to_string(), spine_st));

            if let Some(idx) = br_idx {
                let b = &branches[idx];
                let est = Style::default()
                    .fg(b.edge_col)
                    .add_modifier(if b.bold { Modifier::BOLD } else { Modifier::empty() });
                let ch = if b.active { '━' } else { '╌' };
                let edge_str = if b.inbound {
                    let lbl = truncate_to_width(&b.route_lbl, route_w.saturating_sub(5));
                    let lw = display_width(&lbl);
                    let tail = route_w.saturating_sub(lw + 5);
                    format!("◀{ch} {lbl} {} ", ch.to_string().repeat(tail.max(1)))
                } else {
                    let lbl = truncate_to_width(&b.route_lbl, route_w.saturating_sub(5));
                    let lw = display_width(&lbl);
                    let tail = route_w.saturating_sub(lw + 5);
                    format!("{ch} {lbl} {}▶ ", ch.to_string().repeat(tail.max(1)))
                };
                spans.push(Span::styled(pad_to_width(&edge_str, route_w), est));
                let tst = Style::default()
                    .fg(b.target_col)
                    .add_modifier(if b.bold { Modifier::BOLD } else { Modifier::empty() });
                let target_txt = pad_to_width(&truncate_to_width(&b.target_lbl, target_w), target_w);
                spans.push(Span::styled(target_txt, tst));
                if !b.rtt_lbl.is_empty() && rtt_w > 0 {
                    let rw = display_width(&b.rtt_lbl);
                    let lpad = rtt_w.saturating_sub(rw);
                    spans.push(Span::raw(" ".repeat(lpad)));
                    spans.push(Span::styled(b.rtt_lbl.clone(), Style::default().fg(b.rtt_col)));
                }
            }
            lines.push(Line::from(spans));
        }

        // Row 6: concise local underlay strip.
        let egress_str = match net.underlay.default_iface.as_deref() {
            Some(name) => {
                let ip_part = net
                    .underlay
                    .interfaces
                    .iter()
                    .find(|i| i.name == name)
                    .and_then(|i| i.ipv4.as_deref())
                    .map(|ip| format!(" ({})", mask_sensitive_addr(ip, app.mask_ips)))
                    .unwrap_or_default();
                format!("{name}{ip_part}")
            }
            None => "none".to_string(),
        };
        let alive_mux = net
            .peers
            .iter()
            .filter(|pr| matches!(pr.mux_state, MuxState::Alive { .. }))
            .count();
        let summary = format!(
            "  egress: {egress_str} · underlay: {} · mux: {alive_mux} active",
            if net.underlay.mode.is_empty() {
                "unknown"
            } else {
                net.underlay.mode.as_str()
            }
        );
        lines.push(Line::from(Span::styled(
            truncate_to_width(&summary, total_w),
            Style::default().fg(p.fg),
        )));
        frame.render_widget(Paragraph::new(lines).style(ctx.base_style()), body);
        return;
    }

    // Plan B (`TopologyView::Layered`): Planar 3-Column Layered Global Architecture Map (7 rows, zero crossings).
    //   Col 1 (Mobile & Public Edge): iPhone · Alma (top), vps (bottom)
    //   Col 2 (Personal Compute):     workstation (top),   laptop (bottom)
    //   Col 3 (IMRL Hub & Campus):    imrl (top),          sicc (bottom)
    let (w1, e1, w2, e2, w3): (usize, usize, usize, usize, usize) = if wide {
        (20, 17, 20, 17, 20)
    } else {
        (16, 14, 16, 14, 16)
    };
    let stem1 = w1 / 2;
    let stem2 = w1 + e1 + w2 / 2;
    let tee2_off = e2 - 4;
    let tee2_col = w1 + e1 + w2 + tee2_off;
    let stem3 = w1 + e1 + w2 + e2 + w3 / 2;

    let node_visual = |name: &str| -> (String, String, Color, Color, bool) {
        let is_cur = name == machine;
        let is_sel = (is_cur && sel_local) || sel_peer(name);
        if is_cur {
            let bcol = if is_sel { p.primary } else { p.accent };
            return (
                format!("{} {name}", g.star),
                String::new(),
                bcol,
                p.fg_bright,
                is_sel,
            );
        }
        if let Some(peer) = find_peer(name) {
            let (st, rtt) = classify_peer_visual(app, peer);
            let (dot, col, rtt_str) = match st {
                PeerVisualState::Live => (g.on, p.ok, rtt.map(format_ms).unwrap_or_default()),
                PeerVisualState::Warn => (g.on, p.warn, rtt.map(format_ms).unwrap_or_default()),
                PeerVisualState::Unreachable => (g.warn, p.warn, String::new()),
                PeerVisualState::Unrouted | PeerVisualState::Pending => {
                    (g.off, p.border, String::new())
                }
            };
            let bcol = if is_sel { p.primary } else { col };
            let tcol = if is_sel {
                p.primary
            } else if matches!(st, PeerVisualState::Unrouted | PeerVisualState::Pending) {
                p.fg
            } else {
                p.fg_bright
            };
            (format!("{dot} {name}"), rtt_str, bcol, tcol, is_sel)
        } else {
            let bcol = if is_sel { p.primary } else { p.border };
            (format!("{} {name}", g.off), String::new(), bcol, p.fg, is_sel)
        }
    };

    let render_box_top = |w: usize, col: Color, bold: bool, top_conn: bool| -> Span<'static> {
        let inner_w = w.saturating_sub(2);
        let st = Style::default()
            .fg(col)
            .add_modifier(if bold { Modifier::BOLD } else { Modifier::empty() });
        if top_conn {
            let l = inner_w / 2;
            let r = inner_w.saturating_sub(l + 1);
            Span::styled(format!("╭{}┴{}╮", "─".repeat(l), "─".repeat(r)), st)
        } else {
            Span::styled(format!("╭{}╮", "─".repeat(inner_w)), st)
        }
    };
    let render_box_bot = |w: usize, col: Color, bold: bool, bot_conn: bool| -> Span<'static> {
        let inner_w = w.saturating_sub(2);
        let st = Style::default()
            .fg(col)
            .add_modifier(if bold { Modifier::BOLD } else { Modifier::empty() });
        if bot_conn {
            let l = inner_w / 2;
            let r = inner_w.saturating_sub(l + 1);
            Span::styled(format!("╰{}┬{}╯", "─".repeat(l), "─".repeat(r)), st)
        } else {
            Span::styled(format!("╰{}╯", "─".repeat(inner_w)), st)
        }
    };
    let render_box_mid = |w: usize, left_lbl: &str, right_lbl: &str, bcol: Color, tcol: Color, bold: bool| -> Vec<Span<'static>> {
        let inner_w = w.saturating_sub(2);
        let pad_sides = usize::from(wide);
        let avail = inner_w.saturating_sub(pad_sides * 2);
        let lw = display_width(left_lbl);
        let rw = display_width(right_lbl);
        let bst = Style::default()
            .fg(bcol)
            .add_modifier(if bold { Modifier::BOLD } else { Modifier::empty() });
        let tst = Style::default()
            .fg(tcol)
            .add_modifier(if bold || left_lbl.starts_with(g.star) {
                Modifier::BOLD
            } else {
                Modifier::empty()
            });
        let rtt_st = Style::default().fg(bcol);
        let side = " ".repeat(pad_sides);

        let mut spans = vec![Span::styled("│", bst), Span::raw(side.clone())];
        if !right_lbl.is_empty() && lw + 1 + rw <= avail {
            let gap = avail - lw - rw;
            spans.push(Span::styled(left_lbl.to_string(), tst));
            spans.push(Span::raw(" ".repeat(gap)));
            spans.push(Span::styled(right_lbl.to_string(), rtt_st));
        } else {
            let body_txt = pad_to_width(left_lbl, avail);
            spans.push(Span::styled(body_txt, tst));
        }
        spans.push(Span::raw(side));
        spans.push(Span::styled("│", bst));
        spans
    };

    let fill_labeled = |label: &str, width: usize, ch: char| -> String {
        let trimmed = truncate_to_width(label, width.saturating_sub(2));
        let lw = display_width(&trimmed);
        if lw + 2 <= width {
            let rem = width - lw - 2;
            let l = rem / 2;
            let r = rem - l;
            format!(
                "{} {trimmed} {}",
                ch.to_string().repeat(l),
                ch.to_string().repeat(r)
            )
        } else {
            ch.to_string().repeat(width)
        }
    };

    let (lap_l, lap_r, lap_bc, lap_tc, lap_b) = node_visual("laptop");
    let (imrl_l, imrl_r, imrl_bc, imrl_tc, imrl_b) = node_visual("imrl");
    let (ws_l, ws_r, ws_bc, ws_tc, ws_b) = node_visual("workstation");
    let (sicc_l, sicc_r, sicc_bc, sicc_tc, sicc_b) = node_visual("sicc");
    let (vps_l, vps_r, vps_bc, vps_tc, vps_b) = node_visual("vps");

    let vpn_edge_active = vpn_active || laptop_on_campus;
    let vpn_col = if sel_vpn {
        p.primary
    } else if vpn_degraded {
        p.warn
    } else if vpn_edge_active {
        p.ok
    } else {
        p.border
    };
    let vpn_st = Style::default()
        .fg(vpn_col)
        .add_modifier(if sel_vpn { Modifier::BOLD } else { Modifier::empty() });

    let campus_col = if campus_active { p.ok } else { p.border };
    let campus_st = Style::default().fg(campus_col);

    let wg_col = if sel_wg {
        p.primary
    } else if wg_active {
        p.ok
    } else {
        p.border
    };
    let wg_st = Style::default()
        .fg(wg_col)
        .add_modifier(if sel_wg { Modifier::BOLD } else { Modifier::empty() });

    let tun_col = if sel_tunnel {
        p.primary
    } else if tunnel_active {
        p.info
    } else {
        p.border
    };
    let tun_st = Style::default()
        .fg(tun_col)
        .add_modifier(if sel_tunnel { Modifier::BOLD } else { Modifier::empty() });

    let vps_live = find_peer("vps")
        .is_some_and(|pr| matches!(classify_peer_visual(app, pr).0, PeerVisualState::Live | PeerVisualState::Warn));
    let direct_active = vps_live || machine == "vps";
    let direct_col = if vps_b {
        p.primary
    } else if direct_active {
        p.ok
    } else {
        p.border
    };
    let direct_st = Style::default().fg(direct_col);

    let ws_link = ws_ready || ws_warn || (!lap_ready && !lap_warn);
    let lap_link = lap_ready || lap_warn || (sel_alma && machine == "laptop" && !ws_ready);
    let ws_edge_col = if sel_alma && ws_link {
        p.primary
    } else if ws_ready {
        if !live_clients.is_empty() { p.ok } else { p.info }
    } else if ws_warn {
        p.warn
    } else {
        p.border
    };
    let ws_edge_st = Style::default()
        .fg(ws_edge_col)
        .add_modifier(if sel_alma && ws_link { Modifier::BOLD } else { Modifier::empty() });
    let lap_edge_col = if sel_alma && lap_link {
        p.primary
    } else if lap_ready {
        if !live_clients.is_empty() { p.ok } else { p.info }
    } else if lap_warn {
        p.warn
    } else {
        p.border
    };
    let lap_edge_st = Style::default()
        .fg(lap_edge_col)
        .add_modifier(if sel_alma && lap_link { Modifier::BOLD } else { Modifier::empty() });

    let ws_core_lbl = if wg_active {
        "imrl mesh"
    } else if tunnel_active {
        "ssh tunnel"
    } else {
        "imrl mesh"
    };
    let ws_core_active = wg_active || tunnel_active;
    let ws_core_ch = if ws_core_active { '━' } else { '╌' };
    let ws_core_st = if sel_tunnel || (!wg_active && tunnel_active) {
        tun_st
    } else {
        wg_st
    };

    let lap_uplink_lbl = if wg_active && machine == "laptop" {
        "imrl mesh"
    } else if vpn_active {
        "um vpn"
    } else if laptop_on_campus {
        "campus lan"
    } else if wg_active {
        "imrl mesh"
    } else {
        "wg / vpn"
    };
    let lap_uplink_active = wg_active || vpn_edge_active;
    let lap_up_ch = if lap_uplink_active { '━' } else { '╌' };
    let lap_up_st = if sel_vpn || (vpn_edge_active && !wg_active) {
        vpn_st
    } else {
        wg_st
    };

    let spine_active = ws_core_active || lap_uplink_active;
    let spine_st = if sel_wg || wg_active {
        wg_st
    } else if sel_vpn || vpn_edge_active {
        vpn_st
    } else if sel_tunnel || tunnel_active {
        tun_st
    } else {
        Style::default().fg(p.border)
    };
    let spine_v = if spine_active { "┃" } else { "╎" };
    let tee_glyph = if spine_active { "┳━━▶" } else { "┬╌╌▶" };

    let mut lines: Vec<Line<'static>> = Vec::with_capacity(7);

    // R0: top borders of iPhone/Alma (Col 1), workstation (Col 2), imrl (Col 3)
    lines.push(Line::from(vec![
        render_box_top(w1, alma_bc, sel_alma, false),
        Span::raw(" ".repeat(e1)),
        render_box_top(w2, ws_bc, ws_b, false),
        Span::raw(" ".repeat(e2)),
        render_box_top(w3, imrl_bc, imrl_b, false),
    ]));

    // R1: [iPhone · Alma] ── alma relay ──▶ [workstation] ◀── imrl mesh ──┳━━▶ [imrl]
    let ws_alma_ch = if ws_ready { '━' } else { '╌' };
    let mut r1 = render_box_mid(w1, &alma_l, &alma_r, alma_bc, alma_tc, sel_alma);
    r1.push(Span::styled(
        format!("{}▶", fill_labeled("alma relay", e1.saturating_sub(1), ws_alma_ch)),
        ws_edge_st,
    ));
    r1.extend(render_box_mid(w2, &ws_l, &ws_r, ws_bc, ws_tc, ws_b));
    r1.push(Span::styled(
        format!("◀{}", fill_labeled(ws_core_lbl, tee2_off.saturating_sub(1), ws_core_ch)),
        ws_core_st,
    ));
    r1.push(Span::styled(tee_glyph, spine_st));
    r1.extend(render_box_mid(w3, &imrl_l, &imrl_r, imrl_bc, imrl_tc, imrl_b));
    lines.push(Line::from(r1));

    // R2: bottom borders of iPhone/Alma (optional bot_conn), workstation, imrl (bot_conn) + vertical uplink spine
    lines.push(Line::from(vec![
        render_box_bot(w1, alma_bc, sel_alma, lap_link),
        Span::raw(" ".repeat(e1)),
        render_box_bot(w2, ws_bc, ws_b, false),
        Span::raw(" ".repeat(tee2_off)),
        Span::styled(spine_v, spine_st),
        Span::raw("   "),
        render_box_bot(w3, imrl_bc, imrl_b, true),
    ]));

    // R3: optional iPhone -> laptop Alma elbow + vertical IMRL uplink spine + vertical imrl -> sicc campus lan
    let mut r3: Vec<Span<'static>> = Vec::new();
    if lap_link {
        let lap_ch = if lap_ready { '─' } else { '╌' };
        let lap_lbl = if lap_ready { "alma relay" } else { "on-demand" };
        r3.push(Span::raw(" ".repeat(stem1)));
        r3.push(Span::styled(
            format!("╰{}┐", fill_labeled(lap_lbl, stem2.saturating_sub(stem1 + 1), lap_ch)),
            lap_edge_st,
        ));
        if tee2_col > stem2 + 1 {
            r3.push(Span::raw(" ".repeat(tee2_col - (stem2 + 1))));
        }
    } else {
        r3.push(Span::raw(" ".repeat(tee2_col)));
    }
    r3.push(Span::styled(spine_v, spine_st));
    if stem3 > tee2_col + 1 {
        r3.push(Span::raw(" ".repeat(stem3 - (tee2_col + 1))));
    }
    let campus_pipe = if campus_active { "│" } else { "╎" };
    let campus_tail = truncate_to_width(" campus lan", (body.width as usize).saturating_sub(stem3 + 1));
    r3.push(Span::styled(format!("{campus_pipe}{campus_tail}"), campus_st));
    lines.push(Line::from(r3));

    // R4: top borders of vps (Col 1), laptop (Col 2, optional top_conn), sicc (Col 3, top_conn) + vertical spine
    lines.push(Line::from(vec![
        render_box_top(w1, vps_bc, vps_b, false),
        Span::raw(" ".repeat(e1)),
        render_box_top(w2, lap_bc, lap_b, lap_link),
        Span::raw(" ".repeat(tee2_off)),
        Span::styled(spine_v, spine_st),
        Span::raw("   "),
        render_box_top(w3, sicc_bc, sicc_b, true),
    ]));

    // R5: [vps] ◀── direct ──▶ [laptop] ── imrl mesh / um vpn ──┛   [sicc]
    let direct_ch = if direct_active { '━' } else { '╌' };
    let elbow = if lap_uplink_active { "┛" } else { "┘" };
    let mut r5 = render_box_mid(w1, &vps_l, &vps_r, vps_bc, vps_tc, vps_b);
    r5.push(Span::styled(
        format!("◀{}▶", fill_labeled("direct", e1.saturating_sub(2), direct_ch)),
        direct_st,
    ));
    r5.extend(render_box_mid(w2, &lap_l, &lap_r, lap_bc, lap_tc, lap_b));
    r5.push(Span::styled(
        format!("{}{elbow}   ", fill_labeled(lap_uplink_lbl, tee2_off, lap_up_ch)),
        lap_up_st,
    ));
    r5.extend(render_box_mid(w3, &sicc_l, &sicc_r, sicc_bc, sicc_tc, sicc_b));
    lines.push(Line::from(r5));

    // R6: bottom borders of vps, laptop, sicc
    lines.push(Line::from(vec![
        render_box_bot(w1, vps_bc, vps_b, false),
        Span::raw(" ".repeat(e1)),
        render_box_bot(w2, lap_bc, lap_b, false),
        Span::raw(" ".repeat(e2)),
        render_box_bot(w3, sicc_bc, sicc_b, false),
    ]));

    frame.render_widget(Paragraph::new(lines).style(ctx.base_style()), body);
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
        .map(|ip| mask_sensitive_addr(ip, mask_ips))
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
            Style::default().fg(p.fg_bright).add_modifier(Modifier::BOLD),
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
                Constraint::Length(9),
                Constraint::Length(1),
                Constraint::Min(0),
            ])
            .split(area);
        render_topology_canvas(frame, app, ctx, rows[0]);
        let rule = "─".repeat(rows[1].width as usize);
        frame.render_widget(
            Paragraph::new(Line::from(Span::styled(rule, Style::default().fg(p.border))))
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
            Paragraph::new(Line::from(Span::styled(rule, Style::default().fg(p.border))))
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
                    app.glyphs.star,
                    c,
                    st_lbl.to_string(),
                    machine.to_string(),
                    rate_txt,
                )
            }
            NetworkItemKind::Vpn => {
                let v = net.vpn.as_ref().expect("vpn present");
                let first = v.entries.first();
                let title_name = first
                    .map(|e| e.name.as_str())
                    .filter(|s| !s.is_empty())
                    .unwrap_or("University of Macau")
                    .to_string();
                let st = first.map(|e| e.state.as_str()).unwrap_or("off");
                let tr = first.and_then(|e| e.transport.as_deref());
                let rtt = first.and_then(|e| e.rtt_ms);
                let (ic, c, lbl, sub) = if !v.openconnect_plugin {
                    (
                        app.glyphs.warn,
                        p.warn,
                        "missing".to_string(),
                        "ssl vpn · plugin unavailable".to_string(),
                    )
                } else {
                    match st {
                        "on" => {
                            let degraded = tr == Some("tls");
                            let rtt_lbl = rtt
                                .map(|ms| format!("{ms}ms"))
                                .unwrap_or_else(|| "on".to_string());
                            let sub_txt = if degraded {
                                "ssl vpn · connected · tls".to_string()
                            } else {
                                "ssl vpn · connected".to_string()
                            };
                            (
                                app.glyphs.on,
                                if degraded { p.warn } else { p.ok },
                                rtt_lbl,
                                sub_txt,
                            )
                        }
                        "standby" => (
                            app.glyphs.ok,
                            p.info,
                            "standby".to_string(),
                            "ssl vpn · on campus lan".to_string(),
                        ),
                        "connecting" | "needs-auth" | "stalled" => {
                            (app.glyphs.warn, p.warn, st.to_string(), "ssl vpn".to_string())
                        }
                        _ => (app.glyphs.off, p.border, String::new(), "ssl vpn".to_string()),
                    }
                };
                (ic, c, lbl, title_name, sub)
            }
            NetworkItemKind::Wg => {
                let w = net.wg.as_ref().expect("wg present");
                let (ic, c, lbl, sub) = match w.state.as_str() {
                    "on" => (
                        app.glyphs.on,
                        p.ok,
                        "on".to_string(),
                        if w.role.as_deref() == Some("hub") {
                            "wireguard · hub".to_string()
                        } else {
                            "wireguard · active".to_string()
                        },
                    ),
                    "standby" => (
                        app.glyphs.ok,
                        p.info,
                        "standby".to_string(),
                        "wireguard · ready on campus".to_string(),
                    ),
                    "warn" => (
                        app.glyphs.warn,
                        p.warn,
                        "degraded".to_string(),
                        "wireguard · degraded".to_string(),
                    ),
                    "uninitialized" => (
                        app.glyphs.off,
                        p.border,
                        "setup needed".to_string(),
                        "wireguard · setup needed".to_string(),
                    ),
                    _ => (app.glyphs.off, p.border, String::new(), "wireguard".to_string()),
                };
                (ic, c, lbl, crate::wg::WG_NM_CONN_NAME.to_string(), sub)
            }
            NetworkItemKind::Tunnel => {
                let t = net.tunnel.as_ref().expect("tunnel present");
                let all_active = !t.entries.is_empty() && t.entries.iter().all(|e| e.active);
                let any_running = t
                    .entries
                    .iter()
                    .any(|e| tunnel_is_running_or_retrying(&e.service_state));
                let (ic, c, lbl) = if !t.template_present {
                    (app.glyphs.warn, p.warn, "missing")
                } else if all_active {
                    (app.glyphs.on, p.ok, "on")
                } else if any_running {
                    (app.glyphs.warn, p.warn, "retrying")
                } else {
                    (app.glyphs.off, p.border, "")
                };
                let targets = t
                    .entries
                    .iter()
                    .map(|e| format!("via {}", e.target))
                    .collect::<Vec<_>>()
                    .join(" · ");
                let sub = if targets.is_empty() {
                    "reverse tunnel".to_string()
                } else {
                    format!("reverse · {targets}")
                };
                (ic, c, lbl.to_string(), "SSH Tunnel".to_string(), sub)
            }
            NetworkItemKind::Alma => {
                let a = net.alma.as_ref().expect("alma present");
                let rtt = app
                    .latency_history
                    .get("alma-relay")
                    .and_then(|s| s.stats().latest_ms)
                    .or(a.rtt_ms);
                let live_first = a
                    .clients
                    .iter()
                    .enumerate()
                    .find(|(_, c)| c.connected)
                    .map(|(i, c)| mask_client_device_name(&c.name, i, app.mask_ips));
                let active_hosts: Vec<&str> = a
                    .providers
                    .iter()
                    .filter(|pr| matches!(pr.state.as_str(), "on" | "standby"))
                    .map(|pr| match pr.machine.as_str() {
                        "workstation" => "ws",
                        "laptop" => "lap",
                        other => other,
                    })
                    .collect();
                let remote_active_hosts: Vec<&str> = a
                    .providers
                    .iter()
                    .filter(|pr| !pr.is_local && matches!(pr.state.as_str(), "on" | "standby"))
                    .map(|pr| match pr.machine.as_str() {
                        "workstation" => "ws",
                        "laptop" => "lap",
                        other => other,
                    })
                    .collect();
                let remote_on = a
                    .providers
                    .iter()
                    .any(|pr| !pr.is_local && pr.state == "on");
                let host_tag = if active_hosts.is_empty() {
                    a.role.clone()
                } else {
                    active_hosts.join("+")
                };
                let (ic, c, lbl, sub) = match a.state.as_str() {
                    "on" => (
                        app.glyphs.on,
                        p.ok,
                        rtt.map(format_ms).unwrap_or_else(|| "on".to_string()),
                        match live_first {
                            Some(name) => format!("{host_tag} · {name}"),
                            None => format!("{host_tag} · herdr bridge"),
                        },
                    ),
                    "standby" if remote_on || live_first.is_some() => {
                        let remote_tag = if remote_active_hosts.is_empty() {
                            host_tag.clone()
                        } else {
                            remote_active_hosts.join("+")
                        };
                        let badge = if remote_active_hosts.is_empty() {
                            rtt.map(format_ms).unwrap_or_else(|| "on".to_string())
                        } else {
                            format!("{remote_tag}:on")
                        };
                        (
                            app.glyphs.on,
                            p.ok,
                            badge,
                            match live_first {
                                Some(name) => format!("local idle · {remote_tag} · {name}"),
                                None => format!("local idle · {remote_tag} active"),
                            },
                        )
                    }
                    "standby" => (
                        app.glyphs.ok,
                        p.info,
                        rtt.map(format_ms).unwrap_or_else(|| "standby".to_string()),
                        if !a.clients.is_empty() {
                            format!("{host_tag} · {} paired (idle)", a.clients.len())
                        } else {
                            format!("{host_tag} · herdr bridge")
                        },
                    ),
                    "unpaired" => (
                        app.glyphs.warn,
                        p.warn,
                        "unpaired".to_string(),
                        "run `dotfiles net alma pair`".to_string(),
                    ),
                    "starting" => (
                        app.glyphs.warn,
                        p.warn,
                        "starting".to_string(),
                        "herdr bridge · starting".to_string(),
                    ),
                    "degraded" => (
                        app.glyphs.warn,
                        p.warn,
                        "degraded".to_string(),
                        "herdr bridge · check unit".to_string(),
                    ),
                    "uninstalled" if !remote_active_hosts.is_empty() => {
                        let remote_tag = remote_active_hosts.join("+");
                        if remote_on || live_first.is_some() {
                            (
                                app.glyphs.on,
                                p.ok,
                                format!("{remote_tag}:on"),
                                match live_first {
                                    Some(name) => format!("local unsynced · {remote_tag} · {name}"),
                                    None => format!("local unsynced · {remote_tag} active"),
                                },
                            )
                        } else {
                            (
                                app.glyphs.ok,
                                p.info,
                                format!("{remote_tag}:idle"),
                                format!("local unsynced · {remote_tag} standby"),
                            )
                        }
                    }
                    "uninstalled" => (
                        app.glyphs.off,
                        p.border,
                        "not synced".to_string(),
                        "herdr bridge · run fetch sync".to_string(),
                    ),
                    _ if !remote_active_hosts.is_empty() => {
                        let remote_tag = remote_active_hosts.join("+");
                        if remote_on || live_first.is_some() {
                            (
                                app.glyphs.on,
                                p.ok,
                                format!("{remote_tag}:on"),
                                match live_first {
                                    Some(name) => format!("local off · {remote_tag} · {name}"),
                                    None => format!("local off · {remote_tag} active"),
                                },
                            )
                        } else {
                            (
                                app.glyphs.ok,
                                p.info,
                                format!("{remote_tag}:idle"),
                                format!("local off · {remote_tag} standby"),
                            )
                        }
                    }
                    _ => (
                        app.glyphs.off,
                        p.border,
                        String::new(),
                        format!("{} · stopped", a.role),
                    ),
                };
                (ic, c, lbl, crate::alma::ALMA_DISPLAY_NAME.to_string(), sub)
            }
            NetworkItemKind::Peer(name) => {
                if let Some(peer) = net.peers.iter().find(|pr| pr.name == *name) {
                    let (st, rtt) = classify_peer_visual(app, peer);
                    let (ic, col, state_s) = match st {
                        PeerVisualState::Live => {
                            (app.glyphs.on, p.ok, rtt.map(format_ms).unwrap_or_default())
                        }
                        PeerVisualState::Warn => {
                            (app.glyphs.on, p.warn, rtt.map(format_ms).unwrap_or_default())
                        }
                        PeerVisualState::Unreachable => {
                            (app.glyphs.warn, p.warn, "unreachable".to_string())
                        }
                        PeerVisualState::Unrouted | PeerVisualState::Pending => {
                            (app.glyphs.off, p.border, String::new())
                        }
                    };
                    let mut badges: Vec<String> = Vec::new();
                    let route_lbl = semantic_route_label(&peer.route_kind);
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
                Style::default().fg(p.fg_bright).add_modifier(Modifier::BOLD),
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
            if let Some(a) = &net.alma {
                let live_cnt = a
                    .clients
                    .iter()
                    .filter(|c| c.connected && c.host.as_deref().unwrap_or(machine) == machine)
                    .count();
                let alma_summary = if live_cnt > 0 {
                    format!("{} · {} · {live_cnt} client(s) connected", a.role, a.state)
                } else {
                    format!("{} · {}", a.role, a.state)
                };
                lines.push(kv("Alma Service", &alma_summary, p));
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
        Some(NetworkItemKind::Vpn) => {
            let mut vpn_title = "CAMPUS SSL VPN".to_string();
            if let Some(vs) = &net.vpn {
                if vs.entries.len() == 1 && !vs.entries[0].name.is_empty() {
                    vpn_title = vs.entries[0].name.to_ascii_uppercase();
                }
                lines.push(kv(
                    "Template",
                    if vs.template_present {
                        "~/.config/systemd/user/vpn@.service"
                    } else {
                        "missing (run `dotfiles sync`)"
                    },
                    p,
                ));
                lines.push(kv(
                    "NM Plugin",
                    if vs.openconnect_plugin {
                        "network-manager-openconnect (present)"
                    } else {
                        "missing (run `dotfiles sync`)"
                    },
                    p,
                ));
                lines.push(kv(
                    "Browser",
                    vs.browser.as_deref().unwrap_or("missing (install Google Chrome)"),
                    p,
                ));
                lines.push(Line::raw(""));
                lines.push(section_heading("Configured Profiles", p));
                for e in &vs.entries {
                    let mut detail = format!("{} · {} · unit {}", e.state, e.provider, e.service_state);
                    if let Some(addr) = &e.address {
                        detail.push_str(&format!(" · {}", mask_sensitive_addr(addr, app.mask_ips)));
                    }
                    if let Some(tr) = &e.transport {
                        detail.push_str(&format!(" · {tr}"));
                    }
                    if let Some(ms) = e.rtt_ms {
                        detail.push_str(&format!(" · {ms}ms"));
                    }
                    lines.push(kv(&format!("{} ({})", e.id, e.name), &detail, p));
                    lines.push(kv(
                        "  Portal",
                        &mask_sensitive_addr(&e.portal, app.mask_ips),
                        p,
                    ));
                    if let Some(note) = &e.detail {
                        lines.push(Line::from(Span::styled(
                            format!("  {}  {note}", app.glyphs.warn),
                            Style::default().fg(p.warn),
                        )));
                    }
                }
                let vpn_paused = vs
                    .entries
                    .first()
                    .filter(|e| e.state != "on")
                    .map(|e| format!("VPN {} — press Space to connect", e.state));
                push_latency_block(
                    &mut lines,
                    "Campus DNS RTT",
                    app.latency_history.get("vpn"),
                    vpn_paused.as_deref(),
                    CAMPUS_WARN_RTT_MS,
                    p,
                );
                if let Some(vpn_if) = net.underlay.interfaces.iter().find(|i| i.kind == "vpn") {
                    lines.push(Line::raw(""));
                    lines.push(section_heading("Tunnel Interface", p));
                    push_interface_block(
                        &mut lines,
                        vpn_if,
                        app.iface_rates.get(&vpn_if.name),
                        app.mask_ips,
                        p,
                    );
                }
            }
            vpn_title
        }
        Some(NetworkItemKind::Wg) => {
            if let Some(wg) = &net.wg {
                lines.push(kv("Backend", &wg.backend, p));
                lines.push(kv("State", &format!("{} ({})", wg.state, wg.service_state), p));
                lines.push(kv("Role", wg.role.as_deref().unwrap_or("uninitialized"), p));
                if let Some(addr) = &wg.address {
                    let mtu_str = wg.mtu.map(|m| format!(" · MTU {m}")).unwrap_or_default();
                    lines.push(kv("Peer IP", &format!("{addr}{mtu_str}"), p));
                }
                if let Some(route) = &wg.route {
                    lines.push(kv("Route", route, p));
                }
                if let Some(linger) = &wg.linger {
                    lines.push(kv("Linger", linger, p));
                }
                if matches!(wg.role.as_deref(), Some("initiator") | Some("responder")) {
                    lines.push(kv(
                        "SSH Drop-In",
                        if wg.dropin_stale {
                            "~/.ssh/config.d/10-dotfiles-wg.conf (stale — press r to refresh)"
                        } else if wg.dropin_present {
                            "~/.ssh/config.d/10-dotfiles-wg.conf (active)"
                        } else {
                            "absent (fallback active)"
                        },
                        p,
                    ));
                }
                if let Some(note) = &wg.detail {
                    lines.push(Line::from(Span::styled(
                        format!("{}  {note}", app.glyphs.warn),
                        Style::default().fg(p.warn),
                    )));
                }
                let paused = (!wg.active).then(|| {
                    format!(
                        "{} inactive — press Space to enable",
                        crate::wg::WG_NM_CONN_NAME
                    )
                });
                push_latency_block(
                    &mut lines,
                    "Mesh Hub RTT (100.64.0.1)",
                    app.latency_history.get("wg-hub"),
                    paused.as_deref(),
                    CAMPUS_WARN_RTT_MS,
                    p,
                );
                if let Some(wg_if) = net.underlay.interfaces.iter().find(|i| i.kind == "wg") {
                    lines.push(Line::raw(""));
                    lines.push(section_heading("WireGuard Interface", p));
                    push_interface_block(
                        &mut lines,
                        wg_if,
                        app.iface_rates.get(&wg_if.name),
                        app.mask_ips,
                        p,
                    );
                }
            }
            crate::wg::WG_NM_CONN_NAME.to_ascii_uppercase()
        }
        Some(NetworkItemKind::Tunnel) => {
            if let Some(ts) = &net.tunnel {
                lines.push(kv(
                    "Template",
                    if ts.template_present {
                        "~/.config/systemd/user/ssh-tunnel@.service"
                    } else {
                        "missing (run `dotfiles sync`)"
                    },
                    p,
                ));
                lines.push(kv("Supervision", "Type=forking · 1s → 64s (×2 backoff)", p));
                lines.push(Line::raw(""));
                lines.push(section_heading("Configured Targets", p));
                for e in &ts.entries {
                    lines.push(kv(
                        &e.target,
                        &format!(
                            "{} ({}) · Host tunnel-{} · boot {}",
                            tunnel_state_label(&e.service_state),
                            e.service_state,
                            e.target,
                            if e.enabled { "enabled" } else { "disabled" }
                        ),
                        p,
                    ));
                }
            }
            "REVERSE SSH TUNNEL".to_string()
        }
        Some(NetworkItemKind::Alma) => {
            if let Some(a) = &net.alma {
                lines.push(kv(
                    "Service",
                    &format!(
                        "{} ({} · {} · {} · boot {})",
                        crate::alma::ALMA_UNIT,
                        a.role,
                        a.state,
                        a.service_state,
                        if a.enabled { "enabled" } else { "disabled" }
                    ),
                    p,
                ));
                if let Some(linger) = &a.linger {
                    lines.push(kv("Linger", linger, p));
                }
                lines.push(kv(
                    "Sandbox",
                    if a.sandbox_present {
                        "bwrap pid+allowlist · ALMA_TOOL_APPROVAL=deny"
                    } else {
                        "missing (run `dotfiles sync`)"
                    },
                    p,
                ));
                lines.push(kv(
                    "Binary",
                    if a.binary_present {
                        "~/.local/opt/dotfiles/alma-server/current/bin/alma-server"
                    } else {
                        "missing (run `dotfiles fetch sync`)"
                    },
                    p,
                ));
                lines.push(kv(
                    "Local Health",
                    &format!(
                        "http://127.0.0.1:{}/api/health ({})",
                        a.port,
                        if a.health_ok {
                            "healthy"
                        } else if a.local_listening {
                            "listening"
                        } else {
                            "stopped"
                        }
                    ),
                    p,
                ));
                lines.push(kv(
                    "Herdr Socket",
                    if a.herdr_socket_present {
                        "~/.config/herdr/herdr.sock (bridge ready)"
                    } else {
                        "absent (start herdr to bridge panes)"
                    },
                    p,
                ));
                lines.push(kv(
                    "Relay Endpoint",
                    &a.relay_url
                        .as_deref()
                        .map(|u| mask_sensitive_addr(u, app.mask_ips))
                        .unwrap_or_else(|| {
                            "unconfigured (press e to set custom relay URL)".to_string()
                        }),
                    p,
                ));
                if let Some(note) = &a.detail {
                    lines.push(Line::from(Span::styled(
                        format!("{}  {note}", app.glyphs.warn),
                        Style::default().fg(p.warn),
                    )));
                }

                lines.push(Line::raw(""));
                lines.push(section_heading("Service Providers (Fleet)", p));
                if a.providers.is_empty() {
                    lines.push(kv(
                        machine,
                        &format!("{} · {} · local", a.role, a.state),
                        p,
                    ));
                } else {
                    for prov in &a.providers {
                        let source = if prov.is_local {
                            "local"
                        } else if prov.state == "unknown" {
                            "no active ssh mux"
                        } else {
                            "via ssh mux"
                        };
                        let sock = if prov.herdr_socket_present {
                            " · herdr.sock"
                        } else {
                            ""
                        };
                        lines.push(kv(
                            &format!("{} ({})", prov.machine, prov.role),
                            &format!("{}{sock} · {source}", prov.state),
                            p,
                        ));
                    }
                }

                lines.push(Line::raw(""));
                lines.push(section_heading("Paired & Connected Clients", p));
                if a.clients.is_empty() {
                    let msg = if a.paired == Some(true) {
                        "  paired on relay · no mobile client details yet"
                    } else {
                        "  none paired — run `dotfiles network alma pair`"
                    };
                    lines.push(Line::from(Span::styled(msg, Style::default().fg(p.fg))));
                } else {
                    for (idx, dev) in a.clients.iter().enumerate() {
                        let disp_name = mask_client_device_name(&dev.name, idx, app.mask_ips);
                        let st_lbl = if dev.connected {
                            "connected"
                        } else {
                            "paired (idle)"
                        };
                        let mut meta = vec![st_lbl.to_string(), dev.platform.clone()];
                        if let Some(tr) = &dev.transport {
                            meta.push(format!("via {tr}"));
                        }
                        if let Some(h) = &dev.host {
                            meta.push(format!("on {h}"));
                        }
                        lines.push(kv(&disp_name, &meta.join(" · "), p));
                    }
                }

                let paused_note = if !a.binary_present {
                    Some("alma-server not synced — run `dotfiles fetch sync`".to_string())
                } else if !a.active {
                    Some("Alma Relay stopped — press Space to start".to_string())
                } else if a.relay_url.is_none() {
                    Some("No relay URL set — press e to configure Cloudflare Workers URL".to_string())
                } else {
                    None
                };
                push_latency_block(
                    &mut lines,
                    "Relay TCP RTT (:443)",
                    app.latency_history.get("alma-relay"),
                    paused_note.as_deref(),
                    WAN_WARN_RTT_MS,
                    p,
                );
            }
            "ALMA MOBILE RELAY".to_string()
        }
        Some(NetworkItemKind::Peer(name)) => {
            if let Some(peer) = net.peers.iter().find(|pr| pr.name == *name) {
                lines.push(kv("SSH Alias", &peer.alias, p));
                lines.push(kv(
                    "Endpoint",
                    &format!(
                        "{}:{}",
                        mask_sensitive_addr(&peer.hostname, app.mask_ips),
                        peer.port
                    ),
                    p,
                ));
                lines.push(kv("Active Route", &peer.route_detail, p));
                if let Some(wg_ip) = &peer.wg_address {
                    lines.push(kv("Mesh Address", wg_ip, p));
                }
                if let Some(jump) = &peer.proxy_jump {
                    lines.push(kv("ProxyJump", jump, p));
                }
                if let Some(fb) = &peer.fallback_alias {
                    lines.push(kv("Fallback Alias", fb, p));
                }
                if let Some(prov) = net
                    .alma
                    .as_ref()
                    .and_then(|a| a.providers.iter().find(|pr| pr.machine == peer.name))
                {
                    let live_cnt = prov.clients.iter().filter(|c| c.connected).count();
                    let alma_str = if live_cnt > 0 {
                        format!("{} · {} · {live_cnt} client(s) connected", prov.role, prov.state)
                    } else {
                        format!("{} · {}", prov.role, prov.state)
                    };
                    lines.push(kv("Alma Service", &alma_str, p));
                }

                let paused_note = if peer.is_campus && net.underlay.mode == "off-campus" {
                    Some("campus host unreachable while VPN is off")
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
                    MuxState::Alive { pid: Some(pid) } => format!("active (pid {pid}) — press 'x' to close"),
                    MuxState::Alive { pid: None } => "active — press 'x' to close".to_string(),
                    MuxState::Stale => "stale socket detected — press 'x' to clean".to_string(),
                    MuxState::None => "none".to_string(),
                };
                lines.push(kv("ControlMaster", &mux_str, p));
                if let Some(cp) = &peer.control_path {
                    lines.push(kv("ControlPath", cp, p));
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

fn render_hardware(frame: &mut Frame, app: &mut App, ctx: RenderCtx, area: Rect) {
    let p = ctx.p;
    let (left, right) = split_workspace(frame, ctx, area, 40);
    let (lhdr, lbody) = split_pane_header(left);

    render_pane_header(
        frame,
        ctx,
        lhdr,
        "HARDWARE CONTROLS",
        &format!("{} active", app.hardware_controls.len()),
        true,
    );

    let h = &app.snapshot.host;
    let items: Vec<ListItem> = if app.hardware_controls.is_empty() {
        vec![ListItem::new(Line::from(Span::styled(
            "  No managed hardware controls on this profile.",
            Style::default().fg(p.fg),
        )))]
    } else {
        app.hardware_controls
            .iter()
            .map(|kind| {
                let (icon, col, state_txt, title, sub) = match kind {
                    HardwareControlKind::Keymap => {
                        let km = &h.keymap;
                        if !km.installed {
                            (app.glyphs.warn, p.warn, "missing", "Keymap (keyd)", "press 'a' to sync".to_string())
                        } else if km.active {
                            (app.glyphs.on, p.ok, "on", "Keymap (keyd)", format!("HHKB · {} keyboard(s)", km.keyboards.len()))
                        } else {
                            (app.glyphs.off, p.fg, "off", "Keymap (keyd)", "standard passthrough".to_string())
                        }
                    }
                    HardwareControlKind::Dgpu => {
                        let d = h.dgpu.as_ref().expect("dgpu present");
                        let (ic, c, lbl) = match d.setting.as_str() {
                            "on" => (app.glyphs.on, p.ok, "on"),
                            "off" => (app.glyphs.off, p.info, "off"),
                            _ => (app.glyphs.warn, p.warn, "warn"),
                        };
                        (ic, c, lbl, "dGPU Display", format!("GNOME: {}", d.gnome))
                    }
                    HardwareControlKind::Battery => {
                        let b = h.battery.as_ref().expect("battery present");
                        let (ic, c, lbl) = if !b.available {
                            (app.glyphs.off, p.border, "n/a")
                        } else if b.persistent_mode == "full" {
                            (app.glyphs.warn, p.warn, "full")
                        } else {
                            (app.glyphs.ok, p.ok, "80%")
                        };
                        let live = b.live_mode.as_deref().unwrap_or("unavailable");
                        (ic, c, lbl, "Battery Cap", format!("live {live} · mode {}", b.persistent_mode))
                    }
                    HardwareControlKind::Refresh => {
                        let r = h.refresh.as_ref().expect("refresh present");
                        let (ic, c, lbl) = if r.active {
                            (app.glyphs.on, p.ok, "on")
                        } else {
                            (app.glyphs.off, p.fg, "off")
                        };
                        (ic, c, lbl, "Refresh Rate", format!("60 Hz on battery ({})", r.service_state))
                    }
                    HardwareControlKind::Logid => {
                        let l = h.logid.as_ref().expect("logid present");
                        let (ic, c, lbl) = if l.binary.is_none() {
                            (app.glyphs.warn, p.warn, "missing")
                        } else if l.active {
                            (app.glyphs.on, p.ok, "on")
                        } else {
                            (app.glyphs.off, p.fg, "off")
                        };
                        (ic, c, lbl, "LogiOps (logid)", format!("MX mice ({})", l.service_state))
                    }
                };
                ListItem::new(vec![
                    Line::from(vec![
                        Span::styled(format!(" {icon}  "), Style::default().fg(col)),
                        Span::styled(
                            format!("{title:<18}"),
                            Style::default().fg(p.fg_bright).add_modifier(Modifier::BOLD),
                        ),
                        Span::styled(state_txt, Style::default().fg(col)),
                    ]),
                    Line::from(vec![
                        Span::raw("    "),
                        Span::styled(sub, Style::default().fg(p.fg)),
                    ]),
                ])
            })
            .collect()
    };

    let mut state = ListState::default();
    if !app.hardware_controls.is_empty() {
        state.select(Some(app.hardware_idx));
    }
    let list = List::new(items)
        .style(ctx.base_style())
        .highlight_style(Style::default().fg(p.primary).bg(p.surface))
        .highlight_symbol("▎");
    frame.render_stateful_widget(list, lbody, &mut state);

    let mut lines: Vec<Line<'static>> = Vec::new();
    let title = match app.hardware_controls.get(app.hardware_idx) {
        Some(HardwareControlKind::Keymap) => {
            let km = &h.keymap;
            let boot_str = match km.enabled {
                Some(true) => "enabled (starts at boot)",
                Some(false) => "disabled",
                None => "-",
            };
            lines.push(kv("Service", &format!("keyd.service ({})", km.service_state), p));
            lines.push(kv("Boot", boot_str, p));
            lines.push(kv(
                "Config",
                if km.config_present {
                    "/etc/keyd/default.conf (present)"
                } else {
                    "/etc/keyd/default.conf (missing)"
                },
                p,
            ));
            lines.push(kv(
                "Polkit Rule",
                if km.polkit_rule_present {
                    "passwordless toggle ready"
                } else {
                    "missing (press 'a' to sync)"
                },
                p,
            ));
            lines.push(Line::raw(""));
            lines.push(section_heading("HHKB Mapping ([main] + [hhkb_fn])", p));
            lines.push(kv("Base Layer", "CapsLock → Left Ctrl · Right Ctrl → Fn (hold)", p));
            lines.push(kv("Diamond Arrows", "[ = Up · ; = Left · ' = Right · / = Down", p));
            lines.push(kv("Navigation", "k = Home · , = End · l = PgUp · . = PgDn", p));
            lines.push(kv("Audio", "a = Vol- · s = Vol+ · d = Mute", p));
            lines.push(kv("Edit / Lock", "Bksp = Del · Tab = CapsLock · \\ = Ins · i = PrtSc", p));
            lines.push(kv("Function Row", "1..0, -, =  →  F1..F12", p));
            lines.push(Line::raw(""));
            lines.push(section_heading("Connected Keyboards", p));
            lines.push(kv(
                "Excluded [ids]",
                &if km.excluded_ids.is_empty() {
                    "(none)".to_string()
                } else {
                    km.excluded_ids.join(" · ")
                },
                p,
            ));
            for kb in &km.keyboards {
                let tag = if kb.internal { " (internal)" } else { "" };
                let hint = if !kb.internal && !kb.excluded {
                    format!("  (exclude: -{})", kb.id)
                } else {
                    String::new()
                };
                let color = match kb.state.as_str() {
                    "remapped" => p.ok,
                    "excluded" => p.info,
                    _ => p.fg,
                };
                lines.push(Line::from(vec![
                    Span::styled(format!("{} ", app.glyphs.on), Style::default().fg(color)),
                    Span::styled(
                        format!("{} ", kb.id),
                        Style::default().fg(p.accent).add_modifier(Modifier::BOLD),
                    ),
                    Span::styled(format!("{}{}", kb.name, tag), Style::default().fg(p.fg_bright)),
                    Span::styled(format!("  {}", kb.state), Style::default().fg(color)),
                    Span::styled(hint, Style::default().fg(p.fg)),
                ]));
            }
            "KEYMAP · KEYD"
        }
        Some(HardwareControlKind::Dgpu) => {
            if let Some(dgpu) = &h.dgpu {
                lines.push(kv("Device", dgpu.pci.as_deref().unwrap_or("-"), p));
                lines.push(kv("Setting", &dgpu.setting, p));
                lines.push(kv("GNOME", &dgpu.gnome, p));
                lines.push(kv("Power", &dgpu.power, p));
                lines.push(kv("Open By", &dgpu.open_by, p));
                lines.push(kv("Backend", "/usr/local/libexec/dgpu-display", p));
                if !dgpu.advice.is_empty() {
                    lines.push(Line::raw(""));
                    lines.push(section_heading("Advice", p));
                    for line in &dgpu.advice {
                        lines.push(Line::from(Span::styled(
                            format!("{}  {line}", app.glyphs.warn),
                            Style::default().fg(p.warn),
                        )));
                    }
                }
            }
            "NVIDIA DGPU"
        }
        Some(HardwareControlKind::Battery) => {
            if let Some(bat) = &h.battery {
                lines.push(kv(
                    "Persistent Mode",
                    if bat.persistent_mode == "full" {
                        "full (~100% Standard; marker present)"
                    } else {
                        "limit (~80% Long_Life; enforced at boot/resume)"
                    },
                    p,
                ));
                lines.push(kv("Live Sysfs", bat.live_mode.as_deref().unwrap_or("unavailable"), p));
                lines.push(kv("Modes", &bat.available_modes.join(" · "), p));
                lines.push(kv(
                    "Boot Unit",
                    match bat.service_enabled {
                        Some(true) => "battery-charge-limit.service (enabled)",
                        Some(false) => "battery-charge-limit.service (disabled)",
                        None => "unknown",
                    },
                    p,
                ));
                lines.push(kv("Marker", "/var/lib/dotfiles/battery-full", p));
            }
            "BATTERY CAP"
        }
        Some(HardwareControlKind::Refresh) => {
            if let Some(rf) = &h.refresh {
                lines.push(kv("User Unit", &format!("refresh-rate-on-power.service ({})", rf.service_state), p));
                lines.push(kv("Unit File", if rf.unit_present { "deployed" } else { "missing" }, p));
                lines.push(kv("Helper", "~/.local/libexec/dotfiles/refresh-rate-on-power", p));
                lines.push(kv("Behavior", "60 Hz on battery, full refresh rate on AC", p));
            }
            "REFRESH RATE"
        }
        Some(HardwareControlKind::Logid) => {
            if let Some(lg) = &h.logid {
                lines.push(kv("Service", &format!("logid.service ({})", lg.service_state), p));
                lines.push(kv("Binary", lg.binary.as_deref().unwrap_or("not installed"), p));
                lines.push(kv(
                    "Config",
                    if lg.config_present { "/etc/logid.cfg (present)" } else { "/etc/logid.cfg (missing)" },
                    p,
                ));
                lines.push(kv("Source", "system/desktop/etc/logid.cfg", p));
            }
            "LOGIOPS · LOGID"
        }
        None => {
            lines.push(kv("OS", &h.system.os_pretty, p));
            lines.push(kv("Kernel", &h.system.kernel, p));
            lines.push(kv("Uptime", &h.system.uptime, p));
            lines.push(Line::raw(""));
            lines.push(Line::from(Span::styled(
                "No managed personal hardware switches on this profile.",
                Style::default().fg(p.fg),
            )));
            "HARDWARE ENVIRONMENT"
        }
    };

    render_inspector_panel(frame, app, ctx, right, title, lines);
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
                    Some(NetworkItemKind::Vpn) => {
                        dynamic_pairs.push(("Space", "toggle"));
                        dynamic_pairs.push(("e", "edit"));
                    }
                    Some(NetworkItemKind::Wg | NetworkItemKind::Tunnel) => {
                        dynamic_pairs.push(("Space", "toggle"));
                        dynamic_pairs.push(("R", "restart"));
                    }
                    Some(NetworkItemKind::Alma) => {
                        dynamic_pairs.push(("Space", "toggle"));
                        dynamic_pairs.push(("R", "restart"));
                        dynamic_pairs.push(("e", "relay url"));
                    }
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
            Tab::Hardware => &[
                ("Space", "toggle"),
                ("R", "reload"),
                ("e", "edit"),
                ("a", "sync"),
                ("r", "refresh"),
                ("?", "help"),
                ("q", "quit"),
            ],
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
                dynamic_pairs.extend_from_slice(&[
                    ("r", "refresh"),
                    ("?", "help"),
                    ("q", "quit"),
                ]);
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
                dynamic_pairs.extend_from_slice(&[
                    ("r", "refresh"),
                    ("?", "help"),
                    ("q", "quit"),
                ]);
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

fn render_help_modal(frame: &mut Frame, ctx: RenderCtx, area: Rect) {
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
    let lines = vec![
        Line::raw(""),
        kv("1-6 / Tab / h,l", "Switch tabs (Network, Hardware, Machines, Safety, Tools, Themes)", p),
        kv("j / k / ↑ / ↓", "Move selection (live-previews themes on Tab 6)", p),
        kv("J / K / PgUp,Dn", "Scroll right inspector / skill doc panel", p),
        kv("m", "Global privacy mask (hide IPs & encrypted machine skill docs)", p),
        kv("r", "Async refresh doctor, hardware, network & skill docs", p),
        kv("Space / R / v / e", "Network: toggle/probe / restart / topology view / edit", p),
        kv("s / p / R / x", "Network (Herdr): sync / probe / reconnect / remove (or reset SSH mux)", p),
        kv("Space / R / e / a", "Hardware: toggle / reload / edit config / dotfiles sync", p),
        kv("[ / ] / e", "Machines: switch skill doc sub-pages / edit active doc in $EDITOR", p),
        kv("x / s / u / d / c", "Safety: jail dry-run / sync / update / chezmoi diff / mise check", p),
        kv("/ / x / S", "Tools: filter / agent jail dry-run / agent skills", p),
        kv("U / u / f", "Tools: upgrade selected (or -i) / probe all layers / fetch sync", p),
        kv("Enter / p", "Themes: apply selected theme / dry-run diff", p),
        kv("? / Esc / q", "Close help / Clear filter / Quit", p),
    ];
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
