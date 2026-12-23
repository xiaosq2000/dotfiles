use crate::hardware_providers::{
    self, ActionOutcome, NONINTERACTIVE_ENV_VAR, ProviderRecord, WireCardRow, WireState,
};
use crate::host::{
    BATTERY_CHARGE_TYPES_PATH, BATTERY_FULL_MARKER, DGPU_HELPER_PATH, LOGID_UNIT, REFRESH_USER_UNIT,
    collect_battery, collect_logid, collect_report_with_data, deployed_host_context, find_logid_bin,
    set_refresh_inline,
};
use crate::infra::home_dir;
use crate::keymap::{self, KeymapAction};
use crate::platform::unit_is_active;
use crate::ui::Ui;
use anyhow::Result;
use clap::Subcommand;
use std::env;
use std::path::Path;
use std::process::Command;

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
    /// Cap charging near 80% (Long_Life; survives suspend and reboot)
    Limit,
    /// Allow charging to 100% (Standard; persists until `battery limit`)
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

pub fn cmd_host(action: Option<HostAction>) -> Result<i32> {
    match action.unwrap_or(HostAction::Status { json: false }) {
        HostAction::Status { json } => cmd_status(json),
        HostAction::Tui => crate::tui::run_with_tab(crate::tui::app::Tab::Hardware),
        HostAction::Run {
            provider,
            action,
            json,
        } => cmd_run(&provider, action.as_deref().unwrap_or("status"), json),
        HostAction::Keymap { action } => {
            let (_, data) = deployed_host_context(&home_dir());
            let trusted = hardware_providers::trusted_providers(data.as_ref());
            if trusted.iter().any(|p| p == "keymap") {
                match action.unwrap_or(KeymapAction::Status { json: false }) {
                    KeymapAction::Status { json } => cmd_provider_status("keymap", json, &trusted),
                    KeymapAction::On => cmd_provider_run_action("keymap", "on", &trusted),
                    KeymapAction::Off => cmd_provider_run_action("keymap", "off", &trusted),
                    KeymapAction::Toggle => cmd_provider_run_action("keymap", "toggle", &trusted),
                    KeymapAction::Reload => cmd_provider_run_action("keymap", "reload", &trusted),
                }
            } else {
                keymap::cmd_keymap(action)
            }
        }
        HostAction::Dgpu { action } => {
            let (_, data) = deployed_host_context(&home_dir());
            let trusted = hardware_providers::trusted_providers(data.as_ref());
            if trusted.iter().any(|p| p == "dgpu") {
                match action.unwrap_or(DgpuAction::Status) {
                    DgpuAction::Status => cmd_dgpu_provider_status(&trusted),
                    DgpuAction::On => cmd_provider_run_action("dgpu", "on", &trusted),
                    DgpuAction::Off => cmd_provider_run_action("dgpu", "off", &trusted),
                }
            } else {
                cmd_dgpu(action.unwrap_or(DgpuAction::Status))
            }
        }
        HostAction::Battery { action } => {
            let (_, data) = deployed_host_context(&home_dir());
            let trusted = hardware_providers::trusted_providers(data.as_ref());
            if trusted.iter().any(|p| p == "battery") {
                match action.unwrap_or(BatteryAction::Status) {
                    BatteryAction::Status => cmd_provider_status("battery", false, &trusted),
                    BatteryAction::Limit => cmd_provider_run_action("battery", "limit", &trusted),
                    BatteryAction::Full => cmd_provider_run_action("battery", "full", &trusted),
                }
            } else {
                cmd_battery(action.unwrap_or(BatteryAction::Status))
            }
        }
        HostAction::Refresh { action } => {
            let (_, data) = deployed_host_context(&home_dir());
            let trusted = hardware_providers::trusted_providers(data.as_ref());
            if trusted.iter().any(|p| p == "refresh") {
                match action.unwrap_or(RefreshAction::Status) {
                    RefreshAction::Status => cmd_provider_status("refresh", false, &trusted),
                    RefreshAction::On => cmd_provider_run_action("refresh", "on", &trusted),
                    RefreshAction::Off => cmd_provider_run_action("refresh", "off", &trusted),
                    RefreshAction::Toggle => cmd_provider_run_action("refresh", "toggle", &trusted),
                }
            } else {
                cmd_refresh(action.unwrap_or(RefreshAction::Status))
            }
        }
        HostAction::Logid { action } => {
            let (_, data) = deployed_host_context(&home_dir());
            let trusted = hardware_providers::trusted_providers(data.as_ref());
            if trusted.iter().any(|p| p == "logid") {
                match action.unwrap_or(LogidAction::Status) {
                    LogidAction::Status => cmd_provider_status("logid", false, &trusted),
                    LogidAction::Restart => cmd_provider_run_action("logid", "restart", &trusted),
                }
            } else {
                cmd_logid(action.unwrap_or(LogidAction::Status))
            }
        }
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

fn cmd_run(provider: &str, action: &str, json_out: bool) -> Result<i32> {
    let (_, data) = deployed_host_context(&home_dir());
    let trusted = hardware_providers::trusted_providers(data.as_ref());
    if !hardware_providers::valid_id(provider) {
        Ui::stderr().print_err_stderr("invalid hardware provider id", Some(provider));
        return Ok(1);
    }
    if !trusted.iter().any(|p| p == provider) {
        Ui::stderr().print_err_stderr(
            &format!("hardware provider '{provider}' is not enabled"),
            Some("declare it in hardware_providers or run without DOTFILES_HARDWARE_BUILTIN=1"),
        );
        return Ok(1);
    }
    if action == "status" {
        cmd_provider_status(provider, json_out, &trusted)
    } else {
        cmd_provider_run_action(provider, action, &trusted)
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

fn cmd_provider_status(provider: &str, json_out: bool, trusted: &[String]) -> Result<i32> {
    let rec = hardware_providers::probe_single_provider(&home_dir(), provider, trusted);
    if !rec.ok {
        Ui::stderr().print_err_stderr(
            &format!("hardware provider '{provider}' failed"),
            rec.error.as_deref(),
        );
        return Ok(1);
    }
    render_provider_status(&rec, json_out)?;
    Ok(0)
}

fn cmd_dgpu_provider_status(trusted: &[String]) -> Result<i32> {
    let rec = hardware_providers::probe_single_provider(&home_dir(), "dgpu", trusted);
    if !rec.ok {
        Ui::stderr().print_err_stderr("hardware provider 'dgpu' failed", rec.error.as_deref());
        return Ok(1);
    }
    render_provider_status(&rec, false)?;
    Ok(if dgpu_status_failed(&rec) { 1 } else { 0 })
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
    let (bundles, data) = deployed_host_context(&home_dir());
    let report = collect_report_with_data(&bundles, data.as_ref());
    if json_out {
        println!("{}", serde_json::to_string_pretty(&report)?);
        return Ok(0);
    }

    let u = Ui::stdout();
    let sep = u.sep();
    u.print_header("hardware", Some(&report.system.os_pretty), None);
    u.print_submeta(&format!(
        "kernel {} · up {}",
        report.system.kernel, report.system.uptime
    ));
    println!();

    let mut any = false;
    for rec in &report.providers {
        any = true;
        u.print_status_row(
            wire_state_status(rec.state),
            &rec.id,
            &format_provider_summary(&u, rec),
        );
    }
    if !report.is_external_provider("keymap")
        && let Some(km) = &report.keymap
        && (report.desktop_selected || km.installed || km.config_present)
    {
        any = true;
        let (st, summary) = if !km.installed {
            ("warn", u.yellow("not installed"))
        } else if km.active {
            ("on", format!("{}{sep}{}", u.green("on"), u.dim("HHKB remap")))
        } else {
            ("off", format!("{}{sep}{}", u.dim("off"), u.dim("standard keyboard")))
        };
        u.print_status_row(st, "keymap", &summary);
    }
    if let Some(dgpu) = &report.dgpu {
        any = true;
        let st = match dgpu.setting.as_str() {
            "on" => "on",
            "off" => "off",
            _ => "warn",
        };
        let summary = format!(
            "{} {}{sep}{} {}{sep}{}",
            u.dim("setting"),
            dgpu.setting,
            u.dim("GNOME"),
            dgpu.gnome,
            u.dim(&dgpu.power)
        );
        u.print_status_row(st, "dgpu", &summary);
    }
    if let Some(bat) = &report.battery {
        any = true;
        let live = bat.live_mode.as_deref().unwrap_or("unavailable");
        let st = if !bat.available {
            "off"
        } else if bat.persistent_mode == "full" {
            "warn"
        } else {
            "ok"
        };
        let summary = format!(
            "{} {}{sep}{} {live}",
            u.dim("mode"),
            bat.persistent_mode,
            u.dim("live")
        );
        u.print_status_row(st, "battery", &summary);
    }
    if let Some(rf) = &report.refresh {
        any = true;
        let st = if rf.active { "on" } else { "off" };
        let summary = format!(
            "{} {}",
            if rf.active { u.green("on") } else { u.dim("off") },
            u.dim(&format!("({})", rf.service_state))
        );
        u.print_status_row(st, "refresh", &summary);
    }
    if let Some(lg) = &report.logid {
        any = true;
        let st = if lg.binary.is_none() {
            "warn"
        } else if lg.active {
            "on"
        } else {
            "off"
        };
        let bin = lg.binary.as_deref().unwrap_or("not installed");
        let state_str = if lg.active {
            u.green(&lg.service_state)
        } else {
            u.dim(&lg.service_state)
        };
        u.print_status_row(st, "logid", &format!("{state_str} {}", u.dim(&format!("({bin})"))));
    }
    if !any {
        u.print_submeta("no managed host hardware controls active on this profile");
    }
    Ok(0)
}

fn cmd_dgpu(action: DgpuAction) -> Result<i32> {
    if !Path::new(DGPU_HELPER_PATH).is_file() {
        Ui::stderr().print_err_stderr(
            "dgpu helper missing",
            Some(&format!("{DGPU_HELPER_PATH} — run `dotfiles sync` on laptop")),
        );
        return Ok(1);
    }
    let arg = match action {
        DgpuAction::Status => "status",
        DgpuAction::On => "on",
        DgpuAction::Off => "off",
    };
    let status = Command::new(DGPU_HELPER_PATH).arg(arg).status()?;
    Ok(status.code().unwrap_or(1))
}

fn cmd_battery(action: BatteryAction) -> Result<i32> {
    let u = Ui::stdout();
    let sep = u.sep();
    match action {
        BatteryAction::Status => {
            let Some(bat) = collect_battery(true) else {
                Ui::stderr().print_err_stderr("battery control unavailable", None);
                return Ok(1);
            };
            let st = if !bat.available {
                "off"
            } else if bat.persistent_mode == "full" {
                "warn"
            } else {
                "ok"
            };
            let mut parts = vec![
                format!("{} {}", u.dim("persistent"), bat.persistent_mode),
                format!(
                    "{} {}",
                    u.dim("live"),
                    bat.live_mode.as_deref().unwrap_or("unavailable")
                ),
            ];
            if !bat.available_modes.is_empty() {
                parts.push(format!(
                    "{} {}",
                    u.dim("modes"),
                    bat.available_modes.join(", ")
                ));
            }
            u.print_status_row(st, "battery", &parts.join(&sep));
            Ok(0)
        }
        BatteryAction::Limit => set_battery_mode(false),
        BatteryAction::Full => set_battery_mode(true),
    }
}

fn set_battery_mode(full: bool) -> Result<i32> {
    if !Path::new(BATTERY_CHARGE_TYPES_PATH).exists() {
        Ui::stderr().print_err_stderr(
            "battery sysfs missing",
            Some(&format!("{BATTERY_CHARGE_TYPES_PATH} not found on this host")),
        );
        return Ok(1);
    }
    let script = if full {
        format!(
            "mkdir -p /var/lib/dotfiles && touch {BATTERY_FULL_MARKER} && echo Standard > {BATTERY_CHARGE_TYPES_PATH}"
        )
    } else {
        format!(
            "rm -f {BATTERY_FULL_MARKER} && echo Long_Life > {BATTERY_CHARGE_TYPES_PATH}"
        )
    };
    let status = Command::new("sudo").args(["sh", "-c", &script]).status()?;
    if status.success() {
        let u = Ui::stdout();
        if full {
            u.print_ok(
                "battery full",
                Some("Standard ~100% — persists until `dotfiles hardware battery limit`"),
            );
        } else {
            u.print_ok(
                "battery limit",
                Some("Long_Life ~80% — enforced across suspend and reboot"),
            );
        }
    }
    Ok(status.code().unwrap_or(1))
}

fn cmd_refresh(action: RefreshAction) -> Result<i32> {
    let u = Ui::stdout();
    let uerr = Ui::stderr();
    match action {
        RefreshAction::Status => {
            let (active, state) = unit_is_active(REFRESH_USER_UNIT, true);
            u.print_status_row(
                if active { "on" } else { "off" },
                "refresh",
                &format!(
                    "{} {}",
                    if active { u.green("on") } else { u.dim("off") },
                    u.dim(&format!("{REFRESH_USER_UNIT} ({state})"))
                ),
            );
            Ok(0)
        }
        RefreshAction::On => {
            if set_refresh_inline(true)? {
                u.print_ok("refresh on", Some(REFRESH_USER_UNIT));
                Ok(0)
            } else {
                uerr.print_err_stderr("failed to start refresh unit", Some(REFRESH_USER_UNIT));
                Ok(1)
            }
        }
        RefreshAction::Off => {
            if set_refresh_inline(false)? {
                u.print_ok("refresh off", Some(REFRESH_USER_UNIT));
                Ok(0)
            } else {
                uerr.print_err_stderr("failed to stop refresh unit", Some(REFRESH_USER_UNIT));
                Ok(1)
            }
        }
        RefreshAction::Toggle => {
            let (active, _) = unit_is_active(REFRESH_USER_UNIT, true);
            let target = !active;
            if set_refresh_inline(target)? {
                u.print_ok(
                    if target { "refresh on" } else { "refresh off" },
                    Some(REFRESH_USER_UNIT),
                );
                Ok(0)
            } else {
                uerr.print_err_stderr("failed to toggle refresh unit", Some(REFRESH_USER_UNIT));
                Ok(1)
            }
        }
    }
}

fn cmd_logid(action: LogidAction) -> Result<i32> {
    let u = Ui::stdout();
    let sep = u.sep();
    match action {
        LogidAction::Status => {
            let st = collect_logid(true).expect("desktop flag forces Some");
            let icon_st = if st.binary.is_none() {
                "warn"
            } else if st.active {
                "on"
            } else {
                "off"
            };
            u.print_status_row(
                icon_st,
                "logid",
                &format!(
                    "{}{sep}{} {}{sep}{} {}",
                    if st.active {
                        u.green(&st.service_state)
                    } else {
                        u.dim(&st.service_state)
                    },
                    u.dim("bin"),
                    st.binary.as_deref().unwrap_or("not installed"),
                    u.dim("config"),
                    if st.config_present { "present" } else { "missing" }
                ),
            );
            Ok(0)
        }
        LogidAction::Restart => {
            if find_logid_bin().is_none() {
                Ui::stderr().print_err_stderr(
                    "logid is not installed",
                    Some("run `dotfiles sync`"),
                );
                return Ok(1);
            }
            let status = Command::new("sudo")
                .args(["systemctl", "restart", LOGID_UNIT])
                .status()?;
            if status.success() {
                u.print_ok("logid restarted", Some(LOGID_UNIT));
            }
            Ok(status.code().unwrap_or(1))
        }
    }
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
    fn dgpu_status_failed_matches_builtin_failure_conditions() {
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
