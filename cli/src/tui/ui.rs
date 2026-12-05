use crate::tui::app::{AGENT_NAMES, App, HostControlKind, Tab};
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
            Tab::Overview => render_overview(frame, app, ctx, chunks[1]),
            Tab::Themes => render_themes(frame, app, ctx, chunks[1]),
            Tab::Agents => render_agents(frame, app, ctx, chunks[1]),
            Tab::Toolchain => render_toolchain(frame, app, ctx, chunks[1]),
            Tab::Machines => render_machines(frame, app, ctx, chunks[1]),
            Tab::Host => render_host(frame, app, ctx, chunks[1]),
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
        "off" => g.off,
        _ => g.info,
    }
}

fn render_overview(frame: &mut Frame, app: &mut App, ctx: RenderCtx, area: Rect) {
    let p = ctx.p;
    let (left, right) = split_workspace(frame, ctx, area, 40);
    let (lhdr, lbody) = split_pane_header(left);

    let checks = &app.snapshot.report.checks;
    let sections = [
        (
            "chezmoi",
            checks.chezmoi.status.as_str(),
            if checks.chezmoi.drifted_count == 0 {
                "clean home".to_string()
            } else {
                format!("{} drifted/pending", checks.chezmoi.drifted_count)
            },
        ),
        (
            "secrets",
            checks.secrets.status.as_str(),
            format!(
                "age {} · policy {}",
                checks
                    .secrets
                    .age_identity_mode
                    .as_deref()
                    .map(clean_mode)
                    .unwrap_or("absent"),
                if checks.secrets.policy_json_valid { "valid" } else { "err" }
            ),
        ),
        (
            "toolchain",
            checks.toolchain.status.as_str(),
            if checks.toolchain.missing_mise_shims.is_empty() {
                format!("{} mise tools", checks.toolchain.selected_mise_tools.len())
            } else {
                format!(
                    "{} mise · {} missing",
                    checks.toolchain.selected_mise_tools.len(),
                    checks.toolchain.missing_mise_shims.len()
                )
            },
        ),
        (
            "shell & git",
            checks.shell_git.status.as_str(),
            match &checks.shell_git.sbc_route {
                Some(r) => format!(
                    "diff {} · sbc {}",
                    checks.shell_git.git_diff_algorithm.as_deref().unwrap_or("?"),
                    clean_sbc_route(r)
                ),
                None => format!(
                    "diff {} · zoxide {}",
                    checks.shell_git.git_diff_algorithm.as_deref().unwrap_or("?"),
                    if checks.shell_git.zoxide.is_some() { "on" } else { "off" }
                ),
            },
        ),
        (
            "agents & jail",
            checks.agents.status.as_str(),
            format!(
                "jail {}",
                if checks.agents.agent_jail_backends.is_empty() {
                    "none".to_string()
                } else {
                    checks.agents.agent_jail_backends.join(", ")
                }
            ),
        ),
        (
            "system",
            checks.system.status.as_str(),
            if checks.system.skipped {
                format!(
                    "{} (skipped)",
                    checks.system.skip_reason.as_deref().unwrap_or("unmanaged")
                )
            } else if checks.system.drifted_files.is_empty()
                && checks.system.missing_packages.is_empty()
            {
                format!(
                    "{} files · {} pkgs",
                    checks.system.managed_files,
                    checks.system.selected_system_packages.len()
                )
            } else {
                format!(
                    "{} files ({} drift) · {} pkgs ({} miss)",
                    checks.system.managed_files,
                    checks.system.drifted_files.len(),
                    checks.system.selected_system_packages.len(),
                    checks.system.missing_packages.len()
                )
            },
        ),
    ];

    let ok_count = sections.iter().filter(|(_, s, _)| *s == "ok").count();
    render_pane_header(
        frame,
        ctx,
        lhdr,
        "HEALTH",
        &format!("{ok_count}/{} ok", sections.len()),
        true,
    );

    let items: Vec<ListItem> = sections
        .iter()
        .map(|(name, status, summary)| {
            let icon = glyph_for_status(status, app);
            let col = ctx.status_color(status);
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
                    Span::styled(summary.clone(), Style::default().fg(p.fg)),
                ]),
            ])
        })
        .collect();

    let mut list_state = ListState::default();
    list_state.select(Some(app.overview_idx));
    let list = List::new(items)
        .style(ctx.base_style())
        .highlight_style(Style::default().fg(p.primary).bg(p.surface))
        .highlight_symbol("▎");
    frame.render_stateful_widget(list, lbody, &mut list_state);

    let mut lines: Vec<Line<'static>> = Vec::new();
    let title = match app.overview_idx {
        0 => {
            let cz = &checks.chezmoi;
            lines.push(kv("Machine", cz.machine.as_deref().unwrap_or("-"), p));
            lines.push(kv("Role", cz.description.as_deref().unwrap_or("-"), p));
            lines.push(kv("Theme", cz.theme.as_deref().unwrap_or("-"), p));
            lines.push(kv("Source", cz.source_path.as_deref().unwrap_or("-"), p));
            lines.push(kv("Sudo", if cz.sudo { "yes" } else { "no" }, p));
            lines.push(Line::raw(""));
            lines.push(section_heading("Bundles", p));
            lines.push(Line::from(Span::styled(
                if cz.bundles.is_empty() {
                    "(none)".to_string()
                } else {
                    cz.bundles.join(" · ")
                },
                Style::default().fg(p.vcs),
            )));
            lines.push(Line::raw(""));
            lines.push(section_heading("Drift", p));
            if cz.drifted.is_empty() {
                lines.push(Line::from(Span::styled(
                    format!("{}  All managed targets match source state.", app.glyphs.ok),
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
            "CHEZMOI"
        }
        1 => {
            let sec = &checks.secrets;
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
            "SECRETS"
        }
        2 => {
            let tc = &checks.toolchain;
            lines.push(kv("pixi", tc.pixi.as_deref().unwrap_or("missing"), p));
            lines.push(kv("mise", tc.mise.as_deref().unwrap_or("missing"), p));
            lines.push(Line::raw(""));
            lines.push(section_heading(
                &format!("Selected mise Tools ({})", tc.selected_mise_tools.len()),
                p,
            ));
            lines.push(Line::from(Span::styled(
                tc.selected_mise_tools.join(" · "),
                Style::default().fg(p.accent),
            )));
            if !tc.issues.is_empty() {
                lines.push(Line::raw(""));
                lines.push(section_heading("Issues", p));
                for issue in &tc.issues {
                    lines.push(Line::from(Span::styled(
                        format!("{}  {issue}", app.glyphs.warn),
                        Style::default().fg(p.warn),
                    )));
                }
            }
            "TOOLCHAIN"
        }
        3 => {
            let sg = &checks.shell_git;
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
            let sbc_display = sg
                .sbc_route
                .as_deref()
                .map(clean_sbc_route);
            lines.push(kv("sbc route", sbc_display.as_deref().unwrap_or("-"), p));
            "SHELL & GIT"
        }
        4 => {
            let ag = &checks.agents;
            lines.push(kv(
                "dev bundle",
                if ag.agent_tools_selected { "enabled" } else { "disabled" },
                p,
            ));
            lines.push(kv("key-guard.py", if ag.key_guard { "ok" } else { "missing" }, p));
            lines.push(kv("agent-notify.py", if ag.agent_notify { "ok" } else { "missing" }, p));
            lines.push(kv(
                "jail backends",
                &if ag.agent_jail_backends.is_empty() {
                    "none".to_string()
                } else {
                    ag.agent_jail_backends.join(", ")
                },
                p,
            ));
            lines.push(Line::raw(""));
            lines.push(section_heading("Coding Agents", p));
            for name in AGENT_NAMES {
                if let Some(info) = ag.agents.get(name) {
                    let installed = info.binary.is_some();
                    let dot = if installed { app.glyphs.on } else { app.glyphs.off };
                    let color = if installed { p.ok } else { p.fg };
                    lines.push(Line::from(vec![
                        Span::styled(format!("{dot} "), Style::default().fg(color)),
                        Span::styled(
                            format!("{name:<8} "),
                            Style::default().fg(p.fg_bright).add_modifier(Modifier::BOLD),
                        ),
                        Span::styled(
                            if installed { "installed" } else { "not installed" }.to_string(),
                            Style::default().fg(color),
                        ),
                    ]));
                }
            }
            "AGENTS & JAIL"
        }
        _ => {
            let sys = &checks.system;
            if sys.skipped {
                lines.push(kv(
                    "Mode",
                    &format!("{} (skipped)", sys.skip_reason.as_deref().unwrap_or("unmanaged")),
                    p,
                ));
            } else {
                lines.push(kv("Managed Files", &sys.managed_files.to_string(), p));
                lines.push(kv("Drifted Files", &sys.drifted_files.len().to_string(), p));
                lines.push(kv(
                    "System Pkgs",
                    &if sys.selected_system_packages.is_empty() {
                        "(none)".to_string()
                    } else {
                        sys.selected_system_packages.join(" · ")
                    },
                    p,
                ));
                lines.push(kv("Missing Pkgs", &sys.missing_packages.len().to_string(), p));
                lines.push(kv(
                    "Manifest",
                    if sys.manifest_needs_update { "needs update" } else { "synced" },
                    p,
                ));
                if sys.needs_initramfs {
                    lines.push(kv("Initramfs", "rebuild queued", p));
                }
                lines.push(Line::raw(""));
                lines.push(section_heading("Findings", p));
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
            "SYSTEM (/)"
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

fn render_agents(frame: &mut Frame, app: &mut App, ctx: RenderCtx, area: Rect) {
    let p = ctx.p;
    let (left, right) = split_workspace(frame, ctx, area, 40);
    let (lhdr, lbody) = split_pane_header(left);

    let ag = &app.snapshot.report.checks.agents;
    let installed_count = AGENT_NAMES
        .iter()
        .filter(|name| ag.agents.get(**name).and_then(|e| e.binary.as_ref()).is_some())
        .count();
    render_pane_header(
        frame,
        ctx,
        lhdr,
        "AGENTS",
        &format!("{installed_count}/{} installed", AGENT_NAMES.len()),
        true,
    );

    let items: Vec<ListItem> = AGENT_NAMES
        .iter()
        .map(|name| {
            let entry = ag.agents.get(*name);
            let installed = entry.and_then(|e| e.binary.as_ref()).is_some();
            let guard_ok = if *name == "pi" {
                entry.and_then(|e| e.guard_extension).unwrap_or(false)
            } else {
                entry.and_then(|e| e.key_guard_configured).unwrap_or(false)
            };
            let dot = if installed { app.glyphs.on } else { app.glyphs.off };
            let dot_col = if installed { p.ok } else { p.border };
            ListItem::new(vec![
                Line::from(vec![
                    Span::styled(format!(" {dot}  "), Style::default().fg(dot_col)),
                    Span::styled(
                        format!("{name:<8}"),
                        Style::default().fg(p.fg_bright).add_modifier(Modifier::BOLD),
                    ),
                    Span::styled(
                        if guard_ok {
                            format!("guard {}", app.glyphs.ok)
                        } else {
                            format!("guard {}", app.glyphs.err)
                        },
                        Style::default().fg(if guard_ok { p.vcs } else { p.warn }),
                    ),
                ]),
                Line::from(vec![
                    Span::raw("    "),
                    Span::styled(
                        entry
                            .and_then(|e| e.binary.as_deref())
                            .unwrap_or("not installed on this host")
                            .to_string(),
                        Style::default().fg(p.fg),
                    ),
                ]),
            ])
        })
        .collect();

    let mut state = ListState::default();
    state.select(Some(app.agent_idx));
    let list = List::new(items)
        .style(ctx.base_style())
        .highlight_style(Style::default().fg(p.primary).bg(p.surface))
        .highlight_symbol("▎");
    frame.render_stateful_widget(list, lbody, &mut state);

    let selected_agent = AGENT_NAMES[app.agent_idx];
    let mut lines: Vec<Line<'static>> = Vec::new();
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
        if selected_agent == "codex" {
            lines.push(kv(
                "Wrapper",
                "none (native key-guard sandbox + app-server)",
                p,
            ));
            lines.push(kv(
                "Sandbox Profile",
                if entry.sandbox_profile == Some(true) {
                    "key-guard"
                } else {
                    "missing"
                },
                p,
            ));
            lines.push(kv(
                "Explicit Jail",
                "dotfiles jail -- codex (-s danger-full-access --no-daemon)",
                p,
            ));
        } else {
            lines.push(kv(
                "Wrapper",
                "agent-jail --wrap (escape: unjail <agent>)",
                p,
            ));
            if selected_agent == "agy" {
                lines.push(kv(
                    "Default Flags",
                    "--dangerously-skip-permissions + key-guard PreToolUse",
                    p,
                ));
            }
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
            &format!("{} entries + ~/.ssh private keys", policy.secrets.masked_files.len()),
            p,
        ));
    }

    render_inspector_panel(
        frame,
        app,
        ctx,
        right,
        &format!("AGENT · {}", selected_agent.to_ascii_uppercase()),
        lines,
    );
}

fn render_toolchain(frame: &mut Frame, app: &mut App, ctx: RenderCtx, area: Rect) {
    let p = ctx.p;
    let (left, right) = split_workspace(frame, ctx, area, 48);
    let hdr_h = left.height.min(2);
    let filter_h = left.height.saturating_sub(hdr_h).min(2);
    let left_chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(hdr_h),    // header
            Constraint::Length(filter_h), // live filter input
            Constraint::Min(0),           // filtered tool list
        ])
        .split(left);

    let indices = app.filtered_toolchain_indices();
    let count_label = if app.toolchain_filter.is_empty() {
        format!("{} items", app.toolchain_rows.len())
    } else {
        format!("{}/{} matching", indices.len(), app.toolchain_rows.len())
    };
    render_pane_header(frame, ctx, left_chunks[0], "TOOLCHAIN", &count_label, true);

    // Inline filter bar (horizontally scrolled so cursor & newest chars stay visible)
    if left_chunks[1].width > 0 && left_chunks[1].height > 0 {
        let icon_prefix = format!(" {} ", app.glyphs.search);
        let prefix_w = display_width(&icon_prefix);
        let max_q = (left_chunks[1].width as usize).saturating_sub(prefix_w + 1);
        let filter_line = if app.filter_active {
            let visible_q = tail_fitting_width(&app.toolchain_filter, max_q);
            Line::from(vec![
                Span::styled(
                    icon_prefix,
                    Style::default().fg(p.primary).add_modifier(Modifier::BOLD),
                ),
                Span::styled(visible_q, Style::default().fg(p.fg_bright)),
                Span::styled("▏", Style::default().fg(p.primary)),
            ])
        } else if !app.toolchain_filter.is_empty() {
            let hint = "  (Esc clear)";
            let q_budget = (left_chunks[1].width as usize)
                .saturating_sub(prefix_w + display_width(hint));
            let visible_q = tail_fitting_width(&app.toolchain_filter, q_budget.max(4));
            Line::from(vec![
                Span::styled(icon_prefix, Style::default().fg(p.vcs)),
                Span::styled(visible_q, Style::default().fg(p.fg_bright)),
                Span::styled(hint, Style::default().fg(p.fg)),
            ])
        } else {
            Line::from(vec![
                Span::styled(icon_prefix, Style::default().fg(p.border)),
                Span::styled("Press / to filter tools...", Style::default().fg(p.fg)),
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

    let items: Vec<ListItem> = if indices.is_empty() {
        vec![ListItem::new(Line::from(Span::styled(
            "  No matching tools.",
            Style::default().fg(p.fg),
        )))]
    } else {
        indices
            .iter()
            .filter_map(|&idx| app.toolchain_rows.get(idx))
            .map(|row| {
                let cat_color = match row.category {
                    "mise" => p.primary,
                    "fetch" => p.vcs,
                    _ => p.accent,
                };
                let icon = if row.ok { app.glyphs.ok } else { app.glyphs.warn };
                let icon_col = if row.ok { p.ok } else { p.warn };
                ListItem::new(Line::from(vec![
                    Span::styled(format!(" {icon} "), Style::default().fg(icon_col)),
                    Span::styled(
                        format!("{:<6}", row.category),
                        Style::default().fg(cat_color),
                    ),
                    Span::styled(
                        format!("{:<20}", row.id),
                        Style::default().fg(p.fg_bright).add_modifier(Modifier::BOLD),
                    ),
                    Span::styled(
                        row.status.clone(),
                        Style::default().fg(if row.ok { p.fg } else { p.warn }),
                    ),
                ]))
            })
            .collect()
    };

    let mut state = ListState::default();
    if !indices.is_empty() {
        state.select(Some(app.toolchain_idx));
    }
    let list = List::new(items)
        .style(ctx.base_style())
        .highlight_style(Style::default().fg(p.primary).bg(p.surface))
        .highlight_symbol("▎");
    frame.render_stateful_widget(list, left_chunks[2], &mut state);

    let mut lines: Vec<Line<'static>> = Vec::new();
    let tc = &app.snapshot.report.checks.toolchain;
    if let Some(row) = app.selected_toolchain_row() {
        lines.push(kv("Package", &row.id, p));
        lines.push(kv("Layer", row.category, p));
        lines.push(kv("Source", &row.detail, p));
        lines.push(kv("Status", &row.status, p));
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
    } else {
        lines.push(Line::from(Span::styled(
            "No item selected.",
            Style::default().fg(p.fg),
        )));
    }
    lines.push(Line::raw(""));
    lines.push(section_heading("Managers", p));
    lines.push(kv("pixi", tc.pixi.as_deref().unwrap_or("missing"), p));
    lines.push(kv("mise", tc.mise.as_deref().unwrap_or("missing"), p));

    render_inspector_panel(frame, app, ctx, right, "PACKAGE DETAIL", lines);
}

fn render_machines(frame: &mut Frame, app: &mut App, ctx: RenderCtx, area: Rect) {
    let p = ctx.p;
    let (left, right) = split_workspace(frame, ctx, area, 36);
    let (lhdr, lbody) = split_pane_header(left);

    render_pane_header(
        frame,
        ctx,
        lhdr,
        "MACHINES",
        &format!("{} profiles", app.machine_names.len()),
        true,
    );

    let current = app
        .snapshot
        .report
        .checks
        .chezmoi
        .machine
        .as_deref()
        .unwrap_or("");

    let items: Vec<ListItem> = app
        .machine_names
        .iter()
        .map(|name| {
            let is_cur = name == current;
            let spec = app.snapshot.data.as_ref().and_then(|d| d.machines.get(name));
            let count = spec.map(|m| m.bundles.len()).unwrap_or(0);
            let is_virtual = spec.map(|m| m.is_virtual).unwrap_or(false);
            let mut spans = vec![
                Span::styled(
                    if is_cur { format!(" {} ", app.glyphs.star) } else { "   ".to_string() },
                    Style::default().fg(p.warn).add_modifier(Modifier::BOLD),
                ),
                Span::styled(
                    format!("{name:<13}"),
                    Style::default()
                        .fg(if is_virtual { p.fg } else { p.fg_bright })
                        .add_modifier(if is_virtual { Modifier::empty() } else { Modifier::BOLD }),
                ),
            ];
            if is_virtual {
                spans.push(Span::styled("virtual · ", Style::default().fg(p.info)));
            }
            spans.push(Span::styled(
                format!("{count} bundles"),
                Style::default().fg(p.fg),
            ));
            ListItem::new(Line::from(spans))
        })
        .collect();

    let mut state = ListState::default();
    if !app.machine_names.is_empty() {
        state.select(Some(app.machine_idx));
    }
    let list = List::new(items)
        .style(ctx.base_style())
        .highlight_style(Style::default().fg(p.primary).bg(p.surface))
        .highlight_symbol("▎");
    frame.render_stateful_widget(list, lbody, &mut state);

    let mut lines: Vec<Line<'static>> = Vec::new();
    let title = if let Some(name) = app.machine_names.get(app.machine_idx)
        && let Some(spec) = app.snapshot.data.as_ref().and_then(|d| d.machines.get(name))
    {
        lines.push(kv("Machine", name, p));
        lines.push(kv(
            "Kind",
            if spec.is_virtual {
                "virtual / CI profile"
            } else {
                "physical / managed host"
            },
            p,
        ));
        lines.push(kv("Role", &spec.description, p));
        lines.push(kv("Sudo", if spec.sudo { "yes" } else { "no (rootless)" }, p));
        if !spec.tunnels.is_empty() {
            lines.push(kv("Tunnels", &spec.tunnels.join(" · "), p));
        }
        if !spec.docs.is_empty() {
            lines.push(kv("Encrypted Doc", &spec.docs, p));
        }
        lines.push(Line::raw(""));
        lines.push(section_heading("Selected Bundles", p));
        lines.push(Line::from(Span::styled(
            if spec.bundles.is_empty() {
                "(none)".to_string()
            } else {
                spec.bundles.join(" · ")
            },
            Style::default().fg(p.vcs),
        )));
        if !spec.pixi.cache_dir.is_empty() || !spec.pixi.detached_environments.is_empty() {
            lines.push(Line::raw(""));
            lines.push(section_heading("Pixi Relocations (RW in agent-jail)", p));
            if !spec.pixi.cache_dir.is_empty() {
                lines.push(kv("cacheDir", &spec.pixi.cache_dir, p));
            }
            if !spec.pixi.detached_environments.is_empty() {
                lines.push(kv("detachedEnvs", &spec.pixi.detached_environments, p));
            }
            if !spec.pixi.repodata_dir.is_empty() {
                lines.push(kv("repodataDir", &spec.pixi.repodata_dir, p));
            }
        }
        format!("PROFILE · {}", name.to_ascii_uppercase())
    } else {
        "MACHINE PROFILE".to_string()
    };

    render_inspector_panel(frame, app, ctx, right, &title, lines);
}

fn render_host(frame: &mut Frame, app: &mut App, ctx: RenderCtx, area: Rect) {
    let p = ctx.p;
    let (left, right) = split_workspace(frame, ctx, area, 40);
    let (lhdr, lbody) = split_pane_header(left);

    render_pane_header(
        frame,
        ctx,
        lhdr,
        "HOST CONTROLS",
        &format!("{} active", app.host_controls.len()),
        true,
    );

    let h = &app.snapshot.host;
    let items: Vec<ListItem> = if app.host_controls.is_empty() {
        vec![ListItem::new(Line::from(Span::styled(
            "  No managed hardware controls on this profile.",
            Style::default().fg(p.fg),
        )))]
    } else {
        app.host_controls
            .iter()
            .map(|kind| {
                let (icon, col, state_txt, title, sub) = match kind {
                    HostControlKind::Keymap => {
                        let km = &h.keymap;
                        if !km.installed {
                            (app.glyphs.warn, p.warn, "missing", "Keymap (keyd)", "press 'a' to sync".to_string())
                        } else if km.active {
                            (app.glyphs.on, p.ok, "on", "Keymap (keyd)", format!("HHKB · {} keyboard(s)", km.keyboards.len()))
                        } else {
                            (app.glyphs.off, p.fg, "off", "Keymap (keyd)", "standard passthrough".to_string())
                        }
                    }
                    HostControlKind::Dgpu => {
                        let d = h.dgpu.as_ref().expect("dgpu present");
                        let (ic, c, lbl) = match d.setting.as_str() {
                            "on" => (app.glyphs.on, p.ok, "on"),
                            "off" => (app.glyphs.off, p.info, "off"),
                            _ => (app.glyphs.warn, p.warn, "warn"),
                        };
                        (ic, c, lbl, "dGPU Display", format!("GNOME: {}", d.gnome))
                    }
                    HostControlKind::Battery => {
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
                    HostControlKind::Refresh => {
                        let r = h.refresh.as_ref().expect("refresh present");
                        let (ic, c, lbl) = if r.active {
                            (app.glyphs.on, p.ok, "on")
                        } else {
                            (app.glyphs.off, p.fg, "off")
                        };
                        (ic, c, lbl, "Refresh Rate", format!("60 Hz on battery ({})", r.service_state))
                    }
                    HostControlKind::Tunnel => {
                        let t = h.tunnel.as_ref().expect("tunnel present");
                        let all_active = !t.entries.is_empty() && t.entries.iter().all(|e| e.active);
                        let any_running = t
                            .entries
                            .iter()
                            .any(|e| crate::host::tunnel_is_running_or_retrying(&e.service_state));
                        let all_unknown = !t.entries.is_empty()
                            && t.entries
                                .iter()
                                .all(|e| crate::host::tunnel_state_label(&e.service_state) == "unknown");
                        let (ic, c, lbl) = if !t.template_present {
                            (app.glyphs.warn, p.warn, "missing")
                        } else if all_active {
                            (app.glyphs.on, p.ok, "on")
                        } else if any_running {
                            (app.glyphs.warn, p.warn, "partial")
                        } else if all_unknown {
                            (app.glyphs.off, p.border, "unknown")
                        } else {
                            (app.glyphs.off, p.fg, "off")
                        };
                        let summary = if t.entries.is_empty() {
                            "no targets".to_string()
                        } else {
                            t.entries
                                .iter()
                                .map(|e| format!("{} ({})", e.target, e.service_state))
                                .collect::<Vec<_>>()
                                .join(" · ")
                        };
                        (ic, c, lbl, "Reverse Tunnel", summary)
                    }
                    HostControlKind::Vpn => {
                        let v = h.vpn.as_ref().expect("vpn present");
                        let all_on = !v.entries.is_empty() && v.entries.iter().all(|e| e.state == "on");
                        let any_standby = v.entries.iter().any(|e| e.state == "standby");
                        let any_warn = v.entries.iter().any(|e| {
                            matches!(e.state.as_str(), "connecting" | "needs-auth" | "stalled")
                        });
                        let (ic, c, lbl) = if !v.openconnect_plugin || any_warn {
                            (app.glyphs.warn, p.warn, "warn")
                        } else if all_on {
                            (app.glyphs.on, p.ok, "on")
                        } else if any_standby {
                            (app.glyphs.ok, p.info, "standby")
                        } else {
                            (app.glyphs.off, p.fg, "off")
                        };
                        let summary = if v.entries.is_empty() {
                            "no profiles".to_string()
                        } else {
                            v.entries
                                .iter()
                                .map(|e| match (&e.address, e.rtt_ms) {
                                    (Some(addr), Some(ms)) => format!("{} ({addr} · {ms}ms)", e.id),
                                    _ => format!("{} ({})", e.id, e.state),
                                })
                                .collect::<Vec<_>>()
                                .join(" · ")
                        };
                        (ic, c, lbl, "Campus VPN", summary)
                    }
                    HostControlKind::Wg => {
                        let w = h.wg.as_ref().expect("wg present");
                        let (ic, c, lbl) = match w.state.as_str() {
                            "on" => (app.glyphs.on, p.ok, "on"),
                            "standby" => (app.glyphs.ok, p.info, "standby"),
                            "uninitialized" => (app.glyphs.off, p.border, "uninit"),
                            "warn" => (app.glyphs.warn, p.warn, "warn"),
                            _ => (app.glyphs.off, p.fg, "off"),
                        };
                        let mut parts = Vec::new();
                        if let Some(role) = &w.role {
                            parts.push(role.clone());
                        }
                        if let Some(mode) = &w.mode {
                            parts.push(mode.clone());
                        }
                        if let Some(route) = &w.route {
                            parts.push(route.clone());
                        }
                        let summary = if parts.is_empty() {
                            w.service_state.clone()
                        } else {
                            parts.join(" · ")
                        };
                        (ic, c, lbl, "WireGuard Mesh", summary)
                    }
                    HostControlKind::Logid => {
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
    if !app.host_controls.is_empty() {
        state.select(Some(app.host_idx));
    }
    let list = List::new(items)
        .style(ctx.base_style())
        .highlight_style(Style::default().fg(p.primary).bg(p.surface))
        .highlight_symbol("▎");
    frame.render_stateful_widget(list, lbody, &mut state);

    let mut lines: Vec<Line<'static>> = Vec::new();
    let title = match app.host_controls.get(app.host_idx) {
        Some(HostControlKind::Keymap) => {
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
        Some(HostControlKind::Dgpu) => {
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
        Some(HostControlKind::Battery) => {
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
        Some(HostControlKind::Refresh) => {
            if let Some(rf) = &h.refresh {
                lines.push(kv("User Unit", &format!("refresh-rate-on-power.service ({})", rf.service_state), p));
                lines.push(kv("Unit File", if rf.unit_present { "deployed" } else { "missing" }, p));
                lines.push(kv("Helper", "~/.local/libexec/dotfiles/refresh-rate-on-power", p));
                lines.push(kv("Behavior", "60 Hz on battery, full refresh rate on AC", p));
            }
            "REFRESH RATE"
        }
        Some(HostControlKind::Tunnel) => {
            if let Some(ts) = &h.tunnel {
                lines.push(kv(
                    "Template",
                    if ts.template_present {
                        "~/.config/systemd/user/ssh-tunnel@.service"
                    } else {
                        "missing (press 'a' to sync)"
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
                            crate::host::tunnel_state_label(&e.service_state),
                            e.service_state,
                            e.target,
                            if e.enabled { "enabled" } else { "disabled" }
                        ),
                        p,
                    ));
                }
            }
            "REVERSE SSH TUNNEL"
        }
        Some(HostControlKind::Vpn) => {
            if let Some(vs) = &h.vpn {
                lines.push(kv(
                    "Template",
                    if vs.template_present {
                        "~/.config/systemd/user/vpn@.service"
                    } else {
                        "missing (press 'a' to sync)"
                    },
                    p,
                ));
                lines.push(kv(
                    "NM Plugin",
                    if vs.openconnect_plugin {
                        "network-manager-openconnect (present)"
                    } else {
                        "missing (press 'a' to sync)"
                    },
                    p,
                ));
                lines.push(kv(
                    "Browser",
                    vs.browser.as_deref().unwrap_or("missing (install Google Chrome)"),
                    p,
                ));
                lines.push(kv(
                    "Mode",
                    "headless CDP fast-path → --app MFA fallback · 45s DNS RTT probe",
                    p,
                ));
                lines.push(Line::raw(""));
                lines.push(section_heading("Configured Profiles", p));
                for e in &vs.entries {
                    let mut detail = format!("{} · {} · unit {}", e.state, e.provider, e.service_state);
                    if let Some(addr) = &e.address {
                        detail.push_str(&format!(" · {addr}"));
                    }
                    if let Some(ms) = e.rtt_ms {
                        detail.push_str(&format!(" · {ms} ms"));
                    }
                    lines.push(kv(&format!("{} ({})", e.id, e.name), &detail, p));
                    lines.push(kv("  Portal", &e.portal, p));
                    if let Some(note) = &e.detail {
                        lines.push(Line::from(Span::styled(
                            format!("  {}  {note}", app.glyphs.warn),
                            Style::default().fg(p.warn),
                        )));
                    }
                }
            }
            "CAMPUS SSL VPN"
        }
        Some(HostControlKind::Wg) => {
            if let Some(wg) = &h.wg {
                lines.push(kv(
                    "Service",
                    &format!("wg.service ({})", wg.service_state),
                    p,
                ));
                lines.push(kv(
                    "Role",
                    wg.role.as_deref().unwrap_or("uninitialized"),
                    p,
                ));
                lines.push(kv(
                    "Binary",
                    wg.sing_box.as_deref().unwrap_or("sing-box not found"),
                    p,
                ));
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
                if let Some(mode) = &wg.mode {
                    let desc = if mode == "default" {
                        "default (workstation-wg, workstation, workstation-bulk)"
                    } else {
                        "canary (workstation-wg only; press 'm' to promote)"
                    };
                    lines.push(kv("SSH Routing", desc, p));
                    lines.push(kv(
                        "Drop-In",
                        if wg.dropin_present {
                            "~/.ssh/config.d/10-dotfiles-wg.conf (active)"
                        } else {
                            "absent (fallback active)"
                        },
                        p,
                    ));
                } else if wg.role.as_deref() == Some("responder") && wg.local_ssh_port.is_some() {
                    if wg.active {
                        lines.push(kv("SSH Routing", "direct (laptop, laptop-wg, laptop-bulk)", p));
                        lines.push(kv(
                            "Drop-In",
                            if wg.dropin_present {
                                "~/.ssh/config.d/10-dotfiles-wg.conf (active)"
                            } else {
                                "absent (run `dotfiles host wg restart`)"
                            },
                            p,
                        ));
                    } else {
                        lines.push(kv("SSH Routing", "inactive (wg.service off)", p));
                        lines.push(kv(
                            "Drop-In",
                            if wg.dropin_present {
                                "~/.ssh/config.d/10-dotfiles-wg.conf (stale)"
                            } else {
                                "absent (wg off)"
                            },
                            p,
                        ));
                    }
                }
                lines.push(kv(
                    "Topology",
                    if wg.topology_present {
                        "~/.config/dotfiles/wireguard/topology.toml (present)"
                    } else {
                        "missing (run `dotfiles host wg bootstrap` on laptop)"
                    },
                    p,
                ));
                if let Some(note) = &wg.detail {
                    lines.push(Line::raw(""));
                    lines.push(Line::from(Span::styled(
                        format!("{}  {note}", app.glyphs.warn),
                        Style::default().fg(p.warn),
                    )));
                }
            }
            "WIREGUARD MESH · SING-BOX"
        }
        Some(HostControlKind::Logid) => {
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
            "HOST ENVIRONMENT"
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
    let pairs: &[(&str, &str)] = if app.filter_active {
        &[("Enter", "keep filter"), ("Esc", "clear"), ("↑/↓", "select")]
    } else {
        match app.tab {
            Tab::Overview => &[
                ("j/k", "select"),
                ("s", "sync"),
                ("d", "diff"),
                ("c", "check"),
                ("r", "refresh"),
                ("?", "help"),
                ("q", "quit"),
            ],
            Tab::Themes => &[
                ("j/k", "preview"),
                ("Enter", "apply"),
                ("p", "dry-run"),
                ("?", "help"),
                ("q", "quit"),
            ],
            Tab::Agents => &[
                ("j/k", "select"),
                ("x", "jail dry-run"),
                ("S", "skills"),
                ("r", "refresh"),
                ("?", "help"),
                ("q", "quit"),
            ],
            Tab::Toolchain => &[
                ("/", "filter"),
                ("j/k", "select"),
                ("U", "upgrade"),
                ("u", "outdated"),
                ("f", "fetch sync"),
                ("?", "help"),
                ("q", "quit"),
            ],
            Tab::Machines => &[
                ("j/k", "select"),
                ("1-6", "tabs"),
                ("r", "refresh"),
                ("?", "help"),
                ("q", "quit"),
            ],
            Tab::Host => &[
                ("Space", "toggle"),
                ("R", "reload"),
                ("m", "wg mode"),
                ("e", "edit"),
                ("a", "sync"),
                ("r", "refresh"),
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
    let width = area.width.min(68);
    let height = area.height.min(20);
    let rect = Rect {
        x: area.x + area.width.saturating_sub(width) / 2,
        y: area.y + area.height.saturating_sub(height) / 2,
        width,
        height,
    };
    frame.render_widget(Clear, rect);
    let lines = vec![
        Line::raw(""),
        kv("1-6 / Tab / h,l", "Switch tabs", p),
        kv("j / k / ↑ / ↓", "Move selection (live-previews themes on Tab 2)", p),
        kv("J / K / PgUp,Dn", "Scroll right inspector panel", p),
        kv("/", "Toolchain: filter tools interactively", p),
        kv("r", "Async refresh doctor & host state", p),
        kv("s / d / c", "Overview: sync dotfiles / chezmoi diff / mise check", p),
        kv("Enter / p", "Themes: apply selected theme / dry-run diff", p),
        kv("Enter / x / S", "Agents: jail dry-run / skills", p),
        kv("U / u / f", "Toolchain: upgrade dry-run / fetch outdated / fetch sync", p),
        kv("Space / R / e / a", "Host: toggle / reload / edit config / dotfiles sync", p),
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
