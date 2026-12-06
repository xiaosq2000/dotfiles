use crate::doctor::{home_dir, load_chezmoi_data, which, xdg_state_home};
use crate::host::unit_is_active;
use crate::ui::Ui;
use anyhow::{Context, Result, bail};
use clap::Subcommand;
use serde::Serialize;
use serde_json::Value;
use std::env;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::net::{IpAddr, Ipv4Addr, SocketAddr, TcpStream, ToSocketAddrs};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

pub const ALMA_UNIT: &str = "alma-server.service";
pub const ALMA_DISPLAY_NAME: &str = "Alma Relay";
pub const ALMA_DEFAULT_PORT: u16 = 23001;

const LOCAL_PROBE_TIMEOUT: Duration = Duration::from_millis(120);
const RELAY_PROBE_TIMEOUT: Duration = Duration::from_millis(1200);
const MAX_CONFIG_SCAN_BYTES: u64 = 256 * 1024;

#[derive(Subcommand, Debug)]
pub enum AlmaAction {
    /// Show Alma mobile relay service status, sandbox, Herdr socket, and relay RTT (default)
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
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct AlmaStatusReport {
    pub configured: bool,
    /// `"on"`, `"starting"`, `"degraded"`, `"uninstalled"`, or `"off"`
    pub state: String,
    pub active: bool,
    pub enabled: bool,
    pub service_state: String,
    pub unit_present: bool,
    pub sandbox_present: bool,
    pub binary_present: bool,
    pub port: u16,
    pub local_listening: bool,
    pub herdr_socket_present: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub relay_url: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rtt_ms: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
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
        Self {
            enabled_file: state_dir.join("enabled"),
            relay_url_file: data_dir.join("relay.url"),
            unit_file: user_systemd.join(ALMA_UNIT),
            wants_link: user_systemd.join("default.target.wants").join(ALMA_UNIT),
            sandbox_bin: home.join(".local/libexec/dotfiles/alma-server-sandbox"),
            server_bin: home.join(".local/opt/dotfiles/bin/alma-server"),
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
                bail!("refusing to overwrite directory {}", paths.wants_link.display());
            }
            fs::remove_file(&paths.wants_link)
                .with_context(|| format!("replace {}", paths.wants_link.display()))?;
        }
        symlink(format!("../{ALMA_UNIT}"), &paths.wants_link)
            .with_context(|| format!("symlink {}", paths.wants_link.display()))?;
    } else if let Ok(meta) = fs::symlink_metadata(&paths.wants_link) {
        if meta.is_dir() && !meta.file_type().is_symlink() {
            bail!("refusing to remove directory {}", paths.wants_link.display());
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

fn find_relay_url_in_json(val: &Value) -> Option<String> {
    match val {
        Value::Object(map) => {
            for key in ["relayUrl", "relay_url", "selfHostedRelayUrl", "customRelayUrl"] {
                if let Some(Value::String(s)) = map.get(key)
                    && let Ok(valid) = validate_relay_url(s)
                {
                    return Some(valid);
                }
            }
            for child in map.values() {
                if let Some(found) = find_relay_url_in_json(child) {
                    return Some(found);
                }
            }
            None
        }
        Value::Array(arr) => arr.iter().find_map(find_relay_url_in_json),
        _ => None,
    }
}

pub fn discover_relay_url(paths: &AlmaPaths) -> Option<String> {
    if let Ok(raw) = fs::read_to_string(&paths.relay_url_file)
        && let Some(url) = parse_relay_url_file(&raw)
    {
        return Some(url);
    }
    if let Ok(entries) = fs::read_dir(&paths.data_dir) {
        let mut candidates: Vec<PathBuf> = entries
            .filter_map(|e| e.ok().map(|ent| ent.path()))
            .filter(|p| p.extension().and_then(|e| e.to_str()) == Some("json"))
            .collect();
        candidates.sort();
        for path in candidates {
            let Ok(meta) = fs::metadata(&path) else {
                continue;
            };
            if !meta.is_file() || meta.len() > MAX_CONFIG_SCAN_BYTES {
                continue;
            }
            if let Ok(text) = fs::read_to_string(&path)
                && let Ok(json) = serde_json::from_str::<Value>(&text)
                && let Some(url) = find_relay_url_in_json(&json)
            {
                return Some(url);
            }
        }
    }
    None
}

pub fn probe_tcp_addr_rtt_ms(addr: SocketAddr, timeout: Duration) -> Option<f64> {
    let start = Instant::now();
    TcpStream::connect_timeout(&addr, timeout)
        .ok()
        .map(|_| start.elapsed().as_secs_f64() * 1000.0)
}

pub fn probe_local_port(port: u16) -> bool {
    let addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), port);
    TcpStream::connect_timeout(&addr, LOCAL_PROBE_TIMEOUT).is_ok()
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
) -> (&'static str, Option<String>) {
    if !binary_present {
        return (
            "uninstalled",
            Some("alma-server not installed (run `dotfiles fetch sync`)".to_string()),
        );
    }
    if active && local_listening {
        return ("on", None);
    }
    if active || matches!(service_state, "activating" | "reloading") {
        return (
            "starting",
            Some(format!("unit {service_state}, waiting for 127.0.0.1 listener")),
        );
    }
    if service_state == "failed" {
        return (
            "degraded",
            Some("alma-server.service failed (check `journalctl --user -u alma-server.service`)".to_string()),
        );
    }
    ("off", None)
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
    let relay_url = discover_relay_url(&paths);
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

    Some(AlmaStatusReport {
        configured: true,
        state,
        active: false,
        enabled,
        service_state: "checking".to_string(),
        unit_present,
        sandbox_present,
        binary_present,
        port: configured_port(),
        local_listening: false,
        herdr_socket_present,
        relay_url,
        rtt_ms: None,
        detail,
    })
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
    let port = configured_port();
    let (active, service_state) = unit_is_active(ALMA_UNIT, true);
    let local_listening = if active || service_state == "activating" {
        probe_local_port(port)
    } else {
        false
    };
    let relay_url = discover_relay_url(&paths);
    let (state_str, mut detail) =
        derive_alma_state(binary_present, active, &service_state, local_listening);
    if !unit_present && detail.is_none() {
        detail = Some("~/.config/systemd/user/alma-server.service missing (run `dotfiles sync`)".to_string());
    } else if !sandbox_present && detail.is_none() {
        detail = Some("~/.local/libexec/dotfiles/alma-server-sandbox missing (run `dotfiles sync`)".to_string());
    }
    let rtt_ms = if live_probe && active {
        relay_url.as_deref().and_then(probe_alma_relay_rtt_ms)
    } else {
        None
    };

    Some(AlmaStatusReport {
        configured: true,
        state: state_str.to_string(),
        active,
        enabled,
        service_state,
        unit_present,
        sandbox_present,
        binary_present,
        port,
        local_listening,
        herdr_socket_present,
        relay_url,
        rtt_ms,
        detail,
    })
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
                "starting" => ("warn", u.yellow("starting")),
                "degraded" => ("warn", u.yellow("degraded")),
                "uninstalled" => ("off", u.dim("not synced")),
                _ => ("off", u.dim("off")),
            };
            let mut parts = vec![
                styled,
                u.dim(&format!("127.0.0.1:{}", rep.port)),
                u.dim(if rep.herdr_socket_present {
                    "herdr.sock"
                } else {
                    "no herdr.sock"
                }),
            ];
            if let Some(url) = &rep.relay_url {
                parts.push(u.dim(url));
            }
            if let Some(ms) = rep.rtt_ms {
                parts.push(u.green(&crate::network::format_ms(ms)));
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
    }

    #[test]
    fn machine_defaults_and_persisted_state_work_in_temp_home() {
        assert!(default_enabled_for_machine("workstation"));
        assert!(!default_enabled_for_machine("laptop"));
        assert!(!default_enabled_for_machine("vps"));

        let base = std::env::temp_dir().join(format!("dotfiles-alma-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(&base).unwrap();
        let paths = AlmaPaths::from_home(&base);

        assert!(!read_persisted_enabled(&paths, "laptop"));
        write_persisted_enabled(&paths, true).unwrap();
        assert!(read_persisted_enabled(&paths, "laptop"));
        write_persisted_enabled(&paths, false).unwrap();
        assert!(!read_persisted_enabled(&paths, "workstation"));

        let saved = write_relay_url_file(&paths, "https://relay.example.net/").unwrap();
        assert_eq!(saved, "https://relay.example.net");
        assert_eq!(discover_relay_url(&paths).as_deref(), Some("https://relay.example.net"));

        sync_wants_symlink(&paths, true).unwrap();
        assert!(paths.wants_link.is_symlink());
        sync_wants_symlink(&paths, false).unwrap();
        assert!(fs::symlink_metadata(&paths.wants_link).is_err());

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn probes_ephemeral_tcp_listener_and_derives_states() {
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let addr = listener.local_addr().unwrap();
        assert!(probe_local_port(addr.port()));
        assert!(probe_tcp_addr_rtt_ms(addr, LOCAL_PROBE_TIMEOUT).is_some());
        drop(listener);

        assert_eq!(derive_alma_state(false, false, "inactive", false).0, "uninstalled");
        assert_eq!(derive_alma_state(true, true, "active", true).0, "on");
        assert_eq!(derive_alma_state(true, true, "active", false).0, "starting");
        assert_eq!(derive_alma_state(true, false, "failed", false).0, "degraded");
        assert_eq!(derive_alma_state(true, false, "inactive", false).0, "off");
    }
}
