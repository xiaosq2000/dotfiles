//! Prepare and verify every edit before touching either live consumer. A sync
//! can finish a partial publication without replacing a valid user selection.
use super::catalog::ThemeCatalog;
use super::reload::{Reload, ReloadOutcome};
use super::state::{self, ThemePrefs, check_pack, current_link_path, themes_dir};
use crate::upgrade::state::{WriterGate, atomic};
use anyhow::{Context, Result, bail, ensure};
use serde_json::Value;
use std::collections::BTreeMap;
use std::fmt::Write;
use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};
use std::{fs, io};

#[derive(Default, Clone, Copy)]
pub struct Options {
    pub desktop_override: Option<bool>,
}

pub struct ThemePlan {
    slug: String,
    old: Option<PathBuf>,
    link_changed: bool,
    herdr: Option<HerdrEdit>,
    reloads: Vec<Reload>,
}

pub struct ApplyReport {
    pub slug: String,
    pub link_changed: bool,
    pub herdr_changed: bool,
    outcomes: Vec<(Reload, ReloadOutcome)>,
}

impl ApplyReport {
    pub fn changed(&self) -> bool {
        self.link_changed || self.herdr_changed
    }

    pub fn summary(&self) -> String {
        let mut msg = format!("theme: {}", self.slug);
        if self.link_changed {
            msg.push_str(" · current updated");
        }
        if self.herdr_changed {
            msg.push_str(" · Herdr updated");
        }
        for (task, outcome) in &self.outcomes {
            let _ = write!(msg, " · {} {}", task.label(), outcome.label());
        }
        msg
    }
}

fn read_current(home: &Path) -> Result<Option<PathBuf>> {
    match fs::read_link(current_link_path(home)) {
        Ok(path) => Ok(Some(path)),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e).context("refusing to replace a non-symlink or unreadable current"),
    }
}

fn atomic_switch_symlink(root: &Path, slug: &str, _gate: &WriterGate) -> Result<()> {
    check_pack(root, slug)?;
    let current = root.join("current");
    ensure!(
        current.is_symlink() || !current.try_exists()?,
        "current is not a symlink"
    );
    let stamp = SystemTime::now().duration_since(UNIX_EPOCH)?.as_nanos();
    let temp = root.join(format!(".current.{}.{stamp}", std::process::id()));
    symlink(format!("packs/{slug}"), &temp)?;
    if let Err(err) = fs::rename(&temp, current) {
        let _ = fs::remove_file(temp);
        return Err(err.into());
    }
    Ok(())
}

struct HerdrEdit {
    path: PathBuf,
    content: String,
    diff: String,
}

type Table = BTreeMap<String, Value>;

fn herdr_edit(path: PathBuf, block: &str) -> Result<Option<HerdrEdit>> {
    ensure!(
        !path.parent().is_some_and(Path::is_symlink),
        "unsafe Herdr config directory"
    );
    let raw = match path.symlink_metadata() {
        Err(e) if e.kind() == io::ErrorKind::NotFound => String::new(),
        meta => {
            ensure!(meta?.is_file(), "unsafe Herdr config file");
            fs::read_to_string(&path)?
        }
    };
    let mut expected: Table = basic_toml::from_str(&raw).context("invalid Herdr config")?;
    ensure!(
        expected.get("theme").is_none_or(Value::is_object),
        "unexpected Herdr theme value"
    );
    let mut pack: Table = basic_toml::from_str(block).context("invalid Herdr theme")?;
    let want = pack.remove("theme").context("missing Herdr theme table")?;
    ensure!(
        pack.is_empty()
            && want.as_object().is_some_and(|table| !table.is_empty())
            && want.get("custom").is_none_or(Value::is_object),
        "unexpected Herdr theme pack"
    );
    if expected.get("theme") == Some(&want) {
        return Ok(None);
    }
    expected.insert("theme".into(), want);

    // Parse complete TOML statements, not apparent headers inside strings or
    // arrays. Only theme statements enter the zero-context unified diff; never
    // print unrelated commands or credentials in the picker.
    let mut kept = String::new();
    let mut diff =
        String::from("--- a/.config/herdr/config.toml\n+++ b/.config/herdr/config.toml\n");
    let mut in_any_table = false;
    let mut in_theme = false;
    let mut start = 0;
    let mut end = 0;
    let mut old_line = 0;
    let mut new_line = 0;
    let mut removed = String::new();
    let mut count = 0;
    for line in raw.split_inclusive('\n') {
        end += line.len();
        let statement = &raw[start..end];
        // Attach spacing inside a theme to the following statement, so the
        // blank before [theme.custom] doesn't accumulate on every switch.
        if in_theme && statement.trim().is_empty() && end < raw.len() {
            continue;
        }
        let Ok(parsed) = basic_toml::from_str::<Table>(statement) else {
            continue;
        };
        start = end;
        if statement.trim_start().starts_with('[') {
            in_any_table = true;
            in_theme = parsed.contains_key("theme");
        }
        // Inline tables and dotted keys can also define the root theme. A
        // key named `theme` under another table belongs to that table instead.
        let root_theme = !in_any_table && parsed.contains_key("theme");
        let lines = statement.lines().count();
        if root_theme || (in_theme && !parsed.is_empty()) {
            for l in statement.lines() {
                let _ = writeln!(removed, "-{l}");
            }
            count += lines;
        } else {
            if count > 0 {
                let _ = writeln!(
                    diff,
                    "@@ -{},{} +{},0 @@",
                    old_line - count + 1,
                    count,
                    new_line
                );
                diff.push_str(&removed);
                removed.clear();
                count = 0;
            }
            kept.push_str(statement);
            new_line += lines;
        }
        old_line += lines;
    }
    ensure!(start == raw.len(), "unsupported Herdr statement");
    if !kept.is_empty() && !kept.ends_with('\n') {
        kept.push('\n');
    }
    kept.push_str(block);
    let after: Table = basic_toml::from_str(&kept).context("invalid merged Herdr config")?;
    ensure!(
        after == expected,
        "Herdr merge would change unrelated settings"
    );
    let first = if count == 0 {
        old_line
    } else {
        old_line - count + 1
    };
    let _ = writeln!(
        diff,
        "@@ -{first},{count} +{},{} @@",
        new_line + 1,
        block.lines().count()
    );
    diff.push_str(&removed);
    for l in block.lines() {
        let _ = writeln!(diff, "+{l}");
    }
    Ok(Some(HerdrEdit {
        path,
        content: kept,
        diff,
    }))
}

impl ThemePlan {
    pub fn apply(home: &Path, cat: &ThemeCatalog, slug: &str, opts: Options) -> Result<Self> {
        Self::prepare(home, cat, slug, opts, true)
    }

    pub fn ensure(
        home: &Path,
        cat: &ThemeCatalog,
        seed: Option<&str>,
        opts: Options,
    ) -> Result<Self> {
        let slug = state::selection(home, cat, seed).context("no usable theme default or seed")?;
        Self::prepare(home, cat, &slug, opts, false)
    }

    fn prepare(
        home: &Path,
        cat: &ThemeCatalog,
        slug: &str,
        opts: Options,
        explicit: bool,
    ) -> Result<Self> {
        let variant = cat
            .themes
            .get(slug)
            .context("unknown theme; run `dotfiles theme` to list variants")?;
        let pack = check_pack(&themes_dir(home), slug)?;
        let old = read_current(home)?;
        let link_changed = old.as_ref().and_then(|p| p.to_str()) != Some(&variant.pack_dir);
        let mut herdr = None;
        let mut reloads = Vec::new();
        for (name, target) in &cat.targets {
            let mut file = pack.clone();
            let mut parts = target.pack_file.split('/').peekable();
            while let Some(part) = parts.next() {
                file.push(part);
                let meta = file
                    .symlink_metadata()
                    .with_context(|| format!("missing theme asset: {}", file.display()))?;
                ensure!(
                    if parts.peek().is_some() {
                        meta.is_dir()
                    } else {
                        meta.is_file()
                    },
                    "unsafe theme asset: {}",
                    file.display()
                );
            }
            if name == "herdr"
                && let Some(config) = &target.config_path
            {
                herdr = herdr_edit(home.join(config), &fs::read_to_string(file)?)?;
            }
            match target.reload.as_deref() {
                Some("kitty") if explicit || link_changed => reloads.push(Reload::Kitty),
                Some("tmux") if explicit || link_changed => reloads.push(Reload::Tmux),
                Some("herdr") if explicit || herdr.is_some() => reloads.push(Reload::Herdr),
                Some("kitty" | "tmux" | "herdr") | None => (),
                Some(_) => bail!("unsupported reload for {name}"),
            }
        }
        if (explicit || link_changed || opts.desktop_override == Some(true))
            && opts
                .desktop_override
                .unwrap_or_else(|| ThemePrefs::load(home).is_ok_and(|prefs| prefs.desktop_sync))
        {
            reloads.push(Reload::Desktop(variant.appearance == "dark"));
        }
        Ok(Self {
            slug: slug.to_owned(),
            old,
            link_changed,
            herdr,
            reloads,
        })
    }

    pub fn changed(&self) -> bool {
        self.link_changed || self.herdr.is_some()
    }

    pub fn preview(&self) -> String {
        let mut msg = format!("theme: {} (dry-run)\n", self.slug);
        if self.link_changed {
            let old = self
                .old
                .as_deref()
                .and_then(Path::to_str)
                .unwrap_or("(missing)");
            let _ = writeln!(
                msg,
                "current: {} -> packs/{}",
                old.escape_debug(),
                self.slug
            );
        } else {
            msg.push_str("current: unchanged\n");
        }
        if let Some(edit) = &self.herdr {
            msg.push_str(&edit.diff);
        }
        for task in &self.reloads {
            let _ = writeln!(msg, "reload: {}", task.label());
        }
        msg
    }

    pub(super) fn commit(self, home: &Path, gate: &WriterGate) -> Result<ApplyReport> {
        if self.link_changed {
            atomic_switch_symlink(&themes_dir(home), &self.slug, gate)?;
        }
        if let Some(edit) = &self.herdr {
            atomic(&edit.path, edit.content.as_bytes())
                .context("updating Herdr; retry `dotfiles theme --ensure`")?;
        }
        let outcomes = self
            .reloads
            .into_iter()
            .map(|task| (task, task.notify(home)))
            .collect();
        Ok(ApplyReport {
            slug: self.slug,
            link_changed: self.link_changed,
            herdr_changed: self.herdr.is_some(),
            outcomes,
        })
    }
}

pub fn apply_locked(
    home: &Path,
    cat: &ThemeCatalog,
    slug: &str,
    opts: Options,
    gate: &WriterGate,
) -> Result<ApplyReport> {
    ThemePlan::apply(home, cat, slug, opts)?.commit(home, gate)
}

/// Unlike explicit activation, ensure emits notifications only for repairs.
pub fn ensure_locked(
    home: &Path,
    cat: &ThemeCatalog,
    seed: Option<&str>,
    gate: &WriterGate,
) -> Result<ApplyReport> {
    ThemePlan::ensure(home, cat, seed, Options::default())?.commit(home, gate)
}
