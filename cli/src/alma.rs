use crate::doctor::{
    home_dir, load_chezmoi_data, run_capture_timeout, run_capture_timeout_env, which,
    xdg_state_home,
};
use crate::host::unit_is_active;
use crate::ui::Ui;
use anyhow::{Context, Result, bail};
use clap::Subcommand;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::env;
use std::fs::{self, OpenOptions};
use std::io::{ErrorKind, Read, Write};
use std::net::{IpAddr, Ipv4Addr, SocketAddr, TcpStream, ToSocketAddrs};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt, symlink};
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

pub const ALMA_UNIT: &str = "alma-server.service";
pub const ALMA_DISPLAY_NAME: &str = "Alma Relay";
pub const ALMA_DEFAULT_PORT: u16 = 23001;
pub const ALMA_DEFAULT_RELAY_URL: &str = "https://relay.alma.now";
pub const ALMA_PAYLOAD_BIN_REL: &str = ".local/opt/dotfiles/alma-server/current/bin/alma-server";

const LOCAL_PROBE_TIMEOUT: Duration = Duration::from_millis(180);
const RELAY_PROBE_TIMEOUT: Duration = Duration::from_millis(1200);
const STATUS_CMD_TIMEOUT: Duration = Duration::from_millis(1200);
const PAIR_HELP_TIMEOUT: Duration = Duration::from_secs(5);
const LINGER_CMD_TIMEOUT: Duration = Duration::from_millis(800);
const MAX_CONFIG_SCAN_BYTES: u64 = 256 * 1024;
const MAX_SMALL_FILE_BYTES: u64 = 4096;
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
    /// Print, set, or clear the custom Cloudflare alma-relay URL (~/.config/dotfiles/alma/relay.url)
    Relay {
        /// Custom relay URL (e.g. https://relay.example.com)
        url: Option<String>,
        /// Remove the stored relay.url override
        #[arg(long)]
        clear: bool,
    },
    /// Pair a mobile Alma app via sandboxed alma-server (prints QR code)
    Pair {
        /// Custom relay URL override (persisted to relay.url after pairing succeeds)
        #[arg(short = 'r', long)]
        relay: Option<String>,
        /// Relay registration key (RELAY_REGISTRATION_KEY) or community relay token
        #[arg(short = 't', long)]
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
    pub home: PathBuf,
    pub data_dir: PathBuf,
    pub config_dir: PathBuf,
    pub state_dir: PathBuf,
    pub enabled_file: PathBuf,
    pub relay_url_file: PathBuf,
    pub legacy_relay_url_file: PathBuf,
    pub xdg_legacy_relay_url_file: Option<PathBuf>,
    pub unit_file: PathBuf,
    pub wants_link: PathBuf,
    pub sandbox_bin: PathBuf,
    pub server_bin: PathBuf,
    pub herdr_socket: PathBuf,
}

impl AlmaPaths {
    pub fn from_home(home: &Path) -> Self {
        let xdg_cfg = (home == home_dir())
            .then(|| env::var_os("XDG_CONFIG_HOME"))
            .flatten()
            .filter(|v| !v.is_empty())
            .map(PathBuf::from);
        Self::from_home_with_xdg(home, xdg_cfg.as_deref())
    }

    pub fn from_home_with_xdg(home: &Path, xdg_config_override: Option<&Path>) -> Self {
        let use_xdg = home == home_dir();
        let state_root = if use_xdg {
            xdg_state_home(home)
        } else {
            home.join(".local/state")
        };
        let data_dir = home.join(".local/share/dotfiles/alma");
        // Always pin operator relay.url to canonical ~/.config/dotfiles/alma so CLI
        // and static policy.toml / agents.toml / agent-jail masks protect the exact same path.
        let config_dir = home.join(".config/dotfiles/alma");
        let relay_url_file = config_dir.join("relay.url");
        let legacy_relay_url_file = data_dir.join("relay.url");
        let xdg_legacy_relay_url_file = xdg_config_override
            .filter(|p| !p.as_os_str().is_empty())
            .map(|p| p.join("dotfiles/alma/relay.url"))
            .filter(|p| {
                !same_directory_entry(p, &relay_url_file)
                    && !same_directory_entry(p, &legacy_relay_url_file)
            });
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
            home: home.to_path_buf(),
            enabled_file: state_dir.join("enabled"),
            relay_url_file,
            legacy_relay_url_file,
            xdg_legacy_relay_url_file,
            unit_file: user_systemd.join(ALMA_UNIT),
            wants_link: user_systemd.join("default.target.wants").join(ALMA_UNIT),
            sandbox_bin: home.join(".local/libexec/dotfiles/alma-server-sandbox"),
            server_bin,
            herdr_socket,
            data_dir,
            config_dir,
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
    let (rc, out, _) =
        run_capture_timeout("loginctl", &["show-user", &user, "-p", "Linger"], LINGER_CMD_TIMEOUT)?;
    if rc != 0 {
        return None;
    }
    out.strip_prefix("Linger=").map(|v| v.trim().to_string())
}

fn verify_no_symlink_ancestry(target: &Path, base: &Path) -> Result<()> {
    let (mut cur, comps): (PathBuf, Vec<Component<'_>>) = match target.strip_prefix(base) {
        Ok(rel) => (base.to_path_buf(), rel.components().collect()),
        Err(_) if target.is_absolute() => (
            PathBuf::from("/"),
            target
                .components()
                .filter(|c| matches!(c, Component::Normal(_)))
                .collect(),
        ),
        Err(_) => {
            if let Ok(meta) = fs::symlink_metadata(target)
                && meta.file_type().is_symlink()
            {
                bail!("refusing symlink at {}", target.display());
            }
            return Ok(());
        }
    };
    if let Ok(meta) = fs::symlink_metadata(&cur)
        && meta.file_type().is_symlink()
    {
        bail!("refusing symlink at {}", cur.display());
    }
    for comp in comps {
        cur.push(comp);
        if let Ok(meta) = fs::symlink_metadata(&cur) {
            if meta.file_type().is_symlink() {
                bail!("refusing symlink at {}", cur.display());
            }
            if !meta.is_dir() {
                bail!("refusing non-directory at {}", cur.display());
            }
        }
    }
    Ok(())
}

fn ensure_private_dir(path: &Path, base: &Path) -> Result<()> {
    verify_no_symlink_ancestry(path, base)?;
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
    verify_no_symlink_ancestry(path, base)?;
    fs::set_permissions(path, fs::Permissions::from_mode(0o700))
        .with_context(|| format!("chmod 0700 {}", path.display()))?;
    Ok(())
}

/// Read a small regular file safely without following symlinks or blocking on FIFOs.
pub fn read_bounded_regular_file(path: &Path, max_bytes: u64) -> Option<String> {
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
        .ok()?;
    let meta = file.metadata().ok()?;
    if !meta.is_file() || meta.len() > max_bytes {
        return None;
    }
    let mut buf = String::new();
    file.take(max_bytes).read_to_string(&mut buf).ok()?;
    Some(buf)
}

fn atomic_write_private_file(dir: &Path, base: &Path, dest: &Path, content: &[u8]) -> Result<()> {
    ensure_private_dir(dir, base)?;
    if let Ok(meta) = fs::symlink_metadata(dest)
        && meta.is_dir()
        && !meta.file_type().is_symlink()
    {
        bail!("refusing to overwrite directory {}", dest.display());
    }
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let tmp = dir.join(format!(
        ".{}.tmp.{}.{stamp}",
        dest.file_name().and_then(|n| n.to_str()).unwrap_or("alma"),
        std::process::id()
    ));
    let mut f = OpenOptions::new()
        .create_new(true)
        .write(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(&tmp)
        .with_context(|| format!("create temp {}", tmp.display()))?;
    if let Err(err) = f.write_all(content).and_then(|()| f.sync_all()) {
        let _ = fs::remove_file(&tmp);
        return Err(err).with_context(|| format!("write temp {}", tmp.display()));
    }
    drop(f);
    if let Err(err) = fs::rename(&tmp, dest) {
        let _ = fs::remove_file(&tmp);
        return Err(err).with_context(|| format!("rename into {}", dest.display()));
    }
    Ok(())
}

fn read_persisted_enabled(paths: &AlmaPaths, machine: &str) -> bool {
    match read_bounded_regular_file(&paths.enabled_file, 64) {
        Some(raw) => match raw.trim().to_ascii_lowercase().as_str() {
            "1" | "true" | "on" => true,
            "0" | "false" | "off" => false,
            _ => default_enabled_for_machine(machine),
        },
        None => default_enabled_for_machine(machine),
    }
}

pub fn write_persisted_enabled(paths: &AlmaPaths, enable: bool) -> Result<()> {
    let payload: &[u8] = if enable { b"1\n" } else { b"0\n" };
    atomic_write_private_file(&paths.state_dir, &paths.home, &paths.enabled_file, payload)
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

#[cfg(test)]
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

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RelayConfigState {
    Absent,
    Configured(String),
    Invalid(String),
    LegacyUntrusted(PathBuf),
}

fn resolve_preserving_leaf(path: &Path) -> PathBuf {
    let Some(leaf) = path.file_name() else {
        return path.to_path_buf();
    };
    let mut tail: Vec<std::ffi::OsString> = vec![leaf.to_os_string()];
    let mut cur = path.parent();
    while let Some(dir) = cur {
        if let Ok(canon) = fs::canonicalize(dir) {
            let mut out = canon;
            for part in tail.into_iter().rev() {
                out.push(part);
            }
            return out;
        }
        let Some(name) = dir.file_name() else {
            break;
        };
        tail.push(name.to_os_string());
        cur = dir.parent();
    }
    path.to_path_buf()
}

fn same_directory_entry(a: &Path, b: &Path) -> bool {
    if a == b {
        return true;
    }
    let (Some(na), Some(nb)) = (a.file_name(), b.file_name()) else {
        return false;
    };
    if na != nb {
        return false;
    }
    if let (Some(pa), Some(pb)) = (a.parent(), b.parent())
        && let (Ok(ma), Ok(mb)) = (fs::metadata(pa), fs::metadata(pb))
        && ma.dev() == mb.dev()
        && ma.ino() == mb.ino()
    {
        return true;
    }
    resolve_preserving_leaf(a) == resolve_preserving_leaf(b)
}

fn inspect_legacy_relay_candidates(paths: &AlmaPaths) -> RelayConfigState {
    for cand in std::iter::once(&paths.legacy_relay_url_file)
        .chain(paths.xdg_legacy_relay_url_file.iter())
    {
        if same_directory_entry(cand, &paths.relay_url_file) {
            continue;
        }
        match fs::symlink_metadata(cand) {
            Ok(_) => return RelayConfigState::LegacyUntrusted(cand.clone()),
            Err(err) if err.kind() == ErrorKind::NotFound => continue,
            Err(err) => {
                return RelayConfigState::Invalid(format!(
                    "cannot inspect legacy relay path {}: {err}",
                    cand.display()
                ));
            }
        }
    }
    RelayConfigState::Absent
}

fn remove_file_if_present(path: &Path) -> Result<()> {
    match fs::symlink_metadata(path) {
        Ok(meta) => {
            if meta.is_dir() && !meta.file_type().is_symlink() {
                bail!("refusing to remove directory {}", path.display());
            }
            fs::remove_file(path).with_context(|| format!("remove {}", path.display()))
        }
        Err(err) if err.kind() == ErrorKind::NotFound => Ok(()),
        Err(err) => Err(err).with_context(|| format!("inspect {}", path.display())),
    }
}

fn remove_legacy_relay_files(paths: &AlmaPaths) -> Result<()> {
    for cand in std::iter::once(&paths.legacy_relay_url_file)
        .chain(paths.xdg_legacy_relay_url_file.iter())
    {
        if same_directory_entry(cand, &paths.relay_url_file) {
            continue;
        }
        remove_file_if_present(cand)?;
    }
    Ok(())
}

pub fn inspect_operator_relay_config(paths: &AlmaPaths) -> RelayConfigState {
    if paths.relay_url_file.starts_with(&paths.data_dir)
        || paths.config_dir.starts_with(&paths.data_dir)
    {
        return RelayConfigState::Invalid(format!(
            "operator relay config {} must not overlap sandbox-writable {}",
            paths.relay_url_file.display(),
            paths.data_dir.display()
        ));
    }
    if let Err(err) = verify_no_symlink_ancestry(&paths.config_dir, &paths.home) {
        return RelayConfigState::Invalid(format!("{err:#}"));
    }
    match fs::symlink_metadata(&paths.relay_url_file) {
        Ok(meta) => {
            if meta.file_type().is_symlink() || !meta.is_file() {
                return RelayConfigState::Invalid(format!(
                    "{} must be a regular file (not a symlink or directory)",
                    paths.relay_url_file.display()
                ));
            }
            let Some(raw) = read_bounded_regular_file(&paths.relay_url_file, MAX_SMALL_FILE_BYTES)
            else {
                return RelayConfigState::Invalid(format!(
                    "failed to read {} (unreadable or exceeds {MAX_SMALL_FILE_BYTES} bytes)",
                    paths.relay_url_file.display()
                ));
            };
            for line_raw in raw.lines() {
                let trimmed = line_raw.trim();
                if trimmed.is_empty() || trimmed.starts_with('#') {
                    continue;
                }
                let clean = trimmed.split('#').next().unwrap_or("").trim();
                return match validate_relay_url(clean) {
                    Ok(valid) => RelayConfigState::Configured(valid),
                    Err(err) => RelayConfigState::Invalid(format!(
                        "invalid relay URL in {}: {err:#}",
                        paths.relay_url_file.display()
                    )),
                };
            }
            inspect_legacy_relay_candidates(paths)
        }
        Err(err) if err.kind() == ErrorKind::NotFound => inspect_legacy_relay_candidates(paths),
        Err(err) => RelayConfigState::Invalid(format!(
            "cannot inspect {}: {err}",
            paths.relay_url_file.display()
        )),
    }
}

#[derive(Debug, Default, Clone)]
pub struct AlmaDiscoveredMeta {
    pub paired: Option<bool>,
    pub relay_url: Option<String>,
    pub clients: Vec<AlmaClientDevice>,
    pub any_client_connected: bool,
}

impl AlmaDiscoveredMeta {
    /// Merge `other` into `self` where `other` represents the same observation tier.
    fn merge_same_tier(&mut self, other: Self) {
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

/// Combine cached disk pairings with authoritative live observations.
/// Live unpair (`paired == Some(false)`) and live disconnection always override stale disk state.
pub fn merge_live_over_disk(
    disk: AlmaDiscoveredMeta,
    live: AlmaDiscoveredMeta,
) -> AlmaDiscoveredMeta {
    let paired = live.paired.or(disk.paired);
    let relay_url = live.relay_url.or(disk.relay_url);
    if paired == Some(false) {
        return AlmaDiscoveredMeta {
            paired: Some(false),
            relay_url,
            clients: Vec::new(),
            any_client_connected: false,
        };
    }

    // Live observations provide authoritative `connected` status; disk entries
    // contribute only saved (idle) pairings not already reported live.
    let mut clients = live.clients;
    for mut saved in disk.clients {
        saved.connected = false;
        if !clients
            .iter()
            .any(|c| c.host == saved.host && c.name.eq_ignore_ascii_case(&saved.name))
        {
            clients.push(saved);
        }
    }
    let any_client_connected =
        live.any_client_connected || clients.iter().any(|c| c.connected);
    AlmaDiscoveredMeta {
        paired,
        relay_url,
        clients,
        any_client_connected,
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
    if lower.contains("ios")
        || lower.contains("iphone")
        || lower.contains("ipad")
        || name_l.contains("iphone")
        || name_l.contains("ipad")
    {
        "ios".to_string()
    } else if lower.contains("android") || name_l.contains("android") {
        "android".to_string()
    } else if lower.contains("mac")
        || lower.contains("linux")
        || lower.contains("win")
        || lower.contains("desktop")
    {
        "desktop".to_string()
    } else if lower.contains("web") || lower.contains("browser") {
        "web".to_string()
    } else {
        "unknown".to_string()
    }
}

fn parse_device_object(
    obj: &serde_json::Map<String, Value>,
    default_host: &str,
) -> Option<AlmaClientDevice> {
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
            obj.get("status").and_then(Value::as_str).map(|s| {
                matches!(
                    s.to_ascii_lowercase().as_str(),
                    "connected" | "online" | "active"
                )
            })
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
    if !out.clients.is_empty() && out.paired.is_none() {
        out.paired = Some(true);
    }
    if out.paired != Some(false) && out.clients.iter().any(|c| c.connected) {
        out.any_client_connected = true;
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
                    && out.paired.is_none()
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
            for key in [
                "devices",
                "pairedDevices",
                "paired_devices",
                "clients",
                "phones",
                "connectedClients",
            ] {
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
        if lower.contains("not paired") || lower.contains("unpaired") || lower.contains("relay: off")
        {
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
                let connected = (lower.contains("connected")
                    || lower.contains("online")
                    || lower.contains("active"))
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

fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() || haystack.len() < needle.len() {
        return None;
    }
    haystack.windows(needle.len()).position(|w| w == needle)
}

/// Decode HTTP/1.1 chunked transfer framing strictly on raw bytes before UTF-8 conversion.
pub fn decode_http_chunked_bytes(raw: &[u8]) -> Option<Vec<u8>> {
    let mut out = Vec::new();
    let mut rest = raw;
    loop {
        let crlf = find_subslice(rest, b"\r\n")?;
        let len_line = std::str::from_utf8(&rest[..crlf]).ok()?;
        let hex_part = len_line.split(';').next().unwrap_or("").trim();
        let chunk_len = usize::from_str_radix(hex_part, 16).ok()?;
        rest = &rest[crlf + 2..];
        if chunk_len == 0 {
            // Require trailer/CRLF terminator after the zero chunk.
            if rest.starts_with(b"\r\n") || find_subslice(rest, b"\r\n\r\n").is_some() {
                return Some(out);
            }
            return None;
        }
        if chunk_len > MAX_HTTP_BODY_BYTES
            || out.len().checked_add(chunk_len)? > MAX_HTTP_BODY_BYTES
        {
            return None;
        }
        let chunk_end = chunk_len.checked_add(2)?;
        if rest.len() < chunk_end || &rest[chunk_len..chunk_end] != b"\r\n" {
            return None;
        }
        out.extend_from_slice(&rest[..chunk_len]);
        rest = &rest[chunk_end..];
    }
}

pub fn parse_http_response_bytes(raw: &[u8]) -> Option<(u16, String)> {
    let head_end = find_subslice(raw, b"\r\n\r\n")?;
    let head_bytes = &raw[..head_end];
    let body_raw = &raw[head_end + 4..];
    let head_str = std::str::from_utf8(head_bytes).ok()?;
    let mut lines = head_str.lines();
    let status = lines
        .next()?
        .split_whitespace()
        .nth(1)?
        .parse::<u16>()
        .ok()?;
    let mut is_chunked = false;
    let mut content_len: Option<usize> = None;
    for line in lines {
        if let Some((k, v)) = line.split_once(':') {
            let kl = k.trim().to_ascii_lowercase();
            let vl = v.trim();
            if kl == "transfer-encoding" && vl.to_ascii_lowercase().contains("chunked") {
                is_chunked = true;
            } else if kl == "content-length"
                && let Ok(n) = vl.parse::<usize>()
            {
                content_len = Some(n);
            }
        }
    }
    let body_bytes = if is_chunked {
        decode_http_chunked_bytes(body_raw)?
    } else if let Some(expected) = content_len {
        if body_raw.len() < expected {
            return None;
        }
        body_raw[..expected].to_vec()
    } else {
        body_raw.to_vec()
    };
    Some((status, String::from_utf8_lossy(&body_bytes).into_owned()))
}

pub fn http_get_local(port: u16, path: &str, timeout: Duration) -> Option<(u16, String)> {
    let deadline = Instant::now() + timeout;
    let addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), port);
    let mut stream = TcpStream::connect_timeout(&addr, timeout).ok()?;
    let rem = deadline.checked_duration_since(Instant::now())?;
    let _ = stream.set_write_timeout(Some(rem));
    let req = format!(
        "GET {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\nAccept: application/json\r\n\r\n"
    );
    stream.write_all(req.as_bytes()).ok()?;

    let mut raw = Vec::new();
    let mut tmp = [0u8; 4096];
    while raw.len() < MAX_HTTP_BODY_BYTES {
        let rem = deadline.checked_duration_since(Instant::now())?;
        if rem.is_zero() {
            return None;
        }
        let _ = stream.set_read_timeout(Some(rem));
        match stream.read(&mut tmp) {
            Ok(0) => break,
            Ok(n) => {
                let take = n.min(MAX_HTTP_BODY_BYTES - raw.len());
                raw.extend_from_slice(&tmp[..take]);
            }
            Err(_) => return None,
        }
    }
    parse_http_response_bytes(&raw)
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
            meta.merge_same_tier(extract_alma_metadata_from_json(&json, machine));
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
        for path in candidates.into_iter().take(16) {
            if let Some(text) = read_bounded_regular_file(&path, MAX_CONFIG_SCAN_BYTES)
                && let Ok(json) = serde_json::from_str::<Value>(&text)
            {
                let mut extracted = extract_alma_metadata_from_json(&json, machine);
                // Disk files only hold saved pairings, never live active sockets.
                extracted.any_client_connected = false;
                for c in &mut extracted.clients {
                    c.connected = false;
                }
                meta.merge_same_tier(extracted);
            }
        }
    }
    meta
}

fn data_dir_has_state_files(dir: &Path) -> bool {
    let Ok(entries) = fs::read_dir(dir) else {
        return false;
    };
    entries.filter_map(|e| e.ok()).next().is_some()
}

#[cfg(test)]
pub fn discover_relay_url(paths: &AlmaPaths) -> Option<String> {
    if let RelayConfigState::Configured(url) = inspect_operator_relay_config(paths) {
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

static DNS_WORKERS_IN_FLIGHT: AtomicUsize = AtomicUsize::new(0);
const MAX_CONCURRENT_DNS_WORKERS: usize = 2;

struct DnsWorkerGuard;

impl Drop for DnsWorkerGuard {
    fn drop(&mut self) {
        DNS_WORKERS_IN_FLIGHT.fetch_sub(1, Ordering::AcqRel);
    }
}

fn parse_getent_ahosts(output: &str, port: u16) -> Vec<SocketAddr> {
    let mut stream_ips: Vec<IpAddr> = Vec::new();
    let mut fallback_ips: Vec<IpAddr> = Vec::new();
    for line in output.lines() {
        let mut parts = line.split_whitespace();
        let Some(ip_tok) = parts.next() else {
            continue;
        };
        let Ok(ip) = ip_tok.parse::<IpAddr>() else {
            continue;
        };
        let kind = parts.next().unwrap_or("");
        if kind == "STREAM" {
            if !stream_ips.contains(&ip) {
                stream_ips.push(ip);
            }
        } else if !fallback_ips.contains(&ip) {
            fallback_ips.push(ip);
        }
    }
    let chosen = if !stream_ips.is_empty() {
        stream_ips
    } else {
        fallback_ips
    };
    chosen
        .into_iter()
        .take(4)
        .map(|ip| SocketAddr::new(ip, port))
        .collect()
}

fn resolve_host_addrs_bounded(host: &str, port: u16, budget: Duration) -> Vec<SocketAddr> {
    if let Ok(ip) = host.parse::<IpAddr>() {
        return vec![SocketAddr::new(ip, port)];
    }
    if which("getent").is_some() {
        return match run_capture_timeout("getent", &["ahosts", host], budget) {
            Some((0, out, _)) => parse_getent_ahosts(&out, port),
            _ => Vec::new(),
        };
    }
    let mut cur = DNS_WORKERS_IN_FLIGHT.load(Ordering::Acquire);
    loop {
        if cur >= MAX_CONCURRENT_DNS_WORKERS {
            return Vec::new();
        }
        match DNS_WORKERS_IN_FLIGHT.compare_exchange_weak(
            cur,
            cur + 1,
            Ordering::AcqRel,
            Ordering::Acquire,
        ) {
            Ok(_) => break,
            Err(next) => cur = next,
        }
    }
    let (tx, rx) = mpsc::channel();
    let host_owned = host.to_string();
    thread::spawn(move || {
        let _guard = DnsWorkerGuard;
        let resolved: Vec<SocketAddr> = (host_owned.as_str(), port)
            .to_socket_addrs()
            .map(|iter| iter.take(4).collect())
            .unwrap_or_default();
        let _ = tx.send(resolved);
    });
    rx.recv_timeout(budget).unwrap_or_default()
}

/// Probe TCP RTT to a relay URL within one shared wall-clock deadline (DNS + connect).
pub fn probe_alma_relay_rtt_ms(relay_url: &str) -> Option<f64> {
    let (host, port) = parse_relay_tcp_target(relay_url)?;
    let deadline = Instant::now() + RELAY_PROBE_TIMEOUT;
    let rem_dns = deadline.checked_duration_since(Instant::now())?;
    let addrs = resolve_host_addrs_bounded(&host, port, rem_dns);
    for addr in addrs {
        let rem = deadline.checked_duration_since(Instant::now())?;
        if rem.is_zero() {
            break;
        }
        if let Some(ms) = probe_tcp_addr_rtt_ms(addr, rem) {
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

/// Zero-subprocess, bounded-IO bootstrap Alma status for instant TUI first paint (<0.5 ms).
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
    let relay_url = match inspect_operator_relay_config(&paths) {
        RelayConfigState::Configured(u) => Some(u),
        _ => None,
    };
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
        paired: None,
        herdr_socket_present,
        linger: None,
        relay_url,
        rtt_ms: None,
        clients: Vec::new(),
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

    let disk_meta = discover_data_dir_metadata(&paths, machine);
    let mut live_meta = if health_ok {
        discover_local_api_metadata(port, machine)
    } else {
        AlmaDiscoveredMeta::default()
    };
    if live_probe
        && health_ok
        && (live_meta.paired.is_none() || live_meta.clients.is_empty())
        && sandbox_present
        && binary_present
    {
        let sandbox_str = paths.sandbox_bin.to_string_lossy().into_owned();
        if let Some((rc, out, _)) =
            run_capture_timeout(&sandbox_str, &["--", "status"], STATUS_CMD_TIMEOUT)
            && rc == 0
            && !out.trim().is_empty()
        {
            live_meta.merge_same_tier(parse_alma_status_output(&out, machine));
        }
    }

    let mut meta = merge_live_over_disk(disk_meta, live_meta);
    if !active || !health_ok {
        meta.any_client_connected = false;
        for c in &mut meta.clients {
            c.connected = false;
        }
    }
    if meta.paired.is_none() && health_ok && !data_dir_has_state_files(&paths.data_dir) {
        meta.paired = Some(false);
    }

    let op_relay_state = inspect_operator_relay_config(&paths);
    let file_relay = match &op_relay_state {
        RelayConfigState::Configured(u) => Some(u.clone()),
        _ => None,
    };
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
    if detail.is_none() {
        match op_relay_state {
            RelayConfigState::Invalid(reason) => {
                detail = Some(format!(
                    "invalid relay.url ({reason}); fix via `dotfiles network alma relay <url>` or `--clear`"
                ));
            }
            RelayConfigState::LegacyUntrusted(legacy) => {
                detail = Some(format!(
                    "legacy {} found; re-enter via `dotfiles network alma relay <url>` or `--clear`",
                    legacy.display()
                ));
            }
            _ => {}
        }
    }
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
    ensure_relay_url_file_for_edit_at(&paths)
}

pub fn ensure_relay_url_file_for_edit_at(paths: &AlmaPaths) -> Result<PathBuf> {
    ensure_private_dir(&paths.config_dir, &paths.home)?;
    match fs::symlink_metadata(&paths.relay_url_file) {
        Ok(meta) => {
            if meta.file_type().is_symlink() || !meta.is_file() {
                bail!(
                    "refusing non-regular file at {}",
                    paths.relay_url_file.display()
                );
            }
        }
        Err(_) => {
            atomic_write_private_file(
                &paths.config_dir,
                &paths.home,
                &paths.relay_url_file,
                b"# Cloudflare Workers alma-relay URL (one https:// URL, no trailing slash)\n\
                  # Example: https://relay.example.com\n",
            )?;
        }
    }
    Ok(paths.relay_url_file.clone())
}

pub fn write_relay_url_file(paths: &AlmaPaths, url: &str) -> Result<String> {
    if paths.relay_url_file.starts_with(&paths.data_dir)
        || paths.config_dir.starts_with(&paths.data_dir)
    {
        bail!(
            "refusing operator relay.url path {} inside sandbox-writable {}",
            paths.relay_url_file.display(),
            paths.data_dir.display()
        );
    }
    let valid = validate_relay_url(url)?;
    let line = format!("{valid}\n");
    atomic_write_private_file(
        &paths.config_dir,
        &paths.home,
        &paths.relay_url_file,
        line.as_bytes(),
    )?;
    remove_legacy_relay_files(paths)?;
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

const SENSITIVE_LONG_FLAGS: &[&str] = &[
    "--token",
    "--registration-key",
    "--password",
    "--secret",
    "--key",
];

const RESERVED_PAIR_LONG_FLAGS: &[&str] = &[
    "--relay",
    "--relay-url",
    "--token",
    "--registration-key",
    "--password",
    "--secret",
    "--key",
];

fn is_reserved_pair_extra_arg(arg: &str) -> bool {
    if RESERVED_PAIR_LONG_FLAGS
        .iter()
        .any(|f| arg == *f || arg.starts_with(&format!("{f}=")))
    {
        return true;
    }
    !arg.starts_with("--") && (arg.starts_with("-t") || arg.starts_with("-r"))
}

pub fn redact_cli_args(args: &[String]) -> String {
    let mut out = Vec::with_capacity(args.len());
    let mut redact_next = false;
    for arg in args {
        if redact_next {
            out.push("<redacted>".to_string());
            redact_next = false;
            continue;
        }
        if arg == "-t" || SENSITIVE_LONG_FLAGS.contains(&arg.as_str()) {
            out.push(arg.clone());
            redact_next = true;
        } else if let Some(flag) = SENSITIVE_LONG_FLAGS
            .iter()
            .find(|f| arg.starts_with(&format!("{f}=")))
        {
            out.push(format!("{flag}=<redacted>"));
        } else if arg.starts_with("-t=") {
            out.push("-t=<redacted>".to_string());
        } else if !arg.starts_with("--") && arg.starts_with("-t") && arg.len() > 2 {
            out.push("-t<redacted>".to_string());
        } else {
            out.push(arg.clone());
        }
    }
    out.join(" ")
}

pub fn help_advertises_long_flag(help_stdout: &str, flag: &str) -> bool {
    help_stdout
        .split(|c: char| {
            c.is_whitespace()
                || matches!(
                    c,
                    ',' | '[' | ']' | '(' | ')' | '<' | '>' | '|' | '=' | ':' | ';'
                )
        })
        .any(|tok| tok == flag)
}

fn probe_pair_relay_flag(sandbox_bin: &Path, server_bin: &Path) -> Option<&'static str> {
    let sandbox_str = sandbox_bin.to_string_lossy().into_owned();
    let server_str = server_bin.to_string_lossy().into_owned();
    let (rc, out, _err) = run_capture_timeout_env(
        &sandbox_str,
        &["--", "pair", "--help"],
        &[("ALMA_SERVER_BIN", &server_str)],
        PAIR_HELP_TIMEOUT,
    )?;
    if rc != 0 {
        return None;
    }
    if help_advertises_long_flag(&out, "--relay-url") {
        Some("--relay-url")
    } else if help_advertises_long_flag(&out, "--relay") {
        Some("--relay")
    } else {
        None
    }
}

fn run_sandboxed_alma_command(paths: &AlmaPaths, sub_args: &[String]) -> Result<i32> {
    if !is_executable_file(&paths.sandbox_bin) {
        bail!("~/.local/libexec/dotfiles/alma-server-sandbox is missing (run `dotfiles sync`)");
    }
    if !is_executable_file(&paths.server_bin) {
        bail!("alma-server is not installed yet (run `dotfiles fetch sync`)");
    }
    let safe_summary = redact_cli_args(sub_args);
    let status = Command::new(&paths.sandbox_bin)
        .arg("--")
        .args(sub_args)
        .env("ALMA_SERVER_BIN", &paths.server_bin)
        .env("ALMA_PORT", configured_port().to_string())
        .stdin(Stdio::inherit())
        .stdout(Stdio::inherit())
        .stderr(Stdio::inherit())
        .status()
        .with_context(|| format!("run {} {}", paths.sandbox_bin.display(), safe_summary))?;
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
                remove_file_if_present(&paths.relay_url_file)?;
                remove_legacy_relay_files(&paths)?;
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
            match inspect_operator_relay_config(&paths) {
                RelayConfigState::Configured(found) => {
                    u.print_ok("alma relay", Some(&found));
                    Ok(0)
                }
                RelayConfigState::Invalid(reason) => {
                    uerr.print_err_stderr(
                        &reason,
                        Some("fix via `dotfiles network alma relay <https://...>` or `--clear`"),
                    );
                    Ok(1)
                }
                RelayConfigState::LegacyUntrusted(legacy) => {
                    uerr.print_err_stderr(
                        &format!("legacy relay.url found at {}", legacy.display()),
                        Some("re-enter explicitly via `dotfiles network alma relay <https://...>` or `--clear`"),
                    );
                    Ok(1)
                }
                RelayConfigState::Absent => match discover_data_dir_metadata(&paths, "local").relay_url {
                    Some(found) => {
                        u.print_ok("alma relay", Some(&found));
                        Ok(0)
                    }
                    None => {
                        u.print_status_row(
                            "off",
                            "alma relay",
                            &u.dim("unconfigured (set via `dotfiles network alma relay https://...`)"),
                        );
                        Ok(0)
                    }
                },
            }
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
            if extra.iter().any(|a| is_reserved_pair_extra_arg(a)) {
                uerr.print_err_stderr(
                    "pass `--relay <url>` and `--token <key>` directly to `dotfiles network alma pair`, not as trailing extra arguments",
                    None,
                );
                return Ok(1);
            }
            let paths = AlmaPaths::from_env();
            let validated_explicit_relay = match relay {
                Some(raw) => match validate_relay_url(&raw) {
                    Ok(valid) => Some(valid),
                    Err(err) => {
                        uerr.print_err_stderr(&format!("{err:#}"), None);
                        return Ok(1);
                    }
                },
                None => None,
            };
            let effective_relay = if let Some(explicit) = validated_explicit_relay.clone() {
                Some(explicit)
            } else {
                match inspect_operator_relay_config(&paths) {
                    RelayConfigState::Configured(url) => Some(url),
                    RelayConfigState::Absent => None,
                    RelayConfigState::Invalid(reason) => {
                        uerr.print_err_stderr(
                            "refusing to pair with invalid or unreadable operator relay.url",
                            Some(&format!(
                                "{reason}; fix via `dotfiles network alma relay <https://...>` or `--clear`"
                            )),
                        );
                        return Ok(1);
                    }
                    RelayConfigState::LegacyUntrusted(legacy) => {
                        uerr.print_err_stderr(
                            "refusing to pair while legacy relay.url exists outside canonical ~/.config/dotfiles/alma",
                            Some(&format!(
                                "found {} from an older layout; re-confirm explicitly with `dotfiles network alma relay <https://...>`, `--relay <https://...>`, or `dotfiles network alma relay --clear`",
                                legacy.display()
                            )),
                        );
                        return Ok(1);
                    }
                }
            };

            let mut sub_args = vec!["pair".to_string()];
            if let Some(url) = &effective_relay {
                if let Some(flag) = probe_pair_relay_flag(&paths.sandbox_bin, &paths.server_bin) {
                    sub_args.push(flag.to_string());
                    sub_args.push(url.clone());
                } else {
                    uerr.print_err_stderr(
                        "refusing to run `alma-server pair` without honoring configured custom relay URL",
                        Some(&format!(
                            "installed `alma-server pair --help` does not advertise --relay/--relay-url for {url}; configure the relay first in http://127.0.0.1:{} (Settings -> Remote Access) or pass `--clear` if switching to relay.alma.now",
                            configured_port()
                        )),
                    );
                    return Ok(1);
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
                Ok(code) => {
                    if code == 0
                        && let Some(explicit_url) = &validated_explicit_relay
                        && let Err(err) = write_relay_url_file(&paths, explicit_url)
                    {
                        uerr.print_err_stderr(
                            &format!("pairing succeeded, but failed to persist relay.url: {err:#}"),
                            None,
                        );
                        return Ok(1);
                    }
                    Ok(code)
                }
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
        assert_eq!(
            redact_cli_args(&[
                "pair".to_string(),
                "--relay".to_string(),
                "https://relay.example.com".to_string(),
                "--token".to_string(),
                "super-secret".to_string(),
                "--token=also-secret".to_string(),
                "-t".to_string(),
                "short-secret".to_string(),
                "-t=eq-secret".to_string(),
                "-tattached-secret".to_string(),
                "--password=pw-secret".to_string(),
                "--secret".to_string(),
                "sec-val".to_string(),
            ]),
            "pair --relay https://relay.example.com --token <redacted> --token=<redacted> -t <redacted> -t=<redacted> -t<redacted> --password=<redacted> --secret <redacted>"
        );
        for bad in [
            "-t",
            "-t=secret",
            "-tsecret",
            "-r",
            "-r=https://x.example",
            "-rhttps://x.example",
            "--relay",
            "--relay-url=https://x.example",
            "--token",
            "--password=abc",
            "--secret",
            "--registration-key=xyz",
            "--key",
        ] {
            assert!(is_reserved_pair_extra_arg(bad), "{bad} must be rejected");
        }
        assert!(!is_reserved_pair_extra_arg("--verbose"));
        assert!(!is_reserved_pair_extra_arg("--timeout"));
    }

    #[test]
    fn relay_url_writes_atomically_and_never_follows_symlinks() {
        let base =
            std::env::temp_dir().join(format!("dotfiles-alma-symlink-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(&base).unwrap();
        let paths = AlmaPaths::from_home(&base);
        assert!(
            paths
                .relay_url_file
                .ends_with(".config/dotfiles/alma/relay.url")
        );
        assert!(
            paths
                .server_bin
                .ends_with(".local/opt/dotfiles/alma-server/current/bin/alma-server")
        );

        let victim = base.join("victim.txt");
        fs::write(&victim, "KEEP_ME\n").unwrap();
        fs::create_dir_all(&paths.config_dir).unwrap();
        symlink(&victim, &paths.relay_url_file).unwrap();

        // Editor prep refuses a symlinked relay.url.
        assert!(ensure_relay_url_file_for_edit_at(&paths).is_err());
        // Atomic write replaces the symlink itself without modifying victim.txt.
        let saved = write_relay_url_file(&paths, "https://relay.example.net/").unwrap();
        assert_eq!(saved, "https://relay.example.net");
        assert_eq!(fs::read_to_string(&victim).unwrap(), "KEEP_ME\n");
        assert!(!fs::symlink_metadata(&paths.relay_url_file).unwrap().file_type().is_symlink());
        assert_eq!(
            discover_relay_url(&paths).as_deref(),
            Some("https://relay.example.net")
        );

        assert!(!read_persisted_enabled(&paths, "laptop"));
        write_persisted_enabled(&paths, true).unwrap();
        assert!(read_persisted_enabled(&paths, "laptop"));
        write_persisted_enabled(&paths, false).unwrap();
        assert!(!read_persisted_enabled(&paths, "workstation"));

        sync_wants_symlink(&paths, true).unwrap();
        assert!(paths.wants_link.is_symlink());
        sync_wants_symlink(&paths, false).unwrap();
        assert!(fs::symlink_metadata(&paths.wants_link).is_err());

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn decodes_multibyte_utf8_split_across_http_chunks_without_panicking() {
        let json_body = "{\"paired\":true,\"devices\":[{\"name\":\"测试的 iPhone\",\"platform\":\"ios\",\"connected\":true}]}";
        let bytes = json_body.as_bytes();
        // Split right inside the 3-byte UTF-8 sequence of '测'.
        let split_at = json_body.find('测').unwrap() + 1;
        let part1 = &bytes[..split_at];
        let part2 = &bytes[split_at..];
        let mut resp = Vec::new();
        resp.extend_from_slice(
            b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n",
        );
        resp.extend_from_slice(format!("{:x}\r\n", part1.len()).as_bytes());
        resp.extend_from_slice(part1);
        resp.extend_from_slice(b"\r\n");
        resp.extend_from_slice(format!("{:x}\r\n", part2.len()).as_bytes());
        resp.extend_from_slice(part2);
        resp.extend_from_slice(b"\r\n0\r\n\r\n");

        let (status, decoded) = parse_http_response_bytes(&resp).expect("valid chunked response");
        assert_eq!(status, 200);
        assert_eq!(decoded, json_body);

        // Truncated chunked body must be rejected cleanly.
        assert!(parse_http_response_bytes(&resp[..resp.len() - 5]).is_none());
    }

    #[test]
    fn live_disconnect_and_unpair_override_stale_disk_cache() {
        let disk = AlmaDiscoveredMeta {
            paired: Some(true),
            relay_url: Some("https://relay.example.com".to_string()),
            clients: vec![AlmaClientDevice {
                name: "Demo iPhone".to_string(),
                platform: "ios".to_string(),
                connected: true,
                transport: Some("relay".to_string()),
                host: Some("workstation".to_string()),
            }],
            any_client_connected: true,
        };
        let live_disconnected = AlmaDiscoveredMeta {
            paired: Some(true),
            relay_url: None,
            clients: vec![AlmaClientDevice {
                name: "Demo iPhone".to_string(),
                platform: "ios".to_string(),
                connected: false,
                transport: Some("relay".to_string()),
                host: Some("workstation".to_string()),
            }],
            any_client_connected: false,
        };
        let merged = merge_live_over_disk(disk.clone(), live_disconnected);
        assert_eq!(merged.paired, Some(true));
        assert!(!merged.any_client_connected);
        assert!(!merged.clients[0].connected);
        assert_eq!(
            derive_alma_state(true, true, "active", true, true, merged.paired, merged.any_client_connected).0,
            "standby"
        );

        let live_unpaired = AlmaDiscoveredMeta {
            paired: Some(false),
            relay_url: None,
            clients: Vec::new(),
            any_client_connected: false,
        };
        let merged_unpaired = merge_live_over_disk(disk, live_unpaired);
        assert_eq!(merged_unpaired.paired, Some(false));
        assert!(merged_unpaired.clients.is_empty());
        assert_eq!(
            derive_alma_state(true, true, "active", true, true, merged_unpaired.paired, false).0,
            "unpaired"
        );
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

    #[test]
    fn chunked_decoder_rejects_huge_overflowing_chunk_lengths_without_panicking() {
        let huge = b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\nffffffffffffffff\r\nabc\r\n0\r\n\r\n";
        assert!(parse_http_response_bytes(huge).is_none());
        let near_max = b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\nfffffffffffffffe\r\nabc\r\n0\r\n\r\n";
        assert!(parse_http_response_bytes(near_max).is_none());
        let over_cap = b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n100000\r\nabc\r\n0\r\n\r\n";
        assert!(parse_http_response_bytes(over_cap).is_none());
    }

    #[test]
    fn operator_relay_config_distinguishes_absent_configured_invalid_and_legacy() {
        let base = std::env::temp_dir().join(format!(
            "dotfiles-alma-relay-state-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(&base).unwrap();
        let paths = AlmaPaths::from_home(&base);
        // Canonical path is always ~/.config/dotfiles/alma/relay.url.
        assert_eq!(paths.config_dir, base.join(".config/dotfiles/alma"));
        assert_eq!(paths.relay_url_file, base.join(".config/dotfiles/alma/relay.url"));
        assert_eq!(inspect_operator_relay_config(&paths), RelayConfigState::Absent);

        // Legacy file in data_dir without new operator file => LegacyUntrusted.
        fs::create_dir_all(&paths.data_dir).unwrap();
        fs::write(&paths.legacy_relay_url_file, "https://legacy.example.com\n").unwrap();
        assert_eq!(
            inspect_operator_relay_config(&paths),
            RelayConfigState::LegacyUntrusted(paths.legacy_relay_url_file.clone())
        );

        // Writing operator file removes legacy file and yields Configured.
        write_relay_url_file(&paths, "https://relay.example.com/").unwrap();
        assert!(!paths.legacy_relay_url_file.exists());
        assert_eq!(
            inspect_operator_relay_config(&paths),
            RelayConfigState::Configured("https://relay.example.com".to_string())
        );

        // Malformed URL in operator file => Invalid (never silently Absent).
        fs::write(&paths.relay_url_file, "ftp://bad.example.com\n").unwrap();
        assert!(matches!(
            inspect_operator_relay_config(&paths),
            RelayConfigState::Invalid(_)
        ));
        fs::remove_file(&paths.relay_url_file).unwrap();

        // Non-default XDG_CONFIG_HOME legacy file => LegacyUntrusted, removed on write.
        let custom_xdg = base.join("custom-xdg");
        let xdg_paths = AlmaPaths::from_home_with_xdg(&base, Some(&custom_xdg));
        let xdg_legacy = xdg_paths
            .xdg_legacy_relay_url_file
            .clone()
            .expect("custom XDG legacy path");
        fs::create_dir_all(xdg_legacy.parent().unwrap()).unwrap();
        fs::write(&xdg_legacy, "https://xdg-legacy.example.com\n").unwrap();
        assert_eq!(
            inspect_operator_relay_config(&xdg_paths),
            RelayConfigState::LegacyUntrusted(xdg_legacy.clone())
        );
        write_relay_url_file(&xdg_paths, "https://canonical.example.com").unwrap();
        assert!(!xdg_legacy.exists());
        assert_eq!(
            inspect_operator_relay_config(&xdg_paths),
            RelayConfigState::Configured("https://canonical.example.com".to_string())
        );

        // Symlinked XDG_CONFIG_HOME pointing to canonical ~/.config must never delete
        // the newly written canonical relay.url or classify it as LegacyUntrusted.
        let alias_xdg = base.join("xdg-config-alias");
        symlink(base.join(".config"), &alias_xdg).unwrap();
        let alias_paths = AlmaPaths::from_home_with_xdg(&base, Some(&alias_xdg));
        assert!(alias_paths.xdg_legacy_relay_url_file.is_none());
        write_relay_url_file(&alias_paths, "https://alias.example.com/").unwrap();
        assert!(alias_paths.relay_url_file.is_file());
        assert_eq!(
            inspect_operator_relay_config(&alias_paths),
            RelayConfigState::Configured("https://alias.example.com".to_string())
        );
        // Comment-only canonical file under XDG alias must report Absent, not LegacyUntrusted.
        fs::write(&alias_paths.relay_url_file, "# comment only\n").unwrap();
        assert_eq!(
            inspect_operator_relay_config(&alias_paths),
            RelayConfigState::Absent
        );
        // Even if an AlmaPaths struct somehow carried the alias path directly, cleanup still skips it.
        let mut forced_alias_paths = alias_paths.clone();
        forced_alias_paths.xdg_legacy_relay_url_file =
            Some(alias_xdg.join("dotfiles/alma/relay.url"));
        write_relay_url_file(&forced_alias_paths, "https://alias2.example.com/").unwrap();
        assert!(forced_alias_paths.relay_url_file.is_file());
        assert_eq!(
            inspect_operator_relay_config(&forced_alias_paths),
            RelayConfigState::Configured("https://alias2.example.com".to_string())
        );

        // Hard-linked legacy XDG entry in a distinct directory is a separate directory entry:
        // AlmaPaths must retain it so cleanup / `--clear` unlinks both entries completely.
        fs::hard_link(&forced_alias_paths.relay_url_file, &xdg_legacy).unwrap();
        let hardlink_paths = AlmaPaths::from_home_with_xdg(&base, Some(&custom_xdg));
        assert_eq!(hardlink_paths.xdg_legacy_relay_url_file.as_deref(), Some(xdg_legacy.as_path()));
        remove_legacy_relay_files(&hardlink_paths).unwrap();
        assert!(!xdg_legacy.exists());
        assert!(hardlink_paths.relay_url_file.is_file());
        remove_file_if_present(&hardlink_paths.relay_url_file).unwrap();
        assert_eq!(
            inspect_operator_relay_config(&hardlink_paths),
            RelayConfigState::Absent
        );

        // Non-NotFound legacy stat error (ENOTDIR via regular file as parent) => Invalid.
        fs::remove_dir_all(&xdg_paths.data_dir).unwrap();
        fs::write(&xdg_paths.data_dir, "not-a-directory\n").unwrap();
        assert!(matches!(
            inspect_operator_relay_config(&xdg_paths),
            RelayConfigState::Invalid(_)
        ));

        // Strict help option tokenizer matches advertised flags and rejects partial prefixes.
        assert!(help_advertises_long_flag(
            "Usage: alma-server pair [--relay <url>] [--token <key>]",
            "--relay"
        ));
        assert!(help_advertises_long_flag(
            "  -r, --relay-url=<URL>  Custom relay",
            "--relay-url"
        ));
        assert!(!help_advertises_long_flag(
            "  --relay-timeout <SEC>",
            "--relay"
        ));
        assert!(!help_advertises_long_flag(
            "  -r, --relay-url <URL>",
            "--relay"
        ));

        let _ = fs::remove_dir_all(&base);
    }
}
