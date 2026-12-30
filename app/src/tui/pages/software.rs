use crate::tui::app::{App, ClickTarget, PauseMode, PendingAction, ToolItemKind};
use crate::tui::current_dotfiles_exe;
use crate::tui::widgets::{
    ListLayout, ListRow, RenderCtx, inset_horizontal, kv, render_filter_bar,
    render_inspector_panel, render_pane_header, render_selectable_list, section_heading,
    split_filter_pane, split_pane_header, split_workspace,
};
use crossterm::event::{KeyCode, KeyModifiers};
use ratatui::Frame;
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::Style;
use ratatui::text::{Line, Span};
use ratatui::widgets::Paragraph;
use std::time::{Duration, Instant};

pub(super) fn render(frame: &mut Frame, app: &mut App, ctx: RenderCtx, area: Rect) {
    let p = ctx.p;
    let (left, right) = if area.width >= 112 {
        let [tree, divider, rest] = Layout::horizontal([
            Constraint::Length(32),
            Constraint::Length(1),
            Constraint::Min(0),
        ])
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
    let [header, filter, body] = split_filter_pane(left);
    let filtered = app.filtered_tool_items();
    let list = app.browser();
    let selected = list.index;
    let count_label = if app.upgrade_probe_in_flight {
        "checking…".into()
    } else {
        format!("{}/{}", filtered.len(), app.toolchain_rows.len())
    };
    let heading = if app.library.focused {
        "Software (] focus)"
    } else {
        "Software"
    };
    render_pane_header(frame, ctx, header, heading, count_label);
    render_filter_bar(
        frame,
        app,
        ctx,
        filter,
        &list.query,
        &app.library.groups[app.library.current].path,
    );

    let layout = ListLayout::new(body, p);
    let mut items = Vec::with_capacity(filtered.len() + 1);
    if filtered.is_empty() {
        items.push(ListRow::message("  No matches."));
    }
    for (idx, kind) in filtered.iter().enumerate() {
        let ToolItemKind::Toolchain(row_idx) = kind else {
            continue;
        };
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
                    Span::styled(format!("cooldown {ver}").trim_end().to_owned(), p.warn)
                }
                Some("pinned") => Span::styled("pinned", p.warn),
                Some("failed") => Span::styled("check failed", p.error),
                _ => Span::styled(row.status.clone(), if row.ok { p.fg } else { p.warn }),
            };
            items.push(layout.single_line_row(idx, (icon, icon_col), title, status));
        }
    }
    render_selectable_list(frame, &mut app.click_targets, ctx, body, items, selected);
    let mut lines = Vec::new();
    let title = if let Some(ToolItemKind::Toolchain(row_idx)) = filtered.get(selected).copied() {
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
            lines.push(kv("Installer", row.layer, p));
            lines.push(kv("Source", &row.detail, p));
            lines.push(kv("Status", &row.status, p));
            for name in app.inventory.plugins(row) {
                lines.push(kv("Linked Plugin", name, p));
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
                let suffix = if ust == "cooldown" {
                    " (waiting for release cooldown)"
                } else {
                    ""
                };
                lines.push(kv(
                    "Upstream",
                    &format!("{ust} → {target}{bump}{suffix}"),
                    p,
                ));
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
        lines.push(section_heading("Package Managers", p));
        lines.push(kv("pixi", tc.pixi.as_deref().unwrap_or("missing"), p));
        lines.push(kv("mise", tc.mise.as_deref().unwrap_or("missing"), p));
        if let Some(sum) = app.upgrade_probe_summary.as_deref() {
            lines.push(kv("Last Check", sum, p));
        }
        "Package Detail".to_string()
    } else {
        lines.push(Line::from(Span::styled(
            "No item selected.",
            Style::default().fg(p.fg),
        )));
        app.tab.label().to_string()
    };
    render_inspector_panel(frame, app, ctx, right, &title, Vec::new(), lines);
}

fn render_collections(frame: &mut Frame, app: &mut App, ctx: RenderCtx, area: Rect) {
    let (header, body) = split_pane_header(area);
    let tree = &app.library;
    render_pane_header(
        frame,
        ctx,
        header,
        "Collections",
        if tree.focused { "active" } else { "[ focus" },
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

pub(crate) fn is_fold_key(code: KeyCode) -> bool {
    matches!(code, KeyCode::Char('z' | 'M' | 'R' | 'a'))
}

pub(super) fn handle_key(
    app: &mut App,
    code: KeyCode,
    mods: KeyModifiers,
    pending_z: Option<Instant>,
) -> bool {
    let plain = (mods - KeyModifiers::SHIFT).is_empty();
    match code {
        KeyCode::Char('z') if plain => app.pending_z = Some(Instant::now()),
        KeyCode::Char(c @ ('M' | 'R' | 'a'))
            if plain && pending_z.is_some_and(|at| at.elapsed() < Duration::from_secs(1)) =>
        {
            app.clear_filter();
            app.library.focused = true;
            let current = app.library.current;
            app.library.fold(c);
            if current != app.library.current {
                app.software.index = 0;
            }
        }
        KeyCode::Char('[') => {
            app.clear_filter();
            app.library.focused = true;
        }
        KeyCode::Char(']') => app.library.focused = false,
        KeyCode::Char('/') => {
            app.library.focused = false;
            super::start_filter(app);
        }
        _ if app.refreshing => return false,
        KeyCode::Enter if app.browsing_collections() => {
            if app.library.groups[app.library.current].branch {
                app.library.fold('a');
            } else {
                app.library.focused = false;
            }
        }
        KeyCode::Char('u') => {
            if !app.upgrade_probe_in_flight {
                app.request_upgrade_probe = true;
            }
        }
        KeyCode::Char('U') if !app.library.focused => {
            let Some(ToolItemKind::Toolchain(idx)) = app.selected_tool_item() else {
                return true;
            };
            let row = &app.toolchain_rows[idx];
            if row.managed_by_sync() {
                app.status_msg = Some("Not an upgrade target. Managed by dotfiles sync.".into());
                return true;
            }
            let target = format!("{}:{}", row.layer, row.id);
            let label = format!("dotfiles upgrade {target}");
            let args = vec!["upgrade".to_string(), target];
            app.pending_action = Some(PendingAction::RunCommand {
                label,
                prog: current_dotfiles_exe(),
                args,
                pause: PauseMode::Always,
            });
        }
        KeyCode::Char('f') => {
            app.queue_runtime(
                "dotfiles fetch sync".to_string(),
                vec!["fetch".into(), "sync".to_string()],
                PauseMode::Always,
            );
        }
        _ => return false,
    }
    true
}

pub(super) fn footer_hints(app: &App) -> Vec<(&'static str, &str)> {
    let mut hints = vec![("/", "filter"), ("j/k", "select")];
    if app.library.focused {
        hints.push(("]", "software"));
        hints.push(("Enter", "open"));
        hints.push(("zM/zR", "fold/unfold"));
    } else {
        hints.push(("[", "collections"));
        hints.push(("u", "probe all"));
        if let Some(ToolItemKind::Toolchain(i)) = app.selected_tool_item()
            && !app.toolchain_rows[i].managed_by_sync()
        {
            hints.push(("U", "upgrade"));
        }
        hints.push(("f", "fetch sync"));
    }
    hints.push(("r", "refresh"));
    hints
}
