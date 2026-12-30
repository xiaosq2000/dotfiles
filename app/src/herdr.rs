use crate::infra::{deployed_context_strict, find_tool, home_dir, in_agent_jail, which, xdg_config_home};
use crate::model::{ChezmoiData, HerdrDoctorCheck};
use crate::process::{run_capture, run_probe};
use crate::ui::{Spinner, Ui};
use anyhow::{Result, bail, ensure};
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
    /// Show Herdr health, saved remote terminals, and auto-discovered SSH machines (default)
    Status {
        /// Actively probe SSH reachability via `herdr machine status --json`
        #[arg(short = 'p', long)]
        probe: bool,
        /// Emit machine-readable JSON
        #[arg(long)]
        json: bool,
    },
    /// Add required Herdr machines from network.herdr.required (non-destructive; keeps disabled and manual machines)
    Sync {
        /// Preview planned additions without invoking `herdr machine add`
        #[arg(long)]
        dry_run: bool,
    },
    /// Add a remote SSH machine to Herdr interactively (`herdr machine add`)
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

#[derive(Debug, Clone, Copy, Default, Serialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum HerdrOrigin {
    Required,
    Fleet,
    #[default]
    Extra,
}

impl HerdrOrigin {
    pub fn key_prefix(self) -> &'static str {
        match self {
            Self::Required => "declared",
            Self::Fleet => "fleet",
            Self::Extra => "extra",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Required => "required",
            Self::Fleet => "discovered",
            Self::Extra => "manual",
        }
    }

    // Preserve the existing status JSON without a second source of truth.
    fn serialize_fields<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeStruct;
        let mut fields = serializer.serialize_struct("Origin", 2)?;
        fields.serialize_field("origin", self)?;
        fields.serialize_field("declared", &(*self == Self::Required))?;
        fields.end()
    }
}

#[derive(Debug, Clone, Default, Serialize, PartialEq, Eq)]
pub struct HerdrFederationEntry {
    pub key: String,
    pub name: String,
    pub target: String,
    pub session: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub profile_id: Option<String>,
    #[serde(flatten, serialize_with = "HerdrOrigin::serialize_fields")]
    pub origin: HerdrOrigin,
    pub saved: bool,
    pub enabled: bool,
    pub selected: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub probe_status: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub probe_error: Option<String>,
}

impl HerdrFederationEntry {
    pub fn matches_peer(&self, peer: &str) -> bool {
        self.target == peer
    }
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct HerdrReport {
    pub machine: String,
    pub dev_selected: bool,
    pub health: HerdrLocalHealth,
    #[serde(rename = "declared")]
    pub required_peers: Vec<String>,
    pub entries: Vec<HerdrFederationEntry>,
    pub probed: bool,
}

#[derive(Debug, Clone, Default)]
pub struct HerdrProbeUpdate {
    pub probes: BTreeMap<String, (String, Option<String>)>,
    pub error: Option<String>,
}

impl HerdrReport {
    fn available_count(&self) -> usize {
        self.entries.iter().filter(|e| e.origin == HerdrOrigin::Fleet && !e.saved).count()
    }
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

fn pick_saved_match<'a>(
    peer: &str,
    saved: &'a [SavedHerdrMachine],
    used_ids: &BTreeSet<String>,
) -> Option<&'a SavedHerdrMachine> {
    // Match strictly by SSH target; prefer matching label, then default session.
    saved.iter()
        .filter(|m| !used_ids.contains(&m.id) && m.target == peer)
        .min_by_key(|m| (m.label != peer, !m.session.is_empty() && m.session != "default"))
}

pub fn build_federation_entries(
    required: &[String],
    fleet: &[String],
    saved: &[SavedHerdrMachine],
    probes: &[HerdrMachineProbe],
) -> Vec<HerdrFederationEntry> {
    let probe_map: BTreeMap<_, _> = probes.iter().map(|p| (&p.id, p)).collect();
    let saved_entry = |m: &SavedHerdrMachine, origin, key| {
        let probe = probe_map.get(&m.id);
        HerdrFederationEntry {
            key,
            name: if m.label.is_empty() { &m.target } else { &m.label }.clone(),
            target: m.target.clone(),
            session: if m.session.is_empty() { "default".into() } else { m.session.clone() },
            profile_id: Some(m.id.clone()),
            origin,
            saved: true,
            enabled: m.enabled,
            selected: m.selected,
            probe_status: probe.map(|p| p.status.clone()),
            probe_error: probe.and_then(|p| p.error.clone()),
        }
    };
    let mut used_ids = BTreeSet::new();
    let mut seen_peers = BTreeSet::new();
    let mut entries = Vec::new();
    for (origin, peers) in [(HerdrOrigin::Required, required), (HerdrOrigin::Fleet, fleet)] {
        for peer in peers {
            if !seen_peers.insert(peer) {
                continue;
            }
            // The sidebar key must survive hydration and adding a saved profile.
            let key = format!("{}:{peer}", origin.key_prefix());
            if let Some(m) = pick_saved_match(peer, saved, &used_ids) {
                used_ids.insert(m.id.clone());
                entries.push(saved_entry(m, origin, key));
            } else {
                entries.push(HerdrFederationEntry {
                    key,
                    name: peer.clone(),
                    target: peer.clone(),
                    session: "default".into(),
                    origin,
                    ..Default::default()
                });
            }
        }
    }
    let mut extras: Vec<_> = saved.iter().filter(|s| !used_ids.contains(&s.id)).collect();
    extras.sort_by_key(|m| (&m.label, &m.id));
    entries.extend(extras.into_iter().map(|m| {
        saved_entry(m, HerdrOrigin::Extra, format!("saved:{}", m.id))
    }));
    entries
}

fn missing_required(entries: &[HerdrFederationEntry]) -> impl Iterator<Item = &String> {
    entries.iter()
        .filter(|e| e.origin == HerdrOrigin::Required && !e.saved)
        .map(|e| &e.target)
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

/// In-memory candidates only. Never run ssh -G on Frame 1 or during completion.
fn eligible_fleet_peers(data: &ChezmoiData) -> Vec<String> {
    let Ok(active) = data.active_target() else { return Vec::new() };
    if active.is_profile || !machine_selects_herdr(&active.name, data) {
        return Vec::new();
    }
    let required = data.network.herdr_required_for(&active.name);
    let mut peers: Vec<_> = data.resolved_hosts().into_iter()
        .filter(|peer| peer.name != active.name
            && peer.herdr_server
            && active.trust >= peer.trust
            && !required.contains(&peer.name)
            && machine_selects_herdr(&peer.name, data))
        .map(|peer| peer.name)
        .collect();
    // resolved_hosts follows the alphabetical BTreeMap order; keep ties stable.
    peers.sort_by_key(|name| data.network.order_index(name));
    peers
}

fn configured_peers(home: &Path, candidates: &[String]) -> Vec<String> {
    if candidates.is_empty() || !home.join(".ssh/config").is_file() {
        return Vec::new();
    }
    let mut peers = Vec::new();
    // Bound concurrent OpenSSH processes and collect in inventory order.
    for batch in candidates.chunks(8) {
        std::thread::scope(|scope| {
            let lookups: Vec<_> = batch.iter().map(|alias| scope.spawn(move || {
                let cfg = crate::ssh_config::resolve(home, alias)?;
                // ssh -G succeeds even for unknown aliases.
                (cfg.hostname != *alias || cfg.proxy_jump.is_some()).then(|| alias.clone())
            })).collect();
            peers.extend(lookups.into_iter().filter_map(|job| job.join().ok().flatten()));
        });
    }
    peers
}

fn required_peers(data: Option<&ChezmoiData>) -> &[String] {
    data.map(|d| d.network.herdr_required_for(&d.host)).unwrap_or_default()
}

fn local_report(home: &Path, data: Option<&ChezmoiData>) -> HerdrReport {
    HerdrReport {
        machine: data.map(|d| d.active_target_name().to_owned()).unwrap_or_default(),
        dev_selected: data.is_some_and(|d| machine_selects_herdr(d.active_target_name(), d)),
        health: inspect_local_health(home, find_herdr_bin(home)),
        required_peers: required_peers(data).to_vec(),
        ..Default::default()
    }
}

/// Zero-subprocess bootstrap report for instant TUI Frame 1.
pub fn collect_bootstrap_report(data: Option<&ChezmoiData>) -> HerdrReport {
    let mut report = local_report(&home_dir(), data);
    let fleet = data.map(eligible_fleet_peers).unwrap_or_default();
    report.entries = build_federation_entries(&report.required_peers, &fleet, &[], &[]);
    report
}

/// Collect local health and configured aliases; only --probe contacts saved peers.
pub fn collect_report_from_data(data: Option<&ChezmoiData>, probe: bool) -> HerdrReport {
    let home = home_dir();
    let mut report = local_report(&home, data);
    let health = &mut report.health;
    let candidates = data.map(eligible_fleet_peers).unwrap_or_default();
    let fleet = configured_peers(&home, &candidates);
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

    let fleet_entries = if health.list_error.is_some() { &[][..] } else { &fleet[..] };
    report.entries = if health.list_error.is_some() {
        Vec::new()
    } else {
        build_federation_entries(&report.required_peers, fleet_entries, &saved, &probes)
    };
    report.probed = probe && !probes.is_empty();
    report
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

    let missing_declared: Vec<_> = missing_required(&report.entries).cloned().collect();
    if h.installed && h.list_error.is_none() && !missing_declared.is_empty() {
        issues.push(format!(
            "missing required Herdr machine(s): {} (run `dotfiles network herdr sync`)",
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
        declared_count: report.required_peers.len(),
        available_count: report.available_count(),
        saved_count,
        enabled_count,
        missing_declared,
        issues,
    })
}

fn ensure_mutation_allowed() -> Result<()> {
    ensure!(!in_agent_jail(), "Herdr changes are disabled inside agent-jail");
    Ok(())
}

pub fn set_machine_enabled(profile_id: &str, enable: bool) -> Result<(), String> {
    ensure_mutation_allowed().map_err(|e| e.to_string())?;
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
    let saved = find_herdr_bin(&home_dir())
        .and_then(|bin| list_saved_machines(&bin).ok())
        .unwrap_or_default();
    let required = required_peers(data);
    let fleet = data.map(eligible_fleet_peers).unwrap_or_default();
    let entries = build_federation_entries(required, &fleet, &saved, &[]);
    let mut seen = BTreeSet::new();
    let mut items = Vec::new();
    for entry in &entries {
        if seen.insert(entry.name.clone()) {
            let desc = if !entry.saved {
                format!("{} (not added yet, ssh={})", entry.origin.label(), entry.target)
            } else if entry.enabled {
                format!("saved · enabled (ssh={}, session={})", entry.target, entry.session)
            } else {
                format!("saved · disabled (ssh={}, session={})", entry.target, entry.session)
            };
            items.push((entry.name.clone(), desc));
        }
    }
    // Keep aliases completable even if a saved profile uses a custom label.
    for peer in required.iter().chain(&fleet) {
        if seen.insert(peer.clone()) {
            items.push((peer.clone(), "Herdr SSH target".into()));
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
    let declared_part = if report.required_peers.is_empty() {
        "no required machines".to_string()
    } else {
        format!("required: {}", report.required_peers.join(", "))
    };
    u.print_submeta(&format!("{bin_part} · {plugin_part} · {declared_part}"));
    println!();

    if let Some(err) = &h.list_error {
        Ui::stderr().print_warn_stderr("herdr machine list failed", Some(err));
        return;
    }

    if report.entries.is_empty() {
        u.print_submeta(
            "No required or saved Herdr SSH machines on this host (use `dotfiles network herdr add <ssh-target>`).",
        );
        return;
    }

    for entry in &report.entries {
        let (icon_kind, state_txt) = if !entry.saved && entry.origin == HerdrOrigin::Fleet {
            ("off", u.cyan("available"))
        } else if !entry.saved {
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
        let origin = match entry.origin {
            HerdrOrigin::Extra => u.dim(entry.origin.label()),
            _ => u.cyan(entry.origin.label()),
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

    let missing_count = missing_required(&report.entries).count();
    let available_count = report.available_count();
    if available_count > 0 {
        u.print_submeta(&format!(
            "{available_count} auto-discovered machine(s) ready to add — run `dotfiles network herdr add <host>` to opt in."
        ));
    }
    if missing_count > 0 {
        println!();
        u.print_submeta(&format!(
            "{missing_count} required machine(s) not yet added — run `dotfiles network herdr sync` to add interactively."
        ));
    } else if !report.probed && report.entries.iter().any(|e| e.saved && e.enabled) {
        println!();
        u.print_submeta("Showing saved local status — pass `--probe` / `-p` to test live SSH reachability.");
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
    let home = home_dir();
    let (_, data) = deployed_context_strict(&home)
        .ok_or_else(|| anyhow::anyhow!("missing deployed context; run dotfiles sync"))?;
    let declared = sync_targets(&data)?;
    let herdr_bin = require_herdr_bin()?;
    let saved = list_saved_machines(&herdr_bin).map_err(|e| anyhow::anyhow!(e))?;
    let fleet = configured_peers(&home, &eligible_fleet_peers(&data));
    let entries = build_federation_entries(declared, &fleet, &saved, &[]);
    let to_add: Vec<_> = missing_required(&entries).collect();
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

    for entry in &entries {
        let name = &entry.name;
        let origin = entry.origin.label();
        if entry.saved {
            let state = if entry.enabled { "enabled" } else { "disabled" };
            u.print_detail("dim", &format!("{name:<16} {origin} · saved ({state}, kept)"));
        } else if entry.origin == HerdrOrigin::Fleet {
            u.print_detail("dim", &format!(
                "{name:<16} discovered · not added (opt-in: `dotfiles network herdr add {name}`)"
            ));
        }
    }

    if to_add.is_empty() {
        u.print_ok(if declared.is_empty() {
            "No required Herdr machines configured; discovered machines stay opt-in."
        } else {
            "All required Herdr machines are already saved."
        }, None);
        return Ok(0);
    }

    if dry_run {
        for target in to_add {
            u.print_detail(
                "warn",
                &format!("{target:<16} would run `herdr machine add {target} --label {target}`"),
            );
        }
        return Ok(0);
    }

    let mut failed = Vec::new();
    for target in to_add {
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
    let action = action.unwrap_or(HerdrAction::Status { probe: false, json: false });
    if !matches!(action, HerdrAction::Status { .. }) {
        ensure_mutation_allowed()?;
    }
    match action {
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
        let fleet = ["host-a".into(), "optional".into()];
        let entries = build_federation_entries(&declared, &fleet, &saved, &[]);
        assert_eq!(entries.len(), 5);
        assert_eq!(entries[0].origin, HerdrOrigin::Required);
        assert_eq!(missing_required(&entries).collect::<Vec<_>>(), ["lab2"]);
        assert!(entries[0].enabled);
        assert!(entries[1].saved && !entries[1].enabled);
        assert_eq!(entries[3].origin, HerdrOrigin::Fleet);
        assert_eq!(entries[4].origin, HerdrOrigin::Extra);
        assert_eq!(entries[4].name, "host-a/train");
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
            required_peers: declared.clone(),
            entries: build_federation_entries(&declared, &["optional".into()], &saved, &[]),
            probed: false,
        };
        let chk_ok = evaluate_herdr_doctor(&report_ok).expect("dev selected");
        assert_eq!(chk_ok.status, "ok");
        assert!(chk_ok.issues.is_empty());
        assert_eq!(chk_ok.saved_count, 2);
        assert_eq!(chk_ok.enabled_count, 1);
        assert_eq!(chk_ok.available_count, 1);

        // Missing declared machine + broken symlink triggers warn with distinct hints.
        let mut report_warn = report_ok.clone();
        report_warn.health.local_bin_symlink_ok = false;
        report_warn.entries = build_federation_entries(&declared, &[], &saved[..1], &[]);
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

    fn discovery_data() -> ChezmoiData {
        serde_json::from_value(serde_json::json!({
            "host": "local",
            "hosts": {
                "local": {"trust":"shared", "bundles":["agents"]},
                "required": {"trust":"shared", "bundles":["agents"]},
                "higher": {"trust":"personal", "bundles":["agents"]},
                "off": {"trust":"public", "bundles":["agents"], "herdrServer":false},
                "plain": {"trust":"shared", "bundles":[]},
                "alpha": {"trust":"shared", "bundles":["agents"]},
                "beta": {"trust":"public", "bundles":["agents"]},
                "jump": {"trust":"shared", "bundles":["agents"]},
                "first": {"trust":"public", "bundles":["agents"]}
            },
            "network": {
                "order":["higher", "first", "required", "jump"],
                "herdr":{"required":{"local":["required"]}}
            }
        })).unwrap()
    }

    #[test]
    fn herdr_fleet_respects_trust_selection_opt_out_order_and_required_precedence() {
        let mut data = discovery_data();
        assert_eq!(eligible_fleet_peers(&data), ["first", "jump", "alpha", "beta"]);
        data.hosts.get_mut("alpha").unwrap().software.exclude_mise.insert("herdr".into());
        assert_eq!(eligible_fleet_peers(&data), ["first", "jump", "beta"]);
        data.local.exclude_mise.insert("herdr".into());
        assert!(eligible_fleet_peers(&data).is_empty());
        data.local.exclude_mise.clear();
        data.host.clear();
        data.profile = "public".into();
        data.profiles.insert("public".into(), Default::default());
        assert!(eligible_fleet_peers(&data).is_empty());
    }

    #[test]
    fn herdr_bootstrap_completion_discovery_and_jail_boundaries() {
        // Isolate PATH and jail state without changing the parallel test process.
        if std::env::var_os("HERDR_TEST_CHILD").is_none() {
            let home = std::env::temp_dir().join(format!("herdr-discovery-{}", std::process::id()));
            fs::create_dir(&home).unwrap();
            fs::create_dir(home.join(".ssh")).unwrap();
            fs::write(home.join(".ssh/config"), "").unwrap();
            for (name, script) in [
                ("herdr", r#"echo "$@" >> "$HOME/herdr.log"
echo '[{"id":"work","label":"custom","target":"first","enabled":true}]'"#),
                ("ssh", r#"[ "$3" = -G ] || exit 1
echo "$4" >> "$HOME/ssh.log"
case "$4" in
  first|alpha) echo hostname 192.0.2.1 ;;
  jump) echo hostname jump; echo proxyjump first ;;
  *) echo "hostname $4" ;;
esac"#),
            ] {
                let path = home.join(name);
                fs::write(&path, format!("#!/bin/sh\n{script}\n")).unwrap();
                fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
            }
            for jail in ["1", "0"] {
                let out = Command::new(std::env::current_exe().unwrap())
                    .args(["--exact", "herdr::tests::herdr_bootstrap_completion_discovery_and_jail_boundaries", "--nocapture"])
                    .env_clear()
                    .env("HOME", &home)
                    .env("PATH", &home)
                    .env("HERDR_TEST_CHILD", "1")
                    .env("DOTFILES_AGENT_JAIL", jail)
                    .output().unwrap();
                assert!(out.status.success() && String::from_utf8_lossy(&out.stdout).contains("1 passed"),
                    "{}", String::from_utf8_lossy(&out.stderr));
            }
            fs::remove_dir_all(home).unwrap();
            return;
        }
        let home = home_dir();
        if in_agent_jail() {
            use HerdrAction::*;
            for action in [
                Sync { dry_run: false }, Sync { dry_run: true },
                Add { target: "first".into(), label: None, session: None },
                Remove { target: "first".into(), yes: true },
                Enable { target: "first".into() }, Disable { target: "first".into() },
                Reconnect { target: "first".into() },
            ] {
                assert!(cmd_herdr(Some(action)).unwrap_err().to_string().contains("agent-jail"));
            }
            assert!(set_machine_enabled("work", true).unwrap_err().contains("agent-jail"));
            assert!(!home.join("herdr.log").exists());
            return;
        }

        let data = discovery_data();
        let boot = collect_bootstrap_report(Some(&data));
        assert!(!home.join("herdr.log").exists());
        assert_eq!(boot.entries.len(), 5);
        let names: Vec<_> = completion_candidates(Some(&data)).into_iter().map(|(n, _)| n).collect();
        assert_eq!(names, ["required", "custom", "jump", "alpha", "beta", "first"]);
        assert!(!home.join("ssh.log").exists());

        let report = collect_report_from_data(Some(&data), false);
        assert_eq!(report.entries.len(), 4); // bare hostname beta isn't configured
        assert_eq!(report.entries[0].origin, HerdrOrigin::Required);
        assert!(report.entries[1].saved);
        assert_eq!(report.entries[1].name, "custom");
        for (before, after) in boot.entries.iter().zip(&report.entries) {
            assert_eq!(before.key, after.key);
            assert_eq!(before.origin, after.origin);
        }
        assert_eq!(report.available_count(), 2);
        let json = serde_json::to_value(&report).unwrap();
        assert_eq!(json["entries"][0]["declared"], true);
        assert_eq!(json["entries"][1]["origin"], "fleet");
        assert_eq!(json["entries"][1]["declared"], false);
        let calls = fs::read_to_string(home.join("ssh.log")).unwrap();
        let mut aliases: Vec<_> = calls.lines().collect();
        aliases.sort();
        assert_eq!(aliases, ["alpha", "beta", "first", "jump"]);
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
