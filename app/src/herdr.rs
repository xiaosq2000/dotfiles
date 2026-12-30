use crate::infra::{find_tool, home_dir, deployed_context_strict, which, xdg_config_home};
use crate::process::{run_capture, run_probe};
use crate::model::{ChezmoiData, HerdrDoctorCheck};
use crate::ui::{Spinner, Ui};
use anyhow::{Result, bail};
use clap::Subcommand;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::{self, BufRead, IsTerminal, Write};
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::Command;

pub const NAV_PLUGIN_ID: &str = "dotfiles.herdr-nav";
pub const SCROLLBACK_PANE_ID: &str = "scrollback";

#[derive(Subcommand, Debug)]
pub enum HerdrAction {
    /// Show Herdr federation status, local symlink/plugin health, and declared machines (default)
    Status {
        /// Actively probe SSH reachability via `herdr machine status --json`
        #[arg(short = 'p', long)]
        probe: bool,
        /// Emit machine-readable JSON
        #[arg(long)]
        json: bool,
    },
    /// Add declared `network.herdr.required` that are not yet saved (non-destructive; keeps disabled & extra machines)
    Sync {
        /// Preview planned additions without invoking `herdr machine add`
        #[arg(long)]
        dry_run: bool,
    },
    /// Add an SSH machine to Herdr interactively (`herdr machine add`)
    Add {
        /// SSH target host or alias (e.g. `gpu-box`, `dev-host`, `gpu-box-dev-host`)
        target: String,
        /// Sidebar label override (defaults to target)
        #[arg(long)]
        label: Option<String>,
        /// Explicit remote Herdr session name
        #[arg(long)]
        session: Option<String>,
    },
    /// Enable a saved Herdr machine by label, SSH target, or profile ID
    Enable {
        /// Saved machine label, SSH target, or profile ID
        target: String,
    },
    /// Disable a saved Herdr machine by label, SSH target, or profile ID
    Disable {
        /// Saved machine label, SSH target, or profile ID
        target: String,
    },
    /// Re-authenticate and verify a saved Herdr machine interactively
    Reconnect {
        /// Saved machine label, SSH target, or profile ID
        target: String,
    },
    /// Remove a saved Herdr machine by label, SSH target, or profile ID
    Remove {
        /// Saved machine label, SSH target, or profile ID
        target: String,
        /// Skip interactive `[y/N]` confirmation prompt
        #[arg(short = 'y', long)]
        yes: bool,
    },
}

#[derive(Debug, Clone, Default, Deserialize, Serialize, PartialEq, Eq)]
pub struct SavedHerdrMachine {
    pub id: String,
    #[serde(default)]
    pub label: String,
    #[serde(default)]
    pub target: String,
    #[serde(default)]
    pub session: String,
    #[serde(default)]
    pub enabled: bool,
    #[serde(default)]
    pub selected: bool,
}

#[derive(Debug, Clone, Default, Deserialize, Serialize, PartialEq, Eq)]
pub struct HerdrMachineProbe {
    pub id: String,
    #[serde(default)]
    pub label: String,
    #[serde(default)]
    pub target: String,
    #[serde(default)]
    pub session: String,
    #[serde(default)]
    pub enabled: bool,
    #[serde(default)]
    pub status: String,
    #[serde(default)]
    pub error: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, PartialEq, Eq)]
pub struct HerdrLocalHealth {
    pub installed: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub binary: Option<String>,
    pub local_bin_symlink_ok: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub local_bin_target: Option<String>,
    pub plugin_linked: bool,
    pub plugin_enabled: bool,
    pub plugin_scrollback_overlay: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub plugin_version: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stale_env_bin: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub list_error: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, PartialEq, Eq)]
pub struct HerdrFederationEntry {
    pub key: String,
    pub name: String,
    pub target: String,
    pub session: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub profile_id: Option<String>,
    pub declared: bool,
    pub saved: bool,
    pub enabled: bool,
    pub selected: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub probe_status: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub probe_error: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct HerdrReport {
    pub machine: String,
    pub dev_selected: bool,
    pub health: HerdrLocalHealth,
    pub declared: Vec<String>,
    pub entries: Vec<HerdrFederationEntry>,
    pub probed: bool,
}

#[derive(Debug, Clone, Default)]
pub struct HerdrProbeUpdate {
    pub probes: BTreeMap<String, (String, Option<String>)>,
    pub error: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SyncPlan {
    pub to_add: Vec<String>,
    pub already_enabled: Vec<(String, SavedHerdrMachine)>,
    pub already_disabled: Vec<(String, SavedHerdrMachine)>,
    pub extra_saved: Vec<SavedHerdrMachine>,
}

#[derive(Debug, Deserialize)]
struct PluginRegistryEntry {
    #[serde(default)]
    plugin_id: String,
    #[serde(default)]
    version: String,
    #[serde(default)]
    enabled: bool,
    #[serde(default)]
    panes: Vec<PluginRegistryPane>,
}

#[derive(Debug, Deserialize)]
struct PluginRegistryPane {
    #[serde(default)]
    id: String,
    #[serde(default)]
    placement: String,
}

fn is_executable_file(path: &Path) -> bool {
    fs::metadata(path).is_ok_and(|m| m.is_file() && (m.permissions().mode() & 0o111 != 0))
}

fn detect_stale_env_bin(herdr_env: Option<&str>, bin_path: Option<&str>) -> Option<String> {
    if herdr_env != Some("1") {
        return None;
    }
    let raw = bin_path?.trim();
    if raw.is_empty() || is_executable_file(Path::new(raw)) {
        return None;
    }
    Some(raw.to_string())
}

fn inspect_plugin_registry(path: &Path) -> (bool, bool, bool, Option<String>) {
    let Ok(raw) = fs::read_to_string(path) else {
        return (false, false, false, None);
    };
    let Ok(entries) = serde_json::from_str::<Vec<PluginRegistryEntry>>(&raw) else {
        return (false, false, false, None);
    };
    let Some(entry) = entries.into_iter().find(|e| e.plugin_id == NAV_PLUGIN_ID) else {
        return (false, false, false, None);
    };
    let has_overlay = entry
        .panes
        .iter()
        .any(|p| p.id == SCROLLBACK_PANE_ID && (p.placement.is_empty() || p.placement == "overlay"));
    let version = (!entry.version.is_empty()).then_some(entry.version);
    (true, entry.enabled, has_overlay, version)
}

pub fn inspect_local_health(home: &Path, binary: Option<String>) -> HerdrLocalHealth {
    let local_bin = home.join(".local/bin/herdr");
    let local_bin_target = fs::read_link(&local_bin)
        .ok()
        .map(|p| p.to_string_lossy().into_owned());
    let local_bin_symlink_ok = is_executable_file(&local_bin);

    let registry_path = xdg_config_home(home).join("herdr/plugins.json");
    let (plugin_linked, plugin_enabled, plugin_scrollback_overlay, plugin_version) =
        inspect_plugin_registry(&registry_path);
    let stale_env_bin = detect_stale_env_bin(
        std::env::var("HERDR_ENV").ok().as_deref(),
        std::env::var("HERDR_BIN_PATH").ok().as_deref(),
    );

    HerdrLocalHealth {
        installed: binary.is_some(),
        binary,
        local_bin_symlink_ok,
        local_bin_target,
        plugin_linked,
        plugin_enabled,
        plugin_scrollback_overlay,
        plugin_version,
        stale_env_bin,
        list_error: None,
    }
}

pub fn parse_machine_list_json(raw: &str) -> Result<Vec<SavedHerdrMachine>, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(Vec::new());
    }
    serde_json::from_str::<Vec<SavedHerdrMachine>>(trimmed)
        .map_err(|e| format!("invalid `herdr machine list --json` output: {e}"))
}

pub fn parse_machine_status_json(raw: &str) -> Result<Vec<HerdrMachineProbe>, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(Vec::new());
    }
    let mut rows = serde_json::from_str::<Vec<HerdrMachineProbe>>(trimmed)
        .map_err(|e| format!("invalid `herdr machine status --json` output: {e}"))?;
    for row in &mut rows {
        if row.error.as_deref().is_some_and(|s| s.trim().is_empty()) {
            row.error = None;
        }
    }
    Ok(rows)
}

fn find_herdr_bin(home: &Path) -> Option<String> {
    find_tool(home, "herdr")
}

pub fn list_saved_machines(herdr_bin: &str) -> Result<Vec<SavedHerdrMachine>, String> {
    let (rc, out, err) = run_probe(herdr_bin, &["machine", "list", "--json"]);
    if rc != 0 {
        let msg = if !err.is_empty() { err } else { out };
        return Err(if msg.is_empty() {
            format!("exited with status {rc}")
        } else {
            msg
        });
    }
    parse_machine_list_json(&out)
}

pub fn probe_saved_machines(herdr_bin: &str) -> Result<Vec<HerdrMachineProbe>, String> {
    let (rc, out, err) = run_probe(herdr_bin, &["machine", "status", "--json"]);
    if rc != 0 {
        let msg = if !err.is_empty() { err } else { out };
        return Err(if msg.is_empty() {
            format!("exited with status {rc}")
        } else {
            msg
        });
    }
    parse_machine_status_json(&out)
}

pub fn run_tui_herdr_probe() -> HerdrProbeUpdate {
    let home = home_dir();
    let Some(herdr_bin) = find_herdr_bin(&home) else {
        return HerdrProbeUpdate {
            probes: BTreeMap::new(),
            error: Some("herdr not found on PATH".to_string()),
        };
    };
    match probe_saved_machines(&herdr_bin) {
        Ok(rows) => {
            let mut probes = BTreeMap::new();
            for row in rows {
                probes.insert(row.id, (row.status, row.error));
            }
            HerdrProbeUpdate {
                probes,
                error: None,
            }
        }
        Err(err) => HerdrProbeUpdate {
            probes: BTreeMap::new(),
            error: Some(err),
        },
    }
}

fn pick_declared_match<'a>(
    decl: &str,
    saved: &'a [SavedHerdrMachine],
    used_ids: &BTreeSet<String>,
) -> Option<&'a SavedHerdrMachine> {
    let candidates: Vec<&SavedHerdrMachine> = saved
        .iter()
        .filter(|s| !used_ids.contains(&s.id) && (s.label == decl || s.target == decl))
        .collect();
    if candidates.is_empty() {
        return None;
    }
    candidates
        .iter()
        .copied()
        .find(|s| s.label == decl && (s.session.is_empty() || s.session == "default"))
        .or_else(|| candidates.iter().copied().find(|s| s.label == decl))
        .or_else(|| {
            candidates
                .iter()
                .copied()
                .find(|s| s.session.is_empty() || s.session == "default")
        })
        .or_else(|| candidates.first().copied())
}

pub fn build_federation_entries(
    declared: &[String],
    saved: &[SavedHerdrMachine],
    probes: &[HerdrMachineProbe],
) -> Vec<HerdrFederationEntry> {
    let probe_map: BTreeMap<&str, &HerdrMachineProbe> =
        probes.iter().map(|p| (p.id.as_str(), p)).collect();
    let mut used_ids = BTreeSet::new();
    let mut entries = Vec::new();

    for decl in declared {
        if let Some(m) = pick_declared_match(decl, saved, &used_ids) {
            used_ids.insert(m.id.clone());
            let probe = probe_map.get(m.id.as_str()).copied();
            entries.push(HerdrFederationEntry {
                key: format!("saved:{}", m.id),
                name: if m.label.is_empty() {
                    m.target.clone()
                } else {
                    m.label.clone()
                },
                target: m.target.clone(),
                session: if m.session.is_empty() {
                    "default".to_string()
                } else {
                    m.session.clone()
                },
                profile_id: Some(m.id.clone()),
                declared: true,
                saved: true,
                enabled: m.enabled,
                selected: m.selected,
                probe_status: probe.map(|p| p.status.clone()),
                probe_error: probe.and_then(|p| p.error.clone()),
            });
        } else {
            entries.push(HerdrFederationEntry {
                key: format!("declared:{decl}"),
                name: decl.clone(),
                target: decl.clone(),
                session: "default".to_string(),
                profile_id: None,
                declared: true,
                saved: false,
                enabled: false,
                selected: false,
                probe_status: None,
                probe_error: None,
            });
        }
    }

    let mut extras: Vec<&SavedHerdrMachine> = saved
        .iter()
        .filter(|s| !used_ids.contains(&s.id))
        .collect();
    extras.sort_by(|a, b| a.label.cmp(&b.label).then_with(|| a.id.cmp(&b.id)));
    for m in extras {
        let probe = probe_map.get(m.id.as_str()).copied();
        entries.push(HerdrFederationEntry {
            key: format!("saved:{}", m.id),
            name: if m.label.is_empty() {
                m.target.clone()
            } else {
                m.label.clone()
            },
            target: m.target.clone(),
            session: if m.session.is_empty() {
                "default".to_string()
            } else {
                m.session.clone()
            },
            profile_id: Some(m.id.clone()),
            declared: false,
            saved: true,
            enabled: m.enabled,
            selected: m.selected,
            probe_status: probe.map(|p| p.status.clone()),
            probe_error: probe.and_then(|p| p.error.clone()),
        });
    }

    entries
}

pub fn plan_sync(declared: &[String], saved: &[SavedHerdrMachine]) -> SyncPlan {
    let mut used_ids = BTreeSet::new();
    let mut to_add = Vec::new();
    let mut already_enabled = Vec::new();
    let mut already_disabled = Vec::new();

    for decl in declared {
        if let Some(m) = pick_declared_match(decl, saved, &used_ids) {
            used_ids.insert(m.id.clone());
            if m.enabled {
                already_enabled.push((decl.clone(), m.clone()));
            } else {
                already_disabled.push((decl.clone(), m.clone()));
            }
        } else {
            to_add.push(decl.clone());
        }
    }

    let mut extra_saved: Vec<SavedHerdrMachine> = saved
        .iter()
        .filter(|s| !used_ids.contains(&s.id))
        .cloned()
        .collect();
    extra_saved.sort_by(|a, b| a.label.cmp(&b.label).then_with(|| a.id.cmp(&b.id)));

    SyncPlan {
        to_add,
        already_enabled,
        already_disabled,
        extra_saved,
    }
}

pub fn resolve_saved_machine<'a>(
    saved: &'a [SavedHerdrMachine],
    query: &str,
) -> Result<&'a SavedHerdrMachine, String> {
    let q = query.trim();
    if q.is_empty() {
        return Err("machine name or profile ID is empty".to_string());
    }
    if let Some(exact_id) = saved.iter().find(|s| s.id == q) {
        return Ok(exact_id);
    }

    let label_matches: Vec<&SavedHerdrMachine> = saved.iter().filter(|s| s.label == q).collect();
    if label_matches.len() == 1 {
        return Ok(label_matches[0]);
    }
    if label_matches.len() > 1 {
        let choices: Vec<String> = label_matches
            .iter()
            .map(|m| format!("{} (id={}, session={})", m.label, m.id, m.session))
            .collect();
        return Err(format!(
            "ambiguous Herdr machine label '{q}'; pass profile ID instead: {}",
            choices.join(", ")
        ));
    }

    let target_matches: Vec<&SavedHerdrMachine> = saved.iter().filter(|s| s.target == q).collect();
    if target_matches.len() == 1 {
        return Ok(target_matches[0]);
    }
    if target_matches.len() > 1 {
        let choices: Vec<String> = target_matches
            .iter()
            .map(|m| format!("{} (id={}, session={})", m.label, m.id, m.session))
            .collect();
        return Err(format!(
            "multiple saved Herdr machines target '{q}'; specify label or profile ID: {}",
            choices.join(", ")
        ));
    }

    if saved.is_empty() {
        Err(format!(
            "no saved Herdr machine matches '{q}' (no saved SSH machines yet)"
        ))
    } else {
        let avail: Vec<String> = saved
            .iter()
            .map(|m| {
                if !m.label.is_empty() {
                    m.label.clone()
                } else {
                    m.id.clone()
                }
            })
            .collect();
        Err(format!(
            "no saved Herdr machine matches '{q}' (available: {})",
            avail.join(", ")
        ))
    }
}

fn machine_selects_herdr(target: &str, data: &ChezmoiData) -> bool {
    let Ok(spec) = data.resolve_target(target) else {
        return false;
    };
    if spec.software.exclude_mise.contains("herdr")
        || (target == data.active_target_name() && data.local.exclude_mise.contains("herdr"))
    {
        return false;
    }
    !data.network.herdr_required_for(target).is_empty()
        || (data.bundles.is_empty() && spec.has_bundle("agents"))
        || data.effective_selection(target).mise.contains("herdr")
}

fn current_machine_herdr_meta(data: Option<&ChezmoiData>) -> (String, bool, Vec<String>) {
    let Some(d) = data else {
        return (String::new(), false, Vec::new());
    };
    let name = d.active_target_name().to_string();
    let dev_selected = machine_selects_herdr(&name, d);
    let declared = d.network.herdr_required_for(&d.host).to_vec();
    (name, dev_selected, declared)
}

/// Zero-subprocess bootstrap report for instant TUI Frame 1 (<5 ms).
pub fn collect_bootstrap_report(data: Option<&ChezmoiData>) -> HerdrReport {
    let home = home_dir();
    let (machine, dev_selected, declared) = current_machine_herdr_meta(data);
    let health = inspect_local_health(&home, find_herdr_bin(&home));
    let entries = build_federation_entries(&declared, &[], &[]);
    HerdrReport {
        machine,
        dev_selected,
        health,
        declared,
        entries,
        probed: false,
    }
}

/// Collect local Herdr health + saved federation entries (passive unless `probe == true`).
pub fn collect_report_from_data(data: Option<&ChezmoiData>, probe: bool) -> HerdrReport {
    let home = home_dir();
    let (machine, dev_selected, declared) = current_machine_herdr_meta(data);
    let mut health = inspect_local_health(&home, find_herdr_bin(&home));

    let saved = match health.binary.as_deref() {
        Some(bin) => match list_saved_machines(bin) {
            Ok(list) => list,
            Err(err) => {
                health.list_error = Some(err);
                Vec::new()
            }
        },
        None => Vec::new(),
    };

    let probes = if probe && !saved.is_empty() {
        health
            .binary
            .as_deref()
            .and_then(|bin| probe_saved_machines(bin).ok())
            .unwrap_or_default()
    } else {
        Vec::new()
    };

    let entries = build_federation_entries(&declared, &saved, &probes);
    HerdrReport {
        machine,
        dev_selected,
        health,
        declared,
        entries,
        probed: probe && !probes.is_empty(),
    }
}

/// Offline health evaluation for `dotfiles doctor` (never issues SSH probes).
pub fn evaluate_herdr_doctor(report: &HerdrReport) -> Option<HerdrDoctorCheck> {
    if !report.dev_selected {
        return None;
    }

    let h = &report.health;
    let mut issues = Vec::new();
    if !h.installed {
        issues.push("herdr not found on PATH (run `mise install`)".to_string());
    } else {
        if !h.local_bin_symlink_ok {
            issues.push(
                "~/.local/bin/herdr symlink missing or broken (run `dotfiles sync`)".to_string(),
            );
        }
        if !h.plugin_linked {
            issues.push(format!(
                "Herdr plugin {NAV_PLUGIN_ID} not linked (run `dotfiles sync`)"
            ));
        } else if !h.plugin_enabled {
            issues.push(format!(
                "Herdr plugin {NAV_PLUGIN_ID} is disabled (run `herdr plugin enable {NAV_PLUGIN_ID}`)"
            ));
        } else if !h.plugin_scrollback_overlay {
            issues.push(format!(
                "Herdr plugin {NAV_PLUGIN_ID} missing scrollback overlay pane (run `dotfiles sync`)"
            ));
        }
        if let Some(err) = &h.list_error {
            issues.push(format!("`herdr machine list --json` failed: {err}"));
        }
    }
    if let Some(stale) = &h.stale_env_bin {
        issues.push(format!(
            "running herdr server has stale HERDR_BIN_PATH ({stale}); restart `herdr server` when convenient"
        ));
    }

    let missing_declared: Vec<String> = report
        .entries
        .iter()
        .filter(|e| e.declared && !e.saved)
        .map(|e| e.name.clone())
        .collect();
    if h.installed && h.list_error.is_none() && !missing_declared.is_empty() {
        issues.push(format!(
            "missing declared Herdr machine(s): {} (run `dotfiles network herdr sync`)",
            missing_declared.join(", ")
        ));
    }

    let saved_count = report.entries.iter().filter(|e| e.saved).count();
    let enabled_count = report
        .entries
        .iter()
        .filter(|e| e.saved && e.enabled)
        .count();
    let plugin_ok = h.plugin_linked && h.plugin_enabled && h.plugin_scrollback_overlay;
    let status = if issues.is_empty() { "ok" } else { "warn" }.to_string();

    Some(HerdrDoctorCheck {
        status,
        installed: h.installed,
        local_bin_symlink_ok: h.local_bin_symlink_ok,
        plugin_ok,
        declared_count: report.declared.len(),
        saved_count,
        enabled_count,
        missing_declared,
        issues,
    })
}

pub fn set_machine_enabled(profile_id: &str, enable: bool) -> Result<(), String> {
    let home = home_dir();
    let Some(bin) = find_herdr_bin(&home) else {
        return Err("herdr not found on PATH".to_string());
    };
    let verb = if enable { "enable" } else { "disable" };
    let (rc, out, err) = run_capture(&bin, &["machine", verb, profile_id]);
    if rc == 0 {
        Ok(())
    } else {
        let msg = if !err.is_empty() { err } else { out };
        Err(if msg.is_empty() {
            format!("herdr machine {verb} exited with status {rc}")
        } else {
            msg
        })
    }
}

pub fn completion_candidates(data: Option<&ChezmoiData>) -> Vec<(String, String)> {
    let report = collect_report_from_data(data, false);
    let mut seen = BTreeSet::new();
    let mut items = Vec::new();
    for entry in &report.entries {
        if seen.insert(entry.name.clone()) {
            let desc = if !entry.saved {
                format!("declared (not added, target={})", entry.target)
            } else if entry.enabled {
                format!("saved enabled (target={}, session={})", entry.target, entry.session)
            } else {
                format!("saved disabled (target={}, session={})", entry.target, entry.session)
            };
            items.push((entry.name.clone(), desc));
        }
    }
    if let Some(d) = data {
        for spec in d.resolved_hosts() {
            if spec.name != d.active_target_name()
                && machine_selects_herdr(&spec.name, d)
                && seen.insert(spec.name.clone())
            {
                items.push((spec.name, spec.description));
            }
        }
    }
    items
}

fn require_herdr_bin() -> Result<String> {
    let home = home_dir();
    if let Some(bin) = find_herdr_bin(&home) {
        return Ok(bin);
    }
    if let Some(p) = which("herdr") {
        return Ok(p.to_string_lossy().into_owned());
    }
    bail!("herdr not found on PATH (run `mise install`)")
}

fn print_status_pretty(report: &HerdrReport) {
    let u = Ui::stdout();
    let sep = u.sep();
    let mode_tag = if report.probed { "probed" } else { "local" };
    u.print_header(
        "dotfiles network herdr",
        (!report.machine.is_empty()).then_some(report.machine.as_str()),
        Some(mode_tag),
    );
    let h = &report.health;
    let bin_part = if h.installed {
        if h.local_bin_symlink_ok {
            "~/.local/bin/herdr ok"
        } else {
            "~/.local/bin/herdr missing"
        }
    } else {
        "herdr missing"
    };
    let plugin_part = if h.plugin_linked && h.plugin_enabled && h.plugin_scrollback_overlay {
        format!(
            "plugin ok{}",
            h.plugin_version
                .as_deref()
                .map(|v| format!(" (v{v})"))
                .unwrap_or_default()
        )
    } else if !h.plugin_linked {
        "plugin not linked".to_string()
    } else if !h.plugin_enabled {
        "plugin disabled".to_string()
    } else {
        "plugin outdated".to_string()
    };
    let declared_part = if report.declared.is_empty() {
        "no declared peers".to_string()
    } else {
        format!("declared: {}", report.declared.join(", "))
    };
    u.print_submeta(&format!("{bin_part} · {plugin_part} · {declared_part}"));
    println!();

    if let Some(err) = &h.list_error {
        Ui::stderr().print_warn_stderr("herdr machine list failed", Some(err));
        return;
    }

    if report.entries.is_empty() {
        u.print_submeta(
            "No declared or saved Herdr SSH machines on this host (use `dotfiles network herdr add <ssh-target>`).",
        );
        return;
    }

    for entry in &report.entries {
        let (icon_kind, state_txt) = if !entry.saved {
            ("off", u.yellow("not added"))
        } else if !entry.enabled {
            ("off", u.dim("disabled"))
        } else if let Some(st) = entry.probe_status.as_deref() {
            match st {
                "ready" | "connected" | "online" | "ok" => ("on", u.green(st)),
                "disabled" => ("off", u.dim(st)),
                _ => ("warn", u.yellow(st)),
            }
        } else {
            ("on", u.green("enabled"))
        };
        let origin = if entry.declared {
            u.cyan("declared")
        } else {
            u.dim("extra")
        };
        let mut details = vec![state_txt, origin, u.dim(&format!("ssh:{}", entry.target))];
        if entry.session != "default" {
            details.push(u.dim(&format!("session:{}", entry.session)));
        }
        if entry.selected {
            details.push(u.magenta("active"));
        }
        println!(
            "  {}  {}  {}",
            u.status_icon(icon_kind),
            u.bold(&format!("{:<16}", entry.name)),
            details.join(&sep)
        );
        if let Some(err) = &entry.probe_error {
            u.print_detail("warn", err);
        }
    }

    let missing_count = report
        .entries
        .iter()
        .filter(|e| e.declared && !e.saved)
        .count();
    if missing_count > 0 {
        println!();
        u.print_submeta(&format!(
            "{missing_count} declared machine(s) not yet added — run `dotfiles network herdr sync` to add interactively."
        ));
    } else if !report.probed && report.entries.iter().any(|e| e.saved && e.enabled) {
        println!();
        u.print_submeta("Showing local catalog only — pass `--probe` / `-p` for live SSH checks.");
    }
}

fn cmd_status(probe: bool, json_out: bool) -> Result<i32> {
    let data = deployed_context_strict(&home_dir()).map(|(_, d)| d);
    let spinner = (probe && !json_out).then(|| Spinner::start("Probing Herdr SSH machines..."));
    let report = collect_report_from_data(data.as_ref(), probe);
    if let Some(s) = spinner {
        s.finish();
    }
    if json_out {
        println!("{}", serde_json::to_string_pretty(&report)?);
    } else {
        print_status_pretty(&report);
    }
    Ok(if report.health.installed && report.health.list_error.is_none() {
        0
    } else {
        1
    })
}

fn sync_targets(data: &ChezmoiData) -> Result<&[String]> {
    if !data.fleet_loaded {
        bail!("fleet.json unavailable or rejected; run dotfiles sync outside the agent jail");
    }
    Ok(data.network.herdr_required_for(&data.host))
}

fn cmd_sync(dry_run: bool) -> Result<i32> {
    let (_, data) = deployed_context_strict(&home_dir())
        .ok_or_else(|| anyhow::anyhow!("missing deployed context; run dotfiles sync"))?;
    let declared = sync_targets(&data)?;
    let herdr_bin = require_herdr_bin()?;
    let saved = list_saved_machines(&herdr_bin).map_err(|e| anyhow::anyhow!(e))?;
    let plan = plan_sync(declared, &saved);
    let u = Ui::stdout();
    let active = data.active_target_name();

    u.print_step(
        if dry_run {
            "herdr sync (dry-run)"
        } else {
            "herdr sync"
        },
        (!active.is_empty()).then_some(active),
    );

    for (name, _) in &plan.already_enabled {
        u.print_detail("ok", &format!("{name:<16} already saved (enabled)"));
    }
    for (name, _) in &plan.already_disabled {
        u.print_detail("dim", &format!("{name:<16} already saved (disabled — kept)"));
    }
    for extra in &plan.extra_saved {
        let lbl = if extra.label.is_empty() {
            extra.id.as_str()
        } else {
            extra.label.as_str()
        };
        u.print_detail("dim", &format!("{lbl:<16} extra saved machine (kept)"));
    }

    if plan.to_add.is_empty() {
        u.print_ok(
            "All declared Herdr machines are already present.",
            None,
        );
        return Ok(0);
    }

    if dry_run {
        for target in &plan.to_add {
            u.print_detail(
                "warn",
                &format!("{target:<16} would run `herdr machine add {target} --label {target}`"),
            );
        }
        return Ok(0);
    }

    let mut failed = Vec::new();
    for target in &plan.to_add {
        println!();
        u.print_step(&format!("Adding Herdr machine '{target}'"), None);
        let status = Command::new(&herdr_bin)
            .args(["machine", "add", target, "--label", target])
            .status()?;
        if status.success() {
            u.print_ok(&format!("Added '{target}'"), None);
        } else {
            let code = status.code().unwrap_or(1);
            Ui::stderr().print_err_stderr(
                &format!("Failed to add '{target}'"),
                Some(&format!("exit status {code}")),
            );
            failed.push(target.clone());
        }
    }

    if failed.is_empty() {
        Ok(0)
    } else {
        Ok(1)
    }
}

fn cmd_add(target: &str, label: Option<&str>, session: Option<&str>) -> Result<i32> {
    let herdr_bin = require_herdr_bin()?;
    let mut cmd = Command::new(&herdr_bin);
    cmd.args(["machine", "add", target]);
    if let Some(lbl) = label {
        cmd.args(["--label", lbl]);
    }
    if let Some(sess) = session {
        cmd.args(["--remote-session", sess]);
    }
    let status = cmd.status()?;
    Ok(status.code().unwrap_or(1))
}

fn cmd_set_enabled(target: &str, enable: bool) -> Result<i32> {
    let herdr_bin = require_herdr_bin()?;
    let saved = list_saved_machines(&herdr_bin).map_err(|e| anyhow::anyhow!(e))?;
    let entry = resolve_saved_machine(&saved, target).map_err(|e| anyhow::anyhow!(e))?;
    let verb = if enable { "enable" } else { "disable" };
    let status = Command::new(&herdr_bin)
        .args(["machine", verb, &entry.id])
        .status()?;
    if status.success() {
        let lbl = if entry.label.is_empty() {
            entry.id.as_str()
        } else {
            entry.label.as_str()
        };
        Ui::stdout().print_ok(
            &format!(
                "Herdr machine '{lbl}' {}",
                if enable { "enabled" } else { "disabled" }
            ),
            Some(&format!("id={}", entry.id)),
        );
    }
    Ok(status.code().unwrap_or(1))
}

fn cmd_reconnect(target: &str) -> Result<i32> {
    let herdr_bin = require_herdr_bin()?;
    let saved = list_saved_machines(&herdr_bin).map_err(|e| anyhow::anyhow!(e))?;
    let entry = resolve_saved_machine(&saved, target).map_err(|e| anyhow::anyhow!(e))?;
    let status = Command::new(&herdr_bin)
        .args(["machine", "reconnect", &entry.id])
        .status()?;
    Ok(status.code().unwrap_or(1))
}

fn cmd_remove(target: &str, yes: bool) -> Result<i32> {
    let herdr_bin = require_herdr_bin()?;
    let saved = list_saved_machines(&herdr_bin).map_err(|e| anyhow::anyhow!(e))?;
    let entry = resolve_saved_machine(&saved, target).map_err(|e| anyhow::anyhow!(e))?;
    let lbl = if entry.label.is_empty() {
        entry.id.as_str()
    } else {
        entry.label.as_str()
    };

    if !yes {
        if !io::stdin().is_terminal() {
            bail!(
                "refusing to remove Herdr machine '{lbl}' without a TTY; pass `--yes` to confirm"
            );
        }
        print!(
            "Remove saved Herdr machine '{}' (target={}, id={})? [y/N] ",
            lbl, entry.target, entry.id
        );
        let _ = io::stdout().flush();
        let mut line = String::new();
        io::stdin().lock().read_line(&mut line)?;
        let ans = line.trim().to_ascii_lowercase();
        if ans != "y" && ans != "yes" {
            Ui::stderr().print_note_stderr("Removal cancelled.", None);
            return Ok(0);
        }
    }

    let status = Command::new(&herdr_bin)
        .args(["machine", "remove", &entry.id])
        .status()?;
    if status.success() {
        Ui::stdout().print_ok(
            &format!("Removed Herdr machine '{lbl}'"),
            Some(&format!("id={}", entry.id)),
        );
    }
    Ok(status.code().unwrap_or(1))
}

pub fn cmd_herdr(action: Option<HerdrAction>) -> Result<i32> {
    match action.unwrap_or(HerdrAction::Status {
        probe: false,
        json: false,
    }) {
        HerdrAction::Status { probe, json } => cmd_status(probe, json),
        HerdrAction::Sync { dry_run } => cmd_sync(dry_run),
        HerdrAction::Add {
            target,
            label,
            session,
        } => cmd_add(&target, label.as_deref(), session.as_deref()),
        HerdrAction::Enable { target } => cmd_set_enabled(&target, true),
        HerdrAction::Disable { target } => cmd_set_enabled(&target, false),
        HerdrAction::Reconnect { target } => cmd_reconnect(&target),
        HerdrAction::Remove { target, yes } => cmd_remove(&target, yes),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_saved() -> Vec<SavedHerdrMachine> {
        vec![
            SavedHerdrMachine {
                id: "ssh:host-a".to_string(),
                label: "host-a".to_string(),
                target: "host-a".to_string(),
                session: "default".to_string(),
                enabled: true,
                selected: true,
            },
            SavedHerdrMachine {
                id: "ssh:mesh-hub".to_string(),
                label: "mesh-hub".to_string(),
                target: "mesh-hub".to_string(),
                session: "default".to_string(),
                enabled: false,
                selected: false,
            },
            SavedHerdrMachine {
                id: "ssh:host-a-train".to_string(),
                label: "host-a/train".to_string(),
                target: "host-a".to_string(),
                session: "train".to_string(),
                enabled: true,
                selected: false,
            },
        ]
    }

    #[test]
    fn parses_machine_list_and_status_json() {
        let list_raw = r#"[
            {"id":"ssh:ws","label":"host-a","target":"host-a","session":"default","enabled":true,"selected":true},
            {"id":"ssh:mesh-hub","label":"mesh-hub","target":"mesh-hub","session":"default","enabled":false,"selected":false}
        ]"#;
        let list = parse_machine_list_json(list_raw).expect("parse list");
        assert_eq!(list.len(), 2);
        assert_eq!(list[0].id, "ssh:ws");
        assert!(list[0].enabled && list[0].selected);
        assert!(!list[1].enabled);

        let status_raw = r#"[
            {"id":"ssh:ws","label":"host-a","target":"host-a","session":"default","enabled":true,"status":"ready","error":""},
            {"id":"ssh:mesh-hub","label":"mesh-hub","target":"mesh-hub","session":"default","enabled":true,"status":"unreachable","error":"connection timed out"}
        ]"#;
        let st = parse_machine_status_json(status_raw).expect("parse status");
        assert_eq!(st.len(), 2);
        assert_eq!(st[0].status, "ready");
        assert_eq!(st[0].error, None);
        assert_eq!(st[1].error.as_deref(), Some("connection timed out"));
    }

    #[test]
    fn sync_plan_is_non_destructive_and_preserves_disabled_and_extra() {
        let declared = vec![
            "host-a".to_string(),
            "mesh-hub".to_string(),
            "lab2".to_string(),
        ];
        let saved = sample_saved();
        let plan = plan_sync(&declared, &saved);
        assert_eq!(plan.to_add, vec!["lab2"]);
        assert_eq!(plan.already_enabled.len(), 1);
        assert_eq!(plan.already_enabled[0].0, "host-a");
        assert_eq!(plan.already_disabled.len(), 1);
        assert_eq!(plan.already_disabled[0].0, "mesh-hub");
        assert_eq!(plan.extra_saved.len(), 1);
        assert_eq!(plan.extra_saved[0].label, "host-a/train");
    }

    #[test]
    fn resolves_by_id_label_target_and_detects_ambiguity() {
        let saved = sample_saved();
        assert_eq!(
            resolve_saved_machine(&saved, "ssh:mesh-hub").unwrap().label,
            "mesh-hub"
        );
        assert_eq!(
            resolve_saved_machine(&saved, "host-a").unwrap().id,
            "ssh:host-a"
        );
        assert_eq!(
            resolve_saved_machine(&saved, "host-a/train").unwrap().id,
            "ssh:host-a-train"
        );

        let dup_target = vec![
            SavedHerdrMachine {
                id: "id-a".to_string(),
                label: "ws-a".to_string(),
                target: "host-a".to_string(),
                session: "a".to_string(),
                enabled: true,
                selected: false,
            },
            SavedHerdrMachine {
                id: "id-b".to_string(),
                label: "ws-b".to_string(),
                target: "host-a".to_string(),
                session: "b".to_string(),
                enabled: true,
                selected: false,
            },
        ];
        let err = resolve_saved_machine(&dup_target, "host-a").unwrap_err();
        assert!(err.contains("multiple saved Herdr machines target"), "{err}");
        assert!(resolve_saved_machine(&saved, "unknown").is_err());
    }

    #[test]
    fn doctor_evaluation_ignores_disabled_machines_and_flags_missing_and_symlink() {
        let declared = vec!["host-a".to_string(), "mesh-hub".to_string()];
        let saved = vec![
            SavedHerdrMachine {
                id: "ssh:ws".to_string(),
                label: "host-a".to_string(),
                target: "host-a".to_string(),
                session: "default".to_string(),
                enabled: true,
                selected: false,
            },
            SavedHerdrMachine {
                id: "ssh:mesh-hub".to_string(),
                label: "mesh-hub".to_string(),
                target: "mesh-hub".to_string(),
                session: "default".to_string(),
                enabled: false,
                selected: false,
            },
        ];
        let report_ok = HerdrReport {
            machine: "host-b".to_string(),
            dev_selected: true,
            health: HerdrLocalHealth {
                installed: true,
                binary: Some("/usr/local/bin/herdr".to_string()),
                local_bin_symlink_ok: true,
                local_bin_target: Some("../share/mise/installs/github-herdrdev-herdr/latest/herdr".to_string()),
                plugin_linked: true,
                plugin_enabled: true,
                plugin_scrollback_overlay: true,
                plugin_version: Some("0.2.0".to_string()),
                stale_env_bin: None,
                list_error: None,
            },
            declared: declared.clone(),
            entries: build_federation_entries(&declared, &saved, &[]),
            probed: false,
        };
        let chk_ok = evaluate_herdr_doctor(&report_ok).expect("dev selected");
        assert_eq!(chk_ok.status, "ok");
        assert!(chk_ok.issues.is_empty());
        assert_eq!(chk_ok.saved_count, 2);
        assert_eq!(chk_ok.enabled_count, 1);

        // Missing declared machine + broken symlink triggers warn with distinct hints.
        let mut report_warn = report_ok.clone();
        report_warn.health.local_bin_symlink_ok = false;
        report_warn.entries = build_federation_entries(&declared, &saved[..1], &[]);
        let chk_warn = evaluate_herdr_doctor(&report_warn).expect("dev selected");
        assert_eq!(chk_warn.status, "warn");
        assert_eq!(chk_warn.missing_declared, vec!["mesh-hub"]);
        assert!(chk_warn.issues.iter().any(|i| i.contains("dotfiles sync")));
        assert!(
            chk_warn
                .issues
                .iter()
                .any(|i| i.contains("dotfiles network herdr sync"))
        );

        // Stale HERDR_BIN_PATH from a long-lived server triggers warn without suggesting `dotfiles sync`.
        let mut report_stale = report_ok.clone();
        report_stale.health.stale_env_bin = Some("/opt/herdr/v0.9.5/herdr (deleted)".to_string());
        let chk_stale = evaluate_herdr_doctor(&report_stale).expect("dev selected");
        assert_eq!(chk_stale.status, "warn");
        assert!(
            chk_stale
                .issues
                .iter()
                .any(|i| i.contains("stale HERDR_BIN_PATH") && !i.contains("dotfiles sync")),
            "{:?}",
            chk_stale.issues
        );

        // Non-dev host returns None.
        let mut report_non_dev = report_ok;
        report_non_dev.dev_selected = false;
        assert!(evaluate_herdr_doctor(&report_non_dev).is_none());
    }

    #[test]
    fn detect_stale_env_bin_checks_herdr_env_and_executability() {
        let dir = std::env::temp_dir().join(format!("herdr-stale-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let live_bin = dir.join("herdr");
        fs::write(&live_bin, "#!/bin/sh\n").unwrap();
        fs::set_permissions(&live_bin, fs::Permissions::from_mode(0o755)).unwrap();

        let dead = "/nonexistent/herdr/v0.9.5/herdr (deleted)";
        assert_eq!(detect_stale_env_bin(None, Some(dead)), None);
        assert_eq!(detect_stale_env_bin(Some("0"), Some(dead)), None);
        assert_eq!(detect_stale_env_bin(Some("1"), None), None);
        assert_eq!(
            detect_stale_env_bin(Some("1"), Some(live_bin.to_str().unwrap())),
            None
        );
        assert_eq!(
            detect_stale_env_bin(Some("1"), Some(dead)),
            Some(dead.to_string())
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn sync_requires_an_accepted_fleet_even_for_an_empty_peer_list() {
        let mut data: ChezmoiData = serde_json::from_value(serde_json::json!({
            "host": "box", "overlay": {"attached": true}, "fleet_loaded": true
        })).unwrap();
        assert!(super::sync_targets(&data).is_err());
        data.fleet_loaded = true;
        assert!(super::sync_targets(&data).unwrap().is_empty());
    }

    #[test]
    fn machine_selects_herdr_checks_bundle_contents_and_declared_peers() {
        let mut data = ChezmoiData::default();
        data.bundles.insert("core".to_string(), crate::model::BundleSpec::default());
        data.bundles.insert(
            "agents".to_string(),
            crate::model::BundleSpec {
                mise: vec!["uv".to_string(), "ruff".to_string()],
                ..Default::default()
            },
        );
        let clean_spec = crate::model::HostSpec {
            bundles: Some(vec!["core".to_string(), "agents".to_string()]),
            ..Default::default()
        };
        data.host = "host".into();
        data.hosts.insert(data.host.clone(), clean_spec);
        assert!(!super::machine_selects_herdr("host", &data));

        data.bundles.get_mut("agents").unwrap().mise.push("herdr".to_string());
        assert!(super::machine_selects_herdr("host", &data));
        data.local.exclude_mise.insert("herdr".into());
        assert!(!super::machine_selects_herdr("host", &data));

        // Explicit network.herdr.required also opts in even without herdr in bundles.
        data.bundles.get_mut("agents").unwrap().mise.clear();
        let peer_spec = crate::model::HostSpec {
            bundles: Some(vec!["core".to_string()]),
            ..Default::default()
        };
        data.network.herdr.required.insert("peer".into(), vec!["peer-a".into()]);
        data.hosts.insert("peer".into(), peer_spec.clone());
        assert!(super::machine_selects_herdr("peer", &data));
        data.hosts.insert("host".into(), peer_spec);
        assert!(!super::machine_selects_herdr("host", &data));
    }
}
