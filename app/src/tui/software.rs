//! Presentation paths never grant installation or upgrade authority.
use super::app::{App, ToolItemKind, ToolchainRow};
use crate::model::FullSnapshot;
use crate::upgrade::{Catalog, Layer};
use std::collections::{BTreeMap, BTreeSet};

pub type Path = &'static [&'static str];
const TERMINAL: &str = "Terminal & Shell";
const DEV: &str = "Development";
const RESEARCH: &str = "Research & Writing";
const DESKTOP: &str = "Desktop";
const SYSTEM: &str = "System";
const ROOTS: [&str; 5] = [TERMINAL, DEV, RESEARCH, DESKTOP, SYSTEM];

pub(super) fn order(path: Path) -> (usize, Path) {
    (
        ROOTS.iter().position(|root| *root == path[0]).unwrap(),
        path,
    )
}

impl ToolchainRow {
    pub(super) fn managed_by_sync(&self) -> bool {
        matches!(self.layer, "system" | "bootstrap") || self.category == "uncatalogued"
    }

    pub(super) fn has_update(&self) -> bool {
        matches!(
            self.upgrade_status.as_deref(),
            Some("available" | "estimated")
        )
    }

    pub(super) fn path(&self) -> Path {
        if self.layer == "sheldon" {
            return &[TERMINAL, "Shell", "Plugins"];
        }
        let id = self.id.as_str();
        if self.category == "font" || id.starts_with("fonts-") {
            return match id {
                "maple-mono"
                | "fira"
                | "san-francisco-mono"
                | "nerd-font-fira-code"
                | "fonts-jetbrains-mono" => &[DESKTOP, "Fonts", "Monospace"],
                "pingfang" | "source-han-sans-sc" | "source-han-serif-cn" => {
                    &[DESKTOP, "Fonts", "CJK"]
                }
                "fonts-noto-color-emoji" | "apple-color-emoji" => {
                    &[DESKTOP, "Fonts", "Symbols & Emoji"]
                }
                "source-serif" | "new-york" | "libertinus" | "newsreader" => {
                    &[DESKTOP, "Fonts", "Serif"]
                }
                "fonts-inter" | "san-francisco-pro" => &[DESKTOP, "Fonts", "Sans Serif"],
                _ => &[DESKTOP, "Fonts", "Collections"],
            };
        }
        match id {
            "herdr" | "tmux" => &[TERMINAL, "Terminal", "Multiplexers"],
            "kitty" => &[TERMINAL, "Terminal", "Emulators"],
            "sheldon" | "zsh" => &[TERMINAL, "Shell", "Runtime"],
            "starship" => &[TERMINAL, "Shell", "Prompt"],
            "fzf" | "zoxide" | "yazi" => &[TERMINAL, "Utilities", "Navigation"],
            "fd" | "ripgrep" | "eza" | "tre" => &[TERMINAL, "Utilities", "Files & Search"],
            "jq" | "7zip" | "sqlite" | "ffmpeg" => &[TERMINAL, "Utilities", "Data Processing"],
            "neovim" => &[DEV, "Editors"],
            "agy" | "codex" | "claude-code" | "pi" => &[DEV, "AI", "Coding Agents"],
            "uv" => &[DEV, "Toolchains", "Python"],
            "node" | "pnpm" | "deno" => &[DEV, "Toolchains", "JavaScript"],
            "rust" => &[DEV, "Toolchains", "Rust"],
            "clang-tools" | "cmake" | "ninja" => &[DEV, "Toolchains", "C/C++"],
            "prettierd" | "stylua" | "shfmt" => &[DEV, "Code Intelligence", "Formatters"],
            "codespell" | "shellcheck" | "ruff" => &[DEV, "Code Intelligence", "Linters"],
            "tree-sitter" => &[DEV, "Code Intelligence", "Parsers"],
            "ty"
            | "taplo"
            | "marksman"
            | "vscode-langservers-extracted"
            | "dockerfile-language-server-nodejs" => {
                &[DEV, "Code Intelligence", "Language Servers"]
            }
            name if name.ends_with("-language-server") => {
                &[DEV, "Code Intelligence", "Language Servers"]
            }
            "gh" | "lazygit" => &[DEV, "Version Control", "Clients"],
            "pre-commit" | "difftastic" => &[DEV, "Version Control", "Quality"],
            "git" | "git-lfs" | "git-filter-repo" => &[DEV, "Version Control", "Git"],
            "zotero" | "zotero-mcp-server" => &[RESEARCH, "References"],
            "tex-fmt" | "texlive" => &[RESEARCH, "Typesetting"],
            "zathura" => &[RESEARCH, "Documents"],
            "huggingface-hub" => &[RESEARCH, "Data & Models"],
            "fcitx5" | "fcitx5-pinyin" => &[DESKTOP, "Input"],
            "libnotify" => &[DESKTOP, "Integration"],
            "dotfiles" | "chezmoi" => &[SYSTEM, "Environment", "Dotfiles"],
            "mise" | "pixi" => &[SYSTEM, "Environment", "Package Managers"],
            "keyd" | "logiops" => &[SYSTEM, "Hardware Services"],
            "mosh" | "openssh-server" | "alma-server" => &[SYSTEM, "Networking", "Remote Access"],
            "openconnect-nm" => &[SYSTEM, "Networking", "VPN"],
            "speedtest-cli" => &[SYSTEM, "Networking", "Diagnostics"],
            "age" | "sops" => &[SYSTEM, "Security", "Encryption"],
            "libsecret-tools" | "rbw" | "gitleaks" => &[SYSTEM, "Security", "Credentials"],
            "bubblewrap" => &[SYSTEM, "Security", "Isolation"],
            "btop" | "dust" | "fastfetch" | "lazydocker" => &[SYSTEM, "Monitoring"],
            _ => &[SYSTEM, "Other"],
        }
    }

    pub(super) fn matches(&self, q: &str) -> bool {
        let contains = |s: &str| s.to_ascii_lowercase().contains(q);
        [
            self.id.as_str(),
            self.layer,
            self.category,
            &self.detail,
            &self.status,
        ]
        .into_iter()
        .any(contains)
            || (self.id == "neovim" && "nvim".contains(q))
            || self.path().iter().any(|s| contains(s))
            || self.upgrade_status.as_deref().is_some_and(contains)
            || (q == "outdated"
                && matches!(
                    self.upgrade_status.as_deref(),
                    Some("available" | "estimated" | "cooldown")
                ))
    }
}

/// Supplemental facts collected with the dashboard, never during rendering.
#[derive(Debug, Default, serde::Deserialize)]
#[serde(default)]
pub(super) struct Inventory {
    zotero_plugins: BTreeMap<String, Plugin>,
    herdr_plugin_manifest: Option<Plugin>,
    #[serde(skip)]
    present: BTreeSet<String>,
}

#[derive(Debug, serde::Deserialize)]
struct Plugin {
    name: String,
}

impl Inventory {
    pub(super) fn load() -> (Option<Catalog>, Self) {
        let Ok(raw) = std::fs::read_to_string(Catalog::path()) else {
            return (None, Self::default());
        };
        let mut inventory: Self = serde_json::from_str(&raw).unwrap_or_default();
        let catalog = Catalog::parse(&raw).ok();
        if let Some(cat) = &catalog {
            let envs = crate::upgrade::pixi_home().join("envs");
            let plugins = crate::upgrade::sheldon_dirs(cat);
            for target in &cat.targets {
                let found = match target.layer {
                    Layer::Pixi => envs.join(&target.id).join("conda-meta").is_dir(),
                    Layer::Sheldon => plugins.contains_key(&target.id),
                    _ => continue,
                };
                if found {
                    inventory.present.insert(target.key());
                }
            }
        }
        (catalog, inventory)
    }

    pub(super) fn plugins(&self, row: &ToolchainRow) -> Vec<&str> {
        match (row.layer, row.id.as_str()) {
            ("system", "zotero") => self
                .zotero_plugins
                .values()
                .map(|p| p.name.as_str())
                .collect(),
            ("mise", "herdr") => self
                .herdr_plugin_manifest
                .iter()
                .map(|p| p.name.as_str())
                .collect(),
            _ => vec![],
        }
    }

    pub(super) fn complete(&self, rows: &mut Vec<ToolchainRow>, snapshot: &FullSnapshot) {
        for row in rows
            .iter_mut()
            .filter(|r| matches!(r.layer, "pixi" | "sheldon"))
        {
            row.ok = self.present.contains(&format!("{}:{}", row.layer, row.id));
            row.status = if row.ok { "present" } else { "not found" }.into();
        }
        // A missing applied catalog should not hide a bundle's expected Pixi environments.
        if snapshot.report.checks.toolchain.status != "pending"
            && let Some(data) = &snapshot.data
        {
            for bundle in &snapshot.report.checks.chezmoi.bundles {
                let Some(spec) = data.bundles.get(bundle) else {
                    continue;
                };
                for id in &spec.packages {
                    if !rows.iter().any(|row| row.layer == "pixi" && row.id == *id) {
                        rows.push(ToolchainRow {
                            layer: "pixi",
                            category: "uncatalogued",
                            id: id.clone(),
                            detail: "Selected by bundle; not in applied upgrade catalog".into(),
                            status: "unverified".into(),
                            ok: true,
                            ..Default::default()
                        });
                    }
                }
            }
        }
        if rows.iter().any(|r| r.layer == "pixi") && !rows.iter().any(|r| r.id == "pixi") {
            let pixi = snapshot.report.checks.toolchain.pixi.as_deref();
            rows.push(ToolchainRow {
                layer: "bootstrap",
                category: "manager",
                id: "pixi".into(),
                detail: pixi.unwrap_or("Pixi global environments").into(),
                status: if pixi.is_some() {
                    "installed"
                } else {
                    "missing"
                }
                .into(),
                ok: pixi.is_some(),
                upgrade_status: None,
                upgrade_new: None,
                upgrade_note: None,
                upgrade_bump: None,
            });
        }
        add_system(rows, snapshot);
    }
}

fn add_system(rows: &mut Vec<ToolchainRow>, snapshot: &FullSnapshot) {
    let check = &snapshot.report.checks.system;
    for id in &check.selected_system_packages {
        let ok = !check.missing_packages.contains(id);
        let spec = snapshot
            .data
            .as_ref()
            .and_then(|data| data.system_packages.get(id));
        rows.push(ToolchainRow {
            layer: "system",
            category: "apt",
            id: id.clone(),
            detail: spec.map(|s| s.description.clone()).unwrap_or_default(),
            status: if !ok {
                "missing"
            } else if check.skipped || spec.is_none() {
                "unverified"
            } else {
                "installed"
            }
            .into(),
            ok,
            upgrade_status: None,
            upgrade_new: None,
            upgrade_note: None,
            upgrade_bump: None,
        });
    }
}

// Rows are sorted by path; only emit the new suffix of each successive path.
pub(super) fn visible(
    rows: &[ToolchainRow],
    expanded: &BTreeSet<Path>,
    q: &str,
) -> Vec<ToolItemKind> {
    let mut items = Vec::new();
    let mut previous: Path = &[];
    for (i, row) in rows.iter().enumerate() {
        if !q.is_empty() {
            if row.matches(q) {
                items.push(ToolItemKind::Toolchain(i));
            }
            continue;
        }
        let path = row.path();
        let mut shown = true;
        for depth in 1..=path.len() {
            let group = &path[..depth];
            if !previous.starts_with(group) {
                items.push(ToolItemKind::Group(group));
            }
            if !expanded.contains(group) {
                shown = false;
                break;
            }
        }
        previous = path;
        if shown {
            items.push(ToolItemKind::Toolchain(i));
        }
    }
    items
}

impl App {
    pub(super) fn fold(&mut self, command: char) {
        if !self.tools_filter.trim().is_empty() {
            return;
        }
        let selected = self.selected_tool_item();
        let anchor = match selected {
            Some(ToolItemKind::Group(group)) => group,
            Some(ToolItemKind::Toolchain(i)) => self.toolchain_rows[i].path(),
            _ => return,
        };
        let mut target = selected;
        match command {
            'M' => {
                self.expanded.clear();
                target = Some(ToolItemKind::Group(&anchor[..1]));
            }
            'R' => {
                for row in &self.toolchain_rows {
                    let path = row.path();
                    self.expanded.extend((1..=path.len()).map(|n| &path[..n]));
                }
            }
            'a' => {
                if !self.expanded.remove(anchor) {
                    self.expanded.insert(anchor);
                }
                target = Some(ToolItemKind::Group(anchor));
            }
            _ => return,
        }
        self.tools_idx = self
            .filtered_tool_items()
            .iter()
            .position(|item| Some(*item) == target)
            .unwrap_or_default();
        self.inspector_scroll = 0;
    }
}
