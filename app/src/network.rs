use crate::alma::{self, AlmaAction, AlmaProviderSummary, AlmaStatusReport};
use crate::doctor::{
    home_dir, load_chezmoi_data, run_capture, run_capture_timeout_env, which,
};
use crate::host::unit_is_active;
use crate::model::{ChezmoiData, VpnProfileSpec};
use crate::ui::Ui;
use crate::vpn::{self, VpnAction, VpnStatusReport};
use crate::wg::{self, WgAction, WgStatusReport, WgTopology};
use anyhow::Result;
use clap::Subcommand;
use serde::Serialize;
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::fs;
use std::net::{IpAddr, Ipv4Addr, SocketAddr, TcpStream};
use std::os::unix::fs::{FileTypeExt, MetadataExt};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Mutex, OnceLock};
use std::thread;
use std::time::{Duration, Instant};

pub const TUNNEL_TEMPLATE_UNIT: &str = "ssh-tunnel@.service";
pub const LATENCY_HISTORY_CAP: usize = 40;
pub const RATE_HISTORY_CAP: usize = 30;
pub const CAMPUS_WARN_RTT_MS: f64 = 180.0;
pub const WAN_WARN_RTT_MS: f64 = 600.0;
const MUX_CHECK_TIMEOUT: Duration = Duration::from_millis(300);
const MUX_EXIT_TIMEOUT: Duration = Duration::from_millis(500);
const REMOTE_ALMA_PROBE_TIMEOUT: Duration = Duration::from_millis(1500);
const TCP_FALLBACK_PROBE_TIMEOUT: Duration = Duration::from_millis(2000);
const SPARK_CHARS: [char; 8] = ['▁', '▂', '▃', '▄', '▅', '▆', '▇', '█'];

static ICMP_BLOCKED_IPS: OnceLock<Mutex<BTreeSet<String>>> = OnceLock::new();

pub fn warn_rtt_threshold_ms(is_campus: bool) -> f64 {
    if is_campus {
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

#[derive(Subcommand, Debug)]
pub enum NetworkAction {
    /// Show network topology, underlay interfaces, VPN, WireGuard, tunnels, and peers (default)
    Status {
        /// Emit machine-readable JSON
        #[arg(long)]
        json: bool,
    },
    /// Open the interactive TUI directly on the Network monitor tab
    Tui,
    /// Connect, supervise, or inspect campus SSL VPN profiles (vpn@<id>.service)
    Vpn {
        #[command(subcommand)]
        action: Option<VpnAction>,
    },
    /// Manage WireGuard L3 mesh (kernel wg0 via NetworkManager on peers; sing-box hub on imrl)
    Wg {
        #[command(subcommand)]
        action: Option<WgAction>,
    },
    /// Control reverse SSH tunnel user services (ssh-tunnel@<target>.service)
    Tunnel {
        #[command(subcommand)]
        action: Option<TunnelAction>,
    },
    /// Manage sandboxed Alma headless mobile relay server (alma-server.service)
    Alma {
        #[command(subcommand)]
        action: Option<AlmaAction>,
    },
    /// Manage Herdr SSH machine federation (status, sync, add, enable, disable, reconnect, remove)
    Herdr {
        #[command(subcommand)]
        action: Option<crate::herdr::HerdrAction>,
    },
    /// Inspect or clean SSH ControlMaster sockets and active Mosh sessions
    Mux {
        #[command(subcommand)]
        action: Option<MuxAction>,
    },
}

#[derive(Subcommand, Debug)]
pub enum TunnelAction {
    /// Show status of configured ssh-tunnel@<target>.service user units (default)
    Status,
    /// Start ssh-tunnel@<target>.service (all configured targets if omitted)
    On {
        /// Specific tunnel target name (e.g. `imrl`)
        target: Option<String>,
    },
    /// Stop ssh-tunnel@<target>.service (all configured targets if omitted)
    Off {
        /// Specific tunnel target name (e.g. `imrl`)
        target: Option<String>,
    },
    /// Restart ssh-tunnel@<target>.service (all configured targets if omitted)
    Restart {
        /// Specific tunnel target name (e.g. `imrl`)
        target: Option<String>,
    },
    /// Toggle ssh-tunnel@<target>.service on/off (all configured targets if omitted)
    Toggle {
        /// Specific tunnel target name (e.g. `imrl`)
        target: Option<String>,
    },
}

#[derive(Subcommand, Debug)]
pub enum MuxAction {
    /// List SSH ControlMaster socket state and active Mosh sessions across known peers (default)
    Status {
        /// Emit machine-readable JSON
        #[arg(long)]
        json: bool,
    },
    /// Clean stale SSH ControlMaster sockets, or close an explicit peer's mux socket (`--all` closes all)
    Clean {
        /// Specific peer alias to close/clean (e.g. `imrl`, `workstation`)
        target: Option<String>,
        /// Also close live SSH ControlMaster sessions, not just stale sockets
        #[arg(long)]
        all: bool,
    },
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

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize)]
pub struct NetDevBytes {
    pub rx_bytes: u64,
    pub tx_bytes: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct InterfaceInfo {
    pub name: String,
    /// `"physical"`, `"vpn"`, or `"wg"`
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

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct MoshSession {
    pub pid: u32,
    pub target_ip: Option<String>,
    pub label: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct PeerStatus {
    pub name: String,
    pub alias: String,
    pub hostname: String,
    pub port: u16,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub proxy_jump: Option<String>,
    /// `"wg0"`, `"ssh-tunnel"`, `"vpn0"`, `"campus-lan"`, `"wan"`, or `"unknown"`
    pub route_kind: String,
    pub route_detail: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fallback_alias: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub wg_address: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub probe_ip: Option<String>,
    pub is_campus: bool,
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
    pub underlay: UnderlayStatus,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub vpn: Option<VpnStatusReport>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub wg: Option<WgStatusReport>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub wg_topology: Option<WgTopologySummary>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tunnel: Option<TunnelStatus>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub alma: Option<AlmaStatusReport>,
    pub peers: Vec<PeerStatus>,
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

#[derive(Debug, Clone)]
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

#[derive(Debug, Clone, Default)]
struct SshHostConfig {
    hostname: String,
    port: u16,
    proxy_jump: Option<String>,
    control_path: Option<String>,
}

struct NetworkInputs {
    machine: String,
    tunnels: Vec<String>,
    vpns: Vec<String>,
    wg: bool,
    alma: bool,
    alma_hosts: Vec<String>,
    vpn_catalog: BTreeMap<String, VpnProfileSpec>,
    peer_candidates: Vec<String>,
}

fn current_network_inputs() -> NetworkInputs {
    load_chezmoi_data()
        .ok()
        .map(|d| inputs_from_data(&d))
        .unwrap_or(NetworkInputs {
            machine: String::new(),
            tunnels: Vec::new(),
            vpns: Vec::new(),
            wg: false,
            alma: false,
            alma_hosts: Vec::new(),
            vpn_catalog: BTreeMap::new(),
            peer_candidates: Vec::new(),
        })
}

fn inputs_from_data(d: &ChezmoiData) -> NetworkInputs {
    let (tunnels, vpns, wg, alma) = d
        .machines
        .get(&d.machine)
        .map(|m| (m.tunnels.clone(), m.vpns.clone(), m.wg, m.alma))
        .unwrap_or_default();
    let peer_candidates = ordered_peer_candidates(d);
    let alma_hosts = ordered_alma_hosts(d);
    NetworkInputs {
        machine: d.machine.clone(),
        tunnels,
        vpns,
        wg,
        alma,
        alma_hosts,
        vpn_catalog: d.vpns.clone(),
        peer_candidates,
    }
}

fn ordered_alma_hosts(d: &ChezmoiData) -> Vec<String> {
    let preferred = ["workstation", "laptop"];
    let mut out = Vec::new();
    for name in preferred {
        if d.machines
            .get(name)
            .is_some_and(|spec| !spec.is_virtual && spec.alma)
        {
            out.push(name.to_string());
        }
    }
    for (name, spec) in &d.machines {
        if !spec.is_virtual && spec.alma && !out.iter().any(|h| h == name) {
            out.push(name.clone());
        }
    }
    out
}

fn ordered_peer_candidates(d: &ChezmoiData) -> Vec<String> {
    let preferred = ["imrl", "workstation", "sicc", "laptop", "vps"];
    let mut out = Vec::new();
    for name in preferred {
        if name != d.machine
            && d.machines
                .get(name)
                .is_some_and(|spec| !spec.is_virtual)
        {
            out.push(name.to_string());
        }
    }
    for (name, spec) in &d.machines {
        if name != &d.machine && !spec.is_virtual && !out.iter().any(|p| p == name) {
            out.push(name.clone());
        }
    }
    out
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

pub fn semantic_route_label(route_kind: &str) -> &'static str {
    match route_kind {
        "wg0" => "imrl mesh",
        "ssh-tunnel" => "ssh tunnel",
        "vpn0" => "um vpn",
        "campus-lan" => "campus lan",
        "wan" => "direct",
        _ => "",
    }
}

/// Mask IPv4 addresses (`a.b.c.d` -> `a.b.*.*`) or domain hostnames when privacy mode is enabled.
pub fn mask_sensitive_addr(raw: &str, mask: bool) -> String {
    if !mask || raw.is_empty() {
        return raw.to_string();
    }
    // Preserve URL scheme if present (e.g. `https://sslvpn.um.edu.mo`), masking non-empty paths/queries.
    if let Some((scheme, rest)) = raw.split_once("://") {
        let (host, tail) = match rest.find(['/', '?', '#']) {
            Some(pos) => (&rest[..pos], &rest[pos..]),
            None => (rest, ""),
        };
        let masked_tail = match tail {
            "" => "",
            "/" => "/",
            _ => "/*",
        };
        return format!("{scheme}://{}{masked_tail}", mask_sensitive_addr(host, true));
    }
    // Preserve `/prefix` CIDR suffix.
    if let Some((addr, prefix)) = raw.split_once('/') {
        return format!("{}/{prefix}", mask_sensitive_addr(addr, true));
    }
    // Preserve `:port` suffix.
    if let Some((host, port)) = raw.rsplit_once(':')
        && port.chars().all(|c| c.is_ascii_digit())
    {
        return format!("{}:{port}", mask_sensitive_addr(host, true));
    }
    if let Ok(ip) = raw.parse::<Ipv4Addr>() {
        let o = ip.octets();
        // WireGuard RFC 6598 mesh overlay addresses (100.64.0.x) are non-routable local mesh IDs.
        if o[0] == 100 && o[1] == 64 {
            return raw.to_string();
        }
        return format!("{}.{}.*.*", o[0], o[1]);
    }
    if raw.contains('.') {
        let parts: Vec<&str> = raw.split('.').collect();
        if parts.len() >= 2 {
            let tail = parts[parts.len() - 1];
            return format!("***.{tail}");
        }
    }
    raw.to_string()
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

pub fn parse_proc_net_dev(content: &str) -> BTreeMap<String, NetDevBytes> {
    let mut map = BTreeMap::new();
    for line in content.lines().skip(2) {
        let Some((iface_raw, rest)) = line.split_once(':') else {
            continue;
        };
        let iface = iface_raw.trim();
        if iface.is_empty() || iface == "lo" {
            continue;
        }
        let cols: Vec<&str> = rest.split_whitespace().collect();
        if cols.len() < 9 {
            continue;
        }
        if let (Ok(rx_bytes), Ok(tx_bytes)) = (cols[0].parse::<u64>(), cols[8].parse::<u64>()) {
            map.insert(iface.to_string(), NetDevBytes { rx_bytes, tx_bytes });
        }
    }
    map
}

pub fn read_proc_net_dev() -> BTreeMap<String, NetDevBytes> {
    fs::read_to_string("/proc/net/dev")
        .map(|txt| parse_proc_net_dev(&txt))
        .unwrap_or_default()
}

fn parse_default_physical_iface(route_txt: &str) -> Option<String> {
    let mut fallback: Option<String> = None;
    for line in route_txt.lines().skip(1) {
        let cols: Vec<&str> = line.split_whitespace().collect();
        if cols.len() < 2 {
            continue;
        }
        let iface = cols[0];
        let dest = cols[1];
        if dest != "00000000" || iface == "lo" {
            continue;
        }
        if !is_tunnel_iface(iface) {
            return Some(iface.to_string());
        }
        if fallback.is_none() {
            fallback = Some(iface.to_string());
        }
    }
    fallback
}

fn is_tunnel_iface(name: &str) -> bool {
    name.starts_with("tun")
        || name.starts_with("vpn")
        || name.starts_with("wg")
        || name.starts_with("docker")
        || name.starts_with("br-")
        || name.starts_with("veth")
        || name.starts_with("virbr")
}

fn read_iface_ipv4_addrs() -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    let (rc, text, _) = run_capture("ip", &["-4", "-o", "addr", "show"]);
    if rc != 0 {
        return out;
    }
    for line in text.lines() {
        let cols: Vec<&str> = line.split_whitespace().collect();
        // Format: `2: wlp0s20f3    inet 192.168.1.5/24 brd ...`
        if cols.len() >= 4 && cols[2] == "inet" {
            out.entry(cols[1].to_string())
                .or_insert_with(|| cols[3].to_string());
        }
    }
    out
}

fn read_iface_mtu(name: &str) -> Option<u32> {
    fs::read_to_string(format!("/sys/class/net/{name}/mtu"))
        .ok()
        .and_then(|s| s.trim().parse::<u32>().ok())
}

fn read_iface_up(name: &str) -> bool {
    if let Ok(state) = fs::read_to_string(format!("/sys/class/net/{name}/operstate")) {
        let st = state.trim();
        if st == "up" {
            return true;
        }
        // TUN/WireGuard devices frequently report `unknown` when IFF_UP is set.
        if st == "unknown"
            && let Ok(flags) = fs::read_to_string(format!("/sys/class/net/{name}/flags"))
            && let Ok(val) = u32::from_str_radix(flags.trim().trim_start_matches("0x"), 16)
        {
            return (val & 0x1) != 0;
        }
    }
    false
}

fn collect_underlay(vpn: Option<&VpnStatusReport>) -> UnderlayStatus {
    let counters = read_proc_net_dev();
    let addrs = read_iface_ipv4_addrs();
    let default_iface = fs::read_to_string("/proc/net/route")
        .ok()
        .and_then(|txt| parse_default_physical_iface(&txt));

    let mut chosen: Vec<(String, &'static str)> = Vec::new();
    if let Some(def) = &default_iface {
        chosen.push((def.clone(), "physical"));
    }
    for name in counters.keys() {
        if (name.starts_with("vpn") || name.starts_with("tun"))
            && (addrs.contains_key(name) || read_iface_up(name))
            && !chosen.iter().any(|(n, _)| n == name)
        {
            chosen.push((name.clone(), "vpn"));
        }
    }
    for name in counters.keys() {
        if name.starts_with("wg")
            && (addrs.contains_key(name) || read_iface_up(name))
            && !chosen.iter().any(|(n, _)| n == name)
        {
            chosen.push((name.clone(), "wg"));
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

fn parse_ssh_g_output(output: &str) -> SshHostConfig {
    let mut cfg = SshHostConfig {
        port: 22,
        ..Default::default()
    };
    for line in output.lines() {
        let mut parts = line.splitn(2, ' ');
        let Some(key) = parts.next() else {
            continue;
        };
        let val = parts.next().unwrap_or("").trim();
        match key {
            "hostname" => cfg.hostname = val.to_string(),
            "port" => {
                if let Ok(p) = val.parse::<u16>() {
                    cfg.port = p;
                }
            }
            "proxyjump" if !val.is_empty() && val != "none" => {
                cfg.proxy_jump = Some(val.to_string());
            }
            "controlpath" if !val.is_empty() && val != "none" => {
                cfg.control_path = Some(expand_tilde(val));
            }
            _ => {}
        }
    }
    cfg
}

fn expand_tilde(path: &str) -> String {
    if let Some(rest) = path.strip_prefix("~/") {
        home_dir().join(rest).to_string_lossy().into_owned()
    } else {
        path.to_string()
    }
}

fn run_ssh_passive(args: &[&str]) -> (i32, String, String) {
    match Command::new("ssh")
        .args(args)
        .env("DOTFILES_VPN_AUTO", "0")
        .stdin(Stdio::null())
        .output()
    {
        Ok(out) => (
            out.status.code().unwrap_or(1),
            String::from_utf8_lossy(&out.stdout).trim().to_string(),
            String::from_utf8_lossy(&out.stderr).trim().to_string(),
        ),
        Err(err) => (127, String::new(), err.to_string()),
    }
}

fn resolve_ssh_config(alias: &str) -> Option<SshHostConfig> {
    which("ssh")?;
    let cfg_path = home_dir().join(".ssh/config");
    if !cfg_path.is_file() {
        return None;
    }
    let cfg_str = cfg_path.to_string_lossy().into_owned();
    let (rc, out, _) = run_ssh_passive(&["-F", &cfg_str, "-G", alias]);
    if rc != 0 || out.is_empty() {
        return None;
    }
    let cfg = parse_ssh_g_output(&out);
    // An unconfigured alias returns `hostname == alias` with no ProxyJump.
    if cfg.hostname.is_empty() || (cfg.hostname == alias && cfg.proxy_jump.is_none()) {
        return None;
    }
    Some(cfg)
}

fn ip_route_dev(ip: &str) -> Option<String> {
    which("ip")?;
    let (rc, out, _) = run_capture("ip", &["-4", "route", "get", ip]);
    if rc != 0 {
        return None;
    }
    let tokens: Vec<&str> = out.split_whitespace().collect();
    tokens
        .windows(2)
        .find(|w| w[0] == "dev")
        .map(|w| w[1].to_string())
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
    let mut child = Command::new("ssh")
        .args(args)
        .env("DOTFILES_VPN_AUTO", "0")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .ok()?;
    let deadline = Instant::now() + timeout;
    loop {
        match child.try_wait() {
            Ok(Some(_)) => {
                let out = child.wait_with_output().ok()?;
                return Some((
                    out.status.code().unwrap_or(1),
                    String::from_utf8_lossy(&out.stdout).trim().to_string(),
                    String::from_utf8_lossy(&out.stderr).trim().to_string(),
                ));
            }
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    return None;
                }
                thread::sleep(Duration::from_millis(15));
            }
            Err(_) => return None,
        }
    }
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

pub fn parse_mosh_cmdline(pid: u32, raw_cmdline: &[u8]) -> Option<MoshSession> {
    let args: Vec<String> = raw_cmdline
        .split(|&b| b == 0)
        .filter(|s| !s.is_empty())
        .map(|s| String::from_utf8_lossy(s).into_owned())
        .collect();
    let argv0 = args.first()?;
    let bin = Path::new(argv0)
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("");
    if bin != "mosh-client" {
        return None;
    }
    let mut target_ip = None;
    let mut label = None;
    let mut idx = 1;
    while idx < args.len() {
        let tok = &args[idx];
        if tok == "-#" && idx + 1 < args.len() {
            label = Some(args[idx + 1].clone());
            idx += 2;
            continue;
        }
        if target_ip.is_none() && tok.parse::<Ipv4Addr>().is_ok() {
            target_ip = Some(tok.clone());
        }
        idx += 1;
    }
    Some(MoshSession {
        pid,
        target_ip,
        label,
    })
}

pub fn scan_mosh_clients() -> Vec<MoshSession> {
    // SAFETY: `geteuid` is always safe and has no preconditions.
    let my_uid = unsafe { libc::geteuid() };
    let Ok(entries) = fs::read_dir("/proc") else {
        return Vec::new();
    };
    let mut found = Vec::new();
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(pid) = name.to_string_lossy().parse::<u32>().ok() else {
            continue;
        };
        let path = entry.path();
        if let Ok(meta) = fs::metadata(&path)
            && meta.uid() != my_uid
        {
            continue;
        }
        if let Ok(raw) = fs::read(path.join("cmdline"))
            && let Some(sess) = parse_mosh_cmdline(pid, &raw)
        {
            found.push(sess);
        }
    }
    found.sort_by_key(|s| s.pid);
    found
}

fn match_mosh_pids(peer: &PeerStatus, sessions: &[MoshSession]) -> Vec<u32> {
    sessions
        .iter()
        .filter(|s| {
            let ip_match = s.target_ip.as_deref().is_some_and(|ip| {
                (!peer.hostname.is_empty() && ip == peer.hostname)
                    || peer.wg_address.as_deref() == Some(ip)
            });
            let lbl_match = s.label.as_deref().is_some_and(|l| {
                l == peer.name
                    || l == peer.alias
                    || l.starts_with(&format!("{} ", peer.name))
                    || l.ends_with(&format!("@{}", peer.name))
            });
            ip_match || lbl_match
        })
        .map(|s| s.pid)
        .collect()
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
    let (rc, out, _) = run_capture(&bin.to_string_lossy(), &["-n", "-c", "1", "-W", wait_secs, ip]);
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
    if let Some(port) = target.tcp_port
        && is_icmp_blocked_cached(&target.ip)
    {
        return tcp_probe_once(&target.ip, port, TCP_FALLBACK_PROBE_TIMEOUT);
    }
    let wait_secs = if target.tcp_port.is_some() { "1" } else { "2" };
    if let Some(ms) = ping_once_timeout(&target.ip, wait_secs) {
        return Some(ms);
    }
    if let Some(port) = target.tcp_port
        && let Some(ms) = tcp_probe_once(&target.ip, port, TCP_FALLBACK_PROBE_TIMEOUT)
    {
        mark_icmp_blocked(&target.ip);
        return Some(ms);
    }
    None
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

fn collect_peer_one(
    name: &str,
    wg_topo: Option<&WgTopologySummary>,
    wg_active: bool,
    hub_name: &str,
    vpn_on: bool,
    mosh_sessions: &[MoshSession],
) -> Option<PeerStatus> {
    let ssh_cfg = resolve_ssh_config(name);
    let wg_ip = wg_topo.and_then(|t| t.peers.get(name)).map(|p| p.ip.clone());

    let Some(cfg) = ssh_cfg else {
        // In containers or hosts without SSH config, include WG peer only if topology is loaded.
        let ip = wg_ip?;
        let mut peer = PeerStatus {
            name: name.to_string(),
            alias: name.to_string(),
            hostname: ip.clone(),
            port: 22,
            proxy_jump: None,
            route_kind: if wg_active {
                "wg0".to_string()
            } else {
                "unknown".to_string()
            },
            route_detail: if wg_active {
                format!("wg0 ({ip})")
            } else {
                "wg0 off".to_string()
            },
            fallback_alias: None,
            wg_address: Some(ip.clone()),
            probe_ip: wg_active.then_some(ip),
            is_campus: true,
            rtt_ms: None,
            control_path: None,
            mux_state: MuxState::None,
            mosh_pids: Vec::new(),
        };
        peer.mosh_pids = match_mosh_pids(&peer, mosh_sessions);
        return Some(peer);
    };

    let parsed_ip = cfg.hostname.parse::<Ipv4Addr>().ok();
    let is_wg_target = wg_ip
        .as_deref()
        .is_some_and(|wip| wip == cfg.hostname)
        || parsed_ip.is_some_and(|ip| ip.octets()[0] == 100 && ip.octets()[1] == 64);

    let (route_kind, route_detail, probe_ip, is_campus) = if let Some(jump) = &cfg.proxy_jump {
        (
            "ssh-tunnel".to_string(),
            format!("via {jump} (:{})", cfg.port),
            None,
            true,
        )
    } else if is_wg_target {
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
            "wg0".to_string(),
            detail,
            wg_active.then(|| cfg.hostname.clone()),
            true,
        )
    } else if let Some(ip) = parsed_ip {
        let campus = is_private_or_mesh_ipv4(ip);
        let dev = ip_route_dev(&cfg.hostname);
        let (kind, detail) = match dev.as_deref() {
            Some(d) if d.starts_with("vpn") || d.starts_with("tun") => {
                ("vpn0".to_string(), format!("{d} tunnel"))
            }
            Some(d) if d.starts_with("wg") => ("wg0".to_string(), format!("{d} mesh")),
            Some(d) if campus => ("campus-lan".to_string(), format!("campus LAN ({d})")),
            Some(d) => ("wan".to_string(), format!("WAN ({d})")),
            None if campus && vpn_on => ("vpn0".to_string(), "vpn0".to_string()),
            None if campus => ("campus-lan".to_string(), "campus".to_string()),
            None => ("wan".to_string(), "WAN".to_string()),
        };
        (kind, detail, Some(cfg.hostname.clone()), campus)
    } else {
        ("unknown".to_string(), cfg.hostname.clone(), None, false)
    };

    let fallback_alias = if name != hub_name && is_campus {
        let fb = format!("{name}-{hub_name}");
        resolve_ssh_config(&fb).map(|_| fb)
    } else {
        None
    };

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
        route_kind,
        route_detail,
        fallback_alias,
        wg_address: wg_ip,
        probe_ip,
        is_campus,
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
    wg_report: Option<&WgStatusReport>,
    vpn_report: Option<&VpnStatusReport>,
    mosh_sessions: &[MoshSession],
) -> Vec<PeerStatus> {
    let wg_active = wg_report.is_some_and(|w| w.active);
    let hub_name = wg_topo.map(|t| t.hub.as_str()).unwrap_or(wg::DEFAULT_HUB);
    let vpn_on = vpn_report.is_some_and(|v| v.entries.iter().any(|e| e.state == "on"));

    thread::scope(|scope| {
        let handles: Vec<_> = candidates
            .iter()
            .map(|name| {
                scope.spawn(move || {
                    collect_peer_one(name, wg_topo, wg_active, hub_name, vpn_on, mosh_sessions)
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
        &[("DOTFILES_VPN_AUTO", "0")],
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
    alma_hosts: &[String],
    local_machine: &str,
    peers: &[PeerStatus],
    mux_overrides: Option<&BTreeMap<String, MuxState>>,
    live_probe: bool,
) {
    let mut hosts: Vec<String> = alma_hosts.to_vec();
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
            role: alma::role_for_machine(host).to_string(),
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

fn collect_report_with_inputs(inputs: &NetworkInputs, live_probe: bool) -> NetworkReport {
    let machine = inputs.machine.as_str();
    let tunnels = inputs.tunnels.as_slice();
    let vpns = inputs.vpns.as_slice();
    let wg_enabled = inputs.wg;
    let alma_enabled = inputs.alma;
    let vpn_catalog = &inputs.vpn_catalog;
    let peer_candidates = inputs.peer_candidates.as_slice();
    let (tunnel, vpn, wg, wg_topology, mut alma, mosh_sessions) = thread::scope(|scope| {
        let h_tun = scope.spawn(|| collect_tunnel(tunnels));
        let h_vpn = scope.spawn(|| vpn::collect_vpn(vpns, vpn_catalog, live_probe));
        let h_wg = scope.spawn(|| wg::collect_wg(machine, wg_enabled, vpns, live_probe));
        let h_topo = scope.spawn(load_wg_topology_summary);
        let h_alma = scope.spawn(|| alma::collect_alma(machine, alma_enabled, live_probe));
        let h_mosh = scope.spawn(scan_mosh_clients);
        (
            h_tun.join().ok().flatten(),
            h_vpn.join().ok().flatten(),
            h_wg.join().ok().flatten(),
            h_topo.join().ok().flatten(),
            h_alma.join().ok().flatten(),
            h_mosh.join().unwrap_or_default(),
        )
    });
    let (underlay, mut peers) = thread::scope(|scope| {
        let vpn_ref = vpn.as_ref();
        let wg_ref = wg.as_ref();
        let topo_ref = wg_topology.as_ref();
        let mosh_ref = &mosh_sessions;
        let h_underlay = scope.spawn(move || collect_underlay(vpn_ref));
        let h_peers = scope.spawn(move || {
            collect_peers(peer_candidates, topo_ref, wg_ref, vpn_ref, mosh_ref)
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
        let skip_campus = underlay.mode == "off-campus";
        let targets: Vec<ProbeTarget> = peers
            .iter()
            .filter_map(|p| {
                if skip_campus && p.is_campus {
                    return None;
                }
                p.probe_ip.as_ref().map(|ip| ProbeTarget {
                    key: p.name.clone(),
                    ip: ip.clone(),
                    tcp_port: Some(p.port),
                })
            })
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
        underlay,
        vpn,
        wg,
        wg_topology,
        tunnel,
        alma,
        peers,
    }
}

fn collect_underlay_bootstrap(vpn: Option<&VpnStatusReport>) -> UnderlayStatus {
    let counters = read_proc_net_dev();
    let default_iface = fs::read_to_string("/proc/net/route")
        .ok()
        .and_then(|txt| parse_default_physical_iface(&txt));

    let mut chosen: Vec<(String, &'static str)> = Vec::new();
    if let Some(def) = &default_iface {
        chosen.push((def.clone(), "physical"));
    }
    for name in counters.keys() {
        if (name.starts_with("vpn") || name.starts_with("tun"))
            && read_iface_up(name)
            && !chosen.iter().any(|(n, _)| n == name)
        {
            chosen.push((name.clone(), "vpn"));
        }
    }
    for name in counters.keys() {
        if name.starts_with("wg")
            && read_iface_up(name)
            && !chosen.iter().any(|(n, _)| n == name)
        {
            chosen.push((name.clone(), "wg"));
        }
    }

    let interfaces: Vec<InterfaceInfo> = chosen
        .into_iter()
        .map(|(name, kind)| {
            let bytes = counters.get(&name).copied().unwrap_or_default();
            InterfaceInfo {
                ipv4: None,
                mtu: read_iface_mtu(&name),
                up: read_iface_up(&name),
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
    let wg_topology = load_wg_topology_summary();
    let tunnel = collect_tunnel_bootstrap(&inputs.tunnels);
    let mut alma = alma::collect_alma_bootstrap(&inputs.machine, inputs.alma);
    let underlay = collect_underlay_bootstrap(vpn.as_ref());
    let wg_active = wg.as_ref().is_some_and(|w| w.active);
    let hub_name = wg_topology
        .as_ref()
        .map(|t| t.hub.as_str())
        .unwrap_or(wg::DEFAULT_HUB);
    let ssh_present = home_dir().join(".ssh/config").is_file();

    let mut peers = Vec::new();
    for name in &inputs.peer_candidates {
        let wg_ip = wg_topology
            .as_ref()
            .and_then(|t| t.peers.get(name))
            .map(|p| p.ip.clone());
        if !ssh_present && wg_ip.is_none() {
            continue;
        }
        let is_campus = name != "vps";
        let (route_kind, route_detail) = if wg_ip.is_some() && name != hub_name {
            (
                "wg0".to_string(),
                if wg_active {
                    format!("wg0 via {hub_name}")
                } else {
                    "wg0 down".to_string()
                },
            )
        } else if !is_campus {
            ("wan".to_string(), "WAN".to_string())
        } else if vpn_on {
            ("vpn0".to_string(), "vpn0".to_string())
        } else {
            ("campus-lan".to_string(), "campus".to_string())
        };
        peers.push(PeerStatus {
            name: name.clone(),
            alias: name.clone(),
            hostname: wg_ip.clone().unwrap_or_default(),
            port: 22,
            proxy_jump: None,
            route_kind,
            route_detail,
            fallback_alias: None,
            wg_address: wg_ip,
            probe_ip: None,
            is_campus,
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
        underlay,
        vpn,
        wg,
        wg_topology,
        tunnel,
        alma,
        peers,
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
pub fn run_tui_probe_cycle(
    report: &NetworkReport,
    vpns: &[String],
    vpn_catalog: &BTreeMap<String, VpnProfileSpec>,
) -> ProbeUpdate {
    let skip_campus = report.underlay.mode == "off-campus";
    let wg_active = report.wg.as_ref().is_some_and(|w| w.active);
    let mut targets: Vec<ProbeTarget> = Vec::new();
    for p in &report.peers {
        if skip_campus && p.is_campus {
            continue;
        }
        if let Some(ip) = &p.probe_ip {
            targets.push(ProbeTarget {
                key: p.name.clone(),
                ip: ip.clone(),
                tcp_port: Some(p.port),
            });
        }
    }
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
    let mosh_sessions = scan_mosh_clients();
    let mut mux_states = BTreeMap::new();
    let mut mosh_by_peer = BTreeMap::new();
    for p in &report.peers {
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
        if let Some(mut live_alma) = alma::collect_alma(&report.machine, true, true) {
            let alma_hosts: Vec<String> = if !prev_alma.providers.is_empty() {
                prev_alma
                    .providers
                    .iter()
                    .map(|p| p.machine.clone())
                    .collect()
            } else {
                load_chezmoi_data()
                    .ok()
                    .map(|d| ordered_alma_hosts(&d))
                    .unwrap_or_default()
            };
            populate_alma_providers(
                &mut live_alma,
                &alma_hosts,
                &report.machine,
                &report.peers,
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
        alma,
    }
}

// --- Tunnel controls (moved from host.rs) -----------------------------------

fn resolve_tunnel_targets(explicit: Option<&str>) -> Vec<String> {
    if let Some(t) = explicit {
        return vec![t.to_string()];
    }
    current_network_inputs().tunnels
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

fn cmd_tunnel(action: TunnelAction) -> Result<i32> {
    let u = Ui::stdout();
    let uerr = Ui::stderr();
    let sep = u.sep();
    match action {
        TunnelAction::Status => {
            let configured = current_network_inputs().tunnels;
            let Some(ts) = collect_tunnel(&configured) else {
                u.print_status_row("off", "tunnel", &u.dim("no reverse SSH tunnels configured"));
                return Ok(0);
            };
            if ts.entries.is_empty() {
                u.print_status_row(
                    "off",
                    "tunnel",
                    &u.dim(&format!(
                        "template {} · no active targets",
                        if ts.template_present { "present" } else { "missing" }
                    )),
                );
                return Ok(0);
            }
            for e in &ts.entries {
                let lbl = tunnel_state_label(&e.service_state);
                let st = match lbl {
                    "on" => "on",
                    "retrying" => "warn",
                    _ => "off",
                };
                let styled_lbl = match lbl {
                    "on" => u.green(lbl),
                    "retrying" => u.yellow(lbl),
                    _ => u.dim(lbl),
                };
                u.print_status_row(
                    st,
                    &e.target,
                    &format!(
                        "{styled_lbl} {}{sep}{}{sep}{} {}",
                        u.dim(&format!("({})", e.service_state)),
                        u.dim(&e.unit),
                        u.dim("boot"),
                        if e.enabled { "enabled" } else { "disabled" }
                    ),
                );
            }
            Ok(0)
        }
        TunnelAction::On { target } => {
            let targets = resolve_tunnel_targets(target.as_deref());
            if targets.is_empty() {
                uerr.print_err_stderr("no tunnel targets configured on this host", None);
                return Ok(1);
            }
            let joined = targets.join(", ");
            if set_tunnel_targets(&targets, true)? {
                u.print_ok("tunnel on", Some(&joined));
                Ok(0)
            } else {
                uerr.print_err_stderr("failed to start tunnel unit(s)", Some(&joined));
                Ok(1)
            }
        }
        TunnelAction::Off { target } => {
            let targets = resolve_tunnel_targets(target.as_deref());
            if targets.is_empty() {
                uerr.print_err_stderr("no tunnel targets configured on this host", None);
                return Ok(1);
            }
            let joined = targets.join(", ");
            if set_tunnel_targets(&targets, false)? {
                u.print_ok("tunnel off", Some(&joined));
                Ok(0)
            } else {
                uerr.print_err_stderr("failed to stop tunnel unit(s)", Some(&joined));
                Ok(1)
            }
        }
        TunnelAction::Restart { target } => {
            let targets = resolve_tunnel_targets(target.as_deref());
            if targets.is_empty() {
                uerr.print_err_stderr("no tunnel targets configured on this host", None);
                return Ok(1);
            }
            let joined = targets.join(", ");
            if restart_tunnel_targets(&targets)? {
                u.print_ok("tunnel restarted", Some(&joined));
                Ok(0)
            } else {
                uerr.print_err_stderr("failed to restart tunnel unit(s)", Some(&joined));
                Ok(1)
            }
        }
        TunnelAction::Toggle { target } => {
            let targets = resolve_tunnel_targets(target.as_deref());
            if targets.is_empty() {
                uerr.print_err_stderr("no tunnel targets configured on this host", None);
                return Ok(1);
            }
            let any_running = targets.iter().any(|t| {
                let (_, state) = unit_is_active(&tunnel_unit_name(t), true);
                tunnel_is_running_or_retrying(&state)
            });
            let enable = !any_running;
            let joined = targets.join(", ");
            if set_tunnel_targets(&targets, enable)? {
                u.print_ok(if enable { "tunnel on" } else { "tunnel off" }, Some(&joined));
                Ok(0)
            } else {
                uerr.print_err_stderr("failed to toggle tunnel unit(s)", Some(&joined));
                Ok(1)
            }
        }
    }
}

// --- Mux subcommand ---------------------------------------------------------

#[derive(Debug, Serialize)]
struct MuxReportEntry {
    peer: String,
    route: String,
    control_path: Option<String>,
    mux: MuxState,
    mosh_pids: Vec<u32>,
}

fn cmd_mux(action: MuxAction) -> Result<i32> {
    let inputs = current_network_inputs();
    let report = collect_report_with_inputs(&inputs, false);
    let u = Ui::stdout();
    let uerr = Ui::stderr();
    let sep = u.sep();

    match action {
        MuxAction::Status { json } => {
            let entries: Vec<MuxReportEntry> = report
                .peers
                .iter()
                .map(|p| MuxReportEntry {
                    peer: p.name.clone(),
                    route: p.route_detail.clone(),
                    control_path: p.control_path.clone(),
                    mux: p.mux_state.clone(),
                    mosh_pids: p.mosh_pids.clone(),
                })
                .collect();
            if json {
                println!("{}", serde_json::to_string_pretty(&entries)?);
                return Ok(0);
            }
            u.print_header("network mux", Some(&report.machine), None);
            println!();
            if entries.is_empty() {
                u.print_submeta("no configured SSH peers discovered");
                return Ok(0);
            }
            for e in &entries {
                let (st, mux_lbl) = match &e.mux {
                    MuxState::Alive { pid: Some(pid) } => ("on", u.green(&format!("mux pid {pid}"))),
                    MuxState::Alive { pid: None } => ("on", u.green("mux active")),
                    MuxState::Stale => ("warn", u.yellow("stale socket")),
                    MuxState::None => ("off", u.dim("no mux")),
                };
                let mut parts = vec![mux_lbl, u.dim(&e.route)];
                if !e.mosh_pids.is_empty() {
                    let pids = e
                        .mosh_pids
                        .iter()
                        .map(u32::to_string)
                        .collect::<Vec<_>>()
                        .join(",");
                    parts.push(u.cyan(&format!("mosh ({pids})")));
                }
                u.print_status_row(st, &e.peer, &parts.join(&sep));
            }
            Ok(0)
        }
        MuxAction::Clean { target, all } => {
            let selected: Vec<&PeerStatus> = if let Some(ref want) = target {
                report.peers.iter().filter(|p| p.name == *want || p.alias == *want).collect()
            } else {
                report.peers.iter().collect()
            };
            if let Some(ref want) = target
                && selected.is_empty()
            {
                // Allow cleaning an arbitrary alias resolved directly via `ssh -G`.
                if let Some(cfg) = resolve_ssh_config(want)
                    && let Some(cp) = &cfg.control_path
                {
                    let res = clean_mux_socket(want, cp, true);
                    match res {
                        MuxCleanResult::Closed => u.print_ok("mux closed", Some(want)),
                        MuxCleanResult::RemovedStale => u.print_ok("stale mux removed", Some(want)),
                        MuxCleanResult::NotPresent => u.print_ok("no mux socket", Some(want)),
                        MuxCleanResult::SkippedAlive => u.print_ok("mux active (kept)", Some(want)),
                        MuxCleanResult::Failed => {
                            uerr.print_err_stderr("failed to clean mux socket", Some(want));
                            return Ok(1);
                        }
                    }
                    return Ok(0);
                }
                uerr.print_err_stderr("unknown SSH peer target", Some(want));
                return Ok(1);
            }

            let force_alive = target.is_some() || all;
            let mut cleaned = Vec::new();
            let mut failed = Vec::new();
            for p in selected {
                let Some(cp) = &p.control_path else {
                    continue;
                };
                match clean_mux_socket(&p.alias, cp, force_alive) {
                    MuxCleanResult::Closed => cleaned.push(format!("{} (closed)", p.name)),
                    MuxCleanResult::RemovedStale => cleaned.push(format!("{} (stale)", p.name)),
                    MuxCleanResult::Failed => failed.push(p.name.clone()),
                    MuxCleanResult::NotPresent | MuxCleanResult::SkippedAlive => {}
                }
            }
            if !failed.is_empty() {
                uerr.print_err_stderr("failed to clean mux socket(s)", Some(&failed.join(", ")));
                return Ok(1);
            }
            if cleaned.is_empty() {
                u.print_ok("mux clean", Some("no stale SSH mux sockets found"));
            } else {
                u.print_ok("mux cleaned", Some(&cleaned.join(", ")));
            }
            Ok(0)
        }
    }
}

// --- Top-level CLI dispatch & `dotfiles network status` ---------------------

pub fn cmd_network(action: Option<NetworkAction>) -> Result<i32> {
    match action.unwrap_or(NetworkAction::Status { json: false }) {
        NetworkAction::Status { json } => cmd_status(json),
        NetworkAction::Tui => crate::tui::run_with_tab(crate::tui::app::Tab::Network),
        NetworkAction::Vpn { action } => vpn::cmd_vpn(action),
        NetworkAction::Wg { action } => wg::cmd_wg(action),
        NetworkAction::Tunnel { action } => cmd_tunnel(action.unwrap_or(TunnelAction::Status)),
        NetworkAction::Alma { action } => alma::cmd_alma(action),
        NetworkAction::Herdr { action } => crate::herdr::cmd_herdr(action),
        NetworkAction::Mux { action } => cmd_mux(action.unwrap_or(MuxAction::Status { json: false })),
    }
}

fn cmd_status(json_out: bool) -> Result<i32> {
    let inputs = current_network_inputs();
    let report = collect_report_with_inputs(&inputs, true);
    if json_out {
        println!("{}", serde_json::to_string_pretty(&report)?);
        return Ok(0);
    }

    let u = Ui::stdout();
    let sep = u.sep();
    let ctx = if report.machine.is_empty() {
        None
    } else {
        Some(report.machine.as_str())
    };
    u.print_header("network", ctx, Some(&report.underlay.mode));
    if !report.underlay.interfaces.is_empty() {
        let iface_meta: Vec<String> = report
            .underlay
            .interfaces
            .iter()
            .map(|i| match &i.ipv4 {
                Some(ip) => format!("{} {ip}", i.name),
                None => i.name.clone(),
            })
            .collect();
        u.print_submeta(&iface_meta.join(" · "));
    }
    println!();

    // Underlay
    let ul_st = if report.underlay.mode == "offline" {
        "warn"
    } else {
        "on"
    };
    let ul_summary = match &report.underlay.default_iface {
        Some(dev) => format!("{} {}{sep}{}", u.dim("default"), dev, report.underlay.mode),
        None => u.yellow("no default route"),
    };
    u.print_status_row(ul_st, "underlay", &ul_summary);

    // VPN
    if let Some(vs) = &report.vpn {
        if vs.entries.is_empty() {
            u.print_status_row("off", "vpn", &u.dim("no profiles configured"));
        } else {
            let all_on = vs
                .entries
                .iter()
                .all(|e| e.state == "on" || e.state == "standby");
            let any_warn = vs
                .entries
                .iter()
                .any(|e| matches!(e.state.as_str(), "connecting" | "needs-auth" | "stalled"));
            let st = if !vs.openconnect_plugin || any_warn {
                "warn"
            } else if all_on {
                "on"
            } else {
                "off"
            };
            let parts: Vec<String> = vs
                .entries
                .iter()
                .map(|e| {
                    let styled = match e.state.as_str() {
                        "on" => u.green("on"),
                        "standby" => u.cyan("standby"),
                        "connecting" | "needs-auth" | "stalled" => u.yellow(&e.state),
                        _ => u.dim("off"),
                    };
                    let mut seg = format!("{} {styled}", e.id);
                    if let Some(addr) = &e.address {
                        seg.push_str(&format!(" {}", u.dim(addr)));
                    }
                    if let Some(tr) = &e.transport {
                        if tr == "esp" {
                            seg.push_str(&format!(" {}", u.green("esp")));
                        } else {
                            seg.push_str(&format!(" {}", u.yellow(tr)));
                        }
                    }
                    if let Some(rtt) = e.rtt_ms {
                        seg.push_str(&format!(" {}", u.green(&format!("{rtt}ms"))));
                    }
                    seg
                })
                .collect();
            u.print_status_row(st, "vpn", &parts.join(&sep));
        }
    }

    // WireGuard
    if let Some(wg) = &report.wg {
        let (st, styled) = match wg.state.as_str() {
            "on" => ("on", u.green("on")),
            "standby" => ("ok", u.cyan("standby")),
            "uninitialized" => ("off", u.dim("uninitialized")),
            "warn" => ("warn", u.yellow("warn")),
            _ => ("off", u.dim("off")),
        };
        let mut parts = vec![styled];
        if let Some(role) = &wg.role {
            parts.push(u.dim(role));
        }
        parts.push(u.dim(&wg.backend));
        if let Some(route) = &wg.route {
            parts.push(u.dim(route));
        }
        if let Some(ms) = wg.rtt_ms {
            parts.push(u.green(&format!("{ms}ms")));
        }
        u.print_status_row(st, "wg", &parts.join(&sep));
    }

    // Reverse Tunnel
    if let Some(ts) = &report.tunnel {
        if ts.entries.is_empty() {
            u.print_status_row("off", "tunnel", &u.dim("no targets configured"));
        } else {
            let all_on = ts.entries.iter().all(|e| e.active);
            let any_run = ts
                .entries
                .iter()
                .any(|e| tunnel_is_running_or_retrying(&e.service_state));
            let st = if all_on {
                "on"
            } else if any_run {
                "warn"
            } else {
                "off"
            };
            let parts: Vec<String> = ts
                .entries
                .iter()
                .map(|e| {
                    let lbl = tunnel_state_label(&e.service_state);
                    let styled = match lbl {
                        "on" => u.green(lbl),
                        "retrying" => u.yellow(lbl),
                        _ => u.dim(lbl),
                    };
                    format!("{} {styled}", e.target)
                })
                .collect();
            u.print_status_row(st, "tunnel", &parts.join(&sep));
        }
    }

    // Alma Mobile Relay
    if let Some(a) = &report.alma {
        let (st, styled) = match a.state.as_str() {
            "on" => ("on", u.green("on")),
            "standby" => ("ok", u.cyan("standby")),
            "unpaired" => ("warn", u.yellow("unpaired")),
            "starting" => ("warn", u.yellow("starting")),
            "degraded" => ("warn", u.yellow("degraded")),
            "uninstalled" => ("off", u.dim("not synced")),
            _ => ("off", u.dim("off")),
        };
        let mut parts = vec![styled, u.dim(&a.role), u.dim(&format!("127.0.0.1:{}", a.port))];
        if a.herdr_socket_present {
            parts.push(u.dim("herdr.sock"));
        }
        let live_clients: Vec<&str> = a
            .clients
            .iter()
            .filter(|c| c.connected)
            .map(|c| c.name.as_str())
            .collect();
        if !live_clients.is_empty() {
            parts.push(u.green(&live_clients.join(", ")));
        }
        if let Some(ms) = a.rtt_ms {
            parts.push(u.green(&format_ms(ms)));
        }
        u.print_status_row(st, "alma", &parts.join(&sep));
    }

    // Peers
    if !report.peers.is_empty() {
        println!();
        for p in &report.peers {
            let route_lbl = semantic_route_label(&p.route_kind);
            let mut parts: Vec<String> = Vec::new();
            let st = match p.rtt_ms {
                Some(ms) if ms >= warn_rtt_threshold_ms(p.is_campus) => {
                    parts.push(u.yellow(&format_ms(ms)));
                    "ok"
                }
                Some(ms) => {
                    parts.push(u.green(&format_ms(ms)));
                    "on"
                }
                None if p.is_campus && report.underlay.mode == "off-campus" => "off",
                None if p.probe_ip.is_none() => "info",
                None => {
                    parts.push(u.yellow("unreachable"));
                    "warn"
                }
            };
            if !route_lbl.is_empty() {
                parts.push(u.dim(route_lbl));
            }
            match &p.mux_state {
                MuxState::Alive { .. } => parts.push(u.cyan("ssh mux")),
                MuxState::Stale => parts.push(u.yellow("ssh mux!")),
                MuxState::None => {}
            }
            if !p.mosh_pids.is_empty() {
                parts.push(u.cyan(&format!("mosh×{}", p.mosh_pids.len())));
            }
            u.print_status_row(st, &p.name, &parts.join(&sep));
        }
    }

    Ok(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::net::UnixListener;

    #[test]
    fn parses_tunnel_instance_names() {
        assert_eq!(
            parse_tunnel_instance_name("ssh-tunnel@imrl.service").as_deref(),
            Some("imrl")
        );
        assert_eq!(parse_tunnel_instance_name("ssh-tunnel@.service"), None);
        assert_eq!(parse_tunnel_instance_name("refresh-rate-on-power.service"), None);
        assert_eq!(tunnel_unit_name("imrl"), "ssh-tunnel@imrl.service");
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

        // Trans-oceanic WAN peers (e.g. US VPS) treat 350ms as normal Ok and only warn >= 600ms.
        assert_eq!(warn_rtt_threshold_ms(true), CAMPUS_WARN_RTT_MS);
        assert_eq!(warn_rtt_threshold_ms(false), WAN_WARN_RTT_MS);
        let mut wan_series = LatencySeries::default();
        wan_series.push(Some(350.0));
        wan_series.push(Some(650.0));
        let wan_spark = wan_series.sparkline(10, warn_rtt_threshold_ms(false));
        assert_eq!(wan_spark[0].1, SparkSampleKind::Ok);
        assert_eq!(wan_spark[1].1, SparkSampleKind::Warn);

        // TCP fallback probe succeeds against a local TCP listener (mirrors ICMP-blocked VPS).
        let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        let tcp_ms = tcp_probe_once("127.0.0.1", port, Duration::from_secs(1));
        assert!(tcp_ms.is_some(), "expected local TCP probe RTT");
        drop(listener);
    }

    #[test]
    fn parses_ssh_g_and_mosh_cmdline() {
        let ssh_out = "\
hostname 100.64.0.2
port 22
proxyjump none
controlmaster auto
controlpath /tmp/ssh-1000-deadbeef
";
        let cfg = parse_ssh_g_output(ssh_out);
        assert_eq!(cfg.hostname, "100.64.0.2");
        assert_eq!(cfg.port, 22);
        assert_eq!(cfg.proxy_jump, None);
        assert_eq!(cfg.control_path.as_deref(), Some("/tmp/ssh-1000-deadbeef"));

        let raw_mosh = b"/usr/bin/mosh-client\0-#\0workstation\0|\x00100.64.0.2\x0060001\0";
        let sess = parse_mosh_cmdline(4321, raw_mosh).expect("parsed mosh-client");
        assert_eq!(sess.pid, 4321);
        assert_eq!(sess.label.as_deref(), Some("workstation"));
        assert_eq!(sess.target_ip.as_deref(), Some("100.64.0.2"));
        assert!(parse_mosh_cmdline(4322, b"/usr/bin/ssh\0imrl\0").is_none());
        assert_eq!(parse_mux_check_pid("Master running (pid=98765)\n"), Some(98765));
    }

    #[test]
    fn masks_sensitive_addresses_while_preserving_wg_mesh_ids() {
        assert_eq!(mask_sensitive_addr("198.51.100.42", false), "198.51.100.42");
        assert_eq!(mask_sensitive_addr("198.51.100.42", true), "198.51.*.*");
        assert_eq!(mask_sensitive_addr("198.51.100.42/24", true), "198.51.*.*/24");
        assert_eq!(mask_sensitive_addr("198.51.100.42:2222", true), "198.51.*.*:2222");
        assert_eq!(mask_sensitive_addr("100.64.0.2", true), "100.64.0.2");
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
}
