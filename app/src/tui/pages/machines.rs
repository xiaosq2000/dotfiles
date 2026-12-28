use crate::overlay::{self, Tier};
use crate::tui::app::{App, ClickTarget, MachineListEntry, PauseMode, PendingAction};
use crate::tui::docs::{MachineDocAvailability, MachineDocPage, render_markdown_lines};
use crate::tui::theme::TuiTheme;
use crate::tui::widgets::{
    ListLayout, RenderCtx, display_width, kv, push_rows, render_inspector_panel,
    render_pane_header, render_selectable_list, section_heading, split_pane_header,
    split_workspace,
};
use crate::tui::{adapters, ui::tab_rule};
use crossterm::event::KeyCode;
use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use std::env;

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

pub(super) fn render(frame: &mut Frame, app: &mut App, ctx: RenderCtx, area: Rect) {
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
    let right_hint = match (physical_count, virtual_count) {
        (0, v) if v > 0 => format!("{v} profiles"),
        (p, v) if v > 0 => format!("{p} hosts · {v} profiles"),
        (p, _) => format!("{p} hosts"),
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
                let spec = app
                    .snapshot
                    .data
                    .as_ref()
                    .and_then(|d| d.machines.get(name));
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
        meta.push(if s.sudo {
            "sudo".to_string()
        } else {
            "rootless".to_string()
        });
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
                    format!("Encrypted skill docs for `{name}` are hidden while screen-sharing."),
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
                    && (!s.pixi.cache_dir.is_empty() || !s.pixi.detached_environments.is_empty())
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
                    if app.snapshot.data.as_ref().is_some_and(|d| d.overlay.attached) {
                        format!("Source: ~/{}  (dotfiles overlay edit --tier {})", active_page.rel_path, Tier::for_doc(&active_page.rel_path).name())
                    } else {
                        format!("Source: ~/{}  (edit with `e`, then `chezmoi re-add`)", active_page.rel_path)
                    },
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
                        "generic / virtual profile"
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

pub(super) fn handle_key(app: &mut App, code: KeyCode) -> bool {
    match code {
        KeyCode::Char('[') => {
            app.prev_machine_doc_page();
        }
        KeyCode::Char(']') => {
            app.next_machine_doc_page();
        }
        _ if app.refreshing => return false,
        KeyCode::Char('e') => {
            edit_machine_doc_in_tui(app);
        }
        _ => return false,
    }
    true
}

pub(super) fn footer_hints(app: &App) -> Vec<(&'static str, &str)> {
    let mut hints = vec![("j/k", "select")];
    match app.selected_machine_docs() {
        MachineDocAvailability::Available(pages) => {
            if pages.len() > 1 {
                hints.push(("[/]", "page"));
            }
            hints.push(("J/K", "scroll"));
            hints.push(("e", "edit doc"));
            hints.push(("m", if app.mask_ips { "show" } else { "hide" }));
        }
        _ => {
            hints.push(("J/K", "scroll"));
        }
    }
    hints.push(("r", "refresh"));
    hints
}

fn edit_machine_doc_in_tui(app: &mut App) {
    let Some(page) = app.active_machine_doc_page() else {
        app.status_msg = Some("No local skill doc available to edit for this machine.".to_string());
        return;
    };
    let tier = Tier::for_doc(&page.rel_path);
    match overlay::writable(tier) {
        Err(err) => { app.status_msg = Some(err.to_string()); return; }
        Ok(Some(_)) => {
            app.pending_action = Some(PendingAction::RunCommand {
                label: format!("dotfiles overlay edit --tier {} --apply ~/{}", tier.name(), page.rel_path),
                prog: crate::tui::current_dotfiles_exe(),
                args: vec!["overlay".into(), "edit".into(), "--tier".into(), tier.name().into(), "--apply".into(), page.abs_path.display().to_string()],
                pause: PauseMode::Never,
            });
            return;
        }
        Ok(None) => {}
    }
    let editor = env::var("EDITOR")
        .ok()
        .filter(|v| !v.trim().is_empty())
        .unwrap_or_else(|| "vi".to_string());
    app.pending_action = Some(PendingAction::RunCommand {
        label: format!(
            "{editor} ~/{} (run `chezmoi re-add` to persist)",
            page.rel_path
        ),
        prog: editor,
        args: vec![page.abs_path.to_string_lossy().into_owned()],
        pause: PauseMode::Never,
    });
}
