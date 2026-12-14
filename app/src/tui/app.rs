use crate::doctor::home_dir;
use crate::herdr::{HerdrFederationEntry, HerdrProbeUpdate};
use crate::model::{FullSnapshot, ThemeSpec};
use crate::network::{InterfaceRateState, LatencySeries, ProbeUpdate, read_proc_net_dev};
use crate::tui::docs::{
    MachineDocAvailability, MachineDocPage, discover_machine_docs, discover_shared_network_docs,
};
use crate::tui::theme::TuiTheme;
use crate::ui::Glyphs;
use ratatui::layout::Rect;
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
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

    pub fn number(self) -> &'static str {
        match self {
            Tab::Network => "1",
            Tab::Hardware => "2",
            Tab::Machines => "3",
            Tab::Safety => "4",
            Tab::Tools => "5",
            Tab::Themes => "6",
        }
    }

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

    pub fn icon(self, g: Glyphs) -> &'static str {
        match self {
            Tab::Network => g.tab_network,
            Tab::Hardware => g.tab_hardware,
            Tab::Machines => g.tab_machines,
            Tab::Safety => g.tab_safety,
            Tab::Tools => g.tab_tools,
            Tab::Themes => g.tab_themes,
        }
    }

    pub fn index(self) -> usize {
        match self {
            Tab::Network => 0,
            Tab::Hardware => 1,
            Tab::Machines => 2,
            Tab::Safety => 3,
            Tab::Tools => 4,
            Tab::Themes => 5,
        }
    }

    pub fn next(self) -> Self {
        Self::ALL[(self.index() + 1) % Self::ALL.len()]
    }

    pub fn prev(self) -> Self {
        Self::ALL[(self.index() + Self::ALL.len() - 1) % Self::ALL.len()]
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PauseMode {
    Always,
    OnError,
    Never,
}

#[derive(Debug, Clone)]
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
    pub items: Vec<crate::upgrade::PlanItemDto>,
    pub summary: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HardwareControlKind {
    Keymap,
    Dgpu,
    Battery,
    Refresh,
    Logid,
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
    Vpn,
    Wg,
    Tunnel,
    Alma,
    HerdrFederation(String),
    LocalHost,
    Peer(String),
}

impl NetworkItemKind {
    pub fn is_connection(&self) -> bool {
        matches!(self, Self::Vpn | Self::Wg | Self::Tunnel | Self::Alma)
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

pub struct App {
    pub snapshot: FullSnapshot,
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
    pub hardware_controls: Vec<HardwareControlKind>,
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
    pub has_nerd_icons: bool,
    pub refreshing: bool,
    pub initial_hydrating: bool,
    pub user_interacted: bool,
    pub tick: usize,
    pub status_msg: Option<String>,
    pub should_quit: bool,
    pub pending_action: Option<PendingAction>,
    pub show_help: bool,
}

pub const AGENT_NAMES: [&str; 4] = ["claude", "codex", "agy", "pi"];

impl App {
    pub fn new(snapshot: FullSnapshot) -> Self {
        let glyphs = Glyphs::detect();
        let has_nerd_icons = !glyphs.tab_network.is_empty();
        let mut app = Self {
            snapshot,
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
            hardware_controls: Vec::new(),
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
            has_nerd_icons,
            refreshing: false,
            initial_hydrating: false,
            user_interacted: false,
            tick: 0,
            status_msg: None,
            should_quit: false,
            pending_action: None,
            show_help: false,
        };
        app.rebuild_derived(true);
        app
    }

    pub fn update_snapshot(&mut self, snapshot: FullSnapshot) {
        self.snapshot = snapshot;
        self.refreshing = false;
        self.initial_hydrating = false;
        self.machine_doc_cache.clear();
        self.rebuild_derived(false);
    }

    pub fn update_snapshot_initial(&mut self, snapshot: FullSnapshot) {
        self.snapshot = snapshot;
        self.refreshing = false;
        self.initial_hydrating = false;
        self.machine_doc_cache.clear();
        self.rebuild_derived(!self.user_interacted);
    }

    fn rebuild_derived(&mut self, select_defaults: bool) {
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
                        active: slug == &active_theme,
                    });
                }
            }
        }
        self.themes = themes;
        if select_defaults {
            if let Some(pos) = self.themes.iter().position(|t| t.active) {
                self.theme_idx = pos;
            }
        } else if !self.themes.is_empty() {
            self.theme_idx = self.theme_idx.min(self.themes.len() - 1);
        }

        // Build unified 4-layer toolchain rows (mise + pixi + dotfiles-fetch + sheldon),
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
        let compiled_cat = crate::upgrade::load_compiled_upgrade_catalog();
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
                        .and_then(|cat| cat.targets.iter().find(|t| t.layer == "mise" && t.id == *tool_id))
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
        // Append pixi + sheldon layers from compiled upgrade_catalog SSOT (reconcile.json)
        let mut seen_pixi = std::collections::BTreeSet::new();
        if let Some(ref cat) = compiled_cat {
            for t in &cat.targets {
                if t.layer == "pixi" && seen_pixi.insert(t.id.clone()) {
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
                category: if item.kind == "font" {
                    "font"
                } else if item.kind == "plugin" {
                    "plugin"
                } else {
                    "fetch"
                },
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
            let mut seen_sheldon = std::collections::BTreeSet::new();
            for t in &cat.targets {
                if t.layer == "sheldon" && seen_sheldon.insert(t.id.clone()) {
                    let b = prev_badges
                        .get(&("sheldon", t.id.clone()))
                        .cloned()
                        .unwrap_or_default();
                    rows.push(ToolchainRow {
                        layer: "sheldon",
                        category: "zsh",
                        id: t.id.clone(),
                        detail: if t.description.is_empty() {
                            "sheldon zsh plugin".to_string()
                        } else {
                            t.description.clone()
                        },
                        status: "plugin".to_string(),
                        ok: true,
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

        // Build Tab 3 machine catalog (physical hosts, virtual profiles, then shared network docs)
        // and discover each machine's `machines` skill reference pages.
        let prev_entry = self.machine_entries.get(self.machine_idx).cloned();
        let mut machines = Vec::new();
        let mut machine_docs = BTreeMap::new();
        let home = home_dir();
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
            for (name, spec) in &data.machines {
                machine_docs.insert(
                    name.clone(),
                    discover_machine_docs(&home, name, &spec.docs),
                );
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
        self.machine_docs = machine_docs;
        self.shared_network_docs = discover_shared_network_docs(&home);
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

        // Build Tab 2 hardware controls.
        let h = &self.snapshot.host;
        let mut controls = Vec::new();
        if h.desktop_selected || h.keymap.installed || h.keymap.config_present {
            controls.push(HardwareControlKind::Keymap);
        }
        if h.dgpu.is_some() {
            controls.push(HardwareControlKind::Dgpu);
        }
        if h.battery.is_some() {
            controls.push(HardwareControlKind::Battery);
        }
        if h.refresh.is_some() {
            controls.push(HardwareControlKind::Refresh);
        }
        if h.logid.is_some() {
            controls.push(HardwareControlKind::Logid);
        }
        self.hardware_controls = controls;
        if !self.hardware_controls.is_empty() {
            self.hardware_idx = self.hardware_idx.min(self.hardware_controls.len() - 1);
        } else {
            self.hardware_idx = 0;
        }

        // Build Tab 1 network items: CONNECTIONS, HERDR FEDERATION, HOSTS.
        let prev_net_item = self.network_items.get(self.network_idx).cloned();
        let net = &self.snapshot.network;
        let mut net_items = Vec::new();
        if net.vpn.is_some() {
            net_items.push(NetworkItemKind::Vpn);
        }
        if net.wg.is_some() {
            net_items.push(NetworkItemKind::Wg);
        }
        if net.tunnel.is_some() {
            net_items.push(NetworkItemKind::Tunnel);
        }
        if net.alma.is_some() {
            net_items.push(NetworkItemKind::Alma);
        }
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
        if let Some(vs) = &net.vpn
            && let Some(e) = vs.entries.first()
            && let Some(ms) = e.rtt_ms
        {
            let series = self.latency_history.entry("vpn".to_string()).or_default();
            if series.samples.is_empty() {
                series.push(Some(ms as f64));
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
        if let Some(a) = &net.alma
            && let Some(ms) = a.rtt_ms
        {
            let series = self
                .latency_history
                .entry("alma-relay".to_string())
                .or_default();
            if series.samples.is_empty() {
                series.push(Some(ms));
            }
        }
    }

    pub fn sample_interface_rates(&mut self) {
        let now = Instant::now();
        let counters = read_proc_net_dev();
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

    pub fn apply_probe_update(&mut self, upd: ProbeUpdate) {
        self.probe_in_flight = false;
        self.last_probe_at = Some(Instant::now());
        for (key, rtt) in upd.rtts {
            self.latency_history.entry(key.clone()).or_default().push(rtt);
            if key == "alma-relay" {
                if let Some(a) = &mut self.snapshot.network.alma {
                    a.rtt_ms = rtt;
                }
            } else if let Some(peer) = self
                .snapshot
                .network
                .peers
                .iter_mut()
                .find(|p| p.name == key)
            {
                peer.rtt_ms = rtt;
            }
        }
        for peer in &mut self.snapshot.network.peers {
            if let Some(mux) = upd.mux_states.get(&peer.name) {
                peer.mux_state = mux.clone();
            }
            if let Some(pids) = upd.mosh_by_peer.get(&peer.name) {
                peer.mosh_pids = pids.clone();
            }
        }
        if let Some(vs) = &mut self.snapshot.network.vpn
            && let Some(e) = vs.entries.first_mut()
            && let Some(st) = upd.vpn_state
        {
            e.state = st;
            e.transport = upd.vpn_transport;
            e.detail = upd.vpn_detail;
            e.address = upd.vpn_address;
            if let Some(svc) = upd.vpn_service_state {
                e.service_state = svc;
            }
            e.rtt_ms = upd.vpn_rtt_ms;
            if let Some(ms) = upd.vpn_rtt_ms {
                self.latency_history
                    .entry("vpn".to_string())
                    .or_default()
                    .push(Some(ms as f64));
            }
        }
        if let Some(active) = upd.wg_active
            && let Some(wg) = &mut self.snapshot.network.wg
        {
            wg.active = active;
        }
        if let Some(mut live_alma) = upd.alma {
            if live_alma.rtt_ms.is_none()
                && live_alma.active
                && let Some(prev) = &self.snapshot.network.alma
            {
                live_alma.rtt_ms = prev.rtt_ms;
            }
            if !live_alma.active {
                live_alma.rtt_ms = None;
            }
            self.snapshot.network.alma = Some(live_alma);
        }
    }

    pub fn apply_herdr_probe_update(&mut self, upd: HerdrProbeUpdate) {
        self.herdr_probe_in_flight = false;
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
        self.upgrade_probe_in_flight = false;
        let by_key: BTreeMap<(&str, &str), &crate::upgrade::PlanItemDto> = upd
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
            MachineDocAvailability::Available(pages) if !pages.is_empty() => {
                pages.get(self.machine_doc_tab_idx.min(pages.len() - 1)).cloned()
            }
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

    pub fn read_machine_doc_cached(&mut self, path: &Path) -> Result<String, String> {
        if let Some(cached) = self.machine_doc_cache.get(path) {
            return cached.clone();
        }
        let res = fs::read_to_string(path).map_err(|e| format!("{e}"));
        self.machine_doc_cache
            .insert(path.to_path_buf(), res.clone());
        res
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
            return TuiTheme::from_spec(&item.spec);
        }
        let active_name = self
            .snapshot
            .report
            .checks
            .chezmoi
            .theme
            .as_deref()
            .unwrap_or("");
        if let Some(spec) = self
            .snapshot
            .data
            .as_ref()
            .and_then(|d| d.themes.get(active_name))
        {
            return TuiTheme::from_spec(spec);
        }
        TuiTheme::default()
    }

    pub fn move_down(&mut self) {
        self.inspector_scroll = 0;
        match self.tab {
            Tab::Network if !self.network_items.is_empty() => {
                self.network_idx = (self.network_idx + 1) % self.network_items.len();
            }
            Tab::Hardware if !self.hardware_controls.is_empty() => {
                self.hardware_idx = (self.hardware_idx + 1) % self.hardware_controls.len();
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
            Tab::Hardware if !self.hardware_controls.is_empty() => {
                let n = self.hardware_controls.len();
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
