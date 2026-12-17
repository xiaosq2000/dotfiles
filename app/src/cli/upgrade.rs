//! `dotfiles upgrade` argument handling and inline picker.

use std::collections::{BTreeMap, BTreeSet};
use std::env;
use std::io::{self, IsTerminal, Write};
use std::sync::mpsc;
use std::thread;
use std::time::Duration;

use crate::tui::{
    theme::TuiTheme,
    ui::{key_hints, pad_to_width, truncate_to_width},
};
use crate::ui::Ui;
use crate::upgrade::{self, Catalog, Item, Layer, Options, Plan, Probe, Report};
use anyhow::Result;
use clap::Args;
use crossterm::event::{self, Event, KeyCode, KeyEventKind, KeyModifiers};
use crossterm::terminal::{disable_raw_mode, enable_raw_mode};
use ratatui::backend::CrosstermBackend;
use ratatui::layout::{Constraint, Layout};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{List, ListItem, ListState, Paragraph, Wrap};
use ratatui::{Terminal, TerminalOptions, Viewport};
use serde_json::json;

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

    /// Limit to specific layers (comma-separated: mise,pixi,fetch,sheldon,nvim)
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
    #[arg(long = "changelog", value_name = "TARGET", conflicts_with_all = ["targets","exclude","yes","dry_run","list_targets"])]
    pub changelog: Option<String>,

    /// List available targets and @groups and exit
    #[arg(long = "list-targets", conflicts_with_all = ["targets","exclude","yes","dry_run","only","refresh","now","check_rolling"])]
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
// --------------------------------------------------------------------------
// Inline Picker state (pure, unit-testable, Ratatui Viewport::Inline rendered)

#[derive(Debug, Clone)]
pub struct PickerState {
    pub items: Vec<Item>,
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
    pub fn new(items: Vec<Item>) -> Self {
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

    pub fn current_item(&self) -> Option<&Item> {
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
        let all_on =
            !eligible_keys.is_empty() && eligible_keys.iter().all(|k| self.selected.contains(k));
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

use crate::upgrade::format_bytes;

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
    probes: &'a BTreeMap<String, Probe>,
    items: &'a [Item],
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
        .map(|a| {
            format!(
                "  {}",
                u.dim(&format!("(cached {}s ago; --refresh to rescan)", a as u64))
            )
        })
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

    let selected: Vec<&Item> = items
        .iter()
        .filter(|it| it.status != "failed" && !it.is_held() && it.default_selected)
        .collect();
    let optional: Vec<&Item> = items
        .iter()
        .filter(|it| it.status != "failed" && !it.is_held() && !it.default_selected)
        .collect();
    let held: Vec<&Item> = items.iter().filter(|it| it.is_held()).collect();
    let failed: Vec<&Item> = items.iter().filter(|it| it.status == "failed").collect();
    let total_up_to_date: usize = probes.values().map(|p| p.up_to_date).sum();

    if !selected.is_empty() {
        println!();
        for layer in layers {
            let layer_items: Vec<&Item> = selected
                .iter()
                .copied()
                .filter(|it| &it.layer == layer)
                .collect();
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
}

fn active_picker_palette() -> TuiTheme {
    // The deployed context includes the active slug and chezmoidata palettes,
    // with a live chezmoi data fallback on machines without a context file.
    let (_, data) = crate::infra::deployed_context(&crate::infra::home_dir());
    data.themes
        .get(&data.theme)
        .map(TuiTheme::from_spec)
        .unwrap_or_default()
}

fn picker_row(
    it: &Item,
    cursor: bool,
    selected: bool,
    width: u16,
    p: TuiTheme,
) -> ListItem<'static> {
    let (mark, mark_col) = if !it.is_selectable() {
        ("–", p.fg_muted)
    } else if selected {
        ("✓", p.ok)
    } else {
        ("○", p.fg_muted)
    };
    let layer_col = match it.layer.as_str() {
        "mise" => p.accent,
        "pixi" => p.info,
        "fetch" => p.vcs,
        "nvim" => p.primary,
        _ => p.ok,
    };
    let tag = match it.status.as_str() {
        "cooldown" => Span::styled(" [cooldown]", p.warn),
        "pinned" => Span::styled(" [pinned]", p.warn),
        "rolling" => Span::styled(" [rolling]", p.info),
        "estimated" => Span::styled(" [est]", p.fg_muted),
        "failed" => Span::styled(" [failed]", p.error),
        _ => Span::raw(""),
    };
    let id_style = Style::default().fg(if it.is_selectable() {
        p.fg_bright
    } else {
        p.fg_muted
    });
    let old = it.old.as_deref().unwrap_or("-");
    let new = it.new.as_deref().unwrap_or("-");
    let versions = format!("{old} → {new}");
    // Reserve the gutter, marker, layer and a two-cell gap before the versions.
    let available = (width as usize).saturating_sub(4 + 8 + 2);
    let version_w = Span::raw(&versions).width();
    let tag = if version_w + tag.width() + 8 <= available {
        tag
    } else {
        Span::raw("")
    };
    let id_w = available
        .saturating_sub(version_w + tag.width())
        .clamp(8, 22)
        .min(available);
    let versions = truncate_to_width(&versions, available - id_w - tag.width());
    ListItem::new(Line::from(vec![
        if cursor {
            Span::styled("▎", p.primary)
        } else {
            Span::raw(" ")
        },
        Span::styled(format!(" {mark} "), mark_col),
        Span::styled(pad_to_width(&it.layer, 8), layer_col),
        Span::styled(
            pad_to_width(&it.id, id_w),
            if selected {
                id_style.add_modifier(Modifier::BOLD)
            } else {
                id_style
            },
        ),
        Span::raw("  "),
        Span::styled(versions, p.fg),
        tag,
    ]))
}

fn render_picker(
    frame: &mut ratatui::Frame,
    state: &PickerState,
    list_state: &mut ListState,
    p: TuiTheme,
) {
    let area = frame.area();
    let width = area.width as usize;
    let [header, top, main, bottom, footer] = Layout::vertical([
        Constraint::Length(1),
        Constraint::Length(1),
        Constraint::Min(0),
        Constraint::Length(1),
        Constraint::Length(1),
    ])
    .areas(area);
    let bold = Style::default()
        .fg(p.fg_bright)
        .add_modifier(Modifier::BOLD);
    let cooldown = state
        .items
        .iter()
        .filter(|it| it.status == "cooldown" && state.selected.contains(&it.key))
        .count();
    let mut head = Line::from(vec![
        Span::styled("  Select Upgrades", bold),
        Span::styled(format!("   {} selected", state.selected.len()), p.fg_muted),
    ]);
    if cooldown > 0 {
        head.push_span(Span::styled(format!(" · {cooldown} cooldown"), p.fg_muted));
    }
    if state.filter_active || !state.filter.is_empty() {
        let cursor = if state.filter_active { "▏" } else { "" };
        head.push_span(Span::styled(
            format!("   /{}{cursor}", state.filter),
            p.primary,
        ));
    }
    frame.render_widget(head, header);
    frame.render_widget(Span::styled("▔".repeat(width), p.rule), top);

    let list_area = if state.show_changelog && main.width >= 76 {
        let [list, divider, drawer] = Layout::horizontal([
            Constraint::Percentage(52),
            Constraint::Length(1),
            Constraint::Min(0),
        ])
        .areas(main);
        for row in divider.rows() {
            frame.render_widget(Span::styled("│", p.rule), row);
        }
        let (title, body) = if let Some(cur) = state.current_item() {
            if let Some((title, body, _)) = state.changelogs.get(&cur.key) {
                (title.as_str(), body.as_str())
            } else {
                (cur.key.as_str(), "Loading changelog / metadata...")
            }
        } else {
            ("Details", "No item selected.")
        };
        let [heading, content] = Layout::vertical([Constraint::Length(1), Constraint::Min(0)])
            .areas(drawer.inner(ratatui::layout::Margin::new(1, 0)));
        frame.render_widget(Span::styled(title, bold), heading);
        frame.render_widget(
            Paragraph::new(body)
                .style(Style::default().fg(p.fg))
                .wrap(Wrap { trim: false })
                .scroll((state.changelog_scroll, 0)),
            content,
        );
        list
    } else {
        main
    };

    let visible = state.visible_indices();
    list_state.select((!visible.is_empty()).then_some(state.cursor));
    let rows: Vec<_> = if visible.is_empty() {
        vec![ListItem::new(Span::styled(
            "  No matching items.",
            p.fg_muted,
        ))]
    } else {
        visible
            .into_iter()
            .enumerate()
            .map(|(row, idx)| {
                let item = &state.items[idx];
                picker_row(
                    item,
                    row == state.cursor,
                    state.selected.contains(&item.key),
                    list_area.width,
                    p,
                )
            })
            .collect()
    };
    let list = List::new(rows).highlight_style(Style::default().bg(p.surface));
    frame.render_stateful_widget(list, list_area, list_state);

    frame.render_widget(Span::styled("─".repeat(width), p.rule), bottom);
    let hints = if state.filter_active {
        key_hints(
            width,
            p,
            &[("Enter/Esc", "finish filter"), ("Backspace", "delete")],
            &[],
        )
    } else {
        key_hints(
            width,
            p,
            &[
                ("Space", "toggle"),
                ("a", "eligible"),
                ("l", "layer"),
                ("c", "cooldown"),
                ("d", "details"),
                ("/", "filter"),
            ],
            &[("Enter", "apply"), ("q", "cancel")],
        )
    };
    frame.render_widget(hints, footer);
}

/// Interactive Ratatui `Viewport::Inline` multi-select picker with fuzzy filter & live changelog drawer.
fn run_inline_picker(items: Vec<Item>, plan: &Plan) -> Result<PickerOutcome> {
    let p = active_picker_palette();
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

    let (tx, rx) = mpsc::channel::<upgrade::Changelog>();
    'picker: loop {
        while let Ok(entry) = rx.try_recv() {
            state.loading_changelog = None;
            state
                .changelogs
                .insert(entry.key, (entry.title, entry.body, entry.url));
        }
        if state.show_changelog
            && state.loading_changelog.is_none()
            && let Some(cur) = state.current_item()
            && !state.changelogs.contains_key(&cur.key)
        {
            let job = plan.load_changelog(cur);
            let sender = tx.clone();
            thread::spawn(move || {
                let _ = sender.send(job());
            });
            state.loading_changelog = Some(cur.key.clone());
        }
        state.clamp_cursor();
        terminal.draw(|frame| render_picker(frame, &state, &mut list_state, p))?;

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

fn print_report(report: &Report, json: bool) -> Result<i32> {
    if json {
        println!("{}", serde_json::to_string_pretty(report)?);
    } else if report.mode != "dry_run" {
        if report.mode == "recover" && report.reconcile.is_none() {
            println!("No pending upgrade reconciliation.");
        }
        for result in &report.results {
            println!(
                "  {}: {} ({})",
                result.layer,
                result.status,
                format_dur(result.elapsed)
            );
            for change in &result.changes {
                println!(
                    "    {}: {} -> {}",
                    change.name,
                    change.old.as_deref().unwrap_or("-"),
                    change.new.as_deref().unwrap_or("-")
                );
            }
            for note in &result.notes {
                println!("    {note}");
            }
            if !result.error_output.is_empty() {
                eprintln!("{}", result.error_output);
            }
        }
        for (name, post) in [("reconcile", &report.reconcile), ("doctor", &report.doctor)] {
            if let Some(p) = post {
                println!(
                    "  {name}: {} · {}",
                    p.status,
                    p.summary.as_deref().unwrap_or_default()
                );
                for note in &p.notes {
                    println!("    {note}");
                }
                for issue in &p.issues {
                    println!("    {}: {}", issue.severity, issue.message);
                }
                if !p.error_output.is_empty() {
                    eprintln!("{}", p.error_output);
                }
            }
        }
        if let Some(cmd) = &report.retry_command {
            println!("  Retry: {cmd}");
        }
    }
    Ok(report.exit_code)
}

fn list_targets(catalog: &Catalog, json: bool) -> Result<i32> {
    if !json {
        println!("Groups (@group):");
        for (name, g) in &catalog.groups {
            println!(
                "  @{name}  {} ({})",
                g.description,
                g.members.iter().cloned().collect::<Vec<_>>().join(", ")
            );
        }
    }
    let mut targets = BTreeMap::new();
    for layer in Layer::ALL {
        let mut rows = catalog
            .targets
            .iter()
            .filter(|t| t.layer == layer)
            .collect::<Vec<_>>();
        rows.sort_by_key(|t| &t.id);
        if json {
            targets.insert(layer,rows.iter().map(|t|json!({"id":t.id,"backend_id":t.backend_id,"kind":t.kind,"policy":t.policy,"requested":t.requested,"version_kind":t.version_kind,"aliases":t.aliases,"description":t.description})).collect::<Vec<_>>());
        } else {
            println!("{layer}:");
            for row in rows {
                println!("  {}  {}  {}", row.key(), row.requested, row.description);
            }
        }
    }
    if json {
        println!(
            "{}",
            serde_json::to_string_pretty(
                &json!({"schema_version":2,"catalog_source":Catalog::path(),"mise_release_age":catalog.mise_release_age,"groups":catalog.groups,"targets":targets})
            )?
        );
    }
    Ok(0)
}

pub fn cmd_upgrade(args: UpgradeArgs) -> Result<i32> {
    if args.recover {
        return print_report(&upgrade::recover(args.verbose), args.json);
    }
    if args.json && !(args.dry_run || args.yes || args.list_targets || args.changelog.is_some()) {
        eprintln!(
            "error: --json requires --dry-run, --yes, --list-targets, --changelog, or --recover"
        );
        return Ok(2);
    }
    let catalog = match Catalog::load() {
        Ok(cat) => cat,
        Err(e) => {
            eprintln!("error: {e:#}; run `dotfiles sync` to regenerate reconcile.json");
            return Ok(2);
        }
    };
    if args.list_targets {
        return list_targets(&catalog, args.json);
    }
    let (targets, exclude) = match &args.changelog {
        Some(id) => (std::slice::from_ref(id), &[][..]),
        None => (args.targets.as_slice(), args.exclude.as_slice()),
    };
    let filter = match catalog.select(targets, exclude, &args.only) {
        Ok(f) => f,
        Err(e) => {
            eprintln!("error: {e}");
            return Ok(2);
        }
    };
    if args.changelog.is_some() && filter.keys.len() != 1 {
        eprintln!("error: --changelog requires exactly one target");
        return Ok(2);
    }
    let options = Options {
        refresh: args.refresh,
        now: args.now,
        check_rolling: args.check_rolling || args.changelog.is_some(),
    };
    if !args.json && io::stderr().is_terminal() {
        eprintln!("  Checking for upgrades…");
    }
    let plan = Plan::check(catalog, filter, options)?;
    if let Some(id) = &args.changelog {
        if let Some(probe) = plan
            .report()
            .probes
            .values()
            .find(|p| p.status != "ok" || p.failed > 0)
        {
            let message = if probe.error_output.is_empty() {
                probe
                    .summary
                    .as_deref()
                    .or_else(|| probe.notes.first().map(String::as_str))
                    .unwrap_or("upgrade probe unavailable")
            } else {
                &probe.error_output
            };
            if args.json {
                println!("{}", json!({"target":id,"status":"error","error":message}));
            } else {
                eprintln!("error: {id}: {message}");
            }
            return Ok(1);
        }
        if let Some(item) = plan.items().next() {
            let info = plan.load_changelog(item)();
            if args.json {
                println!("{}", serde_json::to_string_pretty(&info)?);
            } else {
                println!("{}\n{}", info.title, info.body);
                if !info.url.is_empty() {
                    println!("Link: {}", info.url);
                }
            }
        } else if args.json {
            println!(
                "{}",
                json!({"target":id,"status":"up_to_date","title":id,"body":"Already up to date."})
            );
        } else {
            println!("{id}: already up to date.");
        }
        return Ok(0);
    }
    let report = plan.report();
    let u = Ui::stdout();
    let items = plan.items().cloned().collect::<Vec<_>>();
    if !args.json {
        let filter = &report.filter;
        print_plan_to_scrollback(
            &u,
            &PlanView {
                layers: &filter
                    .layers
                    .iter()
                    .map(ToString::to_string)
                    .collect::<Vec<_>>(),
                targets: &filter.targets,
                excludes: &filter.excludes,
                notices: &filter.notices,
                proxy_warning: report.proxy_warning.as_deref(),
                cache_age: plan.cache_age,
                probes: &report.probes,
                items: &items,
                dry_run: args.dry_run,
            },
        );
    }
    if args.dry_run {
        return print_report(report, args.json);
    }
    let mut keys = items
        .iter()
        .filter(|i| i.default_selected && i.is_selectable())
        .map(|i| i.key.clone())
        .collect::<Vec<_>>();
    if !args.yes && items.iter().any(Item::is_selectable) {
        if !io::stdin().is_terminal() || !io::stdout().is_terminal() {
            eprintln!(
                "error: non-interactive stdin with pending upgrades; pass --yes to apply or --dry-run to inspect"
            );
            return Ok(1);
        }
        let held = items
            .iter()
            .any(|i| matches!(i.status.as_str(), "cooldown" | "rolling"));
        let choice = if args.interactive {
            "select"
        } else {
            prompt_apt_confirm(&u, keys.len(), held)
        };
        let outcome = match choice {
            "yes" => PickerOutcome::Apply(keys),
            "select" => run_inline_picker(items, &plan)?,
            _ => PickerOutcome::Cancelled,
        };
        match outcome {
            PickerOutcome::Apply(selected) if !selected.is_empty() => keys = selected,
            PickerOutcome::Cancelled | PickerOutcome::Apply(_) => {
                println!("  Cancelled.");
                return Ok(0);
            }
        }
    }
    if !args.json && !keys.is_empty() {
        println!("  Applying {} upgrade(s)…", keys.len());
    }
    print_report(&plan.apply(&keys, args.verbose, !args.no_doctor), args.json)
}
// --------------------------------------------------------------------------
// Unit tests

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_items() -> Vec<Item> {
        vec![
            Item {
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
                ..Default::default()
            },
            Item {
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
                ..Default::default()
            },
            Item {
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
                ..Default::default()
            },
            Item {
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
                ..Default::default()
            },
        ]
    }

    #[test]
    fn picker_chrome_preserves_semantic_colors_with_drawer_open() {
        let mut state = PickerState::new(sample_items());
        state.show_changelog = true;
        state.items[0].id = "very-long-package-identifier-name".into();
        let p = TuiTheme::default();
        let mut terminal = Terminal::new(ratatui::backend::TestBackend::new(120, 12)).unwrap();
        terminal
            .draw(|f| render_picker(f, &state, &mut ListState::default(), p))
            .unwrap();
        let buf = terminal.backend().buffer();
        let row = |y: u16| (0..120).map(|x| buf[(x, y)].symbol()).collect::<String>();
        assert!(row(0).contains("Select Upgrades"));
        assert_eq!(row(1), "▔".repeat(120));
        assert_eq!(buf[(0, 2)].symbol(), "▎");
        assert_eq!(buf[(0, 2)].fg, p.primary);
        assert_eq!(buf[(2, 2)].symbol(), "✓");
        assert_eq!(buf[(2, 2)].fg, p.ok);
        assert_eq!(buf[(2, 2)].bg, p.surface);
        assert_eq!(buf[(2, 3)].symbol(), "○");
        assert_eq!(buf[(2, 4)].symbol(), "–");
        assert!(row(2).contains("…  2.0 → 2.1"), "{}", row(2));
        assert!(row(2).contains("│ mise:gh"));
        assert_eq!(row(10), "─".repeat(120));
        assert!(row(11).trim_end().ends_with("Enter apply   q cancel"));

        let mut narrow = Terminal::new(ratatui::backend::TestBackend::new(76, 12)).unwrap();
        narrow
            .draw(|f| render_picker(f, &state, &mut ListState::default(), p))
            .unwrap();
        let first_row: String = (0..76)
            .map(|x| narrow.backend().buffer()[(x, 2)].symbol())
            .collect();
        assert!(first_row.contains("…  2.0 → 2.1│"), "{first_row}");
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
        assert_eq!(
            st.current_item().map(|i| i.key.as_str()),
            Some("fetch:kitty")
        );
    }
}
