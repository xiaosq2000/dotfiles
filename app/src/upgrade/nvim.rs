//! Upgrade only approved vim.pack checkouts, then rebuild their lock and hooks once.
use super::sheldon::{git, valid_sha};
use super::{Catalog, Change, Item, Layer, Outcome, Probe, Target, github, runner};
use crate::infra::{home_dir, xdg_data_home};
use anyhow::{Context, Result, ensure};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

pub type Dirs = BTreeMap<String, PathBuf>;

fn checkout(path: &Path) -> bool {
    !path.is_symlink() && path.join(".git").exists()
}

pub fn dirs(catalog: &Catalog) -> Dirs {
    let root = xdg_data_home(&home_dir()).join("nvim/site/pack/core/opt");
    catalog
        .targets
        .iter()
        .filter(|t| t.layer == Layer::Nvim)
        .filter_map(|t| {
            let path = root.join(&t.id);
            checkout(&path).then(|| (t.id.clone(), path))
        })
        .collect()
}

type Version = [u64; 3];

fn number(s: &str) -> Option<u64> {
    if (s.len() > 1 && s.starts_with('0')) || !s.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    s.parse().ok()
}

fn version(tag: &str) -> Option<Version> {
    let mut parts = tag.strip_prefix('v').unwrap_or(tag).split('.');
    let numbers = [
        number(parts.next()?)?,
        number(parts.next()?)?,
        number(parts.next()?)?,
    ];
    parts.next().is_none().then_some(numbers)
}

fn matches_range(v: Version, range: &str) -> bool {
    let range = range.strip_prefix('v').unwrap_or(range);
    if range == "*" {
        return true;
    }
    if let Some(prefix) = range.strip_suffix(".*") {
        return prefix
            .split('.')
            .enumerate()
            .all(|(i, s)| i < 2 && number(s) == Some(v[i]));
    }
    version(range) == Some(v)
}

// Annotated tags have two rows. Prefer the peeled commit regardless of row order.
fn best_tag<'a>(remote: &'a str, range: &str) -> Option<(&'a str, &'a str)> {
    remote
        .lines()
        .filter_map(|line| {
            let (sha, name) = line.split_once('\t')?;
            let name = name.strip_prefix("refs/tags/")?;
            let tag = name.strip_suffix("^{}").unwrap_or(name);
            let v = version(tag)?;
            (valid_sha(sha) && matches_range(v, range)).then_some((v, tag, tag != name, sha))
        })
        .max()
        .map(|(_, tag, _, sha)| (tag, sha))
}

fn valid_branch(name: &str) -> bool {
    !name.ends_with('.')
        && !name.contains("..")
        && !name.contains("@{")
        && name
            .split('/')
            .all(|s| !s.is_empty() && !s.starts_with('.') && !s.ends_with(".lock"))
        && !name
            .chars()
            .any(|c| c.is_control() || " ~^:?*[\\".contains(c))
}

fn attached(path: &Path) -> Option<String> {
    git(path, &["symbolic-ref", "-q", "HEAD"], 5).ok()
}

fn default_ref(path: &Path) -> String {
    attached(path)
        .or_else(|| {
            let remote = git(path, &["symbolic-ref", "-q", "refs/remotes/origin/HEAD"], 5).ok()?;
            Some(format!(
                "refs/heads/{}",
                remote.strip_prefix("refs/remotes/origin/")?
            ))
        })
        .unwrap_or_else(|| "HEAD".into())
}

fn branch_tip(path: &Path, reference: &str) -> Result<Option<String>> {
    let output = git(path, &["ls-remote", "origin", reference], 20)?;
    for line in output.lines() {
        if let Some((sha, name)) = line.split_once('\t')
            && name == reference
        {
            ensure!(valid_sha(sha), "invalid Git object ID");
            return Ok(Some(sha.into()));
        }
    }
    Ok(None)
}

fn probe_one(t: &Target, dirs: &Dirs) -> Result<Option<Item>> {
    let path = dirs
        .get(&t.id)
        .context("plugin checkout not found (run `dotfiles reconcile`)")?;
    let head = git(path, &["rev-parse", "HEAD"], 5)?;
    ensure!(valid_sha(&head), "invalid plugin HEAD");
    let (reference, sha) = if t.version_kind == "semver" {
        let output = git(path, &["ls-remote", "--tags", "origin"], 20)?;
        let (tag, commit) = best_tag(&output, &t.requested)
            .with_context(|| format!("no stable tag matching {}", t.requested))?;
        (format!("refs/tags/{tag}"), commit.to_owned())
    } else {
        let mut reference = if t.version_kind == "branch" {
            ensure!(valid_branch(&t.requested), "invalid branch");
            format!("refs/heads/{}", t.requested)
        } else {
            default_ref(path)
        };
        let mut tip = branch_tip(path, &reference)?;
        if tip.is_none() && t.version_kind.is_empty() && reference != "HEAD" {
            reference = "HEAD".into();
            tip = branch_tip(path, &reference)?;
        }
        let sha = tip.with_context(|| format!("missing upstream {reference}"))?;
        (reference, sha)
    };
    if sha == head {
        return Ok(None);
    }
    let mut item = if let Some(tag) = reference.strip_prefix("refs/tags/") {
        let tags = git(path, &["tag", "--points-at", "HEAD"], 5)?;
        let old = tags
            .lines()
            .filter_map(|tag| Some((version(tag)?, tag)))
            .max()
            .map_or(&head[..7], |(_, tag)| tag);
        Item::new(t, old, Some(tag), "available")
    } else {
        let mut item = Item::new(t, &head[..7], Some(&sha[..7]), "available");
        item.bump = Some("git".into());
        item
    };
    item.release_url = Some(format!(
        "https://github.com/{}/compare/{head}...{sha}",
        t.backend_id
    ));
    item.planned_head = Some(head);
    item.planned_ref = Some(reference);
    item.planned_commit = Some(sha);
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
    let (Some(sha), Some(reference), Some(new)) = (
        item.planned_commit.as_deref(),
        item.planned_ref.as_deref(),
        item.new.as_deref(),
    ) else {
        return false;
    };
    if !valid_sha(sha) {
        return false;
    }
    if let Some(tag) = reference.strip_prefix("refs/tags/") {
        return version(tag).is_some() && tag == new;
    }
    (reference == "HEAD"
        || reference
            .strip_prefix("refs/heads/")
            .is_some_and(valid_branch))
        && new == &sha[..7]
}

pub fn valid_cache(item: &Item, target: &Target) -> bool {
    if !validate(item) || !item.planned_head.as_deref().is_some_and(valid_sha) {
        return false;
    }
    let reference = item.planned_ref.as_deref().unwrap();
    match target.version_kind.as_str() {
        "semver" => reference
            .strip_prefix("refs/tags/")
            .and_then(version)
            .is_some_and(|v| matches_range(v, &target.requested)),
        "branch" => reference.strip_prefix("refs/heads/") == Some(target.requested.as_str()),
        _ => !reference.starts_with("refs/tags/"),
    }
}

fn update(item: &Item, dirs: &Dirs) -> Result<Option<Change>> {
    let path = dirs
        .get(&item.id)
        .filter(|p| checkout(p))
        .context("plugin checkout missing")?;
    ensure!(validate(item), "invalid approved Git ref or commit");
    let reference = item.planned_ref.as_deref().unwrap();
    let sha = item.planned_commit.as_deref().unwrap();
    let old = git(path, &["rev-parse", "HEAD"], 5)?;
    ensure!(
        item.planned_head.as_deref() == Some(&old),
        "stale plan: local HEAD changed"
    );
    git(
        path,
        &[
            "fetch",
            "--quiet",
            "--no-tags",
            "--refmap=",
            "--no-recurse-submodules",
            "origin",
            reference,
        ],
        60,
    )?;
    let fetched = git(path, &["rev-parse", "FETCH_HEAD^{commit}"], 5)?;
    ensure!(
        fetched == sha,
        "stale plan: upstream changed (approved {}); re-run upgrade",
        &sha[..7]
    );
    if old == sha {
        return Ok(None);
    }
    let tag = reference.starts_with("refs/tags/");
    if !tag {
        git(path, &["merge-base", "--is-ancestor", &old, sha], 10)
            .context("refusing non-fast-forward update")?;
    } else {
        // blink.cmp resolves its binary version from the local tag. Never
        // overwrite a conflicting tag or fetch unrelated refs.
        let object = git(path, &["rev-parse", "FETCH_HEAD"], 5)?;
        ensure!(
            valid_sha(&object)
                && git(path, &["rev-parse", &format!("{object}^{{commit}}")], 5)? == sha,
            "stale tag"
        );
        if git(path, &["rev-parse", "--verify", reference], 5)
            .as_deref()
            .ok()
            != Some(&object)
        {
            git(path, &["update-ref", reference, &object, ""], 5)?;
        }
    }
    ensure!(
        git(path, &["rev-parse", "HEAD"], 5)? == old,
        "stale plan: local HEAD changed"
    );
    // Only the verified object ID is used after the fetch, never a moving ref.
    if !tag && attached(path).as_deref() == Some(reference) {
        git(path, &["merge", "--ff-only", sha], 30)?;
    } else {
        git(path, &["checkout", "--detach", sha], 30)?;
    }
    ensure!(
        git(path, &["rev-parse", "HEAD"], 5)? == sha,
        "unexpected plugin HEAD"
    );
    Ok(Some(Change {
        name: item.id.clone(),
        old: item.old.clone(),
        new: item.new.clone(),
        kind: "updated",
        note: None,
    }))
}

fn sync(changes: &[Change], verbose: bool) -> Result<()> {
    let names: Vec<_> = changes.iter().map(|c| &c.name).collect();
    let lua = "lua local ok, err = xpcall(function() \
        require('config.pack').sync_after_upgrade(vim.json.decode(vim.env.DOTFILES_NVIM_UPDATED_JSON)) \
        if vim.v.errmsg ~= '' then error(vim.v.errmsg) end end, debug.traceback); \
        if not ok then io.stderr:write(tostring(err), '\\n'); vim.cmd('cq 1') end";
    let mut cmd = runner::command("nvim", true);
    cmd.current_dir(home_dir())
        .env("NVIM_APPNAME", "nvim")
        .env("DOTFILES_RECONCILE_ACTIVE", "1")
        .env("DOTFILES_NVIM_UPDATED_JSON", serde_json::to_string(&names)?)
        .args([
            "--headless",
            "-i",
            "NONE",
            "-u",
            "NONE",
            "-c",
            lua,
            "-c",
            "qa!",
        ]);
    if let Some(token) = github::token() {
        cmd.env("GITHUB_TOKEN", token);
    }
    runner::run(&mut cmd, 600, verbose).checked()?;
    Ok(())
}

pub fn apply(ops: &[&Item], dirs: &Dirs, verbose: bool) -> Outcome {
    let mut result = Outcome::new(Layer::Nvim);
    // A cached probe can outlive the executable, including after mise changes.
    if runner::find("nvim").is_none() {
        result.fail(
            ops.iter().map(|op| op.key.clone()),
            "nvim executable not found on PATH",
        );
        return result;
    }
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
        if let Err(err) = sync(&result.changes, verbose) {
            result.fail(std::iter::empty(), &format!("nvim pack sync failed: {err}"));
        }
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stable_versions_and_constraints_are_numeric() {
        for bad in [
            "v1.0",
            "v1.2.3-rc.1",
            "1.2.3+build",
            "1.02.3",
            "1.2.3.4",
            "release-1.0.0",
        ] {
            assert_eq!(version(bad), None);
        }
        for (tag, range, expected) in [
            ("v1.2.3", "*", true),
            ("0.0.1", "*", true),
            ("1.10.0", "1.*", true),
            ("v2.0.0", "1.*", false),
            ("2.0.0", "v2.*", true),
            ("v20.0.0", "v2.*", false),
            ("v1.3.0", "1.2.*", false),
            ("v1.2.0", "1.2.*", true),
        ] {
            assert_eq!(
                matches_range(version(tag).unwrap(), range),
                expected,
                "{tag} {range}"
            );
        }
    }

    #[test]
    fn annotated_tags_are_peeled_and_prereleases_excluded() {
        let tag = "a".repeat(40);
        let commit = "b".repeat(40);
        let rows = format!(
            "{tag}\trefs/tags/v1.9.0\n{commit}\trefs/tags/v1.10.0^{{}}\n{tag}\trefs/tags/v1.10.0\n{tag}\trefs/tags/v1.11.0-rc.1\n{tag}\trefs/tags/v2.0.0"
        );
        assert_eq!(best_tag(&rows, "1.*"), Some(("v1.10.0", commit.as_str())));
        assert_eq!(best_tag(&rows, "*"), Some(("v2.0.0", tag.as_str())));
        assert_eq!(best_tag(&rows, "v3.*"), None);
    }

    #[test]
    fn approved_refs_bind_display_to_exact_objects() {
        let mut item = Item {
            planned_commit: Some("a".repeat(40)),
            new: Some("aaaaaaa".into()),
            ..Default::default()
        };
        for reference in ["HEAD", "refs/heads/main", "refs/heads/feature/nvim"] {
            item.planned_ref = Some(reference.into());
            assert!(validate(&item));
        }
        for bad in [
            "refs/heads/",
            "refs/heads/main:other",
            "refs/heads/*",
            "refs/heads/a..b",
            "refs/tags/v1.0.0",
            "--all",
        ] {
            item.planned_ref = Some(bad.into());
            assert!(!validate(&item));
        }
        item.planned_ref = Some("refs/tags/v1.2.3".into());
        item.new = Some("v1.2.3".into());
        item.planned_commit = Some("a".repeat(64));
        assert!(validate(&item));
        item.planned_commit = Some("g".repeat(40));
        assert!(!validate(&item));
        item.planned_commit = Some("abc1234".into());
        assert!(!validate(&item));
    }
}
