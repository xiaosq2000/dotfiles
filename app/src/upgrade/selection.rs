//! Resolve names against catalog ownership before any probe runs.

use super::{Catalog, Layer};
use anyhow::{Result, bail, ensure};
use serde::Serialize;
use std::collections::BTreeSet;

impl Layer {
    pub const ALL: [Self; 5] = [
        Self::Mise,
        Self::Pixi,
        Self::Fetch,
        Self::Sheldon,
        Self::Nvim,
    ];

    fn parse(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|l| l.name() == name)
    }
}

/// Materialize allowed keys, not a wildcard to be expanded by each adapter.
#[derive(Debug, Default, Serialize)]
pub struct Selection {
    pub layers: Vec<Layer>,
    pub targets: Vec<String>,
    pub excludes: Vec<String>,
    pub notices: Vec<String>,
    #[serde(skip)]
    pub keys: BTreeSet<String>,
}

fn parts(values: &[String]) -> impl Iterator<Item = &str> {
    values
        .iter()
        .flat_map(|v| v.split(','))
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

fn hint<'a>(token: &str, names: impl Iterator<Item = &'a str>, prefix: &str) -> String {
    let mut suggestions: Vec<_> = names
        .collect::<BTreeSet<_>>()
        .into_iter()
        .map(|name| (strsim::normalized_levenshtein(token, name), name))
        .filter(|(score, _)| *score >= 0.5)
        .collect();
    suggestions.sort_by(|a, b| b.0.total_cmp(&a.0));
    if suggestions.is_empty() {
        return String::new();
    }
    let names = suggestions
        .iter()
        .take(3)
        .map(|(_, n)| format!("{prefix}{n}"))
        .collect::<Vec<_>>();
    format!(" (did you mean {}?)", names.join(", "))
}

impl Catalog {
    pub fn select(
        &self,
        targets: &[String],
        excludes: &[String],
        only: &[String],
    ) -> Result<Selection> {
        let mut layers = Vec::new();
        if only.is_empty() {
            layers.extend(Layer::ALL);
        }
        for part in parts(only) {
            let Some(layer) = Layer::parse(part) else {
                bail!(
                    "unknown layer '{part}'; expected one of {}",
                    Layer::ALL.map(Layer::name).join(", ")
                );
            };
            if !layers.contains(&layer) {
                layers.push(layer);
            }
        }
        let mut notices = Vec::new();
        let mut keys = BTreeSet::new();
        if targets.is_empty() {
            keys.extend(
                self.targets
                    .iter()
                    .filter(|t| layers.contains(&t.layer))
                    .map(|t| t.key()),
            );
        } else {
            for token in targets {
                keys.extend(self.resolve(token.trim(), &layers, &mut notices)?);
            }
        }
        for token in parts(excludes) {
            // Exclusions are global: subtracting an inactive group is always safe.
            if let Some(group) = token
                .strip_prefix('@')
                .and_then(|name| self.groups.get(name))
            {
                keys.retain(|k| !group.members.contains(k));
                continue;
            }
            let removed = self
                .resolve(token, &Layer::ALL, &mut Vec::new())
                .map_err(|e| anyhow::anyhow!("invalid --exclude '{token}': {e}"))?;
            keys.retain(|k| !removed.contains(k));
        }
        layers.retain(|layer| {
            self.targets
                .iter()
                .any(|t| t.layer == *layer && keys.contains(&t.key()))
        });
        ensure!(
            !keys.is_empty()
                || (self.targets.is_empty() && targets.is_empty() && excludes.is_empty()),
            "all targets were excluded; nothing left to check"
        );
        Ok(Selection {
            layers,
            targets: targets.to_vec(),
            excludes: excludes.to_vec(),
            notices,
            keys,
        })
    }

    fn resolve(
        &self,
        token: &str,
        layers: &[Layer],
        notices: &mut Vec<String>,
    ) -> Result<BTreeSet<String>> {
        if token.is_empty() {
            return Ok(BTreeSet::new());
        }
        let scope = || {
            layers
                .iter()
                .map(|l| l.name())
                .collect::<Vec<_>>()
                .join(",")
        };
        if let Some(name) = token.strip_prefix('@') {
            let Some(group) = self.groups.get(name) else {
                let hint = hint(name, self.groups.keys().map(String::as_str), "@");
                bail!("unknown group '{token}'{hint}; run `dotfiles upgrade --list-targets`");
            };
            ensure!(
                !group.members.is_empty(),
                "group '{token}' has no active targets on this machine"
            );
            let selected: BTreeSet<_> = self
                .targets
                .iter()
                .filter(|t| layers.contains(&t.layer))
                .map(|t| t.key())
                .filter(|key| group.members.contains(key))
                .collect();
            ensure!(
                !selected.is_empty(),
                "group '{token}' has no members inside --only {}",
                scope()
            );
            return Ok(selected);
        }

        // Only a known layer is a qualifier: e.g. aqua:cli/cli is a backend ID.
        let (qualifier, value) = match token.split_once(':') {
            Some((prefix, rest)) if let Some(layer) = Layer::parse(prefix) => {
                ensure!(
                    layers.contains(&layer),
                    "target '{token}' is outside --only {}",
                    scope()
                );
                (Some(layer), rest)
            }
            _ => (None, token),
        };
        let eligible = || {
            self.targets
                .iter()
                .filter(|t| layers.contains(&t.layer) && qualifier.is_none_or(|l| t.layer == l))
        };
        let mut exact = BTreeSet::new();
        let mut aliases = BTreeSet::new();
        for target in eligible() {
            if target.id == value {
                exact.insert(target.key());
            } else if target.backend_id == value
                || target.aliases.iter().any(|alias| alias == value)
            {
                aliases.insert(target.key());
            }
        }
        let matches = if exact.is_empty() { &aliases } else { &exact };
        if matches.len() > 1 {
            let options = matches.iter().cloned().collect::<Vec<_>>().join(", ");
            let kind = if exact.is_empty() && qualifier.is_none() {
                "alias"
            } else {
                "target"
            };
            bail!("ambiguous {kind} '{token}'; specify one of: {options}");
        }
        if let Some(key) = exact.first() {
            if Layer::parse(token).is_some() && !key.starts_with(&format!("{token}:")) {
                notices.push(format!(
                    "note: '{token}' matched {key} (use @{token} for the whole {token} layer)"
                ));
            }
            return Ok(exact);
        }
        if !aliases.is_empty() {
            return Ok(aliases);
        }
        if let Some(layer) = qualifier {
            let hint = hint(
                value,
                eligible().map(|t| t.id.as_str()),
                &format!("{layer}:"),
            );
            bail!("unknown target '{token}'{hint}");
        }
        if let Some(layer) = Layer::parse(token)
            && layers.contains(&layer)
            && let Some(group) = self.groups.get(token)
        {
            let selected: BTreeSet<_> = eligible()
                .map(|t| t.key())
                .filter(|k| group.members.contains(k))
                .collect();
            if !selected.is_empty() {
                notices.push(format!("note: '{token}' matched layer @{token}"));
                return Ok(selected);
            }
        }
        let groups = self
            .groups
            .keys()
            .map(|name| format!("@{name}"))
            .collect::<Vec<_>>();
        let names = eligible()
            .flat_map(|t| std::iter::once(&t.id).chain(&t.aliases))
            .chain(&groups);
        let hint = hint(token, names.map(String::as_str), "");
        bail!("unknown target '{token}'{hint}; run `dotfiles upgrade --list-targets`")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn catalog() -> Catalog {
        Catalog::parse(r#"{"upgrade_catalog":{"schema_version":1,
            "targets":[
                {"layer":"mise","id":"gh","backend_id":"aqua:cli/cli","policy":"latest","aliases":["github","shared"]},
                {"layer":"pixi","id":"mise","backend_id":"mise","policy":"latest"},
                {"layer":"pixi","id":"dup","backend_id":"dup","policy":"latest","aliases":["gh"]},
                {"layer":"fetch","id":"dup","backend_id":"dup","policy":"rolling","aliases":["shared"]},
                {"layer":"sheldon","id":"fzf","backend_id":"fzf","policy":"latest"},
                {"layer":"nvim","id":"flash.nvim","backend_id":"folke/flash.nvim","policy":"latest"}
            ],"groups":{
                "mise":{"members":["mise:gh"]},
                "agents":{"members":["mise:gh","pixi:mise","sheldon:missing"]},
                "empty":{"members":[]},
                "sheldon":{"members":["sheldon:fzf"]},
                "nvim":{"members":["nvim:flash.nvim"]},
                "editor":{"members":["mise:gh","nvim:flash.nvim"]}
            }}}"#).unwrap()
    }

    #[test]
    fn exact_ids_precede_layer_names_and_aliases() {
        let cat = catalog();
        for target in [
            "gh",
            "github",
            "mise:github",
            "mise:aqua:cli/cli",
            "aqua:cli/cli",
            "@mise",
        ] {
            let plan = cat.select(&[target.into()], &[], &[]).unwrap();
            assert_eq!(plan.keys, BTreeSet::from(["mise:gh".into()]));
        }
        let plan = cat.select(&["mise".into()], &[], &[]).unwrap();
        assert_eq!(plan.keys, BTreeSet::from(["pixi:mise".into()]));
        assert!(plan.notices[0].contains("@mise"));
        let plan = cat.select(&["sheldon".into()], &[], &[]).unwrap();
        assert_eq!(plan.notices, ["note: 'sheldon' matched layer @sheldon"]);
    }

    #[test]
    fn nvim_group_obeys_layer_and_exclusions() {
        let cat = catalog();
        for token in ["@editor", "@nvim", "nvim:flash.nvim"] {
            let plan = cat.select(&[token.into()], &[], &["nvim".into()]).unwrap();
            assert_eq!(plan.layers, [Layer::Nvim]);
            assert_eq!(plan.keys, BTreeSet::from(["nvim:flash.nvim".into()]));
        }
        let plan = cat
            .select(&["@editor".into()], &["@nvim".into()], &[])
            .unwrap();
        assert_eq!(plan.layers, [Layer::Mise]);
    }

    #[test]
    fn inclusion_and_exclusion_never_widen_the_scope() {
        let cat = catalog();
        let only = ["fetch,pixi".into(), "mise,pixi".into()];
        let plan = cat
            .select(
                &["@agents".into(), "fetch:dup".into()],
                &["@empty,github".into()],
                &only,
            )
            .unwrap();
        assert_eq!(plan.layers, [Layer::Fetch, Layer::Pixi]);
        assert_eq!(
            plan.keys,
            BTreeSet::from(["pixi:mise".into(), "fetch:dup".into()])
        );
        assert_eq!(
            serde_json::to_value(plan).unwrap(),
            serde_json::json!({
                "layers":["fetch","pixi"], "targets":["@agents","fetch:dup"],
                "excludes":["@empty,github"], "notices":[]
            })
        );
        assert!(
            cat.select(&[], &["@sheldon".into()], &["sheldon".into()])
                .is_err()
        );
        assert!(
            cat.select(&["mise:gh".into()], &[], &["fetch".into()])
                .is_err()
        );
        assert!(cat.select(&[], &["unknown".into()], &[]).is_err());
        assert!(cat.select(&[], &[], &["unknown".into()]).is_err());
    }

    #[test]
    fn reject_ambiguous_and_unknown_tokens_without_guessing() {
        let cat = catalog();
        for (token, expected) in [
            ("dup", "fetch:dup, pixi:dup"),
            ("shared", "ambiguous alias"),
            ("@empty", "no active"),
            ("githb", "github"),
            ("@agent", "@agents"),
            ("--yes", "unknown target"),
        ] {
            let err = cat.select(&[token.into()], &[], &[]).unwrap_err();
            assert!(err.to_string().contains(expected), "{err}");
        }
        assert_eq!(
            cat.select(&["dup".into()], &[], &["pixi".into()])
                .unwrap()
                .keys,
            BTreeSet::from(["pixi:dup".into()])
        );
        let empty =
            Catalog::parse(r#"{"upgrade_catalog":{"schema_version":1,"targets":[],"groups":{}}}"#)
                .unwrap();
        assert!(empty.select(&[], &[], &[]).unwrap().keys.is_empty());
        assert!(empty.select(&["dup".into()], &[], &[]).is_err());
    }
}
