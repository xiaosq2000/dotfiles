use crate::hardware_providers::{self, ProviderRecord};
use crate::infra::home_dir;
use crate::model::ChezmoiData;
use crate::platform::{HostSummary, collect_host_summary};
use serde::Serialize;
use std::path::{Path, PathBuf};
use std::thread;

#[derive(Debug, Clone, Serialize)]
pub struct HostReport {
    #[serde(rename = "cards")]
    pub providers: Vec<ProviderRecord>,
    #[serde(skip)]
    pub trusted_provider_ids: Vec<String>,
    #[serde(skip)]
    pub provider_home: Option<PathBuf>,
    pub system: HostSummary,
}

impl HostReport {
    pub fn provider_home_dir(&self) -> PathBuf {
        self.provider_home.clone().unwrap_or_else(home_dir)
    }
}

/// Strict deployed-only host data for local hardware authorization and provider probing.
/// Never falls back to live `chezmoi data` when `context.json` is missing, malformed, or unsafe.
pub fn deployed_local_host_data(home: &Path) -> Option<ChezmoiData> {
    let (_, data) = crate::infra::deployed_context_strict(home)?;
    let has_data = data.has_targets() || !data.bundles.is_empty();
    has_data.then_some(data)
}

/// Read deployed `ChezmoiData` strictly from `<home>/.config/dotfiles/context.json`
/// without consulting process `XDG_CONFIG_HOME` or spawning `chezmoi data`.
pub fn deployed_context_data_in_home(home: &Path) -> Option<ChezmoiData> {
    let data = crate::infra::read_context_data(&home.join(".config/dotfiles/context.json"))?;
    let has_data = data.has_targets() || !data.bundles.is_empty();
    has_data.then_some(data)
}

pub fn collect_report_with_data(data: Option<&ChezmoiData>) -> HostReport {
    let trusted = hardware_providers::trusted_providers_local(data);
    let mut report = collect_report_with_trusted(&home_dir(), &trusted);
    report.provider_home = None;
    report
}

pub fn collect_report_with_trusted(home: &Path, trusted: &[String]) -> HostReport {
    let (providers, system) = thread::scope(|scope| {
        let h_prov = scope.spawn(move || hardware_providers::probe_providers(home, trusted));
        let h_sys = scope.spawn(collect_host_summary);
        (
            h_prov.join().unwrap_or_default(),
            h_sys.join().unwrap_or_else(|_| collect_host_summary()),
        )
    });

    HostReport {
        providers,
        trusted_provider_ids: trusted.to_vec(),
        provider_home: Some(home.to_path_buf()),
        system,
    }
}

/// Zero-subprocess host snapshot for instant TUI first paint.
/// Provider status hydrates asynchronously.
pub fn collect_bootstrap_report_with_data(data: Option<&ChezmoiData>) -> HostReport {
    let trusted = hardware_providers::trusted_providers_local(data);
    collect_bootstrap_report_with_trusted(&trusted)
}

pub fn collect_bootstrap_report_with_trusted(trusted: &[String]) -> HostReport {
    HostReport {
        providers: hardware_providers::collect_bootstrap_cards(trusted),
        trusted_provider_ids: trusted.to_vec(),
        provider_home: None,
        system: collect_host_summary(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn host_report_serializes_cards_and_system_when_populated_or_empty() {
        let trusted: Vec<String> = ["keymap", "dgpu", "battery", "refresh", "logid"]
            .into_iter()
            .map(String::from)
            .collect();

        let populated = collect_bootstrap_report_with_trusted(&trusted);
        assert_eq!(populated.providers.len(), 5);
        assert_eq!(populated.trusted_provider_ids, trusted);
        let pop_json: serde_json::Value = serde_json::to_value(&populated).unwrap();
        let pop_obj = pop_json.as_object().expect("JSON object");
        assert_eq!(pop_obj.len(), 2);
        assert_eq!(pop_obj["cards"].as_array().unwrap().len(), 5);
        assert!(pop_obj.contains_key("system"));
        assert!(!pop_obj.contains_key("trusted_provider_ids"));
        assert!(!pop_obj.contains_key("provider_home"));

        let empty = collect_bootstrap_report_with_trusted(&[]);
        assert!(empty.providers.is_empty());
        let empty_json: serde_json::Value = serde_json::to_value(&empty).unwrap();
        let empty_obj = empty_json.as_object().expect("JSON object");
        assert_eq!(empty_obj.len(), 2);
        assert_eq!(empty_obj["cards"].as_array().unwrap().len(), 0);
        assert!(empty_obj.contains_key("system"));
    }

    #[test]
    fn dotfiles_host_override_selects_matching_providers() {
        use crate::model::{BundleSpec, HostSpec, ProfileSpec};
        use std::collections::BTreeMap;

        let mut bundles = BTreeMap::new();
        bundles.insert("core".to_string(), BundleSpec::default());
        bundles.insert(
            "peripherals".to_string(),
            BundleSpec {
                hardware_providers: vec!["keymap".into(), "logid".into()],
                ..Default::default()
            },
        );
        bundles.insert(
            "power-display".to_string(),
            BundleSpec {
                hardware_providers: vec!["dgpu".into(), "battery".into()],
                ..Default::default()
            },
        );
        let mut profiles = BTreeMap::new();
        profiles.insert(
            "server".to_string(),
            ProfileSpec {
                bundles: vec!["core".into()],
                ..Default::default()
            },
        );
        let mut hosts = BTreeMap::new();
        hosts.insert(
            "desktop-host".to_string(),
            HostSpec {
                bundles: Some(vec!["core".into(), "peripherals".into()]),
                ..Default::default()
            },
        );
        hosts.insert(
            "mobile-host".to_string(),
            HostSpec {
                bundles: Some(vec!["core".into(), "power-display".into()]),
                ..Default::default()
            },
        );
        let data = ChezmoiData {
            host: "desktop-host".to_string(),
            profiles,
            hosts,
            bundles,
            ..Default::default()
        };

        assert_eq!(
            hardware_providers::trusted_providers_with_overrides(Some(&data), None),
            vec!["keymap", "logid"]
        );
        assert_eq!(
            hardware_providers::trusted_providers_with_overrides(Some(&data), Some(" mobile-host ")),
            vec!["dgpu", "battery"]
        );
        assert!(
            hardware_providers::trusted_providers_with_overrides(Some(&data), Some("server"))
                .is_empty()
        );
    }
}
