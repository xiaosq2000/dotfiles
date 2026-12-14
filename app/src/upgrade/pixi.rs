use super::{Item, Layer, Outcome, Policy, Probe, Target, Versions, runner, version};
use anyhow::{Context, Result};
use serde_json::Value;

fn snapshot(batch: bool) -> Option<Versions> {
    let text = runner::run(
        runner::command("pixi", batch).args(["global", "list", "--json"]),
        30,
        false,
    )
    .checked()
    .ok()?;
    let data: Value = serde_json::from_str(&text).ok()?;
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

pub fn probe(targets: &[&Target], rolling: bool) -> Probe {
    let installed = snapshot(false);
    let platform = installed.as_ref().and_then(|_| {
        let out = runner::run(
            runner::command("pixi", false).args(["info", "--json"]),
            15,
            false,
        )
        .checked()
        .ok()?;
        let data: Value = serde_json::from_str(&out).ok()?;
        data["platform"]
            .as_str()
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
    });
    let mut probe = Probe::new(0);
    let mut lookups = Vec::new();
    if platform.is_none() {
        probe.status = "warn".into();
        probe.notes.push(
            "pixi --json probe unavailable; enumerated explicit environments for live check".into(),
        );
    }
    for &t in targets {
        let old = if platform.is_some() {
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
                if platform.is_none() {
                    " (pixi probe unavailable)"
                } else {
                    ""
                }
            ));
            probe.items.push(item);
        } else if platform.is_none() {
            let mut item = Item::new(t, old, Some("live check"), "live_check");
            item.bump = Some("update".into());
            item.note = Some("pixi probe unavailable; live check on apply".into());
            probe.items.push(item);
        } else {
            lookups.push((t, old));
        }
    }
    if let Some(platform) = platform {
        if probe.attempted == 0 {
            probe.summary = Some("0 matching environments".into());
        }
        let results = runner::parallel(&lookups, 8, |(t, old)| search(t, old, &platform));
        for ((t, old), result) in lookups.into_iter().zip(results) {
            match result {
                Ok(Some(item)) => probe.items.push(item),
                Ok(None) => {}
                Err(e) => probe.failure(t, old, &e.to_string()),
            }
        }
    }
    probe
}

pub fn apply(ops: &[&Item], verbose: bool) -> Outcome {
    let mut result = Outcome::new(Layer::Pixi);
    let before = snapshot(true);
    let output = runner::run(
        runner::command("pixi", true)
            .args(["global", "update"])
            .args(ops.iter().map(|op| &op.backend_id)),
        600,
        verbose,
    );
    result.diff(before.as_ref(), snapshot(true).as_ref());
    if output.code != 0 {
        result.fail(ops.iter().map(|op| op.key.clone()), &output.tail());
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
}
