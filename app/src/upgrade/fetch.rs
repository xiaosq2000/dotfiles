use super::{Item, Layer, Outcome, Probe, Target, Versions, runner, state};
use anyhow::{Context, Result, ensure};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};
use std::fs;

pub fn probe(targets: &[&Target], rolling: bool) -> Result<Probe> {
    crate::infra::ValidatedRuntime::resolve()?;
    let out = runner::run(
        runner::command("dotfiles-fetch", false)
            .args(["outdated", "--json"])
            .args(targets.iter().map(|t| &t.id)),
        120,
        false,
    );
    let data: Value = serde_json::from_str(&out.out).with_context(|| out.tail())?;
    let mut probe = Probe::new(targets.len());
    let mut seen = BTreeSet::new();
    let lookup = |id: &str| targets.iter().copied().find(|t| t.id == id);
    for row in data["items"].as_array().context("invalid fetch report")? {
        let Some(t) = row["id"].as_str().and_then(lookup) else {
            continue;
        };
        ensure!(seen.insert(&t.id), "duplicate fetch item {}", t.id);
        let old = row["current"].as_str().unwrap_or("-");
        let latest = row["latest"].as_str();
        let mut item = match row["status"].as_str().unwrap_or("outdated") {
            "pinned" => {
                let mut item = Item::new(t, old, latest, "pinned");
                item.note = Some(
                    row["pinned"]
                        .as_str()
                        .filter(|s| !s.is_empty())
                        .map(|pin| format!("catalog pin: {pin}"))
                        .unwrap_or_else(|| "catalog pin".into()),
                );
                item
            }
            "untracked" => {
                let mut item = Item::new(t, old, Some("rolling"), "rolling");
                item.default_selected = rolling;
                item.bump = Some("update".into());
                item.note = Some(
                    row["note"]
                        .as_str()
                        .unwrap_or("rolling URL (use --check-rolling or target directly)")
                        .into(),
                );
                item
            }
            "outdated" => Item::new(t, old, latest, "available"),
            status => anyhow::bail!("unknown fetch status: {status}"),
        };
        item.size_bytes = row["size"].as_u64();
        item.release_url = row["release_url"].as_str().map(str::to_owned);
        item.published_at = row["published_at"].as_str().map(str::to_owned);
        if let Some(kind) = row["kind"].as_str() {
            item.kind = Some(kind.into());
        }
        probe.items.push(item);
    }
    for e in data["errors"].as_array().into_iter().flatten() {
        let msg = e["error"].as_str().unwrap_or("lookup failed");
        let id = e["id"].as_str().unwrap_or_default();
        if id.is_empty() {
            probe.failed += 1;
            probe.notes_error(msg);
        } else if let Some(t) = lookup(id)
            && seen.insert(&t.id)
        {
            probe.failure(t, "-", msg);
        }
    }
    if probe.failed == 0 {
        probe.failed = data["failed"].as_u64().unwrap_or_default() as usize;
        if out.code != 0 || probe.failed > 0 {
            probe.status = "warn".into();
            probe.error_output = out.err;
        }
    }
    Ok(probe)
}

#[derive(Default)]
struct Snapshot {
    versions: Versions,
    payloads: BTreeMap<String, (String, String)>,
}

fn snapshot() -> Option<Snapshot> {
    let raw = match fs::read(state::dir().join("downloads.lock.json")) {
        Ok(raw) => raw,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Some(Snapshot::default()),
        Err(_) => return None,
    };
    let data: Value = serde_json::from_slice(&raw).ok()?;
    let mut snap = Snapshot::default();
    for (id, info) in data["resources"].as_object()? {
        if let Some(v) = info["version"].as_str().filter(|s| !s.is_empty()) {
            snap.versions.insert(id.clone(), v.into());
        }
        let field = |k: &str| info[k].as_str().unwrap_or_default().to_string();
        snap.payloads
            .insert(id.clone(), (field("sha256"), field("commit")));
    }
    Some(snap)
}

pub fn apply(ops: &[&Item], verbose: bool) -> Outcome {
    let mut result = Outcome::new(Layer::Fetch);
    if let Err(err) = crate::infra::ValidatedRuntime::resolve() {
        result.fail(ops.iter().map(|op| op.key.clone()), &format!("{err:#}"));
        return result;
    }
    let before = snapshot();
    let output = runner::run(
        runner::command("dotfiles-fetch", true)
            .arg("update")
            .args(ops.iter().map(|op| &op.id)),
        600,
        verbose,
    );
    let after = snapshot();
    result.diff(
        before.as_ref().map(|s| &s.versions),
        after.as_ref().map(|s| &s.versions),
    );
    if let (Some(a), Some(b)) = (before, after)
        && a.payloads != b.payloads
        && result.changes.is_empty()
    {
        result.mutated = true;
        result
            .notes
            .push("fetch payload reinstalled under the same version".into());
    }
    if output.code != 0 {
        let mut failed: Vec<_> = ops
            .iter()
            .filter(|op| !result.changes.iter().any(|c| c.name == op.id))
            .map(|op| op.key.clone())
            .collect();
        if failed.is_empty() {
            failed.extend(ops.iter().map(|op| op.key.clone()));
        }
        result.fail(failed.into_iter(), &output.tail());
    }
    result
}
