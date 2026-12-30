use super::{adapters, cards::ControlCard, topology::TopologyGraph};
use crate::herdr::{HerdrFederationEntry, HerdrOrigin, HerdrProbeUpdate};
use crate::model::{FullSnapshot, ThemeSpec};
use crate::network::{InterfaceRateState, LatencySeries, NetDevBytes};
use crate::tui::docs::{MachineDocAvailability, MachineDocPage};
use crate::tui::theme::TuiTheme;
use crate::ui::Glyphs;
use crate::upgrade::{Catalog, Layer};
use ratatui::layout::Rect;
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::time::Instant;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tab {
    Network,
    Hardware,
    Software,
    Machines,
    Agents,
    Safety,
    Themes,
}

impl Tab {
    pub const ALL: [Tab; 7] = [
        Tab::Network,
        Tab::Hardware,
        Tab::Software,
        Tab::Machines,
        Tab::Agents,
        Tab::Safety,
        Tab::Themes,
    ];

    pub fn label(self) -> &'static str {
        match self {
            Tab::Network => "Network",
            Tab::Hardware => "Hardware",
            Tab::Machines => "Machines",
            Tab::Safety => "Safety",
            Tab::Agents => "Agents",
            Tab::Software => "Software",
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
    RunProvider {
        label: String,
        provider_id: String,
        action_id: String,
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

#[derive(Debug, Clone, Default)]
pub struct ToolchainRow {
    pub tags: crate::model::Tags,
    pub layer: &'static str,
    pub category: &'static str,
    pub id: String,
    pub detail: String,
    pub status: String,
    pub ok: bool,
    pub upgrade: Option<crate::upgrade::Item>,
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
    JailDefaults,
    Agent(&'static str),
    Toolchain(usize),
}

#[derive(Clone, Copy)]
pub enum ClickTarget {
    Tab(Tab),
    Row(usize),
    MachinePage(usize),
    Collection(usize),
}

#[derive(Default)]
pub(super) struct Browser {
    pub index: usize,
    pub query: String,
    pub before_search: Option<usize>,
}

pub(super) struct Toast {
    raw: String,
    masked: Option<String>,
}

impl From<String> for Toast {
    fn from(raw: String) -> Self {
        Self { raw, masked: None }
    }
}

impl Toast {
    pub fn private(raw: String, masked: String) -> Self {
        Self { raw, masked: Some(masked) }
    }

    fn display(&self, mask: bool) -> &str {
        if mask { self.masked.as_ref().unwrap_or(&self.raw) } else { &self.raw }
    }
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
    pub(super) software: Browser,
    pub(super) agents: Browser,
    pub(super) jail_panel: super::widgets::FocusList,
    pub(super) jail_missing: Vec<bool>,
    pub(super) library: super::software::Library,
    pub theme_idx: usize,
    pub(super) theme_generation: u64,
    pub(super) pending_g: Option<Instant>,
    pub inspector_scroll: u16,
    pub inspector_max_scroll: u16,
    pub visible_tab_bounds: Vec<(Tab, u16, u16)>,
    pub click_targets: Vec<(Rect, ClickTarget)>,
    pub help_modal_rect: Rect,
    pub active_theme_palette: TuiTheme,
    pub inspector_rect: Rect,
    pub topology_rect: Rect,
    pub filter_active: bool,
    pub themes: Vec<ThemeListItem>,
    pub toolchain_rows: Vec<ToolchainRow>,
    pub(super) inventory: super::software::Inventory,
    pub(super) pending_z: Option<Instant>,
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
    last_toast: Option<Toast>,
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
            software: Browser::default(),
            agents: Browser::default(),
            jail_panel: Default::default(),
            jail_missing: Vec::new(),
            library: Default::default(),
            theme_idx: 0,
            theme_generation: 0,
            pending_g: None,
            inspector_scroll: 0,
            inspector_max_scroll: 0,
            visible_tab_bounds: Vec::new(),
            click_targets: Vec::new(),
            help_modal_rect: Rect::default(),
            active_theme_palette: TuiTheme::default(),
            inspector_rect: Rect::default(),
            topology_rect: Rect::default(),
            filter_active: false,
            themes: Vec::new(),
            toolchain_rows: Vec::new(),
            inventory: Default::default(),
            pending_z: None,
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
        app.rebuild_derived(true, None);
        app
    }

    pub fn update_snapshot(&mut self, snapshot: FullSnapshot, catalog: Option<Catalog>) {
        let select_defaults = self.initial_hydrating && !self.user_interacted;
        self.theme_generation = self.theme_generation.wrapping_add(1);
        let previous = std::mem::replace(&mut self.snapshot, snapshot);
        self.reset_peer_latency(&previous.network.peers);
        self.sync_jail_panel();
        self.machine_doc_cache.clear();
        self.rebuild_derived(select_defaults, catalog);
    }

    pub(super) fn activate_theme(&mut self, slug: String) {
        if let Some(data) = &mut self.snapshot.data {
            data.theme.clone_from(&slug);
        }
        for item in &mut self.themes {
            item.active = item.slug == slug;
            if item.active {
                self.active_theme_palette = item.palette;
            }
        }
        self.snapshot.report.checks.chezmoi.theme = Some(slug);
    }

    fn rebuild_derived(&mut self, select_defaults: bool, compiled_cat: Option<Catalog>) {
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

        // Keep probe results attached to the same source and ID across refreshes.
        let mut badges: BTreeMap<_, _> = self
            .toolchain_rows
            .drain(..)
            .filter_map(|r| Some(((r.layer, r.id), r.upgrade?)))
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
            rows.push(ToolchainRow {
                layer: "mise",
                category: "mise",
                id: tool_id.clone(),
                detail: spec_info,
                status: if missing { "missing shim" } else { "installed" }.to_string(),
                ok: !missing,
                ..Default::default()
            });
        }
        if let Some(cat) = compiled_cat {
            for t in &cat.targets {
                let (category, fallback) = match t.layer {
                    Layer::Pixi if t.kind == "self" => ("manager", "Pixi package manager"),
                    Layer::Pixi => ("pixi", "pixi global environment"),
                    Layer::Sheldon => ("zsh", "sheldon zsh plugin"),
                    _ => continue,
                };
                let layer = t.layer.name();
                rows.push(ToolchainRow {
                    layer,
                    category,
                    id: t.id.clone(),
                    detail: if t.description.is_empty() {
                        fallback.into()
                    } else {
                        t.description.clone()
                    },
                    ..Default::default()
                });
            }
        }
        for item in &self.snapshot.fetch_items {
            if !item.selected {
                continue;
            }
            let ok = item.installed_version.is_some();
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
                ..Default::default()
            });
        }
        self.inventory
            .complete(&mut rows, &self.snapshot, &mut self.library);
        for row in &mut rows {
            row.upgrade = badges.remove(&(row.layer, row.id.clone()));
        }
        self.toolchain_rows = rows;
        self.clamp_tools_idx();

        // Concrete hosts, public profiles, then shared network docs.
        let prev_entry = self.machine_entries.get(self.machine_idx).cloned();
        let mut machines = Vec::new();
        if let Some(data) = &self.snapshot.data {
            for name in data.hosts.keys() {
                machines.push(name.clone());
            }
            for name in data.profiles.keys() {
                if !data.hosts.contains_key(name) {
                    machines.push(name.clone());
                }
            }
        }
        let mut entries: Vec<MachineListEntry> = machines
            .iter()
            .cloned()
            .map(MachineListEntry::Host)
            .collect();
        let has_declared_docs = self.snapshot.data.as_ref().is_some_and(|data| {
            data.hosts
                .values()
                .any(|spec| !spec.docs.trim().is_empty())
        });
        let has_shared_docs = matches!(
            &self.shared_network_docs,
            MachineDocAvailability::Available(pages) if !pages.is_empty()
        );
        if has_declared_docs || has_shared_docs {
            entries.push(MachineListEntry::SharedNetwork);
        }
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
        let prev_id = self
            .hardware_cards
            .get(self.hardware_idx)
            .map(|c| c.id.clone());
        self.hardware_cards = adapters::hardware(&self.snapshot.host);
        if let Some(prev) = prev_id
            && let Some(pos) = self.hardware_cards.iter().position(|c| c.id == prev)
        {
            self.hardware_idx = pos;
        } else {
            self.hardware_idx = self
                .hardware_idx
                .min(self.hardware_cards.len().saturating_sub(1));
        }
        if self.hardware_cards.is_empty() && self.tab == Tab::Hardware {
            self.set_tab(Tab::Network);
        }
    }
    // RTT samples belong to one endpoint and route, not just an SSH alias.
    pub(super) fn reset_peer_latency(&mut self, previous: &[crate::network::PeerStatus]) {
        let net = &mut self.snapshot.network;
        for old in previous {
            let Some(index) = net.peers.iter().position(|p| p.name == old.name) else {
                self.latency_history.remove(&old.name);
                continue;
            };
            let peer = &net.peers[index];
            if peer.unrouted(net)
                || peer.hostname != old.hostname
                || peer.port != old.port
                || peer.route_class != old.route_class
                || peer.proxy_anchor != old.proxy_anchor
            {
                self.latency_history.remove(&old.name);
                net.peers[index].rtt_ms = None;
            }
        }
    }

    pub fn refresh_connections(&mut self) {
        let mut prev_net_item = self.network_items.get(self.network_idx).cloned();
        self.topology = TopologyGraph::build(self, adapters::topology(self));
        let cards = adapters::connections(self);
        if let Some(NetworkItemKind::Connection(i)) = prev_net_item {
            prev_net_item = self
                .connection_cards
                .get(i)
                .and_then(|old| cards.iter().position(|c| c.id == old.id))
                .map(NetworkItemKind::Connection);
        }
        self.connection_cards = cards;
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
            self.network_idx = self
                .network_items
                .iter()
                .position(|k| matches!(k, NetworkItemKind::LocalHost))
                .unwrap_or(0);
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
            if let Some(ms) = p.rtt_ms
                && !p.unrouted(net)
            {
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
            self.show_toast(Toast::private(format!("Herdr probe failed: {err}"), "Herdr probe failed.".into()));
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
        let mut by_key: BTreeMap<_, _> = upd.items.into_iter().map(|it| (it.key.clone(), it)).collect();
        for row in &mut self.toolchain_rows {
            row.upgrade = by_key.remove(&format!("{}:{}", row.layer, row.id));
        }
        self.upgrade_probe_summary = Some(upd.summary.clone());
        self.status_msg = Some(upd.summary);
        self.clamp_tools_idx();
    }

    pub fn clear_upgrade_badges(&mut self) {
        for row in &mut self.toolchain_rows {
            row.upgrade = None;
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

    pub fn herdr_entries_for_peer<'a>(&'a self, peer: &'a str) -> impl Iterator<Item = &'a HerdrFederationEntry> {
        self.snapshot.herdr.entries.iter().filter(move |e| {
            self.snapshot.herdr.dev_selected && e.matches_peer(peer)
        })
    }

    pub fn herdr_peer_badge(&self, peer: &str) -> Option<&'static str> {
        self.herdr_entries_for_peer(peer)
            .max_by_key(|e| (e.saved, e.enabled, e.origin == HerdrOrigin::Required))
            .map(|e| match (e.saved, e.enabled, e.origin) {
                (true, true, _) => "herdr",
                (true, false, _) => "herdr off",
                (false, _, HerdrOrigin::Required) => "herdr missing",
                _ => "herdr ready",
            })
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

    pub(super) fn browser(&self) -> &Browser {
        if self.tab == Tab::Agents {
            &self.agents
        } else {
            &self.software
        }
    }

    pub(super) fn browser_mut(&mut self) -> &mut Browser {
        if self.tab == Tab::Agents {
            &mut self.agents
        } else {
            &mut self.software
        }
    }

    pub(super) fn sync_jail_panel(&mut self) {
        let summary = &self.snapshot.report.checks.agents.jail_overrides;
        if summary.error.is_some() {
            self.jail_panel.leave();
        }
        let ov = &summary.overrides;
        self.jail_missing = ov
            .extra_ro
            .iter()
            .chain(&ov.extra_rw)
            .map(|entry| !std::path::Path::new(&entry.path).is_dir())
            .collect();
        self.jail_panel.clamp(4 + self.jail_missing.len());
    }

    pub fn filtered_tool_items(&self) -> Vec<ToolItemKind> {
        let q = self.browser().query.trim().to_ascii_lowercase();
        if self.tab == Tab::Agents {
            let agents = &self.snapshot.report.checks.agents.agents;
            let defaults = [
                "jail", "defaults", "sandbox", "ssh", "herdr", "x11", "gh", "ro", "rw", "override",
            ]
            .iter()
            .any(|word| word.contains(&q))
            .then_some(ToolItemKind::JailDefaults);
            return defaults
                .into_iter()
                .chain(
                    AGENT_NAMES
                        .into_iter()
                        .filter(|name| {
                            name.contains(&q)
                                || "agent".contains(&q)
                                || agents
                                    .get(*name)
                                    .and_then(|entry| entry.binary.as_ref())
                                    .is_some_and(|bin| bin.to_ascii_lowercase().contains(&q))
                        })
                        .map(ToolItemKind::Agent),
                )
                .collect();
        }
        if q.is_empty() {
            return self.library.groups[self.library.current]
                .members
                .iter()
                .copied()
                .map(ToolItemKind::Toolchain)
                .collect();
        }
        self.toolchain_rows
            .iter()
            .enumerate()
            .filter(|(_, row)| row.matches(&q))
            .map(|(i, _)| ToolItemKind::Toolchain(i))
            .collect()
    }

    pub(super) fn clear_filter(&mut self) {
        self.filter_active = false;
        let list = self.browser_mut();
        list.query.clear();
        if let Some(idx) = list.before_search.take() {
            list.index = idx;
        }
        self.clamp_tools_idx();
        self.inspector_scroll = 0;
    }

    pub fn clamp_tools_idx(&mut self) {
        let last = self.filtered_tool_items().len().saturating_sub(1);
        let list = self.browser_mut();
        list.index = list.index.min(last);
        self.leave_jail_panel_if_unselected();
    }

    fn leave_jail_panel_if_unselected(&mut self) {
        if self.jail_panel.focused && self.selected_tool_item() != Some(ToolItemKind::JailDefaults)
        {
            self.jail_panel.leave();
        }
    }

    pub fn selected_tool_item(&self) -> Option<ToolItemKind> {
        self.filtered_tool_items().get(self.browser().index).copied()
    }

    pub(super) fn browsing_collections(&self) -> bool {
        self.tab == Tab::Software && self.library.focused
    }

    pub(super) fn select_collection(&mut self, id: usize) {
        self.library.focused = true;
        self.filter_active = false;
        if self.library.current != id || !self.software.query.is_empty() {
            self.library.current = id;
            self.software = Browser::default();
        }
        self.inspector_scroll = 0;
    }

    pub fn set_tab(&mut self, tab: Tab) {
        let tab = if tab == Tab::Hardware && self.hardware_cards.is_empty() {
            Tab::Network
        } else {
            tab
        };
        if self.tab != tab {
            self.jail_panel.leave();
            self.tab = tab;
            if tab == Tab::Agents {
                self.sync_jail_panel();
            }
            self.clamp_tools_idx();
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

    pub(super) fn show_toast(&mut self, toast: Toast) {
        self.status_msg = Some(toast.display(self.mask_ips).into());
        self.last_toast = Some(toast);
        self.toast_age = 0;
        self.toast_tick = self.tick;
    }

    pub(super) fn toggle_privacy(&mut self) {
        self.mask_ips = !self.mask_ips;
        self.status_msg = Some(match &self.last_toast {
            Some(t) if t.masked.is_some() && self.status_msg.as_deref() == Some(t.display(!self.mask_ips)) =>
                t.display(self.mask_ips).into(),
            _ if self.mask_ips => "Privacy mask: ON (IPs & skill docs hidden)".into(),
            _ => "Privacy mask: OFF".into(),
        });
    }

    pub fn expire_toast(&mut self) {
        let elapsed = self.tick.wrapping_sub(self.toast_tick);
        self.toast_tick = self.tick;
        if self.last_toast.as_ref().map(|t| t.display(self.mask_ips)) != self.status_msg.as_deref() {
            self.last_toast = self.status_msg.clone().map(Toast::from);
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
            Tab::Software if self.library.focused => {
                if let Some(&id) = self.library.visible().get(idx) {
                    self.select_collection(id);
                }
            }
            Tab::Agents | Tab::Software => self.browser_mut().index = idx,
            Tab::Themes => self.theme_idx = idx,
        }
        self.leave_jail_panel_if_unselected();
    }

    fn position(&self) -> (usize, usize) {
        match self.tab {
            Tab::Network => (self.network_idx, self.network_items.len()),
            Tab::Hardware => (self.hardware_idx, self.hardware_cards.len()),
            Tab::Machines => (self.machine_idx, self.machine_entries.len()),
            Tab::Safety => (self.safety_idx, SafetySection::ALL.len()),
            Tab::Software if self.library.focused => {
                let ids = self.library.visible();
                (
                    ids.iter()
                        .position(|&id| id == self.library.current)
                        .unwrap_or_default(),
                    ids.len(),
                )
            }
            Tab::Agents | Tab::Software => (self.browser().index, self.filtered_tool_items().len()),
            Tab::Themes => (self.theme_idx, self.themes.len()),
        }
    }

    pub(super) fn jump(&mut self, last: bool) {
        let (_, count) = self.position();
        if count > 0 {
            self.select_row(if last { count - 1 } else { 0 });
        }
    }

    pub fn move_down(&mut self) {
        let (i, count) = self.position();
        if count > 0 {
            self.select_row((i + 1) % count);
        }
    }

    pub fn move_up(&mut self) {
        let (i, count) = self.position();
        if count > 0 {
            self.select_row((i + count - 1) % count);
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
