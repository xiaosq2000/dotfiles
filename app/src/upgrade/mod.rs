//! A plan owns its input snapshot. Only keys selected from that plan can be applied.
mod catalog;
mod engine;
mod fetch;
mod github;
mod mise;
mod pixi;
mod postflight;
mod runner;
mod selection;
mod sheldon;
pub(crate) mod state;
mod version;

pub use catalog::{Catalog, Layer};
pub(crate) use runner::pixi_home;
pub(crate) use sheldon::dirs as sheldon_dirs;
use catalog::{Policy, Target};
pub use engine::{Plan, recover};
use selection::Selection;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::time::Instant;

#[derive(Default, Clone, Copy)]
pub struct Options {
    pub now: bool,
    pub check_rolling: bool,
    pub refresh: bool,
}

pub fn format_bytes(b: u64) -> String {
    if b < 1024 {
        return format!("{b} B");
    }
    let mut val = b as f64;
    for unit in ["KB", "MB", "GB", "TB"] {
        val /= 1024.0;
        if val < 1024.0 || unit == "TB" {
            return format!("{val:.1} {unit}");
        }
    }
    format!("{b} B")
}

pub fn elapsed(start: Instant) -> f64 {
    (start.elapsed().as_secs_f64() * 1000.).round() / 1000.
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct Item {
    pub key: String,
    pub layer: String,
    pub id: String,
    pub backend_id: String,
    pub kind: Option<String>,
    pub old: Option<String>,
    pub new: Option<String>,
    pub status: String,
    pub bump: Option<String>,
    pub size_bytes: Option<u64>,
    pub published_at: Option<String>,
    pub release_url: Option<String>,
    pub note: Option<String>,
    pub default_selected: bool,
    pub planned_ref: Option<String>,
    pub planned_commit: Option<String>,
}

impl Item {
    fn new(t: &Target, old: &str, new: Option<&str>, status: &str) -> Self {
        let kind = match t.layer {
            Layer::Mise => "cli",
            Layer::Pixi if !t.kind.is_empty() => &t.kind,
            Layer::Pixi => "env",
            Layer::Sheldon => "zsh",
            Layer::Fetch => &t.kind,
        };
        Self {
            key: t.key(),
            layer: t.layer.to_string(),
            id: t.id.clone(),
            backend_id: t.backend_id.clone(),
            kind: Some(kind.into()),
            old: Some(old.into()),
            new: new.map(str::to_owned),
            status: status.into(),
            bump: new.map(|v| version::bump(old, v).into()),
            default_selected: matches!(status, "available" | "estimated" | "live_check"),
            ..Self::default()
        }
    }

    pub fn is_selectable(&self) -> bool {
        matches!(
            self.status.as_str(),
            "available" | "estimated" | "live_check" | "rolling" | "cooldown"
        )
    }

    pub fn is_eligible(&self) -> bool {
        matches!(
            self.status.as_str(),
            "available" | "estimated" | "live_check" | "rolling"
        )
    }

    pub fn is_held(&self) -> bool {
        matches!(self.status.as_str(), "cooldown" | "pinned")
    }
}

#[derive(Debug, Serialize, Deserialize, Default)]
pub struct Probe {
    pub status: String,
    pub elapsed: f64,
    pub items: Vec<Item>,
    pub attempted: usize,
    pub up_to_date: usize,
    pub failed: usize,
    pub summary: Option<String>,
    pub notes: Vec<String>,
    pub error_output: String,
}

impl Probe {
    fn new(attempted: usize) -> Self {
        Self {
            attempted,
            status: "ok".into(),
            ..Self::default()
        }
    }

    fn failure(&mut self, t: &Target, old: &str, error: &str) {
        self.failed += 1;
        self.notes_error(&format!("{}: {error}", t.id));
        let mut item = Item::new(t, old, None, "failed");
        item.note = Some(
            error
                .lines()
                .next()
                .unwrap_or_default()
                .chars()
                .take(80)
                .collect(),
        );
        self.items.push(item);
    }

    fn notes_error(&mut self, msg: &str) {
        if !self.error_output.is_empty() {
            self.error_output.push('\n');
        }
        self.error_output.push_str(msg);
    }

    fn finish(&mut self, layer: Layer, start: Instant) {
        self.elapsed = elapsed(start);
        self.items.sort_by(|a, b| {
            (a.kind.as_deref() != Some("self"))
                .cmp(&(b.kind.as_deref() != Some("self")))
                .then_with(|| a.id.cmp(&b.id))
        });
        if self.failed > 0 && self.status != "error" {
            self.status = "warn".into();
            let action = if layer == Layer::Sheldon {
                "probe"
            } else {
                "lookup"
            };
            self.notes
                .push(format!("{} {layer} {action}(s) failed", self.failed));
        }
        let represented = self.items.iter().filter(|i| i.status == "failed").count();
        self.up_to_date = self
            .attempted
            .saturating_sub(self.items.len() + self.failed.saturating_sub(represented));
    }
}

type Versions = BTreeMap<String, String>;

#[derive(Debug, Serialize)]
pub struct Change {
    pub name: String,
    pub old: Option<String>,
    pub new: Option<String>,
    pub kind: &'static str,
    pub note: Option<String>,
}

#[derive(Debug, Serialize, Default)]
pub struct Outcome {
    pub layer: String,
    pub status: String,
    pub elapsed: f64,
    pub diff_available: bool,
    pub failed_keys: Vec<String>,
    pub summary: Option<String>,
    pub notes: Vec<String>,
    pub error_output: String,
    pub changes: Vec<Change>,
    #[serde(skip)]
    mutated: bool,
}

impl Outcome {
    fn new(layer: impl ToString) -> Self {
        Self {
            layer: layer.to_string(),
            status: "ok".into(),
            diff_available: true,
            ..Self::default()
        }
    }
    fn fail(&mut self, keys: impl Iterator<Item = String>, message: &str) {
        self.status = "error".into();
        self.failed_keys.extend(keys);
        if !self.error_output.is_empty() {
            self.error_output.push('\n');
        }
        self.error_output.push_str(message);
        self.mutated = true;
    }
    fn diff(&mut self, before: Option<&Versions>, after: Option<&Versions>) {
        let (Some(before), Some(after)) = (before, after) else {
            self.diff_available = false;
            self.mutated = true;
            let reason = if self.layer == "fetch" {
                "lock read failed"
            } else {
                "snapshot failed"
            };
            self.notes.push(format!(
                "{} version diff unavailable ({reason})",
                self.layer
            ));
            return;
        };
        for name in before.keys().chain(after.keys()).collect::<BTreeSet<_>>() {
            let old = before.get(name);
            let new = after.get(name);
            if old == new {
                continue;
            }
            let kind = if old.is_none() {
                "installed"
            } else if new.is_none() {
                "removed"
            } else {
                "updated"
            };
            self.changes.push(Change {
                name: name.clone(),
                old: old.cloned(),
                new: new.cloned(),
                kind,
                note: None,
            });
            self.mutated = true;
        }
    }
}

#[derive(Debug, Serialize)]
pub struct Issue {
    pub severity: String,
    pub message: String,
}

#[derive(Debug, Serialize, Default)]
pub struct Postflight {
    pub status: String,
    pub elapsed: f64,
    pub summary: Option<String>,
    pub notes: Vec<String>,
    pub issues: Vec<Issue>,
    pub error_output: String,
}

#[derive(Default, Serialize)]
pub struct Report {
    pub schema_version: u8,
    pub mode: &'static str,
    pub status: String,
    pub exit_code: i32,
    pub elapsed: f64,
    pub filter: Selection,
    pub proxy_warning: Option<String>,
    pub probes: BTreeMap<String, Probe>,
    pub results: Vec<Outcome>,
    pub reconcile: Option<Postflight>,
    pub doctor: Option<Postflight>,
    pub retry_command: Option<String>,
}

#[derive(Serialize)]
pub struct Changelog {
    pub key: String,
    pub title: String,
    pub body: String,
    pub url: String,
}
