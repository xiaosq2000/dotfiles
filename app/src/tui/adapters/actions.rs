//! In-process control handlers. Only Jobs and suspended-terminal actions run probes or commands.
use super::Control;
use crate::tui::{
    app::{App, PauseMode, PendingAction},
    cards::ActionKey,
    clean_mux_in_tui, current_dotfiles_exe, edit_config,
    jobs::{Jobs, Update},
};
use crate::{host, infra::home_dir, keymap, network};
use std::path::PathBuf;

pub fn dispatch(app: &mut App, jobs: &mut Jobs, kind: Control, key: ActionKey) {
    use ActionKey::*;
    match (kind, key) {
        (Control::Tunnel, Toggle) => {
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
        (Control::Vpn, Toggle) => {
            let Some(vs) = &app.snapshot.network.vpn else {
                return;
            };
            let targets: Vec<String> = vs.entries.iter().map(|e| e.id.clone()).collect();
            if targets.is_empty() {
                app.status_msg = Some("No campus VPN profiles configured.".to_string());
                return;
            }
            let any_active = vs.entries.iter().any(|e| {
                matches!(
                    e.state.as_str(),
                    "on" | "standby" | "connecting" | "stalled"
                )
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
        (Control::Wg, Toggle) => {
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
            jobs.change(app, move || match crate::wg::set_wg_inline(enable) {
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
            });
        }
        (Control::Alma, Toggle) => {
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
            let enable =
                !(alma.active || matches!(alma.service_state.as_str(), "activating" | "reloading"));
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
        (Control::Keymap, Toggle) => toggle_keymap_in_tui(app, jobs),
        (Control::Dgpu, Toggle) => {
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
        (Control::Battery, Toggle) => {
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
        (Control::Refresh, Toggle) => {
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
        (Control::Logid, Toggle | Restart) => {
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
        (Control::Tunnel, Restart) => {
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
                    format!(
                        "Failed to restart reverse SSH tunnel(s): {}.",
                        targets.join(", ")
                    )
                }
            });
        }
        (Control::Wg, Restart) => {
            let wg_name = app.snapshot.network.wg_name().to_owned();
            app.status_msg = Some(format!("Restarting {wg_name}..."));
            jobs.change(app, move || match crate::wg::restart_wg_inline() {
                Ok(_) => format!("Restarted {wg_name}."),
                Err(err) => format!("Failed to restart {wg_name}: {err:#}"),
            });
        }
        (Control::Alma, Restart) => {
            let display = crate::alma::ALMA_DISPLAY_NAME;
            app.status_msg = Some(format!("Restarting {display}..."));
            jobs.change(app, move || match crate::alma::restart_alma_inline() {
                Ok(()) => format!("Restarted {display}."),
                Err(err) => format!("Failed to restart {display}: {err:#}"),
            });
        }
        (Control::Keymap, Restart) => reload_keymap_in_tui(app, jobs),
        (Control::Refresh, Restart) => {
            refresh_hardware(app, jobs, || {
                if matches!(host::restart_refresh_inline(), Ok(true)) {
                    "Restarted refresh-rate-on-power.service.".into()
                } else {
                    "Failed to restart refresh-rate-on-power.service.".into()
                }
            });
        }

        (Control::Dgpu, Restart) | (Control::Battery, Restart) => {
            refresh_hardware(app, jobs, || "Refreshed hardware telemetry.".into());
        }
        (Control::Alma, Edit) => {
            jobs.run(app, || {
                match crate::alma::ensure_relay_url_file_for_edit() {
                    Ok(path) => Update::Foreground(edit_config(path)),
                    Err(err) => {
                        Update::Message(format!("Failed to prepare Alma relay URL file: {err:#}"))
                    }
                }
            });
        }
        (_, Edit) => {
            let rel = match kind {
                Control::Keymap => "system/desktop/etc/keyd/default.conf",
                Control::Logid => "system/desktop/etc/logid.cfg",
                Control::Vpn => ".chezmoidata/vpns.toml",
                _ => return,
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
        (_, Sync | Pair) => {
            let args = if key == Sync {
                vec!["sync"]
            } else {
                vec!["network", "alma", "pair"]
            };
            app.pending_action = Some(PendingAction::RunCommand {
                label: format!("dotfiles {}", args.join(" ")),
                prog: current_dotfiles_exe(),
                args: args.into_iter().map(String::from).collect(),
                pause: PauseMode::Always,
            });
        }
        (_, Clean) => clean_mux_in_tui(app, jobs),
        _ => {}
    }
}
fn toggle_keymap_in_tui(app: &mut App, jobs: &mut Jobs) {
    if !app.snapshot.host.keymap.installed {
        app.status_msg =
            Some("keyd is not installed — press 'a' to run `dotfiles sync`.".to_string());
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
        app.status_msg =
            Some("keyd is not installed — press 'a' to run `dotfiles sync`.".to_string());
        return;
    }
    if !app.snapshot.host.keymap.active {
        app.status_msg =
            Some("keyd is currently off — press Space/t to enable it first.".to_string());
        return;
    }
    manage_keymap(app, jobs, "restart");
}

fn refresh_hardware(
    app: &mut App,
    jobs: &mut Jobs,
    work: impl FnOnce() -> String + Send + 'static,
) {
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
