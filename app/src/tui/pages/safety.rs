use crate::tui::adapters;
use crate::tui::app::{AGENT_NAMES, App, PauseMode, PendingAction, SafetySection};
use crate::tui::current_dotfiles_exe;
use crate::tui::widgets::{
    ListLayout, RenderCtx, combine_status, glyph_for_status, kv, kv_tail, masked_text, push_rows,
    render_inspector_panel, render_pane_header, render_selectable_list, section_heading,
    split_pane_header, split_workspace,
};
use crate::ui::clean_mode;
use crossterm::event::KeyCode;
use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};

fn push_jail_summary(lines: &mut Vec<Line<'static>>, app: &App, ctx: RenderCtx, width: usize) {
    let p = ctx.p;
    let summary = &app.snapshot.report.checks.agents.jail_overrides;
    lines.push(section_heading("Jail Defaults", p));
    let label = match &summary.error {
        Some(err) => format!("error ({})", masked_text(err, app.mask_ips)),
        None => summary.label(),
    };
    lines.push(kv("Status", &label, p));
    let ov = &summary.overrides;
    for (kind, entries) in [("Extra RO", &ov.extra_ro), ("Extra RW", &ov.extra_rw)] {
        for entry in entries.iter().filter(|e| e.enabled) {
            lines.push(kv_tail(
                kind,
                &masked_text(&entry.path, app.mask_ips),
                p,
                width,
            ));
        }
    }
    lines.push(Line::raw(""));
}

pub(super) fn render(frame: &mut Frame, app: &mut App, ctx: RenderCtx, area: Rect) {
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
            "{} · {} loose SSH key(s)",
            sec.age_identity_mode
                .as_deref()
                .map(|m| format!("age key {}", clean_mode(m)))
                .unwrap_or_else(|| "no age key".to_string()),
            sec.loose_ssh_keys.len()
        )
    } else {
        format!(
            "{} · policy {}",
            sec.age_identity_mode
                .as_deref()
                .map(|m| format!("age key {}", clean_mode(m)))
                .unwrap_or_else(|| "no age key".to_string()),
            if sec.policy_json_valid {
                "valid"
            } else {
                "err"
            }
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
            format!("sandbox {backends} · {notify_ok_count}/4 notify · {summary}")
        } else {
            format!("sandbox {backends} · {notify_ok_count}/4 notify")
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
    let herdr = checks.herdr.as_ref();
    if let Some(check) = herdr {
        drift_status = combine_status(drift_status, &check.status);
    }
    let mesh_relay = checks.mesh_relay.as_ref();
    if let Some(relay) = mesh_relay {
        drift_status = combine_status(drift_status, &relay.status);
    }
    let mut drift_summary =
        if cz.status == "loading" || rec.status == "loading" || sys.status == "loading" {
            "checking...".to_string()
        } else {
            let home_part = if cz.drifted_count == 0 {
                "home clean".to_string()
            } else {
                format!("home {} changed", cz.drifted_count)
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
                "sys unmanaged".to_string()
            } else if sys.drifted_files.is_empty()
                && sys.pending_enables.is_empty()
                && sys.missing_packages.is_empty()
                && sys.prune_files.is_empty()
            {
                if sys.needs_initramfs {
                    "sys initramfs".to_string()
                } else if sys.manifest_needs_update {
                    "sys manifest".to_string()
                } else {
                    format!("sys {} files ok", sys.managed_files)
                }
            } else {
                let n = sys.drifted_files.len()
                    + sys.prune_files.len()
                    + sys.missing_packages.len()
                    + sys.pending_enables.len();
                format!("sys {n} pending")
            };
            match setup_part {
                Some(r) => format!("{home_part} · {r} · {sys_part}"),
                None => format!("{home_part} · {sys_part}"),
            }
        };

    if let Some(check) = herdr.filter(|check| check.status != "ok") {
        drift_summary.push_str(if check.status == "error" { " · herdr err" } else { " · herdr warn" });
    }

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
        match &sg.network_route {
            Some(route) => format!(
                "git diff: {} · route {route}",
                sg.git_diff_algorithm.as_deref().unwrap_or("?")
            ),
            None => format!(
                "git diff: {} · zoxide {}",
                sg.git_diff_algorithm.as_deref().unwrap_or("?"),
                if sg.zoxide.is_some() { "on" } else { "off" }
            ),
        }
    };

    let sections = [
        (
            SafetySection::Secrets,
            "Secrets & Policy",
            sec.status.as_str(),
            sec_summary,
        ),
        (
            SafetySection::Sandboxes,
            "Sandboxes & Hooks",
            sandbox_status,
            sandbox_summary,
        ),
        (
            SafetySection::Drift,
            "Drift (~ & /)",
            drift_status,
            drift_summary,
        ),
        (
            SafetySection::Hygiene,
            "Shell & Git Hygiene",
            hygiene_status,
            hygiene_summary,
        ),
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
            lines.push(Line::styled(
                "Checks age decryption key permissions, SSH key modes, and sandbox secret masks.",
                Style::default().fg(p.fg_muted),
            ));
            lines.push(Line::raw(""));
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
                "Permissive SSH",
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
                lines.push(kv("Age Key Path", &policy.secrets.age_identity, p));
                lines.push(kv("Hidden Dirs", &policy.secrets.masked_dirs.join(", "), p));
                lines.push(kv(
                    "Hidden Files",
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
            "Secrets & Policy"
        }
        SafetySection::Sandboxes => {
            lines.push(Line::styled(
                "Verifies OS sandbox isolation (Bubblewrap/Landlock) for coding agents and Alma relay.",
                Style::default().fg(p.fg_muted),
            ));
            lines.push(Line::raw(""));
            push_jail_summary(&mut lines, app, ctx, right.width as usize);
            if ag.status == "loading" {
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
                lines.push(kv(
                    "agent-notify.py",
                    if ag.agent_notify { "ok" } else { "missing" },
                    p,
                ));
                lines.push(kv(
                    "GitHub Token",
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
                        let dot = if installed {
                            app.glyphs.on
                        } else {
                            app.glyphs.off
                        };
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
                                Style::default().fg(if jail_ready && notify_ok {
                                    p.vcs
                                } else {
                                    p.warn
                                }),
                            ),
                        ]));
                    }
                }
                if let Some(policy) = &app.snapshot.policy {
                    lines.push(Line::raw(""));
                    lines.push(section_heading("Jail Boundaries (policy.json)", p));
                    if !policy.jail.hide_system_dirs.is_empty() {
                        lines.push(kv(
                            "Hidden System",
                            &policy.jail.hide_system_dirs.join(", "),
                            p,
                        ));
                    }
                    lines.push(kv("Writable (Shared)", &policy.jail.common_rw_dirs.join(", "), p));
                    if !policy.jail.machine_rw_dirs.is_empty() {
                        lines.push(kv("Writable (Pixi)", &policy.jail.machine_rw_dirs.join(", "), p));
                    }
                }
                if !ag.issues.is_empty() {
                    lines.push(Line::raw(""));
                    lines.push(section_heading("Findings", p));
                    for issue in &ag.issues {
                        let issue = masked_text(issue, app.mask_ips && issue.contains('/'));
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
            lines.push(Line::styled(
                "Compares your dotfiles source repo against live home (~) and system (/) files.",
                Style::default().fg(p.fg_muted),
            ));
            lines.push(Line::raw(""));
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
                    format!(
                        "{}  All managed ~ targets match source state.",
                        app.glyphs.ok
                    ),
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
                    format!(
                        "{}  unexpected nested .chezmoidata: {nested}",
                        app.glyphs.warn
                    ),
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
                    if rec.zotero_skill_stale {
                        "stale"
                    } else {
                        "in sync"
                    },
                    p,
                ));
                if !rec.shadowed_mise_bins.is_empty() {
                    lines.push(kv("Shadowed Binaries", &rec.shadowed_mise_bins.join(", "), p));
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
                        Span::styled(format!("{} ", app.glyphs.warn), Style::default().fg(p.warn)),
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
                        let col = if rec.status == "error" {
                            p.error
                        } else {
                            p.warn
                        };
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
                    let col = if rec.status == "error" {
                        p.error
                    } else {
                        p.warn
                    };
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
                    &format!(
                        "{} (skipped)",
                        sys.skip_reason.as_deref().unwrap_or("unmanaged")
                    ),
                    p,
                ));
            } else {
                lines.push(kv("Managed Files", &sys.managed_files.to_string(), p));
                lines.push(kv("Drifted Files", &sys.drifted_files.len().to_string(), p));
                if !sys.pending_enables.is_empty() {
                    lines.push(kv("Pending Units", &sys.pending_enables.len().to_string(), p));
                }
                lines.push(kv("Stale Files", &sys.prune_files.len().to_string(), p));
                lines.push(kv(
                    "Missing Pkgs",
                    &sys.missing_packages.len().to_string(),
                    p,
                ));
                lines.push(kv(
                    "Manifest",
                    if sys.manifest_needs_update {
                        "needs update"
                    } else {
                        "synced"
                    },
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
            if let Some(relay) = mesh_relay {
                lines.push(Line::raw(""));
                lines.push(section_heading("Mesh Relay", p));
                lines.push(kv("Service", &relay.state, p));
                lines.push(kv("Binary", if relay.binary { "present" } else { "missing" }, p));
                lines.push(kv("Config", if relay.config { "present" } else { "missing / masked" }, p));
                for issue in &relay.issues {
                    lines.push(Line::from(Span::styled(
                        format!("{}  {issue}", app.glyphs.warn),
                        Style::default().fg(p.warn),
                    )));
                }
            }
            if let Some(check) = herdr {
                lines.push(Line::raw(""));
                lines.push(section_heading("Herdr Remote Terminals & Plugin", p));
                let binary = if !check.installed {
                    "missing (run `mise install`)"
                } else if check.local_bin_symlink_ok {
                    "~/.local/bin/herdr ok"
                } else {
                    "symlink missing or broken (run `dotfiles sync`)"
                };
                lines.push(kv("Binary", binary, p));
                lines.push(kv("Nav Plugin", if check.plugin_ok {
                    "dotfiles.herdr-nav enabled (scrollback overlay ready)"
                } else {
                    "needs sync or enable"
                }, p));
                let mut summary = format!("{}/{} enabled", check.enabled_count, check.saved_count);
                if !check.missing_declared.is_empty() {
                    summary.push_str(&format!(" · {} missing", check.missing_declared.len()));
                }
                if check.available_count > 0 {
                    summary.push_str(&format!(" · {} ready to add", check.available_count));
                }
                lines.push(kv("Machines", &summary, p));
                for issue in &check.issues {
                    lines.push(Line::styled(
                        format!("{}  {}", glyph_for_status(&check.status, app), masked_text(issue, app.mask_ips)),
                        ctx.status_color(&check.status),
                    ));
                }
            }
            "Drift · ~ & /"
        }
        SafetySection::Hygiene => {
            lines.push(Line::styled(
                "Checks shell startup environment, git diff defaults, and PATH integrity.",
                Style::default().fg(p.fg_muted),
            ));
            lines.push(Line::raw(""));
            if sg.status == "loading" {
                lines.push(Line::from(Span::styled(
                    "Checking live state...",
                    Style::default().fg(p.fg),
                )));
            } else {
                lines.push(kv(
                    "env.sh",
                    if sg.env_sh { "deployed" } else { "missing" },
                    p,
                ));
                lines.push(kv(
                    "Git Config (XDG)",
                    if sg.git_xdg_config {
                        "deployed"
                    } else {
                        "missing"
                    },
                    p,
                ));
                lines.push(kv(
                    "Git Diff Algo",
                    sg.git_diff_algorithm.as_deref().unwrap_or("-"),
                    p,
                ));
                lines.push(kv(
                    "External Diff",
                    sg.git_diff_external
                        .as_deref()
                        .unwrap_or("none (built-in git diff)"),
                    p,
                ));
                lines.push(kv(
                    "zoxide",
                    sg.zoxide.as_deref().unwrap_or("not installed"),
                    p,
                ));
                lines.push(kv("Network Route", sg.network_route.as_deref().unwrap_or("-"), p));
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

pub(super) fn handle_key(app: &mut App, code: KeyCode) -> bool {
    match code {
        _ if app.refreshing => return false,
        KeyCode::Char('s') => {
            app.pending_action = Some(PendingAction::RunCommand {
                label: "dotfiles sync".to_string(),
                prog: current_dotfiles_exe(),
                args: vec!["sync".to_string()],
                pause: PauseMode::Always,
            });
        }
        KeyCode::Char('u') => {
            app.pending_action = Some(PendingAction::RunCommand {
                label: "dotfiles update".to_string(),
                prog: current_dotfiles_exe(),
                args: vec!["update".to_string()],
                pause: PauseMode::Always,
            });
        }
        KeyCode::Char('d') => {
            app.pending_action = Some(PendingAction::RunCommand {
                label: "chezmoi diff".to_string(),
                prog: "chezmoi".to_string(),
                args: vec![
                    "diff".to_string(),
                    "--exclude".to_string(),
                    "externals".to_string(),
                ],
                pause: PauseMode::Always,
            });
        }
        KeyCode::Char('c') => {
            app.pending_action = Some(PendingAction::RunCommand {
                label: "dotfiles check".to_string(),
                prog: "mise".to_string(),
                args: vec!["run".to_string(), "check".to_string()],
                pause: PauseMode::Always,
            });
        }
        KeyCode::Enter | KeyCode::Char('x') => super::agents::preview_defaults(app),
        _ => return false,
    }
    true
}

pub(super) fn footer_hints(_app: &App) -> Vec<(&'static str, &str)> {
    vec![
        ("j/k", "select"),
        ("x", "jail dry-run"),
        ("s", "sync"),
        ("u", "update"),
        ("d", "diff"),
        ("c", "check"),
        ("r", "refresh"),
    ]
}
