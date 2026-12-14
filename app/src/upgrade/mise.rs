use super::{
    Catalog, Item, Layer, Outcome, Policy, Probe, Target, Versions, github, runner, version,
};
use anyhow::{Result, ensure};
use serde_json::Value;
use std::collections::BTreeMap;

fn mise(sub: &str, args: &[&str], bypass: bool, batch: bool, verbose: bool) -> Result<String> {
    let mut cmd = runner::command("mise", batch);
    cmd.arg(sub);
    if bypass {
        cmd.env("MISE_MINIMUM_RELEASE_AGE", "0");
    }
    let timeout = match sub {
        "ls" => 30,
        "outdated" => 90,
        _ => 600,
    };
    let output = runner::run(cmd.arg("--global").args(args), timeout, verbose);
    if output.code != 0
        && (output.err.contains("unexpected argument '--global'")
            || output.err.to_lowercase().contains("unknown flag"))
    {
        let mut fallback = runner::command("mise", batch);
        if bypass {
            fallback.env("MISE_MINIMUM_RELEASE_AGE", "0");
        }
        return runner::run(fallback.arg(sub).args(args), timeout, verbose).checked();
    }
    output.checked()
}

fn outdated(targets: &[&Target], bump: bool, bypass: bool) -> Result<BTreeMap<String, Value>> {
    let mut args = vec!["--json"];
    if bump {
        args.push("--bump");
    }
    args.extend(targets.iter().map(|t| t.backend_id.as_str()));
    let data: Value = serde_json::from_str(&mise("outdated", &args, bypass, false, false)?)?;
    let map = match data {
        Value::Object(m) => m.into_iter().collect(),
        Value::Array(rows) => rows
            .into_iter()
            .filter_map(|r| Some((r["name"].as_str()?.to_string(), r)))
            .collect(),
        _ => anyhow::bail!("invalid mise outdated output"),
    };
    Ok(map)
}

fn short(key: &str) -> &str {
    key.split_once(':')
        .map_or(key, |(_, id)| id)
        .rsplit('/')
        .next()
        .unwrap_or(key)
}

fn snapshot(catalog: &Catalog) -> Option<Versions> {
    let raw = mise("ls", &["--json"], false, true, false).ok()?;
    let data: Value = serde_json::from_str(&raw).ok()?;
    let mut versions = Versions::new();
    for (backend, rows) in data.as_object()? {
        let name = catalog
            .targets
            .iter()
            .find(|t| t.layer == Layer::Mise && t.backend_id == *backend)
            .map_or_else(|| short(backend), |t| t.id.as_str());
        for row in rows.as_array().into_iter().flatten() {
            if let Some(v) = row["version"].as_str() {
                versions.insert(name.into(), v.into());
                if row["active"] == true {
                    break;
                }
            }
        }
    }
    Some(versions)
}

pub fn probe(catalog: &Catalog, targets: &[&Target], now: bool) -> Result<Probe> {
    let mut probe = Probe::new(targets.len());
    let normal = outdated(targets, false, now)?;
    let unrestricted = if now {
        BTreeMap::new()
    } else {
        outdated(targets, false, true).unwrap_or_default()
    };
    let pinned = targets
        .iter()
        .copied()
        .filter(|t| matches!(t.policy, Policy::Exact | Policy::Track))
        .collect::<Vec<_>>();
    let bumped = if pinned.is_empty() {
        BTreeMap::new()
    } else {
        outdated(&pinned, true, now).unwrap_or_default()
    };
    for target in targets {
        for (status, map) in [
            ("available", &normal),
            ("cooldown", &unrestricted),
            ("pinned", &bumped),
        ] {
            let Some(row) = map.get(&target.backend_id).or_else(|| map.get(&target.id)) else {
                continue;
            };
            ensure!(row.is_object(), "invalid mise entry for {}", target.id);
            let old = row["current"].as_str().unwrap_or("-");
            let Some(new) = row["latest"]
                .as_str()
                .filter(|s| !s.is_empty() && *s != old)
            else {
                continue;
            };
            if status == "pinned" && !version::newer(old, new) {
                continue;
            }
            let mut item = Item::new(target, old, Some(new), status);
            item.note = match status {
                "cooldown" => Some(format!("cooldown ({})", catalog.mise_release_age)),
                "pinned" => {
                    let label = if target.policy == Policy::Track {
                        "track"
                    } else {
                        "pinned"
                    };
                    Some(format!(
                        "{label}: {}",
                        row["requested"].as_str().unwrap_or(&target.requested)
                    ))
                }
                _ => None,
            };
            probe.items.push(item);
            break;
        }
    }
    github::enrich(&mut probe.items);
    Ok(probe)
}

pub fn apply(catalog: &Catalog, ops: &[&Item], now: bool, verbose: bool) -> Outcome {
    let mut result = Outcome::new(Layer::Mise);
    let before = snapshot(catalog);
    for bypass in [false, true] {
        let batch: Vec<_> = ops
            .iter()
            .filter(|op| (now || op.status == "cooldown") == bypass)
            .collect();
        if batch.is_empty() {
            continue;
        }
        let args = batch
            .iter()
            .map(|op| op.backend_id.as_str())
            .collect::<Vec<_>>();
        if let Err(e) = mise("upgrade", &args, bypass, true, verbose) {
            result.fail(batch.iter().map(|op| op.key.clone()), &e.to_string());
        }
    }
    runner::run(runner::command("mise", true).arg("reshim"), 30, false);
    result.diff(before.as_ref(), snapshot(catalog).as_ref());
    result
}
