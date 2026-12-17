//! Resolve only catalog-owned plugins. Never ask Sheldon to update an entire layer.
use super::{Catalog, Change, Item, Layer, Outcome, Probe, Target, runner};
use crate::infra::{home_dir, xdg_data_home};
use anyhow::{Context, Result, ensure};
use serde::Deserialize;
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

pub type Dirs = BTreeMap<String, PathBuf>;

#[derive(Deserialize, Default)]
struct Lock {
    #[serde(default)]
    plugins: Vec<Plugin>,
}
#[derive(Deserialize)]
struct Plugin {
    name: String,
    dir: Option<PathBuf>,
}

fn discover(root: &Path, name: &str) -> Option<PathBuf> {
    for entry in fs::read_dir(root).ok()?.flatten() {
        if !entry.file_type().is_ok_and(|ty| ty.is_dir()) || entry.file_name() == ".git" {
            continue;
        }
        let path = entry.path();
        if entry.file_name() == name && path.join(".git").exists() {
            return Some(path);
        }
        if let Some(found) = discover(&path, name) {
            return Some(found);
        }
    }
    None
}

pub fn dirs(catalog: &Catalog) -> Dirs {
    let home = xdg_data_home(&home_dir()).join("sheldon");
    let lock: Lock = fs::read_to_string(home.join("plugins.lock"))
        .ok()
        .and_then(|raw| basic_toml::from_str(&raw).ok())
        .unwrap_or_default();
    catalog
        .targets
        .iter()
        .filter(|t| t.layer == Layer::Sheldon)
        .filter_map(|t| {
            let path = lock
                .plugins
                .iter()
                .find(|p| p.name == t.id)
                .and_then(|p| p.dir.clone())
                .filter(|p| p.is_dir())
                .or_else(|| discover(&home.join("repos"), &t.id))?;
            Some((t.id.clone(), path))
        })
        .collect()
}

fn git(path: &Path, args: &[&str], timeout: u64) -> Result<String> {
    let mut cmd = runner::command("git", false);
    // An exported worktree must not redirect a catalog-owned checkout.
    cmd.env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_INDEX_FILE")
        .arg("-C")
        .arg(path)
        .args(args);
    if matches!(
        args.first(),
        Some(&("rev-parse" | "symbolic-ref" | "tag" | "ls-remote" | "log"))
    ) {
        // Do not materialize missing objects in a partial clone during review.
        cmd.env("GIT_NO_LAZY_FETCH", "1")
            .env("GIT_OPTIONAL_LOCKS", "0");
    }
    runner::run(&mut cmd, timeout, false).checked()
}

pub(super) fn recent_log(path: &Path) -> Result<String> {
    git(path, &["log", "--oneline", "-n", "12", "HEAD"], 5)
}

fn valid_sha(sha: &str) -> bool {
    matches!(sha.len(), 40 | 64) && sha.bytes().all(|c| c.is_ascii_hexdigit())
}

fn remote(path: &Path, reference: &str) -> Result<String> {
    let text = git(path, &["ls-remote", "origin", reference], 20)?;
    let sha = text
        .split_whitespace()
        .next()
        .context("empty git ls-remote result")?;
    ensure!(valid_sha(sha), "invalid Git object ID");
    Ok(sha.to_owned())
}

fn probe_one(t: &Target, dirs: &Dirs) -> Result<Option<Item>> {
    let path = dirs
        .get(&t.id)
        .context("plugin checkout not found (run `sheldon lock`)")?;
    let head = git(path, &["rev-parse", "HEAD"], 10)?;
    ensure!(valid_sha(&head), "invalid plugin HEAD");
    let branch = git(path, &["symbolic-ref", "--short", "-q", "HEAD"], 10).ok();
    let mut reference = branch.map_or_else(|| "HEAD".into(), |s| format!("refs/heads/{s}"));
    let new = match remote(path, &reference) {
        Err(_) if reference != "HEAD" => {
            reference = "HEAD".into();
            remote(path, &reference)?
        }
        other => other?,
    };
    if head == new {
        return Ok(None);
    }
    let mut item = Item::new(t, &head[..7], Some(&new[..7]), "available");
    item.bump = Some("git".into());
    if let Ok(url) = git(path, &["remote", "get-url", "origin"], 10)
        && let Some(repo) = [
            "https://github.com/",
            "http://github.com/",
            "git@github.com:",
            "ssh://git@github.com/",
        ]
        .iter()
        .find_map(|p| url.strip_prefix(p))
    {
        let repo = repo.trim_end_matches('/').trim_end_matches(".git");
        item.release_url = Some(format!(
            "https://github.com/{repo}/compare/{}...{}",
            &head[..7],
            &new[..7]
        ));
    }
    item.planned_ref = Some(reference);
    item.planned_commit = Some(new);
    Ok(Some(item))
}

pub fn probe(targets: &[&Target], dirs: &Dirs) -> Result<Probe> {
    ensure!(
        runner::find("git").is_some(),
        "git executable not found on PATH"
    );
    let mut probe = Probe::new(targets.len());
    for (t, result) in targets
        .iter()
        .zip(runner::parallel(targets, 6, |t| probe_one(t, dirs)))
    {
        match result {
            Ok(Some(item)) => probe.items.push(item),
            Ok(None) => {}
            Err(err) => probe.failure(t, "-", &err.to_string()),
        }
    }
    Ok(probe)
}

pub fn validate(item: &Item) -> bool {
    item.planned_commit
        .as_deref()
        .is_some_and(|s| valid_sha(s) && Some(&s[..7]) == item.new.as_deref())
        && item
            .planned_ref
            .as_deref()
            .is_some_and(|r| r == "HEAD" || r.starts_with("refs/heads/"))
}

fn update(item: &Item, dirs: &Dirs) -> Result<Option<Change>> {
    let path = dirs
        .get(&item.id)
        .context("plugin checkout missing; refusing unscoped update")?;
    ensure!(validate(item), "missing approved Git commit");
    let reference = item.planned_ref.as_deref().unwrap();
    let sha = item.planned_commit.as_deref().unwrap();
    let old = git(path, &["rev-parse", "HEAD"], 10)?;
    ensure!(valid_sha(&old), "invalid plugin HEAD");
    let attached = git(path, &["symbolic-ref", "--short", "-q", "HEAD"], 10).is_ok();
    git(path, &["fetch", "--quiet", "origin", reference], 60)?;
    let fetched = git(path, &["rev-parse", "FETCH_HEAD"], 10)?;
    ensure!(
        fetched == sha,
        "stale plan: upstream changed (approved {}); re-run upgrade",
        &sha[..7]
    );
    git(path, &["merge-base", "--is-ancestor", "HEAD", sha], 10)
        .context("refusing non-fast-forward update")?;
    if old == sha {
        return Ok(None);
    }
    let action = if attached {
        ["merge", "--ff-only", sha]
    } else {
        ["checkout", "--detach", sha]
    };
    git(path, &action, 30)?;
    ensure!(
        git(path, &["rev-parse", "HEAD"], 10)? == sha,
        "unexpected plugin HEAD"
    );
    Ok(Some(Change {
        name: item.id.clone(),
        old: Some(old[..7].into()),
        new: Some(sha[..7].into()),
        kind: "updated",
        note: None,
    }))
}

pub fn apply(ops: &[&Item], dirs: &Dirs, verbose: bool) -> Outcome {
    let mut result = Outcome::new(Layer::Sheldon);
    for op in ops {
        match update(op, dirs) {
            Ok(Some(change)) => result.changes.push(change),
            Ok(None) => {}
            Err(err) => result.fail(
                std::iter::once(op.key.clone()),
                &format!("{}: {err}", op.id),
            ),
        }
    }
    if !result.changes.is_empty() {
        result.mutated = true;
        if let Err(err) = runner::run(
            runner::command("sheldon", true).args(["--non-interactive", "lock"]),
            120,
            verbose,
        )
        .checked()
        {
            result.fail(std::iter::empty(), &err.to_string());
        }
    }
    result
}
