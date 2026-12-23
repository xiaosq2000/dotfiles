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

pub fn deployed_host_data(home: &Path) -> Option<ChezmoiData> {
    let (_, data) = crate::infra::deployed_context(home);
    let has_data =
        !data.machine.is_empty() || !data.machines.is_empty() || !data.bundles.is_empty();
    has_data.then_some(data)
}

/// Read deployed `ChezmoiData` strictly from `<home>/.config/dotfiles/context.json`
/// without consulting process `XDG_CONFIG_HOME` or spawning `chezmoi data`.
pub fn deployed_context_data_in_home(home: &Path) -> Option<ChezmoiData> {
    let data = crate::infra::read_context_data(&home.join(".config/dotfiles/context.json"))?;
    let has_data =
        !data.machine.is_empty() || !data.machines.is_empty() || !data.bundles.is_empty();
    has_data.then_some(data)
}

pub fn collect_report_with_data(data: Option<&ChezmoiData>) -> HostReport {
    let trusted = hardware_providers::trusted_providers(data);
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
    let trusted = hardware_providers::trusted_providers(data);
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
    fn dotfiles_machine_override_selects_matching_providers() {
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
            "mobile".to_string(),
            BundleSpec {
                hardware_providers: vec!["dgpu".into(), "battery".into()],
                ..Default::default()
            },
        );
        let mut machines = BTreeMap::new();
        machines.insert(
            "desktop-host".to_string(),
            MachineSpec {
                bundles: vec!["core".into(), "desktop".into()],
                ..Default::default()
            },
        );
        machines.insert(
            "mobile-host".to_string(),
            MachineSpec {
                bundles: vec!["core".into(), "desktop".into(), "mobile".into()],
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
            machine: "desktop-host".to_string(),
            machines,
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
