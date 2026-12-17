//! Only the applied reconcile.json can grant ownership of an upgrade target.

use crate::infra::{home_dir, xdg_config_home};
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::fs;
use std::path::PathBuf;

#[derive(Debug, Clone, Copy, Deserialize, Serialize, PartialEq, Eq, PartialOrd, Ord)]
#[serde(rename_all = "lowercase")]
pub enum Layer {
    Mise,
    Pixi,
    Fetch,
    Sheldon,
    Nvim,
}

impl Layer {
    pub fn name(self) -> &'static str {
        match self {
            Self::Mise => "mise",
            Self::Pixi => "pixi",
            Self::Fetch => "fetch",
            Self::Sheldon => "sheldon",
            Self::Nvim => "nvim",
        }
    }
}

impl fmt::Display for Layer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.name())
    }
}

#[derive(Debug, Clone, Copy, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum Policy {
    Latest,
    Track,
    Exact,
    Rolling,
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
pub struct Target {
    pub layer: Layer,
    pub id: String,
    pub backend_id: String,
    pub policy: Policy,
    #[serde(default)]
    pub kind: String,
    #[serde(default = "latest")]
    pub requested: String,
    #[serde(default)]
    pub version_kind: String,
    #[serde(default)]
    pub aliases: Vec<String>,
    #[serde(default = "default_channels")]
    pub channels: Vec<String>,
    #[serde(default)]
    pub git: bool,
    #[serde(default)]
    pub description: String,
}

impl Target {
    pub fn key(&self) -> String {
        format!("{}:{}", self.layer, self.id)
    }
}

fn latest() -> String {
    "latest".into()
}

fn default_channels() -> Vec<String> {
    vec!["conda-forge".into()]
}

fn default_release_age() -> String {
    "1d".into()
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
pub struct Group {
    #[serde(default)]
    pub description: String,
    pub members: BTreeSet<String>,
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
pub struct Catalog {
    schema_version: u32,
    #[serde(default = "default_release_age")]
    pub mise_release_age: String,
    pub targets: Vec<Target>,
    pub groups: BTreeMap<String, Group>,
}

impl Catalog {
    pub fn path() -> PathBuf {
        xdg_config_home(&home_dir()).join("dotfiles/reconcile.json")
    }

    pub fn load() -> Result<Self> {
        let path = Self::path();
        let raw =
            fs::read_to_string(&path).with_context(|| format!("cannot read {}", path.display()))?;
        Self::parse(&raw)
    }

    pub fn parse(raw: &str) -> Result<Self> {
        #[derive(Deserialize)]
        struct Envelope {
            upgrade_catalog: Catalog,
        }

        let mut catalog = serde_json::from_str::<Envelope>(raw)
            .context("missing or invalid upgrade catalog")?
            .upgrade_catalog;
        ensure!(catalog.schema_version == 1, "unsupported upgrade catalog");
        let mut active = BTreeSet::new();
        for target in &catalog.targets {
            for field in [&target.id, &target.backend_id] {
                ensure!(
                    !field.trim().is_empty()
                        && !field.starts_with('-')
                        && !field.contains('*')
                        && !field.chars().any(char::is_control),
                    "invalid upgrade target identifier"
                );
            }
            if target.layer == Layer::Nvim {
                // Plugin IDs become a single checkout path component.
                ensure!(
                    target.id.as_bytes()[0].is_ascii_alphanumeric()
                        && target
                            .id
                            .bytes()
                            .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
                        && matches!(target.version_kind.as_str(), "" | "branch" | "semver"),
                    "invalid nvim target {}",
                    target.id
                );
            }
            ensure!(
                active.insert(target.key()),
                "duplicate upgrade target {}",
                target.key()
            );
        }
        for (name, group) in &mut catalog.groups {
            ensure!(
                group.members.iter().all(|key| key.contains(':')),
                "invalid member of @{name}"
            );
            group.members.retain(|key| active.contains(key));
        }
        Ok(catalog)
    }

    /// Build Zsh `_describe` completion candidates (`token:description`) from the compiled catalog.
    pub fn completions(&self) -> Vec<(String, String)> {
        let mut entries: BTreeMap<String, String> = BTreeMap::new();

        for (gname, gspec) in &self.groups {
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
        for t in &self.targets {
            *id_counts.entry(t.id.as_str()).or_insert(0) += 1;
        }

        for t in &self.targets {
            let base_desc = if t.description.is_empty() {
                format!("[{}] {}", t.layer, t.kind)
            } else {
                format!("[{}] {}", t.layer, t.description)
            };
            if id_counts.get(t.id.as_str()).copied().unwrap_or(0) > 1 {
                entries.insert(t.key(), base_desc);
            } else {
                entries.entry(t.id.clone()).or_insert(base_desc);
            }
        }

        entries.into_iter().collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_is_valid_but_missing_or_unsafe_catalogs_are_not() {
        use serde_json::json;
        let valid = json!({"schema_version": 1, "targets": [], "groups": {}});
        let parse = |catalog| Catalog::parse(&json!({"upgrade_catalog": catalog}).to_string());
        assert!(parse(valid.clone()).unwrap().completions().is_empty());
        assert!(Catalog::parse("{}").is_err());
        for missing in ["schema_version", "targets", "groups"] {
            let mut catalog = valid.clone();
            catalog.as_object_mut().unwrap().remove(missing);
            assert!(parse(catalog).is_err());
        }
        let target = json!({"layer": "mise", "id": "x", "backend_id": "pkg", "policy": "latest"});
        for (field, value) in [
            ("layer", "other"),
            ("backend_id", "--all"),
            ("backend_id", "*"),
            ("id", "embedded\nnewline"),
            ("id", ""),
            ("policy", "unknown"),
            ("aliases", "not-an-array"),
            ("channels", "not-an-array"),
        ] {
            let mut invalid = target.clone();
            invalid[field] = json!(value);
            let mut catalog = valid.clone();
            catalog["targets"] = json!([invalid]);
            assert!(parse(catalog).is_err(), "{field}");
        }
        let mut duplicate = valid;
        duplicate["targets"] = json!([target, target]);
        assert!(parse(duplicate).is_err());
    }

    #[test]
    fn nvim_targets_are_single_checkout_names() {
        let parse = |id: &str| {
            Catalog::parse(
                &serde_json::json!({"upgrade_catalog":{
                    "schema_version":1, "groups":{}, "targets":[
                        {"layer":"nvim","id":id,"backend_id":"org/plugin","policy":"track",
                         "requested":"1.*","version_kind":"semver"}
                    ]
                }})
                .to_string(),
            )
        };
        let cat = parse("blink.cmp").unwrap();
        assert_eq!(cat.targets[0].key(), "nvim:blink.cmp");
        assert_eq!(cat.targets[0].version_kind, "semver");
        assert_eq!(cat.completions()[0].0, "blink.cmp");
        for id in ["..", "../outside", "/absolute", "nested/plugin"] {
            assert!(parse(id).is_err());
        }
    }

    #[test]
    fn compiled_catalog_completion_emits_disambiguators_and_handles_empty() {
        let raw = r#"{
            "upgrade_catalog": {
                "schema_version": 1,
                "mise_release_age": "1d",
                "targets": [
                    {"layer": "mise", "id": "gh", "backend_id": "aqua:cli/cli", "policy": "latest", "kind": "cli", "description": "GitHub CLI"},
                    {"layer": "mise", "id": "dup", "backend_id": "dup", "policy": "latest", "kind": "cli", "description": "mise dup"},
                    {"layer": "pixi", "id": "dup", "backend_id": "dup", "policy": "latest", "kind": "env", "description": "pixi dup"}
                ],
                "groups": {
                    "agents": {"description": "Agents", "members": ["mise:gh"]},
                    "empty": {"description": "Empty", "members": []}
                }
            }
        }"#;
        let cat = Catalog::parse(raw).expect("parsed catalog");
        let cands = cat.completions();
        let keys: Vec<&str> = cands.iter().map(|(k, _)| k.as_str()).collect();
        assert!(keys.contains(&"@agents"));
        assert!(!keys.contains(&"@empty"));
        assert!(keys.contains(&"gh"));
        assert!(keys.contains(&"mise:dup"));
        assert!(keys.contains(&"pixi:dup"));
        assert!(!keys.contains(&"dup"));
    }
}
