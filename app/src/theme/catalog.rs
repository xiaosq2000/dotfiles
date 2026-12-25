//! The deployed catalog selects the targets. Never guess them from installed tools.
use super::state::themes_dir;
use anyhow::{Context, Result, ensure};
use serde::Deserialize;
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::{fs, io};

#[derive(Deserialize)]
pub struct ThemeCatalog {
    schema_version: u32,
    pub default_theme: String,
    pub schemes: Vec<Scheme>,
    pub targets: BTreeMap<String, Target>,
    pub themes: BTreeMap<String, Variant>,
}

#[derive(Deserialize)]
pub struct Scheme {
    pub slug: String,
    pub description: String,
}

#[derive(Deserialize)]
pub struct Target {
    pub pack_file: String,
    pub config_path: Option<String>,
    pub reload: Option<String>,
}

#[derive(Deserialize)]
pub struct Variant {
    pub scheme: String,
    pub description: String,
    pub appearance: String,
    pub pack_dir: String,
    nvim: Nvim,
}

#[derive(Deserialize)]
struct Nvim {
    plugin: String,
    scheme: String,
}

pub(super) fn valid_slug(s: &str) -> bool {
    !s.is_empty()
        && !s.starts_with('-')
        && s.bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}

impl ThemeCatalog {
    fn validate(&self) -> Result<()> {
        ensure!(
            self.schema_version == 1,
            "unsupported theme catalog version"
        );
        ensure!(
            valid_slug(&self.default_theme) && !self.themes.is_empty(),
            "invalid default or empty theme catalog"
        );
        let mut schemes = BTreeSet::new();
        for scheme in &self.schemes {
            ensure!(
                valid_slug(&scheme.slug)
                    && !scheme.description.contains(char::is_control)
                    && schemes.insert(&scheme.slug),
                "invalid or duplicate scheme"
            );
        }
        for (slug, v) in &self.themes {
            ensure!(
                valid_slug(slug) && v.pack_dir == format!("packs/{slug}"),
                "invalid theme slug or pack directory"
            );
            ensure!(
                schemes.contains(&v.scheme)
                    && !v.description.contains(char::is_control)
                    && matches!(v.appearance.as_str(), "light" | "dark")
                    && valid_slug(&v.nvim.plugin)
                    && valid_slug(&v.nvim.scheme),
                "invalid metadata for {slug}"
            );
        }
        for (name, target) in &self.targets {
            let file = &target.pack_file;
            ensure!(
                valid_slug(name)
                    && !file.contains(['\0', '\\'])
                    && !file.contains("..")
                    && file.split('/').all(|part| !matches!(part, "" | ".")),
                "invalid pack file for {name}"
            );
            let config = (name == "herdr").then_some(".config/herdr/config.toml");
            ensure!(
                target.config_path.as_deref() == config,
                "invalid config path for {name}"
            );
            if let Some(reload) = &target.reload {
                ensure!(
                    reload == name && matches!(name.as_str(), "kitty" | "tmux" | "herdr"),
                    "invalid reload for {name}"
                );
            }
            // Never hand a different asset to a config interpreter.
            let expected = match name.as_str() {
                "herdr" => "herdr-theme.toml",
                "tmux" => "tmux.conf",
                "kitty" => "kitty.conf",
                _ => continue,
            };
            ensure!(file == expected, "unexpected pack file for {name}");
        }
        Ok(())
    }
}

pub fn load_catalog(home: &Path) -> Result<Option<ThemeCatalog>> {
    let root = themes_dir(home);
    ensure!(!root.is_symlink(), "refusing symlinked themes directory");
    let path = root.join("catalog.json");
    match fs::symlink_metadata(&path) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        meta => ensure!(meta?.is_file(), "not a regular theme catalog"),
    }
    let catalog: ThemeCatalog = serde_json::from_slice(&fs::read(&path)?)
        .with_context(|| format!("invalid {}", path.display()))?;
    catalog.validate()?;
    Ok(Some(catalog))
}
