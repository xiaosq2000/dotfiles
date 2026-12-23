use crate::hardware_providers::{self, ProviderRecord};
use crate::infra::{home_dir, which};
use crate::keymap::{self, KeymapReport};
use crate::model::ChezmoiData;
use crate::platform::{HostSummary, collect_host_summary, unit_is_active, unit_is_enabled};
use crate::process::run_probe;
use anyhow::Result;
use serde::Serialize;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::thread;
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
pub struct HostReport {
    pub desktop_selected: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub keymap: Option<KeymapReport>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub dgpu: Option<DgpuStatus>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub battery: Option<BatteryStatus>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub refresh: Option<RefreshStatus>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub logid: Option<LogidStatus>,
    #[serde(rename = "cards", default, skip_serializing_if = "Vec::is_empty")]
    pub providers: Vec<ProviderRecord>,
    #[serde(skip)]
    pub trusted_provider_ids: Vec<String>,
    #[serde(skip)]
    pub provider_home: Option<PathBuf>,
    pub system: HostSummary,
}

impl HostReport {
    pub fn is_external_provider(&self, id: &str) -> bool {
        self.trusted_provider_ids.iter().any(|p| p == id)
    }

    pub fn provider_home_dir(&self) -> PathBuf {
        self.provider_home.clone().unwrap_or_else(home_dir)
    }
}

pub fn host_bundles_for_data(data: Option<&ChezmoiData>) -> Vec<String> {
    let machine_override = std::env::var("DOTFILES_MACHINE").ok();
    host_bundles_for_data_with_override(data, machine_override.as_deref())
}

pub fn host_bundles_for_data_with_override(
    data: Option<&ChezmoiData>,
    machine_override: Option<&str>,
) -> Vec<String> {
    let Some(data) = data else {
        return Vec::new();
    };
    let active = crate::infra::active_machine_name_with_override(data, machine_override);
    data.machines
        .get(&active)
        .map(|m| m.bundles.clone())
        .unwrap_or_default()
}

pub fn deployed_host_context(home: &Path) -> (Vec<String>, Option<ChezmoiData>) {
    let (_, data) = crate::infra::deployed_context(home);
    let has_data =
        !data.machine.is_empty() || !data.machines.is_empty() || !data.bundles.is_empty();
    if !has_data {
        return (Vec::new(), None);
    }
    let bundles = host_bundles_for_data(Some(&data));
    (bundles, Some(data))
}

pub fn collect_report_with_data(bundles: &[String], data: Option<&ChezmoiData>) -> HostReport {
    let trusted = hardware_providers::trusted_providers(data);
    let mut report = collect_report_with_trusted(bundles, &home_dir(), &trusted);
    report.provider_home = None;
    report
}

pub fn collect_report_with_trusted(
    bundles: &[String],
    home: &Path,
    trusted: &[String],
) -> HostReport {
    let desktop_selected = bundles.iter().any(|b| b == "desktop");
    let laptop_selected = bundles.iter().any(|b| b == "laptop");
    let has_ext = |id: &str| trusted.iter().any(|p| p == id);
    let run_keymap = !has_ext("keymap");
    let run_dgpu = !has_ext("dgpu");
    let run_battery = !has_ext("battery");
    let run_refresh = !has_ext("refresh");
    let run_logid = !has_ext("logid");

    let (providers, keymap, dgpu, battery, refresh, logid, system) = thread::scope(|scope| {
        let h_prov = scope.spawn(move || hardware_providers::probe_providers(home, trusted));
        let h_km = scope.spawn(move || run_keymap.then(keymap::collect_report));
        let h_dgpu = scope.spawn(move || run_dgpu.then(|| collect_dgpu(laptop_selected)).flatten());
        let h_bat =
            scope.spawn(move || run_battery.then(|| collect_battery(laptop_selected)).flatten());
        let h_ref =
            scope.spawn(move || run_refresh.then(|| collect_refresh(laptop_selected)).flatten());
        let h_log =
            scope.spawn(move || run_logid.then(|| collect_logid(desktop_selected)).flatten());
        let h_sys = scope.spawn(collect_host_summary);
        (
            h_prov.join().unwrap_or_default(),
            h_km.join()
                .unwrap_or_else(|_| run_keymap.then(keymap::collect_bootstrap_report)),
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
        providers,
        trusted_provider_ids: trusted.to_vec(),
        provider_home: Some(home.to_path_buf()),
        system,
    }
}

/// Zero-subprocess host snapshot for instant TUI first paint.
/// Uses pure file/sysfs/procfs reads; systemd/helper status hydrates asynchronously.
#[cfg(test)]
pub fn collect_bootstrap_report(bundles: &[String]) -> HostReport {
    collect_bootstrap_report_with_data(bundles, None)
}

pub fn collect_bootstrap_report_with_data(
    bundles: &[String],
    data: Option<&ChezmoiData>,
) -> HostReport {
    let trusted = hardware_providers::trusted_providers(data);
    collect_bootstrap_report_with_trusted(bundles, &trusted)
}

pub fn collect_bootstrap_report_with_trusted(
    bundles: &[String],
    trusted: &[String],
) -> HostReport {
    let desktop_selected = bundles.iter().any(|b| b == "desktop");
    let laptop_selected = bundles.iter().any(|b| b == "laptop");
    let has_ext = |id: &str| trusted.iter().any(|p| p == id);

    let providers = hardware_providers::collect_bootstrap_cards(trusted);
    let keymap = (!has_ext("keymap")).then(keymap::collect_bootstrap_report);
    let dgpu = if has_ext("dgpu") {
        None
    } else {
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
    let battery = if has_ext("battery") {
        None
    } else {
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
    let refresh = if has_ext("refresh") {
        None
    } else {
        let unit_file = crate::infra::xdg_config_home(&home_dir())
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
    let logid = if has_ext("logid") {
        None
    } else {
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
        providers,
        trusted_provider_ids: trusted.to_vec(),
        provider_home: None,
        system: collect_host_summary(),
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
    let unit_file = crate::infra::xdg_config_home(&crate::infra::home_dir())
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

    #[test]
    fn host_report_mutual_exclusion_and_cards_json_serialization() {
        let bundles = vec!["desktop".to_string(), "laptop".to_string()];
        let all_ext: Vec<String> = ["keymap", "dgpu", "battery", "refresh", "logid"]
            .into_iter()
            .map(String::from)
            .collect();

        // When all five IDs are owned externally, built-in probes are suppressed and `cards` serializes.
        let ext_report = collect_bootstrap_report_with_trusted(&bundles, &all_ext);
        assert!(ext_report.keymap.is_none());
        assert!(ext_report.dgpu.is_none());
        assert!(ext_report.battery.is_none());
        assert!(ext_report.refresh.is_none());
        assert!(ext_report.logid.is_none());
        assert!(ext_report.is_external_provider("keymap"));
        assert_eq!(ext_report.providers.len(), 5);
        let ext_json: serde_json::Value = serde_json::to_value(&ext_report).unwrap();
        assert_eq!(ext_json["cards"].as_array().unwrap().len(), 5);
        assert!(ext_json.get("keymap").is_none());
        assert!(ext_json.get("trusted_provider_ids").is_none());

        // When built-in fallback is active (empty allowlist, e.g. DOTFILES_HARDWARE_BUILTIN=1),
        // built-in fields are populated and `cards` is omitted.
        let builtin_report = collect_bootstrap_report_with_trusted(&bundles, &[]);
        assert!(builtin_report.keymap.is_some());
        assert!(builtin_report.dgpu.is_some());
        assert!(builtin_report.battery.is_some());
        assert!(builtin_report.refresh.is_some());
        assert!(builtin_report.logid.is_some());
        assert!(builtin_report.providers.is_empty());
        let builtin_json: serde_json::Value = serde_json::to_value(&builtin_report).unwrap();
        assert!(builtin_json.get("keymap").is_some());
        assert!(builtin_json.get("cards").is_none());
    }

    #[test]
    fn dotfiles_machine_override_selects_matching_bundles_and_providers() {
        use crate::model::{BundleSpec, MachineSpec};
        use std::collections::BTreeMap;

        let mut bundles = BTreeMap::new();
        bundles.insert(
            "desktop".to_string(),
            BundleSpec {
                hardware_providers: vec!["keymap".into(), "logid".into()],
                ..Default::default()
            },
        );
        bundles.insert(
            "laptop".to_string(),
            BundleSpec {
                hardware_providers: vec!["dgpu".into(), "battery".into()],
                ..Default::default()
            },
        );
        let mut machines = BTreeMap::new();
        machines.insert(
            "workstation".to_string(),
            MachineSpec {
                bundles: vec!["core".into(), "desktop".into()],
                ..Default::default()
            },
        );
        machines.insert(
            "laptop".to_string(),
            MachineSpec {
                bundles: vec!["core".into(), "desktop".into(), "laptop".into()],
                hardware_providers: Some(vec!["dgpu".into(), "battery".into()]),
                ..Default::default()
            },
        );
        machines.insert(
            "server".to_string(),
            MachineSpec {
                bundles: vec!["core".into()],
                ..Default::default()
            },
        );
        let data = ChezmoiData {
            machine: "workstation".to_string(),
            machines,
            bundles,
            ..Default::default()
        };

        assert_eq!(
            host_bundles_for_data_with_override(Some(&data), None),
            vec!["core", "desktop"]
        );
        assert_eq!(
            hardware_providers::trusted_providers_with_overrides(Some(&data), None, None),
            vec!["keymap", "logid"]
        );

        assert_eq!(
            host_bundles_for_data_with_override(Some(&data), Some(" laptop ")),
            vec!["core", "desktop", "laptop"]
        );
        assert_eq!(
            hardware_providers::trusted_providers_with_overrides(
                Some(&data),
                None,
                Some(" laptop ")
            ),
            vec!["dgpu", "battery"]
        );

        assert_eq!(
            host_bundles_for_data_with_override(Some(&data), Some("server")),
            vec!["core"]
        );
        assert!(
            hardware_providers::trusted_providers_with_overrides(Some(&data), None, Some("server"))
                .is_empty()
        );
    }
}
