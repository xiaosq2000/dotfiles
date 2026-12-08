use crate::herdr::{HerdrFederationEntry, HerdrProbeUpdate};
use crate::model::{FullSnapshot, ThemeSpec};
use crate::network::{InterfaceRateState, LatencySeries, ProbeUpdate, read_proc_net_dev};
use crate::tui::theme::TuiTheme;
use crate::ui::Glyphs;
use ratatui::layout::Rect;
use std::collections::BTreeMap;
use std::time::Instant;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tab {
    Overview,
    Network,
    Host,
    Agents,
    Toolchain,
    Themes,
    Machines,
}

impl Tab {
    pub const ALL: [Tab; 7] = [
        Tab::Overview,
        Tab::Network,
        Tab::Host,
        Tab::Agents,
        Tab::Toolchain,
        Tab::Themes,
        Tab::Machines,
    ];

    pub fn number(self) -> &'static str {
        match self {
            Tab::Overview => "1",
            Tab::Network => "2",
            Tab::Host => "3",
            Tab::Agents => "4",
            Tab::Toolchain => "5",
            Tab::Themes => "6",
            Tab::Machines => "7",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Tab::Overview => "Overview",
            Tab::Network => "Network",
            Tab::Host => "Host",
            Tab::Agents => "Agents",
            Tab::Toolchain => "Toolchain",
            Tab::Themes => "Themes",
            Tab::Machines => "Machines",
        }
    }

    pub fn icon(self, g: Glyphs) -> &'static str {
        match self {
            Tab::Overview => g.tab_overview,
            Tab::Network => g.tab_network,
            Tab::Host => g.tab_host,
            Tab::Agents => g.tab_agents,
            Tab::Toolchain => g.tab_toolchain,
            Tab::Themes => g.tab_themes,
            Tab::Machines => g.tab_machines,
        }
    }

    pub fn index(self) -> usize {
        match self {
            Tab::Overview => 0,
            Tab::Network => 1,
            Tab::Host => 2,
            Tab::Agents => 3,
            Tab::Toolchain => 4,
            Tab::Themes => 5,
            Tab::Machines => 6,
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
    pub category: &'static str,
    pub id: String,
    pub detail: String,
    pub status: String,
    pub ok: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HostControlKind {
    Keymap,
    Dgpu,
    Battery,
    Refresh,
    Logid,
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
    LocalHost,
    Vpn,
    Wg,
    Tunnel,
    Alma,
    Peer(String),
}

impl NetworkItemKind {
    pub fn is_connection(&self) -> bool {
        matches!(self, Self::Vpn | Self::Wg | Self::Tunnel | Self::Alma)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MachineItemKind {
    HerdrFederation(String),
    Profile(String),
}

impl MachineItemKind {
    pub fn is_federation(&self) -> bool {
        matches!(self, Self::HerdrFederation(_))
    }
}

pub struct App {
    pub snapshot: FullSnapshot,
    pub tab: Tab,
    pub overview_idx: usize,
    pub network_idx: usize,
    pub theme_idx: usize,
    pub agent_idx: usize,
    pub toolchain_idx: usize,
    pub machine_idx: usize,
    pub host_idx: usize,
    pub inspector_scroll: u16,
    pub inspector_max_scroll: u16,
    pub visible_tab_bounds: Vec<(Tab, u16, u16)>,
    pub inspector_rect: Rect,
    pub topology_rect: Rect,
    pub toolchain_filter: String,
    pub filter_active: bool,
    pub themes: Vec<ThemeListItem>,
    pub toolchain_rows: Vec<ToolchainRow>,
    pub machine_names: Vec<String>,
    pub machine_items: Vec<MachineItemKind>,
    pub host_controls: Vec<HostControlKind>,
    pub network_items: Vec<NetworkItemKind>,
    pub latency_history: BTreeMap<String, LatencySeries>,
    pub iface_rates: BTreeMap<String, InterfaceRateState>,
    pub topology_view: TopologyView,
    pub mask_ips: bool,
    pub probe_in_flight: bool,
    pub herdr_probe_in_flight: bool,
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
        let has_nerd_icons = !glyphs.tab_overview.is_empty();
        let mut app = Self {
            snapshot,
            tab: Tab::Overview,
            overview_idx: 0,
            network_idx: 0,
            theme_idx: 0,
            agent_idx: 0,
            toolchain_idx: 0,
            machine_idx: 0,
            host_idx: 0,
            inspector_scroll: 0,
            inspector_max_scroll: 0,
            visible_tab_bounds: Vec::new(),
            inspector_rect: Rect::default(),
            topology_rect: Rect::default(),
            toolchain_filter: String::new(),
            filter_active: false,
            themes: Vec::new(),
            toolchain_rows: Vec::new(),
            machine_names: Vec::new(),
            machine_items: Vec::new(),
            host_controls: Vec::new(),
            network_items: Vec::new(),
            latency_history: BTreeMap::new(),
            iface_rates: BTreeMap::new(),
            topology_view: TopologyView::Layered,
            mask_ips: false,
            probe_in_flight: false,
            herdr_probe_in_flight: false,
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
        self.rebuild_derived(false);
    }

    pub fn update_snapshot_initial(&mut self, snapshot: FullSnapshot) {
        self.snapshot = snapshot;
        self.refreshing = false;
        self.initial_hydrating = false;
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

        // Build combined toolchain rows (mise + dotfiles-fetch).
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
                    let ver = if m.version.is_empty() {
                        "latest"
                    } else {
                        m.version.as_str()
                    };
                    format!("{} @ {ver}", m.tool)
                })
                .unwrap_or_else(|| "mise".to_string());
            rows.push(ToolchainRow {
                category: "mise",
                id: tool_id.clone(),
                detail: spec_info,
                status: if missing { "missing shim" } else { "installed" }.to_string(),
                ok: !missing,
            });
        }
        for item in &self.snapshot.fetch_items {
            if !item.selected {
                continue;
            }
            let ok = item.installed_version.is_some();
            rows.push(ToolchainRow {
                category: if item.kind == "font" { "font" } else { "fetch" },
                id: item.id.clone(),
                detail: item.source.clone(),
                status: item
                    .installed_version
                    .clone()
                    .unwrap_or_else(|| "not synced".to_string()),
                ok,
            });
        }
        self.toolchain_rows = rows;
        self.clamp_toolchain_idx();

        // Build Tab 7 machine items: Herdr federation peers on top, then static profiles
        // (real hosts first, virtual fallback/CI profiles last).
        let prev_machine_item = self.machine_items.get(self.machine_idx).cloned();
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
        self.machine_names = machines;
        let mut machine_items = Vec::new();
        if self.snapshot.herdr.dev_selected {
            for entry in &self.snapshot.herdr.entries {
                machine_items.push(MachineItemKind::HerdrFederation(entry.key.clone()));
            }
        }
        for name in &self.machine_names {
            machine_items.push(MachineItemKind::Profile(name.clone()));
        }
        self.machine_items = machine_items;
        if self.machine_items.is_empty() {
            self.machine_idx = 0;
        } else if !select_defaults
            && let Some(prev) = prev_machine_item
            && let Some(pos) = self.machine_items.iter().position(|k| k == &prev)
        {
            self.machine_idx = pos;
        } else if select_defaults {
            if self
                .machine_items
                .first()
                .is_some_and(MachineItemKind::is_federation)
            {
                self.machine_idx = 0;
            } else if let Some(pos) = self
                .machine_items
                .iter()
                .position(|k| matches!(k, MachineItemKind::Profile(n) if n == &active_machine))
            {
                self.machine_idx = pos;
            } else {
                self.machine_idx = 0;
            }
        } else {
            self.machine_idx = self.machine_idx.min(self.machine_items.len() - 1);
        }

        let h = &self.snapshot.host;
        let mut controls = Vec::new();
        if h.desktop_selected || h.keymap.installed || h.keymap.config_present {
            controls.push(HostControlKind::Keymap);
        }
        if h.dgpu.is_some() {
            controls.push(HostControlKind::Dgpu);
        }
        if h.battery.is_some() {
            controls.push(HostControlKind::Battery);
        }
        if h.refresh.is_some() {
            controls.push(HostControlKind::Refresh);
        }
        if h.logid.is_some() {
            controls.push(HostControlKind::Logid);
        }
        self.host_controls = controls;
        if !self.host_controls.is_empty() {
            self.host_idx = self.host_idx.min(self.host_controls.len() - 1);
        } else {
            self.host_idx = 0;
        }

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

    pub fn selected_herdr_entry(&self) -> Option<&HerdrFederationEntry> {
        let Some(MachineItemKind::HerdrFederation(key)) = self.machine_items.get(self.machine_idx)
        else {
            return None;
        };
        self.snapshot.herdr.entries.iter().find(|e| &e.key == key)
    }

    pub fn filtered_toolchain_indices(&self) -> Vec<usize> {
        let q = self.toolchain_filter.trim().to_ascii_lowercase();
        if q.is_empty() {
            return (0..self.toolchain_rows.len()).collect();
        }
        self.toolchain_rows
            .iter()
            .enumerate()
            .filter(|(_, r)| {
                r.id.to_ascii_lowercase().contains(&q)
                    || r.category.to_ascii_lowercase().contains(&q)
                    || r.detail.to_ascii_lowercase().contains(&q)
                    || r.status.to_ascii_lowercase().contains(&q)
            })
            .map(|(i, _)| i)
            .collect()
    }

    pub fn clamp_toolchain_idx(&mut self) {
        let count = self.filtered_toolchain_indices().len();
        if count == 0 {
            self.toolchain_idx = 0;
        } else {
            self.toolchain_idx = self.toolchain_idx.min(count - 1);
        }
    }

    pub fn selected_toolchain_row(&self) -> Option<&ToolchainRow> {
        let indices = self.filtered_toolchain_indices();
        let &real_idx = indices.get(self.toolchain_idx)?;
        self.toolchain_rows.get(real_idx)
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
            Tab::Overview => self.overview_idx = (self.overview_idx + 1) % 6,
            Tab::Network if !self.network_items.is_empty() => {
                self.network_idx = (self.network_idx + 1) % self.network_items.len();
            }
            Tab::Themes if !self.themes.is_empty() => {
                self.theme_idx = (self.theme_idx + 1) % self.themes.len();
            }
            Tab::Agents => self.agent_idx = (self.agent_idx + 1) % AGENT_NAMES.len(),
            Tab::Toolchain => {
                let n = self.filtered_toolchain_indices().len();
                if n > 0 {
                    self.toolchain_idx = (self.toolchain_idx + 1) % n;
                }
            }
            Tab::Machines if !self.machine_items.is_empty() => {
                self.machine_idx = (self.machine_idx + 1) % self.machine_items.len();
            }
            Tab::Host if !self.host_controls.is_empty() => {
                self.host_idx = (self.host_idx + 1) % self.host_controls.len();
            }
            _ => {}
        }
    }

    pub fn move_up(&mut self) {
        self.inspector_scroll = 0;
        match self.tab {
            Tab::Overview => self.overview_idx = (self.overview_idx + 5) % 6,
            Tab::Network if !self.network_items.is_empty() => {
                let n = self.network_items.len();
                self.network_idx = (self.network_idx + n - 1) % n;
            }
            Tab::Themes if !self.themes.is_empty() => {
                self.theme_idx = (self.theme_idx + self.themes.len() - 1) % self.themes.len();
            }
            Tab::Agents => {
                self.agent_idx = (self.agent_idx + AGENT_NAMES.len() - 1) % AGENT_NAMES.len();
            }
            Tab::Toolchain => {
                let n = self.filtered_toolchain_indices().len();
                if n > 0 {
                    self.toolchain_idx = (self.toolchain_idx + n - 1) % n;
                }
            }
            Tab::Machines if !self.machine_items.is_empty() => {
                let n = self.machine_items.len();
                self.machine_idx = (self.machine_idx + n - 1) % n;
            }
            Tab::Host if !self.host_controls.is_empty() => {
                let n = self.host_controls.len();
                self.host_idx = (self.host_idx + n - 1) % n;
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
