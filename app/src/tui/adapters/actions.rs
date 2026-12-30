//! In-process control handlers. Only Jobs and suspended-terminal actions run probes or commands.
use super::{Control, tunnel_toast};
use crate::tui::{
    app::{App, PauseMode, PendingAction, Toast},
    cards::ActionKey,
    clean_mux_in_tui, current_dotfiles_exe, edit_config,
    jobs::{Jobs, Update},
};
use crate::{
    hardware_providers::{self, ActionOutcome, ProviderActionMode},
    host,
    infra::home_dir,
    network,
};
use std::path::{Path, PathBuf};

pub fn dispatch(app: &mut App, jobs: &mut Jobs, kind: Control, key: ActionKey) {
    use ActionKey::*;
    match (kind, key) {
        (Control::Tunnel, Toggle | Restart) => {
            let Some(ts) = &app.snapshot.network.tunnel else {
                return;
            };
            let targets: Vec<String> = ts.entries.iter().map(|e| e.target.clone()).collect();
            if targets.is_empty() {
                app.status_msg = Some("No reverse SSH tunnel targets configured.".to_string());
                return;
            }
            let enable = !ts
                .entries
                .iter()
                .any(|e| network::tunnel_is_running_or_retrying(&e.service_state));
            let (action, pending, done) = match key {
                Restart => ("restart", "Restarting", "Restarted"),
                _ if enable => ("start", "Starting", "Started"),
                _ => ("stop", "Stopping", "Stopped"),
            };
            app.show_toast(tunnel_toast(app, &targets, pending));
            let success = tunnel_toast(app, &targets, done);
            let failure = tunnel_toast(app, &targets, &format!("Failed to {action}"));
            jobs.change(app, move || {
                let result = if key == Restart {
                    network::restart_tunnel_targets(&targets)
                } else {
                    network::set_tunnel_targets(&targets, enable)
                };
                if matches!(result, Ok(true)) { success } else { failure }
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
                let [pending, success, failure] = super::vpn_disconnect_toasts(&display);
                app.show_toast(pending);
                jobs.change(app, move || {
                    if crate::vpn::set_vpn_targets_off(&targets, &catalog) {
                        success
                    } else {
                        failure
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
        (Control::Mesh, Toggle | Restart) => {
            let verb = if key == Toggle { "toggle" } else { "restart" };
            app.pending_action = Some(PendingAction::RunCommand {
                label: format!("dotfiles network mesh {verb}"),
                prog: current_dotfiles_exe(),
                args: vec!["network".into(), "mesh".into(), verb.into()],
                pause: PauseMode::OnError,
            });
        }
        (Control::Wg, Toggle) => {
            let Some(wg) = &app.snapshot.network.wg else {
                return;
            };
            let wg_name = app.snapshot.network.wg_name().to_owned();
            if wg.state == "uninitialized" {
                let hint = "uninitialized: run `dotfiles network wg bootstrap` on an initiator host.";
                app.show_toast(Toast::private(format!("{wg_name} {hint}"), format!("WireGuard {hint}")));
                return;
            }
            let enable = !(wg.active
                || wg.enabled
                || matches!(wg.service_state.as_str(), "activating" | "reloading"));
            let verb = if enable { "Enabling" } else { "Disabling" };
            app.show_toast(Toast::private(
                format!("{verb} {wg_name}..."),
                format!("{verb} WireGuard..."),
            ));
            jobs.change(app, move || match crate::wg::set_wg_inline(enable) {
                Ok(title) => {
                    let state = if !enable {
                        "OFF (fallback active)"
                    } else if title.contains("standby") {
                        "STANDBY (armed for campus)"
                    } else {
                        "ON"
                    };
                    Toast::private(format!("{wg_name}: {state}"), format!("WireGuard: {state}"))
                }
                Err(err) => super::wg_failure(&wg_name, "toggle", &err),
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
        (Control::Wg, Restart) => {
            let wg_name = app.snapshot.network.wg_name().to_owned();
            app.show_toast(Toast::private(
                format!("Restarting {wg_name}..."),
                "Restarting WireGuard...".into(),
            ));
            jobs.change(app, move || match crate::wg::restart_wg_inline() {
                Ok(_) => Toast::private(format!("Restarted {wg_name}."), "Restarted WireGuard.".into()),
                Err(err) => super::wg_failure(&wg_name, "restart", &err),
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
        (Control::Alma, Edit) => {
            jobs.run(app, || {
                match crate::alma::ensure_relay_url_file_for_edit() {
                    Ok(path) => Update::Foreground(edit_config(path)),
                    Err(err) => Update::Message(Toast::private(
                        format!("Failed to prepare Alma relay URL file: {err:#}"),
                        "Failed to prepare Alma relay URL file.".into(),
                    )),
                }
            });
        }
        (Control::Vpn, Edit) => {
            let source_root = app
                .snapshot
                .report
                .checks
                .chezmoi
                .source_path
                .as_deref()
                .map(PathBuf::from)
                .unwrap_or_else(|| home_dir().join(".local/share/chezmoi"));
            match crate::overlay::edit_path(&source_root, ".chezmoidata/network.toml") {
                Ok(path) => app.pending_action = Some(edit_config(path)),
                Err(err) => app.status_msg = Some(format!("VPN edit rejected: {err}")),
            }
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

fn resolve_live_trusted(custom_home: Option<&Path>, fallback_trusted: &[String]) -> Vec<String> {
    match custom_home {
        None => {
            let data = host::deployed_local_host_data(&home_dir());
            hardware_providers::trusted_providers_local(data.as_ref())
        }
        Some(home) => {
            if home.join(".config/dotfiles/context.json").exists() {
                let data = host::deployed_context_data_in_home(home);
                hardware_providers::trusted_providers_with_overrides(data.as_ref(), None)
            } else {
                fallback_trusted.to_vec()
            }
        }
    }
}

fn collect_refreshed_host_report(
    custom_home: Option<&Path>,
    fallback_trusted: &[String],
) -> host::HostReport {
    let trusted = resolve_live_trusted(custom_home, fallback_trusted);
    match custom_home {
        Some(home) => host::collect_report_with_trusted(home, &trusted),
        None => {
            let mut report = host::collect_report_with_trusted(&home_dir(), &trusted);
            report.provider_home = None;
            report
        }
    }
}

fn refresh_hardware(
    app: &mut App,
    jobs: &mut Jobs,
    work: impl FnOnce() -> String + Send + 'static,
) {
    let custom_home = app.snapshot.host.provider_home.clone();
    let fallback_trusted = app.snapshot.host.trusted_provider_ids.clone();
    jobs.run(app, move || {
        let message = work();
        let report = collect_refreshed_host_report(custom_home.as_deref(), &fallback_trusted);
        Update::Hardware(Box::new(report), message.into())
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
            match crate::overlay::edit_path(&source_root, &rel) {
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
            let custom_home = app.snapshot.host.provider_home.as_deref();
            let trusted =
                resolve_live_trusted(custom_home, &app.snapshot.host.trusted_provider_ids);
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
            let fallback_trusted = app.snapshot.host.trusted_provider_ids.clone();
            let custom_home = app.snapshot.host.provider_home.clone();
            let home = app.snapshot.host.provider_home_dir();
            let label = format!("dotfiles hardware run {provider_id} {action_id}");
            app.status_msg = Some(format!("Running {provider_id} {action_id}..."));
            jobs.run(app, move || {
                let live_trusted =
                    resolve_live_trusted(custom_home.as_deref(), &fallback_trusted);
                match hardware_providers::run_provider_action(
                    &home,
                    &provider_id,
                    &action_id,
                    false,
                    &live_trusted,
                ) {
                    Ok(ActionOutcome::NeedsForeground) => {
                        Update::Foreground(PendingAction::RunProvider {
                            label,
                            provider_id,
                            action_id,
                            pause,
                        })
                    }
                    Ok(outcome @ (ActionOutcome::Success { .. } | ActionOutcome::Failed { .. })) => {
                        let report = collect_refreshed_host_report(
                            custom_home.as_deref(),
                            &fallback_trusted,
                        );
                        let toast = match outcome {
                            ActionOutcome::Success { message } =>
                                Toast::private(message, "Hardware action completed.".into()),
                            ActionOutcome::Failed { message, .. } => Toast::private(
                                format!("{provider_id} {action_id} failed: {message}"),
                                "Hardware action failed.".into(),
                            ),
                            ActionOutcome::NeedsForeground => unreachable!(),
                        };
                        Update::Hardware(Box::new(report), toast)
                    }
                    Err(err) => Update::Message(Toast::private(
                        format!("{provider_id} {action_id} blocked: {err:#}"),
                        "Hardware action failed.".into(),
                    )),
                }
            });
        }
    }
}
