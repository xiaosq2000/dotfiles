use super::catalog::{ThemeCatalog, load_catalog, valid_slug};
use crate::infra::{xdg_config_home, xdg_state_home};
use crate::upgrade::state::{WriterGate, atomic};
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::{fs, io};

pub fn themes_dir(home: &Path) -> PathBuf {
    xdg_config_home(home).join("dotfiles/themes")
}

pub fn current_link_path(home: &Path) -> PathBuf {
    themes_dir(home).join("current")
}

pub(super) fn check_pack(root: &Path, slug: &str) -> Result<PathBuf> {
    ensure!(valid_slug(slug), "invalid theme slug");
    let packs = root.join("packs");
    let pack = packs.join(slug);
    for path in [root, &packs, &pack] {
        ensure!(
            fs::symlink_metadata(path).is_ok_and(|m| m.is_dir()),
            "missing or unsafe theme directory: {}",
            path.display()
        );
    }
    Ok(pack)
}

pub fn read_active_slug(home: &Path, catalog: &ThemeCatalog) -> Option<String> {
    let link = fs::read_link(current_link_path(home)).ok()?;
    let slug = link.to_str()?.strip_prefix("packs/")?;
    catalog.themes.get(slug)?;
    check_pack(&themes_dir(home), slug).ok()?;
    Some(slug.to_owned())
}

/// Resolve all consumers against the same catalog snapshot. Only a member of
/// the catalog can be used for publication, even when the seed is stale.
pub fn selection(home: &Path, catalog: &ThemeCatalog, seed: Option<&str>) -> Option<String> {
    let known = |slug: &str| catalog.themes.contains_key(slug);
    read_active_slug(home, catalog)
        .or_else(|| known(&catalog.default_theme).then(|| catalog.default_theme.clone()))
        .or_else(|| seed.filter(|s| known(s)).map(str::to_owned))
        .or_else(|| local_seed(home, catalog))
}

pub fn resolve_active_theme(home: &Path, fallback_seed: Option<&str>) -> Option<String> {
    load_catalog(home)
        .ok()
        .flatten()
        .and_then(|cat| selection(home, &cat, fallback_seed))
        .or_else(|| fallback_seed.filter(|s| !s.is_empty()).map(str::to_owned))
}

// Only needed if a rendered default is no longer in the catalog. Never run
// chezmoi (or rewrite its seed) on the theme path.
fn local_seed(home: &Path, catalog: &ThemeCatalog) -> Option<String> {
    let config = xdg_config_home(home);
    let context = fs::read(config.join("dotfiles/context.json"))
        .ok()
        .and_then(|bytes| serde_json::from_slice::<serde_json::Value>(&bytes).ok());
    if let Some(seed) = context
        .as_ref()
        .and_then(|v| v["theme"].as_str())
        .filter(|s| catalog.themes.contains_key(*s))
    {
        return Some(seed.to_owned());
    }
    let text = fs::read_to_string(config.join("chezmoi/chezmoi.toml")).ok()?;
    let value: serde_json::Value = basic_toml::from_str(&text).ok()?;
    value["data"]["theme"]
        .as_str()
        .filter(|s| catalog.themes.contains_key(*s))
        .map(str::to_owned)
}

#[derive(Deserialize, Serialize)]
pub(super) struct ThemePrefs {
    schema_version: u32,
    pub desktop_sync: bool,
}

impl ThemePrefs {
    fn path(home: &Path) -> PathBuf {
        xdg_state_home(home).join("dotfiles/theme-prefs.json")
    }

    pub fn load(home: &Path) -> Result<Self> {
        let path = Self::path(home);
        ensure!(
            !path.parent().is_some_and(Path::is_symlink),
            "unsafe theme preferences directory"
        );
        match fs::symlink_metadata(&path) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                return Ok(Self {
                    schema_version: 1,
                    desktop_sync: false,
                });
            }
            meta => ensure!(meta?.is_file(), "unsafe theme preferences"),
        }
        let prefs: Self =
            serde_json::from_slice(&fs::read(path)?).context("invalid theme preferences")?;
        ensure!(
            prefs.schema_version == 1,
            "unsupported theme preferences version"
        );
        Ok(prefs)
    }

    pub fn save(home: &Path, desktop_sync: bool, _gate: &WriterGate) -> Result<()> {
        let prefs = Self {
            schema_version: 1,
            desktop_sync,
        };
        atomic(&Self::path(home), &serde_json::to_vec(&prefs)?)
    }
}
