use serde::{Deserialize, Serialize};
use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet};

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
pub struct ChezmoiData {
    #[serde(default)]
    pub collections: Vec<Collection>,
    #[serde(default)]
    pub packages: BTreeMap<String, Tagged>,
    #[serde(default)]
    pub software_defaults: BTreeMap<String, Tagged>,
    #[serde(default)]
    pub network: NetworkSpec,
    #[serde(rename = "wireguard", default, skip_serializing, deserialize_with = "reject_wireguard")]
    pub _retired_wireguard: (),
    /// Only set after accepting the private fleet paired with the deployed context.
    #[serde(skip)]
    pub fleet_loaded: bool,
    #[serde(default)]
    pub host: String,
    #[serde(default)]
    pub profile: String,
    #[serde(default)]
    pub theme: String,
    #[serde(default)]
    pub effective_pixi: Option<PixiRelocation>,
    #[serde(default)]
    pub profiles: BTreeMap<String, ProfileSpec>,
    #[serde(default)]
    pub hosts: BTreeMap<String, HostSpec>,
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

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct NetworkSpec {
    pub order: Vec<String>,
    pub mesh: MeshSpec,
    pub tunnels: BTreeMap<String, Vec<String>>,
    pub herdr: HerdrSpec,
}

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct MeshSpec {
    #[serde(default, deserialize_with = "mesh_name", skip_serializing_if = "String::is_empty")]
    pub name: String,
    pub relays: Vec<String>,
    pub proxies: BTreeMap<String, Vec<String>>,
}

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct HerdrSpec {
    pub required: BTreeMap<String, Vec<String>>,
}

fn mesh_name<'de, D: serde::Deserializer<'de>>(de: D) -> Result<String, D::Error> {
    let name = String::deserialize(de)?;
    let name = name.trim();
    if name.is_empty() {
        return Err(serde::de::Error::custom("network.mesh.name must be a non-empty string"));
    }
    Ok(name.into())
}

impl NetworkSpec {
    pub fn tunnels_for(&self, host: &str) -> &[String] {
        self.tunnels.get(host).map(Vec::as_slice).unwrap_or_default()
    }

    pub fn herdr_required_for(&self, host: &str) -> &[String] {
        self.herdr.required.get(host).map(Vec::as_slice).unwrap_or_default()
    }

    pub fn order_index(&self, host: &str) -> usize {
        self.order.iter().position(|id| id == host).unwrap_or(usize::MAX)
    }
}

impl ChezmoiData {
    pub fn vpns_for(&self, host: &str) -> Vec<String> {
        self.vpns.iter()
            .filter(|(_, vpn)| vpn.clients.iter().any(|id| id == host))
            .map(|(id, _)| id.clone())
            .collect()
    }

    /// Active target name: concrete host if set, otherwise public profile.
    pub fn active_target_name(&self) -> &str {
        if !self.host.is_empty() {
            &self.host
        } else {
            &self.profile
        }
    }

    pub fn has_targets(&self) -> bool {
        !self.active_target_name().is_empty() || !self.hosts.is_empty() || !self.profiles.is_empty()
    }

    pub fn resolve_host(&self, name: &str) -> anyhow::Result<ResolvedTarget> {
        for h in self.hosts.keys() {
            anyhow::ensure!(
                !self.profiles.contains_key(h),
                "name {h:?} cannot appear in both profiles and hosts"
            );
        }
        let Some(host) = self.hosts.get(name) else {
            anyhow::bail!("unknown host: {name}");
        };
        for (field, present) in [
            ("sudo", host.legacy_sudo.is_some()),
            ("virtual", host.legacy_virtual.is_some()),
            ("hardware_providers", host.legacy_hardware_providers.is_some()),
            ("alma", host.legacy_alma.is_some()),
            ("mesh", host.legacy_mesh.is_some()),
        ] {
            anyhow::ensure!(!present, "hosts.{name}: field {field:?} is not allowed in the M7 schema");
        }
        let (base_bundles, base_manage_system, base_description) = match host.profile.as_deref() {
            Some(parent_name) if !parent_name.is_empty() => {
                anyhow::ensure!(
                    host.bundles.is_none(),
                    "hosts.{name}: cannot set both profile and bundles; use extra_bundles / exclude_bundles"
                );
                let parent = self.resolve_profile(parent_name).map_err(|e| {
                    anyhow::anyhow!("hosts.{name}: invalid parent profile {parent_name:?}: {e}")
                })?;
                (parent.bundles, parent.manage_system, parent.description)
            }
            _ => {
                let raw_bundles = host.bundles.clone().ok_or_else(|| {
                    anyhow::anyhow!("hosts.{name}: must declare profile or bundles (use [] for config-only)")
                })?;
                (raw_bundles, false, String::new())
            }
        };
        if !self.bundles.is_empty() {
            for b in base_bundles
                .iter()
                .chain(&host.extra_bundles)
                .chain(&host.exclude_bundles)
            {
                anyhow::ensure!(
                    self.bundles.contains_key(b),
                    "hosts.{name} selects unknown bundle {b:?}"
                );
            }
        }
        let mut bundles = Vec::new();
        for b in base_bundles.into_iter().chain(host.extra_bundles.iter().cloned()) {
            if !host.exclude_bundles.contains(&b) && !bundles.contains(&b) {
                bundles.push(b);
            }
        }
        let trust = host.trust.unwrap_or_default();
        let manage_system = host.manage_system.unwrap_or(base_manage_system);
        for bundle in ["alma", "mesh"] {
            anyhow::ensure!(
                !bundles.iter().any(|b| b == bundle) || (trust == Trust::Personal && manage_system),
                "hosts.{name}: {bundle} bundle requires trust = personal and manageSystem = true"
            );
        }
        let has_alma = bundles.iter().any(|b| b == "alma");
        anyhow::ensure!(
            !host.alma_always_on || has_alma,
            "hosts.{name}: almaAlwaysOn requires the alma bundle"
        );
        let description = if host.description.is_empty() {
            base_description
        } else {
            host.description.clone()
        };
        let resolved = ResolvedTarget {
            name: name.to_string(),
            is_profile: false,
            profile: host.profile.clone().filter(|p| !p.is_empty()),
            trust,
            description,
            bundles,
            software: host.software.clone(),
            manage_system,
            herdr_server: host.herdr_server.unwrap_or(true),
            alma_always_on: host.alma_always_on,
            docs: host.docs.clone(),
            pixi: host.pixi.clone(),
        };
        anyhow::ensure!(
            !(resolved.mesh() && resolved.mesh_relay()),
            "hosts.{name}: mesh and mesh-relay are mutually exclusive"
        );
        if self.network.mesh.relays.iter().any(|id| id == name) {
            anyhow::ensure!(
                !resolved.mesh() && (trust == Trust::Public || resolved.mesh_relay()),
                "network.mesh.relays: {name} must not select mesh and must have public trust or select mesh-relay"
            );
        }
        if resolved.mesh() || resolved.mesh_relay() {
            let excludes_core = |s: &SoftwareOverrides| s.exclude_downloads.iter().any(|id| id == "easytier");
            anyhow::ensure!(
                !excludes_core(&host.software) && (name != self.host || !excludes_core(&self.local)),
                "exclude_downloads cannot remove easytier while mesh or mesh-relay is selected"
            );
        }
        Ok(resolved)
    }

    pub fn resolve_profile(&self, name: &str) -> anyhow::Result<ResolvedTarget> {
        for h in self.hosts.keys() {
            anyhow::ensure!(
                !self.profiles.contains_key(h),
                "name {h:?} cannot appear in both profiles and hosts"
            );
        }
        let Some(prof) = self.profiles.get(name) else {
            anyhow::bail!("unknown profile: {name}");
        };
        for (field, present) in [
            ("sudo", prof.legacy_sudo.is_some()),
            ("virtual", prof.legacy_virtual.is_some()),
            ("hardware_providers", prof.legacy_hardware_providers.is_some()),
            ("alma", prof.legacy_alma.is_some()),
            ("mesh", prof.legacy_mesh.is_some()),
            ("trust", prof.legacy_trust.is_some()),
        ] {
            anyhow::ensure!(!present, "profiles.{name}: field {field:?} is not allowed");
        }
        if !self.bundles.is_empty() {
            for b in &prof.bundles {
                anyhow::ensure!(
                    self.bundles.contains_key(b),
                    "profiles.{name} selects unknown bundle {b:?}"
                );
            }
        }
        let mut bundles = Vec::new();
        for b in &prof.bundles {
            if !bundles.contains(b) {
                bundles.push(b.clone());
            }
        }
        for bundle in ["alma", "mesh", "mesh-relay"] {
            anyhow::ensure!(
                !bundles.iter().any(|b| b == bundle),
                "profiles.{name}: {bundle} bundle is only allowed on concrete hosts"
            );
        }
        Ok(ResolvedTarget {
            name: name.to_string(),
            is_profile: true,
            profile: Some(name.to_string()),
            trust: Trust::Public,
            description: prof.description.clone(),
            bundles,
            manage_system: prof.manage_system,
            ..Default::default()
        })
    }

    pub fn resolve_target(&self, name: &str) -> anyhow::Result<ResolvedTarget> {
        if self.hosts.contains_key(name) {
            self.resolve_host(name)
        } else if self.profiles.contains_key(name) {
            self.resolve_profile(name)
        } else {
            anyhow::bail!("unknown host or profile: {name}")
        }
    }

    pub fn active_target(&self) -> anyhow::Result<ResolvedTarget> {
        let name = self.active_target_name();
        anyhow::ensure!(!name.is_empty(), "missing active host or profile");
        if !self.host.is_empty() {
            self.resolve_host(&self.host)
        } else {
            self.resolve_profile(&self.profile)
        }
    }

    /// Resolve all concrete hosts (excluding public profiles).
    pub fn resolved_hosts(&self) -> Vec<ResolvedTarget> {
        self.hosts
            .keys()
            .filter_map(|name| self.resolve_host(name).ok())
            .collect()
    }

    /// Mirror software-selection for validated data. Local choices never apply to peers.
    pub fn effective_selection(&self, target_name: &str) -> EffectiveSelection {
        let mut selected = EffectiveSelection::default();
        let Ok(spec) = self.resolve_target(target_name) else {
            return selected;
        };
        for bundle in spec.bundles.iter().filter_map(|id| self.bundles.get(id)) {
            selected.packages.extend(bundle.packages.iter().cloned());
            selected.mise.extend(bundle.mise.iter().cloned());
            selected.downloads.extend(bundle.downloads.iter().cloned());
            selected.system_packages.extend(bundle.system_packages.iter().cloned());
        }
        let sources = std::iter::once(&spec.software)
            .chain((target_name == self.active_target_name()).then_some(&self.local));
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
    pub clients: Vec<String>,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub provider: String,
    #[serde(default)]
    pub portal: String,
    #[serde(default)]
    pub campus_ssh_host: String,
    #[serde(default)]
    pub campus_probe_endpoint: String,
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

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
pub struct ProfileSpec {
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub bundles: Vec<String>,
    #[serde(rename = "manageSystem", default)]
    pub manage_system: bool,
    #[serde(rename = "sudo", default, skip_serializing)]
    pub legacy_sudo: Option<serde_json::Value>,
    #[serde(rename = "virtual", default, skip_serializing)]
    pub legacy_virtual: Option<serde_json::Value>,
    #[serde(rename = "hardware_providers", default, skip_serializing)]
    pub legacy_hardware_providers: Option<serde_json::Value>,
    #[serde(rename = "alma", default, skip_serializing)]
    pub legacy_alma: Option<serde_json::Value>,
    #[serde(rename = "mesh", default, skip_serializing)]
    pub legacy_mesh: Option<serde_json::Value>,
    #[serde(rename = "trust", default, skip_serializing)]
    pub legacy_trust: Option<serde_json::Value>,
}

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
pub struct HostSpec {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub profile: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub trust: Option<Trust>,
    #[serde(default)]
    pub description: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bundles: Option<Vec<String>>,
    #[serde(default)]
    pub extra_bundles: Vec<String>,
    #[serde(default)]
    pub exclude_bundles: Vec<String>,
    #[serde(flatten)]
    pub software: SoftwareOverrides,
    #[serde(rename = "manageSystem", default, skip_serializing_if = "Option::is_none")]
    pub manage_system: Option<bool>,
    #[serde(rename = "herdrServer", default, skip_serializing_if = "Option::is_none")]
    pub herdr_server: Option<bool>,
    #[serde(rename = "almaAlwaysOn", default)]
    pub alma_always_on: bool,
    #[serde(default)]
    pub docs: String,
    #[serde(default)]
    pub pixi: PixiRelocation,
    #[serde(rename = "sudo", default, skip_serializing)]
    pub legacy_sudo: Option<serde_json::Value>,
    #[serde(rename = "virtual", default, skip_serializing)]
    pub legacy_virtual: Option<serde_json::Value>,
    #[serde(rename = "hardware_providers", default, skip_serializing)]
    pub legacy_hardware_providers: Option<serde_json::Value>,
    #[serde(rename = "alma", default, skip_serializing)]
    pub legacy_alma: Option<serde_json::Value>,
    #[serde(rename = "mesh", default, skip_serializing)]
    pub legacy_mesh: Option<serde_json::Value>,
    #[serde(rename = "wg", default, skip_serializing, deserialize_with = "reject_wg")]
    pub _retired_wg: (),
    // Host extensions are allowed, but retired relationship keys must fail closed.
    #[serde(
        rename = "networkTier",
        alias = "networkOrder",
        alias = "vpns",
        alias = "tunnels",
        alias = "herdrMachines",
        default,
        skip_serializing,
        deserialize_with = "reject_host_relationship"
    )]
    pub _retired_network: (),
}

pub(crate) fn reject_wireguard<'de, D: serde::Deserializer<'de>>(_: D) -> Result<(), D::Error> {
    Err(serde::de::Error::custom(
        "[wireguard] is retired in Phase 3B; remove it and use [network.mesh]",
    ))
}

fn reject_wg<'de, D: serde::Deserializer<'de>>(_: D) -> Result<(), D::Error> {
    Err(serde::de::Error::custom(
        "wg is retired in Phase 3B; remove wg from data/hosts.toml (use the mesh bundle on eligible personal hosts)",
    ))
}

fn reject_host_relationship<'de, D: serde::Deserializer<'de>>(_: D) -> Result<(), D::Error> {
    Err(serde::de::Error::custom("retired host relationship; use data/network.toml"))
}

#[derive(Debug, Clone, Default)]
pub struct ResolvedTarget {
    pub name: String,
    pub is_profile: bool,
    pub profile: Option<String>,
    pub trust: Trust,
    pub description: String,
    pub bundles: Vec<String>,
    pub software: SoftwareOverrides,
    pub manage_system: bool,
    pub herdr_server: bool,
    pub alma_always_on: bool,
    pub docs: String,
    pub pixi: PixiRelocation,
}

impl ResolvedTarget {
    pub fn kind(&self) -> &'static str {
        if self.is_profile { "profile" } else { "host" }
    }

    pub fn has_bundle(&self, name: &str) -> bool {
        self.bundles.iter().any(|b| b == name)
    }

    pub fn mesh(&self) -> bool {
        self.has_bundle("mesh")
    }

    pub fn mesh_relay(&self) -> bool {
        self.has_bundle("mesh-relay")
    }

    pub fn alma(&self) -> bool {
        self.has_bundle("alma")
    }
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
    pub mesh: Option<MeshDoctorCheck>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mesh_relay: Option<MeshRelayDoctorCheck>,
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
    pub mesh_running_stale: bool,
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
    pub available_count: usize,
    pub saved_count: usize,
    pub enabled_count: usize,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub missing_declared: Vec<String>,
    pub issues: Vec<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct MeshDoctorCheck {
    pub status: String,
    pub intent: String,
    pub state: String,
    pub interface: bool,
    pub ssh: bool,
    pub peers: usize,
    pub issues: Vec<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct MeshRelayDoctorCheck {
    pub status: String,
    pub state: String,
    pub binary: bool,
    pub config: bool,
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
    pub kind: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub theme: Option<String>,
    pub bundles: Vec<String>,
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
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub pending_enables: Vec<String>,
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
                || !self.pending_enables.is_empty()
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
    fn mesh_name_is_optional_but_must_be_nonblank() {
        let parse = |s: &str| serde_json::from_str::<MeshSpec>(s);
        let default = parse("{}").unwrap();
        assert!(default.name.is_empty());
        assert!(parse(&serde_json::to_string(&default).unwrap()).is_ok());
        assert_eq!(parse(r#"{"name":"  Example Mesh  "}"#).unwrap().name, "Example Mesh");
        for invalid in [r#"{"name":""}"#, r#"{"name":"  "}"#, r#"{"name":42}"#, r#"{"name":null}"#] {
            assert!(parse(invalid).is_err(), "{invalid}");
        }
    }

    #[test]
    fn retired_wg_is_rejected_even_when_disabled() {
        let err = serde_json::from_str::<ChezmoiData>(r#"{"wireguard":{}}"#).unwrap_err();
        assert!(err.to_string().contains("[wireguard] is retired"));
        for value in [serde_json::json!(false), serde_json::json!(true), serde_json::Value::Null] {
            let err = serde_json::from_value::<HostSpec>(serde_json::json!({"wg": value})).unwrap_err();
            assert!(err.to_string().contains("wg is retired in Phase 3B"));
        }
    }

    #[test]
    fn retired_host_relationships_are_rejected_even_when_empty() {
        for key in ["networkTier", "networkOrder", "vpns", "tunnels", "herdrMachines"] {
            assert!(serde_json::from_value::<HostSpec>(serde_json::json!({(key): null})).is_err());
        }
    }

    #[test]
    fn mesh_relay_is_host_only_and_does_not_require_system_access() {
        let mut data = ChezmoiData { host: "relay-b".into(), ..Default::default() };
        let relay = vec!["mesh-relay".to_string()];
        data.profiles.insert("bad".into(), ProfileSpec { bundles: relay.clone(), ..Default::default() });
        assert!(data.resolve_profile("bad").is_err());
        data.network.mesh.relays.push(data.host.clone());
        let mut spec = HostSpec { bundles: Some(relay), ..Default::default() };
        for trust in [Trust::Public, Trust::Shared, Trust::Personal] {
            for manage in [false, true] {
                spec.trust = Some(trust);
                spec.manage_system = Some(manage);
                data.hosts.insert(data.host.clone(), spec.clone());
                assert!(data.active_target().unwrap().mesh_relay());
            }
        }
        data.local.exclude_downloads.insert("easytier".into());
        assert!(data.active_target().is_err());
        spec.software.exclude_downloads = std::mem::take(&mut data.local.exclude_downloads);
        data.hosts.insert(data.host.clone(), spec.clone());
        assert!(data.active_target().is_err());
        spec.software.exclude_downloads.clear();
        spec.bundles = Some(vec![]);
        data.hosts.insert(data.host.clone(), spec.clone());
        assert!(data.active_target().is_err());
        data.network.mesh.relays.clear();
        spec.bundles = Some(vec!["mesh".into(), "mesh-relay".into()]);
        data.hosts.insert(data.host.clone(), spec);
        assert!(data.active_target().is_err());
    }

    #[test]
    fn trust_profiles_hosts_and_keys_are_orthogonal() {
        let mut data = ChezmoiData::default();
        data.profiles.insert(
            "desktop".into(),
            ProfileSpec {
                description: "Desktop".into(),
                bundles: vec!["core".into(), "dev".into(), "desktop".into()],
                manage_system: true,
                ..Default::default()
            },
        );
        data.hosts.insert(
            "box".into(),
            HostSpec {
                profile: Some("desktop".into()),
                trust: Some(Trust::Personal),
                extra_bundles: vec!["crypto".into(), "keyring".into(), "alma".into()],
                exclude_bundles: vec!["dev".into()],
                ..Default::default()
            },
        );
        data.host = "box".into();
        let resolved = data.active_target().unwrap();
        assert_eq!(resolved.trust, Trust::Personal);
        assert!(resolved.manage_system);
        assert!(resolved.alma());
        assert!(resolved.herdr_server);
        assert!(!data.resolve_profile("desktop").unwrap().herdr_server);
        data.hosts.get_mut("box").unwrap().herdr_server = Some(false);
        assert!(!data.active_target().unwrap().herdr_server);
        assert_eq!(resolved.bundles, vec!["core", "desktop", "crypto", "keyring", "alma"]);

        // Trust is independent of bundles: a shared host can have no crypto bundle, and a public host can have crypto.
        data.hosts.insert(
            "pub-crypto".into(),
            HostSpec {
                bundles: Some(vec!["core".into(), "crypto".into()]),
                ..Default::default()
            },
        );
        assert_eq!(data.resolve_host("pub-crypto").unwrap().trust, Trust::Public);

        // Alma requires personal trust + manageSystem = true.
        data.hosts.insert(
            "bad-alma".into(),
            HostSpec {
                bundles: Some(vec!["core".into(), "alma".into()]),
                trust: Some(Trust::Shared),
                manage_system: Some(true),
                ..Default::default()
            },
        );
        assert!(data.resolve_host("bad-alma").is_err());

        // Cannot set both profile and bundles on a host.
        data.hosts.insert(
            "both".into(),
            HostSpec {
                profile: Some("desktop".into()),
                bundles: Some(vec!["core".into()]),
                ..Default::default()
            },
        );
        assert!(data.resolve_host("both").is_err());

        // Host with neither profile nor bundles must be rejected (matches Go effective-host).
        data.hosts.insert("empty".into(), HostSpec::default());
        assert!(data.resolve_host("empty").is_err());

        let mut mesh = HostSpec {
            bundles: Some(vec!["mesh".into()]),
            trust: Some(Trust::Personal),
            manage_system: Some(true),
            ..Default::default()
        };
        data.hosts.insert("node".into(), mesh.clone());
        assert!(data.resolve_host("node").unwrap().mesh());
        for (trust, manage) in [(Trust::Shared, true), (Trust::Public, true), (Trust::Personal, false)] {
            mesh.trust = Some(trust);
            mesh.manage_system = Some(manage);
            data.hosts.insert("node".into(), mesh.clone());
            assert!(data.resolve_host("node").is_err());
        }
        data.hosts.insert("node".into(), serde_json::from_str(r#"{"bundles":[],"mesh":false}"#).unwrap());
        assert!(data.resolve_host("node").is_err());
        data.profiles.insert("bad-mesh".into(), ProfileSpec { bundles: vec!["mesh".into()], ..Default::default() });
        assert!(data.resolve_profile("bad-mesh").is_err());

        // Retired M6 fields (sudo, alma) must be rejected fail-closed.
        data.hosts.insert(
            "legacy".into(),
            serde_json::from_str(r#"{"bundles":["core"],"sudo":true}"#).unwrap(),
        );
        assert!(data.resolve_host("legacy").is_err());

        // Unknown bundle must be rejected when bundle catalog is present.
        data.bundles.insert("core".into(), BundleSpec::default());
        data.hosts.insert(
            "typo".into(),
            HostSpec {
                bundles: Some(vec!["core".into(), "nonexistent".into()]),
                ..Default::default()
            },
        );
        assert!(data.resolve_host("typo").is_err());

        assert!(serde_json::from_str::<SecretsConfig>(r#"{"personal":null}"#).unwrap().personal.is_none());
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
        assert_eq!(data.effective_selection(data.active_target_name()), expected);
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
            pending_enables: vec![],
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
