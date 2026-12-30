mod adapters;
pub mod app;
pub mod cards;
pub mod docs;
mod jobs;
mod pages;
mod software;
#[cfg(test)]
mod render_tests;
pub mod theme;
mod topology;
pub mod ui;
mod widgets;

use crate::doctor::build_bootstrap_snapshot;
#[cfg(test)]
use crate::network;
use crate::infra::home_dir;
use anyhow::Result;
#[cfg(test)]
use app::NetworkItemKind;
use app::{App, PauseMode, PendingAction, Tab, ToolItemKind};
use crossterm::event::{
    self, DisableMouseCapture, EnableMouseCapture, Event, KeyCode, KeyEventKind, KeyModifiers,
    MouseButton, MouseEventKind,
};
use crossterm::execute;
use crossterm::terminal::{
    EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode,
};
use jobs::Jobs;
use pages::network::clean_mux_in_tui;
use ratatui::Terminal;
use ratatui::backend::CrosstermBackend;
use ratatui::layout::Position;
use std::env;
use std::io::{self, BufRead, Write};
use std::path::PathBuf;
use std::process::Command;
use std::time::Duration;

pub(super) fn current_dotfiles_exe() -> String {
    // Never resolve a replacement engine on PATH. Subcommands validate their
    // runtime again when the queued action executes.
    env::current_exe()
        .unwrap_or_default()
        .to_string_lossy()
        .into_owned()
}

impl App {
    fn queue_runtime(&mut self, label: String, args: Vec<String>, pause: PauseMode) {
        match crate::infra::ValidatedRuntime::resolve() {
            Ok(rt) => {
                self.pending_action = Some(PendingAction::RunCommand {
                    label,
                    prog: rt.engine_bin.to_string_lossy().into_owned(),
                    args,
                    pause,
                });
            }
            Err(err) => self.status_msg = Some(format!("{err:#}")),
        }
    }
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

fn render_dashboard(frame: &mut ratatui::Frame, app: &mut App) {
    // The shared header reads the doctor label, not the network peer list.
    let name = &app.snapshot.report.checks.chezmoi.machine;
    if name.as_deref().is_some_and(|n| adapters::mask_host(app, n)) {
        let original = app.snapshot.report.checks.chezmoi.machine.replace("***".into());
        ui::render(frame, app);
        app.snapshot.report.checks.chezmoi.machine = original;
    } else {
        ui::render(frame, app);
    }
}

pub fn run_with_tab(initial_tab: Tab) -> Result<i32> {
    let initial = build_bootstrap_snapshot();
    let mut app = App::new(initial);
    app.set_tab(initial_tab);
    app.refreshing = true;
    app.initial_hydrating = true;
    let mut guard = TerminalGuard::enter()?;
    // Render Frame 1 immediately from pure local bootstrap (<5 ms) before spawning hydration.
    guard.terminal_mut().draw(|f| render_dashboard(f, &mut app))?;
    let mut jobs = Jobs::default();
    jobs.refresh(&mut app, None);

    let result = loop {
        jobs.poll(&mut app);
        jobs.schedule(&mut app);

        if let Err(err) = guard.terminal_mut().draw(|f| render_dashboard(f, &mut app)) {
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
            let msg = execute_action(action, app.mask_ips);
            guard = TerminalGuard::enter()?;
            if mutates_toolchain {
                // Invalidate pre-mutation upgrade badges so stale "available" indicators never linger
                jobs.invalidate_upgrades(&mut app);
            }
            app.status_msg = Some(msg);
            jobs.refresh(&mut app, None);
            continue;
        }

        if app.should_quit && !jobs.applying_theme() {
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
                    handle_mouse(&mut app, mouse.kind, Position::new(mouse.column, mouse.row))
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

fn handle_mouse(app: &mut App, kind: MouseEventKind, pos: Position) {
    app.pending_g = None;
    app.pending_z = None;
    use app::ClickTarget;
    let click = kind == MouseEventKind::Down(MouseButton::Left);
    if app.show_help {
        if click && !app.help_modal_rect.contains(pos) {
            app.show_help = false;
        }
        return;
    }
    if click {
        let target = app
            .click_targets
            .iter()
            .find(|(rect, _)| rect.contains(pos))
            .map(|(_, target)| *target)
            .or_else(|| {
                app.tab_at_column(pos.x)
                    .filter(|_| pos.y <= 1)
                    .map(ClickTarget::Tab)
            });
        match target {
            Some(ClickTarget::Tab(tab)) => app.set_tab(tab),
            Some(ClickTarget::Row(idx)) => {
                if app.tab == Tab::Software { app.library.focused = false; }
                app.select_row(idx);
            }
            Some(ClickTarget::Collection(id)) => app.select_collection(id),
            Some(ClickTarget::MachinePage(idx)) => {
                app.machine_doc_tab_idx = idx;
                app.inspector_scroll = 0;
            }
            None if app.topology_rect.contains(pos) && pos.y == app.topology_rect.y => {
                pages::network::toggle_topology(app)
            }
            None => return,
        }
    } else {
        match (kind, app.inspector_rect.contains(pos)) {
            (MouseEventKind::ScrollDown, true) => app.scroll_inspector_down(2),
            (MouseEventKind::ScrollUp, true) => app.scroll_inspector_up(2),
            (MouseEventKind::ScrollDown, false) => app.move_down(),
            (MouseEventKind::ScrollUp, false) => app.move_up(),
            _ => return,
        }
    }
    app.user_interacted = true;
}

fn handle_key(app: &mut App, code: KeyCode, mods: KeyModifiers, jobs: &mut Jobs) {
    let pending_g = app.pending_g.take();
    let pending_z = app.pending_z.take();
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
            KeyCode::Esc => app.clear_filter(),
            KeyCode::Enter => {
                app.filter_active = false;
                if app.browser().query.is_empty() {
                    app.browser_mut().before_search = None;
                }
            }
            KeyCode::Backspace => {
                app.browser_mut().query.pop();
                app.clamp_tools_idx();
            }
            KeyCode::Down => app.move_down(),
            KeyCode::Up => app.move_up(),
            KeyCode::Char(c) if !mods.contains(KeyModifiers::CONTROL) => {
                app.browser_mut().query.push(c);
                app.browser_mut().index = 0;
                app.inspector_scroll = 0;
            }
            _ => {}
        }
        return;
    }

    if app.tab == Tab::Agents
        && app.jail_panel.focused
        && app.selected_tool_item() == Some(ToolItemKind::JailDefaults)
        && !mods.contains(KeyModifiers::CONTROL)
        && matches!(
            code,
            KeyCode::Esc
                | KeyCode::Down
                | KeyCode::Up
                | KeyCode::Enter
                | KeyCode::Char('[' | 'j' | 'k' | ' ' | 'd' | 'x' | 'R')
        )
    {
        pages::agents::handle_key(app, code);
        return;
    }

    // Only a fold key may consume the previous prefix. Other keys, including
    // modal input above, cancel it even if they never reach the page dispatcher.
    if app.tab == Tab::Software && pages::software::is_fold_key(code) {
        app.pending_z = pending_z;
        if pages::handle_key(app, code, mods, jobs) {
            return;
        }
    }
    if mods.is_empty() && code == KeyCode::Char('g') {
        if pending_g.is_some_and(|at| at.elapsed() < Duration::from_secs(1)) {
            app.jump(false);
        } else {
            app.pending_g = Some(std::time::Instant::now());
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

    if !app.refreshing
        && let Some(action) = app
            .selected_card()
            .and_then(|card| card.actions.iter().find(|a| a.key.matches(code)))
            .cloned()
    {
        match action.execution {
            cards::Execution::Builtin(kind) => adapters::dispatch(app, jobs, kind, action.key),
            cards::Execution::Foreground(command) => app.pending_action = Some(command),
            cards::Execution::Background(PendingAction::RunCommand {
                label, prog, args, ..
            }) => {
                app.status_msg = Some(format!("Running {label}..."));
                jobs.change(app, move || {
                    let status = Command::new(prog)
                        .args(args)
                        .stdin(std::process::Stdio::null())
                        .stdout(std::process::Stdio::null())
                        .stderr(std::process::Stdio::null())
                        .status();
                    if status.is_ok_and(|s| s.success()) {
                        format!("Completed: {label}")
                    } else {
                        format!("Failed: {label}")
                    }
                });
            }
            cards::Execution::Background(PendingAction::RunProvider {
                provider_id,
                action_id,
                pause,
                ..
            }) => {
                adapters::dispatch_provider(
                    app,
                    jobs,
                    provider_id,
                    action_id,
                    crate::hardware_providers::ProviderActionMode::Background,
                    pause,
                    None,
                );
            }
            cards::Execution::Provider {
                provider_id,
                action_id,
                mode,
                pause,
                edit_path,
            } => {
                adapters::dispatch_provider(
                    app,
                    jobs,
                    provider_id,
                    action_id,
                    mode,
                    pause,
                    edit_path,
                );
            }
        }
        return;
    }
    match code {
        KeyCode::Esc => {
            if matches!(app.tab, Tab::Software | Tab::Agents) && (!app.browser().query.is_empty() || app.browser().before_search.is_some()) {
                app.clear_filter();
            } else {
                app.should_quit = true;
            }
        }
        KeyCode::Char('q') => app.should_quit = true,
        KeyCode::Char('?') => app.show_help = true,
        KeyCode::Char(c @ '1'..='7') => {
            if let Some(tab) = app.visible_tabs().get((c as u8 - b'1') as usize) {
                app.set_tab(*tab);
            }
        }
        KeyCode::Tab | KeyCode::Right | KeyCode::Char('l') => app.cycle_tab(true),
        KeyCode::BackTab | KeyCode::Left | KeyCode::Char('h') => app.cycle_tab(false),
        KeyCode::Home if mods.is_empty() => app.jump(false),
        KeyCode::End | KeyCode::Char('G') if (mods - KeyModifiers::SHIFT).is_empty() => {
            app.jump(true)
        }
        KeyCode::Down | KeyCode::Char('j') => app.move_down(),
        KeyCode::Up | KeyCode::Char('k') => app.move_up(),
        KeyCode::Char('J') | KeyCode::PageDown => app.scroll_inspector_down(3),
        KeyCode::Char('K') | KeyCode::PageUp => app.scroll_inspector_up(3),
        KeyCode::Char('m') => app.toggle_privacy(),
        KeyCode::Char('r') => {
            if !app.refreshing {
                app.status_msg = Some("Refreshing state...".to_string());
                jobs.refresh(app, Some("Refreshed host state.".into()));
            }
        }
        _ => {
            pages::handle_key(app, code, mods, jobs);
        }
    }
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

fn provider_foreground_toast(
    label: &str,
    res: Result<crate::hardware_providers::ActionOutcome>,
    mask_ips: bool,
) -> (bool, String) {
    let (ok, summary) = match res {
        Ok(crate::hardware_providers::ActionOutcome::Success { message }) => {
            let msg = if message.is_empty() {
                format!("Completed: {label}")
            } else {
                message
            };
            (true, msg)
        }
        Ok(crate::hardware_providers::ActionOutcome::NeedsForeground) => {
            (false, format!("Authentication required (exit 77): {label}"))
        }
        Ok(crate::hardware_providers::ActionOutcome::Failed { code, message }) => {
            let detail = if message.is_empty() {
                format!("Failed (exit {code}): {label}")
            } else {
                format!("Failed (exit {code}): {message}")
            };
            (false, detail)
        }
        Err(err) => (false, format!("Error running {label}: {err:#}")),
    };
    let toast = if mask_ips {
        if ok {
            "Hardware action completed.".to_string()
        } else {
            "Hardware action failed.".to_string()
        }
    } else {
        summary
    };
    (ok, toast)
}

fn execute_action(action: PendingAction, mask_ips: bool) -> String {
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
        PendingAction::RunProvider {
            label,
            provider_id,
            action_id,
            pause,
        } => {
            let u = crate::ui::Ui::stdout();
            u.print_step(&label, None);
            println!();
            let data = crate::host::deployed_local_host_data(&home_dir());
            let live_trusted = crate::hardware_providers::trusted_providers_local(data.as_ref());
            let res = crate::hardware_providers::run_provider_action(
                &home_dir(),
                &provider_id,
                &action_id,
                true,
                &live_trusted,
            );
            let (ok, toast) = provider_foreground_toast(&label, res, mask_ips);
            let should_pause = match pause {
                PauseMode::Always => true,
                PauseMode::OnError => !ok,
                PauseMode::Never => false,
            };
            if should_pause {
                print!(
                    "\n  {}  {}",
                    u.dim(&toast),
                    u.cyan("Press Enter to return to TUI...")
                );
                let _ = io::stdout().flush();
                let mut line = String::new();
                let _ = io::stdin().lock().read_line(&mut line);
            }
            toast
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::network::ProbeUpdate;
    use app::UpgradeProbeUpdate;

    pub(super) fn jailed_edit(app: &App) -> bool {
        if std::env::var("DOTFILES_AGENT_JAIL").as_deref() != Ok("1") {
            return false;
        }
        assert!(app.pending_action.is_none());
        assert!(app.status_msg.as_deref().unwrap_or("").contains("overlay writes blocked"));
        true
    }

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
                label, args, pause, ..
            }) => {
                assert_eq!(label, "dotfiles update");
                assert_eq!(args, vec!["update".to_string()]);
                assert_eq!(pause, PauseMode::Always);
            }
            other => panic!("expected dotfiles update action, got {other:?}"),
        }

        handle_key(&mut app, KeyCode::Char('s'), KeyModifiers::NONE, &mut jobs);
        match app.pending_action.take() {
            Some(PendingAction::RunCommand {
                label, args, pause, ..
            }) => {
                assert_eq!(label, "dotfiles sync");
                assert_eq!(args, vec!["sync".to_string()]);
                assert_eq!(pause, PauseMode::Always);
            }
            other => panic!("expected dotfiles sync action, got {other:?}"),
        }

        handle_key(&mut app, KeyCode::Char('x'), KeyModifiers::NONE, &mut jobs);
        match app.pending_action.take() {
            Some(PendingAction::RunCommand {
                label, args, pause, ..
            }) => {
                assert!(label.contains("agent-jail"), "{label}");
                assert_eq!(
                    args,
                    vec![
                        "jail".to_string(),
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
                id: "campus".to_string(),
                name: "Campus".to_string(),
                provider: "ivanti-nc".to_string(),
                portal: "https://vpn.example.edu".to_string(),
                unit: "vpn@campus.service".to_string(),
                state: "on".to_string(),
                nm_state: Some("activated".to_string()),
                service_state: "active".to_string(),
                address: Some("192.0.2.123/32".to_string()),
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
            mesh: None,
            peers: None,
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
            .position(|k| matches!(k, NetworkItemKind::Connection(0)))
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
                label, args, pause, ..
            }) => {
                assert_eq!(label, "dotfiles network vpn on campus");
                assert_eq!(
                    args,
                    vec![
                        "network".to_string(),
                        "vpn".to_string(),
                        "on".to_string(),
                        "campus".to_string()
                    ]
                );
                assert_eq!(pause, PauseMode::OnError);
            }
            other => panic!("expected vpn on action, got {other:?}"),
        }
    }

    pub(super) fn mesh_fixture() -> crate::model::FullSnapshot {
        let mut snap = build_bootstrap_snapshot();
        snap.data = None;
        snap.report.checks.chezmoi.machine = Some("host-b".into());
        snap.network.machine = "host-b".to_string();
        snap.network.wg_connection_name = "Test Mesh".to_string();
        snap.network.underlay.mode = "vpn".to_string();
        snap.network.vpn = Some(crate::vpn::VpnStatusReport {
            template_present: true,
            openconnect_plugin: true,
            browser: Some("/usr/bin/google-chrome".to_string()),
            entries: vec![crate::vpn::VpnEntry {
                id: "campus".to_string(),
                name: "Campus".to_string(),
                provider: "ivanti-nc".to_string(),
                portal: "https://vpn.example.edu".to_string(),
                unit: "vpn@campus.service".to_string(),
                state: "on".to_string(),
                nm_state: Some("activated".to_string()),
                service_state: "active".to_string(),
                address: Some("192.0.2.123/32".to_string()),
                rtt_ms: Some(12),
                transport: Some("esp".to_string()),
                credentials_hint: true,
                detail: None,
            }],
        });

        snap.network.wg = Some(crate::wg::WgStatusReport {
            machine: "host-b".to_string(),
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
                name: "host-a".to_string(),
                alias: "host-a".to_string(),
                hostname: "100.64.0.2".to_string(),
                port: 22,
                proxy_jump: None,
                route_class: network::RouteClass::Wg,
                route_detail: "wg0 via mesh-hub".to_string(),
                fallback_alias: Some("host-a-mesh-hub".to_string()),
                wg_address: Some("100.64.0.2".to_string()),
                mesh_address: None,
                probe_ip: Some("100.64.0.2".to_string()),
                proxy_anchor: None,
                rtt_ms: Some(5.2),
                control_path: Some("/tmp/cm-ws".to_string()),
                mux_state: network::MuxState::Alive { pid: Some(4242) },
                mosh_pids: Vec::new(),
            },
            network::PeerStatus {
                name: "mesh-hub".to_string(),
                alias: "mesh-hub".to_string(),
                hostname: "10.0.0.1".to_string(),
                port: 22,
                proxy_jump: None,
                route_class: network::RouteClass::CampusVpn,
                route_detail: "vpn0".to_string(),
                fallback_alias: None,
                wg_address: Some("100.64.0.1".to_string()),
                mesh_address: None,
                probe_ip: Some("10.0.0.1".to_string()),
                proxy_anchor: None,
                rtt_ms: Some(3.1),
                control_path: None,
                mux_state: network::MuxState::None,
                mosh_pids: Vec::new(),
            },
        ];
        snap
    }

    #[test]
    fn mesh_actions_queue_foreground_commands() {
        use cards::ActionKey;
        let mut app = App::new(easytier_fixture());
        for (key, verb) in [(ActionKey::Toggle, "toggle"), (ActionKey::Restart, "restart")] {
            adapters::dispatch(&mut app, &mut Jobs::default(), adapters::Control::Mesh, key);
            let Some(PendingAction::RunCommand { prog, args, pause: PauseMode::OnError, .. }) =
                app.pending_action.take() else { panic!("expected foreground mesh {verb}") };
            assert_eq!(prog, current_dotfiles_exe());
            assert_eq!(args, ["network", "mesh", verb]);
            assert!(!app.refreshing);
        }
    }

    #[test]
    fn mesh_report_without_peers_can_revoke_but_not_invent_egress() {
        let mut app = App::new(easytier_fixture());
        let mut mesh = app.snapshot.network.mesh.clone().unwrap();
        let update = |app: &mut App, mesh: &crate::mesh::MeshStatusReport| {
            app.apply_probe_update(ProbeUpdate { mesh: Some(mesh.clone()), ..Default::default() });
        };
        update(&mut app, &mesh);
        let peer = &app.snapshot.network.peers[1];
        assert_eq!(peer.probe_ip.as_deref(), Some("100.64.11.1"));
        assert_eq!(peer.route_detail, "mesh0 via host-a");
        mesh.peers.clear();
        update(&mut app, &mesh);
        assert_eq!(app.snapshot.network.peers[1].route_detail, "mesh0 unrouted");
        assert!(app.snapshot.network.peers[1].probe_ip.is_none());
        assert!(!app.latency_history.contains_key("cluster"));
        mesh.state = "inactive".into();
        update(&mut app, &mesh);
        assert_eq!(app.snapshot.network.peers[0].route_detail, "mesh0 down");
    }

    #[test]
    fn mesh_rtt_is_scoped_to_the_current_route_and_endpoint() {
        use adapters::{PeerVisualState, classify_peer_visual};
        let mut app = App::new(easytier_fixture());
        assert_eq!(app.latency_history["cluster"].stats().latest_ms, Some(3.1));
        let mut off = app.snapshot.clone();
        off.network.mesh.as_mut().unwrap().state = "inactive".into();
        let peer = &mut off.network.peers[1];
        peer.hostname = "192.0.2.1".into();
        peer.mesh_address = None;
        peer.route_class = network::RouteClass::CampusLan;
        peer.probe_ip = Some(peer.hostname.clone());
        app.update_snapshot(off, None);
        for _ in 0..2 {
            app.apply_probe_update(ProbeUpdate::default());
            let peer = &app.snapshot.network.peers[1];
            assert!(matches!(
                classify_peer_visual(&app, peer),
                (PeerVisualState::Unrouted, None)
            ));
            assert!(!app.latency_history.contains_key("cluster") && peer.rtt_ms.is_none());
        }
        let mut net = easytier_fixture().network;
        net.peers[0].name = "mesh-relay".into();
        net.peers[0].rtt_ms = None;
        app.apply_probe_update(ProbeUpdate {
            mesh: net.mesh,
            peers: Some(net.peers),
            rtts: [
                ("cluster".into(), Some(5.0)),
                ("@mesh:relay".into(), Some(22.)),
            ]
            .into(),
            ..Default::default()
        });
        assert_eq!(app.latency_history["cluster"].stats().latest_ms, Some(5.0));
        assert_eq!(app.latency_history["cluster"].samples.len(), 1);
        assert!(app.snapshot.network.peers[0].rtt_ms.is_none());
        assert!(!app.latency_history.contains_key("mesh-relay"));
        assert_eq!(
            app.latency_history["@mesh:relay"].stats().latest_ms,
            Some(22.0)
        );
        let mut peers = app.snapshot.network.peers.clone();
        peers[1].port += 1;
        app.apply_probe_update(ProbeUpdate {
            peers: Some(peers),
            ..Default::default()
        });
        assert!(!app.latency_history.contains_key("cluster"));
    }

    pub(super) fn easytier_fixture() -> crate::model::FullSnapshot {
        use crate::mesh::{
            MeshIntent, MeshLocalInfo, MeshPeerInfo, MeshRelayInfo, MeshStatusReport,
        };
        let mut snap = mesh_fixture();
        snap.data = Some(serde_json::from_value(serde_json::json!({
            "host": "host-b",
            "hosts": {
                "host-b": {"bundles":["mesh"],"trust":"personal","manageSystem":true},
                "host-a": {"bundles":["mesh"],"trust":"personal","manageSystem":true},
                "cluster": {"bundles":["dev"],"trust":"shared"}
            },
            "network": {"mesh":{"proxies":{"host-a":["cluster"]}}},
            "vpns": {"campus": {"campus_ssh_host":"cluster","clients":["host-b"]}}
        })).unwrap());
        let net = &mut snap.network;
        net.wg = None;
        net.wg_topology = None;
        net.underlay.mode = "off-campus".into();
        net.vpn.as_mut().unwrap().entries[0].state = "off".into();
        let mesh = MeshStatusReport {
            intent: Some(MeshIntent::Auto),
            state: "active".into(),
            interface: true,
            ssh: true,
            rpc_partial: false,
            ssh_revision: None,
            local: Some(MeshLocalInfo {
                hostname: "host-b".into(),
                ipv4: "100.64.10.3".parse().unwrap(),
                version: "v2.7.2".into(),
            }),
            peers: vec![MeshPeerInfo {
                hostname: "host-a".into(),
                ipv4: "100.64.10.2".parse().unwrap(),
                route: "mesh-direct",
                rtt_ms: Some(12.),
                proxy_cidrs: vec!["100.64.11.1/32".into()],
            }],
            relays: vec![MeshRelayInfo {
                name: "relay.example".into(),
                rtt_ms: Some(22.),
            }],
        };
        for (p, (name, ip)) in net
            .peers
            .iter_mut()
            .zip([("host-a", "100.64.10.2"), ("cluster", "100.64.11.1")])
        {
            p.name = name.into();
            p.alias = name.into();
            p.hostname = ip.into();
            p.wg_address = None;
            p.fallback_alias = None;
            p.route_class = network::RouteClass::MeshDirect;
            p.mesh_address = Some(ip.into());
            p.refresh_mesh_route(&mesh, Some("mesh0"));
        }
        net.mesh = Some(mesh);
        snap
    }

    pub(super) fn relay_fixture() -> crate::model::FullSnapshot {
        let mut snap = build_bootstrap_snapshot();
        snap.data = None;
        snap.report.checks.chezmoi.machine = Some("host-a".into());
        snap.network.machine = "host-a".to_string();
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
                host: Some("host-a".to_string()),
            }],
            providers: vec![
                crate::alma::AlmaProviderSummary {
                    machine: "host-a".to_string(),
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
                        host: Some("host-a".to_string()),
                    }],
                },
                crate::alma::AlmaProviderSummary {
                    machine: "host-b".to_string(),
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
        snap
    }

    #[test]
    fn network_tab_groups_connections_above_hosts_with_semantic_names_and_dynamic_footer() {
        use ratatui::Terminal;
        use ratatui::backend::TestBackend;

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

        let snap = mesh_fixture();
        assert_eq!(
            network::semantic_route_label(&snap.network, network::RouteClass::Wg),
            "test mesh"
        );
        assert_eq!(
            network::semantic_route_label(&snap.network, network::RouteClass::CampusVpn),
            "campus vpn"
        );

        let mut app = App::new(snap);
        app.set_tab(Tab::Network);
        assert_eq!(
            app.network_items,
            vec![
                NetworkItemKind::Connection(0),
                NetworkItemKind::Connection(1),
                NetworkItemKind::LocalHost,
                NetworkItemKind::Peer("host-a".to_string()),
                NetworkItemKind::Peer("mesh-hub".to_string()),
            ]
        );
        assert_eq!(app.network_idx, 0);

        // Selected: Vpn (Campus)
        let vpn_screen = render_text(&mut app, 110, 34);
        // Inspect only list rows; the inspector now uses the same Title Case names.
        let list = vpn_screen
            .lines()
            .map(|line| line.split('│').next().unwrap_or_default())
            .collect::<Vec<_>>()
            .join("\n");
        let conn_pos = list.find("Connections").expect("Connections header");
        let campus_pos = list.find("Campus").expect("Campus row");
        let mesh_pos = list.find("Test Mesh").expect("Test Mesh row");
        let hosts_pos = list.find("Hosts").expect("Hosts header");
        let local_pos = list.find("this host").expect("local host row");
        assert!(
            conn_pos < campus_pos && campus_pos < mesh_pos && mesh_pos < hosts_pos && hosts_pos < local_pos
        );
        assert!(vpn_screen.contains("ssl vpn · connected"), "{vpn_screen}");
        assert!(vpn_screen.contains("wireguard · active"), "{vpn_screen}");
        assert!(vpn_screen.contains("test mesh"), "{vpn_screen}");
        assert!(vpn_screen.contains("Campus"), "{vpn_screen}");
        let vpn_footer = vpn_screen.lines().last().unwrap_or("");
        assert!(
            vpn_footer.contains("Space") && vpn_footer.contains("toggle"),
            "{vpn_footer}"
        );
        assert!(vpn_footer.contains("edit"), "{vpn_footer}");
        assert!(!vpn_footer.contains("probe"), "{vpn_footer}");

        // Selected: Wg (Test Mesh)
        app.network_idx = 1;
        let wg_screen = render_text(&mut app, 110, 34);
        assert!(wg_screen.contains("Test Mesh"), "{wg_screen}");
        let wg_footer = wg_screen.lines().last().unwrap_or("");
        assert!(
            wg_footer.contains("toggle") && wg_footer.contains("restart"),
            "{wg_footer}"
        );

        // Selected: LocalHost (host-b)
        app.network_idx = 2;
        let local_screen = render_text(&mut app, 110, 34);
        assert!(local_screen.contains("Local Interfaces"), "{local_screen}");
        let local_footer = local_screen.lines().last().unwrap_or("");
        assert!(local_footer.contains("probe"), "{local_footer}");
        assert!(!local_footer.contains("toggle"), "{local_footer}");

        // Selected: Peer (host-a with active ssh mux)
        app.network_idx = 3;
        let peer_screen = render_text(&mut app, 110, 34);
        assert!(peer_screen.contains("Peer Telemetry"), "{peer_screen}");
        let peer_footer = peer_screen.lines().last().unwrap_or("");
        assert!(
            peer_footer.contains("probe") && peer_footer.contains("reset ssh"),
            "{peer_footer}"
        );

        // Host with no connections omits empty Connections section.
        let mut host_only_snap = build_bootstrap_snapshot();
        host_only_snap.network.machine = "edge-node".to_string();
        host_only_snap.network.vpn = None;
        host_only_snap.network.wg = None;
        host_only_snap.network.tunnel = None;
        host_only_snap.network.alma = None;
        host_only_snap.network.peers = Vec::new();
        host_only_snap.herdr.dev_selected = false;
        let mut host_only_app = App::new(host_only_snap);
        host_only_app.set_tab(Tab::Network);
        assert_eq!(
            host_only_app.network_items,
            vec![NetworkItemKind::LocalHost]
        );
        let host_only_screen = render_text(&mut host_only_app, 110, 34);
        assert!(host_only_screen.contains("Hosts"), "{host_only_screen}");
        assert!(
            !host_only_screen.contains("Connections"),
            "{host_only_screen}"
        );
    }

    #[test]
    fn network_tab_renders_alma_connection_sixth_topology_node_and_masks_relay_url() {
        use ratatui::Terminal;
        use ratatui::backend::TestBackend;

        let render_text = |app: &mut App, w: u16, h: u16| -> String {
            let backend = TestBackend::new(w, h);
            let mut terminal = Terminal::new(backend).expect("test terminal");
            terminal
                .draw(|f| ui::render(f, app))
                .expect("render alma tab");
            let buf = terminal.backend().buffer();
            (0..h)
                .map(|y| (0..w).map(|x| buf[(x, y)].symbol()).collect::<String>())
                .collect::<Vec<_>>()
                .join("\n")
        };

        let snap = relay_fixture();

        let mut app = App::new(snap);
        app.set_tab(Tab::Network);
        assert_eq!(
            app.network_items,
            vec![NetworkItemKind::Connection(0), NetworkItemKind::LocalHost]
        );
        app.network_idx = 0;

        let screen = render_text(&mut app, 110, 42);
        assert!(screen.contains("Topology · Global"), "{screen}");
        assert!(screen.contains("v local routes"), "{screen}");
        assert!(screen.contains("Connections"), "{screen}");
        assert!(screen.contains("Alma Relay"), "{screen}");
        assert!(screen.contains("alma relay"), "{screen}");
        assert!(!screen.contains("┼ relay ▼"), "{screen}");
        assert!(screen.contains("Demo's iPhone"), "{screen}");
        assert!(screen.contains("Alma Mobile Relay"), "{screen}");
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
        handle_key(&mut app, KeyCode::Char('v'), KeyModifiers::NONE, &mut jobs);
        assert_eq!(app.topology_view, crate::tui::app::TopologyView::Local);
        let local_screen = render_text(&mut app, 110, 42);
        assert!(local_screen.contains("Topology · Local"), "{local_screen}");
        assert!(local_screen.contains("v global map"), "{local_screen}");
        assert!(local_screen.contains("host-a"), "{local_screen}");
        assert!(local_screen.contains("alma relay"), "{local_screen}");
        assert!(local_screen.contains("Demo's iPhone"), "{local_screen}");
        assert!(local_screen.contains("egress:"), "{local_screen}");

        // Narrow (78 cols) width renders cleanly in both Local and Global views without panic.
        let narrow_local = render_text(&mut app, 82, 24);
        assert!(narrow_local.contains("Topology · Local"), "{narrow_local}");

        app.mask_ips = true;
        let masked_local = render_text(&mut app, 110, 42);
        assert!(masked_local.contains("Topology · Local · Masked"), "{masked_local}");
        assert!(!masked_local.contains("Demo's iPhone"), "{masked_local}");
        assert!(masked_local.contains("iPhone #1"), "{masked_local}");

        handle_key(&mut app, KeyCode::Char('v'), KeyModifiers::NONE, &mut jobs);
        assert_eq!(app.topology_view, crate::tui::app::TopologyView::Layered);
        let masked_screen = render_text(&mut app, 110, 42);
        assert!(masked_screen.contains("Topology · Global · Masked"), "{masked_screen}");
        assert!(!masked_screen.contains("relay.secret.example.com"), "{masked_screen}");
        assert!(!masked_screen.contains("/private/path"), "{masked_screen}");
        assert!(!masked_screen.contains("Demo's iPhone"), "{masked_screen}");
        assert!(masked_screen.contains("https://***.com/*"), "{masked_screen}");
        assert!(masked_screen.contains("iPhone #1"), "{masked_screen}");

        // When local host-a is off and remote host-b is serving multibyte + multi-client devices,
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
                host: Some("host-b".to_string()),
            },
            crate::alma::AlmaClientDevice {
                name: "Lab iPad".to_string(),
                platform: "ios".to_string(),
                connected: true,
                transport: Some("relay".to_string()),
                host: Some("host-b".to_string()),
            },
        ];
        lap_alma.providers[1].clients = remote_clients.clone();
        lap_alma.clients = remote_clients;

        app.refresh_connections();
        let lap_screen = render_text(&mut app, 110, 42);
        assert!(lap_screen.contains("alma relay"), "{lap_screen}");
        assert!(lap_screen.contains("host-b:on"), "{lap_screen}");
        assert!(lap_screen.contains("local off · host-b"), "{lap_screen}");
        assert!(lap_screen.contains("+1"), "{lap_screen}");
        assert!(lap_screen.contains("╰"), "{lap_screen}");

        app.topology_view = crate::tui::app::TopologyView::Local;
        let lap_local_screen = render_text(&mut app, 110, 42);
        assert!(lap_local_screen.contains("alma via host-b"), "{lap_local_screen}");
        app.topology_view = crate::tui::app::TopologyView::Layered;

        let compact_screen = render_text(&mut app, 70, 16);
        assert!(compact_screen.contains("alma relay"), "{compact_screen}");

        // When local host-a is in standby and remote host-b serves a connected client,
        // the left list reflects active remote fleet state instead of "paired (idle)".
        let standby_alma = app.snapshot.network.alma.as_mut().unwrap();
        standby_alma.state = "standby".to_string();
        standby_alma.active = true;
        standby_alma.providers[0].state = "standby".to_string();
        standby_alma.providers[0].active = true;
        app.refresh_connections();
        let standby_screen = render_text(&mut app, 110, 42);
        assert!(standby_screen.contains("host-b:on"), "{standby_screen}");
        assert!(standby_screen.contains("local idle · host-b"), "{standby_screen}");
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

        let declared = vec!["host-a".to_string(), "mesh-hub".to_string()];
        let saved = vec![
            SavedHerdrMachine {
                id: "ssh:host-a".to_string(),
                label: "host-a".to_string(),
                target: "host-a".to_string(),
                session: "default".to_string(),
                enabled: true,
                selected: true,
            },
            SavedHerdrMachine {
                id: "ssh:ws-alt".to_string(),
                label: "host-a-mesh-hub".to_string(),
                target: "host-a-mesh-hub".to_string(),
                session: "default".to_string(),
                enabled: false,
                selected: false,
            },
        ];

        let make_test_data = || -> crate::model::ChezmoiData {
            let mut hosts = BTreeMap::new();
            hosts.insert(
                "host-b".to_string(),
                crate::model::HostSpec {
                    description: "Test host-b".to_string(),
                    bundles: Some(vec!["core".to_string(), "agents".to_string()]),
                    ..Default::default()
                },
            );
            hosts.insert(
                "host-a".to_string(),
                crate::model::HostSpec {
                    description: "Test host-a".to_string(),
                    bundles: Some(vec!["core".to_string(), "agents".to_string()]),
                    ..Default::default()
                },
            );
            hosts.insert(
                "mesh-hub".to_string(),
                crate::model::HostSpec {
                    description: "Test lab server".to_string(),
                    bundles: Some(vec!["core".to_string(), "agents".to_string()]),
                    ..Default::default()
                },
            );
            let mut network = crate::model::NetworkSpec::default();
            network.herdr.required.insert("host-b".into(), vec!["host-a".into(), "mesh-hub".into()]);
            network.herdr.required.insert("host-a".into(), vec!["mesh-hub".into()]);
            crate::model::ChezmoiData {
                network,
                host: "host-b".to_string(),
                theme: "rose-pine".to_string(),
                hosts,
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
        snap.herdr.machine = "host-b".to_string();
        snap.herdr.dev_selected = true;
        snap.herdr.required_peers = declared.clone();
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
        snap.herdr.entries = build_federation_entries(&declared, &[], &saved, &[]);

        let mut app = App::new(snap);
        assert_eq!(app.tab, Tab::Network);
        assert_eq!(app.network_idx, 0);
        assert_eq!(
            app.network_items[0],
            NetworkItemKind::HerdrFederation("declared:host-a".to_string())
        );
        assert_eq!(
            app.network_items[1],
            NetworkItemKind::HerdrFederation("declared:mesh-hub".to_string())
        );
        assert_eq!(
            app.network_items[2],
            NetworkItemKind::HerdrFederation("saved:ssh:ws-alt".to_string())
        );
        assert_eq!(app.network_items[3], NetworkItemKind::LocalHost);

        let saved_screen = render_text(&mut app, 110, 34);
        let fed_pos = saved_screen
            .find("Herdr Federation")
            .expect("Herdr Federation header");
        let hosts_pos = saved_screen.find("Hosts").expect("Hosts header");
        assert!(fed_pos < hosts_pos, "{saved_screen}");
        assert!(saved_screen.contains("Herdr · host-a"), "{saved_screen}");
        let saved_footer = saved_screen.lines().last().unwrap_or("");
        assert!(
            saved_footer.contains("disable")
                && saved_footer.contains("probe")
                && saved_footer.contains("reconnect")
                && saved_footer.contains("remove"),
            "{saved_footer}"
        );

        let mut probes = BTreeMap::new();
        probes.insert("ssh:host-a".to_string(), ("ready".to_string(), None));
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
                    vec!["network", "herdr", "reconnect", "ssh:host-a"]
                );
            }
            other => panic!("expected reconnect action, got {other:?}"),
        }
        handle_key(&mut app, KeyCode::Char('x'), KeyModifiers::NONE, &mut jobs);
        match app.pending_action.take() {
            Some(PendingAction::RunCommand { args, .. }) => {
                assert_eq!(args, vec!["network", "herdr", "remove", "ssh:host-a"]);
            }
            other => panic!("expected remove action, got {other:?}"),
        }

        // Declared but not added row (mesh-hub): Space -> dotfiles network herdr add mesh-hub --label mesh-hub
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
                    vec!["network", "herdr", "add", "mesh-hub", "--label", "mesh-hub"]
                );
            }
            other => panic!("expected add action, got {other:?}"),
        }

        handle_key(&mut app, KeyCode::Char('s'), KeyModifiers::NONE, &mut jobs);
        match app.pending_action.take() {
            Some(PendingAction::RunCommand { args, .. }) => {
                assert_eq!(args, vec!["network", "herdr", "sync"]);
            }
            other => panic!("expected sync action, got {other:?}"),
        }

        // Non-dev host omits Herdr Federation section on Network tab.
        let mut non_dev_snap = build_bootstrap_snapshot();
        non_dev_snap.data = Some(make_test_data());
        non_dev_snap.herdr.dev_selected = false;
        let mut non_dev_app = App::new(non_dev_snap);
        let non_dev_screen = render_text(&mut non_dev_app, 110, 34);
        assert!(
            !non_dev_screen.contains("Herdr Federation"),
            "{non_dev_screen}"
        );
        assert!(non_dev_screen.contains("Hosts"), "{non_dev_screen}");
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
        let main_doc = tmp.join("host-a.md");
        let storage_doc = tmp.join("host-a-storage.md");
        std::fs::write(&main_doc, "# Host A Overview\n\n- **GPU**: `RTX 4080`\n").unwrap();
        std::fs::write(&storage_doc, "# Storage Layout\n\n- Primary NVMe root\n").unwrap();

        let mut hosts = BTreeMap::new();
        hosts.insert(
            "host-a".to_string(),
            crate::model::HostSpec {
                description: "Test desktop".to_string(),
                bundles: Some(vec!["core".to_string(), "dev".to_string()]),
                manage_system: Some(true),
                herdr_server: Some(false),
                docs: ".agents/skills/machines/references/host-a.md".to_string(),
                ..Default::default()
            },
        );
        let mut profiles = BTreeMap::new();
        profiles.insert(
            "container".to_string(),
            crate::model::ProfileSpec {
                description: "Ephemeral CI container".to_string(),
                bundles: vec!["core".to_string()],
                manage_system: false,
                ..Default::default()
            },
        );

        let mut snap = build_bootstrap_snapshot();
        snap.report.checks.chezmoi.machine = Some("host-a".to_string());
        snap.data = Some(crate::model::ChezmoiData {
            host: "host-a".to_string(),
            theme: "rose-pine".to_string(),
            profiles,
            hosts,
            ..Default::default()
        });

        let mut app = App::new(snap);
        for path in [&main_doc, &storage_doc] {
            app.machine_doc_cache
                .insert(path.clone(), Ok(std::fs::read_to_string(path).unwrap()));
        }
        app.machine_docs.insert(
            "host-a".to_string(),
            MachineDocAvailability::Available(vec![
                MachineDocPage {
                    slug: "overview".to_string(),
                    label: "Overview".to_string(),
                    rel_path: ".agents/skills/machines/references/host-a.md".to_string(),
                    abs_path: main_doc.clone(),
                },
                MachineDocPage {
                    slug: "storage".to_string(),
                    label: "Storage".to_string(),
                    rel_path: ".agents/skills/machines/references/host-a-storage.md"
                        .to_string(),
                    abs_path: storage_doc.clone(),
                },
            ]),
        );
        app.set_tab(Tab::Machines);

        let screen = render_text(&mut app, 120, 34);
        assert!(screen.contains("Managed Hosts"), "{screen}");
        assert!(screen.contains("Profiles"), "{screen}");
        assert!(!screen.contains("Herdr Federation"), "{screen}");
        assert!(screen.contains("herdr-server:off"), "{screen}");
        assert!(screen.contains("Host A Overview"), "{screen}");
        assert!(screen.contains("RTX 4080"), "{screen}");
        app.snapshot.data.as_mut().unwrap().overlay.attached = true;
        let attached = render_text(&mut app, 180, 40);
        assert!(attached.contains("dotfiles overlay edit --tier shared"), "{attached}");
        app.snapshot.data.as_mut().unwrap().overlay.attached = false;
        assert!(
            screen.contains("Overview") && screen.contains("Storage"),
            "{screen}"
        );
        let tabs = screen
            .lines()
            .find(|line| line.contains("Overview  Storage"))
            .unwrap();
        assert!(tabs.ends_with("[/] page   e edit "), "{tabs}");
        let (rect, _) = app
            .click_targets
            .iter()
            .find(|(_, target)| matches!(target, app::ClickTarget::MachinePage(1)))
            .copied()
            .unwrap();
        app.inspector_scroll = 5;
        handle_mouse(
            &mut app,
            MouseEventKind::Down(MouseButton::Left),
            Position::new(rect.x, rect.y),
        );
        assert_eq!((app.machine_doc_tab_idx, app.inspector_scroll), (1, 0));
        app.machine_doc_tab_idx = 0;

        // One cell short of fitting the complete hint: omit it, not just its last character.
        let narrow = render_text(&mut app, 38, 34);
        let tabs = narrow
            .lines()
            .find(|line| line.contains("Overview  Storage"))
            .unwrap();
        assert!(tabs.trim_end().ends_with("Storage"), "{tabs}");

        // `]` switches to Storage sub-page; `e` schedules $EDITOR for Storage doc.
        let mut jobs = Jobs::default();
        handle_key(&mut app, KeyCode::Char(']'), KeyModifiers::NONE, &mut jobs);
        assert_eq!(app.machine_doc_tab_idx, 1);
        let storage_screen = render_text(&mut app, 120, 34);
        assert!(
            storage_screen.contains("Storage Layout"),
            "{storage_screen}"
        );
        assert!(
            storage_screen.contains("Primary NVMe root"),
            "{storage_screen}"
        );

        handle_key(&mut app, KeyCode::Char('e'), KeyModifiers::NONE, &mut jobs);
        let path = storage_doc.to_string_lossy();
        match crate::overlay::writable(crate::overlay::Tier::Shared) {
            Err(err) => {
                assert!(app.pending_action.is_none());
                assert_eq!(app.status_msg, Some(err.to_string()));
            }
            Ok(overlay) => {
                let Some(PendingAction::RunCommand { label, args, .. }) = app.pending_action.take() else {
                    panic!("expected editor action");
                };
                if overlay.is_some() {
                    assert!(label.contains("dotfiles overlay edit --tier shared --apply"), "{label}");
                    assert_eq!(args, ["overlay", "edit", "--tier", "shared", "--apply", &path]);
                } else {
                    assert!(label.contains("chezmoi re-add"), "{label}");
                    assert_eq!(args, [path.as_ref()]);
                }
            }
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
        std::fs::write(&proxy_doc, "# Shared Proxy\n\n- direct route\n").unwrap();
        app.mask_ips = false;
        for path in [&net_doc, &proxy_doc] {
            app.machine_doc_cache
                .insert(path.clone(), Ok(std::fs::read_to_string(path).unwrap()));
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
        assert!(shared_screen.contains("Shared Docs"), "{shared_screen}");
        assert!(
            shared_screen.contains("Shared · Network Docs"),
            "{shared_screen}"
        );
        assert!(
            shared_screen.contains("Alma relay overview"),
            "{shared_screen}"
        );
        handle_key(&mut app, KeyCode::Char(']'), KeyModifiers::NONE, &mut jobs);
        let shared_proxy_screen = render_text(&mut app, 120, 34);
        assert!(shared_proxy_screen.contains("direct route"), "{shared_proxy_screen}");

        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn public_only_machines_tab_lists_profiles_without_zero_hosts() {
        use ratatui::Terminal;
        use ratatui::backend::TestBackend;

        let mut data: crate::model::ChezmoiData =
            basic_toml::from_str(include_str!("../../../.chezmoidata/profiles.toml")).unwrap();
        data.profile = "desktop".into();
        let mut snap = build_bootstrap_snapshot();
        snap.report.checks.chezmoi.machine = Some("desktop".into());
        snap.data = Some(data);

        let mut app = App::new(snap);
        app.set_tab(Tab::Machines);

        let backend = TestBackend::new(120, 34);
        let mut terminal = Terminal::new(backend).expect("test terminal");
        terminal.draw(|f| ui::render(f, &mut app)).expect("render");
        let buf = terminal.backend().buffer();
        let screen: String = (0..34)
            .map(|y| (0..120).map(|x| buf[(x, y)].symbol()).collect::<String>())
            .collect::<Vec<_>>()
            .join("\n");

        assert!(screen.contains("Profiles"), "{screen}");
        assert!(screen.contains("4 profiles"), "{screen}");
        assert!(!screen.contains("0 hosts"), "{screen}");
        assert!(!screen.contains("Managed Hosts"), "{screen}");
        assert!(screen.contains("public profile"), "{screen}");
    }

    #[test]
    fn agents_and_software_have_separate_actions_and_filters() {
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
        app.set_tab(Tab::Agents);
        assert_eq!(app.selected_tool_item(), Some(ToolItemKind::JailDefaults));
        app.move_down();
        assert_eq!(
            app.selected_tool_item(),
            Some(ToolItemKind::Agent("claude"))
        );
        let agent_screen = render_text(&mut app, 110, 34);
        assert!(agent_screen.contains("Agent · claude"), "{agent_screen}");
        assert!(!agent_screen.contains("ripgrep"));
        let agent_footer = agent_screen.lines().last().unwrap_or("");
        assert!(
            agent_footer.contains("jail dry-run") && agent_footer.contains("skills"),
            "{agent_footer}"
        );

        app.agents.query = "claude".into();
        app.set_tab(Tab::Software);
        assert!(app.software.query.is_empty());
        assert_eq!(app.selected_tool_item(), Some(ToolItemKind::Toolchain(0)));
        let tc_screen = render_text(&mut app, 110, 34);
        assert!(tc_screen.contains("Package Detail"), "{tc_screen}");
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
        app.software.query = "outdated".to_string();
        app.clamp_tools_idx();
        assert_eq!(app.filtered_tool_items(), vec![ToolItemKind::Toolchain(0)]);

        // Clearing badges after a mutating upgrade removes stale indicators and clamps selection.
        app.clear_upgrade_badges();
        assert!(app.filtered_tool_items().is_empty());
        assert_eq!(app.software.index, 0);

        // Filter narrows cleanly across both groups.
        app.software.query = "ripgrep".to_string();
        app.clamp_tools_idx();
        assert_eq!(app.filtered_tool_items(), vec![ToolItemKind::Toolchain(0)]);
    }

    #[test]
    fn provider_foreground_toast_masks_raw_output_when_privacy_enabled() {
        use crate::hardware_providers::ActionOutcome;

        let (ok, masked_ok) = provider_foreground_toast(
            "dotfiles hardware run keymap toggle",
            Ok(ActionOutcome::Success {
                message: "secret-serial-123".into(),
            }),
            true,
        );
        assert!(ok);
        assert_eq!(masked_ok, "Hardware action completed.");
        assert!(!masked_ok.contains("secret-serial-123"));

        let (ok, masked_fail) = provider_foreground_toast(
            "dotfiles hardware run keymap toggle",
            Ok(ActionOutcome::Failed {
                code: 2,
                message: "secret-stderr-456".into(),
            }),
            true,
        );
        assert!(!ok);
        assert_eq!(masked_fail, "Hardware action failed.");
        assert!(!masked_fail.contains("secret-stderr-456"));

        let (ok, masked_err) = provider_foreground_toast(
            "dotfiles hardware run keymap toggle",
            Err(anyhow::anyhow!("secret-path-789")),
            true,
        );
        assert!(!ok);
        assert_eq!(masked_err, "Hardware action failed.");
        assert!(!masked_err.contains("secret-path-789"));

        let (ok, raw_ok) = provider_foreground_toast(
            "dotfiles hardware run keymap toggle",
            Ok(ActionOutcome::Success {
                message: "toggled cleanly".into(),
            }),
            false,
        );
        assert!(ok);
        assert_eq!(raw_ok, "toggled cleanly");
    }
}
