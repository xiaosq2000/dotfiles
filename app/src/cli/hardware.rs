use crate::infra::load_chezmoi_data;
use crate::platform::unit_is_active;
use crate::host::{
    BATTERY_CHARGE_TYPES_PATH, BATTERY_FULL_MARKER, DGPU_HELPER_PATH, LOGID_UNIT, REFRESH_USER_UNIT,
    collect_battery, collect_logid, collect_report, find_logid_bin, set_refresh_inline,
};
use crate::keymap::{self, KeymapAction};
use crate::ui::Ui;
use anyhow::Result;
use clap::Subcommand;
use std::path::Path;
use std::process::Command;

#[derive(Subcommand, Debug)]
pub enum HostAction {
    /// Show status of personal hardware & system controls on this machine (default)
    Status {
        /// Emit machine-readable JSON
        #[arg(long)]
        json: bool,
    },
    /// Open the interactive TUI directly on the Hardware controls tab
    Tui,
    /// Toggle or inspect the HHKB-style keyd keyboard remap (desktop)
    Keymap {
        #[command(subcommand)]
        action: Option<KeymapAction>,
    },
    /// Switch whether GNOME drives displays from the NVIDIA dGPU (laptop)
    Dgpu {
        #[command(subcommand)]
        action: Option<DgpuAction>,
    },
    /// Switch persistent battery charge cap between 80% (limit) and 100% (full)
    Battery {
        #[command(subcommand)]
        action: Option<BatteryAction>,
    },
    /// Control the 60 Hz-on-battery display refresh user service (laptop)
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
    /// Show persistent cap setting and live BAT0/charge_types state (default)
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
        HostAction::Keymap { action } => keymap::cmd_keymap(action),
        HostAction::Dgpu { action } => cmd_dgpu(action.unwrap_or(DgpuAction::Status)),
        HostAction::Battery { action } => cmd_battery(action.unwrap_or(BatteryAction::Status)),
        HostAction::Refresh { action } => cmd_refresh(action.unwrap_or(RefreshAction::Status)),
        HostAction::Logid { action } => cmd_logid(action.unwrap_or(LogidAction::Status)),
    }
}

fn current_host_bundles() -> Vec<String> {
    load_chezmoi_data()
        .ok()
        .and_then(|d| d.machines.get(&d.machine).map(|m| m.bundles.clone()))
        .unwrap_or_default()
}

fn cmd_status(json_out: bool) -> Result<i32> {
    let bundles = current_host_bundles();
    let report = collect_report(&bundles);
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
    if report.desktop_selected || report.keymap.installed || report.keymap.config_present {
        any = true;
        let (st, summary) = if !report.keymap.installed {
            ("warn", u.yellow("not installed"))
        } else if report.keymap.active {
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
