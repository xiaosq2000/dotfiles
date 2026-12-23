//! Collections are views over the host's assets, never upgrade or installation targets.
use super::app::ToolchainRow;
use crate::model::{ChezmoiData, Collection, FullSnapshot, Tags};
use crate::upgrade::{Catalog, Layer};
use std::collections::{BTreeMap, BTreeSet};

impl Tags {
    pub(super) fn fields(&self) -> [(&'static str, &[String]); 3] {
        [
            ("Roles", &self.roles),
            ("Ecosystems", &self.ecosystems),
            ("Features", &self.features),
        ]
    }

    fn matches(&self, rule: &Self) -> bool {
        self.fields()
            .into_iter()
            .zip(rule.fields())
            .all(|((_, actual), (_, wanted))| {
                wanted.is_empty() || wanted.iter().any(|tag| actual.contains(tag))
            })
    }
}

impl ToolchainRow {
    pub(super) fn managed_by_sync(&self) -> bool {
        matches!(self.layer, "system" | "bootstrap") || self.category == "uncatalogued"
    }

    pub(super) fn upgrade_status(&self) -> Option<&str> {
        self.upgrade.as_ref().map(|it| it.status.as_str())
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
            || self
                .tags
                .fields()
                .iter()
                .any(|(_, values)| values.iter().any(|v| contains(v)))
            || self.upgrade_status().is_some_and(contains)
            || (q == "outdated"
                && matches!(
                    self.upgrade_status(),
                    Some("available" | "estimated" | "cooldown")
                ))
    }
}

#[derive(Default)]
pub(super) struct Library {
    pub groups: Vec<Group>,
    pub current: usize,
    pub focused: bool,
    expanded: BTreeSet<String>,
}

#[derive(Default)]
pub(super) struct Group {
    pub path: String,
    pub depth: usize,
    pub members: BTreeSet<usize>,
    pub parent: Option<usize>,
    pub branch: bool,
    pub heading: bool,
}

impl Library {
    pub fn rebuild(&mut self, rows: &[ToolchainRow], rules: &[Collection]) {
        let previous = self.groups.get(self.current).map(|g| g.path.clone());
        self.groups = vec![Group {
            path: "All Software".into(),
            members: (0..rows.len()).collect(),
            ..Group::default()
        }];
        let mut unfiled = self.groups[0].members.clone();
        for rule in rules {
            let members = self.add(rows, rule, None);
            unfiled.retain(|i| !members.contains(i));
        }
        if !unfiled.is_empty() && !rules.is_empty() {
            self.groups.push(Group {
                path: "Unclassified".into(),
                members: unfiled,
                ..Group::default()
            });
        }
        self.current = self
            .groups
            .iter()
            .position(|g| Some(&g.path) == previous.as_ref())
            .unwrap_or(0);
    }

    // Parent predicates narrow the candidates before recursion. Pure headings
    // instead take the union afterwards. Every membership refers to one row.
    fn add(
        &mut self,
        rows: &[ToolchainRow],
        rule: &Collection,
        parent: Option<usize>,
    ) -> BTreeSet<usize> {
        let scope = &self.groups[parent.unwrap_or(0)];
        let candidates: BTreeSet<_> = scope
            .members
            .iter()
            .copied()
            .filter(|&i| rows[i].tags.matches(&rule.rule))
            .collect();
        if candidates.is_empty() {
            return candidates;
        }
        let index = self.groups.len();
        self.groups.push(Group {
            path: if parent.is_some() {
                format!("{} › {}", scope.path, rule.name)
            } else {
                rule.name.clone()
            },
            depth: parent.map_or(0, |_| scope.depth + 1),
            members: candidates,
            parent,
            branch: false,
            heading: rule.rule.fields().iter().all(|(_, terms)| terms.is_empty()),
        });
        let mut union = BTreeSet::new();
        for child in &rule.children {
            union.extend(self.add(rows, child, Some(index)));
        }
        let group = &mut self.groups[index];
        group.branch = !union.is_empty();
        if group.heading {
            group.members = union;
        }
        if group.members.is_empty() {
            self.groups.pop();
            return BTreeSet::new();
        }
        group.members.clone()
    }

    pub fn open(&self, i: usize) -> bool {
        self.expanded.contains(&self.groups[i].path)
    }

    pub fn visible(&self) -> Vec<usize> {
        let mut visible = Vec::new();
        let mut limit = 0;
        for (i, group) in self.groups.iter().enumerate() {
            if group.depth <= limit {
                visible.push(i);
                limit = group.depth + usize::from(self.open(i));
            }
        }
        visible
    }

    pub fn fold(&mut self, key: char) {
        let Some(group) = self.groups.get(self.current) else {
            return;
        };
        match key {
            'M' => {
                self.expanded.clear();
                while let Some(parent) = self.groups[self.current].parent {
                    self.current = parent;
                }
            }
            'R' => self.expanded.extend(
                self.groups
                    .iter()
                    .filter(|g| g.branch)
                    .map(|g| g.path.clone()),
            ),
            'a' if group.branch && !self.expanded.remove(&group.path) => {
                self.expanded.insert(group.path.clone());
            }
            _ => {}
        }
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
    #[serde(skip)]
    preview: Option<ChezmoiData>,
}

#[derive(Debug, serde::Deserialize)]
struct Plugin {
    name: String,
}

impl Inventory {
    pub(super) fn load() -> (Option<Catalog>, Self) {
        let raw = std::fs::read_to_string(Catalog::path()).unwrap_or_default();
        let mut inventory: Self = serde_json::from_str(&raw).unwrap_or_default();
        // A worktree preview may change labels and rules, never the host selection or catalog.
        if let Some(dir) = std::env::var_os("DOTFILES_SOFTWARE_PREVIEW") {
            inventory.preview = Self::preview(&std::path::PathBuf::from(dir));
        }
        let catalog = Catalog::parse(&raw).ok();
        if let Some(cat) = &catalog {
            let envs = crate::upgrade::pixi_home().join("envs");
            let plugins = crate::upgrade::sheldon_dirs(cat);
            for target in &cat.targets {
                let found = match target.layer {
                    Layer::Pixi if target.kind == "self" => continue,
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

    pub(super) fn preview(dir: &std::path::Path) -> Option<ChezmoiData> {
        let mut source = String::new();
        for file in ["collections", "vocabulary", "mise", "downloads", "tools"] {
            source.push_str(&std::fs::read_to_string(dir.join(format!("{file}.toml"))).ok()?);
            source.push('\n');
        }
        basic_toml::from_str(&source).ok()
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

    pub(super) fn complete(
        &self,
        rows: &mut Vec<ToolchainRow>,
        snapshot: &FullSnapshot,
        library: &mut Library,
    ) {
        for row in rows
            .iter_mut()
            .filter(|r| matches!(r.layer, "pixi" | "sheldon"))
        {
            if row.layer == "pixi" && row.category == "manager" {
                let pixi = snapshot.report.checks.toolchain.pixi.as_deref();
                row.ok = pixi.is_some();
                row.status = if row.ok { "installed" } else { "missing" }.into();
                if let Some(ver) = pixi {
                    row.detail = ver.into();
                }
                continue;
            }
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
                ..Default::default()
            });
        }
        add_system(rows, snapshot);
        let metadata = self.preview.as_ref().or(snapshot.data.as_ref());
        if let Some(data) = metadata {
            for row in rows.iter_mut() {
                row.tags = match row.layer {
                    "mise" => data.mise.get(&row.id).map(|s| &s.tags),
                    "fetch" => data.downloads.get(&row.id).map(|s| &s.tags),
                    "system" => data.system_packages.get(&row.id).map(|s| &s.tags),
                    "pixi" if row.category == "manager" => {
                        data.software_defaults.get("bootstrap").map(|s| &s.tags)
                    }
                    "pixi" => data.packages.get(&row.id).map(|s| &s.tags),
                    layer => data.software_defaults.get(layer).map(|s| &s.tags),
                }
                .cloned()
                .unwrap_or_default();
            }
        }
        library.rebuild(
            rows,
            metadata.map_or(&[], |data| data.collections.as_slice()),
        );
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
            ..Default::default()
        });
    }
}
