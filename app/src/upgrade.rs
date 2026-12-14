//! Modern `dotfiles upgrade` CLI, `<2ms` compiled catalog loader, and Ratatui `Viewport::Inline` UI.

use std::collections::{BTreeMap, BTreeSet};
use std::env;
use std::fs;
use std::io::{self, BufRead, BufReader, IsTerminal, Write};
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use anyhow::Result;
use clap::Args;
use crossterm::event::{self, Event, KeyCode, KeyEventKind, KeyModifiers};
use crossterm::terminal::{disable_raw_mode, enable_raw_mode};
use ratatui::backend::CrosstermBackend;
use ratatui::layout::{Constraint, Direction, Layout};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, List, ListItem, ListState, Paragraph, Wrap};
use ratatui::{Terminal, TerminalOptions, Viewport};
use serde::Deserialize;

use crate::commands::exec_helper;
use crate::doctor::home_dir;
use crate::ui::Ui;

// --------------------------------------------------------------------------
// Compiled upgrade_catalog SSOT from ~/.config/dotfiles/reconcile.json

#[derive(Debug, Clone, Deserialize, Default)]
pub struct CompiledUpgradeTarget {
    pub layer: String,
    pub id: String,
    #[serde(default)]
    pub kind: String,
    #[serde(default)]
    pub requested: String,
    #[serde(default)]
    pub description: String,
}

#[derive(Debug, Clone, Deserialize, Default)]
pub struct CompiledUpgradeGroup {
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub members: Vec<String>,
}

#[derive(Debug, Clone, Deserialize, Default)]
pub struct CompiledUpgradeCatalog {
    #[serde(default)]
    pub schema_version: u32,
    #[serde(default)]
    pub targets: Vec<CompiledUpgradeTarget>,
    #[serde(default)]
    pub groups: BTreeMap<String, CompiledUpgradeGroup>,
}

#[derive(Debug, Deserialize)]
struct ReconcileCatalogEnvelope {
    #[serde(default)]
    upgrade_catalog: Option<CompiledUpgradeCatalog>,
}

fn reconcile_json_path() -> PathBuf {
    if let Ok(xdg) = env::var("XDG_CONFIG_HOME")
        && !xdg.trim().is_empty()
    {
        return PathBuf::from(xdg).join("dotfiles/reconcile.json");
    }
    home_dir().join(".config/dotfiles/reconcile.json")
}

/// Read the compiled 4-layer `upgrade_catalog` from `~/.config/dotfiles/reconcile.json` (<2 ms).
pub fn load_compiled_upgrade_catalog() -> Option<CompiledUpgradeCatalog> {
    let path = reconcile_json_path();
    let raw = fs::read_to_string(path).ok()?;
    parse_compiled_upgrade_catalog(&raw)
}

pub fn parse_compiled_upgrade_catalog(raw: &str) -> Option<CompiledUpgradeCatalog> {
    let env: ReconcileCatalogEnvelope = serde_json::from_str(raw).ok()?;
    let cat = env.upgrade_catalog?;
    if cat.schema_version != 1 {
        return None;
    }
    Some(cat)
}

/// Build Zsh `_describe` completion candidates (`token:description`) from the compiled catalog.
pub fn completion_candidates_from_catalog(cat: &CompiledUpgradeCatalog) -> Vec<(String, String)> {
    let mut entries: BTreeMap<String, String> = BTreeMap::new();

    for (gname, gspec) in &cat.groups {
        if gspec.members.is_empty() {
            continue;
        }
        let desc = if gspec.description.is_empty() {
            format!("Upgrade group @{gname}")
        } else {
            format!("{} ({})", gspec.description, gspec.members.len())
        };
        entries.insert(format!("@{gname}"), desc);
    }

    // Count id occurrences across layers to emit explicit `layer:id` disambiguators on collision
    let mut id_counts: BTreeMap<&str, usize> = BTreeMap::new();
    for t in &cat.targets {
        *id_counts.entry(t.id.as_str()).or_insert(0) += 1;
    }

    for t in &cat.targets {
        let base_desc = if t.description.is_empty() {
            format!("[{}] {}", t.layer, t.kind)
        } else {
            format!("[{}] {}", t.layer, t.description)
        };
        if id_counts.get(t.id.as_str()).copied().unwrap_or(0) > 1 {
            entries.insert(format!("{}:{}", t.layer, t.id), base_desc);
        } else {
            entries.entry(t.id.clone()).or_insert(base_desc);
        }
    }

    entries.into_iter().collect()
}

// --------------------------------------------------------------------------
// Typed `dotfiles upgrade` CLI arguments

#[derive(Args, Debug, Clone, Default)]
pub struct UpgradeArgs {
    /// Targets (`gh`, `kitty`, `layer:name`, `@group`). Omit to check all layers.
    #[arg(value_name = "TARGET")]
    pub targets: Vec<String>,

    /// Retry pending reconciliation without probing or upgrading packages
    #[arg(long, conflicts_with_all = [
        "targets", "only", "exclude", "interactive", "yes", "dry_run", "refresh",
        "check_rolling", "now", "no_doctor", "list_targets", "changelog"
    ])]
    pub recover: bool,

    /// Probe upstream versions and display plan without making changes
    #[arg(short = 'n', long = "dry-run")]
    pub dry_run: bool,

    /// Apply eligible updates without prompting (for automation)
    #[arg(short = 'y', long = "yes")]
    pub yes: bool,

    /// Open interactive multi-select picker before applying
    #[arg(
        short = 'i',
        long = "interactive",
        conflicts_with_all = ["yes", "dry_run", "json", "list_targets", "changelog"]
    )]
    pub interactive: bool,

    /// Bypass mise release-age cooldown for this run
    #[arg(long = "now")]
    pub now: bool,

    /// Limit to specific layers (comma-separated: mise,pixi,fetch,sheldon)
    #[arg(long = "only", value_name = "LAYERS")]
    pub only: Vec<String>,

    /// Exclude a target or @group (repeatable or comma-separated)
    #[arg(short = 'x', long = "exclude", value_name = "TARGET")]
    pub exclude: Vec<String>,

    /// Bypass short-lived probe cache and rescan upstream
    #[arg(long = "refresh")]
    pub refresh: bool,

    /// Include untracked rolling-URL/git items in default upgrade selection
    #[arg(long = "check-rolling")]
    pub check_rolling: bool,

    /// Show release notes or commit summary for one target and exit
    #[arg(long = "changelog", value_name = "TARGET")]
    pub changelog: Option<String>,

    /// List available targets and @groups and exit
    #[arg(long = "list-targets")]
    pub list_targets: bool,

    /// Emit single-document machine-readable JSON
    #[arg(long = "json", conflicts_with = "verbose")]
    pub json: bool,

    /// Stream raw backend command output
    #[arg(short = 'v', long = "verbose")]
    pub verbose: bool,

    /// Skip post-upgrade `dotfiles doctor` verification
    #[arg(long = "no-doctor")]
    pub no_doctor: bool,
}

impl UpgradeArgs {
    pub fn to_helper_args(&self, ndjson_protocol: bool) -> Vec<String> {
        let mut out = Vec::new();
        if self.recover {
            out.push("--recover".to_string());
        }
        if self.dry_run {
            out.push("--dry-run".to_string());
        }
        if self.yes {
            out.push("--yes".to_string());
        }
        if self.interactive && !ndjson_protocol {
            out.push("--interactive".to_string());
        }
        if self.now {
            out.push("--now".to_string());
        }
        for o in &self.only {
            out.push("--only".to_string());
            out.push(o.clone());
        }
        for x in &self.exclude {
            out.push("--exclude".to_string());
            out.push(x.clone());
        }
        if self.refresh {
            out.push("--refresh".to_string());
        }
        if self.check_rolling {
            out.push("--check-rolling".to_string());
        }
        if let Some(ch) = &self.changelog {
            out.push("--changelog".to_string());
            out.push(ch.clone());
        }
        if self.list_targets {
            out.push("--list-targets".to_string());
        }
        if self.json {
            out.push("--json".to_string());
        }
        if self.verbose {
            out.push("--verbose".to_string());
        }
        if self.no_doctor {
            out.push("--no-doctor".to_string());
        }
        if ndjson_protocol {
            out.push("--protocol".to_string());
            out.push("ndjson".to_string());
        }
        if !self.targets.is_empty() {
            // Preserve the option/positional boundary so e.g. `dotfiles upgrade -- --yes`
            // can never be reinterpreted by the Python helper as an auto-approval flag.
            out.push("--".to_string());
            out.extend(self.targets.iter().cloned());
        }
        out
    }
}

enum BridgeMsg {
    Event(EngineEvent),
    DecodeError(String),
}

// --------------------------------------------------------------------------
// NDJSON wire types (Plane 2 Python engine <-> Plane 3 Ratatui Viewport::Inline)

#[derive(Debug, Clone, Deserialize)]
pub struct PlanItemDto {
    pub key: String,
    pub layer: String,
    pub id: String,
    #[serde(default)]
    pub old: Option<String>,
    #[serde(default)]
    pub new: Option<String>,
    #[serde(default)]
    pub status: String,
    #[serde(default)]
    pub bump: Option<String>,
    #[serde(default)]
    pub size_bytes: Option<u64>,
    #[serde(default)]
    pub published_at: Option<String>,
    #[serde(default)]
    pub release_url: Option<String>,
    #[serde(default)]
    pub note: Option<String>,
    #[serde(default)]
    pub default_selected: bool,
}

impl PlanItemDto {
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

#[derive(Debug, Clone, Deserialize, Default)]
struct ProbeSummaryDto {
    #[serde(default)]
    status: String,
    #[serde(default)]
    elapsed: f64,
    #[serde(default)]
    up_to_date: usize,
    #[serde(default)]
    summary: Option<String>,
    #[serde(default)]
    error_output: String,
}

#[derive(Debug, Clone, Deserialize, Default)]
struct ChangeDto {
    #[serde(default)]
    name: String,
    #[serde(default)]
    old: Option<String>,
    #[serde(default)]
    new: Option<String>,
}

#[derive(Debug, Clone, Deserialize, Default)]
struct IssueDto {
    #[serde(default)]
    severity: String,
    #[serde(default)]
    message: String,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(tag = "event")]
enum EngineEvent {
    #[serde(rename = "phase")]
    Phase {
        #[serde(default)]
        layers: Vec<String>,
    },
    #[serde(rename = "probe_progress")]
    ProbeProgress {
        layer: String,
        #[serde(default)]
        detail: String,
    },
    #[serde(rename = "probe_done")]
    ProbeDone {
        layer: String,
        #[serde(default)]
        status: String,
    },
    #[serde(rename = "plan_ready")]
    PlanReady {
        #[serde(default)]
        layers: Vec<String>,
        #[serde(default)]
        targets: Vec<String>,
        #[serde(default)]
        excludes: Vec<String>,
        #[serde(default)]
        notices: Vec<String>,
        #[serde(default)]
        proxy_warning: Option<String>,
        #[serde(default)]
        cache_age: Option<f64>,
        #[serde(default)]
        probes: BTreeMap<String, ProbeSummaryDto>,
        #[serde(default)]
        items: Vec<PlanItemDto>,
    },
    #[serde(rename = "changelog_result")]
    ChangelogResult {
        key: String,
        #[serde(default)]
        title: String,
        #[serde(default)]
        body: String,
        #[serde(default)]
        url: String,
    },
    #[serde(rename = "apply_start")]
    ApplyStart { layer: String },
    #[serde(rename = "layer_progress")]
    LayerProgress {
        layer: String,
        #[serde(default)]
        detail: String,
    },
    #[serde(rename = "layer_done")]
    LayerDone {
        layer: String,
        #[serde(default)]
        status: String,
        #[serde(default)]
        elapsed: f64,
        #[serde(default)]
        changes: Vec<ChangeDto>,
        #[serde(default)]
        notes: Vec<String>,
        #[serde(default)]
        error_output: String,
    },
    #[serde(rename = "postflight_done")]
    PostflightDone {
        layer: String,
        #[serde(default)]
        status: String,
        #[serde(default)]
        elapsed: f64,
        #[serde(default)]
        summary: Option<String>,
        #[serde(default)]
        notes: Vec<String>,
        #[serde(default)]
        issues: Vec<IssueDto>,
        #[serde(default)]
        error_output: String,
    },
    #[serde(rename = "finished")]
    Finished {
        #[serde(default)]
        exit_code: i32,
        #[serde(default)]
        elapsed: f64,
        #[serde(default)]
        retry_command: Option<String>,
    },
    #[serde(rename = "error")]
    Error {
        #[serde(default)]
        message: String,
    },
}

// --------------------------------------------------------------------------
// Inline Picker state (pure, unit-testable, Ratatui Viewport::Inline rendered)

#[derive(Debug, Clone)]
pub struct PickerState {
    pub items: Vec<PlanItemDto>,
    pub selected: BTreeSet<String>,
    pub filter: String,
    pub filter_active: bool,
    pub cursor: usize,
    pub show_changelog: bool,
    pub changelogs: BTreeMap<String, (String, String, String)>,
    pub loading_changelog: Option<String>,
    pub changelog_scroll: u16,
}

impl PickerState {
    pub fn new(items: Vec<PlanItemDto>) -> Self {
        let mut selected = BTreeSet::new();
        for it in &items {
            if it.default_selected && it.is_selectable() {
                selected.insert(it.key.clone());
            }
        }
        Self {
            items,
            selected,
            filter: String::new(),
            filter_active: false,
            cursor: 0,
            show_changelog: false,
            changelogs: BTreeMap::new(),
            loading_changelog: None,
            changelog_scroll: 0,
        }
    }

    pub fn visible_indices(&self) -> Vec<usize> {
        let q = self.filter.trim().to_ascii_lowercase();
        self.items
            .iter()
            .enumerate()
            .filter(|(_, it)| {
                if q.is_empty() {
                    return true;
                }
                it.key.to_ascii_lowercase().contains(&q)
                    || it.status.to_ascii_lowercase().contains(&q)
                    || it
                        .note
                        .as_deref()
                        .is_some_and(|n| n.to_ascii_lowercase().contains(&q))
            })
            .map(|(idx, _)| idx)
            .collect()
    }

    pub fn clamp_cursor(&mut self) {
        let len = self.visible_indices().len();
        if len == 0 {
            self.cursor = 0;
        } else if self.cursor >= len {
            self.cursor = len - 1;
        }
    }

    pub fn current_item(&self) -> Option<&PlanItemDto> {
        let vis = self.visible_indices();
        vis.get(self.cursor).and_then(|&idx| self.items.get(idx))
    }

    pub fn move_cursor(&mut self, delta: isize) {
        let len = self.visible_indices().len();
        if len == 0 {
            self.cursor = 0;
            return;
        }
        let next = (self.cursor as isize + delta).clamp(0, (len - 1) as isize) as usize;
        if next != self.cursor {
            self.cursor = next;
            self.changelog_scroll = 0;
        }
    }

    pub fn toggle_current(&mut self) {
        if let Some(it) = self.current_item().cloned()
            && it.is_selectable()
            && !self.selected.remove(&it.key)
        {
            self.selected.insert(it.key);
        }
    }

    /// Toggle all eligible items (NEVER touches cooldown, pinned, or failed items!).
    pub fn toggle_all_eligible(&mut self) {
        let eligible_keys: Vec<String> = self
            .items
            .iter()
            .filter(|it| it.is_eligible())
            .map(|it| it.key.clone())
            .collect();
        let all_on = !eligible_keys.is_empty()
            && eligible_keys.iter().all(|k| self.selected.contains(k));
        if all_on {
            for k in eligible_keys {
                self.selected.remove(&k);
            }
        } else {
            for k in eligible_keys {
                self.selected.insert(k);
            }
        }
    }

    /// Toggle eligible items in the currently focused layer (NEVER touches held items!).
    pub fn toggle_current_layer_eligible(&mut self) {
        let Some(layer) = self.current_item().map(|it| it.layer.clone()) else {
            return;
        };
        let layer_keys: Vec<String> = self
            .items
            .iter()
            .filter(|it| it.layer == layer && it.is_eligible())
            .map(|it| it.key.clone())
            .collect();
        let all_on = !layer_keys.is_empty() && layer_keys.iter().all(|k| self.selected.contains(k));
        if all_on {
            for k in layer_keys {
                self.selected.remove(&k);
            }
        } else {
            for k in layer_keys {
                self.selected.insert(k);
            }
        }
    }

    /// Explicitly toggle all cooldown-held items.
    pub fn toggle_cooldown(&mut self) {
        let cd_keys: Vec<String> = self
            .items
            .iter()
            .filter(|it| it.status == "cooldown")
            .map(|it| it.key.clone())
            .collect();
        let all_on = !cd_keys.is_empty() && cd_keys.iter().all(|k| self.selected.contains(k));
        if all_on {
            for k in cd_keys {
                self.selected.remove(&k);
            }
        } else {
            for k in cd_keys {
                self.selected.insert(k);
            }
        }
    }

    pub fn selected_keys_ordered(&self) -> Vec<String> {
        self.items
            .iter()
            .filter(|it| self.selected.contains(&it.key))
            .map(|it| it.key.clone())
            .collect()
    }
}

// --------------------------------------------------------------------------
// Helpers for formatting, OSC-8 links, and Ratatui Viewport::Inline rendering

fn format_bytes(b: u64) -> String {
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

fn format_dur(secs: f64) -> String {
    if secs < 1.0 {
        format!("{}ms", (secs * 1000.0) as u64)
    } else if secs < 60.0 {
        format!("{secs:.1}s")
    } else {
        let total = secs as u64;
        format!("{}m{:02}s", total / 60, total % 60)
    }
}

fn osc8(url: &str, label: &str, enabled: bool) -> String {
    if !enabled || url.is_empty() {
        label.to_string()
    } else {
        format!("\x1b]8;;{url}\x1b\\{label}\x1b]8;;\x1b\\")
    }
}

struct PlanView<'a> {
    layers: &'a [String],
    targets: &'a [String],
    excludes: &'a [String],
    notices: &'a [String],
    proxy_warning: Option<&'a str>,
    cache_age: Option<f64>,
    probes: &'a BTreeMap<String, ProbeSummaryDto>,
    items: &'a [PlanItemDto],
    dry_run: bool,
}

fn print_plan_to_scrollback(u: &Ui, plan: &PlanView<'_>) {
    let layers = plan.layers;
    let targets = plan.targets;
    let excludes = plan.excludes;
    let notices = plan.notices;
    let proxy_warning = plan.proxy_warning;
    let cache_age = plan.cache_age;
    let probes = plan.probes;
    let items = plan.items;
    let dry_run = plan.dry_run;
    let links_ok = u.color && env::var("DOTFILES_HYPERLINKS").as_deref() != Ok("0");
    let mut scope_parts = Vec::new();
    if targets.is_empty() {
        scope_parts.push(layers.join(", "));
    } else {
        scope_parts.push(targets.join(" "));
    }
    if !excludes.is_empty() {
        scope_parts.push(format!("excluding {}", excludes.join(", ")));
    }
    let mode_tag = if dry_run { " (dry-run)" } else { "" };
    let cache_tag = cache_age
        .map(|a| format!("  {}", u.dim(&format!("(cached {}s ago; --refresh to rescan)", a as u64))))
        .unwrap_or_default();

    println!(
        "\n  {} {}  {}{}",
        u.cyan(u.glyphs.brand),
        u.bold(&format!("dotfiles upgrade{mode_tag}")),
        u.dim(&scope_parts.join(" · ")),
        cache_tag
    );
    for n in notices {
        println!("  {}", u.dim(n));
    }
    if let Some(warn) = proxy_warning {
        println!("  {}", u.yellow(&format!("{} {warn}", u.glyphs.warn)));
    }

    let selected: Vec<&PlanItemDto> = items
        .iter()
        .filter(|it| it.status != "failed" && !it.is_held() && it.default_selected)
        .collect();
    let optional: Vec<&PlanItemDto> = items
        .iter()
        .filter(|it| it.status != "failed" && !it.is_held() && !it.default_selected)
        .collect();
    let held: Vec<&PlanItemDto> = items.iter().filter(|it| it.is_held()).collect();
    let failed: Vec<&PlanItemDto> = items.iter().filter(|it| it.status == "failed").collect();
    let total_up_to_date: usize = probes.values().map(|p| p.up_to_date).sum();

    if !selected.is_empty() {
        println!();
        for layer in layers {
            let layer_items: Vec<&PlanItemDto> =
                selected.iter().copied().filter(|it| &it.layer == layer).collect();
            if layer_items.is_empty() {
                continue;
            }
            let elapsed = probes.get(layer).map(|p| p.elapsed).unwrap_or(0.0);
            println!(
                "  {}  {}",
                u.cyan(&u.bold(layer)),
                u.dim(&format!(
                    "{} upgrade(s)  ({})",
                    layer_items.len(),
                    format_dur(elapsed)
                ))
            );
            let name_w = layer_items.iter().map(|it| it.id.len()).max().unwrap_or(0);
            let old_w = layer_items
                .iter()
                .map(|it| it.old.as_deref().unwrap_or("-").len())
                .max()
                .unwrap_or(1);
            for it in layer_items {
                let old_v = it.old.as_deref().unwrap_or("-");
                let new_v = it.new.as_deref().unwrap_or("-");
                let linked_new = match it.release_url.as_deref() {
                    Some(url) => osc8(url, new_v, links_ok),
                    None => new_v.to_string(),
                };
                let badge = match it.bump.as_deref().unwrap_or("") {
                    "major" => u.red("[major]"),
                    "minor" => u.yellow("[minor]"),
                    "patch" => u.green("[patch]"),
                    "git" => u.cyan("[git]"),
                    "new" | "pre" => u.cyan(&format!("[{}]", it.bump.as_deref().unwrap_or(""))),
                    "" => String::new(),
                    other => u.dim(&format!("[{other}]")),
                };
                let mut extras = Vec::new();
                if let Some(sz) = it.size_bytes
                    && sz > 0
                {
                    extras.push(format_bytes(sz));
                }
                if let Some(pub_at) = it.published_at.as_deref()
                    && pub_at.len() >= 10
                {
                    extras.push(pub_at[..10].to_string());
                }
                if let Some(note) = it.note.as_deref()
                    && !note.is_empty()
                {
                    extras.push(note.to_string());
                }
                let extra_s = if extras.is_empty() {
                    String::new()
                } else {
                    format!("  {}", u.dim(&extras.join(" · ")))
                };
                println!(
                    "    {}  {} {} {}  {}{}",
                    u.bold(&format!("{:<width$}", it.id, width = name_w)),
                    u.dim(&format!("{old_v:<old_w$}")),
                    u.dim(u.glyphs.step),
                    u.cyan(&linked_new),
                    badge,
                    extra_s
                );
            }
        }
    } else {
        let checked_note = if total_up_to_date > 0 {
            format!("  {}", u.dim(&format!("({total_up_to_date} checked)")))
        } else {
            String::new()
        };
        println!(
            "\n  {} {}{}",
            u.green(u.glyphs.ok),
            u.green(&u.bold("Everything is up to date")),
            checked_note
        );
    }

    if !optional.is_empty() {
        println!(
            "\n  {}",
            u.dim("Rolling / optional (not auto-selected; press 's' or pass --check-rolling):")
        );
        for it in optional {
            let note = it.note.as_deref().unwrap_or("");
            println!(
                "    {}  {}  {}",
                u.dim(&it.key),
                u.dim(it.old.as_deref().unwrap_or("-")),
                u.dim(note)
            );
        }
    }

    if !held.is_empty() {
        println!("\n  {}", u.yellow("Held back (cooldown / pinned):"));
        for it in &held {
            let note = it.note.as_deref().unwrap_or("");
            println!(
                "    {}  {} {} {}  {}",
                u.yellow(&it.key),
                u.dim(it.old.as_deref().unwrap_or("-")),
                u.dim(u.glyphs.step),
                u.cyan(it.new.as_deref().unwrap_or("-")),
                u.dim(note)
            );
        }
    }

    let has_layer_err = probes.values().any(|p| p.status == "error");
    if has_layer_err || !failed.is_empty() {
        println!("\n  {}", u.red("Probe warnings / failures:"));
        for (layer, p) in probes {
            if p.status == "error" {
                println!(
                    "    {} {}",
                    u.red(&format!("{} {layer}:", u.glyphs.err)),
                    p.summary.as_deref().unwrap_or("probe failed")
                );
                if let Some(first) = p.error_output.lines().next()
                    && !first.is_empty()
                {
                    println!("      {}", u.dim(first));
                }
            }
        }
        for it in failed {
            println!(
                "    {} {}",
                u.yellow(&format!("{} {}:", u.glyphs.warn, it.key)),
                it.note.as_deref().unwrap_or("probe failed")
            );
        }
    }

    let known_bytes: u64 = selected.iter().filter_map(|it| it.size_bytes).sum();
    let mut bits = Vec::new();
    if !selected.is_empty() {
        bits.push(format!("{} to upgrade", selected.len()));
    }
    if known_bytes > 0 {
        bits.push(format!("~{} known download", format_bytes(known_bytes)));
    }
    if !held.is_empty() {
        bits.push(format!("{} held back", held.len()));
    }
    if total_up_to_date > 0 {
        bits.push(format!("{total_up_to_date} up to date"));
    }
    if !bits.is_empty() {
        println!("\n  {}", u.dim(&format!("Summary: {}", bits.join(" · "))));
    }
}

struct RawModeGuard;
impl RawModeGuard {
    fn enter() -> Result<Self> {
        enable_raw_mode()?;
        Ok(Self)
    }
}
impl Drop for RawModeGuard {
    fn drop(&mut self) {
        let _ = disable_raw_mode();
    }
}

struct AltScreenGuard(bool);
impl Drop for AltScreenGuard {
    fn drop(&mut self) {
        if self.0 {
            let mut out = io::stdout();
            let _ = crossterm::execute!(out, crossterm::terminal::LeaveAlternateScreen);
        }
    }
}

enum PickerOutcome {
    Apply(Vec<String>),
    Cancelled,
    ProtocolError(String),
}

/// Interactive Ratatui `Viewport::Inline` multi-select picker with fuzzy filter & live changelog drawer.
fn run_inline_picker(
    items: Vec<PlanItemDto>,
    child_stdin: &mut impl Write,
    rx: &mpsc::Receiver<BridgeMsg>,
) -> Result<PickerOutcome> {
    let mut state = PickerState::new(items);
    let height: u16 = ((state.items.len() + 6).clamp(10, 22)) as u16;
    let _raw_guard = RawModeGuard::enter()?;
    let mut alt_guard = AltScreenGuard(false);
    let mut terminal = match Terminal::with_options(
        CrosstermBackend::new(io::stdout()),
        TerminalOptions {
            viewport: Viewport::Inline(height),
        },
    ) {
        Ok(t) => t,
        Err(_) => {
            // Exotic terminal / non-DSR PTY fallback: cleanly use alternate screen (RAII guarded)
            let mut out = io::stdout();
            crossterm::execute!(out, crossterm::terminal::EnterAlternateScreen)?;
            alt_guard.0 = true;
            Terminal::new(CrosstermBackend::new(out))?
        }
    };

    let mut list_state = ListState::default();
    let mut outcome = PickerOutcome::Cancelled;

    'picker: loop {
        // Drain any pending engine messages; immediately abort picker on protocol error or helper disconnect!
        loop {
            match rx.try_recv() {
                Ok(BridgeMsg::Event(EngineEvent::ChangelogResult {
                    key,
                    title,
                    body,
                    url,
                })) => {
                    if state.loading_changelog.as_deref() == Some(key.as_str()) {
                        state.loading_changelog = None;
                    }
                    state.changelogs.insert(key, (title, body, url));
                }
                Ok(BridgeMsg::Event(EngineEvent::Error { message })) => {
                    outcome = PickerOutcome::ProtocolError(message);
                    break 'picker;
                }
                Ok(BridgeMsg::Event(EngineEvent::Finished { exit_code, .. })) => {
                    outcome = PickerOutcome::ProtocolError(format!(
                        "upgrade helper exited unexpectedly while picker was open (exit {exit_code})"
                    ));
                    break 'picker;
                }
                Ok(BridgeMsg::Event(_)) => {}
                Ok(BridgeMsg::DecodeError(msg)) => {
                    outcome = PickerOutcome::ProtocolError(msg);
                    break 'picker;
                }
                Err(mpsc::TryRecvError::Empty) => break,
                Err(mpsc::TryRecvError::Disconnected) => {
                    outcome = PickerOutcome::ProtocolError(
                        "upgrade helper disconnected unexpectedly while picker was open"
                            .to_string(),
                    );
                    break 'picker;
                }
            }
        }

        // If changelog drawer is open for current item and not fetched yet, request it
        if state.show_changelog
            && let Some(cur) = state.current_item()
            && !state.changelogs.contains_key(&cur.key)
            && state.loading_changelog.as_deref() != Some(cur.key.as_str())
        {
            let req = serde_json::json!({"cmd": "changelog", "key": cur.key});
            let _ = writeln!(child_stdin, "{req}");
            let _ = child_stdin.flush();
            state.loading_changelog = Some(cur.key.clone());
        }

        state.clamp_cursor();
        let vis = state.visible_indices();
        list_state.select(if vis.is_empty() {
            None
        } else {
            Some(state.cursor)
        });

        terminal.draw(|frame| {
            let area = frame.area();
            let vchunks = Layout::default()
                .direction(Direction::Vertical)
                .constraints([
                    Constraint::Length(1),
                    Constraint::Min(3),
                    Constraint::Length(1),
                ])
                .split(area);

            // Header bar
            let sel_count = state.selected.len();
            let cd_selected = state
                .items
                .iter()
                .filter(|it| it.status == "cooldown" && state.selected.contains(&it.key))
                .count();
            let mut hdr_spans = vec![
                Span::styled(
                    " ◆ Select upgrades ",
                    Style::default()
                        .fg(Color::Cyan)
                        .add_modifier(Modifier::BOLD),
                ),
                Span::styled(
                    format!(" ({sel_count} selected"),
                    Style::default().fg(Color::DarkGray),
                ),
            ];
            if cd_selected > 0 {
                hdr_spans.push(Span::styled(
                    format!(", {cd_selected} cooldown"),
                    Style::default().fg(Color::Yellow),
                ));
            }
            hdr_spans.push(Span::styled(")", Style::default().fg(Color::DarkGray)));
            if state.filter_active || !state.filter.is_empty() {
                hdr_spans.push(Span::styled(
                    format!(
                        "   /{}{}",
                        state.filter,
                        if state.filter_active { "▏" } else { "" }
                    ),
                    Style::default().fg(Color::Cyan),
                ));
            }
            frame.render_widget(Paragraph::new(Line::from(hdr_spans)), vchunks[0]);

            // Main content: list alone OR list + changelog drawer side-by-side
            let main_chunks = if state.show_changelog && vchunks[1].width >= 76 {
                Layout::default()
                    .direction(Direction::Horizontal)
                    .constraints([Constraint::Percentage(52), Constraint::Percentage(48)])
                    .split(vchunks[1])
            } else {
                Layout::default()
                    .direction(Direction::Horizontal)
                    .constraints([Constraint::Percentage(100)])
                    .split(vchunks[1])
            };

            let rows: Vec<ListItem> = if vis.is_empty() {
                vec![ListItem::new(Line::from(Span::styled(
                    "  No matching items.",
                    Style::default().fg(Color::DarkGray),
                )))]
            } else {
                vis.iter()
                    .map(|&idx| {
                        let it = &state.items[idx];
                        let is_sel = state.selected.contains(&it.key);
                        let (mark, mark_col) = if !it.is_selectable() {
                            ("⊘", Color::DarkGray)
                        } else if is_sel {
                            ("☑", Color::Green)
                        } else {
                            ("☐", Color::DarkGray)
                        };
                        let layer_col = match it.layer.as_str() {
                            "mise" => Color::Cyan,
                            "pixi" => Color::Magenta,
                            "fetch" => Color::Blue,
                            _ => Color::Green,
                        };
                        let status_tag = match it.status.as_str() {
                            "cooldown" => Span::styled(" [cooldown]", Style::default().fg(Color::Yellow)),
                            "pinned" => Span::styled(" [pinned]", Style::default().fg(Color::Yellow)),
                            "rolling" => Span::styled(" [rolling]", Style::default().fg(Color::Blue)),
                            "estimated" => Span::styled(" [est]", Style::default().fg(Color::DarkGray)),
                            "failed" => Span::styled(" [failed]", Style::default().fg(Color::Red)),
                            _ => Span::raw(""),
                        };
                        ListItem::new(Line::from(vec![
                            Span::styled(format!(" {mark} "), Style::default().fg(mark_col)),
                            Span::styled(format!("{:<8}", it.layer), Style::default().fg(layer_col)),
                            Span::styled(
                                format!("{:<22}", it.id),
                                Style::default()
                                    .fg(if it.is_selectable() {
                                        Color::Reset
                                    } else {
                                        Color::DarkGray
                                    })
                                    .add_modifier(if is_sel { Modifier::BOLD } else { Modifier::empty() }),
                            ),
                            Span::styled(
                                format!(
                                    "{} → {}",
                                    it.old.as_deref().unwrap_or("-"),
                                    it.new.as_deref().unwrap_or("-")
                                ),
                                Style::default().fg(Color::DarkGray),
                            ),
                            status_tag,
                        ]))
                    })
                    .collect()
            };

            let list = List::new(rows)
                .block(Block::default().borders(Borders::TOP | Borders::BOTTOM))
                .highlight_style(
                    Style::default()
                        .bg(Color::DarkGray)
                        .fg(Color::White)
                        .add_modifier(Modifier::BOLD),
                );
            frame.render_stateful_widget(list, main_chunks[0], &mut list_state);

            if main_chunks.len() > 1 {
                let (title, body) = if let Some(cur) = state.current_item() {
                    if let Some((t, b, _)) = state.changelogs.get(&cur.key) {
                        (t.as_str(), b.as_str())
                    } else {
                        (cur.key.as_str(), "Loading changelog / metadata...")
                    }
                } else {
                    ("Details", "No item selected.")
                };
                let para = Paragraph::new(body)
                    .block(
                        Block::default()
                            .title(format!(" {title} "))
                            .borders(Borders::ALL),
                    )
                    .wrap(Wrap { trim: false })
                    .scroll((state.changelog_scroll, 0));
                frame.render_widget(para, main_chunks[1]);
            }

            // Footer hints
            let footer = if state.filter_active {
                " Type to filter · Enter/Esc finish filter · Backspace delete"
            } else {
                " Space toggle · a eligible · l layer · c cooldown · d details · / filter · Enter apply · q cancel"
            };
            frame.render_widget(
                Paragraph::new(Line::from(Span::styled(
                    footer,
                    Style::default().fg(Color::DarkGray),
                ))),
                vchunks[2],
            );
        })?;

        if event::poll(Duration::from_millis(60))?
            && let Event::Key(key) = event::read()?
            && key.kind == KeyEventKind::Press
        {
            if key.modifiers.contains(KeyModifiers::CONTROL) && key.code == KeyCode::Char('c') {
                break;
            }
            if state.filter_active {
                match key.code {
                    KeyCode::Esc | KeyCode::Enter => state.filter_active = false,
                    KeyCode::Backspace => {
                        state.filter.pop();
                        state.cursor = 0;
                    }
                    KeyCode::Char(c) => {
                        state.filter.push(c);
                        state.cursor = 0;
                    }
                    _ => {}
                }
                continue;
            }
            match key.code {
                KeyCode::Char('q') => break,
                KeyCode::Esc => {
                    if !state.filter.is_empty() {
                        state.filter.clear();
                        state.cursor = 0;
                    } else {
                        break;
                    }
                }
                KeyCode::Enter => {
                    outcome = PickerOutcome::Apply(state.selected_keys_ordered());
                    break 'picker;
                }
                KeyCode::Down | KeyCode::Char('j') => state.move_cursor(1),
                KeyCode::Up | KeyCode::Char('k') => state.move_cursor(-1),
                KeyCode::PageDown => state.move_cursor(8),
                KeyCode::PageUp => state.move_cursor(-8),
                KeyCode::Home => {
                    state.cursor = 0;
                    state.changelog_scroll = 0;
                }
                KeyCode::End => {
                    let len = state.visible_indices().len();
                    if len > 0 {
                        state.cursor = len - 1;
                    }
                }
                KeyCode::Char(' ') | KeyCode::Char('x') => state.toggle_current(),
                KeyCode::Char('a') => state.toggle_all_eligible(),
                KeyCode::Char('l') => state.toggle_current_layer_eligible(),
                KeyCode::Char('c') => state.toggle_cooldown(),
                KeyCode::Char('d') | KeyCode::Tab => {
                    state.show_changelog = !state.show_changelog;
                    state.changelog_scroll = 0;
                }
                KeyCode::Char('J') if state.show_changelog => {
                    state.changelog_scroll = state.changelog_scroll.saturating_add(3);
                }
                KeyCode::Char('K') if state.show_changelog => {
                    state.changelog_scroll = state.changelog_scroll.saturating_sub(3);
                }
                KeyCode::Char('/') => state.filter_active = true,
                _ => {}
            }
        }
    }

    terminal.clear()?;
    drop(terminal);
    drop(alt_guard);
    Ok(outcome)
}

fn prompt_apt_confirm(u: &Ui, selectable_count: usize, has_held_selectable: bool) -> &'static str {
    let hint = if selectable_count > 0 {
        "[Y/n/s/q]"
    } else if has_held_selectable {
        "[s/q]"
    } else {
        "[n/q]"
    };
    let mut line = String::new();
    loop {
        print!("\n  {} {} ", u.bold("Proceed with upgrade?"), u.dim(hint));
        let _ = io::stdout().flush();
        line.clear();
        match io::stdin().read_line(&mut line) {
            Ok(0) | Err(_) => return "no",
            Ok(_) => {
                let ans = line.trim().to_ascii_lowercase();
                if ans.is_empty() {
                    return if selectable_count > 0 { "yes" } else { "no" };
                }
                match ans.as_str() {
                    "y" | "yes" => return if selectable_count > 0 { "yes" } else { "no" },
                    "s" | "select" => return "select",
                    "n" | "no" | "q" | "quit" => return "no",
                    _ => println!("  Please enter y (apply), s (select items), or n/q (cancel)."),
                }
            }
        }
    }
}

/// Execute `dotfiles upgrade`, using Ratatui `Viewport::Inline` on interactive TTYs.
pub fn cmd_upgrade(args: UpgradeArgs) -> Result<i32> {
    let helper = home_dir().join(".local/libexec/dotfiles/upgrade-toolchain.py");

    // Non-TTY, JSON, verbose, --list-targets, --changelog, or missing helper: delegate directly
    let interactive_tty = io::stdout().is_terminal() && io::stdin().is_terminal();
    let use_inline_ui = interactive_tty
        && helper.is_file()
        && !args.json
        && !args.verbose
        && !args.list_targets
        && !args.recover
        && args.changelog.is_none();

    if !use_inline_ui {
        return exec_helper("upgrade-toolchain.py", &args.to_helper_args(false));
    }

    // Spawn the Python engine in single-process bidirectional NDJSON mode
    let helper_args = args.to_helper_args(true);
    let mut child = Command::new(&helper)
        .args(&helper_args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;

    let mut child_stdin = Some(child.stdin.take().expect("piped stdin"));
    let child_stdout = child.stdout.take().expect("piped stdout");
    let child_stderr = child.stderr.take().expect("piped stderr");

    // Forward stderr live while also recording snippets to detect legacy helpers lacking `--protocol`
    let stderr_handle = thread::spawn(move || {
        let mut collected = String::new();
        let reader = BufReader::new(child_stderr);
        for line in reader.lines().map_while(Result::ok) {
            eprintln!("{line}");
            if collected.len() < 4096 {
                collected.push_str(&line);
                collected.push('\n');
            }
        }
        collected
    });

    let (tx, rx) = mpsc::channel::<BridgeMsg>();
    thread::spawn(move || {
        let reader = BufReader::new(child_stdout);
        for raw_line in reader.lines().map_while(Result::ok) {
            let trimmed = raw_line.trim();
            if trimmed.is_empty() {
                continue;
            }
            let msg = match serde_json::from_str::<EngineEvent>(trimmed) {
                Ok(ev) => BridgeMsg::Event(ev),
                Err(err) => BridgeMsg::DecodeError(format!("protocol decode error: {err}")),
            };
            if tx.send(msg).is_err() {
                break;
            }
        }
    });

    let u = Ui::stdout();
    let spinner = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];
    let mut frame_idx: usize = 0;
    let mut layer_status: BTreeMap<String, (String, String)> = BTreeMap::new();
    let mut layer_order: Vec<String> = Vec::new();
    let mut plan_payload = None;
    let mut saw_any_event = false;
    let mut protocol_error: Option<String> = None;
    let mut last_draw = Instant::now();

    // Phase 1: Live inline scanning progress line until `plan_ready` arrives
    loop {
        match rx.recv_timeout(Duration::from_millis(80)) {
            Ok(BridgeMsg::Event(EngineEvent::Phase { layers })) => {
                saw_any_event = true;
                layer_order = layers;
                for l in &layer_order {
                    layer_status.insert(l.clone(), ("scanning".to_string(), String::new()));
                }
            }
            Ok(BridgeMsg::Event(EngineEvent::ProbeProgress { layer, detail })) => {
                saw_any_event = true;
                layer_status.insert(layer, ("scanning".to_string(), detail));
            }
            Ok(BridgeMsg::Event(EngineEvent::ProbeDone { layer, status })) => {
                saw_any_event = true;
                layer_status.insert(layer, (status, String::new()));
            }
            Ok(BridgeMsg::Event(ev @ EngineEvent::PlanReady { .. })) => {
                saw_any_event = true;
                plan_payload = Some(ev);
                break;
            }
            Ok(BridgeMsg::Event(EngineEvent::Error { message })) => {
                saw_any_event = true;
                print!("\r\x1b[2K");
                eprintln!("  {} {message}", u.red(u.glyphs.err));
            }
            Ok(BridgeMsg::Event(EngineEvent::Finished { exit_code, .. })) => {
                print!("\r\x1b[2K");
                let _ = io::stdout().flush();
                drop(child_stdin.take());
                let status = child.wait()?;
                let _ = stderr_handle.join();
                let child_code = status.code().unwrap_or(1);
                return Ok(if exit_code != 0 { exit_code } else { child_code });
            }
            Ok(BridgeMsg::Event(_)) => {
                saw_any_event = true;
            }
            Ok(BridgeMsg::DecodeError(msg)) => {
                protocol_error = Some(msg);
                break;
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
        }

        if last_draw.elapsed() >= Duration::from_millis(75) && !layer_order.is_empty() {
            let sp = spinner[frame_idx % spinner.len()];
            frame_idx = frame_idx.wrapping_add(1);
            let mut segs = Vec::new();
            for l in &layer_order {
                let (st, det) = layer_status
                    .get(l)
                    .cloned()
                    .unwrap_or_else(|| ("scanning".to_string(), String::new()));
                let seg = match st.as_str() {
                    "scanning" => {
                        let short: String = det.chars().take(18).collect();
                        if short.is_empty() {
                            format!("{} {l}", u.cyan(sp))
                        } else {
                            format!("{} {l} {}", u.cyan(sp), u.dim(&short))
                        }
                    }
                    "ok" => format!("{} {l}", u.green(u.glyphs.ok)),
                    "warn" => format!("{} {l}", u.yellow(u.glyphs.warn)),
                    "skipped" => u.dim(&format!("○ {l}")),
                    _ => format!("{} {l}", u.red(u.glyphs.err)),
                };
                segs.push(seg);
            }
            print!("\r\x1b[2K  {}", segs.join("   "));
            let _ = io::stdout().flush();
            last_draw = Instant::now();
        }
    }
    print!("\r\x1b[2K");
    let _ = io::stdout().flush();

    if let Some(err_msg) = protocol_error {
        drop(child_stdin.take());
        let _ = child.wait();
        let _ = stderr_handle.join();
        eprintln!("  {} {err_msg}", u.red(u.glyphs.err));
        return Ok(1);
    }

    let Some(EngineEvent::PlanReady {
        layers,
        targets,
        excludes,
        notices,
        proxy_warning,
        cache_age,
        probes,
        items,
    }) = plan_payload
    else {
        drop(child_stdin.take());
        let status = child.wait()?;
        let stderr_text = stderr_handle.join().unwrap_or_default();
        // Only fall back to standalone text mode if an older deployed helper positively
        // rejected `--protocol` before emitting any NDJSON events (zero mutations possible).
        if !saw_any_event
            && stderr_text.contains("--protocol")
            && stderr_text.to_lowercase().contains("unrecognized arguments")
        {
            return exec_helper("upgrade-toolchain.py", &args.to_helper_args(false));
        }
        return Ok(status.code().filter(|&c| c != 0).unwrap_or(1));
    };

    print_plan_to_scrollback(
        &u,
        &PlanView {
            layers: &layers,
            targets: &targets,
            excludes: &excludes,
            notices: &notices,
            proxy_warning: proxy_warning.as_deref(),
            cache_age,
            probes: &probes,
            items: &items,
            dry_run: args.dry_run,
        },
    );

    if args.dry_run || args.yes {
        drop(child_stdin.take());
        let code = drain_apply_events(&u, &rx, &mut child);
        let _ = stderr_handle.join();
        return Ok(code);
    }

    // Determine selection: -i launches inline Ratatui picker immediately; default shows [Y/n/s/q]
    let default_keys: Vec<String> = items
        .iter()
        .filter(|it| it.default_selected && it.is_selectable())
        .map(|it| it.key.clone())
        .collect();
    let has_selectable = items.iter().any(PlanItemDto::is_selectable);
    let has_held_sel = items
        .iter()
        .any(|it| matches!(it.status.as_str(), "cooldown" | "rolling"));

    let picker_outcome = if args.interactive {
        if !has_selectable {
            PickerOutcome::Apply(Vec::new())
        } else {
            let stdin_ref = child_stdin.as_mut().expect("child stdin open");
            run_inline_picker(items, stdin_ref, &rx)?
        }
    } else if default_keys.is_empty() && !has_held_sel {
        if let Some(mut stdin) = child_stdin.take() {
            let _ = writeln!(stdin, "{{\"cmd\":\"cancel\"}}");
            let _ = stdin.flush();
        }
        let code = drain_apply_events(&u, &rx, &mut child);
        let _ = stderr_handle.join();
        return Ok(code);
    } else {
        match prompt_apt_confirm(&u, default_keys.len(), has_held_sel) {
            "yes" => PickerOutcome::Apply(default_keys),
            "select" => {
                let stdin_ref = child_stdin.as_mut().expect("child stdin open");
                run_inline_picker(items, stdin_ref, &rx)?
            }
            _ => PickerOutcome::Cancelled,
        }
    };

    if let PickerOutcome::ProtocolError(err_msg) = picker_outcome {
        drop(child_stdin.take());
        let status = child.wait().ok().and_then(|s| s.code()).unwrap_or(1);
        let _ = stderr_handle.join();
        eprintln!("  {} {err_msg}", u.red(u.glyphs.err));
        return Ok(if status != 0 { status } else { 1 });
    }

    let mut applied = false;
    if let Some(mut stdin) = child_stdin.take() {
        match picker_outcome {
            PickerOutcome::Apply(keys) if !keys.is_empty() => {
                let cmd = serde_json::json!({"cmd": "apply", "keys": keys});
                writeln!(stdin, "{cmd}")?;
                stdin.flush()?;
                applied = true;
            }
            _ => {
                let _ = writeln!(stdin, "{{\"cmd\":\"cancel\"}}");
                let _ = stdin.flush();
                println!("  {}", u.dim("Cancelled."));
            }
        }
    }

    if applied {
        println!();
    }
    let code = drain_apply_events(&u, &rx, &mut child);
    let _ = stderr_handle.join();
    Ok(code)
}

fn drain_apply_events(
    u: &Ui,
    rx: &mpsc::Receiver<BridgeMsg>,
    child: &mut std::process::Child,
) -> i32 {
    let spinner = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];
    let mut frame: usize = 0;
    let mut active_layer: Option<(String, String)> = None;
    let mut total_changes: usize = 0;
    let mut exit_code: i32 = 1;
    let mut saw_finished = false;
    let mut retry_cmd: Option<String> = None;
    let mut total_elapsed: f64 = 0.0;

    loop {
        match rx.recv_timeout(Duration::from_millis(80)) {
            Ok(BridgeMsg::Event(EngineEvent::ApplyStart { layer })) => {
                active_layer = Some((layer, String::new()));
            }
            Ok(BridgeMsg::Event(EngineEvent::LayerProgress { layer, detail })) => {
                active_layer = Some((layer, detail));
            }
            Ok(BridgeMsg::Event(EngineEvent::LayerDone {
                layer,
                status,
                elapsed,
                changes,
                notes,
                error_output,
            })) => {
                print!("\r\x1b[2K");
                active_layer = None;
                total_changes += changes.len();
                let icon = match status.as_str() {
                    "ok" => u.green(u.glyphs.ok),
                    "warn" => u.yellow(u.glyphs.warn),
                    "skipped" => u.dim("○"),
                    _ => u.red(u.glyphs.err),
                };
                let summary = if !changes.is_empty() {
                    format!("{} updated", changes.len())
                } else if status == "ok" {
                    "no changes".to_string()
                } else {
                    status.clone()
                };
                println!(
                    "  {icon} {}  {}  {}",
                    u.bold(&format!("{layer:<10}")),
                    summary,
                    u.dim(&format_dur(elapsed))
                );
                for ch in changes {
                    match (ch.old.as_deref(), ch.new.as_deref()) {
                        (Some(o), Some(n)) => println!(
                            "      {:<26} {} {} {}",
                            ch.name,
                            u.dim(o),
                            u.dim(u.glyphs.step),
                            u.cyan(n)
                        ),
                        (None, Some(n)) => println!("      {:<26} {}", ch.name, u.green(&format!("+ {n}"))),
                        (Some(o), None) => println!("      {:<26} {}", ch.name, u.red(&format!("- {o}"))),
                        _ => {}
                    }
                }
                for n in notes {
                    println!("      {}", u.dim(&n));
                }
                if status == "error" && !error_output.is_empty() {
                    for ln in error_output.lines().take(6) {
                        println!("      {}", u.red(ln));
                    }
                }
            }
            Ok(BridgeMsg::Event(EngineEvent::PostflightDone {
                layer,
                status,
                elapsed,
                summary,
                notes,
                issues,
                error_output,
            })) => {
                print!("\r\x1b[2K");
                active_layer = None;
                let icon = match status.as_str() {
                    "ok" => u.green(u.glyphs.ok),
                    "warn" | "deferred" => u.yellow(u.glyphs.warn),
                    "skipped" => u.dim("○"),
                    _ => u.red(u.glyphs.err),
                };
                println!(
                    "  {icon} {}  {}  {}",
                    u.bold(&format!("{layer:<10}")),
                    summary.as_deref().unwrap_or(&status),
                    u.dim(&format_dur(elapsed))
                );
                for n in notes {
                    println!("      {}", u.dim(&n));
                }
                for iss in issues {
                    let colored = if iss.severity == "error" {
                        u.red(&format!("{} {}", u.glyphs.warn, iss.message))
                    } else {
                        u.yellow(&format!("{} {}", u.glyphs.warn, iss.message))
                    };
                    println!("      {colored}");
                }
                if status == "error" && !error_output.is_empty() {
                    for ln in error_output.lines().take(6) {
                        println!("      {}", u.red(ln));
                    }
                }
            }
            Ok(BridgeMsg::Event(EngineEvent::Error { message })) => {
                print!("\r\x1b[2K");
                eprintln!("  {} {message}", u.red(u.glyphs.err));
            }
            Ok(BridgeMsg::Event(EngineEvent::Finished {
                exit_code: ec,
                elapsed,
                retry_command,
            })) => {
                print!("\r\x1b[2K");
                saw_finished = true;
                exit_code = ec;
                total_elapsed = elapsed;
                retry_cmd = retry_command;
                break;
            }
            Ok(BridgeMsg::Event(_)) => {}
            Ok(BridgeMsg::DecodeError(msg)) => {
                print!("\r\x1b[2K");
                eprintln!("  {} {msg}", u.red(u.glyphs.err));
                exit_code = 1;
                break;
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {
                if let Some((ref layer, ref detail)) = active_layer {
                    let sp = spinner[frame % spinner.len()];
                    frame = frame.wrapping_add(1);
                    let short: String = detail.chars().take(50).collect();
                    print!(
                        "\r\x1b[2K  {} {}  {}",
                        u.cyan(sp),
                        u.bold(&format!("{layer:<10}")),
                        u.dim(&short)
                    );
                    let _ = io::stdout().flush();
                }
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
        }
    }

    let child_code = child.wait().ok().and_then(|s| s.code()).unwrap_or(1);
    if !saw_finished {
        eprintln!(
            "  {} upgrade helper disconnected unexpectedly (exit {child_code})",
            u.red(u.glyphs.err)
        );
        return if child_code != 0 { child_code } else { 1 };
    }
    if exit_code == 0 && child_code != 0 {
        exit_code = child_code;
    }

    if total_elapsed > 0.0 {
        println!(
            "\n  {}",
            u.dim(&format!(
                "Completed in {} · {total_changes} change(s)",
                format_dur(total_elapsed)
            ))
        );
    }
    if let Some(retry) = retry_cmd {
        println!("  {} {retry}", u.yellow("Retry failed:"));
    }
    exit_code
}

// --------------------------------------------------------------------------
// Unit tests

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_items() -> Vec<PlanItemDto> {
        vec![
            PlanItemDto {
                key: "mise:gh".to_string(),
                layer: "mise".to_string(),
                id: "gh".to_string(),
                old: Some("2.0".to_string()),
                new: Some("2.1".to_string()),
                status: "available".to_string(),
                bump: Some("minor".to_string()),
                size_bytes: None,
                published_at: None,
                release_url: None,
                note: None,
                default_selected: true,
            },
            PlanItemDto {
                key: "mise:stylua".to_string(),
                layer: "mise".to_string(),
                id: "stylua".to_string(),
                old: Some("2.0".to_string()),
                new: Some("2.1".to_string()),
                status: "cooldown".to_string(),
                bump: Some("minor".to_string()),
                size_bytes: None,
                published_at: None,
                release_url: None,
                note: Some("cooldown (1d)".to_string()),
                default_selected: false,
            },
            PlanItemDto {
                key: "mise:dotfiles".to_string(),
                layer: "mise".to_string(),
                id: "dotfiles".to_string(),
                old: Some("0.13.1".to_string()),
                new: Some("0.14.0".to_string()),
                status: "pinned".to_string(),
                bump: Some("minor".to_string()),
                size_bytes: None,
                published_at: None,
                release_url: None,
                note: Some("pinned: 0.13.1".to_string()),
                default_selected: false,
            },
            PlanItemDto {
                key: "fetch:kitty".to_string(),
                layer: "fetch".to_string(),
                id: "kitty".to_string(),
                old: Some("0.40".to_string()),
                new: Some("0.41".to_string()),
                status: "available".to_string(),
                bump: Some("minor".to_string()),
                size_bytes: Some(50_000_000),
                published_at: None,
                release_url: None,
                note: None,
                default_selected: true,
            },
        ]
    }

    #[test]
    fn picker_a_and_l_never_select_cooldown_or_pinned() {
        let mut st = PickerState::new(sample_items());
        assert!(st.selected.contains("mise:gh"));
        assert!(st.selected.contains("fetch:kitty"));
        assert!(!st.selected.contains("mise:stylua"));
        assert!(!st.selected.contains("mise:dotfiles"));

        // `a` toggles off all eligible
        st.toggle_all_eligible();
        assert!(st.selected.is_empty());

        // `a` toggles on eligible ONLY — cooldown & pinned stay unselected!
        st.toggle_all_eligible();
        assert!(st.selected.contains("mise:gh"));
        assert!(st.selected.contains("fetch:kitty"));
        assert!(!st.selected.contains("mise:stylua"));
        assert!(!st.selected.contains("mise:dotfiles"));

        // `l` on mise layer toggles mise:gh only, never mise:stylua
        st.cursor = 0;
        st.toggle_current_layer_eligible();
        assert!(!st.selected.contains("mise:gh"));
        assert!(st.selected.contains("fetch:kitty"));
        assert!(!st.selected.contains("mise:stylua"));

        // `c` explicitly toggles cooldown items
        st.toggle_cooldown();
        assert!(st.selected.contains("mise:stylua"));
        assert!(!st.selected.contains("mise:dotfiles"));

        // Attempting to toggle a pinned item does nothing
        st.cursor = 2;
        st.toggle_current();
        assert!(!st.selected.contains("mise:dotfiles"));
    }

    #[test]
    fn picker_fuzzy_filter_narrows_visible_rows() {
        let mut st = PickerState::new(sample_items());
        st.filter = "kit".to_string();
        let vis = st.visible_indices();
        assert_eq!(vis, vec![3]);
        st.clamp_cursor();
        assert_eq!(st.current_item().map(|i| i.key.as_str()), Some("fetch:kitty"));
    }

    #[test]
    fn compiled_catalog_completion_emits_disambiguators_and_handles_empty() {
        let raw = r#"{
            "upgrade_catalog": {
                "schema_version": 1,
                "mise_release_age": "1d",
                "targets": [
                    {"layer": "mise", "id": "gh", "backend_id": "aqua:cli/cli", "kind": "cli", "description": "GitHub CLI"},
                    {"layer": "mise", "id": "dup", "backend_id": "dup", "kind": "cli", "description": "mise dup"},
                    {"layer": "pixi", "id": "dup", "backend_id": "dup", "kind": "env", "description": "pixi dup"}
                ],
                "groups": {
                    "agents": {"description": "Agents", "members": ["mise:gh"]},
                    "empty": {"description": "Empty", "members": []}
                }
            }
        }"#;
        let cat = parse_compiled_upgrade_catalog(raw).expect("parsed catalog");
        let cands = completion_candidates_from_catalog(&cat);
        let keys: Vec<&str> = cands.iter().map(|(k, _)| k.as_str()).collect();
        assert!(keys.contains(&"@agents"));
        assert!(!keys.contains(&"@empty"));
        assert!(keys.contains(&"gh"));
        assert!(keys.contains(&"mise:dup"));
        assert!(keys.contains(&"pixi:dup"));
        assert!(!keys.contains(&"dup"));
    }

    #[test]
    fn upgrade_args_reconstruct_helper_flags() {
        let args = UpgradeArgs {
            targets: vec!["@agents".to_string(), "--yes".to_string()],
            dry_run: true,
            exclude: vec!["@fonts".to_string()],
            refresh: true,
            ..Default::default()
        };
        assert_eq!(
            args.to_helper_args(true),
            vec![
                "--dry-run",
                "--exclude",
                "@fonts",
                "--refresh",
                "--protocol",
                "ndjson",
                "--",
                "@agents",
                "--yes",
            ]
        );
    }
}
