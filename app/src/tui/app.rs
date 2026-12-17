use super::{adapters, cards::ControlCard, topology::TopologyGraph};
use crate::herdr::{HerdrFederationEntry, HerdrProbeUpdate};
use crate::model::{FullSnapshot, ThemeSpec};
use crate::network::{InterfaceRateState, LatencySeries, NetDevBytes};
use crate::tui::docs::{MachineDocAvailability, MachineDocPage};
use crate::tui::theme::TuiTheme;
use crate::ui::Glyphs;
use crate::upgrade::{Catalog, Layer};
use ratatui::layout::Rect;
use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::time::Instant;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tab {
    Network,
    Hardware,
    Machines,
    Safety,
    Tools,
    Themes,
}

impl Tab {
    pub const ALL: [Tab; 6] = [
        Tab::Network,
        Tab::Hardware,
        Tab::Machines,
        Tab::Safety,
        Tab::Tools,
        Tab::Themes,
    ];

    pub fn label(self) -> &'static str {
        match self {
            Tab::Network => "Network",
            Tab::Hardware => "Hardware",
            Tab::Machines => "Machines",
            Tab::Safety => "Safety",
            Tab::Tools => "Tools",
            Tab::Themes => "Themes",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum PauseMode {
    Always,
    OnError,
    Never,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub enum PendingAction {
    RunCommand {
        label: String,
        prog: String,
        args: Vec<String>,
        pause: PauseMode,
    },
}

#[derive(Debug, Clone)]
pub struct ThemeListItem {
    pub slug: String,
    pub spec: ThemeSpec,
    pub palette: TuiTheme,
    pub active: bool,
}

#[derive(Debug, Clone)]
pub struct ToolchainRow {
    pub layer: &'static str,
    pub category: &'static str,
    pub id: String,
    pub detail: String,
    pub status: String,
    pub ok: bool,
    pub upgrade_status: Option<String>,
    pub upgrade_new: Option<String>,
    pub upgrade_note: Option<String>,
    pub upgrade_bump: Option<String>,
}

#[derive(Debug, Clone)]
pub struct UpgradeProbeUpdate {
    pub items: Vec<crate::upgrade::Item>,
    pub summary: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SafetySection {
    Secrets,
    Sandboxes,
    Drift,
    Hygiene,
}

impl SafetySection {
    pub const ALL: [SafetySection; 4] = [
        SafetySection::Secrets,
        SafetySection::Sandboxes,
        SafetySection::Drift,
        SafetySection::Hygiene,
    ];
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum TopologyView {
    #[default]
    Layered,
    Local,
}

impl TopologyView {
    pub fn toggle(self) -> Self {
        match self {
            Self::Layered => Self::Local,
            Self::Local => Self::Layered,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NetworkItemKind {
    Connection(usize),
    HerdrFederation(String),
    LocalHost,
    Peer(String),
}

impl NetworkItemKind {
    pub fn is_connection(&self) -> bool {
        matches!(self, Self::Connection(_))
    }

    pub fn is_herdr(&self) -> bool {
        matches!(self, Self::HerdrFederation(_))
    }

    pub fn is_host(&self) -> bool {
        matches!(self, Self::LocalHost | Self::Peer(_))
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MachineListEntry {
    Host(String),
    SharedNetwork,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToolItemKind {
    Agent(&'static str),
    Toolchain(usize),
}

#[derive(Clone, Copy)]
pub enum ClickTarget {
    Tab(Tab),
    Row(usize),
    MachinePage(usize),
}

pub struct App {
    pub snapshot: FullSnapshot,
    pub preview_user: String,
    pub tab: Tab,
    pub network_idx: usize,
    pub hardware_idx: usize,
    pub machine_idx: usize,
    pub machine_doc_tab_idx: usize,
    pub safety_idx: usize,
    pub tools_idx: usize,
    pub theme_idx: usize,
    pub inspector_scroll: u16,
    pub inspector_max_scroll: u16,
    pub visible_tab_bounds: Vec<(Tab, u16, u16)>,
    pub click_targets: Vec<(Rect, ClickTarget)>,
    pub help_modal_rect: Rect,
    pub active_theme_palette: TuiTheme,
    pub inspector_rect: Rect,
    pub topology_rect: Rect,
    pub tools_filter: String,
    pub filter_active: bool,
    pub themes: Vec<ThemeListItem>,
    pub toolchain_rows: Vec<ToolchainRow>,
    pub machine_names: Vec<String>,
    pub machine_entries: Vec<MachineListEntry>,
    pub machine_docs: BTreeMap<String, MachineDocAvailability>,
    pub shared_network_docs: MachineDocAvailability,
    pub machine_doc_cache: BTreeMap<PathBuf, Result<String, String>>,
    pub hardware_cards: Vec<ControlCard>,
    pub connection_cards: Vec<ControlCard>,
    pub topology: TopologyGraph,
    pub network_items: Vec<NetworkItemKind>,
    pub latency_history: BTreeMap<String, LatencySeries>,
    pub iface_rates: BTreeMap<String, InterfaceRateState>,
    pub topology_view: TopologyView,
    pub mask_ips: bool,
    pub probe_in_flight: bool,
    pub herdr_probe_in_flight: bool,
    pub upgrade_probe_in_flight: bool,
    pub request_upgrade_probe: bool,
    pub upgrade_probe_summary: Option<String>,
    pub last_probe_at: Option<Instant>,
    pub last_rate_at: Option<Instant>,
    pub glyphs: Glyphs,
    pub refreshing: bool,
    pub initial_hydrating: bool,
    pub user_interacted: bool,
    pub tick: usize,
    pub status_msg: Option<String>,
    last_toast: Option<String>,
    toast_tick: usize,
    toast_age: usize,
    pub should_quit: bool,
    pub pending_action: Option<PendingAction>,
    pub show_help: bool,
}

pub const AGENT_NAMES: [&str; 4] = ["claude", "codex", "agy", "pi"];

impl App {
    pub fn new(snapshot: FullSnapshot) -> Self {
        let glyphs = Glyphs::UNICODE;
        let mut app = Self {
            snapshot,
            preview_user: std::env::var("USER").unwrap_or_else(|_| "user".into()),
            tab: Tab::Network,
            network_idx: 0,
            hardware_idx: 0,
            machine_idx: 0,
            machine_doc_tab_idx: 0,
            safety_idx: 0,
            tools_idx: 0,
            theme_idx: 0,
            inspector_scroll: 0,
            inspector_max_scroll: 0,
            visible_tab_bounds: Vec::new(),
            click_targets: Vec::new(),
            help_modal_rect: Rect::default(),
            active_theme_palette: TuiTheme::default(),
            inspector_rect: Rect::default(),
            topology_rect: Rect::default(),
            tools_filter: String::new(),
            filter_active: false,
            themes: Vec::new(),
            toolchain_rows: Vec::new(),
            machine_names: Vec::new(),
            machine_entries: Vec::new(),
            machine_docs: BTreeMap::new(),
            shared_network_docs: MachineDocAvailability::EncryptedUnavailable,
            machine_doc_cache: BTreeMap::new(),
            hardware_cards: vec![],
            connection_cards: vec![],
            topology: TopologyGraph::default(),
            network_items: Vec::new(),
            latency_history: BTreeMap::new(),
            iface_rates: BTreeMap::new(),
            topology_view: TopologyView::Layered,
            mask_ips: false,
            probe_in_flight: false,
            herdr_probe_in_flight: false,
            upgrade_probe_in_flight: false,
            request_upgrade_probe: false,
            upgrade_probe_summary: None,
            last_probe_at: None,
            last_rate_at: None,
            glyphs,
            refreshing: false,
            initial_hydrating: false,
            user_interacted: false,
            tick: 0,
            status_msg: None,
            last_toast: None,
            toast_tick: 0,
            toast_age: 0,
            should_quit: false,
            pending_action: None,
            show_help: false,
        };
        app.rebuild_derived(true, None, &BTreeSet::new());
        app
    }

    pub fn update_snapshot(
        &mut self,
        snapshot: FullSnapshot,
        catalog: Option<Catalog>,
        installed_nvim: &BTreeSet<String>,
    ) {
        let select_defaults = self.initial_hydrating && !self.user_interacted;
        self.snapshot = snapshot;
        self.machine_doc_cache.clear();
        self.rebuild_derived(select_defaults, catalog, installed_nvim);
    }

    fn rebuild_derived(
        &mut self,
        select_defaults: bool,
        compiled_cat: Option<Catalog>,
        installed_nvim: &BTreeSet<String>,
    ) {
        let active_theme = self
            .snapshot
            .report
            .checks
            .chezmoi
            .theme
            .clone()
            .unwrap_or_default();
        let active_machine = self
            .snapshot
            .report
            .checks
            .chezmoi
            .machine
            .clone()
            .unwrap_or_default();

        // Build ordered theme list grouped by scheme.
        let mut themes = Vec::new();
        if let Some(data) = &self.snapshot.data {
            for scheme in data.schemes.keys() {
                for (slug, spec) in &data.themes {
                    if &spec.scheme == scheme {
                        themes.push(ThemeListItem {
                            slug: slug.clone(),
                            spec: spec.clone(),
                            palette: TuiTheme::from_spec(spec),
                            active: slug == &active_theme,
                        });
                    }
                }
            }
            for (slug, spec) in &data.themes {
                if !themes.iter().any(|t| &t.slug == slug) {
                    themes.push(ThemeListItem {
                        slug: slug.clone(),
                        spec: spec.clone(),
                        palette: TuiTheme::from_spec(spec),
                        active: slug == &active_theme,
                    });
                }
            }
        }
        self.active_theme_palette = themes
            .iter()
            .find(|item| item.active)
            .map(|item| item.palette)
            .unwrap_or_default();
        self.themes = themes;
        if select_defaults {
            if let Some(pos) = self.themes.iter().position(|t| t.active) {
                self.theme_idx = pos;
            }
        } else if !self.themes.is_empty() {
            self.theme_idx = self.theme_idx.min(self.themes.len() - 1);
        }

        // Build unified 5-layer toolchain rows (mise + pixi + dotfiles-fetch + sheldon + nvim),
        // preserving any live upgrade probe badges already attached to matching rows.
        #[derive(Clone, Default)]
        struct SavedBadge {
            status: Option<String>,
            new_ver: Option<String>,
            note: Option<String>,
            bump: Option<String>,
        }
        let prev_badges: BTreeMap<(&'static str, String), SavedBadge> = self
            .toolchain_rows
            .iter()
            .filter(|r| r.upgrade_status.is_some())
            .map(|r| {
                (
                    (r.layer, r.id.clone()),
                    SavedBadge {
                        status: r.upgrade_status.clone(),
                        new_ver: r.upgrade_new.clone(),
                        note: r.upgrade_note.clone(),
                        bump: r.upgrade_bump.clone(),
                    },
                )
            })
            .collect();

        let mut rows = Vec::new();
        let tc = &self.snapshot.report.checks.toolchain;
        for tool_id in &tc.selected_mise_tools {
            let missing = tc.missing_mise_shims.contains(tool_id);
            let spec_info = self
                .snapshot
                .data
                .as_ref()
                .and_then(|d| d.mise.get(tool_id))
                .map(|m| {
                    let ver = compiled_cat
                        .as_ref()
                        .and_then(|cat| {
                            cat.targets
                                .iter()
                                .find(|t| t.layer == Layer::Mise && t.id == *tool_id)
                        })
                        .map(|t| t.requested.as_str())
                        .unwrap_or(&m.version);
                    let ver = if ver.is_empty() { "unknown" } else { ver };
                    format!("{} @ {ver}", m.tool)
                })
                .unwrap_or_else(|| "mise".to_string());
            let b = prev_badges
                .get(&("mise", tool_id.clone()))
                .cloned()
                .unwrap_or_default();
            rows.push(ToolchainRow {
                layer: "mise",
                category: "mise",
                id: tool_id.clone(),
                detail: spec_info,
                status: if missing { "missing shim" } else { "installed" }.to_string(),
                ok: !missing,
                upgrade_status: b.status,
                upgrade_new: b.new_ver,
                upgrade_note: b.note,
                upgrade_bump: b.bump,
            });
        }
        if let Some(ref cat) = compiled_cat {
            for t in &cat.targets {
                if t.layer == Layer::Pixi {
                    let b = prev_badges
                        .get(&("pixi", t.id.clone()))
                        .cloned()
                        .unwrap_or_default();
                    rows.push(ToolchainRow {
                        layer: "pixi",
                        category: "pixi",
                        id: t.id.clone(),
                        detail: if t.description.is_empty() {
                            "pixi global environment".to_string()
                        } else {
                            t.description.clone()
                        },
                        status: if tc.pixi.is_some() {
                            "managed".to_string()
                        } else {
                            "pixi missing".to_string()
                        },
                        ok: tc.pixi.is_some(),
                        upgrade_status: b.status,
                        upgrade_new: b.new_ver,
                        upgrade_note: b.note,
                        upgrade_bump: b.bump,
                    });
                }
            }
        }
        for item in &self.snapshot.fetch_items {
            if !item.selected {
                continue;
            }
            let ok = item.installed_version.is_some();
            let b = prev_badges
                .get(&("fetch", item.id.clone()))
                .cloned()
                .unwrap_or_default();
            rows.push(ToolchainRow {
                layer: "fetch",
                category: if item.kind == "font" { "font" } else { "fetch" },
                id: item.id.clone(),
                detail: item.source.clone(),
                status: item
                    .installed_version
                    .clone()
                    .unwrap_or_else(|| "not synced".to_string()),
                ok,
                upgrade_status: b.status,
                upgrade_new: b.new_ver,
                upgrade_note: b.note,
                upgrade_bump: b.bump,
            });
        }
        if let Some(ref cat) = compiled_cat {
            for t in &cat.targets {
                if matches!(t.layer, Layer::Sheldon | Layer::Nvim) {
                    let layer = t.layer.name();
                    let (category, status, ok) = if t.layer == Layer::Sheldon {
                        ("zsh", "plugin", true)
                    } else if installed_nvim.contains(&t.id) {
                        ("nvim", "installed", true)
                    } else {
                        ("nvim", "missing", false)
                    };
                    let b = prev_badges
                        .get(&(layer, t.id.clone()))
                        .cloned()
                        .unwrap_or_default();
                    rows.push(ToolchainRow {
                        layer,
                        category,
                        id: t.id.clone(),
                        detail: if t.description.is_empty() {
                            format!("{layer} plugin")
                        } else {
                            t.description.clone()
                        },
                        status: status.to_string(),
                        ok,
                        upgrade_status: b.status,
                        upgrade_new: b.new_ver,
                        upgrade_note: b.note,
                        upgrade_bump: b.bump,
                    });
                }
            }
        }
        self.toolchain_rows = rows;
        self.clamp_tools_idx();

        // Physical machines, virtual profiles, then shared network docs.
        let prev_entry = self.machine_entries.get(self.machine_idx).cloned();
        let mut machines = Vec::new();
        if let Some(data) = &self.snapshot.data {
            for (name, spec) in &data.machines {
                if !spec.is_virtual {
                    machines.push(name.clone());
                }
            }
            for (name, spec) in &data.machines {
                if spec.is_virtual {
                    machines.push(name.clone());
                }
            }
        }
        let mut entries: Vec<MachineListEntry> = machines
            .iter()
            .cloned()
            .map(MachineListEntry::Host)
            .collect();
        entries.push(MachineListEntry::SharedNetwork);
        self.machine_names = machines;
        self.machine_entries = entries;
        if self.machine_entries.is_empty() {
            self.machine_idx = 0;
        } else if !select_defaults
            && let Some(prev) = prev_entry
            && let Some(pos) = self.machine_entries.iter().position(|e| e == &prev)
        {
            self.machine_idx = pos;
        } else if select_defaults
            && let Some(pos) = self
                .machine_entries
                .iter()
                .position(|e| matches!(e, MachineListEntry::Host(n) if n == &active_machine))
        {
            self.machine_idx = pos;
        } else {
            self.machine_idx = self.machine_idx.min(self.machine_entries.len() - 1);
        }
        self.clamp_machine_doc_tab();

        self.refresh_hardware();
        self.refresh_connections();
    }

    pub fn visible_tabs(&self) -> Vec<Tab> {
        Tab::ALL
            .into_iter()
            .filter(|t| *t != Tab::Hardware || !self.hardware_cards.is_empty())
            .collect()
    }
    pub fn cycle_tab(&mut self, forward: bool) {
        let tabs = self.visible_tabs();
        let pos = tabs.iter().position(|t| *t == self.tab).unwrap_or_default();
        let step = if forward { 1 } else { tabs.len() - 1 };
        self.set_tab(tabs[(pos + step) % tabs.len()]);
    }
    pub fn selected_card(&self) -> Option<&ControlCard> {
        match self.tab {
            Tab::Hardware => self.hardware_cards.get(self.hardware_idx),
            Tab::Network => match self.network_items.get(self.network_idx)? {
                NetworkItemKind::Connection(i) => self.connection_cards.get(*i),
                _ => None,
            },
            _ => None,
        }
    }
    pub fn refresh_hardware(&mut self) {
        self.hardware_cards = adapters::hardware(&self.snapshot.host);
        self.hardware_idx = self
            .hardware_idx
            .min(self.hardware_cards.len().saturating_sub(1));
        if self.hardware_cards.is_empty() && self.tab == Tab::Hardware {
            self.set_tab(Tab::Network);
        }
    }
    pub fn refresh_connections(&mut self) {
        let mut prev_net_item = self.network_items.get(self.network_idx).cloned();
        let (cards, parts) = adapters::connections(self);
        if let Some(NetworkItemKind::Connection(i)) = prev_net_item {
            prev_net_item = self
                .connection_cards
                .get(i)
                .and_then(|old| cards.iter().position(|c| c.id == old.id))
                .map(NetworkItemKind::Connection);
        }
        self.connection_cards = cards;
        self.topology = TopologyGraph::build(self, parts);
        let net = &self.snapshot.network;
        let mut net_items: Vec<_> = (0..self.connection_cards.len())
            .map(NetworkItemKind::Connection)
            .collect();
        if self.snapshot.herdr.dev_selected {
            for entry in &self.snapshot.herdr.entries {
                net_items.push(NetworkItemKind::HerdrFederation(entry.key.clone()));
            }
        }
        net_items.push(NetworkItemKind::LocalHost);
        for p in &net.peers {
            net_items.push(NetworkItemKind::Peer(p.name.clone()));
        }
        self.network_items = net_items;
        if self.network_items.is_empty() {
            self.network_idx = 0;
        } else if self.user_interacted
            && let Some(prev) = prev_net_item
            && let Some(pos) = self.network_items.iter().position(|k| k == &prev)
        {
            self.network_idx = pos;
        } else if !self.user_interacted {
            self.network_idx = 0;
        } else {
            self.network_idx = self.network_idx.min(self.network_items.len() - 1);
        }

        let now = Instant::now();
        for iface in &net.underlay.interfaces {
            self.iface_rates
                .entry(iface.name.clone())
                .or_insert_with(|| InterfaceRateState::new(iface.rx_bytes, iface.tx_bytes, now));
        }
        for card in &self.connection_cards {
            if let (Some(key), Some(ms)) = (&card.latency_key, card.rtt_ms) {
                let series = self.latency_history.entry(key.clone()).or_default();
                if series.samples.is_empty() {
                    series.push(Some(ms));
                }
            }
        }
        for p in &net.peers {
            if let Some(ms) = p.rtt_ms {
                let series = self.latency_history.entry(p.name.clone()).or_default();
                if series.samples.is_empty() {
                    series.push(Some(ms));
                }
            }
        }
    }

    pub fn sample_interface_rates(&mut self, counters: &BTreeMap<String, NetDevBytes>) {
        let now = Instant::now();
        for iface in &mut self.snapshot.network.underlay.interfaces {
            if let Some(c) = counters.get(&iface.name) {
                iface.rx_bytes = c.rx_bytes;
                iface.tx_bytes = c.tx_bytes;
                self.iface_rates
                    .entry(iface.name.clone())
                    .and_modify(|st| st.update(c.rx_bytes, c.tx_bytes, now))
                    .or_insert_with(|| InterfaceRateState::new(c.rx_bytes, c.tx_bytes, now));
            }
        }
        self.last_rate_at = Some(now);
    }

    pub fn apply_herdr_probe_update(&mut self, upd: HerdrProbeUpdate) {
        if let Some(err) = upd.error {
            self.status_msg = Some(format!("Herdr probe failed: {err}"));
            return;
        }
        for entry in &mut self.snapshot.herdr.entries {
            if let Some(id) = entry.profile_id.as_deref()
                && let Some((status, err)) = upd.probes.get(id)
            {
                entry.probe_status = Some(status.clone());
                entry.probe_error = err.clone();
            }
        }
        self.snapshot.herdr.probed = true;
        self.status_msg = Some(format!(
            "Probed {} Herdr SSH machine(s).",
            upd.probes.len()
        ));
    }

    pub fn apply_upgrade_probe_update(&mut self, upd: UpgradeProbeUpdate) {
        let by_key: BTreeMap<(&str, &str), &crate::upgrade::Item> = upd
            .items
            .iter()
            .map(|it| ((it.layer.as_str(), it.id.as_str()), it))
            .collect();
        for row in &mut self.toolchain_rows {
            if let Some(it) = by_key.get(&(row.layer, row.id.as_str())) {
                row.upgrade_status = Some(it.status.clone());
                row.upgrade_new = it.new.clone();
                row.upgrade_note = it.note.clone();
                row.upgrade_bump = it.bump.clone();
            } else {
                row.upgrade_status = None;
                row.upgrade_new = None;
                row.upgrade_note = None;
                row.upgrade_bump = None;
            }
        }
        self.upgrade_probe_summary = Some(upd.summary.clone());
        self.status_msg = Some(upd.summary);
        self.clamp_tools_idx();
    }

    pub fn clear_upgrade_badges(&mut self) {
        for row in &mut self.toolchain_rows {
            row.upgrade_status = None;
            row.upgrade_new = None;
            row.upgrade_note = None;
            row.upgrade_bump = None;
        }
        self.upgrade_probe_summary = None;
        self.clamp_tools_idx();
    }

    pub fn selected_herdr_entry(&self) -> Option<&HerdrFederationEntry> {
        let Some(NetworkItemKind::HerdrFederation(key)) = self.network_items.get(self.network_idx)
        else {
            return None;
        };
        self.snapshot.herdr.entries.iter().find(|e| &e.key == key)
    }

    pub fn selected_machine_entry(&self) -> Option<&MachineListEntry> {
        self.machine_entries.get(self.machine_idx)
    }

    pub fn selected_machine_docs(&self) -> MachineDocAvailability {
        match self.selected_machine_entry() {
            Some(MachineListEntry::Host(name)) => self
                .machine_docs
                .get(name)
                .cloned()
                .unwrap_or(MachineDocAvailability::NoSkillDocs),
            Some(MachineListEntry::SharedNetwork) => self.shared_network_docs.clone(),
            None => MachineDocAvailability::NoSkillDocs,
        }
    }

    pub fn active_machine_doc_page(&self) -> Option<MachineDocPage> {
        match self.selected_machine_docs() {
            MachineDocAvailability::Available(pages) if !pages.is_empty() => pages
                .get(self.machine_doc_tab_idx.min(pages.len() - 1))
                .cloned(),
            _ => None,
        }
    }

    pub fn clamp_machine_doc_tab(&mut self) {
        let count = match self.selected_machine_docs() {
            MachineDocAvailability::Available(pages) => pages.len(),
            _ => 0,
        };
        if count == 0 {
            self.machine_doc_tab_idx = 0;
        } else {
            self.machine_doc_tab_idx = self.machine_doc_tab_idx.min(count - 1);
        }
    }

    pub fn next_machine_doc_page(&mut self) {
        if let MachineDocAvailability::Available(pages) = self.selected_machine_docs()
            && pages.len() > 1
        {
            self.machine_doc_tab_idx = (self.machine_doc_tab_idx + 1) % pages.len();
            self.inspector_scroll = 0;
        }
    }

    pub fn prev_machine_doc_page(&mut self) {
        if let MachineDocAvailability::Available(pages) = self.selected_machine_docs()
            && pages.len() > 1
        {
            self.machine_doc_tab_idx = (self.machine_doc_tab_idx + pages.len() - 1) % pages.len();
            self.inspector_scroll = 0;
        }
    }

    pub fn filtered_tool_items(&self) -> Vec<ToolItemKind> {
        let q = self.tools_filter.trim().to_ascii_lowercase();
        let mut out = Vec::new();
        let ag = &self.snapshot.report.checks.agents;
        for &name in &AGENT_NAMES {
            let matches_agent = if q.is_empty() {
                true
            } else {
                let bin = ag
                    .agents
                    .get(name)
                    .and_then(|e| e.binary.as_deref())
                    .unwrap_or("");
                name.to_ascii_lowercase().contains(&q)
                    || "agent".contains(&q)
                    || bin.to_ascii_lowercase().contains(&q)
            };
            if matches_agent {
                out.push(ToolItemKind::Agent(name));
            }
        }
        for (i, r) in self.toolchain_rows.iter().enumerate() {
            let matches_row = if q.is_empty() {
                true
            } else {
                r.id.to_ascii_lowercase().contains(&q)
                    || r.layer.to_ascii_lowercase().contains(&q)
                    || r.category.to_ascii_lowercase().contains(&q)
                    || r.detail.to_ascii_lowercase().contains(&q)
                    || r.status.to_ascii_lowercase().contains(&q)
                    || r.upgrade_status
                        .as_deref()
                        .is_some_and(|s| s.to_ascii_lowercase().contains(&q))
                    || (q == "outdated"
                        && matches!(
                            r.upgrade_status.as_deref(),
                            Some("available" | "estimated" | "cooldown")
                        ))
            };
            if matches_row {
                out.push(ToolItemKind::Toolchain(i));
            }
        }
        out
    }

    pub fn clamp_tools_idx(&mut self) {
        let count = self.filtered_tool_items().len();
        if count == 0 {
            self.tools_idx = 0;
        } else {
            self.tools_idx = self.tools_idx.min(count - 1);
        }
    }

    pub fn selected_tool_item(&self) -> Option<ToolItemKind> {
        self.filtered_tool_items().get(self.tools_idx).copied()
    }

    pub fn set_tab(&mut self, tab: Tab) {
        let tab = if tab == Tab::Hardware && self.hardware_cards.is_empty() {
            Tab::Network
        } else {
            tab
        };
        if self.tab != tab {
            self.tab = tab;
            self.inspector_scroll = 0;
            self.filter_active = false;
        }
    }

    /// True only when Theme Studio is highlighting a theme other than the active one.
    pub fn is_previewing_other_theme(&self) -> bool {
        self.tab == Tab::Themes
            && self
                .themes
                .get(self.theme_idx)
                .is_some_and(|item| !item.active)
    }

    pub fn active_palette(&self) -> TuiTheme {
        // On the Themes tab, live-preview the currently highlighted theme.
        if self.tab == Tab::Themes
            && let Some(item) = self.themes.get(self.theme_idx)
        {
            return item.palette;
        }
        self.active_theme_palette
    }

    pub fn expire_toast(&mut self) {
        let elapsed = self.tick.wrapping_sub(self.toast_tick);
        self.toast_tick = self.tick;
        if self.last_toast != self.status_msg {
            self.last_toast.clone_from(&self.status_msg);
            self.toast_age = 0;
        } else if self.status_msg.is_some()
            && !(self.refreshing
                || self.probe_in_flight
                || self.herdr_probe_in_flight
                || self.upgrade_probe_in_flight)
        {
            // Periodic network probes pause the clock rather than restarting it.
            self.toast_age = self.toast_age.saturating_add(elapsed);
            if self.toast_age >= 55 {
                self.status_msg = None;
                self.last_toast = None;
            }
        }
    }

    pub fn select_row(&mut self, idx: usize) {
        self.inspector_scroll = 0;
        match self.tab {
            Tab::Network => self.network_idx = idx,
            Tab::Hardware => self.hardware_idx = idx,
            Tab::Machines => {
                if self.machine_idx != idx {
                    self.machine_doc_tab_idx = 0;
                }
                self.machine_idx = idx;
            }
            Tab::Safety => self.safety_idx = idx,
            Tab::Tools => self.tools_idx = idx,
            Tab::Themes => self.theme_idx = idx,
        }
    }

    pub fn move_down(&mut self) {
        self.inspector_scroll = 0;
        match self.tab {
            Tab::Network if !self.network_items.is_empty() => {
                self.network_idx = (self.network_idx + 1) % self.network_items.len();
            }
            Tab::Hardware if !self.hardware_cards.is_empty() => {
                self.hardware_idx = (self.hardware_idx + 1) % self.hardware_cards.len();
            }
            Tab::Machines if !self.machine_entries.is_empty() => {
                self.machine_idx = (self.machine_idx + 1) % self.machine_entries.len();
                self.machine_doc_tab_idx = 0;
            }
            Tab::Safety => {
                self.safety_idx = (self.safety_idx + 1) % SafetySection::ALL.len();
            }
            Tab::Tools => {
                let n = self.filtered_tool_items().len();
                if n > 0 {
                    self.tools_idx = (self.tools_idx + 1) % n;
                }
            }
            Tab::Themes if !self.themes.is_empty() => {
                self.theme_idx = (self.theme_idx + 1) % self.themes.len();
            }
            _ => {}
        }
    }

    pub fn move_up(&mut self) {
        self.inspector_scroll = 0;
        match self.tab {
            Tab::Network if !self.network_items.is_empty() => {
                let n = self.network_items.len();
                self.network_idx = (self.network_idx + n - 1) % n;
            }
            Tab::Hardware if !self.hardware_cards.is_empty() => {
                let n = self.hardware_cards.len();
                self.hardware_idx = (self.hardware_idx + n - 1) % n;
            }
            Tab::Machines if !self.machine_entries.is_empty() => {
                let n = self.machine_entries.len();
                self.machine_idx = (self.machine_idx + n - 1) % n;
                self.machine_doc_tab_idx = 0;
            }
            Tab::Safety => {
                let n = SafetySection::ALL.len();
                self.safety_idx = (self.safety_idx + n - 1) % n;
            }
            Tab::Tools => {
                let n = self.filtered_tool_items().len();
                if n > 0 {
                    self.tools_idx = (self.tools_idx + n - 1) % n;
                }
            }
            Tab::Themes if !self.themes.is_empty() => {
                self.theme_idx = (self.theme_idx + self.themes.len() - 1) % self.themes.len();
            }
            _ => {}
        }
    }

    pub fn tab_at_column(&self, col: u16) -> Option<Tab> {
        self.visible_tab_bounds
            .iter()
            .find(|&&(_, start, end)| col >= start && col < end)
            .map(|&(tab, _, _)| tab)
    }

    pub fn selected_peer_has_mux(&self) -> bool {
        let Some(NetworkItemKind::Peer(name)) = self.network_items.get(self.network_idx) else {
            return false;
        };
        self.snapshot
            .network
            .peers
            .iter()
            .find(|p| p.name == *name)
            .is_some_and(|p| p.mux_state != crate::network::MuxState::None)
    }

    pub fn scroll_inspector_down(&mut self, lines: u16) {
        self.inspector_scroll = self
            .inspector_scroll
            .saturating_add(lines)
            .min(self.inspector_max_scroll);
    }

    pub fn scroll_inspector_up(&mut self, lines: u16) {
        self.inspector_scroll = self.inspector_scroll.saturating_sub(lines);
    }
}
