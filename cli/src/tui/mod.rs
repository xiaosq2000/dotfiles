pub mod app;
pub mod theme;
pub mod ui;

use crate::doctor::{build_snapshot, home_dir};
use crate::host;
use crate::keymap;
use crate::model::FullSnapshot;
use crate::tui::app::{AGENT_NAMES, App, HostControlKind, PendingAction, Tab};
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
use std::sync::mpsc;
use std::thread;
use std::time::Duration;

fn current_dotfiles_exe() -> String {
    env::current_exe()
        .ok()
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_else(|| "dotfiles".to_string())
}

fn spawn_refresh() -> mpsc::Receiver<(FullSnapshot, Option<String>)> {
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        let _ = tx.send((build_snapshot(), None));
    });
    rx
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
            return Err(err.into());
        }
        let backend = CrosstermBackend::new(stdout);
        let mut terminal = match Terminal::new(backend) {
            Ok(t) => t,
            Err(err) => {
                let _ = disable_raw_mode();
                let mut out = io::stdout();
                let _ = execute!(out, LeaveAlternateScreen, DisableMouseCapture);
                return Err(err.into());
            }
        };
        terminal.clear()?;
        Ok(Self {
            terminal: Some(terminal),
        })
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
    let initial = build_snapshot();
    let mut app = App::new(initial);
    let mut guard = TerminalGuard::enter()?;
    let mut refresh_rx: Option<mpsc::Receiver<(FullSnapshot, Option<String>)>> = None;

    let result = loop {
        if let Some(rx) = &refresh_rx
            && let Ok((snap, custom_msg)) = rx.try_recv()
        {
            app.update_snapshot(snap);
            app.status_msg = Some(custom_msg.unwrap_or_else(|| "Refreshed host state.".to_string()));
            refresh_rx = None;
        }

        if let Err(err) = guard.terminal_mut().draw(|f| ui::render(f, &mut app)) {
            break Err(err.into());
        }

        if let Some(action) = app.pending_action.take() {
            guard.leave();
            let msg = execute_action(action);
            guard = TerminalGuard::enter()?;
            app.status_msg = Some(msg);
            app.refreshing = true;
            refresh_rx = Some(spawn_refresh());
            continue;
        }

        if app.should_quit {
            break Ok(0);
        }

        if event::poll(Duration::from_millis(80))? {
            match event::read()? {
                Event::Key(key) if key.kind == KeyEventKind::Press => {
                    handle_key(&mut app, key.code, key.modifiers, &mut refresh_rx);
                }
                Event::Mouse(mouse) => {
                    let pos = Position::new(mouse.column, mouse.row);
                    if mouse.kind == MouseEventKind::Down(MouseButton::Left) && mouse.row <= 1 {
                        if let Some(tab) = app.tab_at_column(mouse.column) {
                            app.set_tab(tab);
                        }
                    } else if mouse.kind == MouseEventKind::ScrollDown {
                        if app.inspector_rect.contains(pos) {
                            app.scroll_inspector_down(2);
                        } else {
                            app.move_down();
                        }
                    } else if mouse.kind == MouseEventKind::ScrollUp {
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
    refresh_rx: &mut Option<mpsc::Receiver<(FullSnapshot, Option<String>)>>,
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
                app.toolchain_filter.clear();
                app.filter_active = false;
                app.clamp_toolchain_idx();
            }
            KeyCode::Enter => {
                app.filter_active = false;
            }
            KeyCode::Backspace => {
                app.toolchain_filter.pop();
                app.clamp_toolchain_idx();
            }
            KeyCode::Down => app.move_down(),
            KeyCode::Up => app.move_up(),
            KeyCode::Char(c) if !mods.contains(KeyModifiers::CONTROL) => {
                app.toolchain_filter.push(c);
                app.toolchain_idx = 0;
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
            if app.tab == Tab::Toolchain && !app.toolchain_filter.is_empty() {
                app.toolchain_filter.clear();
                app.clamp_toolchain_idx();
            } else {
                app.should_quit = true;
            }
        }
        KeyCode::Char('q') => app.should_quit = true,
        KeyCode::Char('?') => app.show_help = true,
        KeyCode::Char('1') => app.set_tab(Tab::Overview),
        KeyCode::Char('2') => app.set_tab(Tab::Themes),
        KeyCode::Char('3') => app.set_tab(Tab::Agents),
        KeyCode::Char('4') => app.set_tab(Tab::Toolchain),
        KeyCode::Char('5') => app.set_tab(Tab::Machines),
        KeyCode::Char('6') => app.set_tab(Tab::Host),
        KeyCode::Tab | KeyCode::Right | KeyCode::Char('l') => app.set_tab(app.tab.next()),
        KeyCode::BackTab | KeyCode::Left | KeyCode::Char('h') => app.set_tab(app.tab.prev()),
        KeyCode::Down | KeyCode::Char('j') => app.move_down(),
        KeyCode::Up | KeyCode::Char('k') => app.move_up(),
        KeyCode::Char('J') | KeyCode::PageDown => app.scroll_inspector_down(3),
        KeyCode::Char('K') | KeyCode::PageUp => app.scroll_inspector_up(3),
        KeyCode::Char('/') if app.tab == Tab::Toolchain => {
            app.filter_active = true;
        }
        KeyCode::Char('r') => {
            if !app.refreshing {
                app.refreshing = true;
                app.status_msg = Some("Refreshing host state...".to_string());
                *refresh_rx = Some(spawn_refresh());
            }
        }
        _ if app.refreshing => {}
        KeyCode::Char('s') if app.tab == Tab::Overview => {
            app.pending_action = Some(PendingAction::RunCommand {
                label: "dotfiles sync".to_string(),
                prog: current_dotfiles_exe(),
                args: vec!["sync".to_string()],
                pause: true,
            });
        }
        KeyCode::Char('d') if app.tab == Tab::Overview => {
            app.pending_action = Some(PendingAction::RunCommand {
                label: "chezmoi diff".to_string(),
                prog: "chezmoi".to_string(),
                args: vec!["diff".to_string(), "--exclude".to_string(), "externals".to_string()],
                pause: true,
            });
        }
        KeyCode::Char('c') if app.tab == Tab::Overview => {
            app.pending_action = Some(PendingAction::RunCommand {
                label: "dotfiles check".to_string(),
                prog: "mise".to_string(),
                args: vec!["run".to_string(), "check".to_string()],
                pause: true,
            });
        }
        KeyCode::Enter if app.tab == Tab::Themes => {
            if let Some(item) = app.themes.get(app.theme_idx) {
                let helper = home_dir().join(".local/libexec/dotfiles/theme");
                app.pending_action = Some(PendingAction::RunCommand {
                    label: format!("theme {}", item.slug),
                    prog: helper.to_string_lossy().into_owned(),
                    args: vec![item.slug.clone()],
                    pause: false,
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
                    pause: true,
                });
            }
        }
        KeyCode::Enter | KeyCode::Char('x') if app.tab == Tab::Agents => {
            let agent = AGENT_NAMES[app.agent_idx];
            let helper = home_dir().join(".local/libexec/dotfiles/agent-jail");
            app.pending_action = Some(PendingAction::RunCommand {
                label: format!("agent-jail --wrap {agent} --dry-run"),
                prog: helper.to_string_lossy().into_owned(),
                args: vec![
                    "--wrap".to_string(),
                    agent.to_string(),
                    "--dry-run".to_string(),
                ],
                pause: true,
            });
        }
        KeyCode::Char('S') if app.tab == Tab::Agents => {
            let helper = home_dir().join(".local/libexec/dotfiles/agent-skills.sh");
            app.pending_action = Some(PendingAction::RunCommand {
                label: "agent skills".to_string(),
                prog: helper.to_string_lossy().into_owned(),
                args: vec![],
                pause: true,
            });
        }
        KeyCode::Char('u') if app.tab == Tab::Toolchain => {
            let helper = home_dir().join(".local/libexec/dotfiles/dotfiles-fetch");
            app.pending_action = Some(PendingAction::RunCommand {
                label: "dotfiles fetch outdated".to_string(),
                prog: helper.to_string_lossy().into_owned(),
                args: vec!["outdated".to_string()],
                pause: true,
            });
        }
        KeyCode::Char('U') if app.tab == Tab::Toolchain => {
            let helper = home_dir().join(".local/libexec/dotfiles/upgrade-toolchain.py");
            app.pending_action = Some(PendingAction::RunCommand {
                label: "dotfiles upgrade --dry-run".to_string(),
                prog: helper.to_string_lossy().into_owned(),
                args: vec!["--dry-run".to_string()],
                pause: true,
            });
        }
        KeyCode::Char('f') if app.tab == Tab::Toolchain => {
            let helper = home_dir().join(".local/libexec/dotfiles/dotfiles-fetch");
            app.pending_action = Some(PendingAction::RunCommand {
                label: "dotfiles fetch sync".to_string(),
                prog: helper.to_string_lossy().into_owned(),
                args: vec!["sync".to_string()],
                pause: true,
            });
        }
        KeyCode::Char(' ') | KeyCode::Enter | KeyCode::Char('t') if app.tab == Tab::Host => {
            activate_host_control_in_tui(app, refresh_rx);
        }
        KeyCode::Char('R') if app.tab == Tab::Host => {
            reload_host_control_in_tui(app, refresh_rx);
        }
        KeyCode::Char('m') if app.tab == Tab::Host => {
            toggle_wg_mode_in_tui(app, refresh_rx);
        }
        KeyCode::Char('e') if app.tab == Tab::Host => {
            edit_host_config_in_tui(app);
        }
        KeyCode::Char('a') if app.tab == Tab::Host => {
            app.pending_action = Some(PendingAction::RunCommand {
                label: "dotfiles sync".to_string(),
                prog: current_dotfiles_exe(),
                args: vec!["sync".to_string()],
                pause: true,
            });
        }
        _ => {}
    }
}

fn refresh_host_inline(app: &mut App) {
    let bundles = app.snapshot.report.checks.chezmoi.bundles.clone();
    let (machine, tunnels, vpns, wg_enabled, vpn_catalog) = app
        .snapshot
        .data
        .as_ref()
        .map(|d| {
            let (t, v, w) = d
                .machines
                .get(&d.machine)
                .map(|m| (m.tunnels.clone(), m.vpns.clone(), m.wg))
                .unwrap_or_default();
            (d.machine.clone(), t, v, w, d.vpns.clone())
        })
        .unwrap_or_default();
    app.snapshot.host =
        host::collect_report(&machine, &bundles, &tunnels, &vpns, wg_enabled, &vpn_catalog);
}

fn activate_host_control_in_tui(
    app: &mut App,
    refresh_rx: &mut Option<mpsc::Receiver<(FullSnapshot, Option<String>)>>,
) {
    let Some(&kind) = app.host_controls.get(app.host_idx) else {
        app.status_msg = Some("No host hardware controls on this profile.".to_string());
        return;
    };
    match kind {
        HostControlKind::Keymap => toggle_keymap_in_tui(app),
        HostControlKind::Dgpu => {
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
                label: format!("dotfiles host dgpu {target}"),
                prog: host::DGPU_HELPER_PATH.to_string(),
                args: vec![target.to_string()],
                pause: true,
            });
        }
        HostControlKind::Battery => {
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
                    "dotfiles host battery {}",
                    if target_full { "full" } else { "limit" }
                ),
                prog: "sudo".to_string(),
                args: vec!["sh".to_string(), "-c".to_string(), script],
                pause: false,
            });
        }
        HostControlKind::Refresh => {
            let target_on = app
                .snapshot
                .host
                .refresh
                .as_ref()
                .map(|r| !r.active)
                .unwrap_or(true);
            if matches!(host::set_refresh_inline(target_on), Ok(true)) {
                refresh_host_inline(app);
                app.status_msg = Some(if target_on {
                    "Refresh service: ON (60 Hz on battery)".to_string()
                } else {
                    "Refresh service: OFF".to_string()
                });
            } else {
                app.status_msg = Some("Failed to toggle refresh-rate-on-power.service.".to_string());
            }
        }
        HostControlKind::Tunnel => {
            if app.refreshing {
                return;
            }
            let Some(ts) = &app.snapshot.host.tunnel else {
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
                .any(|e| host::tunnel_is_running_or_retrying(&e.service_state));
            let enable = !any_running;
            app.refreshing = true;
            app.status_msg = Some(if enable {
                format!("Starting reverse SSH tunnel(s): {}...", targets.join(", "))
            } else {
                format!("Stopping reverse SSH tunnel(s): {}...", targets.join(", "))
            });
            let (tx, rx) = mpsc::channel();
            *refresh_rx = Some(rx);
            thread::spawn(move || {
                let ok = matches!(host::set_tunnel_targets(&targets, enable), Ok(true));
                let msg = if ok {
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
                };
                let _ = tx.send((build_snapshot(), Some(msg)));
            });
        }
        HostControlKind::Vpn => {
            if app.refreshing {
                return;
            }
            let Some(vs) = &app.snapshot.host.vpn else {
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
                app.refreshing = true;
                app.status_msg = Some(format!(
                    "Disconnecting campus VPN(s): {}...",
                    targets.join(", ")
                ));
                let (tx, rx) = mpsc::channel();
                *refresh_rx = Some(rx);
                thread::spawn(move || {
                    let ok = crate::vpn::set_vpn_targets_off(&targets, &catalog);
                    let msg = if ok {
                        format!("Campus VPN ({}): OFF", targets.join(", "))
                    } else {
                        format!("Failed to disconnect campus VPN: {}", targets.join(", "))
                    };
                    let _ = tx.send((build_snapshot(), Some(msg)));
                });
            } else {
                let exe = std::env::current_exe()
                    .ok()
                    .map(|p| p.to_string_lossy().into_owned())
                    .unwrap_or_else(|| "dotfiles".to_string());
                let mut args = vec!["host".to_string(), "vpn".to_string(), "on".to_string()];
                let label = if let [only] = targets.as_slice() {
                    args.push(only.clone());
                    format!("dotfiles host vpn on {only}")
                } else {
                    args.push(targets[0].clone());
                    format!("dotfiles host vpn on {}", targets[0])
                };
                app.pending_action = Some(PendingAction::RunCommand {
                    label,
                    prog: exe,
                    args,
                    pause: true,
                });
            }
        }
        HostControlKind::Wg => {
            if app.refreshing {
                return;
            }
            let Some(wg) = &app.snapshot.host.wg else {
                return;
            };
            if wg.state == "uninitialized" {
                app.status_msg = Some(
                    "WireGuard uninitialized: run `dotfiles host wg bootstrap` on laptop."
                        .to_string(),
                );
                return;
            }
            let enable = !(wg.active || matches!(wg.service_state.as_str(), "activating" | "reloading"));
            app.refreshing = true;
            app.status_msg = Some(if enable {
                "Enabling WireGuard mesh (wg.service)...".to_string()
            } else {
                "Disabling WireGuard mesh (wg.service)...".to_string()
            });
            let (tx, rx) = mpsc::channel();
            *refresh_rx = Some(rx);
            thread::spawn(move || {
                let msg = match crate::wg::set_wg_inline(enable) {
                    Ok(_) => {
                        if enable {
                            "WireGuard mesh: ON".to_string()
                        } else {
                            "WireGuard mesh: OFF (fallback active)".to_string()
                        }
                    }
                    Err(err) => format!("Failed to toggle wg.service: {err:#}"),
                };
                let _ = tx.send((build_snapshot(), Some(msg)));
            });
        }
        HostControlKind::Logid => {
            app.pending_action = Some(PendingAction::RunCommand {
                label: format!("sudo systemctl restart {}", host::LOGID_UNIT),
                prog: "sudo".to_string(),
                args: vec![
                    "systemctl".to_string(),
                    "restart".to_string(),
                    host::LOGID_UNIT.to_string(),
                ],
                pause: false,
            });
        }
    }
}

fn reload_host_control_in_tui(
    app: &mut App,
    refresh_rx: &mut Option<mpsc::Receiver<(FullSnapshot, Option<String>)>>,
) {
    let Some(&kind) = app.host_controls.get(app.host_idx) else {
        return;
    };
    match kind {
        HostControlKind::Keymap => reload_keymap_in_tui(app),
        HostControlKind::Refresh => {
            if matches!(host::restart_refresh_inline(), Ok(true)) {
                refresh_host_inline(app);
                app.status_msg = Some("Restarted refresh-rate-on-power.service.".to_string());
            } else {
                app.status_msg = Some("Failed to restart refresh-rate-on-power.service.".to_string());
            }
        }
        HostControlKind::Tunnel => {
            if app.refreshing {
                return;
            }
            let Some(ts) = &app.snapshot.host.tunnel else {
                return;
            };
            let targets: Vec<String> = ts.entries.iter().map(|e| e.target.clone()).collect();
            if targets.is_empty() {
                app.status_msg = Some("No reverse SSH tunnel targets configured.".to_string());
                return;
            }
            app.refreshing = true;
            app.status_msg = Some(format!(
                "Restarting reverse SSH tunnel(s): {}...",
                targets.join(", ")
            ));
            let (tx, rx) = mpsc::channel();
            *refresh_rx = Some(rx);
            thread::spawn(move || {
                let ok = matches!(host::restart_tunnel_targets(&targets), Ok(true));
                let msg = if ok {
                    format!("Restarted reverse SSH tunnel(s): {}.", targets.join(", "))
                } else {
                    format!("Failed to restart reverse SSH tunnel(s): {}.", targets.join(", "))
                };
                let _ = tx.send((build_snapshot(), Some(msg)));
            });
        }
        HostControlKind::Wg => {
            if app.refreshing {
                return;
            }
            app.refreshing = true;
            app.status_msg = Some("Restarting WireGuard mesh (wg.service)...".to_string());
            let (tx, rx) = mpsc::channel();
            *refresh_rx = Some(rx);
            thread::spawn(move || {
                let msg = match crate::wg::restart_wg_inline() {
                    Ok(_) => "Restarted wg.service.".to_string(),
                    Err(err) => format!("Failed to restart wg.service: {err:#}"),
                };
                let _ = tx.send((build_snapshot(), Some(msg)));
            });
        }
        HostControlKind::Logid => {
            app.pending_action = Some(PendingAction::RunCommand {
                label: format!("sudo systemctl restart {}", host::LOGID_UNIT),
                prog: "sudo".to_string(),
                args: vec![
                    "systemctl".to_string(),
                    "restart".to_string(),
                    host::LOGID_UNIT.to_string(),
                ],
                pause: false,
            });
        }
        HostControlKind::Dgpu | HostControlKind::Battery | HostControlKind::Vpn => {
            refresh_host_inline(app);
            app.status_msg = Some("Refreshed host hardware telemetry.".to_string());
        }
    }
}

fn toggle_wg_mode_in_tui(
    app: &mut App,
    refresh_rx: &mut Option<mpsc::Receiver<(FullSnapshot, Option<String>)>>,
) {
    if app.refreshing {
        return;
    }
    if app.host_controls.get(app.host_idx) != Some(&HostControlKind::Wg) {
        return;
    }
    let Some(wg) = &app.snapshot.host.wg else {
        return;
    };
    if wg.role.as_deref() != Some("initiator") {
        app.status_msg = Some(
            "Canary/default mode switching applies on initiator hosts (laptop).".to_string(),
        );
        return;
    }
    let promoting = wg.mode.as_deref() != Some("default");
    app.refreshing = true;
    app.status_msg = Some(if promoting {
        "Verifying dual-path SSH & promoting WireGuard to default...".to_string()
    } else {
        "Switching WireGuard routing mode to canary...".to_string()
    });
    let (tx, rx) = mpsc::channel();
    *refresh_rx = Some(rx);
    thread::spawn(move || {
        let msg = match crate::wg::toggle_wg_mode_inline() {
            Ok(summary) => summary,
            Err(err) => format!("Mode switch failed: {err:#}"),
        };
        let _ = tx.send((build_snapshot(), Some(msg)));
    });
}

fn edit_host_config_in_tui(app: &mut App) {
    let Some(&kind) = app.host_controls.get(app.host_idx) else {
        return;
    };
    let rel = match kind {
        HostControlKind::Keymap => "system/desktop/etc/keyd/default.conf",
        HostControlKind::Vpn => ".chezmoidata/vpns.toml",
        HostControlKind::Logid => "system/desktop/etc/logid.cfg",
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
    let editor = env::var("EDITOR")
        .ok()
        .filter(|v| !v.trim().is_empty())
        .unwrap_or_else(|| "vi".to_string());
    app.pending_action = Some(PendingAction::RunCommand {
        label: format!("{editor} {}", cfg_src.display()),
        prog: editor,
        args: vec![cfg_src.to_string_lossy().into_owned()],
        pause: false,
    });
}

fn toggle_keymap_in_tui(app: &mut App) {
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
    if matches!(keymap::try_manage_unit_passwordless(verb), Ok(true)) {
        app.snapshot.host.keymap = keymap::collect_report();
        keymap::notify_state(target_on);
        app.status_msg = Some(if target_on {
            "Keymap: ON (HHKB remap active)".to_string()
        } else {
            "Keymap: OFF (standard keyboard)".to_string()
        });
    } else {
        app.pending_action = Some(PendingAction::RunCommand {
            label: format!("sudo systemctl {verb} {}", keymap::KEYD_UNIT),
            prog: "sudo".to_string(),
            args: vec![
                "systemctl".to_string(),
                verb.to_string(),
                keymap::KEYD_UNIT.to_string(),
            ],
            pause: false,
        });
    }
}

fn reload_keymap_in_tui(app: &mut App) {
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
    if matches!(keymap::try_manage_unit_passwordless("restart"), Ok(true)) {
        app.snapshot.host.keymap = keymap::collect_report();
        app.status_msg = Some(format!("Reloaded {}.", keymap::KEYD_CONFIG_PATH));
    } else {
        app.pending_action = Some(PendingAction::RunCommand {
            label: format!("sudo systemctl restart {}", keymap::KEYD_UNIT),
            prog: "sudo".to_string(),
            args: vec![
                "systemctl".to_string(),
                "restart".to_string(),
                keymap::KEYD_UNIT.to_string(),
            ],
            pause: false,
        });
    }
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
            let summary = match status {
                Ok(st) if st.success() => format!("Completed: {label}"),
                Ok(st) => format!("Failed (exit {}): {label}", st.code().unwrap_or(1)),
                Err(err) => format!("Error running {label}: {err}"),
            };
            if pause {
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
