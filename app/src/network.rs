use crate::alma::{self, AlmaProviderSummary, AlmaStatusReport};
use crate::mesh::{self, MeshStatusReport};
use crate::infra::{
    home_dir, deployed_context, which,
};
use crate::process::{run_probe, run_capture_timeout_env};
pub(crate) use crate::platform::{NetDevBytes, read_proc_net_dev};
use crate::platform::{MoshSession, default_physical_iface, ip_route_dev, read_iface_ipv4_addrs,
    read_iface_mtu, read_iface_up, scan_mosh_clients, unit_is_active};
#[cfg(test)]
use crate::platform::{parse_mosh_cmdline, parse_proc_net_dev};
use crate::model::{ChezmoiData, NetworkSpec, VpnProfileSpec};
use crate::ssh_config::SshHostConfig;
use crate::vpn::{self, VpnStatusReport};
use crate::wg::{self, WgStatusReport, WgTopology};
use anyhow::Result;
use serde::Serialize;
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::fs;
use std::net::{IpAddr, Ipv4Addr, SocketAddr, TcpStream};
use std::os::unix::fs::FileTypeExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Mutex, OnceLock};
use std::thread;
use std::time::{Duration, Instant};

pub const TUNNEL_TEMPLATE_UNIT: &str = "ssh-tunnel@.service";
pub const LATENCY_HISTORY_CAP: usize = 40;
pub const RATE_HISTORY_CAP: usize = 30;
pub const CAMPUS_WARN_RTT_MS: f64 = 180.0;
pub const MESH_RELAY_KEY: &str = "@mesh:relay";
pub const WAN_WARN_RTT_MS: f64 = 600.0;
const MUX_CHECK_TIMEOUT: Duration = Duration::from_millis(300);
const MUX_EXIT_TIMEOUT: Duration = Duration::from_millis(500);
const REMOTE_ALMA_PROBE_TIMEOUT: Duration = Duration::from_millis(1500);
const TCP_FALLBACK_PROBE_TIMEOUT: Duration = Duration::from_millis(2000);
const SPARK_CHARS: [char; 8] = ['▁', '▂', '▃', '▄', '▅', '▆', '▇', '█'];

static ICMP_BLOCKED_IPS: OnceLock<Mutex<BTreeSet<String>>> = OnceLock::new();

pub fn warn_rtt_threshold_ms(route: RouteClass) -> f64 {
    if !matches!(route, RouteClass::WanDirect | RouteClass::Unrouted) {
        CAMPUS_WARN_RTT_MS
    } else {
        WAN_WARN_RTT_MS
    }
}

pub fn tunnel_unit_name(target: &str) -> String {
    format!("ssh-tunnel@{target}.service")
}

pub fn tunnel_state_label(service_state: &str) -> &'static str {
    match service_state {
        "active" => "on",
        "activating" | "reloading" => "retrying",
        "unknown" | "unavailable" => "unknown",
        _ => "off",
    }
}

pub fn tunnel_is_running_or_retrying(service_state: &str) -> bool {
    matches!(service_state, "active" | "activating" | "reloading")
}

#[cfg(test)]
pub fn parse_tunnel_instance_name(file_name: &str) -> Option<String> {
    file_name
        .strip_prefix("ssh-tunnel@")
        .and_then(|s| s.strip_suffix(".service"))
        .filter(|s| !s.is_empty())
        .map(ToString::to_string)
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct TunnelEntry {
    pub target: String,
    pub unit: String,
    pub active: bool,
    pub service_state: String,
    pub enabled: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct TunnelStatus {
    pub template_present: bool,
    pub entries: Vec<TunnelEntry>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct InterfaceInfo {
    pub name: String,
    /// `"physical"`, `"vpn"`, `"wg"`, or `"mesh"`
    pub kind: String,
    pub ipv4: Option<String>,
    pub mtu: Option<u32>,
    pub up: bool,
    pub rx_bytes: u64,
    pub tx_bytes: u64,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct UnderlayStatus {
    /// `"campus-lan"`, `"vpn"`, `"off-campus"`, `"offline"`, or `"unknown"`
    pub mode: String,
    pub default_iface: Option<String>,
    pub interfaces: Vec<InterfaceInfo>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct WgPeerSummary {
    pub role: String,
    pub ip: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct WgTopologySummary {
    pub hub: String,
    pub connection_name: Option<String>,
    pub listen_port: u16,
    pub mtu: u16,
    pub peers: BTreeMap<String, WgPeerSummary>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum MuxState {
    None,
    Alive { pid: Option<u32> },
    Stale,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum RouteClass {
    MeshDirect,
    MeshRelay,
    Mesh,
    Wg,
    CampusLan,
    CampusVpn,
    SshTunnel,
    WanDirect,
    Unrouted,
}

impl RouteClass {
    pub fn from_mesh(peer: &mesh::MeshPeerInfo) -> Self {
        match peer.route {
            "mesh-direct" => Self::MeshDirect,
            "mesh-relay" => Self::MeshRelay,
            _ => Self::Mesh,
        }
    }

    pub fn via_mesh(self) -> bool {
        matches!(self, Self::MeshDirect | Self::MeshRelay | Self::Mesh)
    }

    fn fallback_alias(self, name: &str, spec: &NetworkSpec, hub: &str) -> Option<String> {
        if self.via_mesh() {
            return Some(format!("{name}-campus"));
        }
        if self == Self::SshTunnel {
            return None;
        }
        if let Some(tunnel) = spec.tunnels_for(name).first() {
            return Some(format!("{name}-{tunnel}"));
        }
        if matches!(self, Self::Wg | Self::CampusLan | Self::CampusVpn) && !hub.is_empty() && name != hub {
            let alias = format!("{name}-{hub}");
            return resolve_ssh_config(&alias).map(|_| alias);
        }
        None
    }
}

pub fn mesh_rtt_ms(mesh: &MeshStatusReport) -> Option<f64> {
    if !mesh.active() {
        return None;
    }
    mesh.peers.iter()
        .filter(|p| matches!(RouteClass::from_mesh(p), RouteClass::MeshDirect | RouteClass::MeshRelay))
        .filter_map(|p| p.rtt_ms)
        .min_by(f64::total_cmp)
        .or_else(|| mesh.relays.iter().filter_map(|r| r.rtt_ms).min_by(f64::total_cmp))
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct PeerStatus {
    pub name: String,
    pub alias: String,
    pub hostname: String,
    pub port: u16,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub proxy_jump: Option<String>,
    pub route_class: RouteClass,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub proxy_anchor: Option<String>,
    pub route_detail: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fallback_alias: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub wg_address: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mesh_address: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub probe_ip: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rtt_ms: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub control_path: Option<String>,
    pub mux_state: MuxState,
    pub mosh_pids: Vec<u32>,
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct NetworkReport {
    pub machine: String,
    #[serde(skip)]
    pub wg_connection_name: String,
    pub underlay: UnderlayStatus,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub vpn: Option<VpnStatusReport>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub wg: Option<WgStatusReport>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mesh: Option<MeshStatusReport>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub wg_topology: Option<WgTopologySummary>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tunnel: Option<TunnelStatus>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub alma: Option<AlmaStatusReport>,
    pub peers: Vec<PeerStatus>,
    // Retain candidates even if ssh -G has no matching alias while Mesh is off.
    #[serde(skip)]
    pub(crate) network_spec: NetworkSpec,
    #[serde(skip)]
    pub(crate) peer_candidates: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SparkSampleKind {
    Ok,
    Warn,
    Loss,
}

#[derive(Debug, Clone, Default)]
pub struct LatencyStats {
    pub total: usize,
    pub received: usize,
    pub latest_ms: Option<f64>,
    pub min_ms: Option<f64>,
    pub avg_ms: Option<f64>,
    pub max_ms: Option<f64>,
    pub jitter_ms: Option<f64>,
    pub loss_pct: f64,
}

#[derive(Debug, Clone, Default)]
pub struct LatencySeries {
    pub samples: VecDeque<Option<f64>>,
}

impl LatencySeries {
    pub fn push(&mut self, sample: Option<f64>) {
        if self.samples.len() >= LATENCY_HISTORY_CAP {
            self.samples.pop_front();
        }
        self.samples.push_back(sample);
    }

    pub fn stats(&self) -> LatencyStats {
        let total = self.samples.len();
        if total == 0 {
            return LatencyStats::default();
        }
        let mut received = 0usize;
        let mut sum = 0.0f64;
        let mut min_v = f64::INFINITY;
        let mut max_v = f64::NEG_INFINITY;
        let mut prev_ok: Option<f64> = None;
        let mut jitter_sum = 0.0f64;
        let mut jitter_cnt = 0usize;
        let mut latest_ms = None;

        for &s in &self.samples {
            if let Some(ms) = s {
                received += 1;
                sum += ms;
                if ms < min_v {
                    min_v = ms;
                }
                if ms > max_v {
                    max_v = ms;
                }
                if let Some(prev) = prev_ok {
                    jitter_sum += (ms - prev).abs();
                    jitter_cnt += 1;
                }
                prev_ok = Some(ms);
                latest_ms = Some(ms);
            } else {
                prev_ok = None;
            }
        }
        // Keep latest_ms reflecting the newest sample (None if the latest probe dropped).
        if let Some(&last) = self.samples.back() {
            latest_ms = last;
        }
        let loss_pct = ((total - received) as f64 / total as f64) * 100.0;
        LatencyStats {
            total,
            received,
            latest_ms,
            min_ms: (received > 0).then_some(min_v),
            avg_ms: (received > 0).then_some(sum / received as f64),
            max_ms: (received > 0).then_some(max_v),
            jitter_ms: (jitter_cnt > 0).then_some(jitter_sum / jitter_cnt as f64),
            loss_pct,
        }
    }

    pub fn sparkline(&self, max_cols: usize, warn_ms: f64) -> Vec<(char, SparkSampleKind)> {
        if max_cols == 0 || self.samples.is_empty() {
            return Vec::new();
        }
        let skip = self.samples.len().saturating_sub(max_cols);
        let slice: Vec<Option<f64>> = self.samples.iter().skip(skip).copied().collect();
        let valid: Vec<f64> = slice.iter().flatten().copied().collect();
        let min_v = valid.iter().copied().fold(f64::INFINITY, f64::min);
        let max_v = valid.iter().copied().fold(f64::NEG_INFINITY, f64::max);
        let lo = if min_v.is_finite() { min_v * 0.85 } else { 0.0 };
        let hi = if max_v.is_finite() {
            max_v.max(lo + 5.0)
        } else {
            10.0
        };
        let span = (hi - lo).max(1.0);

        slice
            .into_iter()
            .map(|opt| match opt {
                None => ('×', SparkSampleKind::Loss),
                Some(ms) => {
                    let ratio = ((ms - lo) / span).clamp(0.0, 1.0);
                    let idx = (ratio * (SPARK_CHARS.len() - 1) as f64).round() as usize;
                    let kind = if ms >= warn_ms {
                        SparkSampleKind::Warn
                    } else {
                        SparkSampleKind::Ok
                    };
                    (SPARK_CHARS[idx.min(SPARK_CHARS.len() - 1)], kind)
                }
            })
            .collect()
    }
}

#[derive(Debug, Clone)]
pub struct InterfaceRateState {
    pub last_rx: u64,
    pub last_tx: u64,
    pub last_at: Instant,
    pub rx_bps: f64,
    pub tx_bps: f64,
    pub rx_history: VecDeque<f64>,
    pub tx_history: VecDeque<f64>,
}

impl InterfaceRateState {
    pub fn new(rx: u64, tx: u64, now: Instant) -> Self {
        Self {
            last_rx: rx,
            last_tx: tx,
            last_at: now,
            rx_bps: 0.0,
            tx_bps: 0.0,
            rx_history: VecDeque::with_capacity(RATE_HISTORY_CAP),
            tx_history: VecDeque::with_capacity(RATE_HISTORY_CAP),
        }
    }

    pub fn update(&mut self, rx: u64, tx: u64, now: Instant) {
        let dt = now.duration_since(self.last_at).as_secs_f64();
        if dt > 0.05 {
            self.rx_bps = rx.saturating_sub(self.last_rx) as f64 / dt;
            self.tx_bps = tx.saturating_sub(self.last_tx) as f64 / dt;
            if self.rx_history.len() >= RATE_HISTORY_CAP {
                self.rx_history.pop_front();
            }
            if self.tx_history.len() >= RATE_HISTORY_CAP {
                self.tx_history.pop_front();
            }
            self.rx_history.push_back(self.rx_bps);
            self.tx_history.push_back(self.tx_bps);
            self.last_rx = rx;
            self.last_tx = tx;
            self.last_at = now;
        }
    }

    pub fn sparkline_bytes(hist: &VecDeque<f64>, max_cols: usize) -> String {
        if max_cols == 0 || hist.is_empty() {
            return String::new();
        }
        let skip = hist.len().saturating_sub(max_cols);
        let slice: Vec<f64> = hist.iter().skip(skip).copied().collect();
        let max_v = slice.iter().copied().fold(0.0f64, f64::max).max(1024.0);
        slice
            .into_iter()
            .map(|v| {
                let idx = ((v / max_v).clamp(0.0, 1.0) * (SPARK_CHARS.len() - 1) as f64).round()
                    as usize;
                SPARK_CHARS[idx.min(SPARK_CHARS.len() - 1)]
            })
            .collect()
    }
}

#[derive(Debug, Clone, Default)]
pub struct ProbeUpdate {
    pub rtts: BTreeMap<String, Option<f64>>,
    pub mux_states: BTreeMap<String, MuxState>,
    pub mosh_by_peer: BTreeMap<String, Vec<u32>>,
    pub vpn_rtt_ms: Option<u64>,
    pub vpn_state: Option<String>,
    pub vpn_transport: Option<String>,
    pub vpn_detail: Option<String>,
    pub vpn_service_state: Option<String>,
    pub vpn_address: Option<String>,
    pub wg_active: Option<bool>,
    pub mesh: Option<MeshStatusReport>,
    pub peers: Option<Vec<PeerStatus>>,
    pub alma: Option<AlmaStatusReport>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MuxCleanResult {
    NotPresent,
    SkippedAlive,
    Closed,
    RemovedStale,
    Failed,
}

struct NetworkInputs {
    machine: String,
    network_spec: NetworkSpec,
    tunnels: Vec<String>,
    vpns: Vec<String>,
    wg: bool,
    mesh: bool,
    wg_connection_name: String,
    alma: Option<bool>,
    alma_hosts: Vec<(String, bool)>,
    vpn_catalog: BTreeMap<String, VpnProfileSpec>,
    peer_candidates: Vec<String>,
}

fn current_network_inputs() -> NetworkInputs {
    inputs_from_data(&deployed_context(&home_dir()).1)
}

fn inputs_from_data(d: &ChezmoiData) -> NetworkInputs {
    let target_name = d.active_target_name().to_string();
    let (tunnels, vpns, wg, mesh, alma) = d
        .active_target()
        .ok()
        .map(|m| {
            (
                d.network.tunnels_for(&m.name).to_vec(),
                d.vpns_for(&m.name),
                m.wg,
                m.mesh(),
                m.alma().then_some(m.alma_always_on),
            )
        })
        .unwrap_or_default();
    let peer_candidates = ordered_peer_candidates(d);
    let alma_hosts = ordered_alma_hosts(d);
    NetworkInputs {
        machine: target_name,
        network_spec: d.network.clone(),
        tunnels,
        vpns,
        wg,
        mesh,
        wg_connection_name: d.wireguard.connection_name.clone().unwrap_or_default(),
        alma,
        alma_hosts,
        vpn_catalog: d.vpns.clone(),
        peer_candidates,
    }
}

fn ordered_hosts(d: &ChezmoiData) -> Vec<crate::model::ResolvedTarget> {
    let mut hosts = d.resolved_hosts();
    hosts.sort_by_key(|m| d.network.order_index(&m.name));
    hosts
}

fn ordered_alma_hosts(d: &ChezmoiData) -> Vec<(String, bool)> {
    ordered_hosts(d)
        .into_iter()
        .filter(|m| m.alma())
        .map(|m| (m.name, m.alma_always_on))
        .collect()
}

fn ordered_peer_candidates(d: &ChezmoiData) -> Vec<String> {
    let active = d.active_target_name();
    ordered_hosts(d)
        .into_iter()
        .filter(|m| m.name != active)
        .map(|m| m.name)
        .collect()
}

pub fn format_rate(bps: f64) -> String {
    let v = bps.max(0.0);
    if v < 1024.0 {
        format!("{v:.0} B/s")
    } else if v < 1024.0 * 1024.0 {
        format!("{:.1} KB/s", v / 1024.0)
    } else if v < 1024.0 * 1024.0 * 1024.0 {
        format!("{:.2} MB/s", v / (1024.0 * 1024.0))
    } else {
        format!("{:.2} GB/s", v / (1024.0 * 1024.0 * 1024.0))
    }
}

pub fn format_bytes(bytes: u64) -> String {
    let v = bytes as f64;
    if bytes < 1024 {
        format!("{bytes} B")
    } else if bytes < 1024 * 1024 {
        format!("{:.1} KiB", v / 1024.0)
    } else if bytes < 1024 * 1024 * 1024 {
        format!("{:.1} MiB", v / (1024.0 * 1024.0))
    } else {
        format!("{:.2} GiB", v / (1024.0 * 1024.0 * 1024.0))
    }
}

pub fn format_ms(ms: f64) -> String {
    if ms < 10.0 {
        format!("{ms:.1}ms")
    } else {
        format!("{ms:.0}ms")
    }
}

impl NetworkReport {
    pub fn wg_name(&self) -> &str {
        self.wg_topology.as_ref().and_then(|t| t.connection_name.as_deref())
            .or_else(|| (!self.wg_connection_name.is_empty()).then_some(self.wg_connection_name.as_str()))
            .unwrap_or(wg::DEFAULT_CONNECTION_NAME)
    }
}

pub fn semantic_route_label(report: &NetworkReport, route: RouteClass) -> String {
    match route {
        RouteClass::Mesh => "mesh".into(),
        RouteClass::MeshDirect => "mesh p2p".into(),
        RouteClass::MeshRelay => "mesh relay".into(),
        RouteClass::Wg => report.wg_name().to_lowercase(),
        RouteClass::SshTunnel => "ssh tunnel".into(),
        RouteClass::CampusVpn => report.vpn.as_ref().and_then(|v| {
            v.entries.iter().find(|e| e.state == "on").or_else(|| v.entries.first())
        }).map(|e| {
            if e.id.is_empty() {
                "vpn".into()
            } else {
                format!("{} vpn", e.id.to_lowercase())
            }
        }).unwrap_or_else(|| "vpn".into()),
        RouteClass::CampusLan => "campus lan".into(),
        RouteClass::WanDirect => "direct".into(),
        RouteClass::Unrouted => String::new(),
    }
}


pub fn mask_sensitive_addr(raw: &str, mask: bool) -> String {
    if !mask || raw.is_empty() {
        return raw.into();
    }
    if let Some((scheme, rest)) = raw.split_once("://") {
        let host = rest.split(['/', '?', '#']).next().unwrap_or_default();
        let suffix = match &rest[host.len()..] {
            "" => "",
            "/" => "/",
            _ => "/*",
        };
        return format!("{scheme}://{}{suffix}", mask_sensitive_addr(host, true));
    }
    if raw.contains(char::is_whitespace) || raw.matches(':').count() > 1 {
        return "***".into();
    }
    if let Some((addr, prefix)) = raw.split_once('/')
        && prefix.parse::<u8>().is_ok()
    {
        return format!("{}/{prefix}", mask_sensitive_addr(addr, true));
    }
    if let Some((host, port)) = raw.rsplit_once(':')
        && port.parse::<u16>().is_ok()
    {
        return format!("{}:{port}", mask_sensitive_addr(host, true));
    }
    if let Ok(ip) = raw.parse::<Ipv4Addr>() {
        let [a, b, ..] = ip.octets();
        return format!("{a}.{b}.*.*");
    }
    match raw.rsplit_once('.') {
        Some((_, tld)) if tld.chars().all(|c| c.is_ascii_alphabetic()) => format!("***.{tld}"),
        _ => "***".into(),
    }
}

pub fn mask_client_device_name(name: &str, idx: usize, mask: bool) -> String {
    if !mask || name.is_empty() {
        return name.to_string();
    }
    let lower = name.trim().to_ascii_lowercase();
    if matches!(
        lower.as_str(),
        "iphone" | "ipad" | "ios" | "android" | "ios · alma" | "ios · standby"
    ) {
        return name.to_string();
    }
    let num = idx + 1;
    if lower.contains("iphone") {
        format!("iPhone #{num}")
    } else if lower.contains("ipad") {
        format!("iPad #{num}")
    } else if lower.contains("android") {
        format!("Android #{num}")
    } else {
        format!("iOS #{num}")
    }
}

fn tunnel_kind(name: &str) -> Option<&'static str> {
    if name.starts_with("vpn") || name.starts_with("tun") {
        Some("vpn")
    } else if name.starts_with("wg") {
        Some("wg")
    } else if name.starts_with("mesh") {
        Some("mesh")
    } else {
        None
    }
}

fn collect_underlay(vpn: Option<&VpnStatusReport>, include_mesh: bool) -> UnderlayStatus {
    underlay_with_addresses(
        vpn,
        include_mesh,
        &read_proc_net_dev(),
        &read_iface_ipv4_addrs(),
    )
}

fn collect_underlay_bootstrap(vpn: Option<&VpnStatusReport>, include_mesh: bool) -> UnderlayStatus {
    underlay_with_addresses(vpn, include_mesh, &read_proc_net_dev(), &BTreeMap::new())
}

fn underlay_with_addresses(
    vpn: Option<&VpnStatusReport>,
    include_mesh: bool,
    counters: &BTreeMap<String, NetDevBytes>,
    addrs: &BTreeMap<String, String>,
) -> UnderlayStatus {
    let default_iface = default_physical_iface();
    let mut chosen: Vec<(String, &'static str)> = Vec::new();
    if let Some(def) = &default_iface {
        chosen.push((def.clone(), "physical"));
    }
    for kind in ["vpn", "wg", "mesh"] {
        if kind == "mesh" && !include_mesh {
            continue;
        }
        for name in counters.keys() {
            if tunnel_kind(name) == Some(kind)
                && (kind == "mesh" || addrs.contains_key(name) || read_iface_up(name))
                && default_iface.as_ref() != Some(name)
            {
                chosen.push((name.clone(), kind));
            }
        }
    }

    let interfaces: Vec<InterfaceInfo> = chosen
        .into_iter()
        .map(|(name, kind)| {
            let bytes = counters.get(&name).copied().unwrap_or_default();
            InterfaceInfo {
                ipv4: addrs.get(&name).cloned(),
                mtu: read_iface_mtu(&name),
                up: read_iface_up(&name) || addrs.contains_key(&name),
                rx_bytes: bytes.rx_bytes,
                tx_bytes: bytes.tx_bytes,
                name,
                kind: kind.to_string(),
            }
        })
        .collect();

    let vpn_on = vpn.is_some_and(|v| v.entries.iter().any(|e| e.state == "on"));
    let vpn_standby = vpn.is_some_and(|v| v.entries.iter().any(|e| e.state == "standby"));
    let mode = if default_iface.is_none() && interfaces.is_empty() {
        "offline"
    } else if vpn_on {
        "vpn"
    } else if vpn_standby {
        "campus-lan"
    } else if vpn.is_some() {
        "off-campus"
    } else if default_iface.is_some() {
        "direct"
    } else {
        "unknown"
    }
    .to_string();

    UnderlayStatus {
        mode,
        default_iface,
        interfaces,
    }
}

pub fn resolve_control_path(alias: &str) -> Option<String> {
    resolve_ssh_config(alias)?.control_path
}

fn resolve_ssh_config(alias: &str) -> Option<SshHostConfig> {
    let cfg = crate::ssh_config::resolve(&home_dir(), alias)?;
    // An unconfigured alias returns `hostname == alias` with no ProxyJump.
    if cfg.hostname == alias && cfg.proxy_jump.is_none() {
        return None;
    }
    Some(cfg)
}

fn is_private_or_mesh_ipv4(ip: Ipv4Addr) -> bool {
    let o = ip.octets();
    o[0] == 10
        || (o[0] == 172 && (16..=31).contains(&o[1]))
        || (o[0] == 192 && o[1] == 168)
        || (o[0] == 100 && (64..=127).contains(&o[1]))
        || o[0] == 127
}

fn run_ssh_passive_with_timeout(
    args: &[&str],
    timeout: Duration,
) -> Option<(i32, String, String)> {
    crate::process::capture(
        Command::new("ssh").args(args).env("DOTFILES_PASSIVE_PROBE", "1").env("DOTFILES_VPN_AUTO", "0"),
        timeout,
    )
}

pub fn parse_mux_check_pid(stderr: &str) -> Option<u32> {
    let pos = stderr.find("pid=")?;
    let digits: String = stderr[pos + 4..]
        .chars()
        .take_while(|c| c.is_ascii_digit())
        .collect();
    digits.parse::<u32>().ok()
}

pub fn inspect_control_socket(alias: &str, control_path: &str) -> MuxState {
    if control_path.is_empty() || control_path == "none" {
        return MuxState::None;
    }
    let p = Path::new(control_path);
    let Ok(meta) = fs::symlink_metadata(p) else {
        return MuxState::None;
    };
    if !meta.file_type().is_socket() {
        return MuxState::None;
    }
    let cp_opt = format!("ControlPath={control_path}");
    match run_ssh_passive_with_timeout(
        &["-o", "BatchMode=yes", "-o", &cp_opt, "-O", "check", alias],
        MUX_CHECK_TIMEOUT,
    ) {
        Some((0, _, stderr)) => MuxState::Alive {
            pid: parse_mux_check_pid(&stderr),
        },
        _ => MuxState::Stale,
    }
}

pub fn clean_mux_socket(alias: &str, control_path: &str, force_alive: bool) -> MuxCleanResult {
    let state = inspect_control_socket(alias, control_path);
    match state {
        MuxState::None => MuxCleanResult::NotPresent,
        MuxState::Alive { .. } if !force_alive => MuxCleanResult::SkippedAlive,
        MuxState::Alive { .. } => {
            let cp_opt = format!("ControlPath={control_path}");
            let _ = run_ssh_passive_with_timeout(
                &["-o", "BatchMode=yes", "-o", &cp_opt, "-O", "exit", alias],
                MUX_EXIT_TIMEOUT,
            );
            let p = Path::new(control_path);
            if let Ok(meta) = fs::symlink_metadata(p)
                && meta.file_type().is_socket()
            {
                let _ = fs::remove_file(p);
            }
            MuxCleanResult::Closed
        }
        MuxState::Stale => {
            let p = Path::new(control_path);
            if let Ok(meta) = fs::symlink_metadata(p)
                && meta.file_type().is_socket()
            {
                if fs::remove_file(p).is_ok() {
                    MuxCleanResult::RemovedStale
                } else {
                    MuxCleanResult::Failed
                }
            } else {
                MuxCleanResult::NotPresent
            }
        }
    }
}

fn match_mosh_pids(peer: &PeerStatus, sessions: &[MoshSession]) -> Vec<u32> {
    matching_sessions(
        &peer.name,
        &peer.alias,
        &peer.hostname,
        peer.wg_address.as_deref(),
        peer.mesh_address.as_deref(),
        sessions,
    )
}

fn matching_sessions(
    name: &str,
    alias: &str,
    hostname: &str,
    wg_ip: Option<&str>,
    mesh_ip: Option<&str>,
    sessions: &[MoshSession],
) -> Vec<u32> {
    sessions
        .iter()
        .filter(|s| {
            let ip_match = s.target_ip.as_deref().is_some_and(|ip| {
                (!hostname.is_empty() && ip == hostname) || wg_ip == Some(ip) || mesh_ip == Some(ip)
            });
            let lbl_match = s.label.as_deref().is_some_and(|label| {
                let target = label.split_once(' ').map_or(label, |(host, _)| host);
                let host = target.rsplit_once('@').map_or(target, |(_, host)| host);
                [name, alias].iter().any(|&base| {
                    matches!(host.strip_prefix(base), Some("" | "-mesh" | "-campus"))
                })
            });
            ip_match || lbl_match
        })
        .map(|s| s.pid)
        .collect()
}

#[derive(Debug, Serialize)]
pub struct MuxReportEntry {
    pub peer: String,
    pub route: String,
    pub control_path: Option<String>,
    pub mux: MuxState,
    pub mosh_pids: Vec<u32>,
}

/// Resolve SSH aliases only; no route, service, VPN or mesh probes.
pub fn collect_mux() -> (String, Vec<MuxReportEntry>) {
    let (_, data) = deployed_context(&home_dir());
    let peers = ordered_peer_candidates(&data);
    let sessions = scan_mosh_clients();
    thread::scope(|scope| {
        let jobs: Vec<_> = peers.iter().map(|name| scope.spawn(|| {
            let cfg = resolve_ssh_config(name)?;
            let mux = cfg.control_path.as_deref().map(|cp| inspect_control_socket(name, cp))
                .unwrap_or(MuxState::None);
            let route = cfg.proxy_jump.map(|jump| format!("via {jump} (:{})", cfg.port))
                .unwrap_or_else(|| format!("SSH :{}", cfg.port));
            Some(MuxReportEntry {
                peer: name.clone(), route, control_path: cfg.control_path, mux,
                mosh_pids: matching_sessions(name, name, &cfg.hostname, None, None, &sessions),
            })
        })).collect();
        let entries = jobs.into_iter().filter_map(|job| job.join().ok().flatten()).collect();
        (data.active_target_name().to_string(), entries)
    })
}

pub fn parse_ping_rtt_ms(stdout: &str) -> Option<f64> {
    for line in stdout.lines() {
        if let Some(pos) = line.find("time=") {
            let rest = &line[pos + 5..];
            let token = rest.split_whitespace().next()?;
            if let Ok(ms) = token.parse::<f64>() {
                return Some(ms);
            }
        } else if line.contains("time<1") {
            return Some(0.5);
        }
    }
    None
}

fn find_ping_bin() -> Option<PathBuf> {
    if Path::new("/usr/bin/ping").is_file() {
        return Some(PathBuf::from("/usr/bin/ping"));
    }
    which("ping")
}

#[derive(Debug, Clone)]
pub struct ProbeTarget {
    pub key: String,
    pub ip: String,
    pub tcp_port: Option<u16>,
}

fn ping_once_timeout(ip: &str, wait_secs: &str) -> Option<f64> {
    let bin = find_ping_bin()?;
    let (rc, out, _) = run_probe(&bin.to_string_lossy(), &["-n", "-c", "1", "-W", wait_secs, ip]);
    if rc == 0 {
        parse_ping_rtt_ms(&out)
    } else {
        None
    }
}

pub fn tcp_probe_once(ip: &str, port: u16, timeout: Duration) -> Option<f64> {
    let addr = SocketAddr::new(ip.parse::<IpAddr>().ok()?, port);
    let start = Instant::now();
    TcpStream::connect_timeout(&addr, timeout)
        .ok()
        .map(|_| start.elapsed().as_secs_f64() * 1000.0)
}

fn is_icmp_blocked_cached(ip: &str) -> bool {
    ICMP_BLOCKED_IPS
        .get_or_init(|| Mutex::new(BTreeSet::new()))
        .lock()
        .map(|set| set.contains(ip))
        .unwrap_or(false)
}

fn mark_icmp_blocked(ip: &str) {
    if let Ok(mut set) = ICMP_BLOCKED_IPS
        .get_or_init(|| Mutex::new(BTreeSet::new()))
        .lock()
    {
        set.insert(ip.to_string());
    }
}

pub fn probe_one_target(target: &ProbeTarget) -> Option<f64> {
    probe_with(target, ping_once_timeout, tcp_probe_once)
}

fn probe_with(
    target: &ProbeTarget,
    ping: impl FnOnce(&str, &str) -> Option<f64>,
    tcp: impl FnOnce(&str, u16, Duration) -> Option<f64>,
) -> Option<f64> {
    let Some(port) = target.tcp_port else {
        return ping(&target.ip, "2");
    };
    if is_icmp_blocked_cached(&target.ip) {
        return tcp(&target.ip, port, TCP_FALLBACK_PROBE_TIMEOUT);
    }
    if let Some(ms) = ping(&target.ip, "1") {
        return Some(ms);
    }
    let ms = tcp(&target.ip, port, TCP_FALLBACK_PROBE_TIMEOUT)?;
    mark_icmp_blocked(&target.ip);
    Some(ms)
}

pub fn probe_targets_parallel(targets: &[ProbeTarget]) -> BTreeMap<String, Option<f64>> {
    if targets.is_empty() {
        return BTreeMap::new();
    }
    let mut results = BTreeMap::new();
    thread::scope(|scope| {
        let handles: Vec<_> = targets
            .iter()
            .map(|target| {
                let t = target.clone();
                scope.spawn(move || {
                    let ms = probe_one_target(&t);
                    (t.key, ms)
                })
            })
            .collect();
        for h in handles {
            if let Ok((k, v)) = h.join() {
                results.insert(k, v);
            }
        }
    });
    results
}

fn load_wg_topology_summary() -> Option<WgTopologySummary> {
    let path = home_dir().join(".config/dotfiles/wireguard/topology.toml");
    let text = fs::read_to_string(path).ok()?;
    let topo: WgTopology = wg::parse_topology_toml(&text).ok()?;
    let mut peers = BTreeMap::new();
    for (name, spec) in topo.peers {
        let ip = spec
            .address
            .split('/')
            .next()
            .unwrap_or(&spec.address)
            .to_string();
        peers.insert(
            name,
            WgPeerSummary {
                role: spec.role,
                ip,
            },
        );
    }
    Some(WgTopologySummary {
        hub: topo.hub,
        connection_name: topo.connection_name,
        listen_port: topo.listen_port,
        mtu: topo.mtu,
        peers,
    })
}

pub fn collect_tunnel(configured_tunnels: &[String]) -> Option<TunnelStatus> {
    let user_systemd = home_dir().join(".config/systemd/user");
    let template_present = user_systemd.join(TUNNEL_TEMPLATE_UNIT).is_file();
    let wants_dir = user_systemd.join("default.target.wants");

    let targets: BTreeSet<String> = configured_tunnels.iter().cloned().collect();
    if !template_present && targets.is_empty() {
        return None;
    }

    let entries = targets
        .into_iter()
        .map(|target| {
            let unit = tunnel_unit_name(&target);
            let enabled = fs::symlink_metadata(wants_dir.join(&unit)).is_ok();
            let (active, service_state) = unit_is_active(&unit, true);
            TunnelEntry {
                target,
                unit,
                active,
                service_state,
                enabled,
            }
        })
        .collect();

    Some(TunnelStatus {
        template_present,
        entries,
    })
}

impl PeerStatus {
    pub fn via_mesh(&self) -> bool {
        self.route_class.via_mesh()
    }

    pub fn campus_paused(&self, mode: &str) -> bool {
        mode == "off-campus" && matches!(self.route_class, RouteClass::CampusLan | RouteClass::CampusVpn | RouteClass::Wg)
    }

    pub fn unrouted(&self, net: &NetworkReport) -> bool {
        self.campus_paused(&net.underlay.mode)
            || (self.via_mesh() && !net.mesh.as_ref().is_some_and(MeshStatusReport::active))
            || (self.route_class == RouteClass::Wg && !net.wg.as_ref().is_some_and(|w| w.active))
            || (self.probe_ip.is_none() && self.route_class != RouteClass::SshTunnel)
    }

    pub fn invalidate_mesh_route(&mut self, report: &MeshStatusReport) {
        if let Some(address) = &self.mesh_address
            && (!report.active() || missing_anchor(report, address.parse().ok()))
        {
            self.refresh_mesh_route(report, None);
        }
    }

    pub fn refresh_mesh_route(&mut self, report: &MeshStatusReport, dev: Option<&str>) {
        if let Some(address) = &self.mesh_address {
            (self.route_class, self.route_detail, self.probe_ip, self.proxy_anchor) =
                mesh_route(address, Some(report), dev);
        }
    }

    fn probe_target(&self, mode: &str, mesh: Option<&MeshStatusReport>) -> Option<ProbeTarget> {
        if self.campus_paused(mode) {
            return None;
        }
        let ip = self.probe_ip.as_ref()?;
        // TCP to a mapped address can terminate on the anchor, even with incomplete RPC.
        let allow_tcp = if self.via_mesh() {
            let report = mesh.filter(|m| m.active())?;
            ip.parse().is_ok_and(|addr| {
                !mesh::is_mesh_proxy_ip(addr) && direct_mesh_peer(report, addr)
            })
        } else {
            true
        };
        Some(ProbeTarget {
            key: self.name.clone(),
            ip: ip.clone(),
            tcp_port: allow_tcp.then_some(self.port),
        })
    }
}

fn rpc_route(m: &MeshStatusReport, ip: Ipv4Addr) -> Option<&mesh::MeshPeerInfo> {
    m.peers
        .iter()
        .find(|p| p.ipv4 == ip)
        .or_else(|| m.proxy_anchor(ip))
}

fn direct_mesh_peer(report: &MeshStatusReport, ip: Ipv4Addr) -> bool {
    report.proxy_anchor(ip).is_none()
        && (report.peers.iter().any(|p| p.ipv4 == ip)
            || (report.rpc_partial && mesh::is_mesh_ip(ip)))
}

fn missing_anchor(report: &MeshStatusReport, ip: Option<Ipv4Addr>) -> bool {
    !report.rpc_partial && ip.is_some_and(|addr| rpc_route(report, addr).is_none())
}

fn mesh_route(
    address: &str,
    report: Option<&MeshStatusReport>,
    dev: Option<&str>,
) -> (RouteClass, String, Option<String>, Option<String>) {
    if report.is_some_and(|m| m.state == "checking") {
        return (RouteClass::Mesh, "mesh0 checking".into(), None, None);
    }
    let Some(report) = report.filter(|m| m.active()) else {
        return (RouteClass::Mesh, "mesh0 down".into(), None, None);
    };
    let ip = address.parse::<Ipv4Addr>().ok();
    if dev != Some("mesh0") || missing_anchor(report, ip) {
        return (RouteClass::Mesh, "mesh0 unrouted".into(), None, None);
    }
    let peer = ip.and_then(|ip| rpc_route(report, ip));
    let kind = peer.map_or(RouteClass::Mesh, RouteClass::from_mesh);
    let anchor = peer.filter(|p| Some(p.ipv4) != ip);
    let detail = if let Some(anchor) = anchor.filter(|p| !p.hostname.is_empty()) {
        format!("mesh0 via {}", anchor.hostname)
    } else if anchor.is_some() || ip.is_some_and(mesh::is_mesh_proxy_ip) {
        "mesh0 proxy".into()
    } else {
        match kind {
            RouteClass::MeshDirect => "mesh0 p2p",
            RouteClass::MeshRelay => "mesh0 relay",
            _ => "mesh0",
        }
        .into()
    };
    (kind, detail, Some(address.into()), anchor.map(|p| p.hostname.clone()).filter(|id| !id.is_empty()))
}

fn overlay_kind(
    ip: Ipv4Addr,
    dev: Option<&str>,
    report: Option<&MeshStatusReport>,
    wg_ip: Option<&str>,
    managed: bool,
) -> Option<RouteClass> {
    if managed || mesh::is_mesh_ip(ip) || dev == Some("mesh0")
        || report.is_some_and(|m| rpc_route(m, ip).is_some())
    {
        Some(RouteClass::Mesh)
    } else if matches!(ip.octets(), [100, 64, 0, _])
        || wg_ip.and_then(|addr| addr.parse().ok()) == Some(ip)
    {
        Some(RouteClass::Wg)
    } else {
        None
    }
}

struct PeerRoutes<'a> {
    spec: &'a NetworkSpec,
    mesh: Option<&'a MeshStatusReport>,
    device: fn(&str) -> Option<String>,
    aliases: BTreeMap<String, (Ipv4Addr, u16)>,
}

impl<'a> PeerRoutes<'a> {
    fn new(spec: &'a NetworkSpec, mesh: Option<&'a MeshStatusReport>, device: fn(&str) -> Option<String>) -> Self {
        Self {
            spec,
            mesh,
            device,
            aliases: BTreeMap::new(),
        }
    }
}

fn collect_peer_one(
    name: &str,
    wg_topo: Option<&WgTopologySummary>,
    routes: &PeerRoutes<'_>,
    wg_active: bool,
    ssh_cfg: Option<SshHostConfig>,
    vpn_on: bool,
    mosh_sessions: &[MoshSession],
) -> Option<PeerStatus> {
    let spec = routes.spec;
    let hub_name = wg_topo.map(|t| t.hub.as_str()).unwrap_or_default();
    let wg_ip = wg_topo
        .and_then(|t| t.peers.get(name))
        .map(|p| p.ip.clone());

    let Some(cfg) = ssh_cfg else {
        // In containers or hosts without SSH config, include WG peer only if topology is loaded.
        let ip = wg_ip?;
        let mut peer = PeerStatus {
            name: name.to_string(),
            alias: name.to_string(),
            hostname: ip.clone(),
            port: 22,
            proxy_jump: None,
            route_class: RouteClass::Wg,
            proxy_anchor: None,
            route_detail: if wg_active {
                format!("wg0 ({ip})")
            } else {
                "wg0 off".to_string()
            },
            fallback_alias: RouteClass::Wg.fallback_alias(name, spec, hub_name),
            wg_address: Some(ip.clone()),
            mesh_address: None,
            probe_ip: wg_active.then_some(ip),
            rtt_ms: None,
            control_path: None,
            mux_state: MuxState::None,
            mosh_pids: Vec::new(),
        };
        peer.mosh_pids = match_mosh_pids(&peer, mosh_sessions);
        return Some(peer);
    };

    let parsed_ip = cfg.hostname.parse::<Ipv4Addr>().ok();
    let mesh_report = routes.mesh;
    let mut mesh_address = None;
    let (route_class, route_detail, probe_ip, proxy_anchor) = if let Some(jump) = &cfg.proxy_jump {
        (
            RouteClass::SshTunnel,
            format!("via {jump} (:{})", cfg.port),
            None,
            None,
        )
    } else if let Some(ip) = parsed_ip {
        let dev = (routes.device)(&cfg.hostname);
        let managed = routes.aliases.get(&name.to_ascii_lowercase()) == Some(&(ip, cfg.port))
            || cfg.control_path.as_deref().is_some_and(|path| {
                Path::new(path).file_name().is_some_and(|s| s.as_encoded_bytes().starts_with(b"cm-mesh-"))
            });
        let overlay = overlay_kind(ip, dev.as_deref(), mesh_report, wg_ip.as_deref(), managed);
        if overlay == Some(RouteClass::Mesh) {
            mesh_address = Some(cfg.hostname.clone());
            mesh_route(&cfg.hostname, mesh_report, dev.as_deref())
        } else if overlay == Some(RouteClass::Wg) {
            let detail = if wg_active {
                if name == hub_name {
                    "wg0 hub".to_string()
                } else {
                    format!("wg0 via {hub_name}")
                }
            } else {
                "wg0 down".to_string()
            };
            (
                RouteClass::Wg,
                detail,
                wg_active.then(|| cfg.hostname.clone()),
                None,
            )
        } else {
            let campus = is_private_or_mesh_ipv4(ip);
            let (kind, detail) = match dev.as_deref() {
                Some(d) if d.starts_with("vpn") || d.starts_with("tun") => {
                    (RouteClass::CampusVpn, format!("{d} tunnel"))
                }
                Some(d) if d.starts_with("wg") => (RouteClass::Wg, format!("{d} mesh")),
                Some(d) if campus => (RouteClass::CampusLan, format!("campus LAN ({d})")),
                Some(d) => (RouteClass::WanDirect, format!("WAN ({d})")),
                None if campus && vpn_on => (RouteClass::CampusVpn, "vpn0".to_string()),
                None if campus => (RouteClass::CampusLan, "campus".to_string()),
                None => (RouteClass::WanDirect, "WAN".to_string()),
            };
            (kind, detail, Some(cfg.hostname.clone()), None)
        }
    } else {
        (RouteClass::Unrouted, cfg.hostname.clone(), None, None)
    };

    let fallback_alias = route_class.fallback_alias(name, spec, hub_name);

    let mux_state = cfg
        .control_path
        .as_deref()
        .map(|cp| inspect_control_socket(name, cp))
        .unwrap_or(MuxState::None);

    let mut peer = PeerStatus {
        name: name.to_string(),
        alias: name.to_string(),
        hostname: cfg.hostname,
        port: cfg.port,
        proxy_jump: cfg.proxy_jump,
        route_class,
        route_detail,
        fallback_alias,
        wg_address: wg_ip,
        mesh_address,
        probe_ip,
        proxy_anchor,
        rtt_ms: None,
        control_path: cfg.control_path,
        mux_state,
        mosh_pids: Vec::new(),
    };
    peer.mosh_pids = match_mosh_pids(&peer, mosh_sessions);
    Some(peer)
}

fn collect_peers(
    candidates: &[String],
    wg_topo: Option<&WgTopologySummary>,
    mut routes: PeerRoutes<'_>,
    wg_report: Option<&WgStatusReport>,
    vpn_report: Option<&VpnStatusReport>,
    mosh_sessions: &[MoshSession],
) -> Vec<PeerStatus> {
    routes.aliases = mesh::bootstrap_aliases(&home_dir());
    let routes = &routes;
    let wg_active = wg_report.is_some_and(|w| w.active);
    let vpn_on = vpn_report.is_some_and(|v| v.entries.iter().any(|e| e.state == "on"));

    thread::scope(|scope| {
        let handles: Vec<_> = candidates
            .iter()
            .map(|name| {
                scope.spawn(move || {
                    collect_peer_one(
                        name,
                        wg_topo,
                        routes,
                        wg_active,
                        resolve_ssh_config(name),
                        vpn_on,
                        mosh_sessions,
                    )
                })
            })
            .collect();
        handles
            .into_iter()
            .filter_map(|h| h.join().ok().flatten())
            .collect()
    })
}

fn probe_remote_alma_via_mux(peer: &PeerStatus, mux: &MuxState) -> Option<AlmaStatusReport> {
    if !matches!(mux, MuxState::Alive { .. }) {
        return None;
    }
    let cp = peer.control_path.as_deref()?;
    which("ssh")?;
    let cp_opt = format!("ControlPath={cp}");
    let (rc, out, _) = run_capture_timeout_env(
        "ssh",
        &[
            "-o",
            "BatchMode=yes",
            "-o",
            "ControlMaster=no",
            "-o",
            "ProxyCommand=false",
            "-o",
            &cp_opt,
            &peer.alias,
            "dotfiles",
            "network",
            "alma",
            "status",
            "--json",
        ],
        &[("DOTFILES_PASSIVE_PROBE", "1"), ("DOTFILES_VPN_AUTO", "0")],
        REMOTE_ALMA_PROBE_TIMEOUT,
    )?;
    if rc != 0 || out.trim().is_empty() {
        return None;
    }
    serde_json::from_str::<Option<AlmaStatusReport>>(&out)
        .ok()
        .flatten()
}

fn populate_alma_providers(
    alma: &mut AlmaStatusReport,
    alma_hosts: &[(String, bool)],
    local_machine: &str,
    peers: &[PeerStatus],
    mux_overrides: Option<&BTreeMap<String, MuxState>>,
    live_probe: bool,
) {
    let mut hosts: Vec<String> = alma_hosts.iter().map(|(name, _)| name.clone()).collect();
    if !local_machine.is_empty() && !hosts.iter().any(|h| h == local_machine) {
        hosts.push(local_machine.to_string());
    }
    let local_summary = alma::local_provider_summary(local_machine, alma);

    let mut remote_reports: BTreeMap<String, Option<AlmaStatusReport>> = if live_probe {
        thread::scope(|scope| {
            let handles: Vec<_> = hosts
                .iter()
                .filter(|h| h.as_str() != local_machine)
                .filter_map(|host| {
                    let peer = peers.iter().find(|p| p.name == *host)?;
                    let mux = mux_overrides
                        .and_then(|m| m.get(&peer.name))
                        .unwrap_or(&peer.mux_state);
                    let host_name = host.clone();
                    Some(scope.spawn(move || (host_name, probe_remote_alma_via_mux(peer, mux))))
                })
                .collect();
            handles
                .into_iter()
                .filter_map(|h| h.join().ok())
                .collect()
        })
    } else {
        BTreeMap::new()
    };

    let mut providers = Vec::with_capacity(hosts.len());
    for host in &hosts {
        if host == local_machine {
            providers.push(local_summary.clone());
            continue;
        }
        let mut summary = AlmaProviderSummary {
            machine: host.clone(),
            role: alma::role_name(alma_hosts.iter().any(|(name, always_on)| name == host && *always_on)).into(),
            is_local: false,
            state: "unknown".to_string(),
            active: false,
            herdr_socket_present: false,
            relay_url: None,
            clients: Vec::new(),
        };
        if let Some(Some(rem)) = remote_reports.remove(host) {
            let mut rem_clients = rem.clients;
            for c in &mut rem_clients {
                c.host = Some(host.clone());
                alma::merge_client(&mut alma.clients, c.clone());
            }
            summary.state = rem.state;
            summary.active = rem.active;
            summary.herdr_socket_present = rem.herdr_socket_present;
            summary.relay_url = rem.relay_url;
            summary.clients = rem_clients;
        }
        providers.push(summary);
    }
    alma.providers = providers;
}

pub fn current_report(live_probe: bool) -> NetworkReport {
    collect_report_with_inputs(&current_network_inputs(), live_probe)
}

fn collect_report_with_inputs(inputs: &NetworkInputs, live_probe: bool) -> NetworkReport {
    let machine = inputs.machine.as_str();
    let tunnels = inputs.tunnels.as_slice();
    let vpns = inputs.vpns.as_slice();
    let wg_enabled = inputs.wg;
    let alma_enabled = inputs.alma;
    let vpn_catalog = &inputs.vpn_catalog;
    let peer_candidates = inputs.peer_candidates.as_slice();
    let (tunnel, vpn, wg, mesh, wg_topology, mut alma, mosh_sessions) = thread::scope(|scope| {
        let h_tun = scope.spawn(|| collect_tunnel(tunnels));
        let h_vpn = scope.spawn(|| vpn::collect_vpn(vpns, vpn_catalog, live_probe));
        let h_wg = scope.spawn(|| {
            // Doctor still inspects residual WG files on deselected machines.
            if wg_enabled {
                wg::collect_wg(machine, true, vpns, live_probe)
            } else {
                None
            }
        });
        let h_mesh = scope.spawn(|| mesh::collect_mesh(inputs.mesh));
        let h_topo = scope.spawn(load_wg_topology_summary);
        let h_alma = scope.spawn(|| alma::collect_alma(machine, alma_enabled, live_probe));
        let h_mosh = scope.spawn(scan_mosh_clients);
        (
            h_tun.join().ok().flatten(),
            h_vpn.join().ok().flatten(),
            h_wg.join().ok().flatten(),
            h_mesh.join().ok().flatten(),
            h_topo.join().ok().flatten(),
            h_alma.join().ok().flatten(),
            h_mosh.join().unwrap_or_default(),
        )
    });
    let (underlay, mut peers) = thread::scope(|scope| {
        let vpn_ref = vpn.as_ref();
        let wg_ref = wg.as_ref();
        let mesh_ref = mesh.as_ref();
        let topo_ref = wg_topology.as_ref();
        let mosh_ref = &mosh_sessions;
        let h_underlay = scope.spawn(move || collect_underlay(vpn_ref, inputs.mesh));
        let h_peers = scope.spawn(move || {
            collect_peers(
                peer_candidates,
                topo_ref,
                PeerRoutes::new(&inputs.network_spec, mesh_ref, ip_route_dev),
                wg_ref,
                vpn_ref,
                mosh_ref,
            )
        });
        (
            h_underlay.join().unwrap_or_default(),
            h_peers.join().unwrap_or_default(),
        )
    });

    if let Some(a) = &mut alma {
        populate_alma_providers(a, &inputs.alma_hosts, machine, &peers, None, live_probe);
    }

    if live_probe {
        let targets: Vec<_> = peers
            .iter()
            .filter_map(|p| p.probe_target(&underlay.mode, mesh.as_ref()))
            .collect();
        let rtts = probe_targets_parallel(&targets);
        for p in &mut peers {
            if let Some(&rtt) = rtts.get(&p.name) {
                p.rtt_ms = rtt;
            }
        }
    }

    NetworkReport {
        machine: machine.to_string(),
        wg_connection_name: inputs.wg_connection_name.clone(),
        underlay,
        vpn,
        wg,
        mesh,
        wg_topology,
        tunnel,
        alma,
        peers,
        network_spec: inputs.network_spec.clone(),
        peer_candidates: inputs.peer_candidates.clone(),
    }
}


fn collect_tunnel_bootstrap(configured_tunnels: &[String]) -> Option<TunnelStatus> {
    let user_systemd = home_dir().join(".config/systemd/user");
    let template_present = user_systemd.join(TUNNEL_TEMPLATE_UNIT).is_file();
    let wants_dir = user_systemd.join("default.target.wants");
    let targets: BTreeSet<String> = configured_tunnels.iter().cloned().collect();
    if !template_present && targets.is_empty() {
        return None;
    }
    let entries = targets
        .into_iter()
        .map(|target| {
            let unit = tunnel_unit_name(&target);
            let enabled = fs::symlink_metadata(wants_dir.join(&unit)).is_ok();
            TunnelEntry {
                target,
                unit,
                active: false,
                service_state: "checking".to_string(),
                enabled,
            }
        })
        .collect();
    Some(TunnelStatus {
        template_present,
        entries,
    })
}

/// Zero-subprocess bootstrap network report for instant TUI first paint (<2 ms).
/// Uses only `/proc`, `/sys`, local unit/topology files, and runtime JSON state.
pub fn collect_bootstrap_report(data: Option<&ChezmoiData>) -> NetworkReport {
    let Some(d) = data else {
        return NetworkReport::default();
    };
    let inputs = inputs_from_data(d);
    let vpn = vpn::collect_vpn_bootstrap(&inputs.vpns, &inputs.vpn_catalog);
    let vpn_on = vpn
        .as_ref()
        .is_some_and(|v| v.entries.iter().any(|e| e.state == "on"));
    let wg = wg::collect_wg_bootstrap(&inputs.machine, inputs.wg, &inputs.vpns, vpn_on);
    let mesh = mesh::collect_mesh_bootstrap(inputs.mesh);
    let ssh_present = home_dir().join(".ssh/config").is_file();
    let aliases = mesh::bootstrap_aliases(&home_dir());
    let wg_topology = load_wg_topology_summary();
    let tunnel = collect_tunnel_bootstrap(&inputs.tunnels);
    let mut alma = alma::collect_alma_bootstrap(&inputs.machine, inputs.alma);
    let underlay = collect_underlay_bootstrap(vpn.as_ref(), inputs.mesh);
    let wg_active = wg.as_ref().is_some_and(|w| w.active);
    let hub_name = wg_topology
        .as_ref()
        .map(|t| t.hub.as_str())
        .unwrap_or_default();

    let mut peers = Vec::new();
    for name in &inputs.peer_candidates {
        let wg_ip = wg_topology
            .as_ref()
            .and_then(|t| t.peers.get(name))
            .map(|p| p.ip.clone());
        let alias = aliases.get(&name.to_ascii_lowercase());
        let mesh_address = alias.map(|(ip, _)| ip.to_string());
        if !ssh_present && wg_ip.is_none() {
            continue;
        }
        let (route_class, route_detail) = if let Some(address) = &mesh_address {
            let (kind, detail, _, _) = mesh_route(address, mesh.as_ref(), None);
            (kind, detail)
        } else if wg_ip.is_some() && name != hub_name {
            (
                RouteClass::Wg,
                if wg_active {
                    format!("wg0 via {hub_name}")
                } else {
                    "wg0 down".to_string()
                },
            )
        } else {
            (RouteClass::Unrouted, "checking".into())
        };
        peers.push(PeerStatus {
            name: name.clone(),
            alias: name.clone(),
            hostname: mesh_address
                .clone()
                .or_else(|| wg_ip.clone())
                .unwrap_or_default(),
            port: alias.map_or(22, |(_, port)| *port),
            proxy_jump: None,
            route_class,
            route_detail,
            fallback_alias: route_class.fallback_alias(name, &d.network, ""),
            wg_address: wg_ip,
            mesh_address,
            probe_ip: None,
            proxy_anchor: None,
            rtt_ms: None,
            control_path: None,
            mux_state: MuxState::None,
            mosh_pids: Vec::new(),
        });
    }

    if let Some(a) = &mut alma {
        populate_alma_providers(a, &inputs.alma_hosts, &inputs.machine, &peers, None, false);
    }

    NetworkReport {
        machine: inputs.machine,
        wg_connection_name: inputs.wg_connection_name.clone(),
        underlay,
        vpn,
        wg,
        mesh,
        wg_topology,
        tunnel,
        alma,
        peers,
        network_spec: inputs.network_spec,
        peer_candidates: inputs.peer_candidates,
    }
}

pub fn collect_report_from_data(data: Option<&ChezmoiData>, live_probe: bool) -> NetworkReport {
    match data {
        Some(d) => {
            let inputs = inputs_from_data(d);
            collect_report_with_inputs(&inputs, live_probe)
        }
        None => NetworkReport::default(),
    }
}

/// Run a non-blocking probe cycle for the TUI Network tab: parallel ICMP pings + VPN runtime state + SSH mux / Mosh scan.
pub fn run_probe_cycle(
    report: &NetworkReport,
    vpns: &[String],
    vpn_catalog: &BTreeMap<String, VpnProfileSpec>,
) -> ProbeUpdate {
    run_probe_cycle_with_mesh(
        report,
        vpns,
        vpn_catalog,
        mesh::collect_mesh(report.mesh.is_some()),
        ip_route_dev,
    )
}

// Only address ownership changes require re-resolving SSH candidates.
fn mesh_destinations(m: &MeshStatusReport) -> BTreeSet<(Ipv4Addr, Option<&str>)> {
    m.peers
        .iter()
        .flat_map(|peer| {
            std::iter::once((peer.ipv4, None)).chain(
                peer.proxy_cidrs
                    .iter()
                    .map(|cidr| (peer.ipv4, Some(cidr.as_str()))),
            )
        })
        .collect()
}

pub(crate) fn run_probe_cycle_with_mesh(
    report: &NetworkReport,
    vpns: &[String],
    vpn_catalog: &BTreeMap<String, VpnProfileSpec>,
    mesh: Option<MeshStatusReport>,
    device: fn(&str) -> Option<String>,
) -> ProbeUpdate {
    let skip_campus = report.underlay.mode == "off-campus";
    let wg_active = report.wg.as_ref().is_some_and(|w| w.active);
    let mosh_sessions = scan_mosh_clients();
    let refreshed = mesh.as_ref().map(|current| {
        let changed = report.mesh.as_ref().is_none_or(|old| {
            old.ssh != current.ssh
                || old.ssh_revision != current.ssh_revision
                || old.active() != current.active()
                || old.state == "checking"
                || old.rpc_partial != current.rpc_partial
                || mesh_destinations(old) != mesh_destinations(current)
        });
        if changed {
            let names = if report.peer_candidates.is_empty() {
                report.peers.iter().map(|p| p.name.clone()).collect()
            } else {
                report.peer_candidates.clone()
            };
            return collect_peers(
                &names,
                report.wg_topology.as_ref(),
                PeerRoutes::new(&report.network_spec, Some(current), device),
                report.wg.as_ref(),
                report.vpn.as_ref(),
                &mosh_sessions,
            );
        }
        let mut peers = report.peers.clone();
        for peer in &mut peers {
            if let Some(address) = &peer.mesh_address {
                let dev = current.active().then(|| device(address)).flatten();
                peer.refresh_mesh_route(current, dev.as_deref());
            }
        }
        peers
    });
    let peers = refreshed.as_deref().unwrap_or(&report.peers);
    let mut targets: Vec<_> = peers
        .iter()
        .filter_map(|p| p.probe_target(&report.underlay.mode, mesh.as_ref()))
        .collect();
    if wg_active
        && !skip_campus
        && let Some(topo) = &report.wg_topology
        && topo.hub != report.machine
        && let Some(hub_peer) = topo.peers.get(&topo.hub)
    {
        targets.push(ProbeTarget {
            key: "wg-hub".to_string(),
            ip: hub_peer.ip.clone(),
            tcp_port: None,
        });
    }

    let mut rtts = probe_targets_parallel(&targets);
    if let Some(m) = &mesh {
        rtts.insert(
            MESH_RELAY_KEY.into(),
            mesh_rtt_ms(m),
        );
    }
    let mut mux_states = BTreeMap::new();
    let mut mosh_by_peer = BTreeMap::new();
    for p in peers {
        let mux = p
            .control_path
            .as_deref()
            .map(|cp| inspect_control_socket(&p.alias, cp))
            .unwrap_or(MuxState::None);
        mux_states.insert(p.name.clone(), mux);
        mosh_by_peer.insert(p.name.clone(), match_mosh_pids(p, &mosh_sessions));
    }

    let (vpn_rtt_ms, vpn_state, vpn_transport, vpn_detail, vpn_service_state, vpn_address) =
        vpn::collect_vpn(vpns, vpn_catalog, false)
            .and_then(|v| v.entries.into_iter().next())
            .map(|e| {
                (
                    e.rtt_ms,
                    Some(e.state),
                    e.transport,
                    e.detail,
                    Some(e.service_state),
                    e.address,
                )
            })
            .unwrap_or((None, None, None, None, None, None));

    let wg_up = report.wg.as_ref().map(|w| {
        if w.backend == "nm-wireguard" {
            read_iface_up(wg::WG_IFACE)
        } else {
            w.active
        }
    });

    let alma = if let Some(prev_alma) = &report.alma {
        let role = Some(prev_alma.role == "always-on");
        if let Some(mut live_alma) = alma::collect_alma(&report.machine, role, true) {
            let alma_hosts: Vec<_> = if !prev_alma.providers.is_empty() {
                prev_alma
                    .providers
                    .iter()
                    .map(|p| (p.machine.clone(), p.role == "always-on"))
                    .collect()
            } else {
                ordered_alma_hosts(&deployed_context(&home_dir()).1)
            };
            populate_alma_providers(
                &mut live_alma,
                &alma_hosts,
                &report.machine,
                peers,
                Some(&mux_states),
                true,
            );
            if live_alma.active && live_alma.health_ok && live_alma.relay_url.is_some() {
                rtts.insert("alma-relay".to_string(), live_alma.rtt_ms);
            }
            Some(live_alma)
        } else {
            None
        }
    } else {
        None
    };

    ProbeUpdate {
        rtts,
        mux_states,
        mosh_by_peer,
        vpn_rtt_ms,
        vpn_state,
        vpn_transport,
        vpn_detail,
        vpn_service_state,
        vpn_address,
        wg_active: wg_up,
        mesh,
        peers: refreshed,
        alma,
    }
}

// --- Tunnel controls (moved from host.rs) -----------------------------------

pub fn resolve_tunnel_targets(explicit: Option<&str>) -> Vec<String> {
    if let Some(t) = explicit {
        return vec![t.to_string()];
    }
    let (_, data) = deployed_context(&home_dir());
    data.network.tunnels_for(&data.host).to_vec()
}

pub fn set_tunnel_targets(targets: &[String], enable: bool) -> Result<bool> {
    if which("systemctl").is_none() || targets.is_empty() {
        return Ok(false);
    }
    let verb = if enable { "start" } else { "stop" };
    let mut all_ok = true;
    for t in targets {
        let unit = tunnel_unit_name(t);
        let st = Command::new("systemctl")
            .args(["--user", verb, &unit])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()?;
        if !st.success() {
            all_ok = false;
        }
    }
    Ok(all_ok)
}

pub fn restart_tunnel_targets(targets: &[String]) -> Result<bool> {
    if which("systemctl").is_none() || targets.is_empty() {
        return Ok(false);
    }
    let mut all_ok = true;
    for t in targets {
        let unit = tunnel_unit_name(t);
        let st = Command::new("systemctl")
            .args(["--user", "restart", &unit])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()?;
        if !st.success() {
            all_ok = false;
        }
    }
    Ok(all_ok)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::net::UnixListener;

    #[test]
    fn mesh_and_wg_routes_coexist_off_campus() {
        let mut status = MeshStatusReport {
            state: "active".into(),
            interface: true,
            ssh: true,
            peers: vec![mesh::MeshPeerInfo {
                hostname: "anchor".into(),
                ipv4: "100.64.10.2".parse().unwrap(),
                route: "mesh-direct",
                rtt_ms: Some(8.0),
                proxy_cidrs: vec![
                    "100.64.11.1/32".into(),
                    "192.0.2.5/32".into(),
                    "0.0.0.0/0".into(),
                    "100.64.0.0/24".into(),
                ],
            }],
            ..Default::default()
        };
        let peer = |addr: &str, report: &MeshStatusReport| {
            let cfg = SshHostConfig {
                hostname: addr.into(),
                port: 22,
                ..Default::default()
            };
            let spec = NetworkSpec::default();
            let routes = PeerRoutes::new(&spec, Some(report), |ip| {
                (ip != "100.64.0.2").then(|| "mesh0".into())
            });
            collect_peer_one("remote", None, &routes, false, Some(cfg), false, &[]).unwrap()
        };
        let wg = peer("100.64.0.2", &status);
        assert_eq!(wg.route_class, RouteClass::Wg);
        assert_eq!(wg.route_detail, "wg0 down");
        assert!(wg.campus_paused("off-campus"));

        let direct = peer("100.64.10.2", &status);
        assert_eq!(direct.route_class, RouteClass::MeshDirect);
        assert_eq!(direct.route_detail, "mesh0 p2p");
        assert_eq!(direct.probe_target("off-campus", Some(&status)).unwrap().tcp_port, Some(22));
        let mut shared = peer("100.64.11.1", &status);
        assert!(!shared.campus_paused("off-campus"));
        assert_eq!(shared.route_class, RouteClass::MeshDirect);
        assert_eq!(shared.proxy_anchor.as_deref(), Some("anchor"));
        assert_eq!(shared.fallback_alias.as_deref(), Some("remote-campus"));
        assert_eq!(shared.route_detail, "mesh0 via anchor");
        let target = shared.probe_target("off-campus", Some(&status)).unwrap();
        assert_eq!(target.ip, "100.64.11.1");
        for ip in ["100.64.11.1", "192.0.2.5"] {
            let probe = peer(ip, &status).probe_target("off-campus", Some(&status)).unwrap();
            assert_eq!(probe.tcp_port, None);
            for result in [None, Some(7.0)] {
                assert_eq!(probe_with(&probe, |_, _| result, |_, _, _| panic!("TCP fallback")), result);
            }
            assert!(!is_icmp_blocked_cached(ip));
        }
        shared.hostname = "remote".into();
        let session = MoshSession {
            pid: 42,
            label: None,
            target_ip: Some(target.ip),
        };
        assert_eq!(match_mosh_pids(&shared, &[session]), [42]);

        status.peers[0].route = "mesh-relay";
        shared.refresh_mesh_route(&status, Some("mesh0"));
        assert_eq!(shared.route_class, RouteClass::MeshRelay);
        assert_eq!(shared.route_detail, "mesh0 via anchor");
        assert_eq!(peer("100.64.10.2", &status).route_detail, "mesh0 relay");
        let ip = "192.0.2.5".parse().unwrap();
        assert_eq!(overlay_kind(ip, None, Some(&status), None, false), Some(RouteClass::Mesh));
        assert_eq!(overlay_kind(ip, Some("mesh1"), None, None, false), None);
        assert_eq!(overlay_kind(ip, Some("mesh0"), None, None, false), Some(RouteClass::Mesh));
        let custom = "203.0.113.2";
        status.rpc_partial = true;
        let mut unknown = peer(custom, &status);
        assert_eq!(unknown.probe_ip.as_deref(), Some(custom));
        assert_eq!(unknown.probe_target("off-campus", Some(&status)).unwrap().tcp_port, None);
        status.rpc_partial = false;
        unknown.invalidate_mesh_route(&status);
        assert_eq!(unknown.route_detail, "mesh0 unrouted");
        assert!(unknown.probe_target("off-campus", Some(&status)).is_none());

        status.peers[0].ipv4 = custom.parse().unwrap();
        let direct = peer(custom, &status);
        assert_eq!(direct.probe_target("off-campus", Some(&status)).unwrap().tcp_port, Some(22));
        assert!(peer("100.64.10.2", &status).probe_ip.is_none());
        status.interface = false;
        for addr in ["100.64.10.2", "100.64.11.1"] {
            let down = peer(addr, &status);
            assert_eq!(down.route_detail, "mesh0 down");
            assert_eq!(down.route_class, RouteClass::Mesh);
            assert!(down.probe_target("off-campus", Some(&status)).is_none());
        }
    }

    #[test]
    fn mapped_address_in_default_peer_subnet_never_allows_tcp() {
        let address = "100.64.10.7";
        let mut report = MeshStatusReport {
            state: "active".into(),
            interface: true,
            peers: vec![mesh::MeshPeerInfo {
                hostname: "anchor".into(),
                ipv4: "192.0.2.2".parse().unwrap(),
                route: "mesh-direct",
                rtt_ms: None,
                proxy_cidrs: vec![format!("{address}/32")],
            }],
            ..Default::default()
        };
        let cfg = SshHostConfig { hostname: address.into(), port: 22, ..Default::default() };
        let spec = NetworkSpec::default();
        let routes = PeerRoutes::new(&spec, Some(&report), |_| Some("mesh0".into()));
        let mut peer = collect_peer_one("shared", None, &routes, false, Some(cfg), false, &[]).unwrap();
        assert_eq!(peer.proxy_anchor.as_deref(), Some("anchor"));
        for partial in [true, false] {
            report.rpc_partial = partial;
            assert_eq!(peer.probe_target("off-campus", Some(&report)).unwrap().tcp_port, None);
        }
        report.peers.clear();
        peer.invalidate_mesh_route(&report);
        assert_eq!(peer.route_detail, "mesh0 unrouted");
        assert!(peer.probe_ip.is_none());
    }

    #[test]
    fn mesh_candidates_require_a_route_and_respect_proxy_jump() {
        let mut m = MeshStatusReport {
            state: "active".into(),
            interface: true,
            ..Default::default()
        };
        let address = "100.64.11.7";
        let cfg = SshHostConfig {
            hostname: address.into(),
            port: 22,
            proxy_jump: Some("jump".into()),
            ..Default::default()
        };
        let jump = collect_peer_one(
            "remote",
            None,
            &PeerRoutes::new(&NetworkSpec::default(), Some(&m), |_| panic!("jump")),
            false,
            Some(cfg),
            false,
            &[],
        )
        .unwrap();
        assert_eq!(jump.route_class, RouteClass::SshTunnel);
        assert!(jump.mesh_address.is_none() && jump.probe_ip.is_none());
        assert!(jump.probe_target("campus-lan", Some(&m)).is_none());

        let mut peer = jump;
        peer.proxy_jump = None;
        peer.mesh_address = Some(address.into());
        peer.route_class = RouteClass::Mesh;
        for (state, dev, detail, probeable) in [
            ("checking", "mesh0", "mesh0 checking", false),
            ("inactive", "mesh0", "mesh0 down", false),
            ("active", "eth0", "mesh0 unrouted", false),
            ("active", "mesh2", "mesh0 unrouted", false),
            ("active", "mesh0", "mesh0 unrouted", false),
        ] {
            m.state = state.into();
            peer.refresh_mesh_route(&m, Some(dev));
            assert_eq!(peer.route_detail, detail);
            assert_eq!(
                peer.probe_target("off-campus", Some(&m)).is_some(),
                probeable
            );
            assert_eq!(serde_json::to_value(&peer).unwrap()["route_class"], "mesh");
            assert_eq!(
                semantic_route_label(&NetworkReport::default(), peer.route_class),
                "mesh"
            );
        }
        m.rpc_partial = true;
        peer.refresh_mesh_route(&m, Some("mesh0"));
        assert_eq!(peer.route_detail, "mesh0 proxy");
        assert_eq!(peer.probe_target("off-campus", Some(&m)).unwrap().tcp_port, None);
        m.rpc_partial = false;
        m.peers.push(mesh::MeshPeerInfo {
            hostname: "relay-anchor".into(),
            ipv4: "100.64.10.2".parse().unwrap(),
            route: "mesh",
            rtt_ms: None,
            proxy_cidrs: vec![format!("{address}/32")],
        });
        for (route, label) in [
            ("mesh", "mesh"),
            ("mesh-direct", "mesh p2p"),
            ("mesh-relay", "mesh relay"),
        ] {
            m.peers[0].route = route;
            for dev in [None, Some("lo"), Some("eth0"), Some("wg0"), Some("mesh2")] {
                peer.refresh_mesh_route(&m, dev);
                assert_eq!(peer.route_detail, "mesh0 unrouted");
                assert!(peer.probe_target("off-campus", Some(&m)).is_none());
            }
            peer.refresh_mesh_route(&m, Some("mesh0"));
            assert_eq!(peer.route_detail, "mesh0 via relay-anchor");
            assert_eq!(
                semantic_route_label(&NetworkReport::default(), peer.route_class),
                label
            );
            assert_eq!(serde_json::to_value(&peer).unwrap()["route_class"], route);
            assert_eq!(peer.probe_target("off-campus", Some(&m)).unwrap().tcp_port, None);
        }
    }

    #[test]
    fn deselected_mesh_aliases_never_fall_back_to_lan() {
        let spec = NetworkSpec::default();
        let routes = PeerRoutes::new(&spec, None, |_| Some("eth0".into()));
        for address in ["100.64.10.2", "100.64.11.1", "192.168.1.2"] {
            let cfg = SshHostConfig {
                hostname: address.into(),
                port: 22,
                control_path: address.starts_with("192.").then(|| "/dev/null/cm-mesh-test".into()),
                ..Default::default()
            };
            let peer = collect_peer_one("shared", None, &routes, false, Some(cfg), false, &[]).unwrap();
            assert!(peer.via_mesh() && peer.probe_ip.is_none());
            assert_eq!(peer.route_detail, "mesh0 down");
        }
    }

    #[test]
    fn rpc_proxy_cannot_probe_a_loopback_listener() {
        let socket = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
        socket.set_nonblocking(true).unwrap();
        let mut report = NetworkReport::default();
        let status = MeshStatusReport {
            state: "active".into(),
            interface: true,
            peers: vec![mesh::MeshPeerInfo {
                hostname: "anchor".into(),
                ipv4: "192.0.2.1".parse().unwrap(),
                route: "mesh-direct",
                rtt_ms: None,
                proxy_cidrs: vec!["127.0.0.1/32".into()],
            }],
            ..Default::default()
        };
        let cfg = SshHostConfig {
            hostname: "127.0.0.1".into(),
            port: socket.local_addr().unwrap().port(),
            ..Default::default()
        };
        let spec = NetworkSpec::default();
        let routes = PeerRoutes::new(&spec, Some(&status), |_| Some("lo".into()));
        let mut peer =
            collect_peer_one("shared", None, &routes, false, Some(cfg), false, &[]).unwrap();
        assert_eq!(peer.route_detail, "mesh0 unrouted");
        assert!(peer.probe_ip.is_none());
        peer.refresh_mesh_route(&status, Some("mesh0"));
        assert!(peer.probe_ip.is_some());
        report.mesh = Some(status.clone());
        report.peers.push(peer);
        let update =
            run_probe_cycle_with_mesh(&report, &[], &Default::default(), Some(status), |_| {
                Some("lo".into())
            });
        assert!(!update.rtts.contains_key("shared"));
        assert!(update.peers.unwrap()[0].probe_ip.is_none());
        assert_eq!(
            socket.accept().unwrap_err().kind(),
            std::io::ErrorKind::WouldBlock
        );
    }

    #[test]
    fn mesh_nics_are_not_claimed_by_public_profiles() {
        let mut data: ChezmoiData =
            basic_toml::from_str(include_str!("../../.chezmoidata/profiles.toml")).unwrap();
        data.hosts.insert(
            "anchor".into(),
            serde_json::from_value(serde_json::json!({
                "trust":"personal", "manageSystem":true, "bundles":["mesh"]
            }))
            .unwrap(),
        );
        assert!(data.resolve_host("anchor").unwrap().mesh());
        let counters = BTreeMap::from([("mesh9".into(), NetDevBytes::default())]);
        let addrs = BTreeMap::from([("mesh9".into(), "192.0.2.1/24".into())]);
        for profile in ["minimal", "server", "desktop", "container"] {
            data.profile = profile.into();
            let net =
                underlay_with_addresses(None, inputs_from_data(&data).mesh, &counters, &addrs);
            assert!(
                !net.interfaces
                    .iter()
                    .any(|i| i.kind == "mesh" || i.name == "mesh9")
            );
        }
    }

    #[test]
    fn mesh_interface_is_a_distinct_tunnel() {
        let counters = BTreeMap::from([("mesh0".into(), NetDevBytes::default())]);
        let addrs = BTreeMap::from([("mesh0".into(), "100.64.10.2/24".into())]);
        let underlay = underlay_with_addresses(None, true, &counters, &addrs);
        let iface = underlay
            .interfaces
            .iter()
            .find(|i| i.name == "mesh0")
            .unwrap();
        assert_eq!(iface.kind, "mesh");
        assert_ne!(underlay.default_iface.as_deref(), Some("mesh0"));
    }

    #[test]
    fn peer_and_provider_order_uses_machine_capabilities() {
        let data: ChezmoiData = serde_json::from_value(serde_json::json!({
            "host": "dev",
            "network": {"order": ["node", "box"]},
            "profiles": {
                "skip": {"bundles": ["core"]}
            },
            "hosts": {
                "dev": {"bundles": ["core", "alma"], "trust": "personal", "manageSystem": true},
                "box": {"bundles": ["core", "alma"], "trust": "personal", "manageSystem": true, "almaAlwaysOn": true},
                "node": {"bundles": ["core"]}
            }
        })).unwrap();
        let inputs = inputs_from_data(&data);
        assert_eq!(inputs.peer_candidates, ["node", "box"]);
        assert_eq!(inputs.alma, Some(false));
        assert_eq!(inputs.alma_hosts, [("box".into(), true), ("dev".into(), false)]);
    }

    #[test]
    fn parses_tunnel_instance_names() {
        assert_eq!(
            parse_tunnel_instance_name("ssh-tunnel@mesh-hub.service").as_deref(),
            Some("mesh-hub")
        );
        assert_eq!(parse_tunnel_instance_name("ssh-tunnel@.service"), None);
        assert_eq!(parse_tunnel_instance_name("refresh-rate-on-power.service"), None);
        assert_eq!(tunnel_unit_name("mesh-hub"), "ssh-tunnel@mesh-hub.service");
        assert_eq!(tunnel_state_label("active"), "on");
        assert_eq!(tunnel_state_label("activating"), "retrying");
        assert_eq!(tunnel_state_label("unknown"), "unknown");
        assert_eq!(tunnel_state_label("inactive"), "off");
        assert!(tunnel_is_running_or_retrying("active"));
        assert!(tunnel_is_running_or_retrying("activating"));
        assert!(!tunnel_is_running_or_retrying("inactive"));
        assert!(!tunnel_is_running_or_retrying("unknown"));
    }

    #[test]
    fn parses_proc_net_dev_and_computes_rates() {
        let sample = "\
Inter-|   Receive                                                |  Transmit
 face |bytes    packets errs drop fifo frame compressed multicast|bytes    packets errs drop fifo colls carrier compressed
    lo:  10000     100    0    0    0     0          0         0    10000     100    0    0    0     0       0          0
 wlan0: 204800     200    0    0    0     0          0         0    51200     150    0    0    0     0       0          0
   wg0:  40960      50    0    0    0     0          0         0    10240      40    0    0    0     0       0          0
";
        let map = parse_proc_net_dev(sample);
        assert!(!map.contains_key("lo"));
        assert_eq!(
            map.get("wlan0"),
            Some(&NetDevBytes {
                rx_bytes: 204800,
                tx_bytes: 51200
            })
        );
        assert_eq!(
            map.get("wg0"),
            Some(&NetDevBytes {
                rx_bytes: 40960,
                tx_bytes: 10240
            })
        );

        let t0 = Instant::now();
        let mut rate = InterfaceRateState::new(1000, 500, t0);
        rate.update(1000 + 20480, 500 + 4096, t0 + Duration::from_secs(2));
        assert!((rate.rx_bps - 10240.0).abs() < 1.0);
        assert!((rate.tx_bps - 2048.0).abs() < 1.0);
        assert_eq!(format_rate(rate.rx_bps), "10.0 KB/s");
        assert_eq!(format_bytes(1024 * 1024 * 2), "2.0 MiB");
    }

    #[test]
    fn parses_ping_rtt_and_computes_latency_series_stats() {
        let out = "64 bytes from 100.64.0.2: icmp_seq=1 ttl=64 time=66.3 ms\n";
        assert_eq!(parse_ping_rtt_ms(out), Some(66.3));
        assert_eq!(
            parse_ping_rtt_ms("64 bytes from 127.0.0.1: icmp_seq=1 ttl=64 time<1 ms"),
            Some(0.5)
        );
        assert_eq!(parse_ping_rtt_ms("100% packet loss"), None);

        let mut series = LatencySeries::default();
        series.push(Some(10.0));
        series.push(Some(20.0));
        series.push(None);
        series.push(Some(30.0));
        series.push(Some(34.0));
        let st = series.stats();
        assert_eq!(st.total, 5);
        assert_eq!(st.received, 4);
        assert_eq!(st.latest_ms, Some(34.0));
        assert_eq!(st.min_ms, Some(10.0));
        assert_eq!(st.max_ms, Some(34.0));
        assert!((st.avg_ms.unwrap() - 23.5).abs() < 0.01);
        // Consecutive valid diffs: |20-10|=10 and |34-30|=4 -> avg 7.0
        assert!((st.jitter_ms.unwrap() - 7.0).abs() < 0.01);
        assert!((st.loss_pct - 20.0).abs() < 0.01);

        let spark = series.sparkline(10, CAMPUS_WARN_RTT_MS);
        assert_eq!(spark.len(), 5);
        assert_eq!(spark[2], ('×', SparkSampleKind::Loss));

        // Trans-oceanic WAN peers (e.g. US server) treat 350ms as normal Ok and only warn >= 600ms.
        assert_eq!(warn_rtt_threshold_ms(RouteClass::CampusLan), CAMPUS_WARN_RTT_MS);
        assert_eq!(warn_rtt_threshold_ms(RouteClass::WanDirect), WAN_WARN_RTT_MS);
        let mut wan_series = LatencySeries::default();
        wan_series.push(Some(350.0));
        wan_series.push(Some(650.0));
        let wan_spark = wan_series.sparkline(10, warn_rtt_threshold_ms(RouteClass::WanDirect));
        assert_eq!(wan_spark[0].1, SparkSampleKind::Ok);
        assert_eq!(wan_spark[1].1, SparkSampleKind::Warn);

        // TCP fallback probe succeeds against a local TCP listener (mirrors ICMP-blocked server).
        let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        let tcp_ms = tcp_probe_once("127.0.0.1", port, Duration::from_secs(1));
        assert!(tcp_ms.is_some(), "expected local TCP probe RTT");
        drop(listener);
    }

    #[test]
    fn matching_sessions_recognizes_rescue_aliases_without_partial_matches() {
        let sessions: Vec<_> = [
            "peer", "peer-mesh", "peer-campus", "user@peer-campus", "user@alt-mesh zsh",
            "other-peer-campus", "peer-campus-extra", "peer-bulk", "other peer-mesh",
        ]
        .into_iter()
        .enumerate()
        .map(|(i, label)| MoshSession {
            pid: i as u32 + 1,
            label: Some(label.into()),
            target_ip: None,
        })
        .collect();
        assert_eq!(
            matching_sessions("peer", "alt", "", None, None, &sessions),
            [1, 2, 3, 4, 5]
        );
    }

    #[test]
    fn parses_mosh_cmdline_and_mux_pid() {
        let raw_mosh = b"/usr/bin/mosh-client\0-#\0host-a\0|\x00100.64.0.2\x0060001\0";
        let sess = parse_mosh_cmdline(4321, raw_mosh).expect("parsed mosh-client");
        assert_eq!(sess.pid, 4321);
        assert_eq!(sess.label.as_deref(), Some("host-a"));
        assert_eq!(sess.target_ip.as_deref(), Some("100.64.0.2"));
        assert!(parse_mosh_cmdline(4322, b"/usr/bin/ssh\0mesh-hub\0").is_none());
        assert_eq!(parse_mux_check_pid("Master running (pid=98765)\n"), Some(98765));
    }

    #[test]
    fn masks_sensitive_addresses_including_mesh_ids() {
        assert_eq!(mask_sensitive_addr("198.51.100.42", false), "198.51.100.42");
        assert_eq!(mask_sensitive_addr("198.51.100.42", true), "198.51.*.*");
        assert_eq!(mask_sensitive_addr("198.51.100.42/24", true), "198.51.*.*/24");
        assert_eq!(mask_sensitive_addr("198.51.100.42:2222", true), "198.51.*.*:2222");
        for ip in ["100.64.0.2", "100.64.10.2", "100.64.11.1"] {
            assert_eq!(mask_sensitive_addr(ip, true), "100.64.*.*");
            assert_eq!(mask_sensitive_addr(&format!("{ip}/32"), true), "100.64.*.*/32");
        }
        assert_eq!(mask_sensitive_addr("2001:db8::1", true), "***");
        assert_eq!(
            mask_sensitive_addr("https://sslvpn.example.edu", true),
            "https://***.edu"
        );
        assert_eq!(
            mask_sensitive_addr("https://relay.secret.example.com/", true),
            "https://***.com/"
        );
        assert_eq!(
            mask_sensitive_addr("https://relay.secret.example.com/private/token", true),
            "https://***.com/*"
        );
        assert_eq!(
            mask_sensitive_addr("https://relay.secret.example.com?token=abc", true),
            "https://***.com/*"
        );
        assert_eq!(mask_client_device_name("Demo's iPhone", 0, false), "Demo's iPhone");
        assert_eq!(mask_client_device_name("Demo's iPhone", 0, true), "iPhone #1");
        assert_eq!(mask_client_device_name("Lab iPad Pro", 1, true), "iPad #2");
        assert_eq!(mask_client_device_name("iPhone", 0, true), "iPhone");
    }

    #[test]
    fn detects_and_cleans_stale_mux_socket() {
        let dir = std::env::temp_dir().join(format!("dotfiles-mux-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let sock_path = dir.join("stale.sock");
        {
            let _listener = UnixListener::bind(&sock_path).unwrap();
        }
        // Listener dropped -> stale Unix socket remains on disk.
        let sock_str = sock_path.to_string_lossy().into_owned();
        assert_eq!(inspect_control_socket("demo", &sock_str), MuxState::Stale);
        assert_eq!(
            clean_mux_socket("demo", &sock_str, false),
            MuxCleanResult::RemovedStale
        );
        assert!(!sock_path.exists());
        assert_eq!(inspect_control_socket("demo", &sock_str), MuxState::None);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn mesh_latency_prefers_peers_then_the_fastest_relay() {
        let mut mesh = MeshStatusReport {
            state: "active".into(),
            interface: true,
            relays: [24., 7.].map(|ms| mesh::MeshRelayInfo { name: String::new(), rtt_ms: Some(ms) }).into(),
            ..Default::default()
        };
        assert_eq!(mesh_rtt_ms(&mesh), Some(7.));
        mesh.peers = [28., 11.].map(|ms| mesh::MeshPeerInfo {
            hostname: String::new(), ipv4: Ipv4Addr::LOCALHOST, route: "mesh-direct",
            rtt_ms: Some(ms), proxy_cidrs: vec![],
        }).into();
        assert_eq!(mesh_rtt_ms(&mesh), Some(11.));
        mesh.interface = false;
        assert_eq!(mesh_rtt_ms(&mesh), None);
    }

    #[test]
    fn fallback_follows_transport_and_declared_reverse_tunnel() {
        let spec = NetworkSpec {
            tunnels: BTreeMap::from([("box".into(), vec!["jump".into()])]),
            ..Default::default()
        };
        for class in [RouteClass::MeshDirect, RouteClass::MeshRelay, RouteClass::Mesh] {
            assert_eq!(class.fallback_alias("box", &spec, "hub").as_deref(), Some("box-campus"));
        }
        assert_eq!(RouteClass::Wg.fallback_alias("box", &spec, "hub").as_deref(), Some("box-jump"));
        assert!(RouteClass::SshTunnel.fallback_alias("box", &spec, "hub").is_none());
    }
}
