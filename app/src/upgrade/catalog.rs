use crate::doctor::home_dir;
use serde::Deserialize;
use std::collections::BTreeMap;
use std::env;
use std::fs;
use std::path::PathBuf;

#[derive(Debug, Clone, Deserialize, Default)]
pub struct CompiledUpgradeTarget {
    pub layer: String,
    pub id: String,
    #[serde(default)]
    pub kind: String,
    #[serde(default)]
    pub requested: String,
    #[serde(default)]
    pub description: String,
}

#[derive(Debug, Clone, Deserialize, Default)]
pub struct CompiledUpgradeGroup {
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub members: Vec<String>,
}

#[derive(Debug, Clone, Deserialize, Default)]
pub struct CompiledUpgradeCatalog {
    #[serde(default)]
    pub schema_version: u32,
    #[serde(default)]
    pub targets: Vec<CompiledUpgradeTarget>,
    #[serde(default)]
    pub groups: BTreeMap<String, CompiledUpgradeGroup>,
}

#[derive(Debug, Deserialize)]
struct ReconcileCatalogEnvelope {
    #[serde(default)]
    upgrade_catalog: Option<CompiledUpgradeCatalog>,
}

fn reconcile_json_path() -> PathBuf {
    if let Ok(xdg) = env::var("XDG_CONFIG_HOME")
        && !xdg.trim().is_empty()
    {
        return PathBuf::from(xdg).join("dotfiles/reconcile.json");
    }
    home_dir().join(".config/dotfiles/reconcile.json")
}

/// Read the compiled 4-layer `upgrade_catalog` from `~/.config/dotfiles/reconcile.json`.
pub fn load_compiled_upgrade_catalog() -> Option<CompiledUpgradeCatalog> {
    let path = reconcile_json_path();
    let raw = fs::read_to_string(path).ok()?;
    parse_compiled_upgrade_catalog(&raw)
}

fn parse_compiled_upgrade_catalog(raw: &str) -> Option<CompiledUpgradeCatalog> {
    let env: ReconcileCatalogEnvelope = serde_json::from_str(raw).ok()?;
    let cat = env.upgrade_catalog?;
    if cat.schema_version != 1 {
        return None;
    }
    Some(cat)
}

/// Build Zsh `_describe` completion candidates (`token:description`) from the compiled catalog.
pub fn completion_candidates_from_catalog(cat: &CompiledUpgradeCatalog) -> Vec<(String, String)> {
    let mut entries: BTreeMap<String, String> = BTreeMap::new();

    for (gname, gspec) in &cat.groups {
        if gspec.members.is_empty() {
            continue;
        }
        let desc = if gspec.description.is_empty() {
            format!("Upgrade group @{gname}")
        } else {
            format!("{} ({})", gspec.description, gspec.members.len())
        };
        entries.insert(format!("@{gname}"), desc);
    }

    // Count id occurrences across layers to emit explicit `layer:id` disambiguators on collision
    let mut id_counts: BTreeMap<&str, usize> = BTreeMap::new();
    for t in &cat.targets {
        *id_counts.entry(t.id.as_str()).or_insert(0) += 1;
    }

    for t in &cat.targets {
        let base_desc = if t.description.is_empty() {
            format!("[{}] {}", t.layer, t.kind)
        } else {
            format!("[{}] {}", t.layer, t.description)
        };
        if id_counts.get(t.id.as_str()).copied().unwrap_or(0) > 1 {
            entries.insert(format!("{}:{}", t.layer, t.id), base_desc);
        } else {
            entries.entry(t.id.clone()).or_insert(base_desc);
        }
    }

    entries.into_iter().collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compiled_catalog_completion_emits_disambiguators_and_handles_empty() {
        let raw = r#"{
            "upgrade_catalog": {
                "schema_version": 1,
                "mise_release_age": "1d",
                "targets": [
                    {"layer": "mise", "id": "gh", "backend_id": "aqua:cli/cli", "kind": "cli", "description": "GitHub CLI"},
                    {"layer": "mise", "id": "dup", "backend_id": "dup", "kind": "cli", "description": "mise dup"},
                    {"layer": "pixi", "id": "dup", "backend_id": "dup", "kind": "env", "description": "pixi dup"}
                ],
                "groups": {
                    "agents": {"description": "Agents", "members": ["mise:gh"]},
                    "empty": {"description": "Empty", "members": []}
                }
            }
        }"#;
        let cat = parse_compiled_upgrade_catalog(raw).expect("parsed catalog");
        let cands = completion_candidates_from_catalog(&cat);
        let keys: Vec<&str> = cands.iter().map(|(k, _)| k.as_str()).collect();
        assert!(keys.contains(&"@agents"));
        assert!(!keys.contains(&"@empty"));
        assert!(keys.contains(&"gh"));
        assert!(keys.contains(&"mise:dup"));
        assert!(keys.contains(&"pixi:dup"));
        assert!(!keys.contains(&"dup"));
    }
}
