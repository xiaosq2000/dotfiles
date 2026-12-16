pub mod app;
pub mod docs;
mod jobs;
#[cfg(test)]
mod render_tests;
pub mod theme;
pub mod ui;

use crate::doctor::build_bootstrap_snapshot;
use crate::infra::home_dir;
use crate::{herdr, host, keymap};
use crate::network::{self, MuxCleanResult};
use app::{App, HardwareControlKind, NetworkItemKind, PauseMode, PendingAction, Tab, ToolItemKind};
use jobs::{Jobs, Update};
use anyhow::Result;
use crossterm::event::{
    self, DisableMouseCapture, EnableMouseCapture, Event, KeyCode, KeyEventKind, KeyModifiers,
    MouseButton, MouseEventKind,
};
use crossterm::execute;
use crossterm::terminal::{
    EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode,
};
use ratatui::Terminal;
use ratatui::backend::CrosstermBackend;
use ratatui::layout::Position;
use std::env;
use std::io::{self, BufRead, Write};
use std::path::PathBuf;
use std::process::Command;
use std::time::Duration;

fn current_dotfiles_exe() -> String {
    env::current_exe()
        .ok()
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_else(|| "dotfiles".to_string())
}

struct TerminalGuard {
    terminal: Option<Terminal<CrosstermBackend<io::Stdout>>>,
}

impl TerminalGuard {
    fn enter() -> Result<Self> {
        enable_raw_mode()?;
        let mut stdout = io::stdout();
        if let Err(err) = execute!(stdout, EnterAlternateScreen, EnableMouseCapture) {
            let _ = disable_raw_mode();
            let _ = execute!(stdout, LeaveAlternateScreen, DisableMouseCapture);
            return Err(err.into());
        }
        let backend = CrosstermBackend::new(stdout);
        let terminal = match Terminal::new(backend) {
            Ok(t) => t,
            Err(err) => {
                let _ = disable_raw_mode();
                let mut out = io::stdout();
                let _ = execute!(out, LeaveAlternateScreen, DisableMouseCapture);
                return Err(err.into());
            }
        };
        let mut guard = Self { terminal: Some(terminal) };
        guard.terminal_mut().clear()?;
        Ok(guard)
    }

    fn terminal_mut(&mut self) -> &mut Terminal<CrosstermBackend<io::Stdout>> {
        self.terminal.as_mut().expect("terminal active")
    }

    fn leave(&mut self) {
        if let Some(mut term) = self.terminal.take() {
            let _ = disable_raw_mode();
            let _ = execute!(
                term.backend_mut(),
                LeaveAlternateScreen,
                DisableMouseCapture
            );
            let _ = term.show_cursor();
        }
    }
}

impl Drop for TerminalGuard {
    fn drop(&mut self) {
        self.leave();
    }
}

pub fn run() -> Result<i32> {
    run_with_tab(Tab::Network)
}

pub fn run_with_tab(initial_tab: Tab) -> Result<i32> {
    let initial = build_bootstrap_snapshot();
    let mut app = App::new(initial);
    app.set_tab(initial_tab);
    app.refreshing = true;
    app.initial_hydrating = true;
    let mut guard = TerminalGuard::enter()?;
    // Render Frame 1 immediately from pure local bootstrap (<5 ms) before spawning hydration.
    guard.terminal_mut().draw(|f| ui::render(f, &mut app))?;
    let mut jobs = Jobs::default();
    jobs.refresh(&mut app, None);

    let result = loop {
        jobs.poll(&mut app);
        jobs.schedule(&mut app);

        if let Err(err) = guard.terminal_mut().draw(|f| ui::render(f, &mut app)) {
            break Err(err.into());
        }

        if let Some(action) = app.pending_action.take() {
            let mutates_toolchain = matches!(
                &action,
                PendingAction::RunCommand { label, .. }
                    if ["dotfiles upgrade", "dotfiles fetch", "dotfiles sync", "dotfiles reconcile"]
                        .iter().any(|prefix| label.starts_with(prefix))
            );
            guard.leave();
            let msg = execute_action(action);
            guard = TerminalGuard::enter()?;
            if mutates_toolchain {
                // Invalidate pre-mutation upgrade badges so stale "available" indicators never linger
                jobs.invalidate_upgrades(&mut app);
            }
            app.status_msg = Some(msg);
            jobs.refresh(&mut app, None);
            continue;
        }

        if app.should_quit {
            break Ok(0);
        }

        if event::poll(Duration::from_millis(80))? {
            match event::read()? {
                Event::Key(key) if key.kind == KeyEventKind::Press => {
                    app.user_interacted = true;
                    handle_key(
                        &mut app,
                        key.code,
                        key.modifiers,
                        &mut jobs,
                    );
                }
                Event::Mouse(mouse) => {
                    let pos = Position::new(mouse.column, mouse.row);
                    if mouse.kind == MouseEventKind::Down(MouseButton::Left) && mouse.row <= 1 {
                        if let Some(tab) = app.tab_at_column(mouse.column) {
                            app.user_interacted = true;
                            app.set_tab(tab);
                        }
                    } else if mouse.kind == MouseEventKind::Down(MouseButton::Left)
                        && app.tab == Tab::Network
                        && app.topology_rect.height > 0
                        && mouse.row == app.topology_rect.y
                        && mouse.column >= app.topology_rect.x
                        && mouse.column < app.topology_rect.x + app.topology_rect.width
                    {
                        app.user_interacted = true;
                        app.topology_view = app.topology_view.toggle();
                        app.status_msg = Some(match app.topology_view {
                            crate::tui::app::TopologyView::Layered => {
                                "Topology view: global layered".to_string()
                            }
                            crate::tui::app::TopologyView::Local => {
                                "Topology view: local routes".to_string()
                            }
                        });
                    } else if mouse.kind == MouseEventKind::ScrollDown {
                        app.user_interacted = true;
                        if app.inspector_rect.contains(pos) {
                            app.scroll_inspector_down(2);
                        } else {
                            app.move_down();
                        }
                    } else if mouse.kind == MouseEventKind::ScrollUp {
                        app.user_interacted = true;
                        if app.inspector_rect.contains(pos) {
                            app.scroll_inspector_up(2);
                        } else {
                            app.move_up();
                        }
                    }
                }
                _ => {}
            }
        } else {
            app.tick = app.tick.wrapping_add(1);
        }
    };

    guard.leave();
    result
}

fn handle_key(
    app: &mut App,
    code: KeyCode,
    mods: KeyModifiers,
    jobs: &mut Jobs,
) {
    if code == KeyCode::Char('c') && mods.contains(KeyModifiers::CONTROL) {
        app.should_quit = true;
        return;
    }

    if app.show_help {
        if matches!(code, KeyCode::Esc | KeyCode::Char('?') | KeyCode::Char('q')) {
            app.show_help = false;
        }
        return;
    }

    if app.filter_active {
        match code {
            KeyCode::Esc => {
                app.tools_filter.clear();
                app.filter_active = false;
                app.clamp_tools_idx();
            }
            KeyCode::Enter => {
                app.filter_active = false;
            }
            KeyCode::Backspace => {
                app.tools_filter.pop();
                app.clamp_tools_idx();
            }
            KeyCode::Down => app.move_down(),
            KeyCode::Up => app.move_up(),
            KeyCode::Char(c) if !mods.contains(KeyModifiers::CONTROL) => {
                app.tools_filter.push(c);
                app.tools_idx = 0;
                app.inspector_scroll = 0;
            }
            _ => {}
        }
        return;
    }

    if code == KeyCode::Char('d') && mods.contains(KeyModifiers::CONTROL) {
        app.scroll_inspector_down(5);
        return;
    }
    if code == KeyCode::Char('u') && mods.contains(KeyModifiers::CONTROL) {
        app.scroll_inspector_up(5);
        return;
    }

    match code {
        KeyCode::Esc => {
            if app.tab == Tab::Tools && !app.tools_filter.is_empty() {
                app.tools_filter.clear();
                app.clamp_tools_idx();
            } else {
                app.should_quit = true;
            }
        }
        KeyCode::Char('q') => app.should_quit = true,
        KeyCode::Char('?') => app.show_help = true,
        KeyCode::Char('1') => app.set_tab(Tab::Network),
        KeyCode::Char('2') => app.set_tab(Tab::Hardware),
        KeyCode::Char('3') => app.set_tab(Tab::Machines),
        KeyCode::Char('4') => app.set_tab(Tab::Safety),
        KeyCode::Char('5') => app.set_tab(Tab::Tools),
        KeyCode::Char('6') => app.set_tab(Tab::Themes),
        KeyCode::Tab | KeyCode::Right | KeyCode::Char('l') => app.set_tab(app.tab.next()),
        KeyCode::BackTab | KeyCode::Left | KeyCode::Char('h') => app.set_tab(app.tab.prev()),
        KeyCode::Down | KeyCode::Char('j') => app.move_down(),
        KeyCode::Up | KeyCode::Char('k') => app.move_up(),
        KeyCode::Char('J') | KeyCode::PageDown => app.scroll_inspector_down(3),
        KeyCode::Char('K') | KeyCode::PageUp => app.scroll_inspector_up(3),
        KeyCode::Char('m') => {
            app.mask_ips = !app.mask_ips;
            app.status_msg = Some(if app.mask_ips {
                "Privacy mask: ON (IPs & skill docs hidden)".to_string()
            } else {
                "Privacy mask: OFF".to_string()
            });
        }
        KeyCode::Char('[') if app.tab == Tab::Machines => {
            app.prev_machine_doc_page();
        }
        KeyCode::Char(']') if app.tab == Tab::Machines => {
            app.next_machine_doc_page();
        }
        KeyCode::Char('/') if app.tab == Tab::Tools => {
            app.filter_active = true;
        }
        KeyCode::Char('r') => {
            if !app.refreshing {
                app.status_msg = Some("Refreshing state...".to_string());
                jobs.refresh(app, Some("Refreshed host state.".into()));
            }
        }
        _ if app.refreshing => {}
        KeyCode::Char('s') if app.tab == Tab::Safety => {
            app.pending_action = Some(PendingAction::RunCommand {
                label: "dotfiles sync".to_string(),
                prog: current_dotfiles_exe(),
                args: vec!["sync".to_string()],
                pause: PauseMode::Always,
            });
        }
        KeyCode::Char('u') if app.tab == Tab::Safety => {
            app.pending_action = Some(PendingAction::RunCommand {
                label: "dotfiles update".to_string(),
                prog: current_dotfiles_exe(),
                args: vec!["update".to_string()],
                pause: PauseMode::Always,
            });
        }
        KeyCode::Char('d') if app.tab == Tab::Safety => {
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
        KeyCode::Char('c') if app.tab == Tab::Safety => {
            app.pending_action = Some(PendingAction::RunCommand {
                label: "dotfiles check".to_string(),
                prog: "mise".to_string(),
                args: vec!["run".to_string(), "check".to_string()],
                pause: PauseMode::Always,
            });
        }
        KeyCode::Enter | KeyCode::Char('x') if app.tab == Tab::Safety => {
            let helper = home_dir().join(".local/libexec/dotfiles/agent-jail");
            app.pending_action = Some(PendingAction::RunCommand {
                label: "agent-jail --agent none --dry-run".to_string(),
                prog: helper.to_string_lossy().into_owned(),
                args: vec![
                    "--agent".to_string(),
                    "none".to_string(),
                    "--dry-run".to_string(),
                    "--".to_string(),
                    "true".to_string(),
                ],
                pause: PauseMode::Always,
            });
        }
        KeyCode::Enter if app.tab == Tab::Themes => {
            if let Some(item) = app.themes.get(app.theme_idx) {
                let helper = home_dir().join(".local/libexec/dotfiles/theme");
                app.pending_action = Some(PendingAction::RunCommand {
                    label: format!("theme {}", item.slug),
                    prog: helper.to_string_lossy().into_owned(),
                    args: vec![item.slug.clone()],
                    pause: PauseMode::Never,
                });
            }
        }
        KeyCode::Char('p') if app.tab == Tab::Themes => {
            if let Some(item) = app.themes.get(app.theme_idx) {
                let helper = home_dir().join(".local/libexec/dotfiles/theme");
                app.pending_action = Some(PendingAction::RunCommand {
                    label: format!("theme --dry-run {}", item.slug),
                    prog: helper.to_string_lossy().into_owned(),
                    args: vec!["--dry-run".to_string(), item.slug.clone()],
                    pause: PauseMode::Always,
                });
            }
        }
        KeyCode::Enter | KeyCode::Char('x') if app.tab == Tab::Tools => {
            if let Some(ToolItemKind::Agent(agent)) = app.selected_tool_item() {
                let helper = home_dir().join(".local/libexec/dotfiles/agent-jail");
                app.pending_action = Some(PendingAction::RunCommand {
                    label: format!("agent-jail --wrap {agent} --dry-run"),
                    prog: helper.to_string_lossy().into_owned(),
                    args: vec![
                        "--wrap".to_string(),
                        agent.to_string(),
                        "--dry-run".to_string(),
                    ],
                    pause: PauseMode::Always,
                });
            }
        }
        KeyCode::Char('S') if app.tab == Tab::Tools => {
            let helper = home_dir().join(".local/libexec/dotfiles/dotfiles-reconcile");
            app.pending_action = Some(PendingAction::RunCommand {
                label: "agent skills".to_string(),
                prog: helper.to_string_lossy().into_owned(),
                args: vec!["skills".to_string()],
                pause: PauseMode::Always,
            });
        }
        KeyCode::Char('u') if app.tab == Tab::Tools => {
            if !app.upgrade_probe_in_flight {
                app.request_upgrade_probe = true;
            }
        }
        KeyCode::Char('U') if app.tab == Tab::Tools => {
            let (label, args) = match app.selected_tool_item() {
                Some(ToolItemKind::Toolchain(idx))
                    if app.toolchain_rows.get(idx).is_some() =>
                {
                    let row = &app.toolchain_rows[idx];
                    let target = format!("{}:{}", row.layer, row.id);
                    (
                        format!("dotfiles upgrade {target}"),
                        vec!["upgrade".to_string(), target],
                    )
                }
                _ => (
                    "dotfiles upgrade -i".to_string(),
                    vec!["upgrade".to_string(), "-i".to_string()],
                ),
            };
            app.pending_action = Some(PendingAction::RunCommand {
                label,
                prog: current_dotfiles_exe(),
                args,
                pause: PauseMode::Always,
            });
        }
        KeyCode::Char('f') if app.tab == Tab::Tools => {
            let helper = home_dir().join(".local/libexec/dotfiles/dotfiles-fetch");
            app.pending_action = Some(PendingAction::RunCommand {
                label: "dotfiles fetch sync".to_string(),
                prog: helper.to_string_lossy().into_owned(),
                args: vec!["sync".to_string()],
                pause: PauseMode::Always,
            });
        }
        KeyCode::Char(' ') | KeyCode::Enter | KeyCode::Char('t') if app.tab == Tab::Network => {
            activate_network_item_in_tui(app, jobs);
        }
        KeyCode::Char('R') if app.tab == Tab::Network => {
            restart_network_item_in_tui(app, jobs);
        }
        KeyCode::Char('s') if app.tab == Tab::Network => {
            if app.snapshot.herdr.dev_selected
                && (!app.snapshot.herdr.declared.is_empty() || app.selected_herdr_entry().is_some())
            {
                app.pending_action = Some(PendingAction::RunCommand {
                    label: "dotfiles network herdr sync".to_string(),
                    prog: current_dotfiles_exe(),
                    args: vec![
                        "network".to_string(),
                        "herdr".to_string(),
                        "sync".to_string(),
                    ],
                    pause: PauseMode::Always,
                });
            }
        }
        KeyCode::Char('p') if app.tab == Tab::Network => {
            if app.selected_herdr_entry().is_some() {
                jobs.probe_herdr(app);
            } else {
                app.status_msg = Some("Probing network peers...".to_string());
                jobs.probe_network(app);
            }
        }
        KeyCode::Char('x') if app.tab == Tab::Network => {
            if let Some(entry) = app.selected_herdr_entry()
                && let Some(id) = entry.profile_id.clone()
            {
                let name = entry.name.clone();
                app.pending_action = Some(PendingAction::RunCommand {
                    label: format!("dotfiles network herdr remove {name}"),
                    prog: current_dotfiles_exe(),
                    args: vec![
                        "network".to_string(),
                        "herdr".to_string(),
                        "remove".to_string(),
                        id,
                    ],
                    pause: PauseMode::Always,
                });
            } else {
                clean_mux_in_tui(app, jobs);
            }
        }
        KeyCode::Char('v') if app.tab == Tab::Network => {
            app.topology_view = app.topology_view.toggle();
            app.status_msg = Some(match app.topology_view {
                crate::tui::app::TopologyView::Layered => {
                    "Topology view: global layered".to_string()
                }
                crate::tui::app::TopologyView::Local => "Topology view: local routes".to_string(),
            });
        }
        KeyCode::Char('e') if app.tab == Tab::Network => {
            edit_network_config_in_tui(app, jobs);
        }
        KeyCode::Char(' ') | KeyCode::Enter | KeyCode::Char('t') if app.tab == Tab::Hardware => {
            activate_hardware_control_in_tui(app, jobs);
        }
        KeyCode::Char('R') if app.tab == Tab::Hardware => {
            reload_hardware_control_in_tui(app, jobs);
        }
        KeyCode::Char('e') if app.tab == Tab::Hardware => {
            edit_hardware_config_in_tui(app);
        }
        KeyCode::Char('a') if app.tab == Tab::Hardware => {
            app.pending_action = Some(PendingAction::RunCommand {
                label: "dotfiles sync".to_string(),
                prog: current_dotfiles_exe(),
                args: vec!["sync".to_string()],
                pause: PauseMode::Always,
            });
        }
        KeyCode::Char('e') if app.tab == Tab::Machines => {
            edit_machine_doc_in_tui(app);
        }
        _ => {}
    }
}

fn edit_machine_doc_in_tui(app: &mut App) {
    let Some(page) = app.active_machine_doc_page() else {
        app.status_msg = Some("No local skill doc available to edit for this machine.".to_string());
        return;
    };
    let editor = env::var("EDITOR")
        .ok()
        .filter(|v| !v.trim().is_empty())
        .unwrap_or_else(|| "vi".to_string());
    app.pending_action = Some(PendingAction::RunCommand {
        label: format!("{editor} ~/{} (run `chezmoi re-add` to persist)", page.rel_path),
        prog: editor,
        args: vec![page.abs_path.to_string_lossy().into_owned()],
        pause: PauseMode::Never,
    });
}

fn activate_herdr_entry_in_tui(
    app: &mut App,
    jobs: &mut Jobs,
) {
    let Some(entry) = app.selected_herdr_entry().cloned() else {
        return;
    };
    if !entry.saved {
        app.pending_action = Some(PendingAction::RunCommand {
            label: format!("dotfiles network herdr add {}", entry.target),
            prog: current_dotfiles_exe(),
            args: vec![
                "network".to_string(),
                "herdr".to_string(),
                "add".to_string(),
                entry.target.clone(),
                "--label".to_string(),
                entry.name.clone(),
            ],
            pause: PauseMode::Always,
        });
        return;
    }

    let Some(profile_id) = entry.profile_id else {
        return;
    };
    let enable = !entry.enabled;
    let name = entry.name;
    app.status_msg = Some(format!(
        "{} Herdr machine '{}'...",
        if enable { "Enabling" } else { "Disabling" },
        name
    ));
    jobs.change(app, move || {
        match herdr::set_machine_enabled(&profile_id, enable) {
            Ok(()) => format!(
                "Herdr machine '{}': {}",
                name,
                if enable { "enabled" } else { "disabled" }
            ),
            Err(err) => format!(
                "Failed to {} Herdr machine '{}': {err}",
                if enable { "enable" } else { "disable" },
                name
            ),
        }
    });
}

fn activate_network_item_in_tui(
    app: &mut App,
    jobs: &mut Jobs,
) {
    let Some(item) = app.network_items.get(app.network_idx).cloned() else {
        return;
    };
    match item {
        NetworkItemKind::HerdrFederation(_) => {
            activate_herdr_entry_in_tui(app, jobs);
        }
        NetworkItemKind::LocalHost | NetworkItemKind::Peer(_) => {
            app.status_msg = Some("Probing network peers...".to_string());
            jobs.probe_network(app);
        }
        NetworkItemKind::Tunnel => {
            let Some(ts) = &app.snapshot.network.tunnel else {
                return;
            };
            let targets: Vec<String> = ts.entries.iter().map(|e| e.target.clone()).collect();
            if targets.is_empty() {
                app.status_msg = Some("No reverse SSH tunnel targets configured.".to_string());
                return;
            }
            let any_running = ts
                .entries
                .iter()
                .any(|e| network::tunnel_is_running_or_retrying(&e.service_state));
            let enable = !any_running;
            app.status_msg = Some(if enable {
                format!("Starting reverse SSH tunnel(s): {}...", targets.join(", "))
            } else {
                format!("Stopping reverse SSH tunnel(s): {}...", targets.join(", "))
            });
            jobs.change(app, move || {
                let ok = matches!(network::set_tunnel_targets(&targets, enable), Ok(true));
                if ok {
                    format!(
                        "Reverse SSH tunnel(s) ({}): {}",
                        targets.join(", "),
                        if enable { "ON" } else { "OFF" }
                    )
                } else {
                    format!(
                        "Failed to {} reverse SSH tunnel(s): {}",
                        if enable { "start" } else { "stop" },
                        targets.join(", ")
                    )
                }
            });
        }
        NetworkItemKind::Vpn => {
            let Some(vs) = &app.snapshot.network.vpn else {
                return;
            };
            let targets: Vec<String> = vs.entries.iter().map(|e| e.id.clone()).collect();
            if targets.is_empty() {
                app.status_msg = Some("No campus VPN profiles configured.".to_string());
                return;
            }
            let any_active = vs.entries.iter().any(|e| {
                matches!(e.state.as_str(), "on" | "standby" | "connecting" | "stalled")
            });
            if any_active {
                let catalog = app
                    .snapshot
                    .data
                    .as_ref()
                    .map(|d| d.vpns.clone())
                    .unwrap_or_default();
                let display = if vs.entries.len() == 1 && !vs.entries[0].name.is_empty() {
                    vs.entries[0].name.clone()
                } else {
                    format!("campus VPN ({})", targets.join(", "))
                };
                app.status_msg = Some(format!("Disconnecting {display}..."));
                jobs.change(app, move || {
                    let ok = crate::vpn::set_vpn_targets_off(&targets, &catalog);
                    if ok {
                        format!("{display}: OFF")
                    } else {
                        format!("Failed to disconnect {display}")
                    }
                });
            } else {
                let exe = current_dotfiles_exe();
                let mut args = vec!["network".to_string(), "vpn".to_string(), "on".to_string()];
                let target_id = targets[0].clone();
                args.push(target_id.clone());
                app.pending_action = Some(PendingAction::RunCommand {
                    label: format!("dotfiles network vpn on {target_id}"),
                    prog: exe,
                    args,
                    pause: PauseMode::OnError,
                });
            }
        }
        NetworkItemKind::Wg => {
            let Some(wg) = &app.snapshot.network.wg else {
                return;
            };
            let wg_name = app.snapshot.network.wg_name().to_owned();
            if wg.state == "uninitialized" {
                app.status_msg = Some(format!(
                    "{wg_name} uninitialized: run `dotfiles network wg bootstrap` on an initiator host."
                ));
                return;
            }
            let enable = !(wg.active
                || wg.enabled
                || matches!(wg.service_state.as_str(), "activating" | "reloading"));
            app.status_msg = Some(if enable {
                format!("Enabling {wg_name}...")
            } else {
                format!("Disabling {wg_name}...")
            });
            jobs.change(app, move || {
                match crate::wg::set_wg_inline(enable) {
                    Ok(title) => {
                        if !enable {
                            format!("{wg_name}: OFF (fallback active)")
                        } else if title.contains("standby") {
                            format!("{wg_name}: STANDBY (armed for campus)")
                        } else {
                            format!("{wg_name}: ON")
                        }
                    }
                    Err(err) => format!("Failed to toggle {wg_name}: {err:#}"),
                }
            });
        }
        NetworkItemKind::Alma => {
            let Some(alma) = &app.snapshot.network.alma else {
                return;
            };
            let display = crate::alma::ALMA_DISPLAY_NAME;
            if !alma.binary_present {
                app.status_msg = Some(format!(
                    "{display} not installed: run `dotfiles fetch sync` first."
                ));
                return;
            }
            let enable = !(alma.active
                || matches!(alma.service_state.as_str(), "activating" | "reloading"));
            let machine = app.snapshot.network.machine.clone();
            app.status_msg = Some(if enable {
                format!("Starting {display}...")
            } else {
                format!("Stopping {display}...")
            });
            jobs.change(app, move || {
                match crate::alma::set_alma_inline(&machine, enable) {
                    Ok(done) => done,
                    Err(err) => format!("Failed to toggle {display}: {err:#}"),
                }
            });
        }
    }
}

fn restart_network_item_in_tui(
    app: &mut App,
    jobs: &mut Jobs,
) {
    let Some(item) = app.network_items.get(app.network_idx).cloned() else {
        return;
    };
    match item {
        NetworkItemKind::Tunnel => {
            let Some(ts) = &app.snapshot.network.tunnel else {
                return;
            };
            let targets: Vec<String> = ts.entries.iter().map(|e| e.target.clone()).collect();
            if targets.is_empty() {
                app.status_msg = Some("No reverse SSH tunnel targets configured.".to_string());
                return;
            }
            app.status_msg = Some(format!(
                "Restarting reverse SSH tunnel(s): {}...",
                targets.join(", ")
            ));
            jobs.change(app, move || {
                let ok = matches!(network::restart_tunnel_targets(&targets), Ok(true));
                if ok {
                    format!("Restarted reverse SSH tunnel(s): {}.", targets.join(", "))
                } else {
                    format!("Failed to restart reverse SSH tunnel(s): {}.", targets.join(", "))
                }
            });
        }
        NetworkItemKind::Wg => {
            let wg_name = app.snapshot.network.wg_name().to_owned();
            app.status_msg = Some(format!("Restarting {wg_name}..."));
            jobs.change(app, move || {
                match crate::wg::restart_wg_inline() {
                    Ok(_) => format!("Restarted {wg_name}."),
                    Err(err) => format!("Failed to restart {wg_name}: {err:#}"),
                }
            });
        }
        NetworkItemKind::Alma => {
            let display = crate::alma::ALMA_DISPLAY_NAME;
            app.status_msg = Some(format!("Restarting {display}..."));
            jobs.change(app, move || {
                match crate::alma::restart_alma_inline() {
                    Ok(()) => format!("Restarted {display}."),
                    Err(err) => format!("Failed to restart {display}: {err:#}"),
                }
            });
        }
        NetworkItemKind::HerdrFederation(_) => {
            if let Some(entry) = app.selected_herdr_entry()
                && let Some(id) = entry.profile_id.clone()
            {
                let name = entry.name.clone();
                app.pending_action = Some(PendingAction::RunCommand {
                    label: format!("dotfiles network herdr reconnect {name}"),
                    prog: current_dotfiles_exe(),
                    args: vec![
                        "network".to_string(),
                        "herdr".to_string(),
                        "reconnect".to_string(),
                        id,
                    ],
                    pause: PauseMode::Always,
                });
            }
        }
        NetworkItemKind::LocalHost | NetworkItemKind::Vpn | NetworkItemKind::Peer(_) => {
            app.last_rate_at = None;
            jobs.probe_network(app);
            app.status_msg = Some("Refreshing network telemetry...".to_string());
        }
    }
}

fn clean_mux_in_tui(app: &mut App, jobs: &mut Jobs) {
    // Capture the exact selection before starting work. Only an explicitly selected peer
    // may have a live session closed; bulk cleanup is always stale-only.
    let selected = match app.network_items.get(app.network_idx) {
        Some(NetworkItemKind::Peer(name)) => Some(name.clone()),
        _ => None,
    };
    let targets: Vec<_> = app.snapshot.network.peers.iter()
        .filter(|peer| selected.as_ref().is_none_or(|name| name == &peer.name))
        .filter_map(|peer| Some((peer.name.clone(), peer.alias.clone(), peer.control_path.clone()?)))
        .collect();
    if let Some(name) = &selected && targets.is_empty() {
        app.status_msg = Some(format!("No SSH ControlPath configured for {name}."));
        return;
    }
    app.status_msg = Some("Checking SSH mux sockets...".into());
    jobs.run(app, move || {
        let mut cleaned = Vec::new();
        let mut states = Vec::new();
        for (name, alias, path) in targets {
            let result = network::clean_mux_socket(&alias, &path, selected.is_some());
            let state = network::inspect_control_socket(&alias, &path);
            states.push((name.clone(), state));
            if selected.is_some() {
                let message = match result {
                    MuxCleanResult::Closed => format!("Closed SSH mux master for {name}."),
                    MuxCleanResult::RemovedStale => format!("Removed stale SSH mux socket for {name}."),
                    MuxCleanResult::NotPresent => format!("No SSH mux socket present for {name}."),
                    MuxCleanResult::SkippedAlive => format!("Kept active SSH mux for {name}."),
                    MuxCleanResult::Failed => format!("Failed to clean SSH mux socket for {name}."),
                };
                return Update::Mux(states, message);
            }
            if result == MuxCleanResult::RemovedStale {
                cleaned.push(name);
            }
        }
        let message = if cleaned.is_empty() {
            "No stale SSH mux sockets found.".to_string()
        } else {
            format!("Removed stale SSH mux socket(s): {}.", cleaned.join(", "))
        };
        Update::Mux(states, message)
    });
}

fn edit_network_config_in_tui(app: &mut App, jobs: &mut Jobs) {
    let Some(item) = app.network_items.get(app.network_idx) else {
        return;
    };
    let cfg_src = match item {
        NetworkItemKind::Vpn => {
            let source_root = app
                .snapshot
                .report
                .checks
                .chezmoi
                .source_path
                .as_deref()
                .map(PathBuf::from)
                .unwrap_or_else(|| home_dir().join(".local/share/chezmoi"));
            source_root.join(".chezmoidata/vpns.toml")
        }
        NetworkItemKind::Alma => {
            jobs.run(app, || match crate::alma::ensure_relay_url_file_for_edit() {
                Ok(path) => Update::Foreground(edit_config(path)),
                Err(err) => Update::Message(format!("Failed to prepare Alma relay URL file: {err:#}")),
            });
            return;
        }
        _ => {
            app.status_msg = Some("No editable plaintext config file for this network item.".to_string());
            return;
        }
    };
    app.pending_action = Some(edit_config(cfg_src));
}

fn edit_config(cfg_src: PathBuf) -> PendingAction {
    let editor = env::var("EDITOR")
        .ok()
        .filter(|v| !v.trim().is_empty())
        .unwrap_or_else(|| "vi".to_string());
    PendingAction::RunCommand {
        label: format!("{editor} {}", cfg_src.display()),
        prog: editor,
        args: vec![cfg_src.to_string_lossy().into_owned()],
        pause: PauseMode::Never,
    }
}

fn activate_hardware_control_in_tui(app: &mut App, jobs: &mut Jobs) {
    let Some(&kind) = app.hardware_controls.get(app.hardware_idx) else {
        app.status_msg = Some("No hardware controls on this profile.".to_string());
        return;
    };
    match kind {
        HardwareControlKind::Keymap => toggle_keymap_in_tui(app, jobs),
        HardwareControlKind::Dgpu => {
            let Some(dgpu) = &app.snapshot.host.dgpu else {
                return;
            };
            if !dgpu.helper_present {
                app.status_msg = Some(
                    "dgpu-display helper missing — press 'a' to run `dotfiles sync`.".to_string(),
                );
                return;
            }
            let target = if dgpu.setting == "off" { "on" } else { "off" };
            app.pending_action = Some(PendingAction::RunCommand {
                label: format!("dotfiles hardware dgpu {target}"),
                prog: host::DGPU_HELPER_PATH.to_string(),
                args: vec![target.to_string()],
                pause: PauseMode::Always,
            });
        }
        HardwareControlKind::Battery => {
            let Some(bat) = &app.snapshot.host.battery else {
                return;
            };
            if !bat.available {
                app.status_msg = Some("BAT0/charge_types not available on this host.".to_string());
                return;
            }
            let target_full = bat.persistent_mode != "full";
            let script = if target_full {
                format!(
                    "mkdir -p /var/lib/dotfiles && touch {} && echo Standard > {}",
                    host::BATTERY_FULL_MARKER,
                    host::BATTERY_CHARGE_TYPES_PATH
                )
            } else {
                format!(
                    "rm -f {} && echo Long_Life > {}",
                    host::BATTERY_FULL_MARKER,
                    host::BATTERY_CHARGE_TYPES_PATH
                )
            };
            app.pending_action = Some(PendingAction::RunCommand {
                label: format!(
                    "dotfiles hardware battery {}",
                    if target_full { "full" } else { "limit" }
                ),
                prog: "sudo".to_string(),
                args: vec!["sh".to_string(), "-c".to_string(), script],
                pause: PauseMode::Never,
            });
        }
        HardwareControlKind::Refresh => {
            let target_on = app
                .snapshot
                .host
                .refresh
                .as_ref()
                .map(|r| !r.active)
                .unwrap_or(true);
            refresh_hardware(app, jobs, move || {
                if !matches!(host::set_refresh_inline(target_on), Ok(true)) {
                    "Failed to toggle refresh-rate-on-power.service.".into()
                } else if target_on {
                    "Refresh service: ON (60 Hz on battery)".into()
                } else {
                    "Refresh service: OFF".into()
                }
            });
        }
        HardwareControlKind::Logid => {
            app.pending_action = Some(PendingAction::RunCommand {
                label: format!("sudo systemctl restart {}", host::LOGID_UNIT),
                prog: "sudo".to_string(),
                args: vec![
                    "systemctl".to_string(),
                    "restart".to_string(),
                    host::LOGID_UNIT.to_string(),
                ],
                pause: PauseMode::Never,
            });
        }
    }
}

fn reload_hardware_control_in_tui(app: &mut App, jobs: &mut Jobs) {
    let Some(&kind) = app.hardware_controls.get(app.hardware_idx) else {
        return;
    };
    match kind {
        HardwareControlKind::Keymap => reload_keymap_in_tui(app, jobs),
        HardwareControlKind::Refresh => {
            refresh_hardware(app, jobs, || {
                if matches!(host::restart_refresh_inline(), Ok(true)) {
                    "Restarted refresh-rate-on-power.service.".into()
                } else {
                    "Failed to restart refresh-rate-on-power.service.".into()
                }
            });
        }
        HardwareControlKind::Logid => {
            app.pending_action = Some(PendingAction::RunCommand {
                label: format!("sudo systemctl restart {}", host::LOGID_UNIT),
                prog: "sudo".to_string(),
                args: vec![
                    "systemctl".to_string(),
                    "restart".to_string(),
                    host::LOGID_UNIT.to_string(),
                ],
                pause: PauseMode::Never,
            });
        }
        HardwareControlKind::Dgpu | HardwareControlKind::Battery => {
            refresh_hardware(app, jobs, || "Refreshed hardware telemetry.".into());
        }
    }
}

fn edit_hardware_config_in_tui(app: &mut App) {
    let Some(&kind) = app.hardware_controls.get(app.hardware_idx) else {
        return;
    };
    let rel = match kind {
        HardwareControlKind::Keymap => "system/desktop/etc/keyd/default.conf",
        HardwareControlKind::Logid => "system/desktop/etc/logid.cfg",
        _ => {
            app.status_msg = Some("No editable config file for this control.".to_string());
            return;
        }
    };
    let source_root = app
        .snapshot
        .report
        .checks
        .chezmoi
        .source_path
        .as_deref()
        .map(PathBuf::from)
        .unwrap_or_else(|| home_dir().join(".local/share/chezmoi"));
    let cfg_src = source_root.join(rel);
    app.pending_action = Some(edit_config(cfg_src));
}

fn toggle_keymap_in_tui(app: &mut App, jobs: &mut Jobs) {
    if !app.snapshot.host.keymap.installed {
        app.status_msg = Some(
            "keyd is not installed — press 'a' to run `dotfiles sync`.".to_string(),
        );
        return;
    }
    let target_on = !app.snapshot.host.keymap.active;
    if target_on && !app.snapshot.host.keymap.config_present {
        app.status_msg = Some(format!(
            "{} missing — press 'a' to run `dotfiles sync`.",
            keymap::KEYD_CONFIG_PATH
        ));
        return;
    }

    let verb = if target_on { "start" } else { "stop" };
    manage_keymap(app, jobs, verb);
}

fn reload_keymap_in_tui(app: &mut App, jobs: &mut Jobs) {
    if !app.snapshot.host.keymap.installed {
        app.status_msg = Some(
            "keyd is not installed — press 'a' to run `dotfiles sync`.".to_string(),
        );
        return;
    }
    if !app.snapshot.host.keymap.active {
        app.status_msg =
            Some("keyd is currently off — press Space/t to enable it first.".to_string());
        return;
    }
    manage_keymap(app, jobs, "restart");
}

fn refresh_hardware(app: &mut App, jobs: &mut Jobs, work: impl FnOnce() -> String + Send + 'static) {
    let bundles = app.snapshot.report.checks.chezmoi.bundles.clone();
    jobs.run(app, move || {
        let message = work();
        Update::Hardware(Box::new(host::collect_report(&bundles)), message)
    });
}

fn manage_keymap(app: &mut App, jobs: &mut Jobs, verb: &'static str) {
    let mut report = app.snapshot.host.clone();
    jobs.run(app, move || {
        if !matches!(keymap::try_manage_unit_passwordless(verb), Ok(true)) {
            // Interactive elevation still runs in the foreground, after leaving raw mode.
            return Update::Foreground(PendingAction::RunCommand {
                label: format!("sudo systemctl {verb} {}", keymap::KEYD_UNIT),
                prog: "sudo".into(),
                args: vec!["systemctl".into(), verb.into(), keymap::KEYD_UNIT.into()],
                pause: PauseMode::Never,
            });
        }
        report.keymap = keymap::collect_report();
        let message = if verb == "restart" {
            format!("Reloaded {}.", keymap::KEYD_CONFIG_PATH)
        } else {
            keymap::notify_state(verb == "start");
            if verb == "start" {
                "Keymap: ON (HHKB remap active)".into()
            } else {
                "Keymap: OFF (standard keyboard)".into()
            }
        };
        Update::Hardware(Box::new(report), message)
    });
}

fn execute_action(action: PendingAction) -> String {
    match action {
        PendingAction::RunCommand {
            label,
            prog,
            args,
            pause,
        } => {
            let u = crate::ui::Ui::stdout();
            u.print_step(&label, None);
            println!();
            let status = Command::new(&prog).args(&args).status();
            let ok = matches!(&status, Ok(st) if st.success());
            let summary = match status {
                Ok(st) if st.success() => format!("Completed: {label}"),
                Ok(st) => format!("Failed (exit {}): {label}", st.code().unwrap_or(1)),
                Err(err) => format!("Error running {label}: {err}"),
            };
            let should_pause = match pause {
                PauseMode::Always => true,
                PauseMode::OnError => !ok,
                PauseMode::Never => false,
            };
            if should_pause {
                print!(
                    "\n  {}  {}",
                    u.dim(&summary),
                    u.cyan("Press Enter to return to TUI...")
                );
                let _ = io::stdout().flush();
                let mut line = String::new();
                let _ = io::stdin().lock().read_line(&mut line);
            }
            summary
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::network::ProbeUpdate;
    use app::UpgradeProbeUpdate;

    #[test]
    fn safety_shortcuts_schedule_update_sync_jail_and_ctrl_u_scrolls() {
        let mut app = App::new(build_bootstrap_snapshot());
        app.set_tab(Tab::Safety);
        app.inspector_scroll = 5;
        let mut jobs = Jobs::default();

        handle_key(
            &mut app,
            KeyCode::Char('u'),
            KeyModifiers::CONTROL,
            &mut jobs,
        );
        assert_eq!(app.inspector_scroll, 0);
        assert!(app.pending_action.is_none());

        handle_key(
            &mut app,
            KeyCode::Char('u'),
            KeyModifiers::NONE,
            &mut jobs,
        );
        match app.pending_action.take() {
            Some(PendingAction::RunCommand {
                label,
                args,
                pause,
                ..
            }) => {
                assert_eq!(label, "dotfiles update");
                assert_eq!(args, vec!["update".to_string()]);
                assert_eq!(pause, PauseMode::Always);
            }
            other => panic!("expected dotfiles update action, got {other:?}"),
        }

        handle_key(
            &mut app,
            KeyCode::Char('s'),
            KeyModifiers::NONE,
            &mut jobs,
        );
        match app.pending_action.take() {
            Some(PendingAction::RunCommand {
                label,
                args,
                pause,
                ..
            }) => {
                assert_eq!(label, "dotfiles sync");
                assert_eq!(args, vec!["sync".to_string()]);
                assert_eq!(pause, PauseMode::Always);
            }
            other => panic!("expected dotfiles sync action, got {other:?}"),
        }

        handle_key(
            &mut app,
            KeyCode::Char('x'),
            KeyModifiers::NONE,
            &mut jobs,
        );
        match app.pending_action.take() {
            Some(PendingAction::RunCommand {
                label,
                args,
                pause,
                ..
            }) => {
                assert!(label.contains("agent-jail"), "{label}");
                assert_eq!(
                    args,
                    vec![
                        "--agent".to_string(),
                        "none".to_string(),
                        "--dry-run".to_string(),
                        "--".to_string(),
                        "true".to_string(),
                    ]
                );
                assert_eq!(pause, PauseMode::Always);
            }
            other => panic!("expected agent-jail dry-run action, got {other:?}"),
        }
    }

    #[test]
    fn vpn_needs_auth_enter_pauses_only_on_error_and_probe_clears_stale_fields() {
        let mut snap = build_bootstrap_snapshot();
        snap.network.vpn = Some(crate::vpn::VpnStatusReport {
            template_present: true,
            openconnect_plugin: true,
            browser: Some("/usr/bin/google-chrome".to_string()),
            entries: vec![crate::vpn::VpnEntry {
                id: "um".to_string(),
                name: "University of Macau".to_string(),
                provider: "ivanti-nc".to_string(),
                portal: "https://sslvpn.um.edu.mo".to_string(),
                unit: "vpn@um.service".to_string(),
                state: "on".to_string(),
                nm_state: Some("activated".to_string()),
                service_state: "active".to_string(),
                address: Some("161.64.28.123/32".to_string()),
                rtt_ms: Some(72),
                transport: Some("esp".to_string()),
                credentials_hint: true,
                detail: None,
            }],
        });

        let mut app = App::new(snap);
        app.set_tab(Tab::Network);
        app.apply_probe_update(ProbeUpdate {
            rtts: std::collections::BTreeMap::new(),
            mux_states: std::collections::BTreeMap::new(),
            mosh_by_peer: std::collections::BTreeMap::new(),
            vpn_rtt_ms: None,
            vpn_state: Some("needs-auth".to_string()),
            vpn_transport: None,
            vpn_detail: Some("Duo interactive approval required".to_string()),
            vpn_service_state: Some("inactive".to_string()),
            vpn_address: None,
            wg_active: None,
            alma: None,
        });

        let entry = &app.snapshot.network.vpn.as_ref().unwrap().entries[0];
        assert_eq!(entry.state, "needs-auth");
        assert_eq!(entry.transport, None);
        assert_eq!(entry.rtt_ms, None);
        assert_eq!(entry.address, None);
        assert_eq!(entry.service_state, "inactive");
        assert_eq!(
            entry.detail.as_deref(),
            Some("Duo interactive approval required")
        );

        let vpn_pos = app
            .network_items
            .iter()
            .position(|k| matches!(k, NetworkItemKind::Vpn))
            .expect("vpn item present");
        app.network_idx = vpn_pos;
        let mut jobs = Jobs::default();
        handle_key(
            &mut app,
            KeyCode::Enter,
            KeyModifiers::NONE,
            &mut jobs,
        );
        match app.pending_action.take() {
            Some(PendingAction::RunCommand {
                label,
                args,
                pause,
                ..
            }) => {
                assert_eq!(label, "dotfiles network vpn on um");
                assert_eq!(
                    args,
                    vec![
                        "network".to_string(),
                        "vpn".to_string(),
                        "on".to_string(),
                        "um".to_string()
                    ]
                );
                assert_eq!(pause, PauseMode::OnError);
            }
            other => panic!("expected vpn on action, got {other:?}"),
        }
    }

    #[test]
    fn network_tab_groups_connections_above_hosts_with_semantic_names_and_dynamic_footer() {
        use ratatui::Terminal;
        use ratatui::backend::TestBackend;

        let render_text = |app: &mut App, w: u16, h: u16| -> String {
            let backend = TestBackend::new(w, h);
            let mut terminal = Terminal::new(backend).expect("test terminal");
            terminal.draw(|f| ui::render(f, app)).expect("render network tab");
            let buf = terminal.backend().buffer();
            (0..h)
                .map(|y| (0..w).map(|x| buf[(x, y)].symbol()).collect::<String>())
                .collect::<Vec<_>>()
                .join("\n")
        };


        let mut snap = build_bootstrap_snapshot();
        snap.network.machine = "laptop".to_string();
        snap.network.wg_connection_name = "IMRL Mesh".to_string();
        snap.network.underlay.mode = "vpn".to_string();
        snap.network.vpn = Some(crate::vpn::VpnStatusReport {
            template_present: true,
            openconnect_plugin: true,
            browser: Some("/usr/bin/google-chrome".to_string()),
            entries: vec![crate::vpn::VpnEntry {
                id: "um".to_string(),
                name: "University of Macau".to_string(),
                provider: "ivanti-nc".to_string(),
                portal: "https://sslvpn.um.edu.mo".to_string(),
                unit: "vpn@um.service".to_string(),
                state: "on".to_string(),
                nm_state: Some("activated".to_string()),
                service_state: "active".to_string(),
                address: Some("161.64.28.123/32".to_string()),
                rtt_ms: Some(12),
                transport: Some("esp".to_string()),
                credentials_hint: true,
                detail: None,
            }],
        });
        assert_eq!(network::semantic_route_label(&snap.network, "wg0"), "imrl mesh");
        assert_eq!(network::semantic_route_label(&snap.network, "vpn0"), "um vpn");
        snap.network.wg = Some(crate::wg::WgStatusReport {
            machine: "laptop".to_string(),
            role: Some("initiator".to_string()),
            backend: "nm-wireguard".to_string(),
            state: "on".to_string(),
            active: true,
            enabled: true,
            service_state: "active".to_string(),
            unit_present: false,
            sing_box: None,
            key_present: true,
            topology_present: true,
            address: Some("100.64.0.3/32".to_string()),
            mtu: Some(1280),
            dropin_present: true,
            dropin_stale: false,
            route: Some("kernel wg0".to_string()),
            hub_reachable: Some(true),
            rtt_ms: Some(4),
            linger: None,
            detail: None,
        });
        snap.network.tunnel = None;
        snap.network.alma = None;
        snap.herdr.dev_selected = false;
        snap.network.peers = vec![
            network::PeerStatus {
                name: "workstation".to_string(),
                alias: "workstation".to_string(),
                hostname: "100.64.0.2".to_string(),
                port: 22,
                proxy_jump: None,
                route_kind: "wg0".to_string(),
                route_detail: "wg0 via imrl".to_string(),
                fallback_alias: Some("workstation-imrl".to_string()),
                wg_address: Some("100.64.0.2".to_string()),
                probe_ip: Some("100.64.0.2".to_string()),
                is_campus: true,
                rtt_ms: Some(5.2),
                control_path: Some("/tmp/cm-ws".to_string()),
                mux_state: network::MuxState::Alive { pid: Some(4242) },
                mosh_pids: Vec::new(),
            },
            network::PeerStatus {
                name: "imrl".to_string(),
                alias: "imrl".to_string(),
                hostname: "10.0.0.1".to_string(),
                port: 22,
                proxy_jump: None,
                route_kind: "vpn0".to_string(),
                route_detail: "vpn0".to_string(),
                fallback_alias: None,
                wg_address: Some("100.64.0.1".to_string()),
                probe_ip: Some("10.0.0.1".to_string()),
                is_campus: true,
                rtt_ms: Some(3.1),
                control_path: None,
                mux_state: network::MuxState::None,
                mosh_pids: Vec::new(),
            },
        ];

        let mut app = App::new(snap);
        app.set_tab(Tab::Network);
        assert_eq!(
            app.network_items,
            vec![
                NetworkItemKind::Vpn,
                NetworkItemKind::Wg,
                NetworkItemKind::LocalHost,
                NetworkItemKind::Peer("workstation".to_string()),
                NetworkItemKind::Peer("imrl".to_string()),
            ]
        );
        assert_eq!(app.network_idx, 0);

        // Selected: Vpn (University of Macau)
        let vpn_screen = render_text(&mut app, 110, 34);
        let conn_pos = vpn_screen.find("CONNECTIONS").expect("CONNECTIONS header");
        let um_pos = vpn_screen.find("University of Macau").expect("University of Macau row");
        let mesh_pos = vpn_screen.find("IMRL Mesh").expect("IMRL Mesh row");
        let hosts_pos = vpn_screen.find("HOSTS").expect("HOSTS header");
        let local_pos = vpn_screen.find("this host").expect("local host row");
        assert!(conn_pos < um_pos && um_pos < mesh_pos && mesh_pos < hosts_pos && hosts_pos < local_pos);
        assert!(vpn_screen.contains("ssl vpn · connected"), "{vpn_screen}");
        assert!(vpn_screen.contains("wireguard · active"), "{vpn_screen}");
        assert!(vpn_screen.contains("imrl mesh"), "{vpn_screen}");
        assert!(vpn_screen.contains("UNIVERSITY OF MACAU"), "{vpn_screen}");
        let vpn_footer = vpn_screen.lines().last().unwrap_or("");
        assert!(vpn_footer.contains("Space") && vpn_footer.contains("toggle"), "{vpn_footer}");
        assert!(vpn_footer.contains("edit"), "{vpn_footer}");
        assert!(!vpn_footer.contains("probe"), "{vpn_footer}");

        // Selected: Wg (IMRL Mesh)
        app.network_idx = 1;
        let wg_screen = render_text(&mut app, 110, 34);
        assert!(wg_screen.contains("IMRL MESH"), "{wg_screen}");
        let wg_footer = wg_screen.lines().last().unwrap_or("");
        assert!(wg_footer.contains("toggle") && wg_footer.contains("restart"), "{wg_footer}");

        // Selected: LocalHost (laptop)
        app.network_idx = 2;
        let local_screen = render_text(&mut app, 110, 34);
        assert!(local_screen.contains("LOCAL INTERFACES"), "{local_screen}");
        let local_footer = local_screen.lines().last().unwrap_or("");
        assert!(local_footer.contains("probe"), "{local_footer}");
        assert!(!local_footer.contains("toggle"), "{local_footer}");

        // Selected: Peer (workstation with active ssh mux)
        app.network_idx = 3;
        let peer_screen = render_text(&mut app, 110, 34);
        assert!(peer_screen.contains("PEER TELEMETRY"), "{peer_screen}");
        let peer_footer = peer_screen.lines().last().unwrap_or("");
        assert!(peer_footer.contains("probe") && peer_footer.contains("reset ssh"), "{peer_footer}");

        // Host with no connections omits empty CONNECTIONS section.
        let mut host_only_snap = build_bootstrap_snapshot();
        host_only_snap.network.machine = "vps".to_string();
        host_only_snap.network.vpn = None;
        host_only_snap.network.wg = None;
        host_only_snap.network.tunnel = None;
        host_only_snap.network.alma = None;
        host_only_snap.network.peers = Vec::new();
        host_only_snap.herdr.dev_selected = false;
        let mut host_only_app = App::new(host_only_snap);
        host_only_app.set_tab(Tab::Network);
        assert_eq!(host_only_app.network_items, vec![NetworkItemKind::LocalHost]);
        let host_only_screen = render_text(&mut host_only_app, 110, 34);
        assert!(host_only_screen.contains("HOSTS"), "{host_only_screen}");
        assert!(!host_only_screen.contains("CONNECTIONS"), "{host_only_screen}");
    }

    #[test]
    fn network_tab_renders_alma_connection_sixth_topology_node_and_masks_relay_url() {
        use ratatui::Terminal;
        use ratatui::backend::TestBackend;

        let render_text = |app: &mut App, w: u16, h: u16| -> String {
            let backend = TestBackend::new(w, h);
            let mut terminal = Terminal::new(backend).expect("test terminal");
            terminal.draw(|f| ui::render(f, app)).expect("render alma tab");
            let buf = terminal.backend().buffer();
            (0..h)
                .map(|y| (0..w).map(|x| buf[(x, y)].symbol()).collect::<String>())
                .collect::<Vec<_>>()
                .join("\n")
        };

        let mut snap = build_bootstrap_snapshot();
        snap.network.machine = "workstation".to_string();
        snap.network.vpn = None;
        snap.network.wg = None;
        snap.network.tunnel = None;
        snap.network.peers = Vec::new();
        snap.herdr.dev_selected = false;
        snap.network.alma = Some(crate::alma::AlmaStatusReport {
            configured: true,
            role: "always-on".to_string(),
            state: "on".to_string(),
            active: true,
            enabled: true,
            service_state: "active".to_string(),
            unit_present: true,
            sandbox_present: true,
            binary_present: true,
            port: crate::alma::ALMA_DEFAULT_PORT,
            local_listening: true,
            health_ok: true,
            paired: Some(true),
            herdr_socket_present: true,
            linger: Some("yes".to_string()),
            relay_url: Some("https://relay.secret.example.com/private/path".to_string()),
            rtt_ms: Some(38.0),
            clients: vec![crate::alma::AlmaClientDevice {
                name: "Demo's iPhone".to_string(),
                platform: "ios".to_string(),
                connected: true,
                transport: Some("relay".to_string()),
                host: Some("workstation".to_string()),
            }],
            providers: vec![
                crate::alma::AlmaProviderSummary {
                    machine: "workstation".to_string(),
                    role: "always-on".to_string(),
                    is_local: true,
                    state: "on".to_string(),
                    active: true,
                    herdr_socket_present: true,
                    relay_url: Some("https://relay.secret.example.com/private/path".to_string()),
                    clients: vec![crate::alma::AlmaClientDevice {
                        name: "Demo's iPhone".to_string(),
                        platform: "ios".to_string(),
                        connected: true,
                        transport: Some("relay".to_string()),
                        host: Some("workstation".to_string()),
                    }],
                },
                crate::alma::AlmaProviderSummary {
                    machine: "laptop".to_string(),
                    role: "on-demand".to_string(),
                    is_local: false,
                    state: "unknown".to_string(),
                    active: false,
                    herdr_socket_present: false,
                    relay_url: None,
                    clients: Vec::new(),
                },
            ],
            detail: None,
        });

        let mut app = App::new(snap);
        app.set_tab(Tab::Network);
        assert_eq!(
            app.network_items,
            vec![NetworkItemKind::Alma, NetworkItemKind::LocalHost]
        );
        app.network_idx = 0;

        let screen = render_text(&mut app, 110, 42);
        assert!(screen.contains("NETWORK TOPOLOGY · GLOBAL"), "{screen}");
        assert!(screen.contains("[v] local routes"), "{screen}");
        assert!(screen.contains("CONNECTIONS"), "{screen}");
        assert!(screen.contains("Alma Relay"), "{screen}");
        assert!(screen.contains("alma relay"), "{screen}");
        assert!(!screen.contains("┼ relay ▼"), "{screen}");
        assert!(screen.contains("Demo's iPhone"), "{screen}");
        assert!(screen.contains("ALMA MOBILE RELAY"), "{screen}");
        assert!(screen.contains("Service Providers (Fleet)"), "{screen}");
        assert!(screen.contains("Paired & Connected Clients"), "{screen}");
        assert!(screen.contains("https://relay.secret.example.com/private/path"), "{screen}");
        let footer = screen.lines().last().unwrap_or("");
        assert!(
            footer.contains("toggle")
                && footer.contains("restart")
                && footer.contains("relay url")
                && footer.contains("view"),
            "{footer}"
        );

        // Toggle 'v' switches from Global Layered (Plan B) to Local Routes (Plan A) and back.
        let mut jobs = Jobs::default();
        handle_key(
            &mut app,
            KeyCode::Char('v'),
            KeyModifiers::NONE,
            &mut jobs,
        );
        assert_eq!(app.topology_view, crate::tui::app::TopologyView::Local);
        let local_screen = render_text(&mut app, 110, 42);
        assert!(local_screen.contains("NETWORK TOPOLOGY · LOCAL"), "{local_screen}");
        assert!(local_screen.contains("[v] global map"), "{local_screen}");
        assert!(local_screen.contains("workstation"), "{local_screen}");
        assert!(local_screen.contains("alma relay"), "{local_screen}");
        assert!(local_screen.contains("Demo's iPhone"), "{local_screen}");
        assert!(local_screen.contains("egress:"), "{local_screen}");

        // Narrow (78 cols) width renders cleanly in both Local and Global views without panic.
        let narrow_local = render_text(&mut app, 82, 24);
        assert!(narrow_local.contains("NETWORK TOPOLOGY · LOCAL"), "{narrow_local}");

        app.mask_ips = true;
        let masked_local = render_text(&mut app, 110, 42);
        assert!(masked_local.contains("NETWORK TOPOLOGY · LOCAL · MASKED"), "{masked_local}");
        assert!(!masked_local.contains("Demo's iPhone"), "{masked_local}");
        assert!(masked_local.contains("iPhone #1"), "{masked_local}");

        handle_key(
            &mut app,
            KeyCode::Char('v'),
            KeyModifiers::NONE,
            &mut jobs,
        );
        assert_eq!(app.topology_view, crate::tui::app::TopologyView::Layered);
        let masked_screen = render_text(&mut app, 110, 42);
        assert!(masked_screen.contains("NETWORK TOPOLOGY · GLOBAL · MASKED"), "{masked_screen}");
        assert!(!masked_screen.contains("relay.secret.example.com"), "{masked_screen}");
        assert!(!masked_screen.contains("/private/path"), "{masked_screen}");
        assert!(!masked_screen.contains("Demo's iPhone"), "{masked_screen}");
        assert!(masked_screen.contains("https://***.com/*"), "{masked_screen}");
        assert!(masked_screen.contains("iPhone #1"), "{masked_screen}");

        // When local workstation is off and remote laptop is serving multibyte + multi-client devices,
        // wide topology (both Global & Local), compact topology, and left list stay consistent.
        app.mask_ips = false;
        let lap_alma = app.snapshot.network.alma.as_mut().unwrap();
        lap_alma.state = "off".to_string();
        lap_alma.active = false;
        lap_alma.providers[0].state = "off".to_string();
        lap_alma.providers[0].active = false;
        lap_alma.providers[0].clients.clear();
        lap_alma.providers[1].state = "on".to_string();
        lap_alma.providers[1].active = true;
        let remote_clients = vec![
            crate::alma::AlmaClientDevice {
                name: "测试的 iPhone".to_string(),
                platform: "ios".to_string(),
                connected: true,
                transport: Some("relay".to_string()),
                host: Some("laptop".to_string()),
            },
            crate::alma::AlmaClientDevice {
                name: "Lab iPad".to_string(),
                platform: "ios".to_string(),
                connected: true,
                transport: Some("relay".to_string()),
                host: Some("laptop".to_string()),
            },
        ];
        lap_alma.providers[1].clients = remote_clients.clone();
        lap_alma.clients = remote_clients;

        let lap_screen = render_text(&mut app, 110, 42);
        assert!(lap_screen.contains("alma relay"), "{lap_screen}");
        assert!(lap_screen.contains("lap:on"), "{lap_screen}");
        assert!(lap_screen.contains("local off · lap"), "{lap_screen}");
        assert!(lap_screen.contains("+1"), "{lap_screen}");
        assert!(lap_screen.contains("╰"), "{lap_screen}");

        app.topology_view = crate::tui::app::TopologyView::Local;
        let lap_local_screen = render_text(&mut app, 110, 42);
        assert!(lap_local_screen.contains("alma via laptop"), "{lap_local_screen}");
        app.topology_view = crate::tui::app::TopologyView::Layered;

        let compact_screen = render_text(&mut app, 70, 16);
        assert!(compact_screen.contains("alma relay"), "{compact_screen}");

        // When local workstation is in standby and remote laptop serves a connected client,
        // the left list reflects active remote fleet state instead of "paired (idle)".
        let standby_alma = app.snapshot.network.alma.as_mut().unwrap();
        standby_alma.state = "standby".to_string();
        standby_alma.active = true;
        standby_alma.providers[0].state = "standby".to_string();
        standby_alma.providers[0].active = true;
        let standby_screen = render_text(&mut app, 110, 42);
        assert!(standby_screen.contains("lap:on"), "{standby_screen}");
        assert!(standby_screen.contains("local idle · lap"), "{standby_screen}");
        assert!(!standby_screen.contains("paired (idle)"), "{standby_screen}");
    }

    #[test]
    fn network_tab_groups_herdr_federation_between_connections_and_hosts_with_actions() {
        use crate::herdr::{
            HerdrLocalHealth, HerdrProbeUpdate, SavedHerdrMachine, build_federation_entries,
        };
        use ratatui::Terminal;
        use ratatui::backend::TestBackend;
        use std::collections::BTreeMap;

        let render_text = |app: &mut App, w: u16, h: u16| -> String {
            let backend = TestBackend::new(w, h);
            let mut terminal = Terminal::new(backend).expect("test terminal");
            terminal
                .draw(|f| ui::render(f, app))
                .expect("render network tab");
            let buf = terminal.backend().buffer();
            (0..h)
                .map(|y| (0..w).map(|x| buf[(x, y)].symbol()).collect::<String>())
                .collect::<Vec<_>>()
                .join("\n")
        };

        let declared = vec!["workstation".to_string(), "imrl".to_string()];
        let saved = vec![
            SavedHerdrMachine {
                id: "ssh:workstation".to_string(),
                label: "workstation".to_string(),
                target: "workstation".to_string(),
                session: "default".to_string(),
                enabled: true,
                selected: true,
            },
            SavedHerdrMachine {
                id: "ssh:ws-alt".to_string(),
                label: "workstation-imrl".to_string(),
                target: "workstation-imrl".to_string(),
                session: "default".to_string(),
                enabled: false,
                selected: false,
            },
        ];

        let make_test_data = || -> crate::model::ChezmoiData {
            let mut machines = BTreeMap::new();
            machines.insert(
                "laptop".to_string(),
                crate::model::MachineSpec {
                    description: "Test laptop".to_string(),
                    bundles: vec!["core".to_string(), "dev".to_string()],
                    herdr_machines: vec!["workstation".to_string(), "imrl".to_string()],
                    ..Default::default()
                },
            );
            machines.insert(
                "workstation".to_string(),
                crate::model::MachineSpec {
                    description: "Test workstation".to_string(),
                    bundles: vec!["core".to_string(), "dev".to_string()],
                    herdr_machines: vec!["imrl".to_string()],
                    ..Default::default()
                },
            );
            machines.insert(
                "imrl".to_string(),
                crate::model::MachineSpec {
                    description: "Test lab server".to_string(),
                    bundles: vec!["core".to_string(), "dev".to_string()],
                    ..Default::default()
                },
            );
            crate::model::ChezmoiData {
                machine: "laptop".to_string(),
                theme: "rose-pine".to_string(),
                machines,
                ..Default::default()
            }
        };

        let mut snap = build_bootstrap_snapshot();
        snap.data = Some(make_test_data());
        snap.network.vpn = None;
        snap.network.wg = None;
        snap.network.tunnel = None;
        snap.network.alma = None;
        snap.herdr.dev_selected = false;
        snap.network.peers = Vec::new();
        snap.herdr.machine = "laptop".to_string();
        snap.herdr.dev_selected = true;
        snap.herdr.declared = declared.clone();
        snap.herdr.health = HerdrLocalHealth {
            installed: true,
            binary: Some("/usr/local/bin/herdr".to_string()),
            local_bin_symlink_ok: true,
            local_bin_target: Some(
                "../share/mise/installs/github-herdrdev-herdr/latest/herdr".to_string(),
            ),
            plugin_linked: true,
            plugin_enabled: true,
            plugin_scrollback_overlay: true,
            plugin_version: Some("0.2.0".to_string()),
            stale_env_bin: None,
            list_error: None,
        };
        snap.herdr.entries = build_federation_entries(&declared, &saved, &[]);

        let mut app = App::new(snap);
        assert_eq!(app.tab, Tab::Network);
        assert_eq!(app.network_idx, 0);
        assert_eq!(
            app.network_items[0],
            NetworkItemKind::HerdrFederation("saved:ssh:workstation".to_string())
        );
        assert_eq!(
            app.network_items[1],
            NetworkItemKind::HerdrFederation("declared:imrl".to_string())
        );
        assert_eq!(
            app.network_items[2],
            NetworkItemKind::HerdrFederation("saved:ssh:ws-alt".to_string())
        );
        assert_eq!(app.network_items[3], NetworkItemKind::LocalHost);

        let saved_screen = render_text(&mut app, 110, 34);
        let fed_pos = saved_screen
            .find("HERDR FEDERATION")
            .expect("HERDR FEDERATION header");
        let hosts_pos = saved_screen.find("HOSTS").expect("HOSTS header");
        assert!(fed_pos < hosts_pos, "{saved_screen}");
        assert!(saved_screen.contains("HERDR · WORKSTATION"), "{saved_screen}");
        let saved_footer = saved_screen.lines().last().unwrap_or("");
        assert!(
            saved_footer.contains("disable")
                && saved_footer.contains("probe")
                && saved_footer.contains("reconnect")
                && saved_footer.contains("remove"),
            "{saved_footer}"
        );

        let mut probes = BTreeMap::new();
        probes.insert("ssh:workstation".to_string(), ("ready".to_string(), None));
        app.apply_herdr_probe_update(HerdrProbeUpdate {
            probes,
            error: None,
        });
        let probed_screen = render_text(&mut app, 110, 34);
        assert!(probed_screen.contains("ready"), "{probed_screen}");

        // R -> reconnect, x -> remove, s -> sync (under `network herdr`)
        let mut jobs = Jobs::default();
        handle_key(
            &mut app,
            KeyCode::Char('R'),
            KeyModifiers::SHIFT,
            &mut jobs,
        );
        match app.pending_action.take() {
            Some(PendingAction::RunCommand { args, .. }) => {
                assert_eq!(
                    args,
                    vec!["network", "herdr", "reconnect", "ssh:workstation"]
                );
            }
            other => panic!("expected reconnect action, got {other:?}"),
        }
        handle_key(
            &mut app,
            KeyCode::Char('x'),
            KeyModifiers::NONE,
            &mut jobs,
        );
        match app.pending_action.take() {
            Some(PendingAction::RunCommand { args, .. }) => {
                assert_eq!(args, vec!["network", "herdr", "remove", "ssh:workstation"]);
            }
            other => panic!("expected remove action, got {other:?}"),
        }

        // Declared but not added row (imrl): Space -> dotfiles network herdr add imrl --label imrl
        app.network_idx = 1;
        let missing_screen = render_text(&mut app, 110, 34);
        assert!(missing_screen.contains("not added"), "{missing_screen}");
        let missing_footer = missing_screen.lines().last().unwrap_or("");
        assert!(
            missing_footer.contains("add") && missing_footer.contains("sync"),
            "{missing_footer}"
        );
        handle_key(
            &mut app,
            KeyCode::Char(' '),
            KeyModifiers::NONE,
            &mut jobs,
        );
        match app.pending_action.take() {
            Some(PendingAction::RunCommand { args, .. }) => {
                assert_eq!(
                    args,
                    vec!["network", "herdr", "add", "imrl", "--label", "imrl"]
                );
            }
            other => panic!("expected add action, got {other:?}"),
        }

        handle_key(
            &mut app,
            KeyCode::Char('s'),
            KeyModifiers::NONE,
            &mut jobs,
        );
        match app.pending_action.take() {
            Some(PendingAction::RunCommand { args, .. }) => {
                assert_eq!(args, vec!["network", "herdr", "sync"]);
            }
            other => panic!("expected sync action, got {other:?}"),
        }

        // Non-dev host omits HERDR FEDERATION section on Network tab.
        let mut non_dev_snap = build_bootstrap_snapshot();
        non_dev_snap.data = Some(make_test_data());
        non_dev_snap.herdr.dev_selected = false;
        let mut non_dev_app = App::new(non_dev_snap);
        let non_dev_screen = render_text(&mut non_dev_app, 110, 34);
        assert!(!non_dev_screen.contains("HERDR FEDERATION"), "{non_dev_screen}");
        assert!(non_dev_screen.contains("HOSTS"), "{non_dev_screen}");
    }

    #[test]
    fn machines_tab_renders_inline_skill_docs_switches_subpages_and_respects_privacy_mask() {
        use crate::tui::docs::{MachineDocAvailability, MachineDocPage};
        use ratatui::Terminal;
        use ratatui::backend::TestBackend;
        use std::collections::BTreeMap;
        use std::time::{SystemTime, UNIX_EPOCH};

        let render_text = |app: &mut App, w: u16, h: u16| -> String {
            let backend = TestBackend::new(w, h);
            let mut terminal = Terminal::new(backend).expect("test terminal");
            terminal
                .draw(|f| ui::render(f, app))
                .expect("render machines tab");
            let buf = terminal.backend().buffer();
            (0..h)
                .map(|y| (0..w).map(|x| buf[(x, y)].symbol()).collect::<String>())
                .collect::<Vec<_>>()
                .join("\n")
        };

        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("time")
            .as_nanos();
        let tmp = std::env::temp_dir().join(format!("dotfiles-tui-machines-{nanos}"));
        std::fs::create_dir_all(&tmp).expect("mkdir");
        let main_doc = tmp.join("workstation.md");
        let storage_doc = tmp.join("workstation-storage.md");
        std::fs::write(&main_doc, "# Workstation Overview\n\n- **GPU**: `RTX 4080`\n").unwrap();
        std::fs::write(&storage_doc, "# Storage Layout\n\n- Primary NVMe root\n").unwrap();

        let mut machines = BTreeMap::new();
        machines.insert(
            "workstation".to_string(),
            crate::model::MachineSpec {
                description: "IMRL desktop".to_string(),
                bundles: vec!["core".to_string(), "dev".to_string()],
                sudo: true,
                manage_system: true,
                docs: ".agents/skills/machines/references/workstation.md".to_string(),
                ..Default::default()
            },
        );
        machines.insert(
            "container".to_string(),
            crate::model::MachineSpec {
                description: "Ephemeral CI container".to_string(),
                bundles: vec!["core".to_string()],
                is_virtual: true,
                ..Default::default()
            },
        );

        let mut snap = build_bootstrap_snapshot();
        snap.report.checks.chezmoi.machine = Some("workstation".to_string());
        snap.data = Some(crate::model::ChezmoiData {
            machine: "workstation".to_string(),
            theme: "rose-pine".to_string(),
            machines,
            ..Default::default()
        });

        let mut app = App::new(snap);
        for path in [&main_doc, &storage_doc] {
            app.machine_doc_cache.insert(path.clone(), Ok(std::fs::read_to_string(path).unwrap()));
        }
        app.machine_docs.insert(
            "workstation".to_string(),
            MachineDocAvailability::Available(vec![
                MachineDocPage {
                    slug: "overview".to_string(),
                    label: "Overview".to_string(),
                    rel_path: ".agents/skills/machines/references/workstation.md".to_string(),
                    abs_path: main_doc.clone(),
                },
                MachineDocPage {
                    slug: "storage".to_string(),
                    label: "Storage".to_string(),
                    rel_path: ".agents/skills/machines/references/workstation-storage.md"
                        .to_string(),
                    abs_path: storage_doc.clone(),
                },
            ]),
        );
        app.set_tab(Tab::Machines);

        let screen = render_text(&mut app, 120, 34);
        assert!(screen.contains("MANAGED HOSTS"), "{screen}");
        assert!(screen.contains("VIRTUAL PROFILES"), "{screen}");
        assert!(!screen.contains("HERDR FEDERATION"), "{screen}");
        assert!(screen.contains("Workstation Overview"), "{screen}");
        assert!(screen.contains("RTX 4080"), "{screen}");
        assert!(screen.contains("Overview") && screen.contains("Storage"), "{screen}");

        // `]` switches to Storage sub-page; `e` schedules $EDITOR for Storage doc.
        let mut jobs = Jobs::default();
        handle_key(
            &mut app,
            KeyCode::Char(']'),
            KeyModifiers::NONE,
            &mut jobs,
        );
        assert_eq!(app.machine_doc_tab_idx, 1);
        let storage_screen = render_text(&mut app, 120, 34);
        assert!(storage_screen.contains("Storage Layout"), "{storage_screen}");
        assert!(storage_screen.contains("Primary NVMe root"), "{storage_screen}");

        handle_key(
            &mut app,
            KeyCode::Char('e'),
            KeyModifiers::NONE,
            &mut jobs,
        );
        match app.pending_action.take() {
            Some(PendingAction::RunCommand { label, args, .. }) => {
                assert!(label.contains("chezmoi re-add"), "{label}");
                assert_eq!(args, vec![storage_doc.to_string_lossy().into_owned()]);
            }
            other => panic!("expected editor action, got {other:?}"),
        }

        // Global `m` hides encrypted skill doc body.
        handle_key(
            &mut app,
            KeyCode::Char('m'),
            KeyModifiers::NONE,
            &mut jobs,
        );
        assert!(app.mask_ips);
        let masked_screen = render_text(&mut app, 120, 34);
        assert!(masked_screen.contains("Privacy mode is ON"), "{masked_screen}");
        assert!(!masked_screen.contains("Primary NVMe root"), "{masked_screen}");

        // Shared network docs item at bottom of Machines tab switches sub-pages cleanly.
        let net_doc = tmp.join("network.md");
        let proxy_doc = tmp.join("network-proxy.md");
        std::fs::write(&net_doc, "# Shared Routes\n\n- Alma relay overview\n").unwrap();
        std::fs::write(&proxy_doc, "# Shared Proxy\n\n- sbc ai-only route\n").unwrap();
        app.mask_ips = false;
        for path in [&net_doc, &proxy_doc] {
            app.machine_doc_cache.insert(path.clone(), Ok(std::fs::read_to_string(path).unwrap()));
        }
        app.shared_network_docs = MachineDocAvailability::Available(vec![
            MachineDocPage {
                slug: "network".to_string(),
                label: "Routes & Mesh".to_string(),
                rel_path: ".agents/skills/machines/references/network.md".to_string(),
                abs_path: net_doc,
            },
            MachineDocPage {
                slug: "proxy".to_string(),
                label: "Proxy".to_string(),
                rel_path: ".agents/skills/machines/references/network-proxy.md".to_string(),
                abs_path: proxy_doc,
            },
        ]);
        app.machine_idx = app.machine_entries.len() - 1;
        app.machine_doc_tab_idx = 0;
        let shared_screen = render_text(&mut app, 120, 34);
        assert!(shared_screen.contains("SHARED DOCS"), "{shared_screen}");
        assert!(shared_screen.contains("SHARED · NETWORK DOCS"), "{shared_screen}");
        assert!(shared_screen.contains("Alma relay overview"), "{shared_screen}");
        handle_key(
            &mut app,
            KeyCode::Char(']'),
            KeyModifiers::NONE,
            &mut jobs,
        );
        let shared_proxy_screen = render_text(&mut app, 120, 34);
        assert!(shared_proxy_screen.contains("sbc ai-only route"), "{shared_proxy_screen}");

        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn tools_tab_merges_agents_and_toolchain_with_unified_filter_and_dynamic_footer() {
        use ratatui::Terminal;
        use ratatui::backend::TestBackend;

        let render_text = |app: &mut App, w: u16, h: u16| -> String {
            let backend = TestBackend::new(w, h);
            let mut terminal = Terminal::new(backend).expect("test terminal");
            terminal
                .draw(|f| ui::render(f, app))
                .expect("render tools tab");
            let buf = terminal.backend().buffer();
            (0..h)
                .map(|y| (0..w).map(|x| buf[(x, y)].symbol()).collect::<String>())
                .collect::<Vec<_>>()
                .join("\n")
        };

        let mut snap = build_bootstrap_snapshot();
        snap.report.checks.toolchain.selected_mise_tools =
            vec!["ripgrep".to_string(), "fd".to_string()];
        let mut app = App::new(snap);
        app.set_tab(Tab::Tools);

        // Top item is Agent ("claude"), followed by remaining agents, then Toolchain rows.
        assert_eq!(app.selected_tool_item(), Some(ToolItemKind::Agent("claude")));
        let agent_screen = render_text(&mut app, 110, 34);
        let ag_pos = agent_screen.find("AGENTS").expect("AGENTS header");
        let tc_pos = agent_screen.find("TOOLCHAIN").expect("TOOLCHAIN header");
        assert!(ag_pos < tc_pos, "{agent_screen}");
        assert!(agent_screen.contains("AGENT · CLAUDE"), "{agent_screen}");
        let agent_footer = agent_screen.lines().last().unwrap_or("");
        assert!(
            agent_footer.contains("jail dry-run") && agent_footer.contains("skills"),
            "{agent_footer}"
        );

        // Move to first Toolchain item ("ripgrep").
        app.tools_idx = 4;
        assert_eq!(app.selected_tool_item(), Some(ToolItemKind::Toolchain(0)));
        let tc_screen = render_text(&mut app, 110, 34);
        assert!(tc_screen.contains("PACKAGE DETAIL"), "{tc_screen}");
        assert!(tc_screen.contains("ripgrep"), "{tc_screen}");
        let tc_footer = tc_screen.lines().last().unwrap_or("");
        assert!(
            tc_footer.contains("upgrade")
                && tc_footer.contains("probe all")
                && tc_footer.contains("fetch sync"),
            "{tc_footer}"
        );

        // Applying an async upgrade probe paints live badges and enables `outdated` filtering.
        app.apply_upgrade_probe_update(UpgradeProbeUpdate {
            items: vec![crate::upgrade::Item {
                key: "mise:ripgrep".to_string(),
                layer: "mise".to_string(),
                id: "ripgrep".to_string(),
                old: Some("14.1.0".to_string()),
                new: Some("14.1.1".to_string()),
                status: "available".to_string(),
                bump: Some("patch".to_string()),
                size_bytes: None,
                published_at: None,
                release_url: None,
                note: None,
                default_selected: true,
                ..Default::default()
            }],
            summary: "1 upgrade(s) available".to_string(),
        });
        let probed_screen = render_text(&mut app, 110, 34);
        assert!(probed_screen.contains("14.1.1"), "{probed_screen}");
        app.tools_filter = "outdated".to_string();
        app.clamp_tools_idx();
        assert_eq!(app.filtered_tool_items(), vec![ToolItemKind::Toolchain(0)]);

        // Clearing badges after a mutating upgrade removes stale indicators and clamps selection.
        app.clear_upgrade_badges();
        assert!(app.filtered_tool_items().is_empty());
        assert_eq!(app.tools_idx, 0);

        // Filter narrows cleanly across both groups.
        app.tools_filter = "ripgrep".to_string();
        app.clamp_tools_idx();
        assert_eq!(app.filtered_tool_items(), vec![ToolItemKind::Toolchain(0)]);
    }
}
