use crate::doctor::{home_dir, load_chezmoi_data, run_capture, which, xdg_state_home};
use crate::host::unit_is_active;
use crate::ui::Ui;
use anyhow::{Context, Result, bail};
use clap::Subcommand;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::env;
use std::fs::{self, OpenOptions};
use std::io::{Read, Write};
use std::net::{IpAddr, Ipv4Addr, SocketAddr, TcpStream, ToSocketAddrs};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

pub const ALMA_UNIT: &str = "alma-server.service";
pub const ALMA_DISPLAY_NAME: &str = "Alma Relay";
pub const ALMA_DEFAULT_PORT: u16 = 23001;
pub const ALMA_DEFAULT_RELAY_URL: &str = "https://relay.alma.now";
pub const ALMA_PAYLOAD_BIN_REL: &str = ".local/opt/dotfiles/alma-server/current/bin/alma-server";

const LOCAL_PROBE_TIMEOUT: Duration = Duration::from_millis(120);
const RELAY_PROBE_TIMEOUT: Duration = Duration::from_millis(1200);
const MAX_CONFIG_SCAN_BYTES: u64 = 256 * 1024;
const MAX_HTTP_BODY_BYTES: usize = 256 * 1024;

#[derive(Subcommand, Debug)]
pub enum AlmaAction {
    /// Show Alma mobile relay service status, sandbox, Herdr socket, providers, clients, and RTT (default)
    Status {
        /// Emit machine-readable JSON
        #[arg(long)]
        json: bool,
    },
    /// Enable and start alma-server.service (persists state across reboots)
    On,
    /// Disable and stop alma-server.service (persists state across reboots)
    Off,
    /// Restart alma-server.service
    Restart,
    /// Toggle alma-server.service on or off
    Toggle,
    /// Print, set, or clear the custom Cloudflare alma-relay URL (~/.local/share/dotfiles/alma/relay.url)
    Relay {
        /// Custom relay URL (e.g. https://relay.example.com)
        url: Option<String>,
        /// Remove the stored relay.url override
        #[arg(long)]
        clear: bool,
    },
    /// Pair a mobile Alma app via sandboxed alma-server (prints QR code)
    Pair {
        /// Custom relay URL override (also persisted to relay.url)
        #[arg(long)]
        relay: Option<String>,
        /// Relay registration key (RELAY_REGISTRATION_KEY) or community relay token
        #[arg(long)]
        token: Option<String>,
        /// Rotate the pairing connect code and sign out previously paired phones
        #[arg(long)]
        new_code: bool,
        /// Extra raw arguments forwarded to `alma-server pair`
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        extra: Vec<String>,
    },
    /// Disable remote relay pairing via sandboxed alma-server
    Unpair,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AlmaClientDevice {
    pub name: String,
    /// `"ios"`, `"android"`, `"desktop"`, `"web"`, or `"unknown"`
    pub platform: String,
    pub connected: bool,
    /// `"relay"` or `"lan"` when known
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub transport: Option<String>,
    /// Host machine serving this pairing/connection (e.g. `"workstation"`, `"laptop"`)
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AlmaProviderSummary {
    pub machine: String,
    /// `"always-on"` for workstation, `"on-demand"` otherwise
    pub role: String,
    pub is_local: bool,
    /// `"on"`, `"standby"`, `"unpaired"`, `"starting"`, `"degraded"`, `"uninstalled"`, `"off"`, or `"unknown"`
    pub state: String,
    pub active: bool,
    pub herdr_socket_present: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub relay_url: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub clients: Vec<AlmaClientDevice>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AlmaStatusReport {
    pub configured: bool,
    #[serde(default)]
    pub role: String,
    /// `"on"`, `"standby"`, `"unpaired"`, `"starting"`, `"degraded"`, `"uninstalled"`, or `"off"`
    pub state: String,
    pub active: bool,
    pub enabled: bool,
    pub service_state: String,
    pub unit_present: bool,
    pub sandbox_present: bool,
    pub binary_present: bool,
    pub port: u16,
    pub local_listening: bool,
    #[serde(default)]
    pub health_ok: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub paired: Option<bool>,
    pub herdr_socket_present: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub linger: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub relay_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rtt_ms: Option<f64>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub clients: Vec<AlmaClientDevice>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub providers: Vec<AlmaProviderSummary>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

#[derive(Debug, Clone)]
pub struct AlmaPaths {
    pub data_dir: PathBuf,
    pub state_dir: PathBuf,
    pub enabled_file: PathBuf,
    pub relay_url_file: PathBuf,
    pub unit_file: PathBuf,
    pub wants_link: PathBuf,
    pub sandbox_bin: PathBuf,
    pub server_bin: PathBuf,
    pub herdr_socket: PathBuf,
}

impl AlmaPaths {
    pub fn from_home(home: &Path) -> Self {
        let use_xdg = home == home_dir();
        let state_root = if use_xdg {
            xdg_state_home(home)
        } else {
            home.join(".local/state")
        };
        let data_dir = home.join(".local/share/dotfiles/alma");
        let state_dir = state_root.join("dotfiles/alma");
        let user_systemd = home.join(".config/systemd/user");
        let herdr_socket = if use_xdg {
            env::var("HERDR_SOCKET_PATH")
                .or_else(|_| env::var("HERDR_SOCKET"))
                .ok()
                .filter(|v| !v.trim().is_empty())
                .map(PathBuf::from)
                .unwrap_or_else(|| home.join(".config/herdr/herdr.sock"))
        } else {
            home.join(".config/herdr/herdr.sock")
        };
        let server_bin = if use_xdg {
            env::var("ALMA_SERVER_BIN")
                .ok()
                .filter(|v| !v.trim().is_empty())
                .map(PathBuf::from)
                .unwrap_or_else(|| home.join(ALMA_PAYLOAD_BIN_REL))
        } else {
            home.join(ALMA_PAYLOAD_BIN_REL)
        };
        Self {
            enabled_file: state_dir.join("enabled"),
            relay_url_file: data_dir.join("relay.url"),
            unit_file: user_systemd.join(ALMA_UNIT),
            wants_link: user_systemd.join("default.target.wants").join(ALMA_UNIT),
            sandbox_bin: home.join(".local/libexec/dotfiles/alma-server-sandbox"),
            server_bin,
            herdr_socket,
            data_dir,
            state_dir,
        }
    }

    pub fn from_env() -> Self {
        Self::from_home(&home_dir())
    }
}

pub fn default_enabled_for_machine(machine: &str) -> bool {
    machine == "workstation"
}

pub fn role_for_machine(machine: &str) -> &'static str {
    if default_enabled_for_machine(machine) {
        "always-on"
    } else {
        "on-demand"
    }
}

pub fn current_machine_and_alma() -> (String, bool) {
    if let Ok(override_m) = env::var("DOTFILES_MACHINE") {
        let trimmed = override_m.trim().to_string();
        if !trimmed.is_empty() {
            let alma = load_chezmoi_data()
                .ok()
                .and_then(|d| d.machines.get(&trimmed).map(|m| m.alma))
                .unwrap_or(false);
            return (trimmed, alma);
        }
    }
    load_chezmoi_data()
        .ok()
        .map(|d| {
            let alma = d.machines.get(&d.machine).is_some_and(|m| m.alma);
            (d.machine, alma)
        })
        .unwrap_or_default()
}

fn check_linger() -> Option<String> {
    which("loginctl")?;
    let user = env::var("USER").ok().filter(|u| !u.is_empty())?;
    let (rc, out, _) = run_capture("loginctl", &["show-user", &user, "-p", "Linger"]);
    if rc != 0 {
        return None;
    }
    out.strip_prefix("Linger=").map(|v| v.trim().to_string())
}

fn ensure_private_dir(path: &Path) -> Result<()> {
    if let Ok(meta) = fs::symlink_metadata(path) {
        if meta.file_type().is_symlink() {
            bail!("refusing symlink at {}", path.display());
        }
        if !meta.is_dir() {
            bail!("refusing non-directory at {}", path.display());
        }
    } else {
        fs::create_dir_all(path).with_context(|| format!("create {}", path.display()))?;
    }
    fs::set_permissions(path, fs::Permissions::from_mode(0o700))
        .with_context(|| format!("chmod 0700 {}", path.display()))?;
    Ok(())
}

fn read_persisted_enabled(paths: &AlmaPaths, machine: &str) -> bool {
    match fs::read_to_string(&paths.enabled_file) {
        Ok(raw) => match raw.trim() {
            "1" | "true" | "on" => true,
            "0" | "false" | "off" => false,
            _ => default_enabled_for_machine(machine),
        },
        Err(_) => default_enabled_for_machine(machine),
    }
}

pub fn write_persisted_enabled(paths: &AlmaPaths, enable: bool) -> Result<()> {
    fs::create_dir_all(&paths.state_dir)
        .with_context(|| format!("create {}", paths.state_dir.display()))?;
    fs::write(&paths.enabled_file, if enable { "1\n" } else { "0\n" })
        .with_context(|| format!("write {}", paths.enabled_file.display()))?;
    Ok(())
}

fn sync_wants_symlink(paths: &AlmaPaths, enable: bool) -> Result<()> {
    if enable {
        if let Some(parent) = paths.wants_link.parent() {
            fs::create_dir_all(parent)
                .with_context(|| format!("create {}", parent.display()))?;
        }
        if let Ok(meta) = fs::symlink_metadata(&paths.wants_link) {
            if meta.is_dir() && !meta.file_type().is_symlink() {
                bail!(
                    "refusing to overwrite directory {}",
                    paths.wants_link.display()
                );
            }
            fs::remove_file(&paths.wants_link)
                .with_context(|| format!("replace {}", paths.wants_link.display()))?;
        }
        symlink(format!("../{ALMA_UNIT}"), &paths.wants_link)
            .with_context(|| format!("symlink {}", paths.wants_link.display()))?;
    } else if let Ok(meta) = fs::symlink_metadata(&paths.wants_link) {
        if meta.is_dir() && !meta.file_type().is_symlink() {
            bail!(
                "refusing to remove directory {}",
                paths.wants_link.display()
            );
        }
        fs::remove_file(&paths.wants_link)
            .with_context(|| format!("remove {}", paths.wants_link.display()))?;
    }
    Ok(())
}

pub fn validate_relay_url(raw: &str) -> Result<String> {
    let trimmed = raw.trim().trim_end_matches('/');
    let (scheme, rest) = trimmed
        .split_once("://")
        .ok_or_else(|| anyhow::anyhow!("relay URL must start with https:// or http://"))?;
    if scheme != "https" && scheme != "http" {
        bail!("unsupported relay URL scheme {scheme:?} (expected https or http)");
    }
    if rest.is_empty() || rest.chars().any(char::is_whitespace) {
        bail!("relay URL must contain a non-empty host with no whitespace");
    }
    let authority = rest.split('/').next().unwrap_or("");
    if authority.contains('@') || trimmed.contains('?') || trimmed.contains('#') {
        bail!("relay URL must not embed credentials, query parameters, or fragments");
    }
    let (host, port_opt) = split_host_port(authority)
        .ok_or_else(|| anyhow::anyhow!("invalid relay URL authority {authority:?}"))?;
    if host.is_empty() || !host.contains('.') && host != "localhost" {
        bail!("invalid relay host {host:?}");
    }
    if let Some(port) = port_opt
        && port == 0
    {
        bail!("relay URL port must be non-zero");
    }
    Ok(trimmed.to_string())
}

fn split_host_port(authority: &str) -> Option<(&str, Option<u16>)> {
    if authority.is_empty() {
        return None;
    }
    if let Some(rest) = authority.strip_prefix('[') {
        let (host, after) = rest.split_once(']')?;
        if after.is_empty() {
            return Some((host, None));
        }
        let port = after.strip_prefix(':')?.parse::<u16>().ok()?;
        return Some((host, Some(port)));
    }
    if let Some((host, port_s)) = authority.rsplit_once(':') {
        let port = port_s.parse::<u16>().ok()?;
        return Some((host, Some(port)));
    }
    Some((authority, None))
}

pub fn parse_relay_url_file(text: &str) -> Option<String> {
    for raw in text.lines() {
        let line = raw.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let clean = line.split('#').next().unwrap_or("").trim();
        if let Ok(valid) = validate_relay_url(clean) {
            return Some(valid);
        }
    }
    None
}

#[derive(Debug, Default, Clone)]
pub struct AlmaDiscoveredMeta {
    pub paired: Option<bool>,
    pub relay_url: Option<String>,
    pub clients: Vec<AlmaClientDevice>,
    pub any_client_connected: bool,
}

impl AlmaDiscoveredMeta {
    fn merge(&mut self, other: Self) {
        if other.paired.is_some() && (self.paired.is_none() || other.paired == Some(true)) {
            self.paired = other.paired;
        }
        if self.relay_url.is_none() && other.relay_url.is_some() {
            self.relay_url = other.relay_url;
        }
        self.any_client_connected |= other.any_client_connected;
        for dev in other.clients {
            merge_client(&mut self.clients, dev);
        }
    }
}

pub fn merge_client(target: &mut Vec<AlmaClientDevice>, incoming: AlmaClientDevice) {
    if let Some(existing) = target
        .iter_mut()
        .find(|c| c.host == incoming.host && c.name.eq_ignore_ascii_case(&incoming.name))
    {
        existing.connected |= incoming.connected;
        if existing.platform == "unknown" && incoming.platform != "unknown" {
            existing.platform = incoming.platform;
        }
        if existing.transport.is_none() && incoming.transport.is_some() {
            existing.transport = incoming.transport;
        }
    } else {
        target.push(incoming);
    }
}

fn normalize_platform(raw: Option<&str>, name_hint: &str) -> String {
    let lower = raw.unwrap_or("").to_ascii_lowercase();
    let name_l = name_hint.to_ascii_lowercase();
    if lower.contains("ios") || lower.contains("iphone") || lower.contains("ipad")
        || name_l.contains("iphone") || name_l.contains("ipad")
    {
        "ios".to_string()
    } else if lower.contains("android") || name_l.contains("android") {
        "android".to_string()
    } else if lower.contains("mac") || lower.contains("linux") || lower.contains("win") || lower.contains("desktop") {
        "desktop".to_string()
    } else if lower.contains("web") || lower.contains("browser") {
        "web".to_string()
    } else {
        "unknown".to_string()
    }
}

fn parse_device_object(obj: &serde_json::Map<String, Value>, default_host: &str) -> Option<AlmaClientDevice> {
    let name = ["name", "deviceName", "device_name", "label", "model"]
        .iter()
        .find_map(|k| obj.get(*k).and_then(Value::as_str))
        .map(str::trim)
        .filter(|s| !s.is_empty())?
        .to_string();
    let plat_raw = ["platform", "os", "deviceType", "device_type", "type"]
        .iter()
        .find_map(|k| obj.get(*k).and_then(Value::as_str));
    let connected = ["connected", "online", "active", "isConnected", "is_connected"]
        .iter()
        .find_map(|k| obj.get(*k).and_then(Value::as_bool))
        .or_else(|| {
            obj.get("status")
                .and_then(Value::as_str)
                .map(|s| matches!(s.to_ascii_lowercase().as_str(), "connected" | "online" | "active"))
        })
        .unwrap_or(false);
    let transport = ["transport", "via", "connectionType", "connection_type"]
        .iter()
        .find_map(|k| obj.get(*k).and_then(Value::as_str))
        .map(|s| {
            let l = s.to_ascii_lowercase();
            if l.contains("lan") || l.contains("direct") || l.contains("local") {
                "lan".to_string()
            } else if l.contains("relay") || l.contains("wss") {
                "relay".to_string()
            } else {
                l
            }
        });
    Some(AlmaClientDevice {
        platform: normalize_platform(plat_raw, &name),
        name,
        connected,
        transport,
        host: Some(default_host.to_string()),
    })
}

pub fn extract_alma_metadata_from_json(val: &Value, default_host: &str) -> AlmaDiscoveredMeta {
    let mut out = AlmaDiscoveredMeta::default();
    walk_alma_json(val, default_host, &mut out);
    if !out.clients.is_empty() {
        out.paired = Some(true);
        if out.clients.iter().any(|c| c.connected) {
            out.any_client_connected = true;
        }
    }
    out
}

fn walk_alma_json(val: &Value, default_host: &str, out: &mut AlmaDiscoveredMeta) {
    match val {
        Value::Object(map) => {
            if out.relay_url.is_none() {
                for key in ["relayUrl", "relay_url", "selfHostedRelayUrl", "customRelayUrl"] {
                    if let Some(Value::String(s)) = map.get(key)
                        && let Ok(valid) = validate_relay_url(s)
                    {
                        out.relay_url = Some(valid);
                        break;
                    }
                }
            }
            for key in ["paired", "relayConnected", "relay_connected", "remoteAccessEnabled"] {
                if let Some(Value::Bool(b)) = map.get(key) {
                    if *b {
                        out.paired = Some(true);
                    } else if out.paired.is_none() {
                        out.paired = Some(false);
                    }
                }
            }
            for key in ["connectCode", "connect_code", "tokenHash", "token_hash", "routingToken"] {
                if let Some(Value::String(s)) = map.get(key)
                    && !s.trim().is_empty()
                {
                    out.paired = Some(true);
                }
            }
            for key in ["clientConnected", "client_connected", "phoneConnected", "phone_connected"] {
                if let Some(Value::Bool(true)) = map.get(key) {
                    out.any_client_connected = true;
                    out.paired = Some(true);
                }
            }
            for key in ["devices", "pairedDevices", "paired_devices", "clients", "phones", "connectedClients"] {
                if let Some(Value::Array(arr)) = map.get(key) {
                    for item in arr {
                        if let Some(obj) = item.as_object()
                            && let Some(dev) = parse_device_object(obj, default_host)
                        {
                            merge_client(&mut out.clients, dev);
                        }
                    }
                }
            }
            for child in map.values() {
                walk_alma_json(child, default_host, out);
            }
        }
        Value::Array(arr) => {
            for child in arr {
                walk_alma_json(child, default_host, out);
            }
        }
        _ => {}
    }
}

pub fn parse_alma_status_output(text: &str, default_host: &str) -> AlmaDiscoveredMeta {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return AlmaDiscoveredMeta::default();
    }
    if let Ok(json) = serde_json::from_str::<Value>(trimmed) {
        return extract_alma_metadata_from_json(&json, default_host);
    }

    let mut out = AlmaDiscoveredMeta::default();
    for raw in trimmed.lines() {
        let line = raw.trim();
        if line.is_empty() {
            continue;
        }
        let lower = line.to_ascii_lowercase();
        if out.relay_url.is_none()
            && let Some(idx) = line.find("https://").or_else(|| line.find("http://"))
        {
            let token = line[idx..]
                .split(|c: char| c.is_whitespace() || matches!(c, ')' | ',' | ';' | '"' | '\''))
                .next()
                .unwrap_or("");
            if !token.contains("127.0.0.1")
                && !token.contains("localhost")
                && let Ok(valid) = validate_relay_url(token)
            {
                out.relay_url = Some(valid);
            }
        }
        if lower.contains("not paired") || lower.contains("unpaired") || lower.contains("relay: off") {
            if out.paired.is_none() {
                out.paired = Some(false);
            }
        } else if lower.contains("relay: connected")
            || lower.contains("relay connected")
            || lower.contains("paired")
        {
            out.paired = Some(true);
        }
        if lower.contains("iphone") || lower.contains("ipad") || lower.contains("android") {
            let clean = line
                .trim_start_matches(['-', '*', '•', '●', '○', ' '])
                .trim();
            let dev_name = clean
                .split(['(', '[', '—', '·', ','])
                .next()
                .unwrap_or(clean)
                .trim();
            if !dev_name.is_empty() {
                let connected = (lower.contains("connected") || lower.contains("online") || lower.contains("active"))
                    && !lower.contains("disconnected")
                    && !lower.contains("offline");
                let transport = if lower.contains("lan") || lower.contains("direct") {
                    Some("lan".to_string())
                } else if lower.contains("relay") {
                    Some("relay".to_string())
                } else {
                    None
                };
                merge_client(
                    &mut out.clients,
                    AlmaClientDevice {
                        platform: normalize_platform(None, dev_name),
                        name: dev_name.to_string(),
                        connected,
                        transport,
                        host: Some(default_host.to_string()),
                    },
                );
                out.paired = Some(true);
                if connected {
                    out.any_client_connected = true;
                }
            }
        }
    }
    out
}

fn decode_http_chunked(raw: &str) -> String {
    let mut out = String::new();
    let mut rest = raw;
    while let Some((len_line, after_len)) = rest.split_once("\r\n") {
        let hex_part = len_line.split(';').next().unwrap_or("").trim();
        let Ok(chunk_len) = usize::from_str_radix(hex_part, 16) else {
            break;
        };
        if chunk_len == 0 || after_len.len() < chunk_len {
            break;
        }
        out.push_str(&after_len[..chunk_len]);
        let next = &after_len[chunk_len..];
        rest = next.strip_prefix("\r\n").unwrap_or(next);
    }
    out
}

pub fn http_get_local(port: u16, path: &str, timeout: Duration) -> Option<(u16, String)> {
    let addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), port);
    let mut stream = TcpStream::connect_timeout(&addr, timeout).ok()?;
    let _ = stream.set_read_timeout(Some(timeout));
    let _ = stream.set_write_timeout(Some(timeout));
    let req = format!(
        "GET {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\nAccept: application/json\r\n\r\n"
    );
    stream.write_all(req.as_bytes()).ok()?;
    let mut buf = Vec::new();
    let mut limited = stream.take(MAX_HTTP_BODY_BYTES as u64);
    let _ = limited.read_to_end(&mut buf);
    let text = String::from_utf8_lossy(&buf);
    let (head, body_raw) = text.split_once("\r\n\r\n")?;
    let status = head
        .lines()
        .next()?
        .split_whitespace()
        .nth(1)?
        .parse::<u16>()
        .ok()?;
    let is_chunked = head
        .lines()
        .any(|l| l.to_ascii_lowercase().starts_with("transfer-encoding:") && l.to_ascii_lowercase().contains("chunked"));
    let body = if is_chunked {
        decode_http_chunked(body_raw)
    } else {
        body_raw.to_string()
    };
    Some((status, body))
}

pub fn probe_local_health(port: u16) -> (bool, bool) {
    if let Some((status, _)) = http_get_local(port, "/api/health", LOCAL_PROBE_TIMEOUT) {
        return (true, (200..300).contains(&status));
    }
    let addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), port);
    let listening = TcpStream::connect_timeout(&addr, LOCAL_PROBE_TIMEOUT).is_ok();
    (listening, false)
}

fn discover_local_api_metadata(port: u16, machine: &str) -> AlmaDiscoveredMeta {
    let mut meta = AlmaDiscoveredMeta::default();
    for path in ["/api/remote-access", "/api/remote", "/api/settings"] {
        if let Some((status, body)) = http_get_local(port, path, LOCAL_PROBE_TIMEOUT)
            && (200..300).contains(&status)
            && let Ok(json) = serde_json::from_str::<Value>(&body)
        {
            meta.merge(extract_alma_metadata_from_json(&json, machine));
        }
    }
    meta
}

fn discover_data_dir_metadata(paths: &AlmaPaths, machine: &str) -> AlmaDiscoveredMeta {
    let mut meta = AlmaDiscoveredMeta::default();
    if let Ok(entries) = fs::read_dir(&paths.data_dir) {
        let mut candidates: Vec<PathBuf> = entries
            .filter_map(|e| e.ok().map(|ent| ent.path()))
            .filter(|p| p.extension().and_then(|e| e.to_str()) == Some("json"))
            .collect();
        candidates.sort();
        for path in candidates {
            let Ok(md) = fs::metadata(&path) else {
                continue;
            };
            if !md.is_file() || md.len() > MAX_CONFIG_SCAN_BYTES {
                continue;
            }
            if let Ok(text) = fs::read_to_string(&path)
                && let Ok(json) = serde_json::from_str::<Value>(&text)
            {
                meta.merge(extract_alma_metadata_from_json(&json, machine));
            }
        }
    }
    meta
}

fn data_dir_has_state_files(dir: &Path) -> bool {
    let Ok(entries) = fs::read_dir(dir) else {
        return false;
    };
    entries
        .filter_map(|e| e.ok())
        .any(|ent| ent.file_name().to_str() != Some("relay.url"))
}

pub fn discover_relay_url(paths: &AlmaPaths) -> Option<String> {
    if let Ok(raw) = fs::read_to_string(&paths.relay_url_file)
        && let Some(url) = parse_relay_url_file(&raw)
    {
        return Some(url);
    }
    discover_data_dir_metadata(paths, "local").relay_url
}

pub fn probe_tcp_addr_rtt_ms(addr: SocketAddr, timeout: Duration) -> Option<f64> {
    let start = Instant::now();
    TcpStream::connect_timeout(&addr, timeout)
        .ok()
        .map(|_| start.elapsed().as_secs_f64() * 1000.0)
}

pub fn parse_relay_tcp_target(relay_url: &str) -> Option<(String, u16)> {
    let (scheme, rest) = relay_url.split_once("://")?;
    let authority = rest.split('/').next()?;
    let (host, port_opt) = split_host_port(authority)?;
    let default_port = if scheme == "http" { 80 } else { 443 };
    Some((host.to_string(), port_opt.unwrap_or(default_port)))
}

pub fn probe_alma_relay_rtt_ms(relay_url: &str) -> Option<f64> {
    let (host, port) = parse_relay_tcp_target(relay_url)?;
    let addrs: Vec<SocketAddr> = (host.as_str(), port).to_socket_addrs().ok()?.collect();
    for addr in addrs {
        if let Some(ms) = probe_tcp_addr_rtt_ms(addr, RELAY_PROBE_TIMEOUT) {
            return Some(ms);
        }
    }
    None
}

fn is_executable_file(path: &Path) -> bool {
    fs::metadata(path)
        .map(|m| m.is_file() && (m.permissions().mode() & 0o111) != 0)
        .unwrap_or(false)
}

fn configured_port() -> u16 {
    env::var("ALMA_PORT")
        .ok()
        .and_then(|s| s.trim().parse::<u16>().ok())
        .filter(|&p| p > 0)
        .unwrap_or(ALMA_DEFAULT_PORT)
}

pub fn derive_alma_state(
    binary_present: bool,
    active: bool,
    service_state: &str,
    local_listening: bool,
    health_ok: bool,
    paired: Option<bool>,
    has_live_client: bool,
) -> (&'static str, Option<String>) {
    if !binary_present {
        return (
            "uninstalled",
            Some("alma-server not installed (run `dotfiles fetch sync`)".to_string()),
        );
    }
    if active && local_listening && health_ok {
        if paired == Some(false) {
            return (
                "unpaired",
                Some("unpaired — run `dotfiles network alma pair` to link iOS".to_string()),
            );
        }
        if has_live_client {
            return ("on", None);
        }
        return ("standby", None);
    }
    if active || matches!(service_state, "activating" | "reloading") {
        return (
            "starting",
            Some(format!(
                "unit {service_state}, waiting for 127.0.0.1 /api/health"
            )),
        );
    }
    if service_state == "failed" {
        return (
            "degraded",
            Some(
                "alma-server.service failed (check `journalctl --user -u alma-server.service`)"
                    .to_string(),
            ),
        );
    }
    ("off", None)
}

pub fn local_provider_summary(machine: &str, report: &AlmaStatusReport) -> AlmaProviderSummary {
    AlmaProviderSummary {
        machine: machine.to_string(),
        role: if report.role.is_empty() {
            role_for_machine(machine).to_string()
        } else {
            report.role.clone()
        },
        is_local: true,
        state: report.state.clone(),
        active: report.active,
        herdr_socket_present: report.herdr_socket_present,
        relay_url: report.relay_url.clone(),
        clients: report
            .clients
            .iter()
            .filter(|c| c.host.as_deref().unwrap_or(machine) == machine)
            .cloned()
            .collect(),
    }
}

/// Zero-subprocess bootstrap Alma status for instant TUI first paint (<0.5 ms).
pub fn collect_alma_bootstrap(machine: &str, alma_flag: bool) -> Option<AlmaStatusReport> {
    if !alma_flag {
        return None;
    }
    let paths = AlmaPaths::from_env();
    let unit_present = paths.unit_file.is_file();
    let sandbox_present = is_executable_file(&paths.sandbox_bin);
    let binary_present = is_executable_file(&paths.server_bin);
    let herdr_socket_present = paths.herdr_socket.exists();
    let enabled = read_persisted_enabled(&paths, machine);
    let role = role_for_machine(machine).to_string();
    let disk_meta = discover_data_dir_metadata(&paths, machine);
    let file_relay = fs::read_to_string(&paths.relay_url_file)
        .ok()
        .and_then(|raw| parse_relay_url_file(&raw));
    let relay_url = disk_meta
        .relay_url
        .or(file_relay)
        .or_else(|| (disk_meta.paired == Some(true)).then(|| ALMA_DEFAULT_RELAY_URL.to_string()));
    let state = if !binary_present {
        "uninstalled"
    } else if enabled {
        "starting"
    } else {
        "off"
    }
    .to_string();
    let detail = if !binary_present {
        Some("alma-server not installed (run `dotfiles fetch sync`)".to_string())
    } else {
        None
    };

    let mut report = AlmaStatusReport {
        configured: true,
        role,
        state,
        active: false,
        enabled,
        service_state: "checking".to_string(),
        unit_present,
        sandbox_present,
        binary_present,
        port: configured_port(),
        local_listening: false,
        health_ok: false,
        paired: disk_meta.paired,
        herdr_socket_present,
        linger: None,
        relay_url,
        rtt_ms: None,
        clients: disk_meta.clients,
        providers: Vec::new(),
        detail,
    };
    report.providers.push(local_provider_summary(machine, &report));
    Some(report)
}

pub fn collect_alma(machine: &str, alma_flag: bool, live_probe: bool) -> Option<AlmaStatusReport> {
    if !alma_flag {
        return None;
    }
    let paths = AlmaPaths::from_env();
    let unit_present = paths.unit_file.is_file();
    let sandbox_present = is_executable_file(&paths.sandbox_bin);
    let binary_present = is_executable_file(&paths.server_bin);
    let herdr_socket_present = paths.herdr_socket.exists();
    let enabled = read_persisted_enabled(&paths, machine);
    let role = role_for_machine(machine).to_string();
    let port = configured_port();
    let (active, service_state) = unit_is_active(ALMA_UNIT, true);
    let (local_listening, health_ok) = if active || service_state == "activating" {
        probe_local_health(port)
    } else {
        (false, false)
    };

    let mut meta = discover_data_dir_metadata(&paths, machine);
    if health_ok {
        meta.merge(discover_local_api_metadata(port, machine));
    }
    if live_probe
        && health_ok
        && (meta.paired.is_none() || meta.clients.is_empty())
        && sandbox_present
        && binary_present
    {
        let sandbox_str = paths.sandbox_bin.to_string_lossy().into_owned();
        let (rc, out, _) = run_capture(&sandbox_str, &["--", "status"]);
        if rc == 0 && !out.trim().is_empty() {
            meta.merge(parse_alma_status_output(&out, machine));
        }
    }
    if meta.paired.is_none() && health_ok && !data_dir_has_state_files(&paths.data_dir) {
        meta.paired = Some(false);
    }

    let file_relay = fs::read_to_string(&paths.relay_url_file)
        .ok()
        .and_then(|raw| parse_relay_url_file(&raw));
    let relay_url = meta
        .relay_url
        .or(file_relay)
        .or_else(|| (meta.paired == Some(true)).then(|| ALMA_DEFAULT_RELAY_URL.to_string()));

    let linger = if live_probe && role == "always-on" {
        check_linger()
    } else {
        None
    };

    let has_live_client =
        meta.any_client_connected || meta.clients.iter().any(|c| c.connected);
    let (state_str, mut detail) = derive_alma_state(
        binary_present,
        active,
        &service_state,
        local_listening,
        health_ok,
        meta.paired,
        has_live_client,
    );
    if !unit_present && detail.is_none() {
        detail = Some(
            "~/.config/systemd/user/alma-server.service missing (run `dotfiles sync`)".to_string(),
        );
    } else if !sandbox_present && detail.is_none() {
        detail = Some(
            "~/.local/libexec/dotfiles/alma-server-sandbox missing (run `dotfiles sync`)"
                .to_string(),
        );
    } else if role == "always-on"
        && enabled
        && linger.as_deref() == Some("no")
        && detail.is_none()
    {
        detail = Some(
            "user linger disabled — run `loginctl enable-linger` for boot autostart".to_string(),
        );
    }

    let rtt_ms = if live_probe && active && health_ok {
        relay_url.as_deref().and_then(probe_alma_relay_rtt_ms)
    } else {
        None
    };

    let mut report = AlmaStatusReport {
        configured: true,
        role,
        state: state_str.to_string(),
        active,
        enabled,
        service_state,
        unit_present,
        sandbox_present,
        binary_present,
        port,
        local_listening,
        health_ok,
        paired: meta.paired,
        herdr_socket_present,
        linger,
        relay_url,
        rtt_ms,
        clients: meta.clients,
        providers: Vec::new(),
        detail,
    };
    report.providers.push(local_provider_summary(machine, &report));
    Some(report)
}

pub fn ensure_relay_url_file_for_edit() -> Result<PathBuf> {
    let paths = AlmaPaths::from_env();
    ensure_private_dir(&paths.data_dir)?;
    if !paths.relay_url_file.exists() {
        let mut f = OpenOptions::new()
            .create_new(true)
            .write(true)
            .mode(0o600)
            .open(&paths.relay_url_file)
            .with_context(|| format!("create {}", paths.relay_url_file.display()))?;
        f.write_all(
            b"# Cloudflare Workers alma-relay URL (one https:// URL, no trailing slash)\n\
              # Example: https://relay.example.com\n",
        )?;
    }
    Ok(paths.relay_url_file)
}

pub fn write_relay_url_file(paths: &AlmaPaths, url: &str) -> Result<String> {
    let valid = validate_relay_url(url)?;
    ensure_private_dir(&paths.data_dir)?;
    let mut f = OpenOptions::new()
        .create(true)
        .truncate(true)
        .write(true)
        .mode(0o600)
        .open(&paths.relay_url_file)
        .with_context(|| format!("write {}", paths.relay_url_file.display()))?;
    writeln!(f, "{valid}")?;
    Ok(valid)
}

pub fn set_alma_inline(machine: &str, enable: bool) -> Result<String> {
    let paths = AlmaPaths::from_env();
    if enable && !is_executable_file(&paths.server_bin) {
        bail!("alma-server is not installed yet (run `dotfiles fetch sync`)");
    }
    if enable && !paths.unit_file.is_file() {
        bail!("~/.config/systemd/user/{ALMA_UNIT} is missing (run `dotfiles sync`)");
    }
    write_persisted_enabled(&paths, enable)?;
    sync_wants_symlink(&paths, enable)?;
    if which("systemctl").is_none() {
        bail!("systemctl not found");
    }
    let verb = if enable { "start" } else { "stop" };
    let st = Command::new("systemctl")
        .args(["--user", verb, ALMA_UNIT])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .with_context(|| format!("run systemctl --user {verb} {ALMA_UNIT}"))?;
    if !st.success() {
        bail!("systemctl --user {verb} {ALMA_UNIT} exited non-zero");
    }
    let _ = machine;
    Ok(if enable {
        format!("{ALMA_DISPLAY_NAME}: ON")
    } else {
        format!("{ALMA_DISPLAY_NAME}: OFF")
    })
}

pub fn restart_alma_inline() -> Result<()> {
    let paths = AlmaPaths::from_env();
    if !is_executable_file(&paths.server_bin) {
        bail!("alma-server is not installed yet (run `dotfiles fetch sync`)");
    }
    if which("systemctl").is_none() {
        bail!("systemctl not found");
    }
    let st = Command::new("systemctl")
        .args(["--user", "restart", ALMA_UNIT])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .with_context(|| format!("run systemctl --user restart {ALMA_UNIT}"))?;
    if !st.success() {
        bail!("systemctl --user restart {ALMA_UNIT} exited non-zero");
    }
    Ok(())
}

fn probe_pair_relay_flag(sandbox_bin: &Path, server_bin: &Path) -> Option<&'static str> {
    let out = Command::new(sandbox_bin)
        .args(["--", "pair", "--help"])
        .env("ALMA_SERVER_BIN", server_bin)
        .output()
        .ok()?;
    let combined = format!(
        "{}\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    if combined.contains("--relay-url") {
        Some("--relay-url")
    } else if combined.contains("--relay") {
        Some("--relay")
    } else {
        None
    }
}

fn run_sandboxed_alma_command(paths: &AlmaPaths, sub_args: &[String]) -> Result<i32> {
    if !is_executable_file(&paths.sandbox_bin) {
        bail!(
            "~/.local/libexec/dotfiles/alma-server-sandbox is missing (run `dotfiles sync`)"
        );
    }
    if !is_executable_file(&paths.server_bin) {
        bail!("alma-server is not installed yet (run `dotfiles fetch sync`)");
    }
    let status = Command::new(&paths.sandbox_bin)
        .arg("--")
        .args(sub_args)
        .env("ALMA_SERVER_BIN", &paths.server_bin)
        .env("ALMA_DATA_DIR", &paths.data_dir)
        .env("ALMA_PORT", configured_port().to_string())
        .stdin(Stdio::inherit())
        .stdout(Stdio::inherit())
        .stderr(Stdio::inherit())
        .status()
        .with_context(|| format!("run {} {}", paths.sandbox_bin.display(), sub_args.join(" ")))?;
    Ok(status.code().unwrap_or(1))
}

pub fn cmd_alma(action: Option<AlmaAction>) -> Result<i32> {
    let u = Ui::stdout();
    let uerr = Ui::stderr();
    let sep = u.sep();
    let (machine, alma_flag) = current_machine_and_alma();

    match action.unwrap_or(AlmaAction::Status { json: false }) {
        AlmaAction::Status { json } => {
            let report = collect_alma(&machine, alma_flag, true);
            if json {
                println!("{}", serde_json::to_string_pretty(&report)?);
                return Ok(0);
            }
            let Some(rep) = report else {
                u.print_status_row("off", "alma", &u.dim("not configured on this host"));
                return Ok(0);
            };
            let (st, styled) = match rep.state.as_str() {
                "on" => ("on", u.green("on")),
                "standby" => ("ok", u.cyan("standby")),
                "unpaired" => ("warn", u.yellow("unpaired")),
                "starting" => ("warn", u.yellow("starting")),
                "degraded" => ("warn", u.yellow("degraded")),
                "uninstalled" => ("off", u.dim("not synced")),
                _ => ("off", u.dim("off")),
            };
            let mut parts = vec![
                styled,
                u.dim(&rep.role),
                u.dim(&format!("127.0.0.1:{}", rep.port)),
                u.dim(if rep.herdr_socket_present {
                    "herdr.sock"
                } else {
                    "no herdr.sock"
                }),
            ];
            let live_names: Vec<&str> = rep
                .clients
                .iter()
                .filter(|c| c.connected)
                .map(|c| c.name.as_str())
                .collect();
            if !live_names.is_empty() {
                parts.push(u.green(&live_names.join(", ")));
            } else if !rep.clients.is_empty() {
                parts.push(u.dim(&format!("{} paired (idle)", rep.clients.len())));
            }
            if let Some(url) = &rep.relay_url {
                parts.push(u.dim(url));
            }
            if let Some(ms) = rep.rtt_ms {
                parts.push(u.green(&crate::network::format_ms(ms)));
            }
            if let Some(linger) = &rep.linger {
                parts.push(format!("{} {linger}", u.dim("linger")));
            }
            u.print_status_row(st, "alma", &parts.join(&sep));
            if let Some(note) = &rep.detail {
                u.print_submeta(note);
            }
            Ok(0)
        }
        AlmaAction::On => {
            if !alma_flag {
                uerr.print_err_stderr("alma is not enabled on this host profile", None);
                return Ok(1);
            }
            match set_alma_inline(&machine, true) {
                Ok(msg) => {
                    u.print_ok(&msg, None);
                    Ok(0)
                }
                Err(err) => {
                    uerr.print_err_stderr(&format!("{err:#}"), None);
                    Ok(1)
                }
            }
        }
        AlmaAction::Off => {
            if !alma_flag {
                uerr.print_err_stderr("alma is not enabled on this host profile", None);
                return Ok(1);
            }
            match set_alma_inline(&machine, false) {
                Ok(msg) => {
                    u.print_ok(&msg, None);
                    Ok(0)
                }
                Err(err) => {
                    uerr.print_err_stderr(&format!("{err:#}"), None);
                    Ok(1)
                }
            }
        }
        AlmaAction::Restart => {
            if !alma_flag {
                uerr.print_err_stderr("alma is not enabled on this host profile", None);
                return Ok(1);
            }
            match restart_alma_inline() {
                Ok(()) => {
                    u.print_ok("alma restarted", Some(ALMA_UNIT));
                    Ok(0)
                }
                Err(err) => {
                    uerr.print_err_stderr(&format!("{err:#}"), None);
                    Ok(1)
                }
            }
        }
        AlmaAction::Toggle => {
            if !alma_flag {
                uerr.print_err_stderr("alma is not enabled on this host profile", None);
                return Ok(1);
            }
            let (active, svc) = unit_is_active(ALMA_UNIT, true);
            let enable = !(active || matches!(svc.as_str(), "activating" | "reloading"));
            match set_alma_inline(&machine, enable) {
                Ok(msg) => {
                    u.print_ok(&msg, None);
                    Ok(0)
                }
                Err(err) => {
                    uerr.print_err_stderr(&format!("{err:#}"), None);
                    Ok(1)
                }
            }
        }
        AlmaAction::Relay { url, clear } => {
            let paths = AlmaPaths::from_env();
            if clear {
                if paths.relay_url_file.exists() {
                    fs::remove_file(&paths.relay_url_file)?;
                }
                u.print_ok("alma relay cleared", None);
                return Ok(0);
            }
            if let Some(raw) = url {
                match write_relay_url_file(&paths, &raw) {
                    Ok(saved) => {
                        u.print_ok("alma relay updated", Some(&saved));
                        return Ok(0);
                    }
                    Err(err) => {
                        uerr.print_err_stderr(&format!("{err:#}"), None);
                        return Ok(1);
                    }
                }
            }
            match discover_relay_url(&paths) {
                Some(found) => {
                    u.print_ok("alma relay", Some(&found));
                }
                None => {
                    u.print_status_row(
                        "off",
                        "alma relay",
                        &u.dim("unconfigured (set via `dotfiles network alma relay https://...`)"),
                    );
                }
            }
            Ok(0)
        }
        AlmaAction::Pair {
            relay,
            token,
            new_code,
            extra,
        } => {
            if !alma_flag {
                uerr.print_err_stderr("alma is not enabled on this host profile", None);
                return Ok(1);
            }
            let paths = AlmaPaths::from_env();
            let effective_relay = if let Some(raw) = relay {
                match write_relay_url_file(&paths, &raw) {
                    Ok(saved) => Some(saved),
                    Err(err) => {
                        uerr.print_err_stderr(&format!("{err:#}"), None);
                        return Ok(1);
                    }
                }
            } else {
                fs::read_to_string(&paths.relay_url_file)
                    .ok()
                    .and_then(|raw| parse_relay_url_file(&raw))
            };

            let mut sub_args = vec!["pair".to_string()];
            let has_extra_relay = extra
                .iter()
                .any(|a| a == "--relay" || a == "--relay-url" || a.starts_with("--relay="));
            if let Some(url) = &effective_relay
                && !has_extra_relay
            {
                if let Some(flag) = probe_pair_relay_flag(&paths.sandbox_bin, &paths.server_bin) {
                    sub_args.push(flag.to_string());
                    sub_args.push(url.clone());
                } else {
                    uerr.print_note_stderr(
                        "custom relay URL not accepted by `alma-server pair`",
                        Some(&format!(
                            "configure {url} in http://127.0.0.1:{} (Settings -> Remote Access)",
                            configured_port()
                        )),
                    );
                }
            }
            if let Some(tok) = token {
                sub_args.push("--token".to_string());
                sub_args.push(tok);
            }
            if new_code {
                sub_args.push("--new-code".to_string());
            }
            sub_args.extend(extra);

            match run_sandboxed_alma_command(&paths, &sub_args) {
                Ok(code) => Ok(code),
                Err(err) => {
                    uerr.print_err_stderr(&format!("{err:#}"), None);
                    Ok(1)
                }
            }
        }
        AlmaAction::Unpair => {
            if !alma_flag {
                uerr.print_err_stderr("alma is not enabled on this host profile", None);
                return Ok(1);
            }
            let paths = AlmaPaths::from_env();
            match run_sandboxed_alma_command(&paths, &["unpair".to_string()]) {
                Ok(code) => Ok(code),
                Err(err) => {
                    uerr.print_err_stderr(&format!("{err:#}"), None);
                    Ok(1)
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;
    use std::thread;

    #[test]
    fn parses_and_validates_relay_urls() {
        assert_eq!(
            validate_relay_url("https://relay.example.com/").unwrap(),
            "https://relay.example.com"
        );
        assert_eq!(
            parse_relay_url_file("# comment\n\n  https://r.example.org  # inline\n").as_deref(),
            Some("https://r.example.org")
        );
        assert!(validate_relay_url("ftp://relay.example.com").is_err());
        assert!(validate_relay_url("https://user:pass@relay.example.com").is_err());
        assert!(validate_relay_url("https://relay.example.com?token=abc").is_err());
        assert_eq!(
            parse_relay_tcp_target("https://relay.example.com"),
            Some(("relay.example.com".to_string(), 443))
        );
        assert_eq!(
            parse_relay_tcp_target("http://localhost:8787"),
            Some(("localhost".to_string(), 8787))
        );
    }

    #[test]
    fn machine_defaults_roles_and_persisted_state_work_in_temp_home() {
        assert!(default_enabled_for_machine("workstation"));
        assert!(!default_enabled_for_machine("laptop"));
        assert!(!default_enabled_for_machine("vps"));
        assert_eq!(role_for_machine("workstation"), "always-on");
        assert_eq!(role_for_machine("laptop"), "on-demand");

        let base =
            std::env::temp_dir().join(format!("dotfiles-alma-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(&base).unwrap();
        let paths = AlmaPaths::from_home(&base);
        assert!(
            paths
                .server_bin
                .ends_with(".local/opt/dotfiles/alma-server/current/bin/alma-server")
        );

        assert!(!read_persisted_enabled(&paths, "laptop"));
        write_persisted_enabled(&paths, true).unwrap();
        assert!(read_persisted_enabled(&paths, "laptop"));
        write_persisted_enabled(&paths, false).unwrap();
        assert!(!read_persisted_enabled(&paths, "workstation"));

        let saved = write_relay_url_file(&paths, "https://relay.example.net/").unwrap();
        assert_eq!(saved, "https://relay.example.net");
        assert_eq!(
            discover_relay_url(&paths).as_deref(),
            Some("https://relay.example.net")
        );

        sync_wants_symlink(&paths, true).unwrap();
        assert!(paths.wants_link.is_symlink());
        sync_wants_symlink(&paths, false).unwrap();
        assert!(fs::symlink_metadata(&paths.wants_link).is_err());

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn probes_local_http_health_and_derives_states() {
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let addr = listener.local_addr().unwrap();
        let srv = thread::spawn(move || {
            for _ in 0..2 {
                if let Ok((mut s, _)) = listener.accept() {
                    let mut req = [0u8; 512];
                    let _ = s.read(&mut req);
                    let resp = "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 15\r\nConnection: close\r\n\r\n{\"status\":\"ok\"}";
                    let _ = s.write_all(resp.as_bytes());
                }
            }
        });
        assert_eq!(probe_local_health(addr.port()), (true, true));
        assert!(probe_tcp_addr_rtt_ms(addr, LOCAL_PROBE_TIMEOUT).is_some());
        let _ = srv.join();

        assert_eq!(
            derive_alma_state(false, false, "inactive", false, false, None, false).0,
            "uninstalled"
        );
        assert_eq!(
            derive_alma_state(true, true, "active", true, true, Some(false), false).0,
            "unpaired"
        );
        assert_eq!(
            derive_alma_state(true, true, "active", true, true, Some(true), false).0,
            "standby"
        );
        assert_eq!(
            derive_alma_state(true, true, "active", true, true, Some(true), true).0,
            "on"
        );
        assert_eq!(
            derive_alma_state(true, true, "active", true, false, None, false).0,
            "starting"
        );
        assert_eq!(
            derive_alma_state(true, false, "failed", false, false, None, false).0,
            "degraded"
        );
        assert_eq!(
            derive_alma_state(true, false, "inactive", false, false, None, false).0,
            "off"
        );
    }

    #[test]
    fn extracts_clients_and_relay_from_json_and_text_status() {
        let json: Value = serde_json::from_str(
            r#"{
                "remoteAccess": {
                    "paired": true,
                    "selfHostedRelayUrl": "https://relay.example.com/",
                    "pairedDevices": [
                        {"name": "Demo iPhone 16", "platform": "ios", "connected": true, "transport": "relay"},
                        {"name": "Lab iPad", "platform": "ios", "connected": false}
                    ]
                }
            }"#,
        )
        .unwrap();
        let meta = extract_alma_metadata_from_json(&json, "workstation");
        assert_eq!(meta.paired, Some(true));
        assert_eq!(meta.relay_url.as_deref(), Some("https://relay.example.com"));
        assert!(meta.any_client_connected);
        assert_eq!(meta.clients.len(), 2);
        assert_eq!(meta.clients[0].name, "Demo iPhone 16");
        assert!(meta.clients[0].connected);
        assert_eq!(meta.clients[0].transport.as_deref(), Some("relay"));
        assert_eq!(meta.clients[0].host.as_deref(), Some("workstation"));

        let text = "\
Relay: connected (https://edge.example.org)
Paired devices:
  - Demo iPhone (online, relay)
";
        let parsed = parse_alma_status_output(text, "laptop");
        assert_eq!(parsed.paired, Some(true));
        assert_eq!(parsed.relay_url.as_deref(), Some("https://edge.example.org"));
        assert!(parsed.any_client_connected);
        assert_eq!(parsed.clients.len(), 1);
        assert_eq!(parsed.clients[0].name, "Demo iPhone");
        assert_eq!(parsed.clients[0].platform, "ios");
        assert_eq!(parsed.clients[0].host.as_deref(), Some("laptop"));
    }

    #[test]
    fn alma_status_report_round_trips_json_for_remote_mux_probe() {
        let report = AlmaStatusReport {
            configured: true,
            role: "always-on".to_string(),
            state: "on".to_string(),
            active: true,
            enabled: true,
            service_state: "active".to_string(),
            unit_present: true,
            sandbox_present: true,
            binary_present: true,
            port: ALMA_DEFAULT_PORT,
            local_listening: true,
            health_ok: true,
            paired: Some(true),
            herdr_socket_present: true,
            linger: Some("yes".to_string()),
            relay_url: Some("https://relay.example.com".to_string()),
            rtt_ms: Some(32.5),
            clients: vec![AlmaClientDevice {
                name: "Demo iPhone".to_string(),
                platform: "ios".to_string(),
                connected: true,
                transport: Some("relay".to_string()),
                host: Some("workstation".to_string()),
            }],
            providers: Vec::new(),
            detail: None,
        };
        let encoded = serde_json::to_string(&report).unwrap();
        let decoded: AlmaStatusReport = serde_json::from_str(&encoded).unwrap();
        assert_eq!(decoded, report);
    }
}
