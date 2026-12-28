use crate::hardware_providers::{
    self, ActionOutcome, NONINTERACTIVE_ENV_VAR, ProviderRecord, WireCardRow, WireState,
};
use crate::host::{collect_report_with_data, deployed_local_host_data};
use crate::infra::home_dir;
use crate::ui::Ui;
use anyhow::Result;
use clap::Subcommand;
use std::env;

#[derive(Subcommand, Debug)]
pub enum HostAction {
    /// Show status of configured hardware & system controls on this machine (default)
    Status {
        /// Emit machine-readable JSON
        #[arg(long)]
        json: bool,
    },
    /// Open the interactive TUI directly on the Hardware controls tab
    Tui,
    /// Run a configured hardware provider action (default: status)
    Run {
        /// Trusted provider id declared in hardware_providers
        provider: String,
        /// Provider action id or "status" (default: status)
        action: Option<String>,
        /// Emit machine-readable JSON (for status)
        #[arg(long)]
        json: bool,
    },
    /// Toggle or inspect the HHKB-style keyd keyboard remap
    Keymap {
        #[command(subcommand)]
        action: Option<KeymapAction>,
    },
    /// Switch whether GNOME drives displays from the NVIDIA dGPU
    Dgpu {
        #[command(subcommand)]
        action: Option<DgpuAction>,
    },
    /// Switch persistent battery charge cap between 80% (limit) and 100% (full)
    Battery {
        #[command(subcommand)]
        action: Option<BatteryAction>,
    },
    /// Control the 60 Hz-on-battery display refresh user service
    Refresh {
        #[command(subcommand)]
        action: Option<RefreshAction>,
    },
    /// Inspect or restart the Logitech HID++ daemon (logid)
    Logid {
        #[command(subcommand)]
        action: Option<LogidAction>,
    },
}

#[derive(Subcommand, Debug)]
pub enum KeymapAction {
    /// Show keyd service state, config status, and connected keyboards (default)
    Status {
        /// Emit machine-readable JSON
        #[arg(long)]
        json: bool,
    },
    /// Enable the HHKB keymap (start keyd.service)
    On,
    /// Disable the HHKB keymap and restore standard keys (stop keyd.service)
    Off,
    /// Toggle between HHKB keymap and standard keys
    Toggle,
    /// Reload /etc/keyd/default.conf into a running keyd service
    Reload,
}

#[derive(Subcommand, Debug)]
pub enum DgpuAction {
    /// Show dGPU display setting, GNOME state, and D3cold power telemetry (default)
    Status,
    /// Allow GNOME to drive HDMI/DisplayPort via the NVIDIA dGPU
    On,
    /// Have GNOME ignore the dGPU so it sleeps in D3cold (~8 W savings)
    Off,
}

#[derive(Subcommand, Debug)]
pub enum BatteryAction {
    /// Show persistent cap setting and live battery charge limit state (default)
    Status,
    /// Cap charging near 80% (BAT0 Long_Life persists across suspend and reboot)
    Limit,
    /// Allow charging to 100% (Standard; persists on BAT0 until `battery limit`)
    Full,
}

#[derive(Subcommand, Debug)]
pub enum RefreshAction {
    /// Show refresh-rate-on-power.service user unit status (default)
    Status,
    /// Start refresh-rate-on-power.service
    On,
    /// Stop refresh-rate-on-power.service
    Off,
    /// Toggle refresh-rate-on-power.service
    Toggle,
}

#[derive(Subcommand, Debug)]
pub enum LogidAction {
    /// Show logid.service and /etc/logid.cfg status (default)
    Status,
    /// Restart logid.service via sudo
    Restart,
}

#[derive(Clone, Copy)]
enum StatusMode {
    Standard { json: bool },
    DgpuExitSemantics,
}

pub fn cmd_host(action: Option<HostAction>) -> Result<i32> {
    match action.unwrap_or(HostAction::Status { json: false }) {
        HostAction::Status { json } => cmd_status(json),
        HostAction::Tui => crate::tui::run_with_tab(crate::tui::app::Tab::Hardware),
        HostAction::Run {
            provider,
            action,
            json,
        } => dispatch_provider(
            &provider,
            action.as_deref().unwrap_or("status"),
            StatusMode::Standard { json },
        ),
        HostAction::Keymap { action } => match action.unwrap_or(KeymapAction::Status { json: false })
        {
            KeymapAction::Status { json } => {
                dispatch_provider("keymap", "status", StatusMode::Standard { json })
            }
            KeymapAction::On => {
                dispatch_provider("keymap", "on", StatusMode::Standard { json: false })
            }
            KeymapAction::Off => {
                dispatch_provider("keymap", "off", StatusMode::Standard { json: false })
            }
            KeymapAction::Toggle => {
                dispatch_provider("keymap", "toggle", StatusMode::Standard { json: false })
            }
            KeymapAction::Reload => {
                dispatch_provider("keymap", "reload", StatusMode::Standard { json: false })
            }
        },
        HostAction::Dgpu { action } => match action.unwrap_or(DgpuAction::Status) {
            DgpuAction::Status => {
                dispatch_provider("dgpu", "status", StatusMode::DgpuExitSemantics)
            }
            DgpuAction::On => dispatch_provider("dgpu", "on", StatusMode::Standard { json: false }),
            DgpuAction::Off => {
                dispatch_provider("dgpu", "off", StatusMode::Standard { json: false })
            }
        },
        HostAction::Battery { action } => match action.unwrap_or(BatteryAction::Status) {
            BatteryAction::Status => {
                dispatch_provider("battery", "status", StatusMode::Standard { json: false })
            }
            BatteryAction::Limit => {
                dispatch_provider("battery", "limit", StatusMode::Standard { json: false })
            }
            BatteryAction::Full => {
                dispatch_provider("battery", "full", StatusMode::Standard { json: false })
            }
        },
        HostAction::Refresh { action } => match action.unwrap_or(RefreshAction::Status) {
            RefreshAction::Status => {
                dispatch_provider("refresh", "status", StatusMode::Standard { json: false })
            }
            RefreshAction::On => {
                dispatch_provider("refresh", "on", StatusMode::Standard { json: false })
            }
            RefreshAction::Off => {
                dispatch_provider("refresh", "off", StatusMode::Standard { json: false })
            }
            RefreshAction::Toggle => {
                dispatch_provider("refresh", "toggle", StatusMode::Standard { json: false })
            }
        },
        HostAction::Logid { action } => match action.unwrap_or(LogidAction::Status) {
            LogidAction::Status => {
                dispatch_provider("logid", "status", StatusMode::Standard { json: false })
            }
            LogidAction::Restart => {
                dispatch_provider("logid", "restart", StatusMode::Standard { json: false })
            }
        },
    }
}

fn load_trusted_for_provider(provider: &str) -> Option<Vec<String>> {
    if !hardware_providers::valid_id(provider) {
        Ui::stderr().print_err_stderr("invalid hardware provider id", Some(provider));
        return None;
    }
    let data = deployed_local_host_data(&home_dir());
    let trusted = hardware_providers::trusted_providers_local(data.as_ref());
    if !trusted.iter().any(|p| p == provider) {
        Ui::stderr().print_err_stderr(
            &format!("hardware provider '{provider}' is not enabled"),
            Some("declare it in hardware_providers and run `dotfiles sync`"),
        );
        return None;
    }
    Some(trusted)
}

fn dispatch_provider(provider: &str, action: &str, status_mode: StatusMode) -> Result<i32> {
    let Some(trusted) = load_trusted_for_provider(provider) else {
        return Ok(1);
    };
    if action == "status" {
        cmd_provider_status(provider, status_mode, &trusted)
    } else {
        cmd_provider_run_action(provider, action, &trusted)
    }
}

fn wire_state_status(state: WireState) -> &'static str {
    match state {
        WireState::On => "on",
        WireState::Off | WireState::Muted => "off",
        WireState::Warn => "warn",
        WireState::Error => "error",
        WireState::Info => "ok",
    }
}

fn format_provider_summary(u: &Ui, rec: &ProviderRecord) -> String {
    if !rec.ok {
        return u.red(rec.error.as_deref().unwrap_or("provider failed"));
    }
    if let Some(summary) = &rec.cli_summary
        && !summary.is_empty()
    {
        return summary.clone();
    }
    let sep = u.sep();
    let badge = match rec.state {
        WireState::On => u.green(&rec.state_label),
        WireState::Warn => u.yellow(&rec.state_label),
        WireState::Error => u.red(&rec.state_label),
        WireState::Info => u.cyan(&rec.state_label),
        WireState::Off | WireState::Muted => u.dim(&rec.state_label),
    };
    match (rec.state_label.is_empty(), rec.subtitle.is_empty()) {
        (true, true) => u.dim("ok"),
        (true, false) => rec.subtitle.clone(),
        (false, true) => badge,
        (false, false) => format!("{badge}{sep}{}", u.dim(&rec.subtitle)),
    }
}

fn dgpu_status_failed(rec: &ProviderRecord) -> bool {
    let Some(data) = rec.data.as_ref() else {
        return false;
    };
    let helper_missing = data.get("helper_present").and_then(|v| v.as_bool()) == Some(false);
    let setting_error = data.get("setting").and_then(|v| v.as_str()) == Some("error");
    helper_missing || setting_error
}

fn render_provider_status(rec: &ProviderRecord, json_out: bool) -> Result<()> {
    if json_out {
        if let Some(data) = &rec.data
            && !data.is_null()
        {
            println!("{}", serde_json::to_string_pretty(data)?);
        } else {
            println!("{}", serde_json::to_string_pretty(rec)?);
        }
        return Ok(());
    }

    let u = Ui::stdout();
    u.print_header(&rec.id, Some(&rec.title), None);
    println!();
    u.print_status_row(
        wire_state_status(rec.state),
        &rec.id,
        &format_provider_summary(&u, rec),
    );
    for row in &rec.rows {
        match row {
            WireCardRow::Kv { key, value } => u.print_kv(key, 16, value),
            WireCardRow::Section { title } => {
                println!();
                println!("  {}", u.dim(title));
            }
            WireCardRow::Text { text } => {
                if text.is_empty() {
                    println!();
                } else {
                    println!("    {text}");
                }
            }
            WireCardRow::Dim { text } => println!("    {}", u.dim(text)),
            WireCardRow::Warn { text } => println!("    {} {text}", u.yellow(u.glyphs.warn)),
            WireCardRow::Error { text } => println!("    {} {text}", u.red(u.glyphs.err)),
            WireCardRow::Device {
                id,
                name,
                status,
                state,
                hint,
            } => {
                let st = match state {
                    WireState::On => u.green(status),
                    WireState::Info => u.cyan(status),
                    WireState::Warn => u.yellow(status),
                    WireState::Error => u.red(status),
                    WireState::Off | WireState::Muted => u.dim(status),
                };
                println!(
                    "    {}  {name}  {st}{}",
                    u.cyan(&format!("{id:<9}")),
                    if hint.is_empty() {
                        String::new()
                    } else {
                        u.dim(hint)
                    }
                );
            }
        }
    }
    Ok(())
}

fn cmd_provider_status(
    provider: &str,
    status_mode: StatusMode,
    trusted: &[String],
) -> Result<i32> {
    let rec = hardware_providers::probe_single_provider(&home_dir(), provider, trusted);
    if !rec.ok {
        Ui::stderr().print_err_stderr(
            &format!("hardware provider '{provider}' failed"),
            rec.error.as_deref(),
        );
        return Ok(1);
    }
    let json_out = matches!(status_mode, StatusMode::Standard { json: true });
    render_provider_status(&rec, json_out)?;
    let failed = matches!(status_mode, StatusMode::DgpuExitSemantics) && dgpu_status_failed(&rec);
    Ok(if failed { 1 } else { 0 })
}

fn cmd_provider_run_action(provider: &str, action: &str, trusted: &[String]) -> Result<i32> {
    if !hardware_providers::valid_id(action) {
        Ui::stderr().print_err_stderr("invalid hardware action id", Some(action));
        return Ok(1);
    }
    let interactive = env::var(NONINTERACTIVE_ENV_VAR).as_deref() != Ok("1");
    match hardware_providers::run_provider_action(
        &home_dir(),
        provider,
        action,
        interactive,
        trusted,
    ) {
        Ok(ActionOutcome::Success { message }) => {
            if !interactive && !message.is_empty() {
                println!("{message}");
            }
            Ok(0)
        }
        Ok(ActionOutcome::NeedsForeground) => {
            Ui::stderr().print_err_stderr(
                &format!("{provider} {action}: interactive authentication required"),
                Some("re-run interactively without DOTFILES_NONINTERACTIVE=1"),
            );
            Ok(hardware_providers::AUTH_REQUIRED_EXIT_CODE)
        }
        Ok(ActionOutcome::Failed { code, message }) => {
            if !interactive && !message.is_empty() {
                Ui::stderr().print_err_stderr(&format!("{provider} {action}"), Some(&message));
            }
            Ok(code)
        }
        Err(err) => {
            Ui::stderr().print_err_stderr(
                &format!("hardware provider '{provider}'"),
                Some(&format!("{err:#}")),
            );
            Ok(1)
        }
    }
}

fn cmd_status(json_out: bool) -> Result<i32> {
    let data = deployed_local_host_data(&home_dir());
    let report = collect_report_with_data(data.as_ref());
    if json_out {
        println!("{}", serde_json::to_string_pretty(&report)?);
        return Ok(0);
    }

    let u = Ui::stdout();
    u.print_header("hardware", Some(&report.system.os_pretty), None);
    u.print_submeta(&format!(
        "kernel {} · up {}",
        report.system.kernel, report.system.uptime
    ));
    println!();

    if report.providers.is_empty() {
        u.print_submeta("no managed host hardware controls active on this profile");
    } else {
        for rec in &report.providers {
            u.print_status_row(
                wire_state_status(rec.state),
                &rec.id,
                &format_provider_summary(&u, rec),
            );
        }
    }
    Ok(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dgpu_record(data: Option<serde_json::Value>) -> ProviderRecord {
        let mut rec = ProviderRecord::bootstrap_placeholder("dgpu");
        rec.data = data;
        rec
    }

    #[test]
    fn dgpu_status_failed_checks_helper_and_setting_error() {
        assert!(dgpu_status_failed(&dgpu_record(Some(serde_json::json!({
            "helper_present": false,
            "setting": "not-installed"
        })))));
        assert!(dgpu_status_failed(&dgpu_record(Some(serde_json::json!({
            "helper_present": true,
            "setting": "error"
        })))));
        assert!(!dgpu_status_failed(&dgpu_record(Some(serde_json::json!({
            "helper_present": true,
            "setting": "off"
        })))));
        assert!(!dgpu_status_failed(&dgpu_record(Some(serde_json::json!({
            "helper_present": true,
            "setting": "on"
        })))));
        assert!(!dgpu_status_failed(&dgpu_record(None)));
    }
}
