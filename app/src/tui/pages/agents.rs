use crate::jail::overrides;
use crate::tui::app::{AGENT_NAMES, App, PauseMode, ToolItemKind};
use crate::tui::widgets::{
    CheckRow, ListLayout, ListRow, RenderCtx, clamp_scroll_to_row, display_width, kv, masked_text,
    render_check_row, render_filter_bar, render_inspector_panel, render_pane_header,
    render_selectable_list, section_heading, split_filter_pane, split_pane_header, split_workspace,
    truncate_to_width,
};
use anyhow::{Result, ensure};
use crossterm::event::KeyCode;
use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::style::Style;
use ratatui::text::{Line, Span};

pub(super) fn render(frame: &mut Frame, app: &mut App, ctx: RenderCtx, area: Rect) {
    let p = ctx.p;
    let (left, right) = split_workspace(frame, ctx, area);
    let [header, filter, body] = split_filter_pane(left);
    let filtered = app.filtered_tool_items();
    let list = app.browser();
    let selected = list.index;
    let count_label = format!("{}/{}", filtered.len(), AGENT_NAMES.len() + 1);
    render_pane_header(frame, ctx, header, "Agents", count_label);
    render_filter_bar(
        frame,
        app,
        ctx,
        filter,
        &list.query,
        "Press / to filter agents...",
    );

    let ag = &app.snapshot.report.checks.agents;
    let layout = ListLayout::new(body, p);
    let mut items = Vec::with_capacity(filtered.len() + 1);
    if filtered.is_empty() {
        items.push(ListRow::message("  No matches."));
    }
    let mut first_agent = true;
    for (idx, kind) in filtered.iter().enumerate() {
        if *kind == ToolItemKind::JailDefaults {
            let summary = &ag.jail_overrides;
            let (icon, color, badge) = match summary.status.as_str() {
                "error" => (app.glyphs.err, p.warn, "error".to_string()),
                "relaxed" => (
                    app.glyphs.on,
                    p.warn,
                    format!("relaxed · {}", summary.active_relaxations.join(" ")),
                ),
                _ => (app.glyphs.ok, p.ok, "strict".to_string()),
            };
            items.push(layout.group_header("Sandbox", false));
            let badge = truncate_to_width(&badge, layout.content_width().saturating_sub(15));
            items.push(layout.single_line_row(
                idx,
                (icon, color),
                layout.title("Jail Defaults"),
                Span::styled(badge, color),
            ));
            continue;
        };
        let ToolItemKind::Agent(name) = kind else {
            continue;
        };
        if first_agent {
            items.push(layout.group_header("Agents", false));
            first_agent = false;
        }
        let entry = ag.agents.get(*name);
        let installed = entry.and_then(|e| e.binary.as_ref()).is_some();
        let notify_ok = entry.and_then(|e| e.notify_configured).unwrap_or(false);
        let dot = if installed {
            app.glyphs.on
        } else {
            app.glyphs.off
        };
        let dot_col = if installed { p.ok } else { p.fg_muted };
        let state_lbl = if installed { "installed" } else { "absent" };
        let mut status = Vec::new();
        if layout.content_width() >= display_width(name) + 2 + 10 + display_width(state_lbl) {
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
    render_selectable_list(frame, &mut app.click_targets, ctx, body, items, selected);
    if filtered.get(selected) == Some(&ToolItemKind::JailDefaults) {
        render_defaults(frame, app, ctx, right);
        return;
    }
    let mut lines = Vec::new();
    let title = if let Some(ToolItemKind::Agent(selected_agent)) = filtered.get(selected).copied() {
        lines.push(Line::styled(
            "Runs inside an OS sandbox (agent-jail) that hides private keys and limits home writes.",
            Style::default().fg(p.fg_muted),
        ));
        lines.push(Line::raw(""));
        if let Some(entry) = ag.agents.get(selected_agent) {
            lines.push(kv(
                "Binary",
                entry.binary.as_deref().unwrap_or("not installed"),
                p,
            ));
            lines.push(kv(
                "AGENTS.md",
                if entry.instructions {
                    "linked"
                } else {
                    "missing"
                },
                p,
            ));
            lines.push(kv(
                "Sandbox Wrapper",
                "agent-jail (run `unjail <agent>` to bypass)",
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
                lines.push(kv("Writable (Agent)", &pa.rw_dirs.join(", "), p));
                if !pa.rw_files.is_empty() {
                    lines.push(kv("Writable Files", &pa.rw_files.join(", "), p));
                }
                let own = if pa.own_auth_files.is_empty() {
                    "(none)".to_string()
                } else {
                    pa.own_auth_files.join(", ")
                };
                lines.push(kv("Allowed Auth", &own, p));
            }
            lines.push(kv("Writable (Shared)", &policy.jail.common_rw_dirs.join(", "), p));
            if !policy.jail.machine_rw_dirs.is_empty() {
                lines.push(kv("Writable (Pixi)", &policy.jail.machine_rw_dirs.join(", "), p));
            }
            lines.push(kv("Hidden Secrets", &policy.secrets.masked_dirs.join(", "), p));
            lines.push(kv(
                "Hidden Files",
                &format!(
                    "{} entries + ~/.ssh private keys",
                    policy.secrets.masked_files.len()
                ),
                p,
            ));
        }
        format!("Agent · {selected_agent}")
    } else {
        lines.push(Line::from(Span::styled(
            "No item selected.",
            Style::default().fg(p.fg),
        )));
        app.tab.label().to_string()
    };
    render_inspector_panel(frame, app, ctx, right, &title, Vec::new(), lines);
}

fn render_defaults(frame: &mut Frame, app: &mut App, ctx: RenderCtx, area: Rect) {
    let p = ctx.p;
    let summary = &app.snapshot.report.checks.agents.jail_overrides;
    let mut lines = Vec::new();
    lines.push(Line::styled(
        "Default permissions granted inside agent-jail; press Enter/Space to toggle.",
        Style::default().fg(p.fg_muted),
    ));
    lines.push(Line::raw(""));
    if let Some(error) = &summary.error {
        lines.push(Line::styled(masked_text(error, app.mask_ips), p.warn));
        lines.push(Line::raw("Press R to reset overrides"));
    } else {
        let panel = app.jail_panel;
        let (_, body) = split_pane_header(area);
        let row_offset = lines.len();
        let mut push = |row: CheckRow<'_>| {
            let selected = panel.focused && panel.index == lines.len() - row_offset;
            lines.push(render_check_row(&row, selected, body.width as usize, p));
        };
        let ov = &summary.overrides;
        for (label, detail, checked) in [
            ("SSH", "agent socket + public metadata", ov.allow_ssh),
            ("Herdr", "control socket", ov.allow_herdr),
            ("X11", "display + sockets", ov.allow_x11),
            ("gh-agent PAT", "scoped GitHub access", !ov.mask_gh),
        ] {
            push(CheckRow {
                label,
                detail,
                checked,
                warning: None,
                tail_truncate_detail: false,
            });
        }
        for (i, entry) in ov.extra_ro.iter().chain(&ov.extra_rw).enumerate() {
            push(CheckRow {
                label: if i < ov.extra_ro.len() {
                    "Extra Read-Only"
                } else {
                    "Extra Read-Write"
                },
                detail: &masked_text(&entry.path, app.mask_ips),
                checked: entry.enabled,
                warning: app
                    .jail_missing
                    .get(i)
                    .copied()
                    .unwrap_or(false)
                    .then_some("[missing]"),
                tail_truncate_detail: true,
            });
        }
        if panel.focused {
            clamp_scroll_to_row(&mut app.inspector_scroll, panel.index + row_offset, body.height);
        }
        lines.push(Line::raw(""));
        lines.push(Line::styled(
            "Add dirs via CLI: dotfiles agent jail add-ro|add-rw <dir>",
            p.fg_muted,
        ));
    }
    lines.push(Line::raw(""));
    lines.push(section_heading("Always Blocked (Cannot Override)", p));
    lines.push(Line::raw(overrides::LOCKED));
    let title = if app.jail_panel.focused {
        "Jail Defaults · editing"
    } else {
        "Jail Defaults"
    };
    render_inspector_panel(frame, app, ctx, area, title, Vec::new(), lines);
}

fn change_defaults(app: &App, code: KeyCode) -> Result<&'static str> {
    let home = crate::infra::home_dir();
    if code == KeyCode::Char('R') {
        overrides::reset(&home)?;
        return Ok("Jail defaults reset.");
    }
    let snapshot = &app.snapshot.report.checks.agents.jail_overrides;
    let mut ov = overrides::load_for_mutation(&home)?;
    ensure!(
        snapshot.error.is_none() && ov == snapshot.overrides,
        "Jail defaults changed; refresh before editing."
    );
    let remove = matches!(code, KeyCode::Char('d' | 'x'));
    let row = app.jail_panel.index;
    ensure!(
        !remove || row >= 4,
        "Only extra paths can be removed. Use Space to toggle a capability."
    );
    match row {
        0 => ov.allow_ssh = !ov.allow_ssh,
        1 => ov.allow_herdr = !ov.allow_herdr,
        2 => ov.allow_x11 = !ov.allow_x11,
        3 => ov.mask_gh = !ov.mask_gh,
        _ => {
            let saved = &snapshot.overrides;
            let writable = row - 4 >= saved.extra_ro.len();
            let Some(entry) = saved.extra_ro.iter().chain(&saved.extra_rw).nth(row - 4) else {
                anyhow::bail!("Jail defaults changed; refresh before editing.");
            };
            if remove {
                overrides::remove_path(&mut ov, writable, &entry.path);
            } else {
                if !entry.enabled {
                    let canonical = overrides::validate_local_path(&home, &entry.path, writable)?;
                    ensure!(
                        canonical == entry.path,
                        "Path changed; remove it and add it again via CLI."
                    );
                }
                overrides::toggle_path(&mut ov, writable, &entry.path);
            }
        }
    }
    overrides::save(&home, &ov)?;
    Ok("Saved jail defaults.")
}

pub(super) fn preview_defaults(app: &mut App) {
    app.queue_runtime(
        "agent-jail --agent none --dry-run".into(),
        ["jail", "--agent", "none", "--dry-run", "--", "true"]
            .map(String::from)
            .into(),
        PauseMode::Always,
    );
}

pub(in crate::tui) fn handle_key(app: &mut App, code: KeyCode) -> bool {
    if app.selected_tool_item() == Some(ToolItemKind::JailDefaults) {
        let summary = &app.snapshot.report.checks.agents.jail_overrides;
        if summary.error.is_none() && app.jail_panel.handle_nav(code, 4 + app.jail_missing.len()) {
            return true;
        }
        if !app.refreshing {
            if code == KeyCode::Char('R')
                || (app.jail_panel.focused
                    && matches!(code, KeyCode::Enter | KeyCode::Char(' ' | 'd' | 'x')))
            {
                let result = change_defaults(app, code);
                if result.is_ok() {
                    let agents = &mut app.snapshot.report.checks.agents;
                    agents.jail_overrides = overrides::summarize(&crate::infra::home_dir());
                    crate::doctor::update_jail_findings(agents);
                    app.sync_jail_panel();
                }
                app.status_msg = Some(match result {
                    Ok(msg) => msg.into(),
                    Err(err) => masked_text(&err.to_string(), app.mask_ips),
                });
                return true;
            }
            if code == KeyCode::Char('x') {
                preview_defaults(app);
                return true;
            }
        }
    }
    match code {
        KeyCode::Char('/') => {
            app.jail_panel.leave();
            super::start_filter(app);
        }
        _ if app.refreshing => return false,
        KeyCode::Enter | KeyCode::Char('x') => {
            if let Some(ToolItemKind::Agent(agent)) = app.selected_tool_item() {
                app.queue_runtime(
                    format!("agent-jail --wrap {agent} --dry-run"),
                    vec![
                        "jail".into(),
                        "--wrap".to_string(),
                        agent.to_string(),
                        "--dry-run".to_string(),
                    ],
                    PauseMode::Always,
                );
            }
        }
        KeyCode::Char('S') => {
            app.queue_runtime(
                "agent skills".to_string(),
                vec!["reconcile".into(), "skills".to_string()],
                PauseMode::Always,
            );
        }
        _ => return false,
    }
    true
}

pub(super) fn footer_hints(app: &App) -> Vec<(&'static str, &str)> {
    if app.selected_tool_item() == Some(ToolItemKind::JailDefaults) {
        let summary = &app.snapshot.report.checks.agents.jail_overrides;
        return if summary.error.is_some() {
            vec![("R", "reset"), ("r", "refresh"), ("S", "skills")]
        } else if app.jail_panel.focused {
            vec![
                ("j/k", "move"),
                ("Space", "toggle"),
                ("d", "remove"),
                ("R", "reset"),
                ("Esc", "back"),
            ]
        } else {
            vec![
                ("Enter", "edit"),
                ("x", "dry-run"),
                ("R", "reset"),
                ("S", "skills"),
                ("r", "refresh"),
            ]
        };
    }
    vec![
        ("/", "filter"),
        ("j/k", "select"),
        ("x", "jail dry-run"),
        ("S", "skills"),
        ("r", "refresh"),
    ]
}
