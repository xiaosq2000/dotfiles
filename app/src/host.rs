use crate::doctor::which;
use crate::process::{run_probe, run_capture_timeout};
use crate::keymap::{self, KeymapReport};
use anyhow::Result;
use serde::Serialize;
use std::fs;
use std::path::Path;
use std::process::{Command, Stdio};
use std::thread;
use std::time::Duration;

const SYSTEMCTL_QUERY_TIMEOUT: Duration = Duration::from_millis(1200);

pub const DGPU_HELPER_PATH: &str = "/usr/local/libexec/dgpu-display";
pub const BATTERY_CHARGE_TYPES_PATH: &str = "/sys/class/power_supply/BAT0/charge_types";
pub const BATTERY_FULL_MARKER: &str = "/var/lib/dotfiles/battery-full";
pub const BATTERY_LIMIT_UNIT: &str = "battery-charge-limit.service";
pub const REFRESH_USER_UNIT: &str = "refresh-rate-on-power.service";
pub const LOGID_UNIT: &str = "logid.service";
pub const LOGID_CONFIG_PATH: &str = "/etc/logid.cfg";

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct DgpuStatus {
    pub helper_present: bool,
    pub pci: Option<String>,
    pub setting: String,
    pub gnome: String,
    pub power: String,
    pub open_by: String,
    pub advice: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct BatteryStatus {
    pub available: bool,
    pub persistent_mode: String,
    pub live_mode: Option<String>,
    pub available_modes: Vec<String>,
    pub service_enabled: Option<bool>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct RefreshStatus {
    pub unit_present: bool,
    pub active: bool,
    pub service_state: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct LogidStatus {
    pub binary: Option<String>,
    pub active: bool,
    pub service_state: String,
    pub config_present: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct HostSummary {
    pub os_pretty: String,
    pub kernel: String,
    pub uptime: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct HostReport {
    pub desktop_selected: bool,
    pub keymap: KeymapReport,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub dgpu: Option<DgpuStatus>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub battery: Option<BatteryStatus>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub refresh: Option<RefreshStatus>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub logid: Option<LogidStatus>,
    pub system: HostSummary,
}

pub fn collect_report(bundles: &[String]) -> HostReport {
    let desktop_selected = bundles.iter().any(|b| b == "desktop");
    let laptop_selected = bundles.iter().any(|b| b == "laptop");

    let (keymap, dgpu, battery, refresh, logid, system) = thread::scope(|scope| {
        let h_km = scope.spawn(keymap::collect_report);
        let h_dgpu = scope.spawn(move || collect_dgpu(laptop_selected));
        let h_bat = scope.spawn(move || collect_battery(laptop_selected));
        let h_ref = scope.spawn(move || collect_refresh(laptop_selected));
        let h_log = scope.spawn(move || collect_logid(desktop_selected));
        let h_sys = scope.spawn(collect_host_summary);
        (
            h_km.join().unwrap_or_else(|_| keymap::collect_bootstrap_report()),
            h_dgpu.join().ok().flatten(),
            h_bat.join().ok().flatten(),
            h_ref.join().ok().flatten(),
            h_log.join().ok().flatten(),
            h_sys.join().unwrap_or_else(|_| collect_host_summary()),
        )
    });

    HostReport {
        desktop_selected,
        keymap,
        dgpu,
        battery,
        refresh,
        logid,
        system,
    }
}

/// Zero-subprocess host snapshot for instant TUI first paint.
/// Uses pure file/sysfs/procfs reads; systemd/helper status hydrates asynchronously.
pub fn collect_bootstrap_report(bundles: &[String]) -> HostReport {
    let desktop_selected = bundles.iter().any(|b| b == "desktop");
    let laptop_selected = bundles.iter().any(|b| b == "laptop");

    let keymap = keymap::collect_bootstrap_report();
    let dgpu = {
        let helper_present = Path::new(DGPU_HELPER_PATH).is_file();
        if helper_present || laptop_selected {
            Some(DgpuStatus {
                helper_present,
                pci: None,
                setting: if helper_present {
                    "checking".to_string()
                } else {
                    "not-installed".to_string()
                },
                gnome: "checking".to_string(),
                power: "-".to_string(),
                open_by: "-".to_string(),
                advice: Vec::new(),
            })
        } else {
            None
        }
    };
    let battery = {
        let sysfs = Path::new(BATTERY_CHARGE_TYPES_PATH);
        if sysfs.exists() || laptop_selected {
            let persistent_mode = if Path::new(BATTERY_FULL_MARKER).exists() {
                "full".to_string()
            } else {
                "limit".to_string()
            };
            let (live_mode, available_modes) = fs::read_to_string(sysfs)
                .map(|text| parse_charge_types(&text))
                .unwrap_or((None, Vec::new()));
            Some(BatteryStatus {
                available: sysfs.exists(),
                persistent_mode,
                live_mode,
                available_modes,
                service_enabled: None,
            })
        } else {
            None
        }
    };
    let refresh = {
        let unit_file = crate::doctor::xdg_config_home(&crate::doctor::home_dir())
            .join("systemd/user")
            .join(REFRESH_USER_UNIT);
        let unit_present = unit_file.is_file();
        if unit_present || laptop_selected {
            Some(RefreshStatus {
                unit_present,
                active: false,
                service_state: "checking".to_string(),
            })
        } else {
            None
        }
    };
    let logid = {
        let binary = find_logid_bin();
        let config_present = Path::new(LOGID_CONFIG_PATH).is_file();
        if binary.is_some() || config_present || desktop_selected {
            Some(LogidStatus {
                service_state: if binary.is_some() {
                    "checking".to_string()
                } else {
                    "not-installed".to_string()
                },
                binary,
                active: false,
                config_present,
            })
        } else {
            None
        }
    };

    HostReport {
        desktop_selected,
        keymap,
        dgpu,
        battery,
        refresh,
        logid,
        system: collect_host_summary(),
    }
}

fn collect_host_summary() -> HostSummary {
    let os_pretty = fs::read_to_string("/etc/os-release")
        .ok()
        .and_then(|txt| {
            txt.lines()
                .find_map(|l| l.strip_prefix("PRETTY_NAME="))
                .map(|v| v.trim().trim_matches('"').to_string())
        })
        .unwrap_or_else(|| "Linux".to_string());

    let kernel = fs::read_to_string("/proc/sys/kernel/osrelease")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "-".to_string());
    let uptime = fs::read_to_string("/proc/uptime")
        .ok()
        .and_then(|txt| txt.split_whitespace().next()?.parse::<f64>().ok())
        .map(format_uptime)
        .unwrap_or_else(|| "-".to_string());

    HostSummary {
        os_pretty,
        kernel,
        uptime,
    }
}

fn format_uptime(secs: f64) -> String {
    let total = secs.max(0.0) as u64;
    let days = total / 86_400;
    let hours = (total % 86_400) / 3_600;
    let mins = (total % 3_600) / 60;
    if days > 0 {
        format!("{days}d {hours}h {mins}m")
    } else if hours > 0 {
        format!("{hours}h {mins}m")
    } else {
        format!("{mins}m")
    }
}

pub(crate) fn unit_is_active(unit: &str, user: bool) -> (bool, String) {
    if which("systemctl").is_none() {
        return (false, "unavailable".to_string());
    }
    let args: Vec<&str> = if user {
        vec!["--user", "is-active", unit]
    } else {
        vec!["is-active", unit]
    };
    let Some((_, out, _)) = run_capture_timeout("systemctl", &args, SYSTEMCTL_QUERY_TIMEOUT) else {
        return (false, "timeout".to_string());
    };
    let state = if out.is_empty() {
        "unknown".to_string()
    } else {
        out
    };
    (state == "active", state)
}

fn unit_is_enabled(unit: &str) -> Option<bool> {
    which("systemctl")?;
    let (rc, out, _) =
        run_capture_timeout("systemctl", &["is-enabled", unit], SYSTEMCTL_QUERY_TIMEOUT)?;
    match out.as_str() {
        "enabled" | "enabled-runtime" => Some(true),
        "disabled" | "masked" | "static" => Some(false),
        _ if rc == 0 => Some(true),
        _ => None,
    }
}

fn collect_dgpu(laptop_selected: bool) -> Option<DgpuStatus> {
    let helper_present = Path::new(DGPU_HELPER_PATH).is_file();
    if !helper_present && !laptop_selected {
        return None;
    }
    if !helper_present {
        return Some(DgpuStatus {
            helper_present: false,
            pci: None,
            setting: "not-installed".to_string(),
            gnome: "unknown".to_string(),
            power: "-".to_string(),
            open_by: "-".to_string(),
            advice: vec!["Run `dotfiles sync` to install /usr/local/libexec/dgpu-display.".to_string()],
        });
    }
    let (rc, out, err) = run_probe(DGPU_HELPER_PATH, &["status"]);
    if rc != 0 {
        let msg = if err.is_empty() {
            "dgpu-display failed".to_string()
        } else {
            err
        };
        return Some(DgpuStatus {
            helper_present: true,
            pci: None,
            setting: "error".to_string(),
            gnome: msg,
            power: "-".to_string(),
            open_by: "-".to_string(),
            advice: vec![],
        });
    }
    Some(parse_dgpu_output(&out))
}

/// Parse stdout of `/usr/local/libexec/dgpu-display status`.
pub fn parse_dgpu_output(output: &str) -> DgpuStatus {
    let mut pci = None;
    let mut setting = "unknown".to_string();
    let mut gnome = "unknown".to_string();
    let mut power = "-".to_string();
    let mut open_by = "-".to_string();
    let mut advice = Vec::new();

    for raw in output.lines() {
        let line = raw.trim();
        if line.is_empty() {
            continue;
        }
        if let Some(rest) = line.strip_prefix("dGPU") {
            pci = Some(rest.trim().to_string());
        } else if let Some(rest) = line.strip_prefix("setting") {
            setting = rest.trim().to_string();
        } else if let Some(rest) = line.strip_prefix("GNOME") {
            gnome = rest.trim().to_string();
        } else if let Some(rest) = line.strip_prefix("power") {
            power = rest.trim().to_string();
        } else if let Some(rest) = line.strip_prefix("open by") {
            open_by = rest.trim().to_string();
        } else {
            advice.push(line.to_string());
        }
    }

    DgpuStatus {
        helper_present: true,
        pci,
        setting,
        gnome,
        power,
        open_by,
        advice,
    }
}

pub fn collect_battery(laptop_selected: bool) -> Option<BatteryStatus> {
    let sysfs = Path::new(BATTERY_CHARGE_TYPES_PATH);
    if !sysfs.exists() && !laptop_selected {
        return None;
    }
    let persistent_mode = if Path::new(BATTERY_FULL_MARKER).exists() {
        "full".to_string()
    } else {
        "limit".to_string()
    };
    let (live_mode, available_modes) = fs::read_to_string(sysfs)
        .map(|text| parse_charge_types(&text))
        .unwrap_or((None, Vec::new()));
    let service_enabled = unit_is_enabled(BATTERY_LIMIT_UNIT);

    Some(BatteryStatus {
        available: sysfs.exists(),
        persistent_mode,
        live_mode,
        available_modes,
        service_enabled,
    })
}

/// Parse Linux `power_supply/BAT*/charge_types`, e.g. `"Fast Standard [Long_Life]"`.
pub fn parse_charge_types(content: &str) -> (Option<String>, Vec<String>) {
    let mut active = None;
    let mut all = Vec::new();
    for tok in content.split_whitespace() {
        if let Some(inner) = tok.strip_prefix('[').and_then(|t| t.strip_suffix(']')) {
            active = Some(inner.to_string());
            all.push(inner.to_string());
        } else {
            all.push(tok.to_string());
        }
    }
    (active, all)
}

fn collect_refresh(laptop_selected: bool) -> Option<RefreshStatus> {
    let unit_file = crate::doctor::xdg_config_home(&crate::doctor::home_dir())
        .join("systemd/user")
        .join(REFRESH_USER_UNIT);
    let unit_present = unit_file.is_file();
    if !unit_present && !laptop_selected {
        return None;
    }
    let (active, service_state) = unit_is_active(REFRESH_USER_UNIT, true);
    Some(RefreshStatus {
        unit_present,
        active,
        service_state,
    })
}

pub fn find_logid_bin() -> Option<String> {
    for candidate in ["/usr/local/bin/logid", "/usr/bin/logid"] {
        if Path::new(candidate).is_file() {
            return Some(candidate.to_string());
        }
    }
    which("logid").map(|p| p.to_string_lossy().into_owned())
}

pub fn collect_logid(desktop_selected: bool) -> Option<LogidStatus> {
    let binary = find_logid_bin();
    let config_present = Path::new(LOGID_CONFIG_PATH).is_file();
    if binary.is_none() && !config_present && !desktop_selected {
        return None;
    }
    let (active, service_state) = if binary.is_some() {
        unit_is_active(LOGID_UNIT, false)
    } else {
        (false, "not-installed".to_string())
    };
    Some(LogidStatus {
        binary,
        active,
        service_state,
        config_present,
    })
}

pub fn set_refresh_inline(enable: bool) -> Result<bool> {
    if which("systemctl").is_none() {
        return Ok(false);
    }
    let verb = if enable { "start" } else { "stop" };
    let st = Command::new("systemctl")
        .args(["--user", verb, REFRESH_USER_UNIT])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()?;
    Ok(st.success())
}

pub fn restart_refresh_inline() -> Result<bool> {
    if which("systemctl").is_none() {
        return Ok(false);
    }
    let st = Command::new("systemctl")
        .args(["--user", "restart", REFRESH_USER_UNIT])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()?;
    Ok(st.success())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_dgpu_display_status_output() {
        let sample = "\
dGPU      0000:01:00.0, /dev/dri/card1
setting   off
GNOME     ignores it
power     D3cold, suspended; awake 12% since boot
open by   nothing (your processes only)
Log out and back in to apply.
";
        let st = parse_dgpu_output(sample);
        assert!(st.helper_present);
        assert_eq!(st.pci.as_deref(), Some("0000:01:00.0, /dev/dri/card1"));
        assert_eq!(st.setting, "off");
        assert_eq!(st.gnome, "ignores it");
        assert_eq!(st.power, "D3cold, suspended; awake 12% since boot");
        assert_eq!(st.open_by, "nothing (your processes only)");
        assert_eq!(st.advice, vec!["Log out and back in to apply."]);
    }

    #[test]
    fn parses_battery_charge_types() {
        let (active, modes) = parse_charge_types("Fast Standard [Long_Life]\n");
        assert_eq!(active.as_deref(), Some("Long_Life"));
        assert_eq!(modes, vec!["Fast", "Standard", "Long_Life"]);

        let (active2, modes2) = parse_charge_types("Fast [Standard] Long_Life");
        assert_eq!(active2.as_deref(), Some("Standard"));
        assert_eq!(modes2, vec!["Fast", "Standard", "Long_Life"]);
    }
}
