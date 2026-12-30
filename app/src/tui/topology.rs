//! Grid-snapped semantic topology engine.
//!
//! Layout coordinates depend only on declared nodes, tiers, and logical links
//! (ordered deterministically with `networkOrder` and `dagre` barycenter ranks).
//! Live probes update colors, stroke weight, and RTT badges without shifting
//! geometry.
use super::{
    adapters::{self, PeerVisualState},
    app::{App, NetworkItemKind, TopologyView},
    theme::TuiTheme,
    ui::truncate_to_width,
};
use crate::model::ResolvedTarget;
use crate::network::{MuxState, format_ms, semantic_route_label};
use dagre::{
    EdgeLabel, LayoutOptions, NodeLabel, RankDir,
    graph::{Graph, GraphOptions},
};
use ratatui::{
    buffer::Buffer,
    layout::Rect,
    style::{Color, Modifier, Style},
    text::{Line, Span},
};
use std::collections::{BTreeMap, BTreeSet};

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Tier {
    Edge = 0,
    Personal = 1,
    Cluster = 2,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NodeState {
    Local,
    Live,
    Warn,
    Unreachable,
    Offline,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EdgeState {
    Active,
    Warn,
    Info,
    Off,
}

#[derive(Clone, Debug)]
pub struct TopologyNode {
    pub id: String,
    pub label: String,
    pub state: NodeState,
    pub rtt: Option<f64>,
    pub card: Option<String>,
    pub route: String,
}

#[derive(Clone, Debug)]
pub struct TopologyEdge {
    pub from: String,
    pub to: String,
    pub label: String,
    pub state: EdgeState,
    pub card: Option<String>,
}

pub enum TopologyContribution {
    Node(TopologyNode),
    Edge(TopologyEdge),
}

type Link = (String, String);

const BOX_H: u16 = 3;
const ROW_STEP: u16 = 4;

#[derive(Clone, Debug, PartialEq, Eq)]
struct NodePlacement {
    col: usize,
    row: usize,
}

#[derive(Default, Clone, Debug, PartialEq, Eq)]
struct Geometry {
    cols: Vec<Tier>,
    placements: BTreeMap<String, NodePlacement>,
    /// Canonical wide-mode pixel bounds `(width, height)`.
    size: (u16, u16),
    /// Canonical wide-mode top-left cell coordinates per node (used for stability checks).
    nodes: BTreeMap<String, (u16, u16)>,
    /// Logical edges participating in layout (for cache invalidation & stability checks).
    edge_keys: BTreeSet<Link>,
}

#[derive(Default)]
pub struct TopologyGraph {
    nodes: BTreeMap<String, TopologyNode>,
    tiers: BTreeMap<String, Tier>,
    orders: BTreeMap<String, Option<u32>>,
    /// Parallel logical channels share one corridor entry.
    edges: BTreeMap<Link, Vec<TopologyEdge>>,
    /// Runtime ProxyJump links are drawn, but never participate in layout.
    jump_edges: BTreeSet<Link>,
    layout: Geometry,
}

fn parse_tier(raw: Option<&str>) -> Option<Tier> {
    match raw.map(str::trim).map(str::to_ascii_lowercase).as_deref() {
        Some("edge") => Some(Tier::Edge),
        Some("personal") => Some(Tier::Personal),
        Some("cluster") => Some(Tier::Cluster),
        _ => None,
    }
}

pub(super) fn infer_tier(
    spec: Option<&ResolvedTarget>,
    is_virtual_card: bool,
    is_hub_or_tunnel_target: bool,
) -> Tier {
    if is_virtual_card {
        return Tier::Edge;
    }
    if let Some(s) = spec {
        if s.mesh() {
            return Tier::Personal;
        }
        if let Some(t) = parse_tier(s.network_tier.as_deref()) {
            return t;
        }
        if s.alma() || s.has_bundle("desktop") || s.manage_system {
            return Tier::Personal;
        }
        if is_hub_or_tunnel_target || s.has_bundle("dev") || s.has_bundle("agents") {
            return Tier::Cluster;
        }
        if s.wg || !s.vpns.is_empty() || !s.tunnels.is_empty() {
            return Tier::Personal;
        }
        return Tier::Edge;
    }
    if is_hub_or_tunnel_target {
        Tier::Cluster
    } else {
        Tier::Personal
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Scale {
    Wide,
    Standard,
    Compact,
}

fn node_desired_width(node: &TopologyNode) -> u16 {
    // The live relay name and privacy toggle must not resize the Edge column.
    if node.id == "@mesh" {
        return 25;
    }
    let label_w = Line::raw(&node.label).width();
    // Reserve space for `│ `, `● `, ` `, RTT/local tag (up to 5 chars), ` │`.
    (label_w + 2 + 1 + 5 + 4).clamp(20, 25) as u16
}

fn compute_column_widths(graph: &TopologyGraph, geom: &Geometry, scale: Scale) -> (Vec<u16>, u16) {
    match scale {
        Scale::Wide => {
            let mut col_w = vec![20u16; geom.cols.len()];
            for (id, pl) in &geom.placements {
                if let Some(node) = graph.nodes.get(id)
                    && pl.col < col_w.len()
                {
                    col_w[pl.col] = col_w[pl.col].max(node_desired_width(node));
                }
            }
            (col_w, 18)
        }
        Scale::Standard => (vec![20u16; geom.cols.len()], 17),
        Scale::Compact => (vec![16u16; geom.cols.len()], 14),
    }
}

fn layout_dimensions(
    graph: &TopologyGraph,
    geom: &Geometry,
    scale: Scale,
) -> (Vec<u16>, Vec<u16>, u16, u16, u16) {
    let (col_w, corridor_w) = compute_column_widths(graph, geom, scale);
    let mut col_x = Vec::with_capacity(col_w.len());
    let mut cursor = 0u16;
    for (i, &w) in col_w.iter().enumerate() {
        col_x.push(cursor);
        cursor += w;
        if i + 1 < col_w.len() {
            cursor += corridor_w;
        }
    }
    let max_row = geom
        .placements
        .values()
        .map(|p| p.row)
        .max()
        .unwrap_or(0);
    let height = if geom.placements.is_empty() {
        0
    } else {
        (max_row as u16) * ROW_STEP + BOX_H
    };
    (col_x, col_w, corridor_w, cursor, height)
}

fn dagre_y_order(graph: &TopologyGraph) -> BTreeMap<String, i64> {
    let mut out = BTreeMap::new();
    if graph.nodes.is_empty() || graph.nodes.len() > 128 || graph.layout_links().count() > 512 {
        return out;
    }
    let mut g = Graph::with_options(GraphOptions {
        directed: true,
        ..Default::default()
    });
    for id in graph.nodes.keys() {
        g.set_node(
            id,
            Some(NodeLabel {
                width: 20.,
                height: 3.,
                ..Default::default()
            }),
        );
    }
    for (a, b) in graph.layout_links() {
        g.set_edge(
            a,
            b,
            Some(EdgeLabel {
                width: 12.,
                height: 1.,
                ..Default::default()
            }),
            None,
        );
    }
    dagre::layout(
        &mut g,
        Some(LayoutOptions {
            rankdir: RankDir::LR,
            nodesep: 1.,
            edgesep: 2.,
            ranksep: 3.,
            ..Default::default()
        }),
    );
    for id in graph.nodes.keys() {
        if let Some(y) = g.node(id).and_then(|n| n.y) {
            out.insert(id.clone(), (y * 100.).round() as i64);
        }
    }
    out
}

impl Geometry {
    fn calculate(graph: &TopologyGraph) -> Self {
        let mut result = Self::default();
        if graph.nodes.is_empty() || graph.nodes.len() > 128 || graph.layout_links().count() > 512 {
            return result;
        }
        result.edge_keys = graph.layout_links().cloned().collect();

        let y_scores = dagre_y_order(graph);
        let mut by_tier: BTreeMap<Tier, Vec<String>> = BTreeMap::new();
        for (id, &tier) in &graph.tiers {
            by_tier.entry(tier).or_default().push(id.clone());
        }

        for nodes in by_tier.values_mut() {
            nodes.sort_by(|a, b| {
                let card_a = graph.nodes.get(a).is_some_and(|n| n.card.is_some());
                let card_b = graph.nodes.get(b).is_some_and(|n| n.card.is_some());
                let ord_a = graph.orders.get(a).copied().flatten().unwrap_or(u32::MAX);
                let ord_b = graph.orders.get(b).copied().flatten().unwrap_or(u32::MAX);
                let ya = y_scores.get(a).copied().unwrap_or(0);
                let yb = y_scores.get(b).copied().unwrap_or(0);
                (!card_a, ord_a, ya, a).cmp(&(!card_b, ord_b, yb, b))
            });
        }

        result.cols = by_tier.keys().copied().collect();
        let col_lists: Vec<Vec<String>> = result
            .cols
            .iter()
            .map(|t| by_tier.remove(t).unwrap_or_default())
            .collect();

        // Anchor column: Personal if present, otherwise the tallest column.
        let anchor_col = result
            .cols
            .iter()
            .position(|&t| t == Tier::Personal)
            .unwrap_or_else(|| {
                col_lists
                    .iter()
                    .enumerate()
                    .max_by_key(|(_, list)| list.len())
                    .map_or(0, |(i, _)| i)
            });

        // Place anchor column sequentially at rows 0, 1, 2, ...
        for (row, id) in col_lists[anchor_col].iter().enumerate() {
            result
                .placements
                .insert(id.clone(), NodePlacement { col: anchor_col, row });
        }

        let max_anchor_rows = col_lists[anchor_col].len();
        // Align adjacent columns to connected anchor-column neighbors when shorter,
        // preserving column order and leaving empty intermediate rows for clean elbows.
        for (col, ids) in col_lists.iter().enumerate() {
            if col == anchor_col {
                continue;
            }
            let mut next_free = 0usize;
            for (idx, id) in ids.iter().enumerate() {
                let remaining = ids.len() - idx - 1;
                let mut connected_rows: Vec<usize> = graph
                    .layout_links()
                    .filter_map(|(a, b)| {
                        let other = if a == id {
                            b
                        } else if b == id {
                            a
                        } else {
                            return None;
                        };
                        result
                            .placements
                            .get(other)
                            .filter(|p| p.col == anchor_col)
                            .map(|p| p.row)
                    })
                    .collect();
                connected_rows.sort_unstable();
                let preferred = if connected_rows.len() == 1 {
                    connected_rows[0]
                } else if ids.len() >= 2 && max_anchor_rows > ids.len() {
                    let lo = connected_rows.first().copied().unwrap_or(0);
                    let hi = connected_rows
                        .last()
                        .copied()
                        .unwrap_or(max_anchor_rows - 1);
                    lo + idx * hi.saturating_sub(lo) / (ids.len() - 1)
                } else if connected_rows.len() > 1 && ids.len() == 1 {
                    connected_rows[connected_rows.len() / 2]
                } else {
                    connected_rows.first().copied().unwrap_or(next_free)
                };
                let max_row_for_idx = max_anchor_rows.saturating_sub(remaining + 1);
                let row = preferred.max(next_free).min(max_row_for_idx.max(next_free));
                result.placements.insert(id.clone(), NodePlacement { col, row });
                next_free = row + 1;
            }
        }

        let (col_x, _, _, w, h) = layout_dimensions(graph, &result, Scale::Wide);
        result.size = (w, h);
        for (id, pl) in &result.placements {
            result
                .nodes
                .insert(id.clone(), (col_x[pl.col], (pl.row as u16) * ROW_STEP));
        }
        result
    }
}

impl TopologyGraph {
    fn layout_links(&self) -> impl Iterator<Item = &Link> {
        self.edges
            .keys()
            .filter(|key| !self.jump_edges.contains(*key))
    }

    pub fn build(app: &App, parts: Vec<TopologyContribution>) -> Self {
        let net = &app.snapshot.network;
        let mut graph = Self::default();

        // Discover WG hub and tunnel targets for zero-config tier inference.
        let mut hub_or_targets: BTreeSet<String> = BTreeSet::new();
        if let Some(hub) = app
            .snapshot
            .data
            .as_ref()
            .and_then(|d| d.wireguard.hub.as_deref())
            .or_else(|| net.wg_topology.as_ref().map(|w| w.hub.as_str()))
        {
            hub_or_targets.insert(hub.to_string());
        }
        if let Some(data) = &app.snapshot.data {
            for spec in data.hosts.values() {
                for t in &spec.tunnels {
                    hub_or_targets.insert(t.clone());
                }
            }
        }

        let mut add = |id: &str, spec: Option<&ResolvedTarget>| {
            let peer = net.peers.iter().find(|peer| peer.name == id);
            let (state, rtt) = if id == net.machine {
                (NodeState::Local, None)
            } else if let Some(peer) = peer {
                let (state, rtt) = adapters::classify_peer_visual(app, peer);
                (
                    match state {
                        PeerVisualState::Live => NodeState::Live,
                        PeerVisualState::Warn => NodeState::Warn,
                        PeerVisualState::Unreachable => NodeState::Unreachable,
                        _ => NodeState::Offline,
                    },
                    rtt,
                )
            } else {
                (NodeState::Offline, None)
            };
            let tier = infer_tier(spec, false, hub_or_targets.contains(id));
            graph.tiers.insert(id.into(), tier);
            graph.orders.insert(id.into(), spec.and_then(|s| s.network_order));
            graph.nodes.insert(
                id.into(),
                TopologyNode {
                    id: id.into(),
                    label: id.into(),
                    state,
                    rtt,
                    card: None,
                    route: peer
                        .map(|p| semantic_route_label(net, &p.route_kind))
                        .unwrap_or_default(),
                },
            );
        };

        let resolved_hosts: Vec<_> = app
            .snapshot
            .data
            .as_ref()
            .map(crate::model::ChezmoiData::resolved_hosts)
            .unwrap_or_default();
        for spec in &resolved_hosts {
            add(&spec.name, Some(spec));
        }
        if !net.machine.is_empty() && !resolved_hosts.iter().any(|s| s.name == net.machine) {
            add(&net.machine, None);
        }
        if resolved_hosts.is_empty() {
            for peer in &net.peers {
                add(&peer.name, None);
            }
        }

        let mut edges = vec![];
        for part in parts {
            match part {
                TopologyContribution::Node(n) => {
                    graph.tiers.insert(n.id.clone(), Tier::Edge);
                    graph.orders.insert(n.id.clone(), Some(0));
                    graph.nodes.insert(n.id.clone(), n);
                }
                TopologyContribution::Edge(e) => edges.push(e),
            }
        }

        // Only draw explicit SSH ProxyJump edges when actually declared by SSH config.
        for peer in &net.peers {
            if let Some(jump) = &peer.proxy_jump {
                let mut to = peer.name.clone();
                for hop in jump.split(',').rev() {
                    let alias = hop
                        .rsplit('@')
                        .next()
                        .unwrap_or(hop)
                        .split(':')
                        .next()
                        .unwrap_or(hop);
                    let from = net
                        .peers
                        .iter()
                        .find(|p| p.alias == alias)
                        .map_or(alias, |p| p.name.as_str());
                    // Only jump-only links are transient. A declared link sharing
                    // these endpoints must still participate in layout.
                    if !edges.iter().any(|e| e.from == from && e.to == to) {
                        graph.jump_edges.insert((from.into(), to.clone()));
                    }
                    edges.push(TopologyEdge {
                        from: from.into(),
                        to,
                        label: "SSH jump".into(),
                        state: if peer.rtt_ms.is_some() {
                            EdgeState::Active
                        } else {
                            EdgeState::Info
                        },
                        card: None,
                    });
                    to = from.into();
                }
            }
        }

        // Connect logical clusters & edge hosts that lack an explicit WG/VPN/tunnel/jump channel
        // WITHOUT inventing cluster-to-cluster links.
        let personal_hosts: Vec<String> = graph
            .tiers
            .iter()
            .filter(|(_, t)| **t == Tier::Personal)
            .map(|(id, _)| id.clone())
            .collect();
        let cluster_hosts: Vec<String> = graph
            .tiers
            .iter()
            .filter(|(_, t)| **t == Tier::Cluster)
            .map(|(id, _)| id.clone())
            .collect();
        let edge_hosts: Vec<String> = graph
            .tiers
            .iter()
            .filter(|(id, t)| **t == Tier::Edge && graph.nodes.get(*id).is_some_and(|n| n.card.is_none()))
            .map(|(id, _)| id.clone())
            .collect();

        // Cluster hosts without an explicit incoming channel (e.g. campus HPC login node)
        // are independently reachable from Personal hosts over campus LAN / SSH.
        let mesh_fleet = adapters::mesh_fleet(app, &resolved_hosts);
        for cluster_id in &cluster_hosts {
            let peer = net.peers.iter().find(|p| p.name == *cluster_id);
            let campus_fallback = mesh_fleet && peer.is_some_and(|p| p.route_kind == "campus-lan");
            let has_link = edges.iter().any(|e| {
                (e.to == *cluster_id || e.from == *cluster_id)
                    && !(campus_fallback
                        && (e.state == EdgeState::Off
                            || (e.card.as_deref() == Some("vpn") && e.state == EdgeState::Info)))
            });
            if !has_link && !peer.is_some_and(|p| p.via_mesh()) {
                let active = graph
                    .nodes
                    .get(cluster_id)
                    .is_some_and(|n| matches!(n.state, NodeState::Local | NodeState::Live | NodeState::Warn));
                let lbl = if peer.is_some_and(|p| p.is_campus) {
                    "campus lan"
                } else {
                    "direct"
                };
                for p_id in &personal_hosts {
                    edges.push(TopologyEdge {
                        from: p_id.clone(),
                        to: cluster_id.clone(),
                        label: lbl.into(),
                        state: if active {
                            EdgeState::Active
                        } else {
                            EdgeState::Off
                        },
                        card: None,
                    });
                }
            }
        }

        // Non-virtual Edge hosts (e.g. public gateway/proxy hosts) anchor to the bottom Personal host by
        // declared order so topology geometry stays identical regardless of local machine.
        let direct_anchor = personal_hosts
            .iter()
            .max_by_key(|id| (graph.orders.get(*id).copied().flatten().unwrap_or(u32::MAX), *id))
            .cloned();
        for edge_id in &edge_hosts {
            let has_link = edges.iter().any(|e| e.from == *edge_id || e.to == *edge_id);
            if !has_link
                && let Some(anchor) = &direct_anchor
            {
                let active = graph
                    .nodes
                    .get(edge_id)
                    .is_some_and(|n| matches!(n.state, NodeState::Local | NodeState::Live | NodeState::Warn));
                edges.push(TopologyEdge {
                    from: edge_id.clone(),
                    to: anchor.clone(),
                    label: "direct".into(),
                    state: if active {
                        EdgeState::Active
                    } else {
                        EdgeState::Off
                    },
                    card: None,
                });
            }
        }

        // Any remaining peer in a simple 2-node / single-tier fleet without edges connects to local.
        for peer in &net.peers {
            if !peer.via_mesh()
                && !edges.iter().any(|e| e.from == peer.name || e.to == peer.name)
                && !net.machine.is_empty()
                && peer.name != net.machine
            {
                edges.push(TopologyEdge {
                    from: net.machine.clone(),
                    to: peer.name.clone(),
                    label: "direct".into(),
                    state: if peer.rtt_ms.is_some() {
                        EdgeState::Active
                    } else {
                        EdgeState::Off
                    },
                    card: None,
                });
            }
        }

        for e in edges {
            if e.from != e.to
                && graph.nodes.contains_key(&e.from)
                && graph.nodes.contains_key(&e.to)
            {
                graph
                    .edges
                    .entry((e.from.clone(), e.to.clone()))
                    .or_default()
                    .push(e);
            }
        }

        // Reserve corridors even when WG or a tunnel currently owns the route.
        // Empty channels participate in layout but draw no edge.
        for spec in resolved_hosts.iter().filter(|s| mesh_fleet && s.mesh()) {
            for cluster in &cluster_hosts {
                let corridor = (spec.name.clone(), cluster.clone());
                graph.jump_edges.remove(&corridor);
                graph.edges.entry(corridor).or_default();
            }
        }
        let prev = &app.topology;
        graph.layout = if graph.nodes.keys().eq(prev.nodes.keys())
            && graph.tiers == prev.tiers
            && graph.orders == prev.orders
            && graph.layout_links().eq(prev.layout.edge_keys.iter())
        {
            prev.layout.clone()
        } else {
            Geometry::calculate(&graph)
        };
        graph
    }

    fn fit_mode(&self, body: Rect) -> Option<Scale> {
        for scale in [Scale::Wide, Scale::Standard, Scale::Compact] {
            let (_, _, _, w, h) = layout_dimensions(self, &self.layout, scale);
            if w > 0 && w <= body.width && h <= body.height {
                return Some(scale);
            }
        }
        None
    }

    pub fn view(&self, requested: TopologyView, body: Rect) -> TopologyView {
        if requested == TopologyView::Local || self.fit_mode(body).is_none() {
            TopologyView::Local
        } else {
            TopologyView::Layered
        }
    }

    pub fn height(&self, area: Rect, requested: TopologyView) -> u16 {
        if requested != TopologyView::Layered {
            return 9;
        }
        for scale in [Scale::Wide, Scale::Standard, Scale::Compact] {
            let (_, _, _, w, h) = layout_dimensions(self, &self.layout, scale);
            if w > 0 && w + 2 <= area.width {
                return if h > 0 && h + 12 <= area.height {
                    (h + 2).max(9)
                } else {
                    9
                };
            }
        }
        9
    }

    pub fn draw(&self, buf: &mut Buffer, area: Rect, app: &App, p: TuiTheme, view: TopologyView) {
        if area.is_empty() {
            return;
        }
        let Some(scale) = (view == TopologyView::Layered)
            .then(|| self.fit_mode(area))
            .flatten()
        else {
            self.local(buf, area, app, p);
            return;
        };

        let (col_x, col_w, corridor_w, total_w, total_h) =
            layout_dimensions(self, &self.layout, scale);
        let ox = area.x + area.width.saturating_sub(total_w) / 2;
        let oy = area.y + area.height.saturating_sub(total_h) / 2;
        let selected_card = app.selected_card().map(|c| c.id.as_str());

        let mut top_connectors: BTreeSet<String> = BTreeSet::new();
        let mut bot_connectors: BTreeSet<String> = BTreeSet::new();

        // 1. Draw inter-column corridors first.
        for c in 0..self.layout.cols.len().saturating_sub(1) {
            let left_x = ox + col_x[c] + col_w[c];
            let right_x = ox + col_x[c + 1];
            let left_stem_x = ox + col_x[c] + col_w[c] / 2;
            let right_stem_x = ox + col_x[c + 1] + col_w[c + 1] / 2;

            // Gather all edges connecting Col `c` and Col `c+1` (in either direction).
            let mut corridor_edges: Vec<(String, usize, String, usize, &TopologyEdge)> = vec![];
            for ((from, to), chans) in &self.edges {
                let (Some(pf), Some(pt)) =
                    (self.layout.placements.get(from), self.layout.placements.get(to))
                else {
                    continue;
                };
                if pf.col == c
                    && pt.col == c + 1
                    && let Some(best) = best_edge(chans, selected_card)
                {
                    corridor_edges.push((from.clone(), pf.row, to.clone(), pt.row, best));
                } else if pf.col == c + 1
                    && pt.col == c
                    && let Some(best) = best_edge(chans, selected_card)
                {
                    corridor_edges.push((to.clone(), pt.row, from.clone(), pf.row, best));
                }
            }
            if corridor_edges.is_empty() {
                continue;
            }

            let left_rows: BTreeSet<usize> = corridor_edges.iter().map(|e| e.1).collect();
            let right_rows: BTreeSet<usize> = corridor_edges.iter().map(|e| e.3).collect();

            // Use a shared vertical corridor bus for multi-row Personal -> Cluster fan-in/fan-out;
            // keep Edge -> Personal and 1-to-1 same-row corridors as direct arrows + clean elbows.
            let use_bus = self.layout.cols[c + 1] == Tier::Cluster
                && (left_rows.len() > 1
                    || right_rows.len() > 1
                    || corridor_edges.iter().any(|e| e.1 != e.3));

            if use_bus {
                self.draw_bus_corridor(
                    buf,
                    oy,
                    left_x,
                    right_x,
                    corridor_w,
                    &corridor_edges,
                    selected_card,
                    p,
                );
            } else {
                // Direct same-row edges + bottom-to-top elbows.
                for (lid, lr, rid, rr, edge) in &corridor_edges {
                    let is_sel = selected_card.is_some() && selected_card == edge.card.as_deref();
                    let active = matches!(edge.state, EdgeState::Active | EdgeState::Warn);
                    let styles = edge_styles(edge.state, is_sel, p);
                    if lr == rr {
                        let y = oy + (*lr as u16) * ROW_STEP + 1;
                        let ch = if active { '━' } else { '╌' };
                        let start = if edge.label == "direct" { "◀" } else { "" };
                        let bar = fill_labeled(&edge.label, corridor_w, ch, (start, "▶"), styles);
                        buf.set_line(left_x, y, &bar, corridor_w);
                    } else if lr < rr {
                        // Check whether any node occupies Col `c` strictly between `lr` and `rr`.
                        let blocked = self
                            .layout
                            .placements
                            .values()
                            .any(|pl| pl.col == c && pl.row > *lr && pl.row < *rr);
                        if !blocked {
                            bot_connectors.insert(lid.clone());
                            top_connectors.insert(rid.clone());
                            let v_ch = if active { "│" } else { "╎" };
                            let h_ch = if active { '─' } else { '╌' };
                            let start_y = oy + (*lr as u16) * ROW_STEP + BOX_H;
                            let gutter_y = oy + (*rr as u16) * ROW_STEP - 1;
                            for y in start_y..gutter_y {
                                buf.set_string(left_stem_x, y, v_ch, styles.0);
                            }
                            let span_w = right_stem_x - left_stem_x + 1;
                            let lbl = if edge.card.as_deref() == Some("alma")
                                && matches!(edge.state, EdgeState::Info | EdgeState::Off)
                            {
                                "on-demand"
                            } else {
                                edge.label.as_str()
                            };
                            let elbow = fill_labeled(lbl, span_w, h_ch, ("╰", "┐"), styles);
                            buf.set_line(left_stem_x, gutter_y, &elbow, span_w);
                        }
                    } else if lr > rr {
                        let blocked = self
                            .layout
                            .placements
                            .values()
                            .any(|pl| pl.col == c && pl.row > *rr && pl.row < *lr);
                        if !blocked {
                            top_connectors.insert(lid.clone());
                            bot_connectors.insert(rid.clone());
                            let v_ch = if active { "│" } else { "╎" };
                            let h_ch = if active { '─' } else { '╌' };
                            let gutter_y = oy + (*rr as u16) * ROW_STEP + BOX_H;
                            let end_y = oy + (*lr as u16) * ROW_STEP;
                            let span_w = right_stem_x - left_stem_x + 1;
                            let elbow = fill_labeled(&edge.label, span_w, h_ch, ("╭", "┘"), styles);
                            buf.set_line(left_stem_x, gutter_y, &elbow, span_w);
                            for y in (gutter_y + 1)..end_y {
                                buf.set_string(left_stem_x, y, v_ch, styles.0);
                            }
                        }
                    }
                }
            }
        }

        // 2. Same-column links run between boxes, in either direction. For a
        // longer link, go around intervening boxes in the column gutter.
        for ((from, to), channels) in &self.edges {
            let (Some(a), Some(b), Some(edge)) = (
                self.layout.placements.get(from),
                self.layout.placements.get(to),
                best_edge(channels, selected_card),
            ) else {
                continue;
            };
            if a.col != b.col || a.row == b.row {
                continue;
            }
            let (upper, lower, first, last) = if a.row < b.row {
                (from, to, a.row, b.row)
            } else {
                (to, from, b.row, a.row)
            };
            bot_connectors.insert(upper.clone());
            top_connectors.insert(lower.clone());
            let left = ox + col_x[a.col];
            let right = left + col_w[a.col];
            let stem = left + col_w[a.col] / 2;
            let y1 = oy + first as u16 * ROW_STEP + BOX_H;
            let y2 = oy + last as u16 * ROW_STEP - 1;
            let active = matches!(edge.state, EdgeState::Active | EdgeState::Warn);
            let selected = selected_card.is_some() && selected_card == edge.card.as_deref();
            let (stroke, label) = edge_styles(edge.state, selected, p);
            let pipe = if active { "│" } else { "╎" };
            if y1 == y2 {
                buf.set_string(stem, y1, pipe, stroke);
            } else {
                let outside_right = right < area.right();
                let x = if outside_right {
                    right
                } else {
                    left.saturating_sub(1).max(area.x)
                };
                let (lo, hi) = (x.min(stem), x.max(stem));
                let bar = if active { "─" } else { "╌" }.repeat((hi - lo - 1) as usize);
                let (top, bottom) = if outside_right {
                    (format!("╰{bar}╮"), format!("╭{bar}╯"))
                } else {
                    (format!("╭{bar}╯"), format!("╰{bar}╮"))
                };
                buf.set_string(lo, y1, top, stroke);
                buf.set_string(lo, y2, bottom, stroke);
                for y in y1 + 1..y2 {
                    buf.set_string(x, y, pipe, stroke);
                }
            }
            let caption = format!(" {}", edge.label);
            let width = Line::raw(&caption).width() as u16;
            let x = if (y1 == y2 || right == area.right()) && stem + 1 + width <= area.right() {
                stem + 1
            } else {
                stem.saturating_sub(width).max(area.x)
            };
            buf.set_stringn(x, y1, caption, (area.right() - x) as usize, label);
        }

        // 3. Draw rounded node boxes on top so borders stay crisp.
        for (id, pl) in &self.layout.placements {
            let Some(n) = self.nodes.get(id) else {
                continue;
            };
            let w = col_w[pl.col];
            let left = ox + col_x[pl.col];
            let top = oy + (pl.row as u16) * ROW_STEP;
            let b_style = n.border_style(app, p);
            let t_style = n.text_style(app, p);
            let rtt_style = if n.state == NodeState::Local {
                Style::default().fg(p.fg)
            } else {
                b_style
            };
            let top_str = box_top(w, top_connectors.contains(id));
            let bot_str = box_bot(w, bot_connectors.contains(id));
            buf.set_stringn(left, top, top_str, w as usize, b_style);
            buf.set_stringn(
                left,
                top + 1,
                format!("│{}│", " ".repeat((w as usize).saturating_sub(2))),
                w as usize,
                b_style,
            );
            buf.set_stringn(left, top + 2, bot_str, w as usize, b_style);

            let right_tag = if n.state == NodeState::Local {
                "local".to_string()
            } else {
                n.rtt.map(format_ms).unwrap_or_default()
            };
            let right_w = Line::raw(&right_tag).width();
            let inner = (w as usize).saturating_sub(2);
            let pad = usize::from(scale != Scale::Compact);
            let avail = inner.saturating_sub(2 * pad);
            let left_full = format!("{} {}", n.dot(), n.display_label(app));
            let left_w = Line::raw(&left_full).width();
            if !right_tag.is_empty() && left_w + 1 + right_w <= avail {
                buf.set_stringn(left + 1 + pad as u16, top + 1, &left_full, left_w, t_style);
                let rx = left + w - 1 - pad as u16 - right_w as u16;
                buf.set_stringn(rx, top + 1, &right_tag, right_w, rtt_style);
            } else {
                let name = truncate_to_width(&left_full, avail);
                buf.set_stringn(left + 1 + pad as u16, top + 1, name, avail, t_style);
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn draw_bus_corridor(
        &self,
        buf: &mut Buffer,
        oy: u16,
        left_x: u16,
        right_x: u16,
        corridor_w: u16,
        edges: &[(String, usize, String, usize, &TopologyEdge)],
        selected_card: Option<&str>,
        p: TuiTheme,
    ) {
        let spine_x = right_x.saturating_sub(4);
        let left_span = spine_x.saturating_sub(left_x);
        let right_span = right_x.saturating_sub(spine_x + 1) as usize;

        // Best outgoing edge per left row.
        let mut left_taps: BTreeMap<usize, &TopologyEdge> = BTreeMap::new();
        for &(_, lr, _, _, edge) in edges {
            left_taps
                .entry(lr)
                .and_modify(|cur| {
                    if edge_rank(edge, selected_card) < edge_rank(cur, selected_card) {
                        *cur = edge;
                    }
                })
                .or_insert(edge);
        }

        // Best incoming reachability state per right row (reflects each target's live status!).
        let mut right_taps: BTreeMap<usize, (EdgeState, bool)> = BTreeMap::new();
        for &(_, _, ref rid, rr, edge) in edges {
            let is_sel = selected_card.is_some() && selected_card == edge.card.as_deref();
            let node_live = self.nodes.get(rid).map_or(EdgeState::Off, |n| match n.state {
                NodeState::Local | NodeState::Live => EdgeState::Active,
                NodeState::Warn => EdgeState::Warn,
                NodeState::Unreachable => EdgeState::Warn,
                NodeState::Offline => EdgeState::Off,
            });
            let eff = match (edge.state, node_live) {
                (_, EdgeState::Active) if edge.state != EdgeState::Warn => EdgeState::Active,
                (EdgeState::Warn, _) | (_, EdgeState::Warn) => EdgeState::Warn,
                (EdgeState::Active, EdgeState::Off) => EdgeState::Off,
                (EdgeState::Info, _) => EdgeState::Info,
                _ => EdgeState::Off,
            };
            right_taps
                .entry(rr)
                .and_modify(|cur| {
                    if (!is_sel, state_ord(eff)) < (!cur.1, state_ord(cur.0)) {
                        *cur = (eff, is_sel);
                    }
                })
                .or_insert((eff, is_sel));
        }

        // Draw left horizontal taps into the spine.
        let mut any_active = false;
        let mut spine_sel = false;
        let mut spine_state = EdgeState::Off;
        for (&lr, &edge) in &left_taps {
            let is_sel = selected_card.is_some() && selected_card == edge.card.as_deref();
            let active = matches!(edge.state, EdgeState::Active | EdgeState::Warn);
            if active {
                any_active = true;
            }
            if is_sel {
                spine_sel = true;
            }
            if state_ord(edge.state) < state_ord(spine_state) {
                spine_state = edge.state;
            }
            let styles = edge_styles(edge.state, is_sel, p);
            let ch = if active { '━' } else { '╌' };
            let bidir = edge.card.as_deref() == Some("wg") || edge.card.as_deref() == Some("tunnel");
            let start = if bidir && left_span >= 4 { "◀" } else { "" };
            let text = fill_labeled(&edge.label, left_span, ch, (start, ""), styles);
            let y = oy + (lr as u16) * ROW_STEP + 1;
            buf.set_line(left_x, y, &text, left_span);
        }

        // Draw right horizontal arrows out of the spine into each Cluster box.
        for (&rr, &(st, is_sel)) in &right_taps {
            let active = matches!(st, EdgeState::Active | EdgeState::Warn);
            if active {
                any_active = true;
            }
            if state_ord(st) < state_ord(spine_state) {
                spine_state = st;
            }
            let style = edge_style(st, is_sel, p);
            let ch = if active { '━' } else { '╌' };
            let arrow = if right_span >= 1 {
                format!("{}▶", ch.to_string().repeat(right_span - 1))
            } else {
                String::new()
            };
            let y = oy + (rr as u16) * ROW_STEP + 1;
            buf.set_stringn(spine_x + 1, y, arrow, right_span, style);
        }

        // Draw vertical bus spine and exact junctions across [min_y..=max_y].
        let min_row = left_taps
            .keys()
            .chain(right_taps.keys())
            .copied()
            .min()
            .unwrap_or(0);
        let max_row = left_taps
            .keys()
            .chain(right_taps.keys())
            .copied()
            .max()
            .unwrap_or(0);
        let min_y = oy + (min_row as u16) * ROW_STEP + 1;
        let max_y = oy + (max_row as u16) * ROW_STEP + 1;
        let spine_st = edge_style(spine_state, spine_sel, p);
        let _ = corridor_w;
        for y in min_y..=max_y {
            let row_opt = (y > oy && (y - oy - 1).is_multiple_of(ROW_STEP))
                .then(|| ((y - oy - 1) / ROW_STEP) as usize);
            let has_l = row_opt.is_some_and(|r| left_taps.contains_key(&r));
            let has_r = row_opt.is_some_and(|r| right_taps.contains_key(&r));
            let has_u = y > min_y;
            let has_d = y < max_y;
            let glyph = junction_glyph(has_u, has_d, has_l, has_r, any_active);
            // Color junction by selected tap if present on this row, else spine style.
            let j_style = row_opt
                .and_then(|r| {
                    left_taps
                        .get(&r)
                        .filter(|e| selected_card.is_some() && selected_card == e.card.as_deref())
                        .map(|e| edge_style(e.state, true, p))
                })
                .unwrap_or(spine_st);
            buf.set_string(spine_x, y, glyph, j_style);
        }
    }

    fn local(&self, buf: &mut Buffer, area: Rect, app: &App, p: TuiTheme) {
        let net = &app.snapshot.network;
        let mut routes: Vec<_> = self.nodes.values().filter(|n| n.card.is_some()).collect();
        routes.extend(
            net.peers
                .iter()
                .filter_map(|peer| self.nodes.get(&peer.name)),
        );
        let first = routes
            .iter()
            .position(|n| n.selected(app))
            .unwrap_or(0)
            .saturating_sub(area.height.saturating_sub(2) as usize);
        let header = format!(
            "◉ {}   egress: {} · {}",
            adapters::host_label(app, &net.machine),
            adapters::egress(app),
            net.underlay.mode
        );
        buf.set_stringn(
            area.x,
            area.y,
            header,
            area.width as usize,
            highlight(
                p.accent,
                matches!(
                    app.network_items.get(app.network_idx),
                    Some(NetworkItemKind::LocalHost)
                ),
                p,
            ),
        );
        for (i, n) in routes
            .iter()
            .skip(first)
            .take(area.height.saturating_sub(1) as usize)
            .enumerate()
        {
            let y = area.y + i as u16 + 1;
            let mut route = n.route.clone();
            let mut name = n.display_label(app).to_owned();
            if let Some(peer) = net.peers.iter().find(|peer| peer.name == n.id) {
                if matches!(peer.mux_state, MuxState::Alive { .. }) {
                    name.push_str(" · mux");
                }
                if !peer.mosh_pids.is_empty() {
                    name.push_str(" · mosh");
                }
            }
            if route.is_empty() {
                route = "unrouted".into();
            }
            let branch = if first + i + 1 == routes.len() {
                "╰"
            } else {
                "├"
            };
            let label = format!("  {branch}── {route:<20} ── {} {name}", n.dot());
            let style = if let Some(card) = app.selected_card()
                && net.peers.iter().any(|peer| {
                    peer.name == n.id && adapters::route_card(peer) == Some(card.id.as_str())
                }) {
                highlight(p.primary, true, p)
            } else if n.state == NodeState::Offline {
                n.text_style(app, p)
            } else {
                n.border_style(app, p)
            };
            let rtt = n.rtt.map(format_ms).unwrap_or_default();
            let len = (rtt.len() as u16).min(area.width);
            buf.set_stringn(area.x, y, label, (area.width - len) as usize, style);
            if len > 0 {
                buf.set_stringn(area.right() - len, y, rtt, len as usize, style);
            }
        }
    }
}

fn box_top(w: u16, top_conn: bool) -> String {
    let inner = (w as usize).saturating_sub(2);
    if top_conn && inner >= 3 {
        let l = inner / 2;
        let r = inner.saturating_sub(l + 1);
        format!("╭{}┴{}╮", "─".repeat(l), "─".repeat(r))
    } else {
        format!("╭{}╮", "─".repeat(inner))
    }
}

fn box_bot(w: u16, bot_conn: bool) -> String {
    let inner = (w as usize).saturating_sub(2);
    if bot_conn && inner >= 3 {
        let l = inner / 2;
        let r = inner.saturating_sub(l + 1);
        format!("╰{}┬{}╯", "─".repeat(l), "─".repeat(r))
    } else {
        format!("╰{}╯", "─".repeat(inner))
    }
}

fn fill_labeled(
    label: &str,
    width: u16,
    ch: char,
    (start, end): (&str, &str),
    (stroke, text): (Style, Style),
) -> Line<'static> {
    let inner = (width as usize).saturating_sub(Line::raw(start).width() + Line::raw(end).width());
    let trimmed = truncate_to_width(label, inner.saturating_sub(2));
    let caption = if trimmed.is_empty() {
        String::new()
    } else {
        format!(" {trimmed} ")
    };
    let rem = inner.saturating_sub(Line::raw(&caption).width());
    let left = ch.to_string().repeat(rem / 2);
    let right = ch.to_string().repeat(rem - rem / 2);
    Line::from(vec![
        Span::styled(format!("{start}{left}"), stroke),
        Span::styled(caption, text),
        Span::styled(format!("{right}{end}"), stroke),
    ])
}

fn junction_glyph(u: bool, d: bool, l: bool, r: bool, heavy: bool) -> &'static str {
    match (u, d, l, r, heavy) {
        (true, true, true, true, true) => "╋",
        (true, true, true, true, false) => "┼",
        (false, true, true, true, true) => "┳",
        (false, true, true, true, false) => "┬",
        (true, false, true, true, true) => "┻",
        (true, false, true, true, false) => "┴",
        (true, true, false, true, true) => "┣",
        (true, true, false, true, false) => "├",
        (true, true, true, false, true) => "┫",
        (true, true, true, false, false) => "┤",
        (false, true, true, false, true) => "┓",
        (false, true, true, false, false) => "┐",
        (false, true, false, true, true) => "┏",
        (false, true, false, true, false) => "┌",
        (true, false, true, false, true) => "┛",
        (true, false, true, false, false) => "┘",
        (true, false, false, true, true) => "┗",
        (true, false, false, true, false) => "└",
        (true, true, false, false, true) => "┃",
        (true, true, false, false, false) => "╎",
        (false, false, true, true, true) => "━",
        (false, false, true, true, false) => "╌",
        _ => if heavy { "━" } else { "╌" },
    }
}

fn state_ord(s: EdgeState) -> u8 {
    match s {
        EdgeState::Active => 0,
        EdgeState::Warn => 1,
        EdgeState::Info => 2,
        EdgeState::Off => 3,
    }
}

fn edge_rank(e: &TopologyEdge, selected_card: Option<&str>) -> (bool, u8, bool) {
    (
        selected_card.is_none() || selected_card != e.card.as_deref(),
        state_ord(e.state),
        e.card.is_none(),
    )
}

fn best_edge<'a>(chans: &'a [TopologyEdge], selected_card: Option<&str>) -> Option<&'a TopologyEdge> {
    chans.iter().min_by_key(|e| edge_rank(e, selected_card))
}

fn edge_styles(state: EdgeState, selected: bool, p: TuiTheme) -> (Style, Style) {
    let stroke = edge_style(state, selected, p);
    let text = if state == EdgeState::Off && !selected {
        stroke.fg(p.fg_muted)
    } else {
        stroke
    };
    (stroke, text)
}

fn edge_style(state: EdgeState, selected: bool, p: TuiTheme) -> Style {
    let color = match state {
        EdgeState::Active => p.ok,
        EdgeState::Warn => p.warn,
        EdgeState::Info => p.info,
        EdgeState::Off => p.rule,
    };
    highlight(color, selected, p)
}

fn highlight(color: Color, selected: bool, p: TuiTheme) -> Style {
    if selected {
        Style::default().fg(p.primary).add_modifier(Modifier::BOLD)
    } else {
        Style::default().fg(color)
    }
}

impl TopologyNode {
    fn display_label(&self, app: &App) -> &str {
        if self.id == "@mesh" && app.mask_ips {
            "Mesh Relay"
        } else {
            adapters::host_label(app, &self.label)
        }
    }

    fn selected(&self, app: &App) -> bool {
        match app.network_items.get(app.network_idx) {
            Some(NetworkItemKind::LocalHost) => self.state == NodeState::Local,
            Some(NetworkItemKind::Peer(id)) => *id == self.id,
            Some(NetworkItemKind::Connection(_)) => app
                .selected_card()
                .is_some_and(|c| Some(&c.id) == self.card.as_ref()),
            _ => false,
        }
    }

    fn border_style(&self, app: &App, p: TuiTheme) -> Style {
        highlight(
            match self.state {
                NodeState::Local => p.accent,
                NodeState::Live => p.ok,
                NodeState::Warn => p.warn,
                NodeState::Unreachable => p.error,
                NodeState::Offline => p.rule,
            },
            self.selected(app),
            p,
        )
    }

    fn text_style(&self, app: &App, p: TuiTheme) -> Style {
        if self.selected(app) {
            Style::default().fg(p.primary).add_modifier(Modifier::BOLD)
        } else if self.state == NodeState::Local {
            Style::default().fg(p.fg_bright).add_modifier(Modifier::BOLD)
        } else if self.state == NodeState::Offline {
            Style::default().fg(p.fg_muted)
        } else {
            Style::default().fg(p.fg_bright)
        }
    }

    fn dot(&self) -> &'static str {
        match self.state {
            NodeState::Local => "◉",
            NodeState::Live => "●",
            NodeState::Warn => "!",
            NodeState::Unreachable => "×",
            NodeState::Offline => "○",
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        model::ChezmoiData,
        tui::{
            tests::{mesh_fixture, relay_fixture},
            ui,
        },
    };
    use ratatui::{Terminal, backend::TestBackend};

    #[test]
    fn offline_edges_keep_labels_readable_and_highlight_selection() {
        let p = TuiTheme::default();
        for selected in [false, true] {
            let styles = edge_styles(EdgeState::Off, selected, p);
            let line = fill_labeled("direct", 16, '╌', ("◀", "▶"), styles);
            assert_eq!(line.width(), 16);
            assert_eq!(line.to_string(), "◀╌╌╌ direct ╌╌╌▶");
            let stroke = if selected { p.primary } else { p.rule };
            let text = if selected { p.primary } else { p.fg_muted };
            assert_eq!(line.spans[0].style.fg, Some(stroke));
            assert_eq!(line.spans[1].style.fg, Some(text));
            assert_eq!(line.spans[2].style.fg, Some(stroke));
        }
    }

    #[test]
    fn offline_nodes_separate_frames_from_layered_and_local_text() {
        let mut app = App::new(mesh_fixture());
        app.network_idx = app
            .network_items
            .iter()
            .position(|item| matches!(item, NetworkItemKind::LocalHost))
            .unwrap();
        let p = app.active_palette();
        let id = &app.snapshot.network.peers[0].name;
        let node = app.topology.nodes.get_mut(id).unwrap();
        node.state = NodeState::Offline;
        node.route = "offline route".into();
        let node = &app.topology.nodes[id];
        assert_eq!(node.border_style(&app, p).fg, Some(p.rule));
        assert_eq!(node.text_style(&app, p).fg, Some(p.fg_muted));

        let area = Rect::new(0, 0, 80, 12);
        let mut buf = Buffer::empty(area);
        app.topology.draw(&mut buf, area, &app, p, TopologyView::Local);
        let cells = buf
            .content()
            .chunks(area.width as usize)
            .find(|row| {
                let text: String = row.iter().map(|cell| cell.symbol()).collect();
                text.contains("offline route")
            })
            .expect("offline peer in local view");
        assert_eq!(cells[6].symbol(), "o");
        assert_eq!(cells[6].fg, p.fg_muted);
    }

    fn fleet(extra: bool) -> App {
        let mut snapshot = mesh_fixture();
        let merged = format!(
            "{}\n{}",
            include_str!("../../../.chezmoidata/profiles.toml"),
            include_str!("../../../tests/fixtures/fleet.toml"),
        );
        let mut data: ChezmoiData = basic_toml::from_str(&merged).unwrap();
        let tools: ChezmoiData = basic_toml::from_str(include_str!("../../../.chezmoidata/tools.toml")).unwrap();
        for (k, v) in tools.bundles {
            data.bundles.entry(k).or_insert(v);
        }
        if extra {
            data.hosts.insert(
                "macbook".into(),
                crate::model::HostSpec {
                    bundles: Some(vec!["core".into()]),
                    wg: true,
                    network_order: Some(30),
                    network_tier: Some("personal".into()),
                    ..Default::default()
                },
            );
        }
        let net = &mut snapshot.network;
        let mut alma = relay_fixture().network.alma.unwrap();
        alma.role = "on-demand".into();
        alma.state = "standby".into();
        alma.active = false;
        net.alma = Some(alma);
        for id in data.hosts.keys() {
            if id == &net.machine || net.peers.iter().any(|p| p.name == *id) {
                continue;
            }
            let mut peer = net.peers[0].clone();
            peer.name = id.clone();
            peer.alias = id.clone();
            peer.mosh_pids.clear();
            peer.mux_state = MuxState::None;
            peer.is_campus = id == "lab-node";
            peer.rtt_ms = match id.as_str() {
                "lab-node" => Some(28.),
                "edge-node" => Some(74.),
                _ => None,
            };
            peer.proxy_jump = None;
            net.peers.push(peer);
        }
        snapshot.data = Some(data);
        App::new(snapshot)
    }

    fn preview(app: &App) -> String {
        let (w, h) = app.topology.layout.size;
        let mut t = Terminal::new(TestBackend::new(w, h)).unwrap();
        t.draw(|f| {
            let area = f.area();
            app.topology.draw(
                f.buffer_mut(),
                area,
                app,
                app.active_palette(),
                TopologyView::Layered,
            );
        })
        .unwrap();
        let buffer = t.backend().buffer();
        (0..h)
            .map(|y| {
                (0..w)
                    .map(|x| buffer[(x, y)].symbol())
                    .collect::<String>()
                    .trim_end()
                    .to_owned()
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    #[test]
    fn fleet_previews_and_viewport_fallback() {
        for extra in [false, true] {
            let mut app = fleet(extra);
            let n = if extra { 7 } else { 6 };
            let rendered = preview(&app);
            println!("{n} nodes:\n{rendered}");
            assert_eq!(app.topology.layout.nodes.len(), n);
            for node in app.topology.nodes.values() {
                assert!(rendered.contains(&node.label), "{rendered}");
            }
            assert!(rendered.contains("alma relay"), "{rendered}");
            assert!(rendered.contains("◉ host-b"), "{rendered}");
            assert!(rendered.contains("direct"), "{rendered}");
            assert!(!rendered.contains("SSH jump"), "mesh-hub and lab-node must not have fake SSH jump:\n{rendered}");
            assert!(!rendered.contains('★'), "local node must not use star glyph:\n{rendered}");
            if !extra {
                // Verify switching local host to host-a keeps the exact same geometry and direct edge.
                let mut ws_snap = app.snapshot.clone();
                ws_snap.network.machine = "host-a".into();
                let ws_app = App::new(ws_snap);
                let ws_rendered = preview(&ws_app);
                assert_eq!(ws_app.topology.layout.nodes, app.topology.layout.nodes);
                assert!(ws_rendered.contains("◉ host-a"), "{ws_rendered}");
                assert!(ws_rendered.contains("direct"), "{ws_rendered}");
                assert!(!ws_rendered.contains('★'), "{ws_rendered}");
            }
            assert_eq!(
                app.topology
                    .view(TopologyView::Layered, Rect::new(0, 0, 12, 40)),
                TopologyView::Local
            );
            assert_eq!(
                app.topology
                    .view(TopologyView::Layered, Rect::new(0, 0, 200, 2)),
                TopologyView::Local
            );
            for (w, h) in [(160, 42), (120, 34), (80, 24), (60, 24), (40, 8), (10, 2)] {
                let mut term = Terminal::new(TestBackend::new(w, h)).unwrap();
                term.draw(|f| ui::render(f, &mut app)).unwrap();
                if w == 120 {
                    assert!(
                        term.backend()
                            .buffer()
                            .content
                            .iter()
                            .map(|c| c.symbol())
                            .collect::<String>()
                            .contains("Topology · Global")
                    );
                }
                if w == 60 {
                    assert!(
                        term.backend()
                            .buffer()
                            .content
                            .iter()
                            .map(|c| c.symbol())
                            .collect::<String>()
                            .contains("Topology · Local")
                    );
                }
            }
        }
    }

    #[test]
    fn two_nodes_and_disconnected_profiles() {
        let mut snapshot = mesh_fixture();
        let mut data = ChezmoiData::default();
        data.hosts.insert(
            "host-b".into(),
            crate::model::HostSpec {
                bundles: Some(vec![]),
                network_tier: Some("personal".into()),
                ..Default::default()
            },
        );
        data.hosts.insert(
            "host-a".into(),
            crate::model::HostSpec {
                bundles: Some(vec![]),
                network_tier: Some("cluster".into()),
                ..Default::default()
            },
        );
        snapshot.data = Some(data);
        snapshot.network.peers.truncate(1);
        snapshot.network.peers[0].is_campus = false;
        let mut app = App::new(snapshot);
        assert_eq!(app.topology.nodes.len(), 2);
        assert!(preview(&app).contains("direct"));
        app.snapshot.network.peers.clear();
        app.refresh_connections();
        assert_eq!(preview(&app).matches('╭').count(), 2);
    }

    #[test]
    fn mesh_and_vpn_without_wg_keep_three_tiers_stable() {
        use crate::tui::tests::easytier_fixture;
        let mut app = App::new(easytier_fixture());
        let before = app.topology.layout.clone();
        assert_eq!(before.cols, [Tier::Edge, Tier::Personal, Tier::Cluster]);
        assert_eq!(app.topology.tiers["@mesh"], Tier::Edge);
        assert_eq!(app.topology.tiers["host-a"], Tier::Personal);
        assert_eq!(app.topology.tiers["cluster"], Tier::Cluster);
        assert_eq!(app.topology.nodes["@mesh"].card.as_deref(), Some("mesh"));
        assert!(app.snapshot.network.wg.is_none() && app.snapshot.network.wg_topology.is_none());
        let channel = |app: &App, from: &str, to: &str, id: &str| {
            app.topology.edges[&(from.into(), to.into())]
                .iter()
                .find(|e| e.card.as_deref() == Some(id))
                .unwrap()
                .clone()
        };
        assert_eq!(
            channel(&app, "host-b", "cluster", "vpn").label,
            "campus vpn"
        );
        for host in ["host-a", "host-b"] {
            assert_eq!(
                channel(&app, "@mesh", host, "mesh").state,
                EdgeState::Active
            );
        }
        assert_eq!(channel(&app, "host-a", "cluster", "mesh").label, "mesh p2p");
        assert!(
            app.topology.edges[&("host-b".into(), "cluster".into())]
                .iter()
                .all(|e| e.card.as_deref() != Some("mesh"))
        );
        assert_eq!(channel(&app, "@mesh", "host-a", "mesh").label, "mesh p2p");
        assert!(preview(&app).contains("relay.example"));

        app.mask_ips = true;
        let mut mesh = app.snapshot.network.mesh.clone().unwrap();
        mesh.peers[0].route = "mesh-relay";
        let mut peers = app.snapshot.network.peers.clone();
        for peer in &mut peers {
            peer.refresh_mesh_route(&mesh, Some("mesh0"));
        }
        app.topology = TopologyGraph::default();
        app.apply_probe_update(crate::network::ProbeUpdate {
            mesh: Some(mesh.clone()),
            peers: Some(peers),
            rtts: BTreeMap::from([("@mesh:relay".into(), Some(22.))]),
            ..Default::default()
        });
        assert_eq!(app.topology.layout, before);
        assert_eq!(app.topology.nodes["@mesh"].display_label(&app), "Mesh Relay");
        assert_eq!(channel(&app, "@mesh", "host-a", "mesh").label, "mesh relay");
        assert_eq!(
            channel(&app, "host-a", "cluster", "mesh").label,
            "mesh relay"
        );
        assert_eq!(
            app.latency_history["@mesh:relay"].stats().latest_ms,
            Some(22.)
        );

        app.mask_ips = false;
        app.snapshot.data.as_mut().unwrap().vpns.clear();
        app.snapshot.network.peers.clear();
        app.snapshot.network.mesh = Some(crate::mesh::MeshStatusReport {
            state: "inactive".into(),
            ..Default::default()
        });
        app.topology = TopologyGraph::default();
        app.refresh_connections();
        assert_eq!(app.topology.layout, before);
        assert_eq!(app.topology.nodes["@mesh"].label, "Mesh Relay");
        assert_eq!(
            channel(&app, "@mesh", "host-b", "mesh").state,
            EdgeState::Off
        );
        assert!(
            app.topology.edges[&("host-a".into(), "cluster".into())]
                .iter()
                .all(|e| e.card.as_deref() != Some("mesh"))
        );
        assert_eq!(
            channel(&app, "host-b", "cluster", "vpn").label,
            "campus vpn"
        );
    }

    #[test]
    fn mesh_observations_drive_card_and_edges_without_inventing_relays() {
        use crate::tui::{cards::State, tests::easytier_fixture};
        let mut app = App::new(easytier_fixture());
        let mut m = app.snapshot.network.mesh.clone().unwrap();
        let relay = m.relays.pop().unwrap();
        let mut peer = m.peers.pop().unwrap();
        for (state, observed, route, expected, node) in [
            ("checking", false, "mesh", "mesh", NodeState::Offline),
            ("inactive", false, "mesh", "mesh", NodeState::Offline),
            ("active", false, "mesh", "mesh", NodeState::Warn),
            ("active", true, "mesh-direct", "mesh p2p", NodeState::Live),
            ("active", true, "mesh-relay", "mesh relay", NodeState::Live),
        ] {
            m.state = state.into();
            peer.route = route;
            m.peers = observed.then(|| peer.clone()).into_iter().collect();
            m.relays = observed.then(|| relay.clone()).into_iter().collect();
            let mut peers = app.snapshot.network.peers.clone();
            for p in &mut peers {
                p.refresh_mesh_route(&m, Some("mesh0"));
            }
            app.apply_probe_update(crate::network::ProbeUpdate {
                mesh: Some(m.clone()),
                peers: Some(peers),
                ..Default::default()
            });
            assert_eq!(app.topology.nodes["@mesh"].state, node);
            let card = app
                .connection_cards
                .iter()
                .find(|c| c.id == "mesh")
                .unwrap();
            assert_eq!(matches!(card.state, State::On), state == "active");
            let raw = serde_json::to_string(&card.content).unwrap();
            assert!(raw.contains(state));
            assert_eq!(raw.contains("mesh-relay"), route == "mesh-relay");
            let remote = &app.topology.edges[&("@mesh".into(), "host-a".into())][0];
            assert_eq!(remote.label, expected);
            assert_eq!(remote.state == EdgeState::Active, observed);
            let local = &app.topology.edges[&("@mesh".into(), "host-b".into())][0];
            assert_eq!(local.state == EdgeState::Active, observed);
            assert_eq!(app.snapshot.network.peers[0].route_kind, route);
        }
    }

    #[test]
    fn same_column_vpn_is_visible_in_both_directions_and_across_rows() {
        use crate::tui::tests::easytier_fixture;
        for (target, extra) in [
            ("cluster", false),
            ("", false),
            ("host-a", false),
            ("host-a", true),
        ] {
            let mut snap = easytier_fixture();
            let data = snap.data.as_mut().unwrap();
            let vpn = data.vpns.get_mut("campus").unwrap();
            vpn.campus_ssh_host = target.into();
            vpn.campus_probe_endpoint = "192.0.2.8:22".into();
            if target == "host-a" && !extra {
                data.hosts.get_mut("host-a").unwrap().network_order = Some(1);
                data.hosts.get_mut("host-b").unwrap().network_order = Some(2);
            }
            if extra {
                let mut middle = data.hosts["host-a"].clone();
                middle.network_order = Some(2);
                data.hosts.insert("middle".into(), middle);
                data.hosts.get_mut("host-a").unwrap().network_order = Some(3);
                data.hosts.get_mut("host-b").unwrap().network_order = Some(1);
            }
            let mut app = App::new(snap);
            app.network_idx = app
                .connection_cards
                .iter()
                .position(|c| c.id == "vpn")
                .unwrap();
            let dest = if target.is_empty() { "cluster" } else { target };
            assert!(
                app.topology.edges[&("host-b".into(), dest.into())]
                    .iter()
                    .any(|e| e.card.as_deref() == Some("vpn"))
            );
            let screen = preview(&app);
            assert!(screen.contains("campus vpn"), "{target}: {screen}");
            if extra {
                let pos = &app.topology.layout.placements;
                assert_eq!(pos["host-b"].row + 2, pos["host-a"].row);
                assert!(screen.contains("middle"));
            }
        }
    }

    #[test]
    fn deselected_mesh_cluster_has_no_synthetic_lan_edge() {
        let mut snap = crate::tui::tests::easytier_fixture();
        snap.network.mesh = None;
        let data = snap.data.as_mut().unwrap();
        data.hosts.get_mut("host-b").unwrap().vpns.clear();
        let cluster = &mut snap.network.peers[1];
        cluster.route_kind = "mesh".into();
        cluster.probe_ip = None;
        let app = App::new(snap);
        assert!(app.topology.nodes.contains_key("cluster"));
        assert!(app.topology.edges.values().flatten().all(|e| e.to != "cluster"));
    }

    #[test]
    fn standby_vpn_leaves_room_for_live_campus_lan() {
        let mut snap = crate::tui::tests::easytier_fixture();
        snap.network.vpn.as_mut().unwrap().entries[0].state = "standby".into();
        snap.network.mesh.as_mut().unwrap().state = "inactive".into();
        snap.network.underlay.mode = "campus-lan".into();
        let cluster = &mut snap.network.peers[1];
        cluster.route_kind = "campus-lan".into();
        cluster.mesh_address = None;
        let app = App::new(snap);
        let channels = &app.topology.edges[&("host-b".into(), "cluster".into())];
        assert!(channels.iter().any(|e| e.state == EdgeState::Info));
        let best = best_edge(channels, None).unwrap();
        assert_eq!(best.label, "campus lan");
        assert_eq!(best.state, EdgeState::Active);
        assert!(preview(&app).contains("campus lan"));
    }

    #[test]
    fn mesh_anchor_and_campus_fallback_keep_jump_geometry_stable() {
        use crate::tui::tests::easytier_fixture;
        let mut snap = easytier_fixture();
        let data = snap.data.as_mut().unwrap();
        data.hosts.get_mut("host-b").unwrap().vpns.clear();
        data.hosts
            .insert("other".into(), data.hosts["cluster"].clone());
        let mut other = snap.network.peers[1].clone();
        other.name = "other".into();
        other.alias = "other".into();
        other.hostname = "192.0.2.3".into();
        other.mesh_address = None;
        other.route_kind = "campus-lan".into();
        other.probe_ip = Some(other.hostname.clone());
        snap.network.peers.push(other);
        let mut app = App::new(snap);
        let before = app.topology.layout.clone();
        let links = |app: &App, from: &str, to: &str, label: &str| {
            app.topology.edges[&(from.into(), to.into())]
                .iter()
                .any(|e| e.label == label)
        };
        assert!(links(&app, "host-a", "cluster", "mesh p2p"));
        assert!(!links(&app, "host-b", "cluster", "mesh p2p"));
        assert!(links(&app, "host-b", "other", "campus lan"));
        app.snapshot.network.mesh.as_mut().unwrap().state = "inactive".into();
        let cluster = &mut app.snapshot.network.peers[1];
        cluster.route_kind = "campus-lan".into();
        cluster.mesh_address = None;
        app.refresh_connections();
        assert!(links(&app, "host-b", "cluster", "campus lan"));
        assert!(preview(&app).contains("campus lan"));
        assert_eq!(before, app.topology.layout);

        app.snapshot.network.peers[1].proxy_jump = Some("host-a".into());
        app.snapshot.network.peers[1].route_kind = "ssh-tunnel".into();
        app.snapshot.network.peers[2].proxy_jump = Some("cluster".into());
        app.refresh_connections();
        assert_eq!(before, app.topology.layout);
        app.topology = TopologyGraph::default();
        app.refresh_connections();
        assert_eq!(before, app.topology.layout);
        assert!(
            app.topology
                .layout
                .edge_keys
                .contains(&("host-a".into(), "cluster".into()))
        );
        assert!(
            !app.topology
                .layout
                .edge_keys
                .contains(&("cluster".into(), "other".into()))
        );
        assert!(preview(&app).contains("SSH jump"));
    }

    #[test]
    fn external_mesh_projection_reloads_ssh_before_probing() {
        use crate::{mesh, network, tui::tests::easytier_fixture};
        use std::{env, fs, process::Command};
        // Run real ssh -G against an isolated config. Only loopback TCP is
        // reachable; no systemctl, ping, VPN, or live Mesh daemon is needed.
        if env::var_os("TEST_MESH_PROJECTION_CHILD").is_none() {
            let Some(ssh) = crate::infra::which("ssh") else {
                return;
            };
            let home = env::temp_dir().join(format!("mesh-projection-{}", std::process::id()));
            fs::create_dir(&home).unwrap();
            std::os::unix::fs::symlink(ssh, home.join("ssh")).unwrap();
            let output = Command::new(env::current_exe().unwrap())
                .args([
                    "--exact",
                    "tui::topology::tests::external_mesh_projection_reloads_ssh_before_probing",
                    "--nocapture",
                ])
                .env_clear()
                .env("HOME", &home)
                .env("PATH", &home)
                .env("TEST_MESH_PROJECTION_CHILD", "1")
                .output()
                .unwrap();
            fs::remove_dir_all(&home).unwrap();
            assert!(
                output.status.success(),
                "{}",
                String::from_utf8_lossy(&output.stderr)
            );
            assert!(String::from_utf8_lossy(&output.stdout).contains("1 passed"));
            return;
        }
        let home = crate::infra::home_dir();
        let dropin = home.join(mesh::DROPIN);
        fs::create_dir_all(dropin.parent().unwrap()).unwrap();
        let mut snap = easytier_fixture();
        let data = snap.data.as_mut().unwrap();
        data.hosts
            .insert("other".into(), data.hosts["cluster"].clone());
        fs::write(&dropin, "# Managed by dotfiles network mesh\nHost ClUsTeR\n    HostName 127.0.0.1\n    Port 22\n").unwrap();
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&dropin, fs::Permissions::from_mode(0o600)).unwrap();
        assert!(
            network::collect_bootstrap_report(Some(data))
                .peers
                .is_empty()
        );
        fs::write(home.join(".ssh/config"), format!(
            "Include {}\nHost cluster\n HostName 127.0.0.3\nHost other\n HostName 127.0.0.4\n ProxyJump cluster\n", dropin.display()
        )).unwrap();
        fs::set_permissions(home.join(".ssh/config"), fs::Permissions::from_mode(0o600)).unwrap();
        let bootstrap = network::collect_bootstrap_report(Some(data));
        let cluster = bootstrap
            .peers
            .iter()
            .find(|p| p.name == "cluster")
            .unwrap();
        assert_eq!(cluster.mesh_address.as_deref(), Some("127.0.0.1"));
        assert_eq!(cluster.route_detail, "mesh0 checking");
        fs::remove_file(&dropin).unwrap();
        snap.network.peer_candidates = vec!["cluster".into(), "other".into()];
        snap.network.mesh = mesh::collect_mesh_bootstrap(true);
        let mut app = App::new(snap);
        let cycle = |app: &mut App| {
            let mut m = mesh::collect_mesh_bootstrap(true).unwrap();
            m.state = if m.ssh { "active" } else { "inactive" }.into();
            m.interface = m.ssh;
            if m.ssh {
                let mut anchor = easytier_fixture().network.mesh.unwrap().peers.remove(0);
                anchor.proxy_cidrs = vec!["127.0.0.1/32".into(), "127.0.0.2/32".into()];
                m.peers.push(anchor);
            }
            let update = if m.ssh {
                network::run_probe_cycle_with_mesh(
                    &app.snapshot.network,
                    &[],
                    &Default::default(),
                    Some(m),
                    |_| Some("mesh0".into()),
                )
            } else {
                network::run_probe_cycle(&app.snapshot.network, &[], &Default::default())
            };
            app.apply_probe_update(update);
        };
        cycle(&mut app);
        assert_eq!(app.snapshot.network.peers[1].route_kind, "ssh-tunnel");
        assert!(!app.latency_history.contains_key("cluster"));
        let layout = app.topology.layout.clone();
        assert!(preview(&app).contains("SSH jump"));
        for ip in ["127.0.0.1", "127.0.0.2"] {
            let socket = std::net::TcpListener::bind((ip, 0)).unwrap();
            socket.set_nonblocking(true).unwrap();
            let port = socket.local_addr().unwrap().port();
            let tmp = dropin.with_extension("new");
            fs::write(&tmp, format!(
                "# Managed by dotfiles network mesh\nHost cluster other\n HostName {ip}\n Port {port}\n ProxyJump none\n"
            )).unwrap();
            fs::rename(tmp, &dropin).unwrap();
            cycle(&mut app);
            assert_eq!(app.topology.layout, layout);
            assert!(!preview(&app).contains("SSH jump"));
            for peer in &app.snapshot.network.peers {
                assert_eq!(peer.hostname, ip);
                assert_eq!(peer.port, port);
                assert!(peer.proxy_jump.is_none());
                assert_eq!(peer.route_kind, "mesh-direct");
                assert_eq!(peer.route_detail, "mesh0 via host-a");
                assert_eq!(peer.probe_ip.as_deref(), Some(ip));
                assert_eq!(app.latency_history[&peer.name].samples, [peer.rtt_ms]);
            }
            // Loopback ICMP may succeed, but TCP must never reach the proxy.
            assert_eq!(socket.accept().unwrap_err().kind(), std::io::ErrorKind::WouldBlock);
        }
        fs::remove_file(dropin).unwrap();
        for _ in 0..2 {
            cycle(&mut app);
            assert_eq!(app.topology.layout, layout);
            assert!(preview(&app).contains("SSH jump"));
            assert_eq!(app.snapshot.network.peers[0].hostname, "127.0.0.3");
            assert_eq!(
                app.snapshot.network.peers[1].proxy_jump.as_deref(),
                Some("cluster")
            );
            assert!(!app.latency_history.contains_key("cluster"));
        }

        // No SSH revision or service transition: RPC alone can add and withdraw
        // ownership of a previously ordinary SSH destination.
        let mut current = app.snapshot.network.mesh.clone().unwrap();
        current.state = "active".into();
        current.interface = true;
        app.snapshot.network.mesh = Some(current.clone());
        let refresh = |app: &mut App, current: &mesh::MeshStatusReport| {
            let update = network::run_probe_cycle_with_mesh(
                &app.snapshot.network,
                &[],
                &Default::default(),
                Some(current.clone()),
                |_| Some("lo".into()),
            );
            app.apply_probe_update(update);
        };
        let mut anchor = easytier_fixture().network.mesh.unwrap().peers.remove(0);
        anchor.proxy_cidrs = vec!["127.0.0.3/32".into()];
        current.peers.push(anchor);
        refresh(&mut app, &current);
        let peer = &app.snapshot.network.peers[0];
        assert!(peer.via_mesh() && peer.probe_ip.is_none());
        // RTT jitter must not run ssh -G again.
        app.snapshot.network.peers[0].alias = "cached".into();
        current.peers[0].rtt_ms = Some(99.);
        refresh(&mut app, &current);
        assert_eq!(app.snapshot.network.peers[0].alias, "cached");
        current.peers[0].proxy_cidrs.clear();
        refresh(&mut app, &current);
        assert!(!app.snapshot.network.peers[0].via_mesh());
        current.peers[0].ipv4 = "127.0.0.3".parse().unwrap();
        refresh(&mut app, &current);
        assert!(app.snapshot.network.peers[0].via_mesh());
        current.peers.clear();
        refresh(&mut app, &current);
        assert!(!app.snapshot.network.peers[0].via_mesh());
    }

    #[test]
    fn public_profiles_have_no_mesh_nodes_or_controls() {
        let mut data: ChezmoiData =
            basic_toml::from_str(include_str!("../../../.chezmoidata/profiles.toml")).unwrap();
        for profile in ["minimal", "server", "desktop", "container"] {
            data.profile = profile.into();
            data.hosts = crate::tui::tests::easytier_fixture().data.unwrap().hosts;
            assert!(data.resolved_hosts().iter().any(|s| s.mesh()));
            let mut snap = crate::doctor::build_bootstrap_snapshot();
            snap.network = crate::network::collect_bootstrap_report(Some(&data));
            assert!(
                serde_json::to_value(&snap.network)
                    .unwrap()
                    .get("mesh")
                    .is_none()
            );
            snap.data = Some(data.clone());
            let app = App::new(snap);
            assert!(!app.topology.nodes.contains_key("@mesh"));
            assert!(
                app.topology
                    .edges
                    .values()
                    .all(|channels| !channels.is_empty()
                        && channels.iter().all(|e| e.card.as_deref() != Some("mesh")))
            );
            assert!(!app.connection_cards.iter().any(|c| c.id == "mesh"));
        }
    }

    #[test]
    fn live_changes_do_not_change_layout() {
        let mut app = fleet(false);
        let before = app.topology.layout.nodes.clone();
        let placements = app.topology.layout.placements.clone();
        let before_states = |app: &App| {
            app.topology
                .edges
                .values()
                .flatten()
                .map(|e| e.state)
                .collect::<Vec<_>>()
        };
        let states = before_states(&app);
        let n = &mut app.snapshot.network;
        n.vpn.as_mut().unwrap().entries[0].state = "off".into();
        n.wg.as_mut().unwrap().active = false;
        let relay = n.alma.as_mut().unwrap();
        relay.active = false;
        relay.state = "off".into();
        for provider in &mut relay.providers {
            provider.state = "off".into();
        }
        for peer in &mut n.peers {
            peer.rtt_ms = None;
            peer.route_kind = "wan".into();
        }
        app.network_idx = 1;
        app.topology = TopologyGraph::default(); // Force a cold layout, not just a cache hit.
        app.refresh_connections();
        assert_ne!(states, before_states(&app));
        assert_eq!(before, app.topology.layout.nodes);
        assert_eq!(placements, app.topology.layout.placements);
    }

    #[test]
    fn public_profiles_do_not_leak_into_fleet_or_single_host_topology() {
        let public_data: ChezmoiData =
            basic_toml::from_str(include_str!("../../../.chezmoidata/profiles.toml")).unwrap();
        let fleet_only = fleet(false);

        // Private overlay merged onto public profiles.toml must keep public profiles out of topology,
        // peer discovery, and Herdr peer candidates.
        let mut merged_snap = fleet_only.snapshot.clone();
        let mut merged_data = merged_snap.data.clone().unwrap();
        merged_data.bundles.entry("agents".into()).or_default().mise.push("herdr".into());
        merged_data.host = "host-b".into();
        let boot_peers: Vec<String> = crate::network::collect_bootstrap_report(Some(&merged_data))
            .peers
            .into_iter()
            .map(|p| p.name)
            .collect();
        let herdr_names: Vec<String> = crate::herdr::completion_candidates(Some(&merged_data))
            .into_iter()
            .map(|(name, _)| name)
            .collect();
        merged_snap.data = Some(merged_data);
        let merged_app = App::new(merged_snap);
        let merged_rendered = preview(&merged_app);

        assert_eq!(merged_app.topology.layout.nodes, fleet_only.topology.layout.nodes);
        assert_eq!(
            merged_app.topology.layout.placements,
            fleet_only.topology.layout.placements
        );
        for profile in ["minimal", "server", "desktop", "container"] {
            assert!(!merged_app.topology.nodes.contains_key(profile), "{profile} leaked into nodes");
            assert!(!merged_rendered.contains(profile), "{profile} leaked into render:\n{merged_rendered}");
            assert!(!boot_peers.iter().any(|p| p == profile), "{profile} leaked into bootstrap peers");
            assert!(!herdr_names.iter().any(|p| p == profile), "{profile} leaked into herdr peers");
        }

        // Public-only install without private overlay renders only the active profile, with no peers.
        let mut single_data = public_data;
        single_data.profile = "desktop".into();
        let single_net = crate::network::collect_bootstrap_report(Some(&single_data));
        assert!(single_net.peers.is_empty(), "public-only profile must have no peers: {:?}", single_net.peers);
        let mut single_snap = crate::doctor::build_bootstrap_snapshot();
        single_snap.network = single_net;
        single_snap.data = Some(single_data);
        let single_app = App::new(single_snap);
        let single_rendered = preview(&single_app);
        assert_eq!(
            single_app.topology.nodes.keys().cloned().collect::<Vec<_>>(),
            vec!["desktop".to_string()]
        );
        assert!(single_rendered.contains("◉ desktop"), "{single_rendered}");
        for other in ["minimal", "server", "container"] {
            assert!(!single_rendered.contains(other), "{other} leaked into single-host render:\n{single_rendered}");
        }

        // Mixed mode: public profile active while a private fleet is attached must still show local profile node.
        let mut mixed_snap = fleet_only.snapshot.clone();
        let mut mixed_data = mixed_snap.data.clone().unwrap();
        mixed_data.host.clear();
        mixed_data.profile = "server".into();
        mixed_snap.network.machine = "server".into();
        mixed_snap.data = Some(mixed_data);
        let mixed_app = App::new(mixed_snap);
        assert!(
            mixed_app.topology.nodes.get("server").is_some_and(|n| n.state == NodeState::Local),
            "active public profile must appear as local node when fleet is attached: {:?}",
            mixed_app.topology.nodes.keys().collect::<Vec<_>>()
        );
        for other in ["minimal", "desktop", "container"] {
            assert!(!mixed_app.topology.nodes.contains_key(other), "inactive profile {other} leaked");
        }
    }
}
