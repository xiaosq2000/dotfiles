use crate::model::{FullSnapshot, ThemeSpec};
use crate::tui::theme::TuiTheme;
use crate::ui::Glyphs;
use ratatui::layout::Rect;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tab {
    Overview,
    Themes,
    Agents,
    Toolchain,
    Machines,
    Host,
}

impl Tab {
    pub const ALL: [Tab; 6] = [
        Tab::Overview,
        Tab::Themes,
        Tab::Agents,
        Tab::Toolchain,
        Tab::Machines,
        Tab::Host,
    ];

    pub fn number(self) -> &'static str {
        match self {
            Tab::Overview => "1",
            Tab::Themes => "2",
            Tab::Agents => "3",
            Tab::Toolchain => "4",
            Tab::Machines => "5",
            Tab::Host => "6",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Tab::Overview => "Overview",
            Tab::Themes => "Themes",
            Tab::Agents => "Agents",
            Tab::Toolchain => "Toolchain",
            Tab::Machines => "Machines",
            Tab::Host => "Host",
        }
    }

    pub fn icon(self, g: Glyphs) -> &'static str {
        match self {
            Tab::Overview => g.tab_overview,
            Tab::Themes => g.tab_themes,
            Tab::Agents => g.tab_agents,
            Tab::Toolchain => g.tab_toolchain,
            Tab::Machines => g.tab_machines,
            Tab::Host => g.tab_host,
        }
    }

    pub fn index(self) -> usize {
        match self {
            Tab::Overview => 0,
            Tab::Themes => 1,
            Tab::Agents => 2,
            Tab::Toolchain => 3,
            Tab::Machines => 4,
            Tab::Host => 5,
        }
    }

    pub fn next(self) -> Self {
        Self::ALL[(self.index() + 1) % Self::ALL.len()]
    }

    pub fn prev(self) -> Self {
        Self::ALL[(self.index() + Self::ALL.len() - 1) % Self::ALL.len()]
    }
}

#[derive(Debug, Clone)]
pub enum PendingAction {
    RunCommand {
        label: String,
        prog: String,
        args: Vec<String>,
        pause: bool,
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
    Tunnel,
    Vpn,
    Wg,
    Logid,
}

pub struct App {
    pub snapshot: FullSnapshot,
    pub tab: Tab,
    pub overview_idx: usize,
    pub theme_idx: usize,
    pub agent_idx: usize,
    pub toolchain_idx: usize,
    pub machine_idx: usize,
    pub host_idx: usize,
    pub inspector_scroll: u16,
    pub inspector_max_scroll: u16,
    pub visible_tab_bounds: Vec<(Tab, u16, u16)>,
    pub inspector_rect: Rect,
    pub toolchain_filter: String,
    pub filter_active: bool,
    pub themes: Vec<ThemeListItem>,
    pub toolchain_rows: Vec<ToolchainRow>,
    pub machine_names: Vec<String>,
    pub host_controls: Vec<HostControlKind>,
    pub glyphs: Glyphs,
    pub has_nerd_icons: bool,
    pub refreshing: bool,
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
            theme_idx: 0,
            agent_idx: 0,
            toolchain_idx: 0,
            machine_idx: 0,
            host_idx: 0,
            inspector_scroll: 0,
            inspector_max_scroll: 0,
            visible_tab_bounds: Vec::new(),
            inspector_rect: Rect::default(),
            toolchain_filter: String::new(),
            filter_active: false,
            themes: Vec::new(),
            toolchain_rows: Vec::new(),
            machine_names: Vec::new(),
            host_controls: Vec::new(),
            glyphs,
            has_nerd_icons,
            refreshing: false,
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
        self.rebuild_derived(false);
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

        // Build machine list: real hosts first, virtual fallback/CI profiles last.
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
        if select_defaults {
            if let Some(pos) = self.machine_names.iter().position(|m| m == &active_machine) {
                self.machine_idx = pos;
            }
        } else if !self.machine_names.is_empty() {
            self.machine_idx = self.machine_idx.min(self.machine_names.len() - 1);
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
        if h.tunnel.is_some() {
            controls.push(HostControlKind::Tunnel);
        }
        if h.vpn.is_some() {
            controls.push(HostControlKind::Vpn);
        }
        if h.wg.is_some() {
            controls.push(HostControlKind::Wg);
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
            Tab::Machines if !self.machine_names.is_empty() => {
                self.machine_idx = (self.machine_idx + 1) % self.machine_names.len();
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
            Tab::Machines if !self.machine_names.is_empty() => {
                self.machine_idx =
                    (self.machine_idx + self.machine_names.len() - 1) % self.machine_names.len();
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
