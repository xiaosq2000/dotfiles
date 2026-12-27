use serde::{Deserialize, Serialize};
use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet};

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
pub struct WireguardDefaults {
    pub hub: Option<String>,
    pub responder: Option<String>,
    pub connection_name: Option<String>,
}

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
pub struct ChezmoiData {
    #[serde(default)]
    pub collections: Vec<Collection>,
    #[serde(default)]
    pub packages: BTreeMap<String, Tagged>,
    #[serde(default)]
    pub software_defaults: BTreeMap<String, Tagged>,
    #[serde(default)]
    pub wireguard: WireguardDefaults,
    #[serde(default)]
    pub machine: String,
    #[serde(default)]
    pub theme: String,
    #[serde(default)]
    pub machines: BTreeMap<String, MachineSpec>,
    #[serde(default)]
    pub local: SoftwareOverrides,
    #[serde(default)]
    pub bundles: BTreeMap<String, BundleSpec>,
    #[serde(default)]
    pub mise: BTreeMap<String, MiseToolSpec>,
    #[serde(default)]
    pub downloads: BTreeMap<String, DownloadSpec>,
    #[serde(default)]
    pub system_packages: BTreeMap<String, SystemPackageSpec>,
    #[serde(default)]
    pub system_policy: SystemPolicy,
    #[serde(default)]
    pub schemes: BTreeMap<String, SchemeSpec>,
    #[serde(default)]
    pub themes: BTreeMap<String, ThemeSpec>,
    /// Deployed targets for display only; never part of the context schema.
    #[serde(skip)]
    pub theme_targets: Option<String>,
    #[serde(default)]
    pub vpns: BTreeMap<String, VpnProfileSpec>,
    #[serde(default)]
    pub secrets: SecretsConfig,
    #[serde(default)]
    pub overlay: OverlayData,
}

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
#[serde(default)]
pub struct SoftwareOverrides {
    pub extra_packages: BTreeSet<String>,
    pub exclude_packages: BTreeSet<String>,
    pub extra_mise: BTreeSet<String>,
    pub exclude_mise: BTreeSet<String>,
    pub extra_downloads: BTreeSet<String>,
    pub exclude_downloads: BTreeSet<String>,
}

#[derive(Debug, Default, Deserialize, PartialEq)]
pub struct EffectiveSelection {
    pub packages: BTreeSet<String>,
    pub mise: BTreeSet<String>,
    pub downloads: BTreeSet<String>,
    pub system_packages: BTreeSet<String>,
}

impl ChezmoiData {
    /// Mirror software-selection for validated data. Local choices never apply to peers.
    pub fn effective_selection(&self, machine: &str) -> EffectiveSelection {
        let mut selected = EffectiveSelection::default();
        let Some(spec) = self.machines.get(machine) else {
            return selected;
        };
        for bundle in spec.bundles.iter().filter_map(|id| self.bundles.get(id)) {
            selected.packages.extend(bundle.packages.iter().cloned());
            selected.mise.extend(bundle.mise.iter().cloned());
            selected.downloads.extend(bundle.downloads.iter().cloned());
            selected.system_packages.extend(bundle.system_packages.iter().cloned());
        }
        if spec.alma {
            selected.downloads.insert("alma-server".into());
        }
        let sources = std::iter::once(&spec.software).chain((machine == self.machine).then_some(&self.local));
        for source in sources.clone() {
            selected.packages.extend(source.extra_packages.iter().cloned());
            selected.mise.extend(source.extra_mise.iter().cloned());
            selected.downloads.extend(source.extra_downloads.iter().cloned());
        }
        for source in sources {
            selected.packages.retain(|id| !source.exclude_packages.contains(id));
            selected.mise.retain(|id| !source.exclude_mise.contains(id));
            selected.downloads.retain(|id| !source.exclude_downloads.contains(id));
        }
        selected
    }
}

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
pub struct VpnProfileSpec {
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub provider: String,
    #[serde(default)]
    pub portal: String,
    #[serde(default)]
    pub campus_ssh_host: String,
    #[serde(default)]
    pub description: String,
}

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
pub struct OverlayData {
    #[serde(default)]
    pub attached: bool,
}

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
pub struct SecretsConfig {
    #[serde(flatten)]
    pub shared: AgeKeyConfig,
    #[serde(default, deserialize_with = "personal_key", skip_serializing_if = "Option::is_none")]
    pub personal: Option<AgeKeyConfig>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(default, rename_all = "camelCase")]
pub struct AgeKeyConfig {
    pub age_recipient: String,
    pub age_identity: String,
    pub bitwarden_item: String,
    pub bitwarden_field: String,
}

impl Default for AgeKeyConfig {
    fn default() -> Self {
        Self {
            age_identity: ".config/chezmoi/key.txt".into(),
            bitwarden_item: "chezmoi age identity".into(),
            age_recipient: String::new(),
            bitwarden_field: String::new(),
        }
    }
}

fn personal_key<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Option<AgeKeyConfig>, D::Error> {
    let Some(mut fields) = Option::<serde_json::Map<_, _>>::deserialize(d)? else {
        return Ok(None);
    };
    for (name, default) in [("ageIdentity", ".config/chezmoi/personal.key"), ("bitwardenItem", "chezmoi personal age identity")] {
        if fields.get(name).is_none_or(|v| v == "") {
            fields.insert(name.into(), default.into());
        }
    }
    serde_json::from_value(fields.into()).map_err(serde::de::Error::custom)
}

impl AgeKeyConfig {
    pub fn identity(&self) -> &str {
        if self.age_identity.is_empty() { ".config/chezmoi/key.txt" } else { &self.age_identity }
    }
}

impl SecretsConfig {
    pub fn validate(&self) -> anyhow::Result<()> {
        use std::path::{Component, Path};
        for key in std::iter::once(&self.shared).chain(&self.personal) {
            let path = Path::new(key.identity());
            anyhow::ensure!(!path.is_absolute() && !path.components().any(|c| c == Component::ParentDir),
                "invalid age identity path");
        }
        if let Some(key) = &self.personal {
            anyhow::ensure!((key.age_recipient.is_empty() || key.age_recipient != self.shared.age_recipient) &&
                Path::new(key.identity()) != Path::new(self.shared.identity()),
                "shared and personal require distinct age recipients and identities");
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Trust {
    #[default]
    Public,
    Shared,
    Personal,
}

impl MachineSpec {
    pub fn effective_trust(&self) -> anyhow::Result<Trust> {
        let vault = self.bundles.iter().any(|b| b == "vault");
        let keys = self.bundles.iter().any(|b| b == "secrets");
        anyhow::ensure!(!vault || keys, "vault requires secrets");
        match self.trust {
            None if vault => Ok(Trust::Personal),
            None if keys => Ok(Trust::Shared),
            None => Ok(Trust::Public),
            Some(Trust::Personal) if vault && keys => Ok(Trust::Personal),
            Some(Trust::Shared) if !vault && keys => Ok(Trust::Shared),
            Some(Trust::Public) if !vault => Ok(Trust::Public),
            _ => anyhow::bail!("machine trust contradicts bundles"),
        }
    }
}

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
pub struct MachineSpec {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub trust: Option<Trust>,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub bundles: Vec<String>,
    #[serde(flatten)]
    pub software: SoftwareOverrides,
    #[serde(default)]
    pub hardware_providers: Option<Vec<String>>,
    #[serde(default)]
    pub sudo: bool,
    #[serde(rename = "manageSystem", default)]
    pub manage_system: bool,
    #[serde(default)]
    pub tunnels: Vec<String>,
    #[serde(default)]
    pub vpns: Vec<String>,
    #[serde(default)]
    pub wg: bool,
    #[serde(default)]
    pub alma: bool,
    #[serde(rename = "almaAlwaysOn", default)]
    pub alma_always_on: bool,
    #[serde(rename = "networkOrder", default)]
    pub network_order: Option<u32>,
    #[serde(rename = "networkTier", default)]
    pub network_tier: Option<String>,
    #[serde(rename = "herdrMachines", default)]
    pub herdr_machines: Vec<String>,
    #[serde(rename = "virtual", default)]
    pub is_virtual: bool,
    #[serde(default)]
    pub docs: String,
    #[serde(default)]
    pub pixi: PixiRelocation,
}

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
pub struct PixiRelocation {
    #[serde(rename = "cacheDir", default)]
    pub cache_dir: String,
    #[serde(rename = "detachedEnvironments", default)]
    pub detached_environments: String,
    #[serde(rename = "repodataDir", default)]
    pub repodata_dir: String,
}

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
pub struct BundleSpec {
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub packages: Vec<String>,
    #[serde(default)]
    pub mise: Vec<String>,
    #[serde(default)]
    pub downloads: Vec<String>,
    #[serde(default)]
    pub system_packages: Vec<String>,
    #[serde(default)]
    pub hardware_providers: Vec<String>,
}

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
pub struct SystemPackageSpec {
    #[serde(default)]
    pub tags: Tags,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub probe: Vec<String>,
}

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
pub struct Tagged {
    #[serde(default)]
    pub tags: Tags,
}

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
#[serde(default)]
pub struct Tags {
    pub roles: Vec<String>,
    pub ecosystems: Vec<String>,
    pub features: Vec<String>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct Collection {
    pub name: String,
    #[serde(flatten)]
    pub rule: Tags,
    #[serde(default)]
    pub children: Vec<Collection>,
}

pub const DEFAULT_SYSTEM_MANIFEST_PATH: &str = "/var/lib/dotfiles/managed-system-files";

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct SystemPolicy {
    #[serde(default = "default_system_manifest_path")]
    pub manifest_path: String,
    #[serde(default)]
    pub allowed_prune_prefixes: Vec<String>,
    #[serde(default)]
    pub superseded_files: Vec<SupersededFileSpec>,
}

impl Default for SystemPolicy {
    fn default() -> Self {
        Self {
            manifest_path: default_system_manifest_path(),
            allowed_prune_prefixes: Vec::new(),
            superseded_files: Vec::new(),
        }
    }
}

fn default_system_manifest_path() -> String {
    DEFAULT_SYSTEM_MANIFEST_PATH.to_string()
}

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
pub struct SupersededFileSpec {
    #[serde(default)]
    pub path: String,
    #[serde(default)]
    pub replaced_by: Option<String>,
}

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
pub struct MiseToolSpec {
    #[serde(default)]
    pub tags: Tags,
    #[serde(default)]
    pub tool: String,
    #[serde(default)]
    pub version: String,
    #[serde(default)]
    pub bin: Option<String>,
    #[serde(default)]
    pub description: String,
}

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
pub struct DownloadSpec {
    #[serde(default)]
    pub tags: Tags,
    #[serde(default)]
    pub github: Option<String>,
    #[serde(default)]
    pub tag: Option<String>,
    #[serde(default)]
    pub url: Option<serde_json::Value>,
    #[serde(default)]
    pub fonts: Option<Vec<String>>,
}

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
pub struct SchemeSpec {
    #[serde(default)]
    pub description: String,
}

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
pub struct ThemeSpec {
    #[serde(default)]
    pub scheme: String,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub appearance: String,
    #[serde(default)]
    pub starship: StarshipPalette,
    #[serde(default)]
    pub fzf: FzfPalette,
}

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
pub struct StarshipPalette {
    #[serde(default)]
    pub surface: String,
    #[serde(default)]
    pub error: String,
    #[serde(default)]
    pub warn: String,
    #[serde(default)]
    pub accent: String,
    #[serde(default)]
    pub lang: String,
    #[serde(default)]
    pub vcs: String,
    #[serde(default)]
    pub primary: String,
}

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
pub struct FzfPalette {
    #[serde(default)]
    pub fg: String,
    #[serde(default)]
    pub bg: String,
    #[serde(default)]
    pub hl: String,
    #[serde(rename = "fgPlus", default)]
    pub fg_plus: String,
    #[serde(rename = "bgPlus", default)]
    pub bg_plus: String,
    #[serde(default)]
    pub border: String,
    #[serde(default)]
    pub header: String,
    #[serde(default)]
    pub spinner: String,
    #[serde(default)]
    pub info: String,
    #[serde(default)]
    pub pointer: String,
    #[serde(default)]
    pub marker: String,
    #[serde(default)]
    pub prompt: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize, Serialize)]
pub struct PolicyFile {
    #[serde(default)]
    pub secrets: PolicySecrets,
    #[serde(default)]
    pub jail: PolicyJail,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct PolicySecrets {
    #[serde(default)]
    pub age_identity: String,
    #[serde(default)]
    pub safe_chezmoi_files: Vec<String>,
    #[serde(default)]
    pub ssh_public_names: Vec<String>,
    #[serde(default)]
    pub ssh_public_dirs: Vec<String>,
    #[serde(default)]
    pub masked_dirs: Vec<String>,
    #[serde(default)]
    pub masked_files: Vec<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct PolicyJail {
    #[serde(default)]
    pub hide_system_dirs: Vec<String>,
    #[serde(default)]
    pub hide_home_dirs: Vec<String>,
    #[serde(default)]
    pub blocked_tcp_ports: Vec<u16>,
    #[serde(default)]
    pub gh_agent_dir: String,
    #[serde(default)]
    pub home_ro_dirs: Vec<String>,
    #[serde(default)]
    pub home_ro_files: Vec<String>,
    #[serde(default)]
    pub common_rw_dirs: Vec<String>,
    #[serde(default)]
    pub machine_rw_dirs: Vec<String>,
    #[serde(default)]
    pub agents: BTreeMap<String, PolicyAgentJail>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct PolicyAgentJail {
    #[serde(default)]
    pub rw_dirs: Vec<String>,
    #[serde(default)]
    pub rw_files: Vec<String>,
    #[serde(default)]
    pub own_auth_files: Vec<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct DoctorReport {
    pub status: String,
    pub checks: DoctorChecks,
}

#[derive(Debug, Clone, Serialize)]
pub struct DoctorChecks {
    pub chezmoi: ChezmoiCheck,
    pub reconcile: ReconcileCheck,
    pub secrets: SecretsCheck,
    pub toolchain: ToolchainCheck,
    pub shell_git: ShellGitCheck,
    pub agents: AgentsCheck,
    pub system: SystemCheck,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub wg: Option<WgDoctorCheck>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub herdr: Option<HerdrDoctorCheck>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize, Serialize)]
pub struct ReconcileDomainSummary {
    #[serde(default)]
    pub status: String,
    #[serde(default)]
    pub summary: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retry_hint: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub issues: Vec<String>,
}

/// User-facing 5-state projection for setup domains (separate from async UI `"loading"`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SetupState {
    Ready,
    Pending,
    NotSelected,
    Unsupported,
    Failed,
}

impl SetupState {
    pub fn label(self) -> &'static str {
        match self {
            Self::Ready => "Ready",
            Self::Pending => "Pending",
            Self::NotSelected => "Not selected",
            Self::Unsupported => "Unsupported",
            Self::Failed => "Failed",
        }
    }
}

pub fn project_domain_state(dom: &ReconcileDomainSummary) -> SetupState {
    match dom.status.as_str() {
        "error" => SetupState::Failed,
        "deferred" => SetupState::Pending,
        "skipped" => {
            if dom.reason.as_deref() == Some("not_selected") {
                SetupState::NotSelected
            } else {
                SetupState::Unsupported
            }
        }
        "ok" => {
            if dom.reason.as_deref() == Some("not_selected") {
                SetupState::NotSelected
            } else {
                SetupState::Ready
            }
        }
        _ => SetupState::Pending,
    }
}

pub fn domain_display_name(domain: &str) -> Cow<'_, str> {
    match domain {
        "secrets" => Cow::Borrowed("Secrets"),
        "overlay" => Cow::Borrowed("Overlay"),
        "system" => Cow::Borrowed("System (/)"),
        "toolchain" => Cow::Borrowed("Tools"),
        "skills" => Cow::Borrowed("Agent skills"),
        "integrations" => Cow::Borrowed("App integrations"),
        "user-services" => Cow::Borrowed("User services"),
        other => {
            if let Some(id) = other.strip_prefix("companion:").filter(|id| !id.is_empty()) {
                Cow::Owned(format!("Companion ({id})"))
            } else {
                Cow::Borrowed(other)
            }
        }
    }
}

pub const DOMAIN_DISPLAY_ORDER: &[&str] = &[
    "secrets",
    "overlay",
    "system",
    "toolchain",
    "skills",
    "integrations",
    "user-services",
];

pub fn ordered_domain_entries(
    domains: &BTreeMap<String, ReconcileDomainSummary>,
) -> Vec<(&str, &ReconcileDomainSummary)> {
    let mut out = Vec::with_capacity(domains.len());
    for &key in DOMAIN_DISPLAY_ORDER {
        if let Some(dom) = domains.get(key) {
            out.push((key, dom));
        }
    }
    for (key, dom) in domains {
        if !DOMAIN_DISPLAY_ORDER.contains(&key.as_str()) {
            out.push((key.as_str(), dom));
        }
    }
    out
}

/// Return distinct, non-empty domain issue lines that add detail beyond `dom.summary`,
/// capped to `limit` items plus the remaining overflow count.
pub fn unique_domain_issues(dom: &ReconcileDomainSummary, limit: usize) -> (Vec<&str>, usize) {
    let summary_norm = dom.summary.trim().to_ascii_lowercase();
    let mut kept: Vec<&str> = Vec::new();
    let mut seen: Vec<String> = Vec::new();
    let mut overflow = 0usize;
    for raw in &dom.issues {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            continue;
        }
        let norm = trimmed.to_ascii_lowercase();
        if !summary_norm.is_empty() && (norm == summary_norm || summary_norm.contains(&norm)) {
            continue;
        }
        if seen.contains(&norm) {
            continue;
        }
        seen.push(norm);
        if kept.len() < limit {
            kept.push(trimmed);
        } else {
            overflow += 1;
        }
    }
    (kept, overflow)
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct ReconcileCheck {
    pub status: String,
    pub state_present: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub deferred_domains: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub error_domains: Vec<String>,
    pub alma_running_stale: bool,
    pub zotero_skill_stale: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub shadowed_mise_bins: Vec<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub domains: BTreeMap<String, ReconcileDomainSummary>,
    pub issues: Vec<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct HerdrDoctorCheck {
    pub status: String,
    pub installed: bool,
    pub local_bin_symlink_ok: bool,
    pub plugin_ok: bool,
    pub declared_count: usize,
    pub saved_count: usize,
    pub enabled_count: usize,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub missing_declared: Vec<String>,
    pub issues: Vec<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct WgDoctorCheck {
    pub status: String,
    pub state: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub role: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub route: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hub_reachable: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub linger: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rtt_ms: Option<u64>,
    pub issues: Vec<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct ChezmoiCheck {
    pub status: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub machine: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub theme: Option<String>,
    pub bundles: Vec<String>,
    pub sudo: bool,
    pub manage_system: bool,
    pub source_path: Option<String>,
    pub drifted_count: usize,
    pub drifted: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub nested_chezmoidata: Vec<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct LooseKey {
    pub name: String,
    pub mode: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct SecretsCheck {
    pub status: String,
    pub age_identity_present: bool,
    pub age_identity_mode: Option<String>,
    pub loose_ssh_keys: Vec<LooseKey>,
    pub policy_json_valid: bool,
    pub issues: Vec<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct ToolchainCheck {
    pub status: String,
    pub pixi: Option<String>,
    pub mise: Option<String>,
    pub selected_mise_tools: Vec<String>,
    pub missing_mise_shims: Vec<String>,
    pub pending_markers: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub shadow_dotfiles_bin: Option<String>,
    pub issues: Vec<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct ShellGitCheck {
    pub status: String,
    pub env_sh: bool,
    pub git_xdg_config: bool,
    pub git_diff_algorithm: Option<String>,
    pub git_diff_external: Option<String>,
    pub zoxide: Option<String>,
    pub network_route: Option<String>,
    pub issues: Vec<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct AgentEntry {
    pub binary: Option<String>,
    pub instructions: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub notify_configured: Option<bool>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct JailPathOverride {
    pub path: String,
    pub enabled: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct JailOverrides {
    pub schema_version: u32,
    #[serde(default)]
    pub allow_ssh: bool,
    #[serde(default)]
    pub allow_herdr: bool,
    #[serde(default)]
    pub allow_x11: bool,
    #[serde(default)]
    pub mask_gh: bool,
    #[serde(default)]
    pub extra_ro: Vec<JailPathOverride>,
    #[serde(default)]
    pub extra_rw: Vec<JailPathOverride>,
}

impl Default for JailOverrides {
    fn default() -> Self {
        Self {
            schema_version: 1,
            allow_ssh: false,
            allow_herdr: false,
            allow_x11: false,
            mask_gh: false,
            extra_ro: Vec::new(),
            extra_rw: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct JailOverridesSummary {
    pub path: String,
    pub status: String,
    pub error: Option<String>,
    pub overrides: JailOverrides,
    pub active_relaxations: Vec<String>,
}

impl JailOverridesSummary {
    pub fn label(&self) -> String {
        if self.active_relaxations.is_empty() {
            self.status.clone()
        } else {
            format!("{} ({})", self.status, self.active_relaxations.join(" "))
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct AgentsCheck {
    pub jail_overrides: JailOverridesSummary,
    pub status: String,
    pub agent_tools_selected: bool,
    pub agent_notify: bool,
    pub gh_agent_configured: bool,
    pub agent_jail_backends: Vec<String>,
    pub active_jail: Option<String>,
    pub agents: BTreeMap<String, AgentEntry>,
    pub issues: Vec<String>,
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct SystemCheck {
    pub status: String,
    pub skipped: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub skip_reason: Option<String>,
    pub managed_files: usize,
    pub drifted_files: Vec<String>,
    pub selected_system_packages: Vec<String>,
    pub missing_packages: Vec<String>,
    pub stale_sbin_files: Vec<String>,
    pub stale_system_files: Vec<String>,
    pub prune_files: Vec<String>,
    pub manifest_path: String,
    pub manifest_needs_update: bool,
    pub needs_initramfs: bool,
    pub issues: Vec<String>,
}

impl SystemCheck {
    pub fn has_pending_changes(&self) -> bool {
        !self.skipped
            && (!self.drifted_files.is_empty()
                || !self.prune_files.is_empty()
                || !self.missing_packages.is_empty()
                || self.manifest_needs_update
                || self.needs_initramfs)
    }
}

#[derive(Debug, Clone)]
pub struct FetchItemStatus {
    pub id: String,
    pub kind: String,
    pub source: String,
    pub installed_version: Option<String>,
    pub selected: bool,
}

#[derive(Debug, Clone)]
pub struct FullSnapshot {
    pub data: Option<ChezmoiData>,
    pub policy: Option<PolicyFile>,
    pub report: DoctorReport,
    pub fetch_items: Vec<FetchItemStatus>,
    pub host: crate::host::HostReport,
    pub network: crate::network::NetworkReport,
    pub herdr: crate::herdr::HerdrReport,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn trust_and_key_defaults_are_independent() {
        let mut spec = MachineSpec::default();
        spec.bundles.push("vault".into());
        assert!(spec.effective_trust().is_err());
        spec.bundles.clear();
        assert!(serde_json::from_str::<SecretsConfig>(r#"{"personal":null}"#).unwrap().personal.is_none());
        for (bundle, expected) in [("", Trust::Public), ("secrets", Trust::Shared), ("vault", Trust::Personal)] {
            spec.bundles.push(bundle.into());
            assert_eq!(spec.effective_trust().unwrap(), expected);
        }
        spec.trust = Some(Trust::Shared);
        assert!(spec.effective_trust().is_err());
        let mut keys: SecretsConfig = serde_json::from_str(r#"{"ageRecipient":"a","personal":{"ageRecipient":"b"}}"#).unwrap();
        keys.validate().unwrap();
        assert_eq!(keys.shared.bitwarden_item, "chezmoi age identity");
        let personal = keys.personal.as_mut().unwrap();
        assert_eq!(personal.identity(), ".config/chezmoi/personal.key");
        assert_eq!(personal.bitwarden_item, "chezmoi personal age identity");
        personal.age_recipient.clear();
        personal.age_identity = keys.shared.age_identity.clone();
        assert!(keys.validate().is_err());
    }

    #[test]
    fn effective_selection_matches_template_fixture() {
        #[derive(Deserialize)]
        struct Fixture {
            #[serde(flatten)]
            data: ChezmoiData,
            expected: EffectiveSelection,
        }
        let Fixture { data, expected } =
            basic_toml::from_str(include_str!("../../tests/fixtures/selection.toml")).unwrap();
        assert_eq!(data.effective_selection(&data.machine), expected);
    }

    #[test]
    fn domain_display_name_formats_builtin_and_companion_domains() {
        assert_eq!(domain_display_name("secrets"), "Secrets");
        assert_eq!(domain_display_name("system"), "System (/)");
        assert_eq!(domain_display_name("toolchain"), "Tools");
        assert_eq!(domain_display_name("skills"), "Agent skills");
        assert_eq!(domain_display_name("integrations"), "App integrations");
        assert_eq!(domain_display_name("user-services"), "User services");
        assert_eq!(
            domain_display_name("companion:example-net"),
            "Companion (example-net)"
        );
        assert_eq!(domain_display_name("companion:ops"), "Companion (ops)");
        assert_eq!(domain_display_name("companion:"), "companion:");
        assert_eq!(domain_display_name("custom"), "custom");
    }

    #[test]
    fn ordered_domain_entries_places_core_first_then_sorted_extras() {
        let mut domains = BTreeMap::new();
        for name in [
            "companion:zeta",
            "user-services",
            "companion:example-net",
            "toolchain",
            "companion:alpha",
            "secrets",
            "skills",
            "system",
            "integrations",
        ] {
            domains.insert(name.to_string(), ReconcileDomainSummary::default());
        }
        let ordered: Vec<&str> = ordered_domain_entries(&domains)
            .into_iter()
            .map(|(k, _)| k)
            .collect();
        assert_eq!(
            ordered,
            vec![
                "secrets",
                "system",
                "toolchain",
                "skills",
                "integrations",
                "user-services",
                "companion:alpha",
                "companion:example-net",
                "companion:zeta",
            ]
        );
    }

    #[test]
    fn system_check_has_pending_changes_includes_needs_initramfs() {
        let mut sys = SystemCheck {
            status: "warn".to_string(),
            skipped: false,
            skip_reason: None,
            managed_files: 1,
            drifted_files: vec![],
            selected_system_packages: vec![],
            missing_packages: vec![],
            stale_sbin_files: vec![],
            stale_system_files: vec![],
            prune_files: vec![],
            manifest_path: DEFAULT_SYSTEM_MANIFEST_PATH.to_string(),
            manifest_needs_update: false,
            needs_initramfs: true,
            issues: vec![],
        };
        assert!(sys.has_pending_changes());
        sys.skipped = true;
        assert!(!sys.has_pending_changes());
    }
}
