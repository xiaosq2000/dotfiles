//! In-process control handlers. Only Jobs and suspended-terminal actions run probes or commands.
use super::Control;
use crate::tui::{
    app::{App, PauseMode, PendingAction},
    cards::ActionKey,
    clean_mux_in_tui, current_dotfiles_exe, edit_config,
    jobs::{Jobs, Update},
};
use crate::{
    hardware_providers::{self, ActionOutcome, ProviderActionMode},
    host,
    infra::home_dir,
    keymap, network,
};
use std::path::{Path, PathBuf};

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
    let Some(km) = &app.snapshot.host.keymap else {
        return;
    };
    if !km.installed {
        app.status_msg =
            Some("keyd is not installed — press 'a' to run `dotfiles sync`.".to_string());
        return;
    }
    let target_on = !km.active;
    if target_on && !km.config_present {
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
    let Some(km) = &app.snapshot.host.keymap else {
        return;
    };
    if !km.installed {
        app.status_msg =
            Some("keyd is not installed — press 'a' to run `dotfiles sync`.".to_string());
        return;
    }
    if !km.active {
        app.status_msg =
            Some("keyd is currently off — press Space/t to enable it first.".to_string());
        return;
    }
    manage_keymap(app, jobs, "restart");
}

fn collect_refreshed_host_report(
    custom_home: Option<&Path>,
    bundles: &[String],
    trusted: &[String],
) -> host::HostReport {
    match custom_home {
        Some(home) => host::collect_report_with_trusted(bundles, home, trusted),
        None => {
            let (deployed_bundles, deployed_data) = host::deployed_host_context(&home_dir());
            let effective_bundles = if deployed_data.is_some() {
                deployed_bundles
            } else {
                bundles.to_vec()
            };
            host::collect_report_with_data(&effective_bundles, deployed_data.as_ref())
        }
    }
}

fn refresh_hardware(
    app: &mut App,
    jobs: &mut Jobs,
    work: impl FnOnce() -> String + Send + 'static,
) {
    let bundles = app.snapshot.report.checks.chezmoi.bundles.clone();
    let custom_home = app.snapshot.host.provider_home.clone();
    let trusted = app.snapshot.host.trusted_provider_ids.clone();
    jobs.run(app, move || {
        let message = work();
        let report = collect_refreshed_host_report(custom_home.as_deref(), &bundles, &trusted);
        Update::Hardware(Box::new(report), message)
    });
}

pub fn dispatch_provider(
    app: &mut App,
    jobs: &mut Jobs,
    provider_id: String,
    action_id: String,
    mode: ProviderActionMode,
    pause: PauseMode,
    edit_path: Option<String>,
) {
    match mode {
        ProviderActionMode::Refresh => {
            refresh_hardware(app, jobs, || "Refreshed hardware telemetry.".into());
        }
        ProviderActionMode::Sync => {
            app.pending_action = Some(PendingAction::RunCommand {
                label: "dotfiles sync".to_string(),
                prog: current_dotfiles_exe(),
                args: vec!["sync".to_string()],
                pause: PauseMode::Always,
            });
        }
        ProviderActionMode::Edit => {
            let Some(rel) = edit_path.filter(|p| hardware_providers::valid_edit_path(p)) else {
                app.status_msg = Some("Invalid or missing edit path for provider.".to_string());
                return;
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
            match hardware_providers::resolve_edit_path(&source_root, &rel) {
                Ok(resolved) => app.pending_action = Some(edit_config(resolved)),
                Err(err) => {
                    app.status_msg = Some(if app.mask_ips {
                        "Edit path rejected.".to_string()
                    } else {
                        format!("Edit path rejected: {err}")
                    });
                }
            }
        }
        ProviderActionMode::Foreground => {
            let trusted = app.snapshot.host.trusted_provider_ids.clone();
            let home = app.snapshot.host.provider_home_dir();
            let label = format!("dotfiles hardware run {provider_id} {action_id}");
            match hardware_providers::build_foreground_command(
                &home,
                &provider_id,
                &action_id,
                pause,
                label,
                &trusted,
            ) {
                Ok(pending) => app.pending_action = Some(pending),
                Err(err) => {
                    app.status_msg = Some(if app.mask_ips {
                        "Hardware action failed.".to_string()
                    } else {
                        format!("{provider_id} {action_id} blocked: {err:#}")
                    });
                }
            }
        }
        ProviderActionMode::Background => {
            let trusted = app.snapshot.host.trusted_provider_ids.clone();
            let custom_home = app.snapshot.host.provider_home.clone();
            let home = app.snapshot.host.provider_home_dir();
            let bundles = app.snapshot.report.checks.chezmoi.bundles.clone();
            let mask = app.mask_ips;
            let label = format!("dotfiles hardware run {provider_id} {action_id}");
            app.status_msg = Some(format!("Running {provider_id} {action_id}..."));
            jobs.run(app, move || {
                match hardware_providers::run_provider_action(
                    &home,
                    &provider_id,
                    &action_id,
                    false,
                    &trusted,
                ) {
                    Ok(ActionOutcome::NeedsForeground) => {
                        Update::Foreground(PendingAction::RunProvider {
                            label,
                            provider_id,
                            action_id,
                            pause,
                            trusted,
                        })
                    }
                    Ok(outcome @ (ActionOutcome::Success { .. } | ActionOutcome::Failed { .. })) => {
                        let report = collect_refreshed_host_report(
                            custom_home.as_deref(),
                            &bundles,
                            &trusted,
                        );
                        let toast = match outcome {
                            ActionOutcome::Success { message } => {
                                if mask {
                                    "Hardware action completed.".to_string()
                                } else {
                                    message
                                }
                            }
                            ActionOutcome::Failed { message, .. } => {
                                if mask {
                                    "Hardware action failed.".to_string()
                                } else {
                                    format!("{provider_id} {action_id} failed: {message}")
                                }
                            }
                            ActionOutcome::NeedsForeground => unreachable!(),
                        };
                        Update::Hardware(Box::new(report), toast)
                    }
                    Err(err) => {
                        let toast = if mask {
                            "Hardware action failed.".to_string()
                        } else {
                            format!("{provider_id} {action_id} blocked: {err:#}")
                        };
                        Update::Message(toast)
                    }
                }
            });
        }
    }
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
        report.keymap = Some(keymap::collect_report());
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
