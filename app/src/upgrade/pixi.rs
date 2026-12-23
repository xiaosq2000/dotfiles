use super::{Change, Item, Layer, Outcome, Policy, Probe, Target, Versions, github, runner, version};
use crate::ui::TaskHandle;
use anyhow::{Context, Result};
use serde_json::Value;
use std::thread;

fn is_self_target(t: &Target) -> bool {
    t.layer == Layer::Pixi && (t.kind == "self" || t.id == "pixi")
}

fn is_self_item(item: &Item) -> bool {
    item.layer == "pixi" && (item.kind.as_deref() == Some("self") || item.id == "pixi")
}

fn parse_snapshot(text: &str) -> Option<Versions> {
    let data: Value = serde_json::from_str(text).ok()?;
    // Modern `pixi global list --json` returns a top-level array of environment objects:
    // [{"name": "git", "dependencies": [{"name": "git", "version": "2.48.0"}], ...}]
    if let Some(envs) = data.as_array() {
        let mut versions = Versions::new();
        for env in envs {
            let Some(name) = env["name"].as_str() else {
                continue;
            };
            let version = env["dependencies"]
                .as_array()
                .and_then(|deps| {
                    deps.iter()
                        .find(|d| d["name"].as_str() == Some(name))
                        .or_else(|| deps.first())
                        .and_then(|d| d["version"].as_str().or_else(|| d.as_str()))
                })
                .or_else(|| {
                    env["dependencies"].as_object().and_then(|deps| {
                        let dep = deps.get(name).or_else(|| deps.values().next())?;
                        dep.as_str().or_else(|| dep["version"].as_str())
                    })
                });
            if let Some(v) = version {
                versions.insert(name.to_owned(), v.to_owned());
            }
        }
        return Some(versions);
    }
    // Legacy `pixi global list --json` returned `{"envs": {"name": {"dependencies": ...}}}`.
    Some(
        data["envs"]
            .as_object()?
            .iter()
            .filter_map(|(name, env)| {
                let deps = env["dependencies"].as_object()?;
                let dep = deps.get(name).or_else(|| deps.values().next())?;
                let version = dep.as_str().or_else(|| dep["version"].as_str())?;
                Some((name.clone(), version.to_owned()))
            })
            .collect(),
    )
}

fn snapshot(batch: bool) -> Option<Versions> {
    let text = runner::run(
        runner::command("pixi", batch).args(["global", "list", "--json"]),
        30,
        false,
    )
    .checked()
    .ok()?;
    parse_snapshot(&text)
}

fn parse_pixi_version_line(raw: &str) -> Option<String> {
    let token = raw.lines().next()?.split_whitespace().find(|part| {
        part.trim_start_matches('v')
            .chars()
            .next()
            .is_some_and(|c| c.is_ascii_digit())
    })?;
    Some(token.trim_start_matches('v').to_owned())
}

fn pixi_info(batch: bool) -> Option<(Option<String>, Option<String>)> {
    let out = runner::run(
        runner::command("pixi", batch).args(["info", "--json"]),
        15,
        false,
    )
    .checked()
    .ok()?;
    let data: Value = serde_json::from_str(&out).ok()?;
    let platform = data["platform"]
        .as_str()
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let ver = data["version"]
        .as_str()
        .filter(|s| !s.is_empty())
        .map(|s| s.trim_start_matches('v').to_owned());
    Some((platform, ver))
}

fn self_version(info_version: Option<&str>, batch: bool) -> Option<String> {
    if let Some(ver) = info_version.filter(|s| !s.is_empty()) {
        return Some(ver.trim_start_matches('v').to_owned());
    }
    let out = runner::run(runner::command("pixi", batch).arg("--version"), 10, false)
        .checked()
        .ok()?;
    parse_pixi_version_line(&out)
}

fn valid_self_version(v: &str) -> bool {
    !v.is_empty()
        && !v.starts_with('-')
        && !v.chars().any(|c| c.is_control() || c.is_whitespace())
}

fn size(text: &str) -> Option<u64> {
    let n = text.find(|c: char| !c.is_ascii_digit() && c != '.')?;
    let value = text[..n].parse::<f64>().ok()?;
    let unit = text[n..].trim().to_ascii_lowercase();
    let scale = if unit.contains('i') {
        1024_f64
    } else {
        1000_f64
    };
    let power = match unit.as_str() {
        "b" => 0,
        "kb" | "kib" => 1,
        "mb" | "mib" => 2,
        "gb" | "gib" => 3,
        "tb" | "tib" => 4,
        _ => return None,
    };
    Some((value * scale.powi(power)).round_ties_even() as u64)
}

fn plain(line: &str) -> String {
    let mut chars = line.chars();
    let mut out = String::new();
    while let Some(ch) = chars.next() {
        if ch != '\x1b' {
            out.push(ch);
            continue;
        }
        match chars.next() {
            Some('[') => {
                chars.find(|c| ('@'..='~').contains(c));
            }
            Some(']') => {
                chars.find(|c| *c == '\x07' || *c == '\x1b');
            }
            _ => {}
        }
    }
    out
}

fn parse_search(target: &Target, old: &str, text: &str) -> Result<Option<Item>> {
    let (mut version, mut bytes, mut timestamp, mut url) = (None, None, None, None);
    for line in text.lines() {
        let line = plain(line);
        let line = line.trim();
        if version.is_some()
            && (line.to_lowercase().starts_with("other versions")
                || line.starts_with("────")
                || line.starts_with("----"))
        {
            break;
        }
        let Some((key, value)) = line.split_once("  ") else {
            continue;
        };
        let value = value.trim();
        if value.is_empty() {
            continue;
        }
        match key.to_lowercase().as_str() {
            "version" if version.is_some() => break,
            "version" => version = Some(value.to_string()),
            "size" if bytes.is_none() => bytes = size(value),
            "timestamp" if timestamp.is_none() => {
                timestamp = Some(value.replace(" UTC", "Z").replace(' ', "T"))
            }
            "url" | "home" | "package url"
                if url.is_none()
                    && (value.starts_with("https://") || value.starts_with("http://")) =>
            {
                url = Some(value.to_string())
            }
            _ => {}
        }
    }
    let new = version.context("pixi search returned no version")?;
    if !version::newer(old, &new) {
        return Ok(None);
    }
    let mut item = Item::new(target, old, Some(&new), "estimated");
    item.note = Some("conda-forge estimate".into());
    item.size_bytes = bytes;
    item.published_at = timestamp;
    item.release_url = url;
    Ok(Some(item))
}

fn search(t: &Target, old: &str, platform: &str) -> Result<Option<Item>> {
    let mut cmd = runner::command("pixi", false);
    cmd.args(["search", &t.id, "--platform", platform]);
    if t.channels.is_empty() {
        cmd.args(["-c", "conda-forge"]);
    }
    for channel in &t.channels {
        cmd.args(["-c", channel]);
    }
    parse_search(t, old, &runner::run(&mut cmd, 25, false).checked()?)
}

fn probe_self(target: &Target, info_version: Option<&str>) -> Option<Result<Option<Item>>> {
    let old = match self_version(info_version, false) {
        Some(v) => v,
        None => {
            return Some(Err(anyhow::anyhow!(
                "could not determine installed pixi version"
            )));
        }
    };
    match github::latest_release("prefix-dev/pixi") {
        Ok(Some(rel)) => {
            let new = rel.tag.trim_start_matches('v');
            if !version::newer(&old, new) {
                return Some(Ok(None));
            }
            let mut item = Item::new(target, &old, Some(new), "available");
            item.kind = Some("self".into());
            item.published_at = rel.published_at;
            item.release_url = rel
                .html_url
                .or_else(|| Some("https://github.com/prefix-dev/pixi/releases".into()));
            Some(Ok(Some(item)))
        }
        Ok(None) => None,
        Err(err) => Some(Err(err)),
    }
}

pub fn probe(targets: &[&Target], rolling: bool, progress: &TaskHandle) -> Probe {
    let self_target = targets.iter().copied().find(|t| is_self_target(t));
    let env_targets: Vec<&Target> = targets
        .iter()
        .copied()
        .filter(|t| !is_self_target(t))
        .collect();

    progress.set_detail(
        "pixi",
        if env_targets.is_empty() {
            "checking latest pixi release…"
        } else {
            "reading global environments…"
        },
    );

    let (installed, info) = thread::scope(|s| {
        let snap = (!env_targets.is_empty()).then(|| s.spawn(|| snapshot(false)));
        let info = s.spawn(|| pixi_info(false));
        (
            snap.and_then(|h| h.join().ok().flatten()),
            info.join().ok().flatten(),
        )
    });
    let (platform, info_version) = match info {
        Some((p, v)) => (p, v),
        None => (None, None),
    };
    let env_probe_ok = installed.is_some() && platform.is_some();

    let mut probe = Probe::new(0);
    let mut lookups = Vec::new();
    if !env_targets.is_empty() && !env_probe_ok {
        probe.status = "warn".into();
        probe.notes.push(
            "pixi --json probe unavailable; enumerated explicit environments for live check".into(),
        );
    }
    for &t in &env_targets {
        let old = if env_probe_ok {
            let Some(old) = installed.as_ref().and_then(|v| v.get(&t.id)) else {
                continue;
            };
            old.as_str()
        } else {
            "-"
        };
        probe.attempted += 1;
        if t.git || t.policy == Policy::Rolling {
            let mut item = Item::new(t, old, Some("git HEAD"), "rolling");
            item.default_selected = rolling;
            item.bump = Some("git".into());
            item.note = Some(format!(
                "git dependency; live check on apply{}",
                if !env_probe_ok {
                    " (pixi probe unavailable)"
                } else {
                    ""
                }
            ));
            probe.items.push(item);
        } else if !env_probe_ok {
            let mut item = Item::new(t, old, Some("live check"), "live_check");
            item.bump = Some("update".into());
            item.note = Some("pixi probe unavailable; live check on apply".into());
            probe.items.push(item);
        } else {
            lookups.push((t, old));
        }
    }

    if !lookups.is_empty() {
        progress.set_detail(
            "pixi",
            format!("checking {} conda-forge package(s)…", lookups.len()),
        );
    }

    let (self_outcome, env_results) = thread::scope(|s| {
        let self_job = self_target.map(|t| {
            let info_v = info_version.as_deref();
            s.spawn(move || (t, probe_self(t, info_v)))
        });
        let env_results = if let Some(ref platform) = platform {
            runner::parallel(&lookups, 8, |(t, old)| search(t, old, platform))
        } else {
            Vec::new()
        };
        let self_outcome = self_job.and_then(|h| h.join().ok());
        (self_outcome, env_results)
    });

    if let Some((t, outcome)) = self_outcome {
        match outcome {
            Some(Ok(Some(item))) => {
                probe.attempted += 1;
                probe.items.push(item);
            }
            Some(Ok(None)) => {
                probe.attempted += 1;
            }
            Some(Err(err)) => {
                probe.attempted += 1;
                let old = info_version.as_deref().unwrap_or("-");
                probe.failure(t, old, &err.to_string());
            }
            None => {}
        }
    }

    if env_probe_ok {
        if probe.attempted == 0 && self_target.is_none() {
            probe.summary = Some("0 matching environments".into());
        }
        for ((t, old), result) in lookups.into_iter().zip(env_results) {
            match result {
                Ok(Some(item)) => probe.items.push(item),
                Ok(None) => {}
                Err(e) => probe.failure(t, old, &e.to_string()),
            }
        }
    }
    probe
}

pub fn apply(ops: &[&Item], verbose: bool, progress: &TaskHandle) -> Outcome {
    let mut result = Outcome::new(Layer::Pixi);
    let self_op = ops.iter().copied().find(|op| is_self_item(op));
    let env_ops: Vec<&Item> = ops.iter().copied().filter(|op| !is_self_item(op)).collect();

    if let Some(op) = self_op {
        let target_ver = op
            .new
            .as_deref()
            .map(|v| v.trim().trim_start_matches('v'))
            .unwrap_or("");
        if !valid_self_version(target_ver) {
            result.fail(
                std::iter::once(op.key.clone()),
                "pixi self-update missing valid approved version",
            );
        } else {
            progress.set_detail("pixi", format!("self-updating pixi to {target_ver}…"));
            let before_ver = self_version(None, true).or_else(|| op.old.clone());
            let output = runner::run(
                runner::command("pixi", true).args([
                    "self-update",
                    "--version",
                    target_ver,
                    "--no-release-note",
                ]),
                300,
                verbose,
            );
            if output.code != 0 {
                result.fail(std::iter::once(op.key.clone()), &output.tail());
            } else {
                let after_ver = self_version(None, true).or_else(|| Some(target_ver.to_owned()));
                if before_ver != after_ver {
                    result.changes.push(Change {
                        name: op.id.clone(),
                        old: before_ver,
                        new: after_ver,
                        kind: "updated",
                        note: Some("self".into()),
                    });
                    result.mutated = true;
                }
            }
        }
    }

    if !env_ops.is_empty() {
        progress.set_detail(
            "pixi",
            format!("updating {} global env(s)…", env_ops.len()),
        );
        let before = snapshot(true);
        let output = runner::run(
            runner::command("pixi", true)
                .args(["global", "update"])
                .args(env_ops.iter().map(|op| &op.backend_id)),
            600,
            verbose,
        );
        result.diff(before.as_ref(), snapshot(true).as_ref());
        if output.code != 0 {
            result.fail(env_ops.iter().map(|op| op.key.clone()), &output.tail());
        }
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn first_version_only() {
        let t: Target = serde_json::from_str(
            r#"{"layer":"pixi","id":"git","backend_id":"git","policy":"latest"}"#,
        )
        .unwrap();
        let item = parse_search(
            &t,
            "2.47.0",
            "Version   2.48.0\nSize   10 MiB\nOther Versions (5)\nVersion    Build\n",
        )
        .unwrap()
        .unwrap();
        assert_eq!(item.new.as_deref(), Some("2.48.0"));
        assert_eq!(item.size_bytes, Some(10 * 1024 * 1024));
        assert_eq!(size("67.7 MiB"), Some(70988595));
    }

    #[test]
    fn parses_modern_array_and_legacy_object_global_list_json() {
        let modern = r#"[
            {"name":"clang-tools","dependencies":[{"name":"clang-tools","version":"23.1.7"}]},
            {"name":"sqlite","dependencies":[{"name":"sqlite","version":"3.49.1"}]}
        ]"#;
        let parsed = parse_snapshot(modern).expect("modern array schema");
        assert_eq!(parsed.get("clang-tools").map(String::as_str), Some("23.1.7"));
        assert_eq!(parsed.get("sqlite").map(String::as_str), Some("3.49.1"));

        let legacy = r#"{"envs":{"mise":{"dependencies":{"mise":"2026.1.0"}}}}"#;
        let parsed_legacy = parse_snapshot(legacy).expect("legacy object schema");
        assert_eq!(parsed_legacy.get("mise").map(String::as_str), Some("2026.1.0"));
    }

    #[test]
    fn parses_pixi_version_line() {
        assert_eq!(parse_pixi_version_line("pixi 0.87.0\n"), Some("0.87.0".into()));
        assert_eq!(parse_pixi_version_line("pixi v0.88.1"), Some("0.88.1".into()));
    }
}
