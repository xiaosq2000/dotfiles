pub mod app;
pub mod theme;
pub mod ui;

use crate::doctor::{build_bootstrap_snapshot, build_snapshot, home_dir};
use crate::herdr::{self, HerdrProbeUpdate};
use crate::host;
use crate::keymap;
use crate::model::FullSnapshot;
use crate::network::{self, MuxCleanResult, ProbeUpdate};
use crate::tui::app::{
    AGENT_NAMES, App, HostControlKind, NetworkItemKind, PauseMode, PendingAction, Tab,
};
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

const NET_PROBE_INTERVAL: Duration = Duration::from_millis(2500);
const NET_RATE_INTERVAL: Duration = Duration::from_secs(1);

fn spawn_network_probe(app: &mut App, probe_rx: &mut Option<mpsc::Receiver<ProbeUpdate>>) {
    if app.probe_in_flight {
        return;
    }
    let report = app.snapshot.network.clone();
    let (vpns, vpn_catalog) = app
        .snapshot
        .data
        .as_ref()
        .map(|d| {
            let v = d
                .machines
                .get(&d.machine)
                .map(|m| m.vpns.clone())
                .unwrap_or_default();
            (v, d.vpns.clone())
        })
        .unwrap_or_default();
    app.probe_in_flight = true;
    let (tx, rx) = mpsc::channel();
    *probe_rx = Some(rx);
    thread::spawn(move || {
        let upd = network::run_tui_probe_cycle(&report, &vpns, &vpn_catalog);
        let _ = tx.send(upd);
    });
}

fn spawn_herdr_probe(
    app: &mut App,
    herdr_probe_rx: &mut Option<mpsc::Receiver<HerdrProbeUpdate>>,
) {
    if app.herdr_probe_in_flight {
        return;
    }
    if !app.snapshot.herdr.entries.iter().any(|e| e.saved) {
        app.status_msg = Some("No saved Herdr machines to probe.".to_string());
        return;
    }
    app.herdr_probe_in_flight = true;
    app.status_msg = Some("Probing Herdr SSH machines...".to_string());
    let (tx, rx) = mpsc::channel();
    *herdr_probe_rx = Some(rx);
    thread::spawn(move || {
        let upd = herdr::run_tui_herdr_probe();
        let _ = tx.send(upd);
    });
}

fn current_dotfiles_exe() -> String {
    env::current_exe()
        .ok()
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_else(|| "dotfiles".to_string())
}

fn spawn_refresh() -> mpsc::Receiver<(FullSnapshot, Option<String>)> {
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        let _ = tx.send((build_snapshot(), Some("Refreshed host state.".to_string())));
    });
    rx
}

fn spawn_initial_hydration() -> mpsc::Receiver<(FullSnapshot, Option<String>)> {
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
    run_with_tab(Tab::Overview)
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
    let mut refresh_rx: Option<mpsc::Receiver<(FullSnapshot, Option<String>)>> =
        Some(spawn_initial_hydration());
    let mut probe_rx: Option<mpsc::Receiver<ProbeUpdate>> = None;
    let mut herdr_probe_rx: Option<mpsc::Receiver<HerdrProbeUpdate>> = None;

    let result = loop {
        if let Some(rx) = &refresh_rx
            && let Ok((snap, custom_msg)) = rx.try_recv()
        {
            if app.initial_hydrating {
                app.update_snapshot_initial(snap);
            } else {
                app.update_snapshot(snap);
            }
            if let Some(msg) = custom_msg {
                app.status_msg = Some(msg);
            }
            refresh_rx = None;
            if app.tab == Tab::Network {
                app.last_probe_at = None;
            }
        }

        if let Some(rx) = &probe_rx
            && let Ok(upd) = rx.try_recv()
        {
            app.apply_probe_update(upd);
            probe_rx = None;
        }

        if let Some(rx) = &herdr_probe_rx
            && let Ok(upd) = rx.try_recv()
        {
            app.apply_herdr_probe_update(upd);
            herdr_probe_rx = None;
        }

        if app.tab == Tab::Network && !app.refreshing {
            if app
                .last_rate_at
                .is_none_or(|t| t.elapsed() >= NET_RATE_INTERVAL)
            {
                app.sample_interface_rates();
            }
            if !app.probe_in_flight
                && app
                    .last_probe_at
                    .is_none_or(|t| t.elapsed() >= NET_PROBE_INTERVAL)
            {
                spawn_network_probe(&mut app, &mut probe_rx);
            }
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
                    app.user_interacted = true;
                    handle_key(
                        &mut app,
                        key.code,
                        key.modifiers,
                        &mut refresh_rx,
                        &mut probe_rx,
                        &mut herdr_probe_rx,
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
    refresh_rx: &mut Option<mpsc::Receiver<(FullSnapshot, Option<String>)>>,
    probe_rx: &mut Option<mpsc::Receiver<ProbeUpdate>>,
    herdr_probe_rx: &mut Option<mpsc::Receiver<HerdrProbeUpdate>>,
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
        KeyCode::Char('2') => app.set_tab(Tab::Network),
        KeyCode::Char('3') => app.set_tab(Tab::Host),
        KeyCode::Char('4') => app.set_tab(Tab::Agents),
        KeyCode::Char('5') => app.set_tab(Tab::Toolchain),
        KeyCode::Char('6') => app.set_tab(Tab::Themes),
        KeyCode::Char('7') => app.set_tab(Tab::Machines),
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
                if app.tab == Tab::Network {
                    app.sample_interface_rates();
                    app.last_probe_at = None;
                }
                app.status_msg = Some("Refreshing state...".to_string());
                *refresh_rx = Some(spawn_refresh());
            }
        }
        _ if app.refreshing => {}
        KeyCode::Char('s') if app.tab == Tab::Overview => {
            app.pending_action = Some(PendingAction::RunCommand {
                label: "dotfiles sync".to_string(),
                prog: current_dotfiles_exe(),
                args: vec!["sync".to_string()],
                pause: PauseMode::Always,
            });
        }
        KeyCode::Char('u') if app.tab == Tab::Overview => {
            app.pending_action = Some(PendingAction::RunCommand {
                label: "dotfiles update".to_string(),
                prog: current_dotfiles_exe(),
                args: vec!["update".to_string()],
                pause: PauseMode::Always,
            });
        }
        KeyCode::Char('d') if app.tab == Tab::Overview => {
            app.pending_action = Some(PendingAction::RunCommand {
                label: "chezmoi diff".to_string(),
                prog: "chezmoi".to_string(),
                args: vec!["diff".to_string(), "--exclude".to_string(), "externals".to_string()],
                pause: PauseMode::Always,
            });
        }
        KeyCode::Char('c') if app.tab == Tab::Overview => {
            app.pending_action = Some(PendingAction::RunCommand {
                label: "dotfiles check".to_string(),
                prog: "mise".to_string(),
                args: vec!["run".to_string(), "check".to_string()],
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
                pause: PauseMode::Always,
            });
        }
        KeyCode::Char('S') if app.tab == Tab::Agents => {
            let helper = home_dir().join(".local/libexec/dotfiles/agent-skills.sh");
            app.pending_action = Some(PendingAction::RunCommand {
                label: "agent skills".to_string(),
                prog: helper.to_string_lossy().into_owned(),
                args: vec![],
                pause: PauseMode::Always,
            });
        }
        KeyCode::Char('u') if app.tab == Tab::Toolchain => {
            let helper = home_dir().join(".local/libexec/dotfiles/dotfiles-fetch");
            app.pending_action = Some(PendingAction::RunCommand {
                label: "dotfiles fetch outdated".to_string(),
                prog: helper.to_string_lossy().into_owned(),
                args: vec!["outdated".to_string()],
                pause: PauseMode::Always,
            });
        }
        KeyCode::Char('U') if app.tab == Tab::Toolchain => {
            let helper = home_dir().join(".local/libexec/dotfiles/upgrade-toolchain.py");
            app.pending_action = Some(PendingAction::RunCommand {
                label: "dotfiles upgrade --dry-run".to_string(),
                prog: helper.to_string_lossy().into_owned(),
                args: vec!["--dry-run".to_string()],
                pause: PauseMode::Always,
            });
        }
        KeyCode::Char('f') if app.tab == Tab::Toolchain => {
            let helper = home_dir().join(".local/libexec/dotfiles/dotfiles-fetch");
            app.pending_action = Some(PendingAction::RunCommand {
                label: "dotfiles fetch sync".to_string(),
                prog: helper.to_string_lossy().into_owned(),
                args: vec!["sync".to_string()],
                pause: PauseMode::Always,
            });
        }
        KeyCode::Char(' ') | KeyCode::Enter | KeyCode::Char('t') if app.tab == Tab::Network => {
            activate_network_item_in_tui(app, refresh_rx, probe_rx);
        }
        KeyCode::Char('R') if app.tab == Tab::Network => {
            restart_network_item_in_tui(app, refresh_rx, probe_rx);
        }
        KeyCode::Char('p') if app.tab == Tab::Network => {
            app.status_msg = Some("Probing network peers...".to_string());
            spawn_network_probe(app, probe_rx);
        }
        KeyCode::Char('x') if app.tab == Tab::Network => {
            clean_mux_in_tui(app);
        }
        KeyCode::Char('m') if app.tab == Tab::Network => {
            app.mask_ips = !app.mask_ips;
            app.status_msg = Some(if app.mask_ips {
                "IP privacy mask: ON".to_string()
            } else {
                "IP privacy mask: OFF".to_string()
            });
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
            edit_network_config_in_tui(app);
        }
        KeyCode::Char(' ') | KeyCode::Enter | KeyCode::Char('t') if app.tab == Tab::Host => {
            activate_host_control_in_tui(app);
        }
        KeyCode::Char('R') if app.tab == Tab::Host => {
            reload_host_control_in_tui(app);
        }
        KeyCode::Char('e') if app.tab == Tab::Host => {
            edit_host_config_in_tui(app);
        }
        KeyCode::Char('a') if app.tab == Tab::Host => {
            app.pending_action = Some(PendingAction::RunCommand {
                label: "dotfiles sync".to_string(),
                prog: current_dotfiles_exe(),
                args: vec!["sync".to_string()],
                pause: PauseMode::Always,
            });
        }
        KeyCode::Char(' ') | KeyCode::Enter if app.tab == Tab::Machines => {
            activate_machine_item_in_tui(app, refresh_rx);
        }
        KeyCode::Char('s') if app.tab == Tab::Machines => {
            app.pending_action = Some(PendingAction::RunCommand {
                label: "dotfiles herdr sync".to_string(),
                prog: current_dotfiles_exe(),
                args: vec!["herdr".to_string(), "sync".to_string()],
                pause: PauseMode::Always,
            });
        }
        KeyCode::Char('R') if app.tab == Tab::Machines => {
            if let Some(entry) = app.selected_herdr_entry()
                && let Some(id) = entry.profile_id.clone()
            {
                let name = entry.name.clone();
                app.pending_action = Some(PendingAction::RunCommand {
                    label: format!("dotfiles herdr reconnect {name}"),
                    prog: current_dotfiles_exe(),
                    args: vec!["herdr".to_string(), "reconnect".to_string(), id],
                    pause: PauseMode::Always,
                });
            }
        }
        KeyCode::Char('p') if app.tab == Tab::Machines => {
            spawn_herdr_probe(app, herdr_probe_rx);
        }
        KeyCode::Char('x') if app.tab == Tab::Machines => {
            if let Some(entry) = app.selected_herdr_entry()
                && let Some(id) = entry.profile_id.clone()
            {
                let name = entry.name.clone();
                app.pending_action = Some(PendingAction::RunCommand {
                    label: format!("dotfiles herdr remove {name}"),
                    prog: current_dotfiles_exe(),
                    args: vec!["herdr".to_string(), "remove".to_string(), id],
                    pause: PauseMode::Always,
                });
            }
        }
        _ => {}
    }
}

fn activate_machine_item_in_tui(
    app: &mut App,
    refresh_rx: &mut Option<mpsc::Receiver<(FullSnapshot, Option<String>)>>,
) {
    let Some(entry) = app.selected_herdr_entry().cloned() else {
        return;
    };
    if !entry.saved {
        app.pending_action = Some(PendingAction::RunCommand {
            label: format!("dotfiles herdr add {}", entry.target),
            prog: current_dotfiles_exe(),
            args: vec![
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

    if app.refreshing {
        return;
    }
    let Some(profile_id) = entry.profile_id else {
        return;
    };
    let enable = !entry.enabled;
    let name = entry.name;
    app.refreshing = true;
    app.status_msg = Some(format!(
        "{} Herdr machine '{}'...",
        if enable { "Enabling" } else { "Disabling" },
        name
    ));
    let (tx, rx) = mpsc::channel();
    *refresh_rx = Some(rx);
    thread::spawn(move || {
        let msg = match herdr::set_machine_enabled(&profile_id, enable) {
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
        };
        let _ = tx.send((build_snapshot(), Some(msg)));
    });
}

fn refresh_host_inline(app: &mut App) {
    let bundles = app.snapshot.report.checks.chezmoi.bundles.clone();
    app.snapshot.host = host::collect_report(&bundles);
}

fn activate_network_item_in_tui(
    app: &mut App,
    refresh_rx: &mut Option<mpsc::Receiver<(FullSnapshot, Option<String>)>>,
    probe_rx: &mut Option<mpsc::Receiver<ProbeUpdate>>,
) {
    let Some(item) = app.network_items.get(app.network_idx).cloned() else {
        return;
    };
    match item {
        NetworkItemKind::LocalHost | NetworkItemKind::Peer(_) => {
            app.status_msg = Some("Probing network peers...".to_string());
            spawn_network_probe(app, probe_rx);
        }
        NetworkItemKind::Tunnel => {
            if app.refreshing {
                return;
            }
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
            app.refreshing = true;
            app.status_msg = Some(if enable {
                format!("Starting reverse SSH tunnel(s): {}...", targets.join(", "))
            } else {
                format!("Stopping reverse SSH tunnel(s): {}...", targets.join(", "))
            });
            let (tx, rx) = mpsc::channel();
            *refresh_rx = Some(rx);
            thread::spawn(move || {
                let ok = matches!(network::set_tunnel_targets(&targets, enable), Ok(true));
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
        NetworkItemKind::Vpn => {
            if app.refreshing {
                return;
            }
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
                app.refreshing = true;
                app.status_msg = Some(format!("Disconnecting {display}..."));
                let (tx, rx) = mpsc::channel();
                *refresh_rx = Some(rx);
                thread::spawn(move || {
                    let ok = crate::vpn::set_vpn_targets_off(&targets, &catalog);
                    let msg = if ok {
                        format!("{display}: OFF")
                    } else {
                        format!("Failed to disconnect {display}")
                    };
                    let _ = tx.send((build_snapshot(), Some(msg)));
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
            if app.refreshing {
                return;
            }
            let Some(wg) = &app.snapshot.network.wg else {
                return;
            };
            let wg_name = crate::wg::WG_NM_CONN_NAME;
            if wg.state == "uninitialized" {
                app.status_msg = Some(format!(
                    "{wg_name} uninitialized: run `dotfiles network wg bootstrap` on laptop."
                ));
                return;
            }
            let enable = !(wg.active
                || wg.enabled
                || matches!(wg.service_state.as_str(), "activating" | "reloading"));
            app.refreshing = true;
            app.status_msg = Some(if enable {
                format!("Enabling {wg_name}...")
            } else {
                format!("Disabling {wg_name}...")
            });
            let (tx, rx) = mpsc::channel();
            *refresh_rx = Some(rx);
            thread::spawn(move || {
                let msg = match crate::wg::set_wg_inline(enable) {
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
                };
                let _ = tx.send((build_snapshot(), Some(msg)));
            });
        }
        NetworkItemKind::Alma => {
            if app.refreshing {
                return;
            }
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
            app.refreshing = true;
            app.status_msg = Some(if enable {
                format!("Starting {display}...")
            } else {
                format!("Stopping {display}...")
            });
            let (tx, rx) = mpsc::channel();
            *refresh_rx = Some(rx);
            thread::spawn(move || {
                let msg = match crate::alma::set_alma_inline(&machine, enable) {
                    Ok(done) => done,
                    Err(err) => format!("Failed to toggle {display}: {err:#}"),
                };
                let _ = tx.send((build_snapshot(), Some(msg)));
            });
        }
    }
}

fn restart_network_item_in_tui(
    app: &mut App,
    refresh_rx: &mut Option<mpsc::Receiver<(FullSnapshot, Option<String>)>>,
    probe_rx: &mut Option<mpsc::Receiver<ProbeUpdate>>,
) {
    let Some(item) = app.network_items.get(app.network_idx).cloned() else {
        return;
    };
    match item {
        NetworkItemKind::Tunnel => {
            if app.refreshing {
                return;
            }
            let Some(ts) = &app.snapshot.network.tunnel else {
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
                let ok = matches!(network::restart_tunnel_targets(&targets), Ok(true));
                let msg = if ok {
                    format!("Restarted reverse SSH tunnel(s): {}.", targets.join(", "))
                } else {
                    format!("Failed to restart reverse SSH tunnel(s): {}.", targets.join(", "))
                };
                let _ = tx.send((build_snapshot(), Some(msg)));
            });
        }
        NetworkItemKind::Wg => {
            if app.refreshing {
                return;
            }
            let wg_name = crate::wg::WG_NM_CONN_NAME;
            app.refreshing = true;
            app.status_msg = Some(format!("Restarting {wg_name}..."));
            let (tx, rx) = mpsc::channel();
            *refresh_rx = Some(rx);
            thread::spawn(move || {
                let msg = match crate::wg::restart_wg_inline() {
                    Ok(_) => format!("Restarted {wg_name}."),
                    Err(err) => format!("Failed to restart {wg_name}: {err:#}"),
                };
                let _ = tx.send((build_snapshot(), Some(msg)));
            });
        }
        NetworkItemKind::Alma => {
            if app.refreshing {
                return;
            }
            let display = crate::alma::ALMA_DISPLAY_NAME;
            app.refreshing = true;
            app.status_msg = Some(format!("Restarting {display}..."));
            let (tx, rx) = mpsc::channel();
            *refresh_rx = Some(rx);
            thread::spawn(move || {
                let msg = match crate::alma::restart_alma_inline() {
                    Ok(()) => format!("Restarted {display}."),
                    Err(err) => format!("Failed to restart {display}: {err:#}"),
                };
                let _ = tx.send((build_snapshot(), Some(msg)));
            });
        }
        NetworkItemKind::LocalHost | NetworkItemKind::Vpn | NetworkItemKind::Peer(_) => {
            app.sample_interface_rates();
            spawn_network_probe(app, probe_rx);
            app.status_msg = Some("Refreshed network telemetry.".to_string());
        }
    }
}

fn clean_mux_in_tui(app: &mut App) {
    match app.network_items.get(app.network_idx).cloned() {
        Some(NetworkItemKind::Peer(name)) => {
            let Some(peer) = app
                .snapshot
                .network
                .peers
                .iter_mut()
                .find(|p| p.name == name)
            else {
                return;
            };
            let Some(cp) = peer.control_path.clone() else {
                app.status_msg = Some(format!("No SSH ControlPath configured for {name}."));
                return;
            };
            let res = network::clean_mux_socket(&peer.alias, &cp, true);
            peer.mux_state = network::inspect_control_socket(&peer.alias, &cp);
            app.status_msg = Some(match res {
                MuxCleanResult::Closed => format!("Closed SSH mux master for {name}."),
                MuxCleanResult::RemovedStale => format!("Removed stale SSH mux socket for {name}."),
                MuxCleanResult::NotPresent => format!("No SSH mux socket present for {name}."),
                MuxCleanResult::SkippedAlive => format!("Kept active SSH mux for {name}."),
                MuxCleanResult::Failed => format!("Failed to clean SSH mux socket for {name}."),
            });
        }
        _ => {
            let mut cleaned = Vec::new();
            for peer in &mut app.snapshot.network.peers {
                if let Some(cp) = &peer.control_path {
                    let res = network::clean_mux_socket(&peer.alias, cp, false);
                    if res == MuxCleanResult::RemovedStale {
                        cleaned.push(peer.name.clone());
                    }
                    peer.mux_state = network::inspect_control_socket(&peer.alias, cp);
                }
            }
            app.status_msg = Some(if cleaned.is_empty() {
                "No stale SSH mux sockets found.".to_string()
            } else {
                format!("Removed stale SSH mux socket(s): {}.", cleaned.join(", "))
            });
        }
    }
}

fn edit_network_config_in_tui(app: &mut App) {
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
        NetworkItemKind::Alma => match crate::alma::ensure_relay_url_file_for_edit() {
            Ok(path) => path,
            Err(err) => {
                app.status_msg = Some(format!("Failed to prepare Alma relay URL file: {err:#}"));
                return;
            }
        },
        _ => {
            app.status_msg = Some("No editable plaintext config file for this network item.".to_string());
            return;
        }
    };
    let editor = env::var("EDITOR")
        .ok()
        .filter(|v| !v.trim().is_empty())
        .unwrap_or_else(|| "vi".to_string());
    app.pending_action = Some(PendingAction::RunCommand {
        label: format!("{editor} {}", cfg_src.display()),
        prog: editor,
        args: vec![cfg_src.to_string_lossy().into_owned()],
        pause: PauseMode::Never,
    });
}

fn activate_host_control_in_tui(app: &mut App) {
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
                pause: PauseMode::Always,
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
                pause: PauseMode::Never,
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
        HostControlKind::Logid => {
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

fn reload_host_control_in_tui(app: &mut App) {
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
        HostControlKind::Logid => {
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
        HostControlKind::Dgpu | HostControlKind::Battery => {
            refresh_host_inline(app);
            app.status_msg = Some("Refreshed host hardware telemetry.".to_string());
        }
    }
}

fn edit_host_config_in_tui(app: &mut App) {
    let Some(&kind) = app.host_controls.get(app.host_idx) else {
        return;
    };
    let rel = match kind {
        HostControlKind::Keymap => "system/desktop/etc/keyd/default.conf",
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
        pause: PauseMode::Never,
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
            pause: PauseMode::Never,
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
            pause: PauseMode::Never,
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

    #[test]
    fn overview_u_schedules_dotfiles_update_and_ctrl_u_scrolls() {
        let mut app = App::new(build_bootstrap_snapshot());
        app.set_tab(Tab::Overview);
        app.inspector_scroll = 5;
        let mut refresh_rx = None;
        let mut probe_rx = None;
        let mut herdr_probe_rx = None;

        handle_key(
            &mut app,
            KeyCode::Char('u'),
            KeyModifiers::CONTROL,
            &mut refresh_rx,
            &mut probe_rx,
            &mut herdr_probe_rx,
        );
        assert_eq!(app.inspector_scroll, 0);
        assert!(app.pending_action.is_none());

        handle_key(
            &mut app,
            KeyCode::Char('u'),
            KeyModifiers::NONE,
            &mut refresh_rx,
            &mut probe_rx,
            &mut herdr_probe_rx,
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
            &mut refresh_rx,
            &mut probe_rx,
            &mut herdr_probe_rx,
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
        let mut refresh_rx = None;
        let mut probe_rx = None;
        let mut herdr_probe_rx = None;
        handle_key(
            &mut app,
            KeyCode::Enter,
            KeyModifiers::NONE,
            &mut refresh_rx,
            &mut probe_rx,
            &mut herdr_probe_rx,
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

        assert_eq!(network::semantic_route_label("wg0"), "imrl mesh");
        assert_eq!(network::semantic_route_label("vpn0"), "um vpn");

        let mut snap = build_bootstrap_snapshot();
        snap.network.machine = "laptop".to_string();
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
        let mut refresh_rx = None;
        let mut probe_rx = None;
        let mut herdr_probe_rx = None;
        handle_key(
            &mut app,
            KeyCode::Char('v'),
            KeyModifiers::NONE,
            &mut refresh_rx,
            &mut probe_rx,
            &mut herdr_probe_rx,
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
            &mut refresh_rx,
            &mut probe_rx,
            &mut herdr_probe_rx,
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
    fn machines_tab_groups_herdr_federation_above_profiles_with_dynamic_footer_and_actions() {
        use crate::herdr::{
            HerdrLocalHealth, HerdrProbeUpdate, SavedHerdrMachine, build_federation_entries,
        };
        use crate::tui::app::MachineItemKind;
        use ratatui::Terminal;
        use ratatui::backend::TestBackend;
        use std::collections::BTreeMap;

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
            list_error: None,
        };
        snap.herdr.entries = build_federation_entries(&declared, &saved, &[]);

        let mut app = App::new(snap);
        app.set_tab(Tab::Machines);
        assert_eq!(app.machine_idx, 0);
        assert_eq!(
            app.machine_items[0],
            MachineItemKind::HerdrFederation("saved:ssh:workstation".to_string())
        );
        assert_eq!(
            app.machine_items[1],
            MachineItemKind::HerdrFederation("declared:imrl".to_string())
        );
        assert_eq!(
            app.machine_items[2],
            MachineItemKind::HerdrFederation("saved:ssh:ws-alt".to_string())
        );
        assert!(matches!(app.machine_items[3], MachineItemKind::Profile(_)));

        let saved_screen = render_text(&mut app, 110, 34);
        let fed_pos = saved_screen
            .find("HERDR FEDERATION")
            .expect("HERDR FEDERATION header");
        let prof_pos = saved_screen
            .find("MACHINE PROFILES")
            .expect("MACHINE PROFILES header");
        assert!(fed_pos < prof_pos, "{saved_screen}");
        assert!(saved_screen.contains("HERDR · WORKSTATION"), "{saved_screen}");
        let saved_footer = saved_screen.lines().last().unwrap_or("");
        assert!(
            saved_footer.contains("disable")
                && saved_footer.contains("probe")
                && saved_footer.contains("reconnect")
                && saved_footer.contains("remove"),
            "{saved_footer}"
        );

        // Applying probe update surfaces live status & error cleanly.
        let mut probes = BTreeMap::new();
        probes.insert("ssh:workstation".to_string(), ("ready".to_string(), None));
        app.apply_herdr_probe_update(HerdrProbeUpdate {
            probes,
            error: None,
        });
        let probed_screen = render_text(&mut app, 110, 34);
        assert!(probed_screen.contains("ready"), "{probed_screen}");

        // R -> reconnect, x -> remove, s -> sync
        let mut refresh_rx = None;
        let mut probe_rx = None;
        let mut herdr_probe_rx = None;
        handle_key(
            &mut app,
            KeyCode::Char('R'),
            KeyModifiers::SHIFT,
            &mut refresh_rx,
            &mut probe_rx,
            &mut herdr_probe_rx,
        );
        match app.pending_action.take() {
            Some(PendingAction::RunCommand { args, .. }) => {
                assert_eq!(args, vec!["herdr", "reconnect", "ssh:workstation"]);
            }
            other => panic!("expected reconnect action, got {other:?}"),
        }
        handle_key(
            &mut app,
            KeyCode::Char('x'),
            KeyModifiers::NONE,
            &mut refresh_rx,
            &mut probe_rx,
            &mut herdr_probe_rx,
        );
        match app.pending_action.take() {
            Some(PendingAction::RunCommand { args, .. }) => {
                assert_eq!(args, vec!["herdr", "remove", "ssh:workstation"]);
            }
            other => panic!("expected remove action, got {other:?}"),
        }

        // Declared but not added row (imrl): Space -> dotfiles herdr add imrl --label imrl
        app.machine_idx = 1;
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
            &mut refresh_rx,
            &mut probe_rx,
            &mut herdr_probe_rx,
        );
        match app.pending_action.take() {
            Some(PendingAction::RunCommand { args, .. }) => {
                assert_eq!(args, vec!["herdr", "add", "imrl", "--label", "imrl"]);
            }
            other => panic!("expected add action, got {other:?}"),
        }

        handle_key(
            &mut app,
            KeyCode::Char('s'),
            KeyModifiers::NONE,
            &mut refresh_rx,
            &mut probe_rx,
            &mut herdr_probe_rx,
        );
        match app.pending_action.take() {
            Some(PendingAction::RunCommand { args, .. }) => {
                assert_eq!(args, vec!["herdr", "sync"]);
            }
            other => panic!("expected sync action, got {other:?}"),
        }

        // Non-dev host omits HERDR FEDERATION section.
        let mut non_dev_snap = build_bootstrap_snapshot();
        non_dev_snap.data = Some(make_test_data());
        non_dev_snap.herdr.dev_selected = false;
        let mut non_dev_app = App::new(non_dev_snap);
        non_dev_app.set_tab(Tab::Machines);
        let non_dev_screen = render_text(&mut non_dev_app, 110, 34);
        assert!(!non_dev_screen.contains("HERDR FEDERATION"), "{non_dev_screen}");
        assert!(non_dev_screen.contains("MACHINE PROFILES"), "{non_dev_screen}");
    }
}
