use crate::tui::app::{AGENT_NAMES, App, PauseMode, ToolItemKind};
use crate::tui::widgets::{
    ListLayout, ListRow, RenderCtx, display_width, kv, render_filter_bar, render_inspector_panel,
    render_pane_header, render_selectable_list, section_heading, split_filter_pane,
    split_workspace,
};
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
    let count_label = format!("{}/{}", filtered.len(), AGENT_NAMES.len());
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
    } else {
        items.push(layout.group_header("Agents", false));
    }
    for (idx, kind) in filtered.iter().enumerate() {
        let ToolItemKind::Agent(name) = kind else {
            continue;
        };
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
    let mut lines = Vec::new();
    let title = if let Some(ToolItemKind::Agent(selected_agent)) = filtered.get(selected).copied() {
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
    } else {
        lines.push(Line::from(Span::styled(
            "No item selected.",
            Style::default().fg(p.fg),
        )));
        app.tab.label().to_string()
    };
    render_inspector_panel(frame, app, ctx, right, &title, Vec::new(), lines);
}

pub(super) fn handle_key(app: &mut App, code: KeyCode) -> bool {
    match code {
        KeyCode::Char('/') => super::start_filter(app),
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

pub(super) fn footer_hints(_app: &App) -> Vec<(&'static str, &str)> {
    vec![
        ("/", "filter"),
        ("j/k", "select"),
        ("x", "jail dry-run"),
        ("S", "skills"),
        ("r", "refresh"),
    ]
}
