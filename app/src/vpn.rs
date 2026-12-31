use crate::infra::{
    active_machine_name, deployed_context, deployed_context_strict, home_dir, which,
    xdg_data_home, xdg_state_home,
};
use crate::process::{run_capture, run_probe};
use crate::model::VpnProfileSpec;
use crate::ui::Ui;
use anyhow::Result;
use clap::Subcommand;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::env;
use std::fmt;
use std::fs::{self, File, OpenOptions};
use std::io::{self, IsTerminal, Read, Write};
use std::net::{IpAddr, SocketAddr, TcpStream, ToSocketAddrs, UdpSocket};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

pub const VPN_TEMPLATE_UNIT: &str = "vpn@.service";
pub const OPENCONNECT_NM_PROBES: &[&str] = &[
    "/usr/lib/NetworkManager/VPN/nm-openconnect-service.name",
    "/usr/libexec/nm-openconnect-service",
    "/usr/lib/NetworkManager/nm-openconnect-service",
];

const BROWSERS: &[&str] = &[
    "google-chrome",
    "google-chrome-stable",
    "chromium",
    "chromium-browser",
];

const INTERACTIVE_LOGIN_TIMEOUT: Duration = Duration::from_secs(300);
const HEADLESS_INITIAL_TIMEOUT: Duration = Duration::from_secs(15);
const HEADLESS_FG_TOTAL_TIMEOUT: Duration = Duration::from_secs(30);
const HEADLESS_BG_TOTAL_TIMEOUT: Duration = Duration::from_secs(45);
const DEFAULT_HEADLESS_FG_MFA_GRACE: Duration = Duration::from_secs(6);
const DEFAULT_HEADLESS_BG_MFA_GRACE: Duration = Duration::from_secs(15);
const BROWSER_CALL_TIMEOUT: Duration = Duration::from_secs(30);
const PAGE_CALL_TIMEOUT: Duration = Duration::from_secs(5);
const POLL_INTERVAL: Duration = Duration::from_millis(300);
const WAIT_RETRY_BASE: Duration = Duration::from_secs(5);
const WAIT_RETRY_JITTER_MAX: Duration = Duration::from_secs(2);

// Fast closed-loop probing detects silent tunnel stalls within ~3s and watches
// `/proc/net/udp` for silent UDP ESP -> TLS fallback so idle tunnels recover cleanly.
const SUPERVISE_TICK: Duration = Duration::from_secs(2);
const PROBE_INTERVAL: Duration = Duration::from_secs(10);
const PROBE_TIMEOUT: Duration = Duration::from_millis(1500);
const FAST_RETRY_DELAY: Duration = Duration::from_millis(250);
const FAST_CONFIRM_ATTEMPTS: u32 = 2;
const ENSURE_FRESH_SECS: u64 = 15;
const ESP_DEGRADED_RECOVER_SECS: u64 = 30;
const RUNTIME_FRESH_SECS: u64 = 120;

static STOP_REQUESTED: AtomicBool = AtomicBool::new(false);

unsafe extern "C" fn handle_stop_signal(_sig: libc::c_int) {
    STOP_REQUESTED.store(true, Ordering::Relaxed);
}

fn install_signal_handlers() {
    STOP_REQUESTED.store(false, Ordering::Relaxed);
    let handler = handle_stop_signal as *const () as libc::sighandler_t;
    // SAFETY: `handle_stop_signal` only stores to an `AtomicBool`, which is async-signal-safe.
    unsafe {
        libc::signal(libc::SIGTERM, handler);
        libc::signal(libc::SIGINT, handler);
    }
}

pub fn vpn_unit_name(id: &str) -> String {
    format!("vpn@{id}.service")
}

#[derive(Subcommand, Debug)]
pub enum VpnAction {
    /// Show status, address, and verified probe RTT of configured campus VPNs (default)
    Status {
        /// Emit machine-readable JSON
        #[arg(long)]
        json: bool,
        /// Optional VPN profile id
        target: Option<String>,
    },
    /// Authenticate (headless first, `--app` window only if MFA prompts) and start supervisor
    On {
        /// Optional VPN profile id (defaults when one profile is configured)
        target: Option<String>,
        /// Force TLS-only TCP transport (`disable_udp=yes`) instead of UDP ESP
        #[arg(long)]
        tcp: bool,
        /// Keep retrying while the portal reports gateway concurrent session limit (`max-sessions`)
        #[arg(long)]
        wait: bool,
    },
    /// Stop supervisor and disconnect tunnel (logs out gateway session)
    Off {
        /// Optional VPN profile id (all configured profiles when omitted)
        target: Option<String>,
    },
    /// Toggle campus VPN on or off
    Toggle {
        /// Optional VPN profile id
        target: Option<String>,
    },
    /// Store campus sign-in in the login keyring (interactive TTY or imported from `rbw`)
    Remember {
        /// Optional VPN profile id
        target: Option<String>,
        /// Import username and password from a Bitwarden (`rbw`) entry instead of prompting
        #[arg(long, value_name = "ITEM")]
        rbw: Option<String>,
    },
    /// Stop supervisor and delete NetworkManager profile, browser profile, and stored sign-in
    Forget {
        /// Optional VPN profile id
        target: Option<String>,
    },
    /// Show recent supervisor and OpenConnect journal lines
    Logs {
        /// Optional VPN profile id
        target: Option<String>,
        /// Number of recent journal lines to print
        #[arg(short = 'n', long, default_value_t = 30)]
        lines: usize,
    },
    /// On-demand SSH helper: connect silently when interactive and campus probe is unreachable
    #[command(hide = true)]
    Ensure {
        /// VPN profile id
        target: Option<String>,
        /// Direct `host:port` probe checked before bringing up the VPN
        #[arg(long)]
        probe: Option<String>,
    },
    /// Internal supervisor loop invoked by `vpn@<id>.service`
    #[command(hide = true)]
    Supervise {
        /// VPN profile id
        target: String,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct VpnEntry {
    pub id: String,
    pub name: String,
    pub provider: String,
    pub portal: String,
    pub unit: String,
    /// `"on"`, `"standby"`, `"needs-auth"`, `"stalled"`, `"connecting"`, or `"off"`
    pub state: String,
    pub nm_state: Option<String>,
    pub service_state: String,
    pub address: Option<String>,
    pub rtt_ms: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub transport: Option<String>,
    pub credentials_hint: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct VpnStatusReport {
    pub template_present: bool,
    pub openconnect_plugin: bool,
    pub browser: Option<String>,
    pub entries: Vec<VpnEntry>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct VpnRuntimeFile {
    #[serde(default)]
    connection_name: Option<String>,
    #[serde(default)]
    pub phase: String,
    #[serde(default)]
    pub rtt_ms: Option<u64>,
    #[serde(default)]
    pub updated_epoch: u64,
    #[serde(default)]
    pub last_verified_epoch: Option<u64>,
    #[serde(default)]
    pub credentials_stored: Option<bool>,
    #[serde(default)]
    pub detail: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VpnProviderKind {
    IvantiPulse,
    IvantiNc,
    GlobalProtect,
}

impl VpnProviderKind {
    pub fn parse(raw: &str) -> Result<Self, VpnError> {
        match raw.trim() {
            "ivanti-pulse" | "pulse" => Ok(Self::IvantiPulse),
            "ivanti-nc" | "nc" | "" => Ok(Self::IvantiNc),
            "globalprotect" | "gp" => Ok(Self::GlobalProtect),
            other => Err(VpnError::Message(format!(
                "unknown VPN provider '{other}' (expected 'ivanti-pulse', 'ivanti-nc', or 'globalprotect')"
            ))),
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::IvantiPulse => "ivanti-pulse",
            Self::IvantiNc => "ivanti-nc",
            Self::GlobalProtect => "globalprotect",
        }
    }

    pub fn uses_ivanti_esp(self) -> bool {
        matches!(self, Self::IvantiPulse | Self::IvantiNc)
    }

    pub fn nm_protocol(self) -> &'static str {
        match self {
            Self::IvantiPulse => "pulse",
            Self::IvantiNc => "nc",
            Self::GlobalProtect => "gp",
        }
    }

    /// Format the `vpn.secrets.cookie` value passed to `nm-openconnect-service`.
    /// OpenConnect's `pulse` protocol sends `vpninfo->cookie` verbatim inside EAP
    /// AVP `0xd53` and prepends `DSID=` internally; `nc` expects `DSID=<val>`.
    pub fn format_nm_cookie_secret(self, dsid: &str) -> String {
        match self {
            Self::IvantiPulse => dsid.to_string(),
            Self::IvantiNc | Self::GlobalProtect => format!("DSID={dsid}"),
        }
    }
}

#[derive(Debug, Clone)]
pub struct ResolvedVpnProfile {
    pub id: String,
    pub name: String,
    pub provider: VpnProviderKind,
    pub portal: String,
    pub campus_ssh_host: String,
    pub campus_probe_endpoint: String,
    pub allow_stored_credentials: bool,
}

#[derive(Debug)]
pub enum VpnError {
    Message(String),
    NeedsAuth(String),
    BrowserClosed,
}

impl fmt::Display for VpnError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Message(s) | Self::NeedsAuth(s) => write!(f, "{s}"),
            Self::BrowserClosed => write!(f, "the login window closed before sign-in finished"),
        }
    }
}

impl std::error::Error for VpnError {}

fn first_line(text: &str) -> &str {
    text.trim()
        .lines()
        .next()
        .filter(|l| !l.is_empty())
        .unwrap_or("no details")
}

fn now_epoch() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

// --- URL & domain validation -----------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedUrl {
    pub scheme: String,
    pub host: String,
    pub port: Option<u16>,
}

fn is_loopback_host(host: &str) -> bool {
    host == "localhost"
        || host.ends_with(".localhost")
        || host == "127.0.0.1"
        || host == "::1"
}

pub fn parse_portal_url(raw: &str) -> Result<ParsedUrl, VpnError> {
    if raw.is_empty() || raw.chars().any(|c| c.is_control() || c == '\n' || c == '\r') {
        return Err(VpnError::Message(format!(
            "portal URL contains invalid characters: {raw:?}"
        )));
    }
    let Some((scheme_raw, rest)) = raw.split_once("://") else {
        return Err(VpnError::Message(format!(
            "portal URL is missing scheme: {raw:?}"
        )));
    };
    let scheme = scheme_raw.to_ascii_lowercase();
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    if authority.is_empty() || authority.contains('@') {
        return Err(VpnError::Message(format!(
            "portal URL has invalid host: {raw:?}"
        )));
    }

    let (host_raw, port) = if let Some(bracketed) = authority.strip_prefix('[') {
        let Some((ipv6, tail)) = bracketed.split_once(']') else {
            return Err(VpnError::Message(format!(
                "invalid IPv6 host in portal URL: {raw:?}"
            )));
        };
        let parsed_port = if let Some(p_str) = tail.strip_prefix(':') {
            Some(p_str.parse::<u16>().map_err(|_| {
                VpnError::Message(format!("invalid port in portal URL: {raw:?}"))
            })?)
        } else if tail.is_empty() {
            None
        } else {
            return Err(VpnError::Message(format!(
                "invalid authority in portal URL: {raw:?}"
            )));
        };
        (ipv6, parsed_port)
    } else if let Some((h, p_str)) = authority.rsplit_once(':') {
        let p = p_str.parse::<u16>().map_err(|_| {
            VpnError::Message(format!("invalid port in portal URL: {raw:?}"))
        })?;
        (h, Some(p))
    } else {
        (authority, None)
    };

    let host = host_raw.to_ascii_lowercase();
    if host.is_empty() {
        return Err(VpnError::Message(format!(
            "portal URL has empty host: {raw:?}"
        )));
    }

    // Remote portals must use https://; http:// is permitted strictly on loopback
    // (`127.0.0.1`, `localhost`, `*.localhost`) for local stand-in portal tests.
    if scheme != "https" && !(scheme == "http" && is_loopback_host(&host)) {
        return Err(VpnError::Message(format!(
            "portal URL must use https://: {raw:?}"
        )));
    }

    Ok(ParsedUrl { scheme, host, port })
}

pub fn host_in_domain(host: &str, domain: &str) -> bool {
    let h = host.to_ascii_lowercase();
    let d = domain.to_ascii_lowercase();
    !d.is_empty() && (h == d || h.ends_with(&format!(".{d}")))
}

/// Parent domain allowed to receive autofill credentials (`sslvpn.example.edu` -> `example.edu`).
/// Returns `None` for raw IP addresses and single-label suffixes (which would match a whole TLD).
pub fn login_domain(host: &str) -> Option<String> {
    if host.parse::<IpAddr>().is_ok() {
        return None;
    }
    let (_, domain) = host.split_once('.')?;
    domain.contains('.').then(|| domain.to_ascii_lowercase())
}

// --- catalog and paths ----------------------------------------------------

pub fn load_catalog_and_configured() -> (BTreeMap<String, VpnProfileSpec>, Vec<String>) {
    let (_, data) = deployed_context(&home_dir());
    let machine = active_machine_name(&data);
    let configured = data.vpns_for(&machine);
    (data.vpns, configured)
}

/// Strict deployed-only VPN catalog & active target VPN list for local mutations and supervision.
/// Ignores `DOTFILES_HOST` and never falls back to live `chezmoi data`.
pub fn load_local_catalog_and_configured() -> (BTreeMap<String, VpnProfileSpec>, Vec<String>) {
    let Some((_, data)) = deployed_context_strict(&home_dir()) else {
        return (BTreeMap::new(), Vec::new());
    };
    let configured = data.vpns_for(&data.host);
    (data.vpns, configured)
}

pub fn resolve_profile(
    id: &str,
    catalog: &BTreeMap<String, VpnProfileSpec>,
) -> Result<ResolvedVpnProfile, VpnError> {
    let spec = catalog.get(id).cloned().ok_or_else(|| {
        let path = if matches!(crate::overlay::state(), Ok(crate::overlay::State::Unattached)) {
            ".chezmoidata/network.toml".to_owned()
        } else {
            crate::overlay::repo().join("data/network.toml").display().to_string()
        };
        VpnError::Message(format!("unknown VPN profile '{id}' (declare `[vpns.{id}]` in {path})"))
    })?;
    let portal = env::var("DOTFILES_VPN_PORTAL_URL")
        .ok()
        .filter(|url| !url.is_empty())
        .unwrap_or_else(|| spec.portal.clone());
    let parsed_effective = parse_portal_url(&portal)?;
    let allow_stored_credentials = parsed_effective.scheme == "https"
        && parse_portal_url(&spec.portal).ok().is_some_and(|cat| {
            let eff_dom = login_domain(&parsed_effective.host);
            eff_dom.is_some() && eff_dom == login_domain(&cat.host)
        });
    let provider = VpnProviderKind::parse(&spec.provider)?;
    let name = if spec.name.is_empty() {
        id.to_string()
    } else {
        spec.name
    };
    Ok(ResolvedVpnProfile {
        id: id.to_string(),
        name,
        provider,
        portal,
        campus_ssh_host: spec.campus_ssh_host,
        campus_probe_endpoint: spec.campus_probe_endpoint,
        allow_stored_credentials,
    })
}

#[derive(Debug, Clone)]
pub struct VpnPaths {
    pub data_home: PathBuf,
    pub state_home: PathBuf,
}

impl VpnPaths {
    pub fn from_env() -> Self {
        let home = home_dir();
        Self {
            data_home: xdg_data_home(&home),
            state_home: xdg_state_home(&home),
        }
    }

    #[cfg(test)]
    pub fn under_root(root: &Path) -> Self {
        Self {
            data_home: root.join(".local/share"),
            state_home: root.join(".local/state"),
        }
    }

    fn vpn_data_dir(&self, id: &str) -> PathBuf {
        self.data_home.join("dotfiles/vpn").join(id)
    }

    fn chrome_profile_dir(&self, id: &str) -> PathBuf {
        self.vpn_data_dir(id).join("chrome")
    }

    fn runtime_state_path(&self, id: &str) -> PathBuf {
        self.state_home.join("dotfiles/vpn").join(format!("{id}.json"))
    }

    fn state_lock_path(&self, id: &str) -> PathBuf {
        self.state_home
            .join("dotfiles/vpn")
            .join(format!("{id}.state.lock"))
    }

    fn supervisor_lock_path(&self, id: &str) -> PathBuf {
        self.state_home.join("dotfiles/vpn").join(format!("{id}.lock"))
    }

    fn connect_lock_path(&self, id: &str) -> PathBuf {
        self.state_home
            .join("dotfiles/vpn")
            .join(format!("{id}.connect.lock"))
    }
}

fn read_runtime_state(paths: &VpnPaths, id: &str) -> VpnRuntimeFile {
    fs::read_to_string(paths.runtime_state_path(id))
        .ok()
        .and_then(|txt| serde_json::from_str::<VpnRuntimeFile>(&txt).ok())
        .unwrap_or_default()
}

impl ResolvedVpnProfile {
    fn write_state(&self, paths: &VpnPaths, update: impl FnOnce(&mut VpnRuntimeFile)) {
        write_runtime_state(paths, &self.id, |st| {
            st.connection_name = Some(self.name.clone());
            update(st);
        });
    }
}

fn write_runtime_state(paths: &VpnPaths, id: &str, update: impl FnOnce(&mut VpnRuntimeFile)) {
    let path = paths.runtime_state_path(id);
    let Some(parent) = path.parent() else {
        return;
    };
    if fs::DirBuilder::new().recursive(true).mode(0o700).create(parent).is_err() {
        return;
    }
    let _state_lock = OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .mode(0o600)
        .open(paths.state_lock_path(id))
        .ok()
        .inspect(|fh| {
            unsafe {
                libc::flock(fh.as_raw_fd(), libc::LOCK_EX);
            }
        });
    let mut cur = read_runtime_state(paths, id);
    update(&mut cur);
    cur.updated_epoch = now_epoch();
    let Ok(serialized) = serde_json::to_vec_pretty(&cur) else {
        return;
    };
    let nonce = random_txid();
    let tmp = parent.join(format!(
        ".{id}.json.tmp.{}.{:02x}{:02x}",
        std::process::id(),
        nonce[0],
        nonce[1]
    ));
    if let Ok(mut fh) = OpenOptions::new()
        .create_new(true)
        .write(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(&tmp)
        && fh.write_all(&serialized).is_ok()
    {
        let _ = fs::rename(&tmp, &path);
    } else {
        let _ = fs::remove_file(&tmp);
    }
}

pub fn find_browser() -> Result<String, VpnError> {
    let explicit = env::var("DOTFILES_VPN_BROWSER")
        .ok()
        .filter(|s| !s.is_empty());

    let candidates: Vec<String> = match &explicit {
        Some(b) => vec![b.clone()],
        None => BROWSERS.iter().map(|s| (*s).to_string()).collect(),
    };

    for name in &candidates {
        let Some(path) = which(name) else {
            continue;
        };
        let path_str = path.to_string_lossy().into_owned();
        // Snap confinement blocks Chromium from opening profiles under hidden
        // directories such as `~/.local/share`.
        if path_str.starts_with("/snap/") {
            return Err(VpnError::Message(format!(
                "{path_str} is a snap, which cannot open the isolated login profile; install Google Chrome (.deb) or set DOTFILES_VPN_BROWSER"
            )));
        }
        return Ok(path_str);
    }

    if let Some(b) = explicit {
        Err(VpnError::Message(format!("browser not found: {b}")))
    } else {
        Err(VpnError::Message(
            "no Chrome or Chromium found; install Google Chrome".to_string(),
        ))
    }
}

pub fn openconnect_plugin_present() -> bool {
    OPENCONNECT_NM_PROBES.iter().any(|p| Path::new(p).exists())
}

// --- login keyring & Bitwarden (`rbw`) import ------------------------------

fn secret_tool_call(args: &[&str], stdin_bytes: &[u8]) -> Option<(i32, Vec<u8>, String)> {
    let bin = which("secret-tool")?;
    let mut child = Command::new(bin)
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .ok()?;
    if let Some(mut sin) = child.stdin.take() {
        let _ = sin.write_all(stdin_bytes);
    }
    let out = child.wait_with_output().ok()?;
    Some((
        out.status.code().unwrap_or(1),
        out.stdout,
        String::from_utf8_lossy(&out.stderr).into_owned(),
    ))
}

fn keyring_lookup_exact(attrs: &[&str]) -> Option<String> {
    let mut args = vec!["lookup"];
    args.extend_from_slice(attrs);
    let (rc, stdout, _) = secret_tool_call(&args, b"")?;
    if rc != 0 || stdout.is_empty() {
        return None;
    }
    String::from_utf8(stdout).ok()
}

pub fn keyring_get_sign_in(id: &str) -> Option<(String, String)> {
    let lookup = |field| {
        keyring_lookup_exact(&["service", "dotfiles-vpn", "profile", id, "field", field])
    };
    Some((lookup("username")?, lookup("password")?))
}

pub fn keyring_store_sign_in(
    paths: &VpnPaths,
    id: &str,
    display_name: &str,
    user: &str,
    password: &str,
) -> Result<(), VpnError> {
    if which("secret-tool").is_none() {
        return Err(VpnError::Message(
            "secret-tool not found; run `dotfiles sync` or install libsecret-tools".to_string(),
        ));
    }

    for (field, label_suffix, secret) in [
        ("username", "ID", user),
        ("password", "password", password),
    ] {
        let label = format!("dotfiles vpn ({display_name}): {label_suffix}");
        let label_arg = format!("--label={label}");
        let args = [
            "store",
            label_arg.as_str(),
            "service",
            "dotfiles-vpn",
            "profile",
            id,
            "field",
            field,
        ];
        let Some((rc, _, stderr)) = secret_tool_call(&args, secret.as_bytes()) else {
            return Err(VpnError::Message("failed to invoke secret-tool".to_string()));
        };
        if rc != 0 {
            return Err(VpnError::Message(format!(
                "could not write to the login keyring: {}",
                first_line(&stderr)
            )));
        }
    }
    write_runtime_state(paths, id, |st| {
        st.connection_name = Some(display_name.to_string());
        st.credentials_stored = Some(true);
    });
    Ok(())
}

pub fn keyring_clear_sign_in(paths: &VpnPaths, id: &str) -> bool {
    let cleared = secret_tool_call(&["clear", "service", "dotfiles-vpn", "profile", id], b"")
        .is_some_and(|(rc, _, _)| rc == 0);
    write_runtime_state(paths, id, |st| {
        st.credentials_stored = Some(false);
    });
    cleared
}

/// Parse `rbw get --raw <item>` JSON (`{"data": {"username": "...", "password": "..."}}`)
/// or fallback `rbw get --full <item>` output (`<password>\nUsername: <user>`).
pub fn parse_rbw_credentials(raw: &str) -> Result<(String, String), VpnError> {
    if let Ok(val) = serde_json::from_str::<Value>(raw) {
        let data = val.get("data").unwrap_or(&val);
        let user = data
            .get("username")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim();
        let pass = data.get("password").and_then(Value::as_str).unwrap_or("");
        if !user.is_empty() && !pass.is_empty() {
            return Ok((user.to_string(), pass.to_string()));
        }
        return Err(VpnError::Message(
            "Bitwarden item is missing a username or password".to_string(),
        ));
    }

    let mut lines = raw.lines();
    let password = lines.next().unwrap_or("");
    let mut username = None;
    for line in lines {
        if let Some(u) = line.strip_prefix("Username:") {
            let trimmed = u.trim();
            if !trimmed.is_empty() {
                username = Some(trimmed.to_string());
                break;
            }
        }
    }
    match (username, password.is_empty()) {
        (Some(u), false) => Ok((u, password.to_string())),
        _ => Err(VpnError::Message(
            "could not extract username and password from rbw output".to_string(),
        )),
    }
}

fn require_personal(data: &crate::model::ChezmoiData) -> Result<(), VpnError> {
    if data.active_target().ok().map(|m| m.trust) != Some(crate::model::Trust::Personal) {
        return Err(VpnError::Message("remember --rbw requires personal trust".into()));
    }
    Ok(())
}

fn fetch_rbw_sign_in(item: &str) -> Result<(String, String), VpnError> {
    let Some(rbw_bin) = which("rbw") else {
        return Err(VpnError::Message(
            "rbw not found on PATH; install the `keyring` bundle first".to_string(),
        ));
    };
    let out = Command::new(&rbw_bin)
        .args(["get", "--raw", item])
        .stdin(Stdio::inherit())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .map_err(|e| VpnError::Message(format!("failed to run rbw: {e}")))?;
    if !out.status.success() {
        let err = String::from_utf8_lossy(&out.stderr);
        return Err(VpnError::Message(format!(
            "rbw could not read '{item}': {} (is `rbw unlock` needed?)",
            first_line(&err)
        )));
    }
    let stdout = String::from_utf8(out.stdout)
        .map_err(|_| VpnError::Message("rbw output is not valid UTF-8".to_string()))?;
    parse_rbw_credentials(&stdout)
}

struct TermiosGuard {
    fd: i32,
    orig: libc::termios,
}

impl Drop for TermiosGuard {
    fn drop(&mut self) {
        unsafe {
            libc::tcsetattr(self.fd, libc::TCSANOW, &self.orig);
        }
    }
}

fn decode_tty_password_bytes(raw: Vec<u8>) -> Result<String, VpnError> {
    String::from_utf8(raw)
        .map_err(|_| VpnError::Message("password input is not valid UTF-8".to_string()))
}

fn prompt_password_tty(prompt: &str) -> Result<String, VpnError> {
    install_signal_handlers();
    let mut tty = OpenOptions::new()
        .read(true)
        .write(true)
        .open("/dev/tty")
        .map_err(|_| VpnError::Message("remember requires an interactive terminal".to_string()))?;
    write!(tty, "{prompt}").map_err(|e| VpnError::Message(e.to_string()))?;
    tty.flush().map_err(|e| VpnError::Message(e.to_string()))?;

    let fd = tty.as_raw_fd();
    let mut orig: libc::termios = unsafe { std::mem::zeroed() };
    if unsafe { libc::tcgetattr(fd, &mut orig) } != 0 {
        return Err(VpnError::Message(
            "could not read terminal attributes to disable echo".to_string(),
        ));
    }
    let mut hidden = orig;
    hidden.c_lflag &= !libc::ECHO;
    if unsafe { libc::tcsetattr(fd, libc::TCSANOW, &hidden) } != 0 {
        return Err(VpnError::Message(
            "could not disable terminal echo".to_string(),
        ));
    }
    let _guard = TermiosGuard { fd, orig };

    let mut raw = Vec::new();
    let mut byte = [0u8; 1];
    let mut read_res = Ok(());
    loop {
        if STOP_REQUESTED.load(Ordering::Relaxed) {
            read_res = Err(VpnError::Message("cancelled".to_string()));
            break;
        }
        match tty.read(&mut byte) {
            Ok(0) => break,
            Ok(_) => {
                if byte[0] == b'\n' || byte[0] == b'\r' {
                    break;
                }
                raw.push(byte[0]);
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {
                if STOP_REQUESTED.load(Ordering::Relaxed) {
                    read_res = Err(VpnError::Message("cancelled".to_string()));
                    break;
                }
            }
            Err(e) => {
                read_res = Err(VpnError::Message(e.to_string()));
                break;
            }
        }
    }

    drop(_guard);
    let _ = writeln!(tty);
    read_res?;
    decode_tty_password_bytes(raw)
}

// --- Chrome DevTools Protocol over --remote-debugging-pipe -----------------

struct DevTools {
    to_chrome: OwnedFd,
    from_chrome: OwnedFd,
    pending: Vec<u8>,
    last_id: u64,
}

impl DevTools {
    fn new(to_chrome: OwnedFd, from_chrome: OwnedFd) -> Self {
        Self {
            to_chrome,
            from_chrome,
            pending: Vec::with_capacity(8192),
            last_id: 0,
        }
    }

    fn call(
        &mut self,
        method: &str,
        timeout: Duration,
        session: Option<&str>,
        params: Value,
    ) -> Result<Value, VpnError> {
        self.last_id += 1;
        let id = self.last_id;
        let mut msg = json!({
            "id": id,
            "method": method,
            "params": params,
        });
        if let Some(sid) = session {
            msg["sessionId"] = Value::String(sid.to_string());
        }
        let mut payload =
            serde_json::to_vec(&msg).map_err(|e| VpnError::Message(e.to_string()))?;
        payload.push(0);
        self.write_all(&payload)?;

        let deadline = Instant::now() + timeout;
        loop {
            let reply = self.receive(deadline)?;
            if reply.get("id").and_then(Value::as_u64) != Some(id) {
                continue; // asynchronous event or reply to an earlier timed-out call
            }
            if let Some(err) = reply.get("error") {
                let reason = err
                    .get("message")
                    .and_then(Value::as_str)
                    .unwrap_or("DevTools error");
                return Err(VpnError::Message(format!("{method}: {reason}")));
            }
            return Ok(reply.get("result").cloned().unwrap_or_else(|| json!({})));
        }
    }

    fn write_all(&mut self, mut buf: &[u8]) -> Result<(), VpnError> {
        let fd = self.to_chrome.as_raw_fd();
        while !buf.is_empty() {
            let written =
                unsafe { libc::write(fd, buf.as_ptr().cast::<libc::c_void>(), buf.len()) };
            if written > 0 {
                buf = &buf[written as usize..];
            } else {
                let err = io::Error::last_os_error();
                if err.kind() == io::ErrorKind::Interrupted {
                    continue;
                }
                if err.kind() == io::ErrorKind::BrokenPipe {
                    return Err(VpnError::BrowserClosed);
                }
                return Err(VpnError::Message(format!(
                    "DevTools write failed: {err}"
                )));
            }
        }
        Ok(())
    }

    fn receive(&mut self, deadline: Instant) -> Result<Value, VpnError> {
        let fd = self.from_chrome.as_raw_fd();
        loop {
            if let Some(nul_pos) = self.pending.iter().position(|&b| b == 0) {
                let frame: Vec<u8> = self.pending.drain(..=nul_pos).collect();
                let body = &frame[..frame.len() - 1];
                return serde_json::from_slice::<Value>(body).map_err(|e| {
                    VpnError::Message(format!("invalid DevTools JSON frame: {e}"))
                });
            }

            let now = Instant::now();
            if now >= deadline {
                return Err(VpnError::Message("Chrome stopped responding".to_string()));
            }
            let wait_ms = (deadline - now).as_millis().min(i32::MAX as u128) as i32;
            let mut pfd = libc::pollfd {
                fd,
                events: libc::POLLIN,
                revents: 0,
            };
            let ready = unsafe { libc::poll(&mut pfd, 1, wait_ms) };
            if ready == 0 {
                return Err(VpnError::Message("Chrome stopped responding".to_string()));
            }
            if ready < 0 {
                let err = io::Error::last_os_error();
                if err.kind() == io::ErrorKind::Interrupted {
                    continue;
                }
                return Err(VpnError::Message(format!("DevTools poll failed: {err}")));
            }

            let mut chunk = [0u8; 65536];
            let n = unsafe { libc::read(fd, chunk.as_mut_ptr().cast::<libc::c_void>(), chunk.len()) };
            if n == 0 {
                return Err(VpnError::BrowserClosed);
            }
            if n < 0 {
                let err = io::Error::last_os_error();
                if err.kind() == io::ErrorKind::Interrupted {
                    continue;
                }
                return Err(VpnError::Message(format!("DevTools read failed: {err}")));
            }
            self.pending.extend_from_slice(&chunk[..n as usize]);
        }
    }
}

fn create_cloexec_pipe() -> Result<(OwnedFd, OwnedFd), VpnError> {
    let mut fds = [0i32; 2];
    let rc = unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) };
    if rc != 0 {
        return Err(VpnError::Message(format!(
            "pipe2 failed: {}",
            io::Error::last_os_error()
        )));
    }
    // SAFETY: `pipe2` initialized two valid open file descriptors.
    unsafe { Ok((OwnedFd::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1]))) }
}

/// Normalize and validate an explicit or detected proxy URL for Chromium's
/// `--proxy-server` flag. Rejects whitespace, control characters, and embedded
/// credentials; normalizes `socks5h://` to `socks5://` because Chromium rejects
/// `socks5h://` and already resolves DNS remotely on `socks5://`.
pub fn normalize_chromium_proxy_url(raw: &str) -> Option<(String, String, u16)> {
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || trimmed
            .chars()
            .any(|c| c.is_control() || c.is_whitespace() || c == '@' || c == ';')
    {
        return None;
    }
    let (scheme_raw, rest) = trimmed.split_once("://")?;
    let scheme = match scheme_raw.to_ascii_lowercase().as_str() {
        "http" => "http",
        "https" => "https",
        "socks5" | "socks5h" => "socks5",
        _ => return None,
    };
    let authority = rest.trim_end_matches('/');
    if authority.is_empty() || authority.contains(['/', '?', '#']) {
        return None;
    }
    let (host_raw, port_str) = if let Some(bracketed) = authority.strip_prefix('[') {
        let (ipv6, tail) = bracketed.split_once(']')?;
        let p = tail.strip_prefix(':')?;
        (ipv6, p)
    } else {
        authority.rsplit_once(':')?
    };
    let host = host_raw.to_ascii_lowercase();
    if host.is_empty() {
        return None;
    }
    let port = port_str.parse::<u16>().ok().filter(|&p| p > 0)?;
    let formatted = if host.contains(':') {
        format!("{scheme}://[{host}]:{port}")
    } else {
        format!("{scheme}://{host}:{port}")
    };
    Some((formatted, host, port))
}

fn gnome_manual_proxy() -> Option<String> {
    which("gsettings")?;
    let (rc, mode, _) = run_probe("gsettings", &["get", "org.gnome.system.proxy", "mode"]);
    if rc != 0 || mode.trim().trim_matches('\'') != "manual" {
        return None;
    }
    for (schema, scheme) in [
        ("org.gnome.system.proxy.https", "http"),
        ("org.gnome.system.proxy.http", "http"),
        ("org.gnome.system.proxy.socks", "socks5"),
    ] {
        let (rc_h, host_out, _) = run_probe("gsettings", &["get", schema, "host"]);
        let (rc_p, port_out, _) = run_probe("gsettings", &["get", schema, "port"]);
        if rc_h != 0 || rc_p != 0 {
            continue;
        }
        let host = host_out.trim().trim_matches('\'');
        let port = port_out.trim().parse::<u16>().ok().unwrap_or(0);
        if !host.is_empty() && port > 0 {
            let formatted = if host.contains(':') {
                format!("{scheme}://[{host}]:{port}")
            } else {
                format!("{scheme}://{host}:{port}")
            };
            return Some(formatted);
        }
    }
    None
}

fn detect_system_proxy() -> Option<String> {
    if let Ok(explicit) = env::var("DOTFILES_VPN_PROXY") {
        let trimmed = explicit.trim();
        if trimmed.eq_ignore_ascii_case("direct") || trimmed.eq_ignore_ascii_case("none") {
            return None;
        }
        if !trimmed.is_empty() {
            return Some(trimmed.to_string());
        }
    }
    for key in [
        "HTTPS_PROXY",
        "https_proxy",
        "ALL_PROXY",
        "all_proxy",
        "HTTP_PROXY",
        "http_proxy",
    ] {
        if let Ok(val) = env::var(key) {
            let trimmed = val.trim();
            if !trimmed.is_empty() {
                return Some(trimmed.to_string());
            }
        }
    }
    gnome_manual_proxy()
}

pub fn chrome_proxy_args_for_candidate(
    parsed_portal: &ParsedUrl,
    candidate: Option<&str>,
    check_loopback_reachability: bool,
) -> Vec<String> {
    // Keep loopback / non-https test portals completely direct and hermetic.
    if parsed_portal.scheme != "https" || is_loopback_host(&parsed_portal.host) {
        return vec!["--no-proxy-server".to_string()];
    }
    let Some(raw) = candidate else {
        return vec!["--no-proxy-server".to_string()];
    };
    let Some((proxy_url, host, port)) = normalize_chromium_proxy_url(raw) else {
        return vec!["--no-proxy-server".to_string()];
    };
    if check_loopback_reachability && is_loopback_host(&host) {
        let endpoint = if host.contains(':') {
            format!("[{host}]:{port}")
        } else {
            format!("{host}:{port}")
        };
        if !tcp_probe_reachable(&endpoint, Duration::from_millis(50)) {
            return vec!["--no-proxy-server".to_string()];
        }
    }
    // Chromium only honors `--proxy-bypass-list` when paired with `--proxy-server`.
    // Omit `<-loopback>` (which would disable implicit loopback protection) and keep
    // portal + ADFS hostnames direct while allowing external MFA (e.g. Duo) via proxy.
    let bypass = match login_domain(&parsed_portal.host) {
        Some(dom) => format!("{};*.{dom}", parsed_portal.host),
        None => parsed_portal.host.clone(),
    };
    vec![
        format!("--proxy-server={proxy_url}"),
        format!("--proxy-bypass-list={bypass}"),
    ]
}

fn resolve_chrome_proxy_args(parsed_portal: &ParsedUrl) -> Vec<String> {
    if parsed_portal.scheme != "https" || is_loopback_host(&parsed_portal.host) {
        return vec!["--no-proxy-server".to_string()];
    }
    let candidate = detect_system_proxy();
    chrome_proxy_args_for_candidate(parsed_portal, candidate.as_deref(), true)
}

fn launch_chrome(
    browser: &str,
    profile: &Path,
    url: &str,
    parsed_portal: &ParsedUrl,
    headless: bool,
) -> Result<(Child, DevTools), VpnError> {
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(profile)
        .map_err(|e| VpnError::Message(format!("could not create {}: {e}", profile.display())))?;
    let _ = fs::set_permissions(profile, fs::Permissions::from_mode(0o700));

    let (cmd_r, cmd_w) = create_cloexec_pipe()?;
    let (rep_r, rep_w) = create_cloexec_pipe()?;
    let child_r = cmd_r.as_raw_fd();
    let child_w = rep_w.as_raw_fd();

    let mut cmd = Command::new(browser);
    cmd.arg(format!("--user-data-dir={}", profile.display()))
        .arg("--remote-debugging-pipe")
        .arg("--no-first-run")
        .arg("--no-default-browser-check");
    for arg in resolve_chrome_proxy_args(parsed_portal) {
        cmd.arg(arg);
    }

    if headless {
        cmd.arg("--headless=new").arg(url);
    } else {
        // Chromeless app window keeps MFA prompts compact without tab/omnibar clutter.
        cmd.arg(format!("--app={url}"));
    }

    cmd.stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());

    // SAFETY: Runs in the forked child right before `exec` using async-signal-safe `libc` calls.
    // Both descriptors are duplicated above 4 before `dup2` onto 3 and 4 so neither overwrites
    // the other's source descriptor; `dup2` clears `FD_CLOEXEC` on fds 3 and 4 automatically.
    unsafe {
        cmd.pre_exec(move || {
            libc::setsid();
            let high_r = libc::fcntl(child_r, libc::F_DUPFD_CLOEXEC, 5);
            if high_r < 0 {
                return Err(io::Error::last_os_error());
            }
            let high_w = libc::fcntl(child_w, libc::F_DUPFD_CLOEXEC, 5);
            if high_w < 0 {
                return Err(io::Error::last_os_error());
            }
            if libc::dup2(high_r, 3) < 0 {
                return Err(io::Error::last_os_error());
            }
            if libc::dup2(high_w, 4) < 0 {
                return Err(io::Error::last_os_error());
            }
            libc::close(high_r);
            libc::close(high_w);
            Ok(())
        });
    }

    let child = cmd
        .spawn()
        .map_err(|e| VpnError::Message(format!("could not start {browser}: {e}")))?;

    // Drop the child-side pipe ends in the parent immediately so EOF arrives when Chrome exits.
    drop(cmd_r);
    drop(rep_w);

    Ok((child, DevTools::new(cmd_w, rep_r)))
}

fn close_chrome(mut chrome: Child, mut devtools: DevTools) {
    // Clean `Browser.close` flushes Duo's remembered-device cookies to disk.
    let _ = devtools.call("Browser.close", Duration::from_secs(5), None, json!({}));
    drop(devtools);

    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        match chrome.try_wait() {
            Ok(Some(_)) => return,
            Ok(None) if Instant::now() < deadline => {
                thread::sleep(Duration::from_millis(50));
            }
            _ => {
                unsafe {
                    libc::kill(-(chrome.id() as libc::pid_t), libc::SIGKILL);
                }
                let _ = chrome.wait();
                return;
            }
        }
    }
}

pub fn profile_in_use(profile: &Path, own_pid: u32) -> bool {
    let Ok(target) = fs::read_link(profile.join("SingletonLock")) else {
        return false;
    };
    let target_str = target.to_string_lossy();
    let Some((_, pid_str)) = target_str.rsplit_once('-') else {
        return false;
    };
    let Ok(pid) = pid_str.parse::<u32>() else {
        return false;
    };
    if pid == 0 || pid == own_pid {
        return false;
    }
    Path::new(&format!("/proc/{pid}")).exists()
}

pub fn find_dsid_in_cookies(cookies: &[Value], portal_domain: &str) -> Option<String> {
    for cookie in cookies {
        let name = cookie.get("name").and_then(Value::as_str).unwrap_or("");
        let domain_field = cookie.get("domain").and_then(Value::as_str).unwrap_or("");
        let val = cookie.get("value").and_then(Value::as_str).unwrap_or("");
        let domain_matches = if let Some(stripped) = domain_field.strip_prefix('.') {
            host_in_domain(portal_domain, stripped)
        } else {
            portal_domain.eq_ignore_ascii_case(domain_field)
        };
        if name == "DSID" && !val.is_empty() && domain_matches {
            return Some(val.to_string());
        }
    }
    None
}

fn remaining_call_timeout(deadline: Instant, max_dur: Duration) -> Duration {
    deadline
        .saturating_duration_since(Instant::now())
        .clamp(Duration::from_millis(200), max_dur)
}

fn find_dsid(
    devtools: &mut DevTools,
    portal_domain: &str,
    timeout: Duration,
) -> Result<Option<String>, VpnError> {
    let res = devtools.call("Storage.getCookies", timeout, None, json!({}))?;
    let Some(arr) = res.get("cookies").and_then(Value::as_array) else {
        return Ok(None);
    };
    Ok(find_dsid_in_cookies(arr, portal_domain))
}

// Read-only MFA observer executed in an isolated world with zero arguments / zero secrets.
// Returns `[readyState, hasText, hrefPrefix, normalizedTextPrefix]` so the caller can detect
// when an external MFA page is still progressing (e.g. Duo Remembered Device verification) vs
// sitting visibly static on an interactive approval prompt.
const OBSERVE_MFA_PAGE: &str = r#"function () {
    "use strict";
    const body = document.body;
    const text = body && body.innerText ? body.innerText.replace(/\s+/g, " ").trim() : "";
    const hasText = text.length > 0;
    const href = typeof location !== "undefined" && location.href ? String(location.href) : "";
    return [document.readyState, hasText, href.slice(0, 256), text.slice(0, 256)];
}"#;

#[derive(Debug, Clone, PartialEq, Eq)]
enum ExternalTabState {
    None,
    Loading,
    MfaReady(String),
    NetworkError,
}

#[derive(Debug, Default)]
struct MfaStabilityTracker {
    signature: Option<String>,
    stable_since: Option<Instant>,
}

impl MfaStabilityTracker {
    fn reset(&mut self) {
        self.signature = None;
        self.stable_since = None;
    }

    fn observe_static(&mut self, sig: String, now: Instant, grace: Duration) -> bool {
        if self.signature.as_deref() == Some(sig.as_str()) {
            self.stable_since
                .is_some_and(|since| now.saturating_duration_since(since) >= grace)
        } else {
            self.signature = Some(sig);
            self.stable_since = Some(now);
            grace.is_zero()
        }
    }
}

fn list_page_tabs(devtools: &mut DevTools, timeout: Duration) -> Option<Vec<(String, String)>> {
    let res = devtools.call("Target.getTargets", timeout, None, json!({})).ok()?;
    let infos = res.get("targetInfos").and_then(Value::as_array)?;
    let mut tabs = Vec::new();
    for info in infos {
        if info.get("type").and_then(Value::as_str) != Some("page") {
            continue;
        }
        let Some(target_id) = info.get("targetId").and_then(Value::as_str) else {
            continue;
        };
        let raw_url = info.get("url").and_then(Value::as_str).unwrap_or("");
        tabs.push((target_id.to_string(), raw_url.to_string()));
    }
    Some(tabs)
}

fn observe_external_targets(
    devtools: &mut DevTools,
    tabs: &[(String, String)],
    parsed_portal: &ParsedUrl,
    allowed_domain: Option<&str>,
    page_timeout: Duration,
) -> ExternalTabState {
    let mut saw_loading = false;
    for (target_id, raw_url) in tabs {
        if raw_url.starts_with("chrome-error://") {
            return ExternalTabState::NetworkError;
        }
        let Ok(parsed) = parse_portal_url(raw_url) else {
            continue;
        };
        let is_portal_or_adfs = parsed.host.eq_ignore_ascii_case(&parsed_portal.host)
            || allowed_domain.is_some_and(|dom| host_in_domain(&parsed.host, dom));
        if is_portal_or_adfs {
            continue;
        }
        // External MFA tab (e.g. `*.duosecurity.com` or stand-in `duo.other.localhost`).
        let Ok(Some(val)) =
            call_in_isolated_world(devtools, target_id, OBSERVE_MFA_PAGE, Vec::new(), page_timeout)
        else {
            saw_loading = true;
            continue;
        };
        let Some(arr) = val.as_array() else {
            saw_loading = true;
            continue;
        };
        let ready = arr.first().and_then(Value::as_str) == Some("complete");
        let has_text = arr.get(1).and_then(Value::as_bool) == Some(true);
        if ready && has_text {
            let page_href = arr
                .get(2)
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .unwrap_or(raw_url);
            let page_text = arr.get(3).and_then(Value::as_str).unwrap_or("");
            return ExternalTabState::MfaReady(format!("{page_href}\n{page_text}"));
        }
        saw_loading = true;
    }
    if saw_loading {
        ExternalTabState::Loading
    } else {
        ExternalTabState::None
    }
}

fn effective_port(parsed: &ParsedUrl) -> Option<u16> {
    parsed.port.or(match parsed.scheme.as_str() {
        "https" => Some(443),
        "http" => Some(80),
        _ => None,
    })
}

fn percent_decode(input: &str) -> String {
    let mut bytes = Vec::with_capacity(input.len());
    let raw = input.as_bytes();
    let mut i = 0;
    while i < raw.len() {
        if raw[i] == b'+' {
            bytes.push(b' ');
            i += 1;
        } else if raw[i] == b'%'
            && i + 2 < raw.len()
            && let Ok(hex) = std::str::from_utf8(&raw[i + 1..i + 3])
            && let Ok(val) = u8::from_str_radix(hex, 16)
        {
            bytes.push(val);
            i += 3;
        } else {
            bytes.push(raw[i]);
            i += 1;
        }
    }
    String::from_utf8_lossy(&bytes).into_owned()
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct PortalRejection {
    target_id: String,
    code: &'static str,
    message: &'static str,
}

fn ivanti_blocking_url_error(
    raw_url: &str,
    portal: &ParsedUrl,
) -> Option<(&'static str, &'static str)> {
    let parsed = parse_portal_url(raw_url).ok()?;
    if parsed.scheme != portal.scheme
        || !parsed.host.eq_ignore_ascii_case(&portal.host)
        || effective_port(&parsed) != effective_port(portal)
    {
        return None;
    }
    let (_, rest) = raw_url.split_once("://")?;
    let no_frag = rest.split('#').next().unwrap_or("");
    let (before_query, query) = no_frag.split_once('?')?;
    let slash = before_query.find('/')?;
    if !before_query[slash..].starts_with("/dana-na/") {
        return None;
    }
    for pair in query.split('&') {
        if let Some((k, v)) = pair.split_once('=')
            && k == "p"
        {
            return match percent_decode(v).trim().to_ascii_lowercase().as_str() {
                "max-sessions" => Some((
                    "max-sessions",
                    "portal rejected login (max-sessions): gateway concurrent session limit reached",
                )),
                "max-user-sessions" => Some((
                    "max-user-sessions",
                    "portal rejected login (max-user-sessions): account concurrent session limit reached",
                )),
                "license-limit" => Some((
                    "license-limit",
                    "portal rejected login (license-limit): gateway license limit reached",
                )),
                _ => None,
            };
        }
    }
    None
}

/// Return a static capacity-rejection match only when every open HTTP(S) tab
/// is sitting on a known Ivanti blocking URL (so an active ADFS/Duo tab wins).
fn detect_ivanti_portal_rejection(
    tabs: &[(String, String)],
    portal: &ParsedUrl,
) -> Option<PortalRejection> {
    let mut rejected = None;
    for (target_id, raw_url) in tabs {
        if parse_portal_url(raw_url).is_err() {
            continue;
        }
        let (code, message) = ivanti_blocking_url_error(raw_url, portal)?;
        rejected.get_or_insert_with(|| PortalRejection {
            target_id: target_id.clone(),
            code,
            message,
        });
    }
    rejected
}

fn wait_retry_delay(base: Duration) -> Duration {
    let max_jitter_ms = (base / 2).min(WAIT_RETRY_JITTER_MAX).as_millis() as u64;
    if max_jitter_ms == 0 {
        return base;
    }
    let jitter_ms = u64::from(u16::from_be_bytes(random_txid())) % (max_jitter_ms + 1);
    base + Duration::from_millis(jitter_ms)
}

fn with_tab_session<T>(
    devtools: &mut DevTools,
    tab: &str,
    timeout: Duration,
    f: impl FnOnce(&mut DevTools, &str) -> Result<Option<T>, VpnError>,
) -> Result<Option<T>, VpnError> {
    let attached = match devtools.call(
        "Target.attachToTarget",
        timeout,
        None,
        json!({ "targetId": tab, "flatten": true }),
    ) {
        Ok(v) => v,
        Err(VpnError::BrowserClosed) => return Err(VpnError::BrowserClosed),
        Err(_) => return Ok(None),
    };
    let Some(session) = attached
        .get("sessionId")
        .and_then(Value::as_str)
        .map(ToString::to_string)
    else {
        return Ok(None);
    };
    let res = f(devtools, &session);
    let _ = devtools.call(
        "Target.detachFromTarget",
        timeout.min(PAGE_CALL_TIMEOUT),
        None,
        json!({ "sessionId": session }),
    );
    res
}

fn frame_loader_id(
    devtools: &mut DevTools,
    session: &str,
    timeout: Duration,
) -> Result<Option<String>, VpnError> {
    match devtools.call("Page.getFrameTree", timeout, Some(session), json!({})) {
        Ok(tree) => Ok(tree
            .pointer("/frameTree/frame/loaderId")
            .and_then(Value::as_str)
            .map(ToString::to_string)),
        Err(VpnError::BrowserClosed) => Err(VpnError::BrowserClosed),
        Err(_) => Ok(None),
    }
}

fn tab_loader_id(
    devtools: &mut DevTools,
    tab: &str,
    timeout: Duration,
) -> Result<Option<String>, VpnError> {
    with_tab_session(devtools, tab, timeout, |dt, session| {
        frame_loader_id(dt, session, timeout)
    })
}

/// Navigate an existing tab to `url`, returning its pre-navigation `loaderId`
/// so the caller can wait for the new response to commit before re-evaluating
/// a repeated `max-sessions` URL.
fn navigate_tab(
    devtools: &mut DevTools,
    tab: &str,
    url: &str,
    timeout: Duration,
) -> Result<Option<String>, VpnError> {
    with_tab_session(devtools, tab, timeout, |dt, session| {
        let before = frame_loader_id(dt, session, timeout)?;
        match dt.call("Page.navigate", timeout, Some(session), json!({ "url": url })) {
            Ok(reply) if reply.get("errorText").is_none() => Ok(before),
            Err(VpnError::BrowserClosed) => Err(VpnError::BrowserClosed),
            _ => Ok(None),
        }
    })
}

/// Sanitized `host/path` of the active HTTP(S) tab (query/fragment stripped)
/// so timeout messages show where sign-in stalled without leaking tokens.
fn safe_page_location(tabs: &[(String, String)]) -> Option<String> {
    for (_, raw_url) in tabs {
        let Ok(parsed) = parse_portal_url(raw_url) else {
            continue;
        };
        let (_, rest) = raw_url.split_once("://")?;
        let before_query = rest.split(['?', '#']).next().unwrap_or("");
        let path = before_query
            .find('/')
            .map(|i| &before_query[i..])
            .unwrap_or("/");
        let clean: String = format!("{}{}", parsed.host, path)
            .chars()
            .filter(|c| c.is_ascii_graphic())
            .take(120)
            .collect();
        if !clean.is_empty() {
            return Some(clean);
        }
    }
    None
}

// In headless mode, auto-confirm Ivanti Connect Secure's `frmConfirmation`
// (`welcome.cgi?p=user-confirm`) on the portal host only when continuing is unambiguous:
// - if `btnContinue` is already enabled, submit directly without touching any session checkbox;
// - if `btnContinue` is disabled, select the single enabled `postfixSID` checkbox (if exactly one
//   exists) and submit;
// - otherwise, or if the portal redisplays `frmConfirmation` after submission, escalate to GUI.
const CONFIRM_IVANTI_SESSION: &str = r#"function (scheme, host, submittedOrigin) {
    "use strict";
    if (location.protocol !== scheme || location.hostname !== host) {
        return ["elsewhere", ""];
    }
    if (document.readyState !== "complete") {
        return ["loading", ""];
    }
    const form = document.forms.namedItem("frmConfirmation");
    if (!form) {
        return ["none", ""];
    }
    const page = String(performance.timeOrigin);
    if (submittedOrigin) {
        return [page === submittedOrigin ? "waiting" : "redisplayed", page];
    }
    const btn = form.querySelector(
        'input:not([type="hidden"])[name="btnContinue"], button[name="btnContinue"]'
    );
    if (!btn) {
        return ["unhandled", page];
    }
    if (btn.disabled) {
        const boxes = form.querySelectorAll('input[type="checkbox"][name="postfixSID"]');
        if (boxes.length !== 1 || boxes[0].disabled) {
            return ["manual", page];
        }
        if (!boxes[0].checked) {
            boxes[0].click();
            if (!boxes[0].checked) {
                return ["manual", page];
            }
            if (btn.disabled) {
                return ["none", page];
            }
        } else {
            return ["manual", page];
        }
    }
    btn.click();
    return ["submitted", page];
}"#;

#[derive(Debug, Clone, PartialEq, Eq)]
enum IvantiConfirmOutcome {
    None,
    Submitted(String),
    ManualRequired,
}

fn try_confirm_ivanti_session(
    devtools: &mut DevTools,
    tabs: &[(String, String)],
    parsed_portal: &ParsedUrl,
    submitted_origin: Option<&str>,
    page_timeout: Duration,
) -> IvantiConfirmOutcome {
    let args = vec![
        Value::String(format!("{}:", parsed_portal.scheme)),
        Value::String(parsed_portal.host.clone()),
        submitted_origin
            .map(|origin| Value::String(origin.to_string()))
            .unwrap_or(Value::Null),
    ];
    for (target_id, raw_url) in tabs {
        let Ok(parsed) = parse_portal_url(raw_url) else {
            continue;
        };
        if parsed.scheme != parsed_portal.scheme
            || !parsed.host.eq_ignore_ascii_case(&parsed_portal.host)
        {
            continue;
        }
        let Ok(Some(val)) = call_in_isolated_world(
            devtools,
            target_id,
            CONFIRM_IVANTI_SESSION,
            args.clone(),
            page_timeout,
        ) else {
            continue;
        };
        let Some(arr) = val.as_array() else {
            continue;
        };
        let status = arr.first().and_then(Value::as_str).unwrap_or("");
        let page = arr.get(1).and_then(Value::as_str).unwrap_or("");
        match status {
            "submitted" => return IvantiConfirmOutcome::Submitted(page.to_string()),
            "manual" | "unhandled" | "redisplayed" => {
                return IvantiConfirmOutcome::ManualRequired;
            }
            _ => {}
        }
    }
    IvantiConfirmOutcome::None
}

// Executed in an isolated world so page scripts cannot tamper with built-ins.
// Credentials travel as structured CDP call arguments, never interpolated into source text.
const FILL_ADFS_SIGN_IN: &str = r#"function (scheme, host, user, password) {
    "use strict";
    if (location.protocol !== scheme || location.hostname !== host) {
        return ["elsewhere", 0];
    }
    const page = performance.timeOrigin;
    if (document.readyState !== "complete") {
        return ["loading", page];
    }
    const shown = (id) => {
        const element = document.getElementById(id);
        return element && element.getClientRects().length ? element : null;
    };
    const name = shown("userNameInput");
    const secret = shown("passwordInput");
    const button = shown("submitButton");
    if (!document.getElementById("loginForm") || !name || !secret || !button) {
        return ["other", page];
    }
    const error = document.getElementById("errorText");
    if (error && error.textContent.trim()) {
        return ["error", page];
    }
    if (typeof password !== "string") {
        return ["form", page];
    }
    name.value = user;
    secret.value = password;
    button.click();
    return ["submitted", page];
}"#;

fn call_in_isolated_world(
    devtools: &mut DevTools,
    tab: &str,
    function_decl: &str,
    args: Vec<Value>,
    timeout: Duration,
) -> Result<Option<Value>, VpnError> {
    let attached = devtools.call(
        "Target.attachToTarget",
        timeout,
        None,
        json!({ "targetId": tab, "flatten": true }),
    )?;
    let Some(session_id) = attached.get("sessionId").and_then(Value::as_str) else {
        return Ok(None);
    };
    let session = session_id.to_string();

    let result = (|| -> Result<Option<Value>, VpnError> {
        let tree = devtools.call(
            "Page.getFrameTree",
            timeout,
            Some(&session),
            json!({}),
        )?;
        let Some(frame_id) = tree
            .pointer("/frameTree/frame/id")
            .and_then(Value::as_str)
        else {
            return Ok(None);
        };
        let world = devtools.call(
            "Page.createIsolatedWorld",
            timeout,
            Some(&session),
            json!({
                "frameId": frame_id,
                "worldName": "dotfiles-vpn",
            }),
        )?;
        let Some(ctx_id) = world.get("executionContextId").and_then(Value::as_i64) else {
            return Ok(None);
        };
        let cdp_args: Vec<Value> = args.into_iter().map(|v| json!({ "value": v })).collect();
        let reply = devtools.call(
            "Runtime.callFunctionOn",
            timeout,
            Some(&session),
            json!({
                "functionDeclaration": function_decl,
                "executionContextId": ctx_id,
                "arguments": cdp_args,
                "returnByValue": true,
            }),
        )?;
        if reply.get("exceptionDetails").is_some() {
            return Ok(None);
        }
        Ok(reply.pointer("/result/value").cloned())
    })();

    let _ = devtools.call(
        "Target.detachFromTarget",
        timeout.min(PAGE_CALL_TIMEOUT),
        None,
        json!({ "sessionId": session }),
    );
    result
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum SignInProgress {
    WaitingForForm,
    WatchingSubmit { tab: String, page_origin: String },
    PastPassword { since: Instant },
    PreExistingError,
    PasswordRejected,
    FillFailed,
    Disabled,
}

struct AdfsSignIn {
    scheme: String,
    allowed_domain: Option<String>,
    user: String,
    password: Option<String>,
    state: SignInProgress,
    saw_loaded_page: bool,
}

impl AdfsSignIn {
    fn new(portal: &ParsedUrl, sign_in: Option<(String, String)>) -> Self {
        let allowed_domain = login_domain(&portal.host);
        match (allowed_domain, sign_in) {
            (Some(dom), Some((user, password))) => Self {
                scheme: portal.scheme.clone(),
                allowed_domain: Some(dom),
                user,
                password: Some(password),
                state: SignInProgress::WaitingForForm,
                saw_loaded_page: false,
            },
            _ => Self {
                scheme: portal.scheme.clone(),
                allowed_domain: None,
                user: String::new(),
                password: None,
                state: SignInProgress::Disabled,
                saw_loaded_page: false,
            },
        }
    }

    fn candidate_tabs(&self, page_tabs: &[(String, String)]) -> BTreeMap<String, String> {
        let mut tabs = BTreeMap::new();
        let Some(domain) = &self.allowed_domain else {
            return tabs;
        };
        for (target_id, raw_url) in page_tabs {
            if let Ok(parsed) = parse_portal_url(raw_url)
                && parsed.scheme == self.scheme
                && host_in_domain(&parsed.host, domain)
            {
                tabs.insert(target_id.clone(), parsed.host);
            }
        }
        tabs
    }

    fn probe_or_fill(
        &self,
        devtools: &mut DevTools,
        tab: &str,
        host: &str,
        password: Option<&str>,
        timeout: Duration,
    ) -> (Option<String>, String) {
        let args = match password {
            Some(pw) => vec![
                Value::String(format!("{}:", self.scheme)),
                Value::String(host.to_string()),
                Value::String(self.user.clone()),
                Value::String(pw.to_string()),
            ],
            None => vec![
                Value::String(format!("{}:", self.scheme)),
                Value::String(host.to_string()),
                Value::Null,
                Value::Null,
            ],
        };
        let Ok(Some(val)) = call_in_isolated_world(devtools, tab, FILL_ADFS_SIGN_IN, args, timeout)
        else {
            return (None, String::new());
        };
        let Some(arr) = val.as_array() else {
            return (None, String::new());
        };
        let st = arr.first().and_then(Value::as_str).map(ToString::to_string);
        let origin = arr
            .get(1)
            .map(|v| v.to_string())
            .unwrap_or_default();
        (st, origin)
    }

    fn step(
        &mut self,
        devtools: &mut DevTools,
        page_tabs: &[(String, String)],
        page_timeout: Duration,
    ) -> &SignInProgress {
        match &self.state {
            SignInProgress::Disabled
            | SignInProgress::PastPassword { .. }
            | SignInProgress::PreExistingError
            | SignInProgress::PasswordRejected
            | SignInProgress::FillFailed => return &self.state,
            _ => {}
        }

        let tabs = self.candidate_tabs(page_tabs);

        match self.state.clone() {
            SignInProgress::WaitingForForm => {
                for (tab, host) in &tabs {
                    let (st, page_origin) =
                        self.probe_or_fill(devtools, tab, host, None, page_timeout);
                    if matches!(st.as_deref(), Some("form" | "other" | "error" | "submitted")) {
                        self.saw_loaded_page = true;
                    }
                    match st.as_deref() {
                        Some("error") => {
                            self.password = None;
                            self.state = SignInProgress::PreExistingError;
                            return &self.state;
                        }
                        Some("form") => {
                            // Drop the secret before the call so nothing can ever submit it twice.
                            let Some(pw) = self.password.take() else {
                                self.state = SignInProgress::Disabled;
                                return &self.state;
                            };
                            let (sub_st, sent_origin) =
                                self.probe_or_fill(devtools, tab, host, Some(&pw), page_timeout);
                            match sub_st.as_deref() {
                                Some("submitted") => {
                                    self.state = SignInProgress::WatchingSubmit {
                                        tab: tab.clone(),
                                        page_origin: sent_origin,
                                    };
                                }
                                None => {
                                    // The submit may still have landed even if the tab navigated mid-reply.
                                    self.state = SignInProgress::WatchingSubmit {
                                        tab: tab.clone(),
                                        page_origin,
                                    };
                                }
                                _ => {
                                    self.state = SignInProgress::FillFailed;
                                }
                            }
                            return &self.state;
                        }
                        _ => {}
                    }
                }
            }
            SignInProgress::WatchingSubmit { tab, page_origin } => {
                let Some(host) = tabs.get(&tab) else {
                    // Navigated off `*.example.edu` (e.g. to Duo `duosecurity.com`): past ADFS password.
                    self.state = SignInProgress::PastPassword {
                        since: Instant::now(),
                    };
                    return &self.state;
                };
                let (st, now_origin) =
                    self.probe_or_fill(devtools, &tab, host, None, page_timeout);
                match st.as_deref() {
                    None | Some("elsewhere") | Some("loading") => {}
                    Some("error") => {
                        self.state = SignInProgress::PasswordRejected;
                    }
                    Some("form") if now_origin != page_origin => {
                        self.state = SignInProgress::PasswordRejected;
                    }
                    Some(_) if now_origin != page_origin => {
                        self.state = SignInProgress::PastPassword {
                            since: Instant::now(),
                        };
                    }
                    Some(_) => {}
                }
            }
            _ => {}
        }
        &self.state
    }
}

#[derive(Debug)]
enum AttemptResult {
    Authenticated(String),
    EscalateToGui {
        reason: String,
        keep_credentials: bool,
        waited_for_slot: bool,
    },
}

fn headless_mfa_grace(gui_available: bool) -> Duration {
    env::var("DOTFILES_VPN_HEADLESS_GRACE_MS")
        .ok()
        .and_then(|s| s.parse::<u64>().ok())
        .map(Duration::from_millis)
        .unwrap_or(if gui_available {
            DEFAULT_HEADLESS_FG_MFA_GRACE
        } else {
            DEFAULT_HEADLESS_BG_MFA_GRACE
        })
}

fn headless_total_timeout(gui_available: bool, mfa_grace: Duration) -> Duration {
    let base = if gui_available {
        HEADLESS_FG_TOTAL_TIMEOUT
    } else {
        HEADLESS_BG_TOTAL_TIMEOUT
    };
    base.max(HEADLESS_INITIAL_TIMEOUT + mfa_grace + Duration::from_secs(5))
}

fn has_graphical_display() -> bool {
    env::var_os("WAYLAND_DISPLAY").is_some_and(|v| !v.is_empty())
        || env::var_os("DISPLAY").is_some_and(|v| !v.is_empty())
}

struct BrowserAttempt<'a> {
    paths: &'a VpnPaths,
    profile_id: &'a str,
    browser: &'a str,
    profile_dir: &'a Path,
    portal_url: &'a str,
    parsed_portal: &'a ParsedUrl,
    headless: bool,
    timeout: Duration,
    mfa_grace: Duration,
    sign_in: Option<(String, String)>,
    clear_keyring_on_reject: bool,
    wait_retry: Option<Duration>,
    notify_on_slot: Option<&'a str>,
}

fn run_browser_attempt(
    attempt: BrowserAttempt<'_>,
    uerr: &Ui,
) -> Result<AttemptResult, VpnError> {
    let BrowserAttempt {
        paths,
        profile_id,
        browser,
        profile_dir,
        portal_url,
        parsed_portal,
        headless,
        timeout,
        mfa_grace,
        sign_in,
        clear_keyring_on_reject,
        wait_retry,
        notify_on_slot,
    } = attempt;
    let had_sign_in = sign_in.is_some();
    let (chrome, mut devtools) =
        launch_chrome(browser, profile_dir, portal_url, parsed_portal, headless)?;
    let chrome_pid = chrome.id();
    let mut form = AdfsSignIn::new(parsed_portal, sign_in);
    let allowed_domain = form.allowed_domain.clone();
    let mut noted_submit = false;
    let mut submitted_confirm_origin: Option<String> = None;
    let mut mfa_tracker = MfaStabilityTracker::default();
    let mut last_location: Option<String> = None;
    let mut entered_sso = false;
    let mut wait_retries: u32 = 0;
    let mut retry_at: Option<Instant> = None;
    let mut pending_nav: Option<(String, String)> = None;
    let mut notified_slot_opened = false;
    let mut started = Instant::now();
    let mut deadline = started + timeout;

    let outcome = (|| -> Result<AttemptResult, VpnError> {
        while Instant::now() < deadline {
            if STOP_REQUESTED.load(Ordering::Relaxed) {
                return Err(VpnError::Message("cancelled".to_string()));
            }
            let cookie_timeout = remaining_call_timeout(deadline, BROWSER_CALL_TIMEOUT);
            if let Some(dsid) = find_dsid(&mut devtools, &parsed_portal.host, cookie_timeout)? {
                return Ok(AttemptResult::Authenticated(dsid));
            }

            let browser_timeout = remaining_call_timeout(deadline, BROWSER_CALL_TIMEOUT);
            let Some(tabs) = list_page_tabs(&mut devtools, browser_timeout) else {
                thread::sleep(POLL_INTERVAL);
                continue;
            };
            if let Some(loc) = safe_page_location(&tabs) {
                last_location = Some(loc);
            }

            let step_timeout = remaining_call_timeout(deadline, PAGE_CALL_TIMEOUT);
            let progress = form.step(&mut devtools, &tabs, step_timeout).clone();
            if !noted_submit
                && matches!(
                    progress,
                    SignInProgress::WatchingSubmit { .. } | SignInProgress::PastPassword { .. }
                )
            {
                noted_submit = true;
                if !headless {
                    uerr.print_note_stderr("filled in stored sign-in; approve MFA if prompted", None);
                }
            }

            match progress {
                SignInProgress::PreExistingError => {
                    let msg = "sign-in page already shows an error; sign in manually";
                    if headless {
                        return Ok(AttemptResult::EscalateToGui {
                            reason: msg.to_string(),
                            keep_credentials: false,
                            waited_for_slot: wait_retries > 0,
                        });
                    }
                    uerr.print_warn_stderr(msg, None);
                    form.state = SignInProgress::Disabled;
                }
                SignInProgress::PasswordRejected => {
                    if clear_keyring_on_reject {
                        keyring_clear_sign_in(paths, profile_id);
                    }
                    let msg = "stored ID/password was rejected and has been cleared from the keyring";
                    if headless {
                        return Ok(AttemptResult::EscalateToGui {
                            reason: msg.to_string(),
                            keep_credentials: false,
                            waited_for_slot: wait_retries > 0,
                        });
                    }
                    uerr.print_warn_stderr(
                        msg,
                        Some("finish signing in, then run `dotfiles network vpn remember`"),
                    );
                    form.state = SignInProgress::Disabled;
                }
                SignInProgress::FillFailed => {
                    let msg = "could not fill in sign-in form; manual sign-in required";
                    if headless {
                        return Ok(AttemptResult::EscalateToGui {
                            reason: msg.to_string(),
                            keep_credentials: false,
                            waited_for_slot: wait_retries > 0,
                        });
                    }
                    uerr.print_warn_stderr(msg, None);
                    form.state = SignInProgress::Disabled;
                }
                _ => {}
            }

            // Once sign-in has left the portal host (ADFS/Duo) or submitted credentials,
            // never auto-retry a later `max-sessions` bounce (avoids re-triggering ADFS/Duo).
            let on_external_auth_host = tabs.iter().any(|(_, raw_url)| {
                parse_portal_url(raw_url)
                    .is_ok_and(|p| !p.host.eq_ignore_ascii_case(&parsed_portal.host))
            });
            if noted_submit || submitted_confirm_origin.is_some() || on_external_auth_host {
                entered_sso = true;
                retry_at = None;
                pending_nav = None;
                if wait_retries > 0 && !notified_slot_opened {
                    notified_slot_opened = true;
                    let noun = if wait_retries == 1 { "retry" } else { "retries" };
                    uerr.print_note_stderr(
                        &format!("portal slot opened after {wait_retries} {noun}; signing in..."),
                        None,
                    );
                    if !headless
                        && let Some(label) = notify_on_slot
                    {
                        maybe_notify(
                            &format!("{label} VPN"),
                            "Portal slot opened — complete sign-in in the login window",
                        );
                    }
                }
            }

            if !matches!(form.state, SignInProgress::WatchingSubmit { .. })
                && let Some(rej) = detect_ivanti_portal_rejection(&tabs, parsed_portal)
            {
                let recheck_timeout = remaining_call_timeout(deadline, BROWSER_CALL_TIMEOUT);
                if let Some(dsid) =
                    find_dsid(&mut devtools, &parsed_portal.host, recheck_timeout)?
                {
                    return Ok(AttemptResult::Authenticated(dsid));
                }
                if let Some(base_delay) = wait_retry
                    && rej.code == "max-sessions"
                    && !entered_sso
                {
                    if let Some((ref nav_tab, ref before_lid)) = pending_nav {
                        if *nav_tab == rej.target_id {
                            let lid_timeout = remaining_call_timeout(deadline, PAGE_CALL_TIMEOUT);
                            if tab_loader_id(&mut devtools, nav_tab, lid_timeout)?.as_deref()
                                == Some(before_lid.as_str())
                            {
                                thread::sleep(POLL_INTERVAL);
                                continue;
                            }
                        }
                        pending_nav = None;
                    }

                    let now = Instant::now();
                    match retry_at {
                        None => {
                            let delay = wait_retry_delay(base_delay);
                            retry_at = Some(now + delay);
                            deadline = (now + delay + timeout).max(deadline);
                            if wait_retries == 0 {
                                uerr.print_note_stderr(
                                    "portal full (max-sessions); retrying every ~5s until a slot opens (Ctrl-C to cancel)",
                                    None,
                                );
                            } else if wait_retries.is_multiple_of(5) {
                                uerr.print_note_stderr(
                                    &format!(
                                        "still waiting for a VPN slot ({wait_retries} retries)..."
                                    ),
                                    None,
                                );
                            }
                        }
                        Some(when) if now >= when => {
                            wait_retries += 1;
                            retry_at = None;
                            let nav_timeout = remaining_call_timeout(deadline, PAGE_CALL_TIMEOUT);
                            let before_lid = navigate_tab(
                                &mut devtools,
                                &rej.target_id,
                                portal_url,
                                nav_timeout,
                            )?;
                            pending_nav = before_lid.map(|lid| (rej.target_id.clone(), lid));
                            form.saw_loaded_page = false;
                            started = Instant::now();
                            deadline = started + timeout;
                        }
                        Some(_) => {}
                    }
                    thread::sleep(POLL_INTERVAL);
                    continue;
                }
                return Err(VpnError::Message(rej.message.to_string()));
            } else {
                retry_at = None;
                pending_nav = None;
            }

            if headless {
                let confirm_timeout = remaining_call_timeout(deadline, PAGE_CALL_TIMEOUT);
                match try_confirm_ivanti_session(
                    &mut devtools,
                    &tabs,
                    parsed_portal,
                    submitted_confirm_origin.as_deref(),
                    confirm_timeout,
                ) {
                    IvantiConfirmOutcome::Submitted(origin) => {
                        submitted_confirm_origin = Some(origin);
                        form.saw_loaded_page = true;
                    }
                    IvantiConfirmOutcome::ManualRequired => {
                        form.saw_loaded_page = true;
                        return Ok(AttemptResult::EscalateToGui {
                            reason: "existing VPN session confirmation requires manual action"
                                .to_string(),
                            keep_credentials: true,
                            waited_for_slot: wait_retries > 0,
                        });
                    }
                    IvantiConfirmOutcome::None => {}
                }

                let obs_page_timeout = remaining_call_timeout(deadline, PAGE_CALL_TIMEOUT);
                match observe_external_targets(
                    &mut devtools,
                    &tabs,
                    parsed_portal,
                    allowed_domain.as_deref(),
                    obs_page_timeout,
                ) {
                    ExternalTabState::NetworkError => {
                        return Err(VpnError::Message(
                            "portal or MFA page failed to load (network error)".to_string(),
                        ));
                    }
                    ExternalTabState::MfaReady(sig) => {
                        if mfa_tracker.observe_static(sig, Instant::now(), mfa_grace) {
                            return Ok(AttemptResult::EscalateToGui {
                                reason: "Duo interactive approval required".to_string(),
                                keep_credentials: true,
                                waited_for_slot: wait_retries > 0,
                            });
                        }
                    }
                    ExternalTabState::Loading | ExternalTabState::None => {
                        mfa_tracker.reset();
                    }
                }

                if !had_sign_in
                    && form.saw_loaded_page
                    && started.elapsed() >= HEADLESS_INITIAL_TIMEOUT
                {
                    return Ok(AttemptResult::EscalateToGui {
                        reason: "portal requires interactive sign-in".to_string(),
                        keep_credentials: false,
                        waited_for_slot: wait_retries > 0,
                    });
                }
            }

            thread::sleep(POLL_INTERVAL);
        }

        let suffix = last_location
            .map(|loc| format!(" (last page: {loc})"))
            .unwrap_or_default();
        if headless {
            // Do not convert a slow or stalled network load into a permanent `NeedsAuth`;
            // return a transient error so the supervisor retries with backoff.
            if !form.saw_loaded_page && !matches!(form.state, SignInProgress::PastPassword { .. }) {
                Err(VpnError::Message(format!(
                    "portal unreachable or timed out loading{suffix}"
                )))
            } else {
                Err(VpnError::Message(format!(
                    "headless sign-in timed out waiting for network navigation{suffix}"
                )))
            }
        } else {
            Err(VpnError::Message(format!(
                "no session from {} after {}s; gave up{suffix}",
                parsed_portal.host,
                timeout.as_secs()
            )))
        }
    })();

    close_chrome(chrome, devtools);

    match outcome {
        Err(VpnError::BrowserClosed) => {
            if profile_in_use(profile_dir, chrome_pid) {
                Err(VpnError::Message(
                    "Chrome is already running on this VPN profile (close the open login window and retry)"
                        .to_string(),
                ))
            } else {
                Err(VpnError::BrowserClosed)
            }
        }
        other => other,
    }
}

#[derive(Debug, Clone, Copy)]
pub struct AuthOptions {
    pub allow_gui: bool,
    pub interactive_timeout: Duration,
    pub wait_retry: Option<Duration>,
}

pub fn authenticate_portal(
    paths: &VpnPaths,
    profile: &ResolvedVpnProfile,
    browser: &str,
    profile_dir: &Path,
    options: AuthOptions,
    uerr: &Ui,
) -> Result<String, VpnError> {
    if profile.provider == VpnProviderKind::GlobalProtect {
        return Err(VpnError::Message(format!(
            "profile '{}' uses provider 'globalprotect' (reserved for PolyU; configure portal & SAML extractor once PolyU NetID is active)",
            profile.id
        )));
    }

    let parsed_portal = parse_portal_url(&profile.portal)?;
    if profile_in_use(profile_dir, 0) {
        return Err(VpnError::Message(
            "Chrome is already running on this VPN profile (close the open login window and retry)"
                .to_string(),
        ));
    }

    let sign_in = if profile.allow_stored_credentials {
        let creds = keyring_get_sign_in(&profile.id);
        profile.write_state(paths, |st| {
            st.credentials_stored = Some(creds.is_some());
        });
        creds
    } else {
        None
    };
    let gui_available = options.allow_gui && has_graphical_display();

    // 1. Silent `--headless=new` fast path whenever credentials exist (or when no GUI is allowed).
    let mfa_grace = headless_mfa_grace(gui_available);
    let gui_sign_in = if let Some(creds) = sign_in.clone() {
        let headless_timeout = headless_total_timeout(gui_available, mfa_grace);
        match run_browser_attempt(
            BrowserAttempt {
                paths,
                profile_id: &profile.id,
                browser,
                profile_dir,
                portal_url: &profile.portal,
                parsed_portal: &parsed_portal,
                headless: true,
                timeout: headless_timeout,
                mfa_grace,
                sign_in: Some(creds.clone()),
                clear_keyring_on_reject: true,
                wait_retry: options.wait_retry,
                notify_on_slot: None,
            },
            uerr,
        )? {
            AttemptResult::Authenticated(dsid) => return Ok(dsid),
            AttemptResult::EscalateToGui {
                reason,
                keep_credentials,
                waited_for_slot,
            } => {
                if !gui_available {
                    return Err(VpnError::NeedsAuth(reason));
                }
                if waited_for_slot {
                    maybe_notify(
                        &format!("{} VPN", profile.name),
                        &format!("Portal slot opened — {reason}"),
                    );
                }
                uerr.print_note_stderr(
                    &reason,
                    Some("opening compact login window (closes automatically once signed in)"),
                );
                keep_credentials.then_some(creds)
            }
        }
    } else if !gui_available {
        return Err(VpnError::NeedsAuth(
            "no stored sign-in; run `dotfiles network vpn remember`".to_string(),
        ));
    } else {
        uerr.print_note_stderr(
            "opening portal in Chrome",
            Some("sign in and approve Duo (run `dotfiles network vpn remember` to automate)"),
        );
        None
    };

    // 2. Interactive `--app=<url>` chromeless popup fallback when MFA or manual sign-in is required.
    match run_browser_attempt(
        BrowserAttempt {
            paths,
            profile_id: &profile.id,
            browser,
            profile_dir,
            portal_url: &profile.portal,
            parsed_portal: &parsed_portal,
            headless: false,
            timeout: options.interactive_timeout,
            mfa_grace,
            sign_in: gui_sign_in,
            clear_keyring_on_reject: true,
            wait_retry: options.wait_retry,
            notify_on_slot: gui_available.then_some(profile.name.as_str()),
        },
        uerr,
    )? {
        AttemptResult::Authenticated(dsid) => Ok(dsid),
        AttemptResult::EscalateToGui { reason, .. } => Err(VpnError::NeedsAuth(reason)),
    }
}

// --- NetworkManager openconnect integration --------------------------------

fn nmcli_capture(args: &[&str]) -> Result<(i32, String, String), VpnError> {
    if which("nmcli").is_none() {
        return Err(VpnError::Message(
            "nmcli not found; NetworkManager is required".to_string(),
        ));
    }
    Ok(run_capture("nmcli", args))
}

pub fn nm_connection_exists(conn_name: &str) -> bool {
    which("nmcli").is_some()
        && run_probe("nmcli", &["-g", "connection.id", "connection", "show", conn_name]).0 == 0
}

fn nm_connection_is_openconnect_vpn(conn_name: &str) -> bool {
    if which("nmcli").is_none() {
        return false;
    }
    let (rc_type, type_out, _) = run_probe(
        "nmcli",
        &["-g", "connection.type", "connection", "show", conn_name],
    );
    if rc_type != 0 || type_out.trim() != "vpn" {
        return false;
    }
    let (rc_svc, svc_out, _) = run_probe(
        "nmcli",
        &["-g", "vpn.service-type", "connection", "show", conn_name],
    );
    rc_svc == 0 && svc_out.trim() == "org.freedesktop.NetworkManager.openconnect"
}

pub fn nm_connection_state_checked(conn_name: &str) -> Result<Option<String>, VpnError> {
    let (rc, out, err) = run_probe("nmcli", &["-t", "-f", "NAME,STATE", "connection", "show", "--active"]);
    if rc != 0 {
        return Err(VpnError::Message(format!(
            "nmcli active connection query failed: {}",
            first_line(&err)
        )));
    }
    for line in out.lines() {
        if let Some((name, state)) = line.rsplit_once(':')
            && name == conn_name
        {
            return Ok(Some(state.to_string()));
        }
    }
    Ok(None)
}

pub fn nm_connection_state(conn_name: &str) -> Option<String> {
    nm_connection_state_checked(conn_name).ok().flatten()
}

pub fn nm_connection_address(conn_name: &str) -> Option<String> {
    which("nmcli")?;
    let (rc, out, _) = run_probe("nmcli", &["-g", "IP4.ADDRESS", "connection", "show", conn_name]);
    if rc != 0 || out.is_empty() {
        return None;
    }
    out.split('|')
        .next()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string)
}

pub fn nm_connection_dns(conn_name: &str) -> Vec<String> {
    if which("nmcli").is_none() {
        return Vec::new();
    }
    let (rc, out, _) = run_probe("nmcli", &["-g", "IP4.DNS", "connection", "show", conn_name]);
    if rc != 0 || out.is_empty() {
        return Vec::new();
    }
    out.replace('|', " ")
        .split_whitespace()
        .map(ToString::to_string)
        .collect()
}

fn current_username() -> String {
    if let Ok(u) = env::var("USER")
        && !u.is_empty()
    {
        return u;
    }
    run_probe("id", &["-un"]).1
}

fn resolve_disable_udp(force_tcp: bool) -> bool {
    force_tcp || env::var("DOTFILES_VPN_DISABLE_UDP").as_deref() == Ok("1")
}

fn ensure_nm_connection(profile: &ResolvedVpnProfile, force_tcp: bool) -> Result<(), VpnError> {
    let parsed = parse_portal_url(&profile.portal)?;
    let protocol = profile.provider.nm_protocol();
    let disable_udp_val = if resolve_disable_udp(force_tcp) {
        "yes"
    } else {
        "no"
    };

    if nm_connection_exists(&profile.name) {
        if !nm_connection_is_openconnect_vpn(&profile.name) {
            return Err(VpnError::Message(format!(
                "NetworkManager connection '{}' already exists and is not an OpenConnect VPN connection",
                profile.name
            )));
        }
        let proto_flag = format!("protocol={protocol}");
        let mut args = vec![
            "connection",
            "modify",
            &profile.name,
            "+vpn.data",
            &proto_flag,
        ];
        let udp_flag = format!("disable_udp={disable_udp_val}");
        if profile.provider.uses_ivanti_esp() {
            args.extend(["+vpn.data", &udp_flag]);
        }
        let (rc, _, err) = nmcli_capture(&args)?;
        if rc != 0 {
            return Err(VpnError::Message(format!(
                "could not update NetworkManager connection '{}': {}",
                profile.name,
                first_line(&err)
            )));
        }
        return Ok(());
    }

    let user = current_username();
    let user_perm = format!("user:{user}");
    // Default `disable_udp=no` enables UDP ESP to avoid TCP-over-TCP HoL blocking.
    // `*-flags=2` marks secrets volatile ("not saved" to disk).
    let vpn_data = if profile.provider.uses_ivanti_esp() {
        format!(
            "protocol={protocol}, gateway={}, disable_udp={disable_udp_val}, cookie-flags=2, gateway-flags=2, gwcert-flags=2",
            parsed.host
        )
    } else {
        format!(
            "protocol={protocol}, gateway={}, cookie-flags=2, gateway-flags=2, gwcert-flags=2",
            parsed.host
        )
    };

    let (rc, _, err) = nmcli_capture(&[
        "connection",
        "add",
        "type",
        "vpn",
        "con-name",
        &profile.name,
        "vpn-type",
        "openconnect",
        "connection.autoconnect",
        "no",
        "connection.permissions",
        &user_perm,
        "vpn.data",
        &vpn_data,
    ])?;
    if rc != 0 {
        return Err(VpnError::Message(format!(
            "could not create NetworkManager connection '{}': {} (run `dotfiles sync` to install network-manager-openconnect)",
            profile.name,
            first_line(&err)
        )));
    }
    Ok(())
}

fn recent_openconnect_log(since_epoch: u64) -> String {
    if which("journalctl").is_none() {
        return String::new();
    }
    let since_arg = format!("--since=@{since_epoch}");
    let (_, out, _) = run_probe(
        "journalctl",
        &[
            "--no-pager",
            "--output=cat",
            &since_arg,
            "_COMM=openconnect",
        ],
    );
    let lines: Vec<&str> = out.lines().rev().take(5).collect();
    if lines.is_empty() {
        return String::new();
    }
    let mut formatted = String::new();
    for line in lines.into_iter().rev() {
        formatted.push_str("\n  openconnect: ");
        formatted.push_str(line);
    }
    formatted
}

pub fn connect_nm(
    conn_name: &str,
    provider: VpnProviderKind,
    dsid: &str,
    portal_url: &str,
) -> Result<(), VpnError> {
    let Some(nmcli_bin) = which("nmcli") else {
        return Err(VpnError::Message(
            "nmcli not found; NetworkManager is required".to_string(),
        ));
    };
    connect_nm_with_bin(&nmcli_bin, conn_name, provider, dsid, portal_url)
}

fn connect_nm_with_bin(
    nmcli_bin: &Path,
    conn_name: &str,
    provider: VpnProviderKind,
    dsid: &str,
    portal_url: &str,
) -> Result<(), VpnError> {
    if dsid.is_empty() || dsid.chars().any(|c| c.is_control() || c == '\n' || c == '\r') {
        return Err(VpnError::Message(
            "portal session cookie contains unexpected control characters".to_string(),
        ));
    }

    // Feed secrets over an unlinked pipe so `DSID` never touches disk, argv, or env.
    // All four keys are supplied so nmcli never falls back to GNOME's broken auth dialog.
    let cookie_secret = provider.format_nm_cookie_secret(dsid);
    let secrets = format!(
        "vpn.secrets.cookie:{cookie_secret}\nvpn.secrets.gateway:{portal_url}\nvpn.secrets.gwcert:\nvpn.secrets.resolve:\n"
    );
    let (read_fd, write_fd) = create_cloexec_pipe()?;
    File::from(write_fd)
        .write_all(secrets.as_bytes())
        .map_err(|e| VpnError::Message(format!("could not write secrets pipe: {e}")))?;

    let raw_read = read_fd.as_raw_fd();
    let fd_path = format!("/dev/fd/{raw_read}");
    let started = now_epoch();

    let mut cmd = Command::new(nmcli_bin);
    cmd.args([
        "--wait",
        "60",
        "connection",
        "up",
        conn_name,
        "passwd-file",
        &fd_path,
    ])
    .stdin(Stdio::null())
    .stdout(Stdio::piped())
    .stderr(Stdio::piped());

    // SAFETY: Clears `FD_CLOEXEC` on `raw_read` strictly inside the forked `nmcli` child.
    unsafe {
        cmd.pre_exec(move || {
            if libc::fcntl(raw_read, libc::F_SETFD, 0) < 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        });
    }

    let out = cmd
        .output()
        .map_err(|e| VpnError::Message(format!("failed to execute nmcli: {e}")))?;
    drop(read_fd);

    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        return Err(VpnError::Message(format!(
            "NetworkManager could not connect: {}{}",
            first_line(&stderr),
            recent_openconnect_log(started)
        )));
    }
    Ok(())
}

pub fn disconnect_nm(conn_name: &str) -> Result<bool, VpnError> {
    if nm_connection_state(conn_name).is_none() {
        return Ok(false);
    }
    let (rc, _, err) = nmcli_capture(&["connection", "down", conn_name])?;
    if rc != 0 {
        return Err(VpnError::Message(format!(
            "could not disconnect '{conn_name}': {}",
            first_line(&err)
        )));
    }
    Ok(true)
}

// --- closed-loop DNS RTT probe & campus network detection ------------------

fn random_txid() -> [u8; 2] {
    let mut buf = [0u8; 2];
    if let Ok(mut fh) = File::open("/dev/urandom")
        && fh.read_exact(&mut buf).is_ok()
    {
        return buf;
    }
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.subsec_nanos())
        .unwrap_or(1)
        ^ std::process::id();
    [(nanos >> 8) as u8, (nanos & 0xff) as u8]
}

pub fn build_dns_query(qname: &str, txid: [u8; 2]) -> Vec<u8> {
    let mut pkt = Vec::with_capacity(64);
    pkt.extend_from_slice(&txid);
    // Standard recursive query: RD=1 (0x0100), QDCOUNT=1, AN/NS/AR=0.
    pkt.extend_from_slice(&[0x01, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00]);
    for label in qname.trim_end_matches('.').split('.') {
        let bytes = label.as_bytes();
        if !bytes.is_empty() && bytes.len() <= 63 {
            pkt.push(bytes.len() as u8);
            pkt.extend_from_slice(bytes);
        }
    }
    pkt.push(0); // root label
    pkt.extend_from_slice(&[0x00, 0x01, 0x00, 0x01]); // QTYPE=A (1), QCLASS=IN (1)
    pkt
}

/// Send a DNS A query to `server` (`ip` or `ip:port`) and verify a matching response TXID.
/// Returns the measured round-trip time in milliseconds, or `None` on timeout / invalid reply.
pub fn probe_dns_server(server: &str, qname: &str, timeout: Duration) -> Option<u64> {
    let target: SocketAddr = if let Ok(sa) = server.parse::<SocketAddr>() {
        sa
    } else if let Ok(ip) = server.parse::<IpAddr>() {
        SocketAddr::new(ip, 53)
    } else {
        return None;
    };

    let bind_addr = if target.is_ipv6() {
        "[::]:0"
    } else {
        "0.0.0.0:0"
    };
    let sock = UdpSocket::bind(bind_addr).ok()?;
    let _ = sock.set_write_timeout(Some(timeout));

    let txid = random_txid();
    let query = build_dns_query(qname, txid);
    let started = Instant::now();
    sock.send_to(&query, target).ok()?;

    let deadline = started + timeout;
    let mut buf = [0u8; 512];
    while Instant::now() < deadline {
        let rem = deadline.saturating_duration_since(Instant::now());
        if rem.is_zero() {
            break;
        }
        let _ = sock.set_read_timeout(Some(rem));
        match sock.recv_from(&mut buf) {
            Ok((n, src)) => {
                // Require QR=1 (response bit) and an exact transaction ID match from the server.
                if src == target
                    && n >= 12
                    && buf[0] == txid[0]
                    && buf[1] == txid[1]
                    && (buf[2] & 0x80) != 0
                {
                    return Some(started.elapsed().as_millis() as u64);
                }
            }
            Err(e)
                if e.kind() == io::ErrorKind::WouldBlock
                    || e.kind() == io::ErrorKind::TimedOut =>
            {
                break;
            }
            Err(_) => return None,
        }
    }
    None
}

pub fn probe_active_tunnel(profile: &ResolvedVpnProfile, budget: Duration) -> Option<u64> {
    let servers = nm_connection_dns(&profile.name);
    let qname = parse_portal_url(&profile.portal).ok()?.host;
    let deadline = Instant::now() + budget;
    for srv in servers {
        let rem = deadline.saturating_duration_since(Instant::now());
        if rem.is_zero() {
            break;
        }
        if let Some(rtt) = probe_dns_server(&srv, &qname, rem) {
            return Some(rtt);
        }
    }
    None
}

/// Pure `/sys/class/net` check for any UP tunnel interface (`vpn*` or `tun*`) with zero subprocesses.
fn has_up_tunnel_netdev() -> bool {
    let Ok(entries) = fs::read_dir("/sys/class/net") else {
        return false;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let name_str = name.to_string_lossy();
        if !name_str.starts_with("vpn") && !name_str.starts_with("tun") {
            continue;
        }
        let Ok(flags_txt) = fs::read_to_string(entry.path().join("flags")) else {
            continue;
        };
        let trimmed = flags_txt.trim().trim_start_matches("0x");
        if let Ok(flags) = u32::from_str_radix(trimmed, 16)
            && (flags & 0x1) != 0
        {
            return true;
        }
    }
    false
}

fn is_ensure_cache_fresh(rt: &VpnRuntimeFile, now: u64, tunnel_up: bool) -> bool {
    tunnel_up
        && rt.phase == "on"
        && rt
            .last_verified_epoch
            .is_some_and(|verified| now.saturating_sub(verified) <= ENSURE_FRESH_SECS)
}

/// Inspect `/proc/net/udp` (or `/proc/net/udp6`) text for an active connected UDP ESP
/// socket to remote port 4500 (`0x1194`).
pub fn parse_proc_net_udp_has_esp(content: &str) -> bool {
    for line in content.lines().skip(1) {
        let Some(rem_addr) = line.split_whitespace().nth(2) else {
            continue;
        };
        let Some((ip_hex, port_hex)) = rem_addr.split_once(':') else {
            continue;
        };
        if !ip_hex.is_empty()
            && ip_hex.bytes().any(|b| b != b'0')
            && u16::from_str_radix(port_hex, 16) == Ok(4500)
        {
            return true;
        }
    }
    false
}

fn detect_esp_udp_active() -> bool {
    for path in ["/proc/net/udp", "/proc/net/udp6"] {
        if let Ok(content) = fs::read_to_string(path)
            && parse_proc_net_udp_has_esp(&content)
        {
            return true;
        }
    }
    false
}

fn nm_vpn_udp_disabled(conn_name: &str) -> bool {
    if which("nmcli").is_none() {
        return false;
    }
    let (rc, out, _) = run_probe("nmcli", &["-g", "vpn.data", "connection", "show", conn_name]);
    if rc != 0 {
        return false;
    }
    out.contains("disable_udp = yes") || out.contains("disable_udp=yes")
}

fn parse_nm_vpn_data_field(vpn_data: &str, key: &str) -> Option<String> {
    for entry in vpn_data.split(',') {
        if let Some((k, v)) = entry.split_once('=')
            && k.trim() == key
        {
            let val = v.trim();
            if !val.is_empty() {
                return Some(val.to_string());
            }
        }
    }
    None
}

fn nm_vpn_protocol(conn_name: &str) -> Option<String> {
    which("nmcli")?;
    let (rc, out, _) = run_probe("nmcli", &["-g", "vpn.data", "connection", "show", conn_name]);
    if rc != 0 {
        return None;
    }
    parse_nm_vpn_data_field(&out, "protocol")
}

/// Classify whether a process `(comm, /proc/<pid>/cmdline)` represents an active
/// interactive SSH session or bulk TCP transfer (ignoring idle `ControlPersist`
/// mux daemons, `-G`/`-O` control invocations, and self-healing `waypipe` helpers).
pub fn is_busy_ssh_cmdline(comm: &str, cmdline_nul: &[u8]) -> bool {
    match comm.trim() {
        "scp" | "rsync" | "sftp" => true,
        "ssh" => {
            let args: Vec<&str> = cmdline_nul
                .split(|&b| b == 0)
                .filter(|s| !s.is_empty())
                .filter_map(|s| std::str::from_utf8(s).ok())
                .collect();
            if args.is_empty() {
                return false;
            }
            if args[0].contains("[mux]") {
                return false;
            }
            if args.iter().any(|a| *a == "-G" || *a == "-O" || a.contains("waypipe")) {
                return false;
            }
            true
        }
        _ => false,
    }
}

fn proc_status_real_uid(status_text: &str) -> Option<u32> {
    for line in status_text.lines() {
        if let Some(rest) = line.strip_prefix("Uid:") {
            return rest.split_whitespace().next()?.parse::<u32>().ok();
        }
    }
    None
}

fn has_active_tcp_ssh_or_transfer() -> bool {
    // SAFETY: `getuid` has no preconditions and always succeeds.
    let my_uid = unsafe { libc::getuid() };
    let Ok(entries) = fs::read_dir("/proc") else {
        return false;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name_str) = name.to_str() else {
            continue;
        };
        if !name_str.bytes().all(|b| b.is_ascii_digit()) {
            continue;
        }
        let dir = entry.path();
        let Ok(comm) = fs::read_to_string(dir.join("comm")) else {
            continue;
        };
        let comm_trim = comm.trim();
        if !matches!(comm_trim, "ssh" | "scp" | "rsync" | "sftp") {
            continue;
        }
        let Ok(status_txt) = fs::read_to_string(dir.join("status")) else {
            continue;
        };
        if proc_status_real_uid(&status_txt) != Some(my_uid) {
            continue;
        }
        let cmdline = fs::read(dir.join("cmdline")).unwrap_or_default();
        if is_busy_ssh_cmdline(comm_trim, &cmdline) {
            return true;
        }
    }
    false
}

/// Corroborate whether campus SSH is reachable *through the VPN* (not physical LAN) so a
/// campus DNS-only hiccup does not tear down an otherwise healthy tunnel.
fn campus_reachable_over_vpn(profile: &ResolvedVpnProfile) -> bool {
    campus_probe(profile, RouteKind::Vpn, Duration::from_millis(600))
}

pub fn tcp_probe_reachable(host_port: &str, timeout: Duration) -> bool {
    let Ok(addrs) = host_port.to_socket_addrs() else {
        return false;
    };
    for addr in addrs {
        if TcpStream::connect_timeout(&addr, timeout).is_ok() {
            return true;
        }
    }
    false
}

/// Resolve `(hostname, port)` from local `~/.ssh/config` via `ssh -G <alias>` without
/// hardcoding private campus IP addresses in this public repository.
fn resolve_ssh_campus_endpoint(ssh_alias: &str) -> Option<String> {
    let cfg = crate::ssh_config::resolve(&home_dir(), ssh_alias)?;
    let host = cfg.hostname;
    let port = cfg.port;
    // Ignore unresolved alias echoes or local ProxyJump loopback listeners.
    if host == ssh_alias || is_loopback_host(&host) {
        return None;
    }
    Some(match host.parse::<IpAddr>() {
        Ok(ip) => SocketAddr::new(ip, port).to_string(),
        Err(_) => format!("{host}:{port}"),
    })
}

// Route lookup and TCP connect must use the same address, but a failed
// IPv6 candidate must not prevent trying a working IPv4 destination.
fn campus_destinations(endpoint: Option<impl ToSocketAddrs>) -> impl Iterator<Item = SocketAddr> {
    endpoint
        .and_then(|s| s.to_socket_addrs().ok())
        .into_iter()
        .flatten()
        .filter(|a| campus_address(a.ip()))
}

fn campus_address(ip: IpAddr) -> bool {
    let ip = ip.to_canonical();
    !ip.is_loopback()
        && !ip.is_unspecified()
        && !matches!(ip, IpAddr::V4(v4) if v4.octets()[0] == 100 && (64..=127).contains(&v4.octets()[1]))
}

fn campus_endpoint(raw: &str) -> Option<String> {
    if let Ok(ip) = raw.parse::<IpAddr>() {
        return campus_address(ip).then(|| SocketAddr::new(ip, 22).to_string());
    }
    if let Ok(addr) = raw.parse::<SocketAddr>() {
        return (addr.port() != 0 && campus_address(addr.ip())).then(|| addr.to_string());
    }
    let (host, port) = match raw.rsplit_once(':') {
        Some((h, p)) if p.bytes().all(|b| b.is_ascii_digit()) => (h, p.parse::<u16>().ok()?),
        Some(_) => return None,
        None => (raw, 22),
    };
    let host = host.strip_suffix('.').unwrap_or(host);
    if port == 0
        || is_loopback_host(&host.to_ascii_lowercase())
        || host.bytes().all(|b| b == b'.' || b.is_ascii_digit())
        || host.len() > 253
        || !host.split('.').all(|label| {
            (1..=63).contains(&label.len())
                && !label.starts_with('-')
                && !label.ends_with('-')
                && label
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'-')
        })
    {
        return None;
    }
    Some(format!("{host}:{port}"))
}

fn resolve_campus_with(
    explicit: &str,
    alias: &str,
    mut ssh: impl FnMut(&str) -> Option<String>,
) -> Option<String> {
    // A configured endpoint is authoritative, even if invalid. Never fall back
    // to running SSH Match clauses when the operator supplied a physical probe.
    if !explicit.is_empty() {
        return campus_endpoint(explicit);
    }
    if alias.is_empty() {
        return None;
    }
    ssh(&format!("{alias}-campus"))
        .and_then(|s| campus_endpoint(&s))
        .or_else(|| ssh(alias).and_then(|s| campus_endpoint(&s)))
}

pub fn resolve_campus_probe_endpoint(profile: &ResolvedVpnProfile) -> Option<String> {
    resolve_campus_with(
        &profile.campus_probe_endpoint,
        &profile.campus_ssh_host,
        resolve_ssh_campus_endpoint,
    )
}

pub fn has_active_campus_vpn(vpns: &[String]) -> bool {
    if vpns.is_empty() {
        return false;
    }
    let (catalog, _) = load_local_catalog_and_configured();
    if let Some(report) = collect_vpn(vpns, &catalog, false) {
        return report
            .entries
            .iter()
            .any(|e| e.nm_state.as_deref() == Some("activated"));
    }
    false
}

pub fn resolve_ssh_campus_endpoint_pub(ssh_alias: &str) -> Option<String> {
    resolve_campus_with("", ssh_alias, resolve_ssh_campus_endpoint)
}

pub fn is_fast_path_ready(target: Option<&str>) -> bool {
    try_ensure_fast_path(target)
}

pub fn ensure_campus_for_wg(target: Option<&str>, probe: Option<String>) -> Result<i32> {
    cmd_vpn(Some(VpnAction::Ensure {
        target: target.map(str::to_string),
        probe,
    }))
}

fn parse_route_get_dev(out: &str) -> Option<&str> {
    let mut parts = out.split_whitespace();
    parts.find(|s| *s == "dev")?;
    parts.next()
}

fn is_physical_lan_dev(dev: &str) -> bool {
    !dev.is_empty()
        && dev != "lo"
        && !["mesh", "vpn", "tun", "tap", "wg", "ppp"]
            .iter()
            .any(|prefix| dev.starts_with(prefix))
}

#[derive(Debug, PartialEq, Eq)]
enum RouteKind {
    Physical,
    Vpn,
    Other,
}

fn classify_route(out: &str) -> RouteKind {
    match parse_route_get_dev(out) {
        Some(dev) if dev.starts_with("vpn") || dev.starts_with("tun") => RouteKind::Vpn,
        Some(dev) if is_physical_lan_dev(dev) => RouteKind::Physical,
        _ => RouteKind::Other,
    }
}

fn route_dev_kind(addr: SocketAddr) -> RouteKind {
    let family = if addr.is_ipv4() { "-4" } else { "-6" };
    let (rc, out, _) = run_probe(
        "ip",
        &[family, "-o", "route", "get", &addr.ip().to_string()],
    );
    if rc == 0 {
        classify_route(&out)
    } else {
        RouteKind::Other
    }
}

fn campus_probe(profile: &ResolvedVpnProfile, kind: RouteKind, timeout: Duration) -> bool {
    campus_destinations(resolve_campus_probe_endpoint(profile)).any(|addr| {
        route_dev_kind(addr) == kind && TcpStream::connect_timeout(&addr, timeout).is_ok()
    })
}

pub fn is_directly_on_campus(profile: &ResolvedVpnProfile, _nm_vpn_active: bool) -> bool {
    campus_probe(profile, RouteKind::Physical, Duration::from_millis(350))
}

fn has_non_vpn_default_route() -> bool {
    if which("ip").is_none() {
        return true;
    }
    let (rc, out, _) = run_probe("ip", &["-4", "route", "show", "default"]);
    if rc != 0 {
        return true;
    }
    out.lines().any(|line| {
        let tokens: Vec<&str> = line.split_whitespace().collect();
        !tokens.is_empty()
            && !tokens.windows(2).any(|w| {
                w[0] == "dev"
                    && (w[1].starts_with("vpn")
                        || w[1].starts_with("tun")
                        || w[1].starts_with("tap"))
            })
    })
}

// --- systemd user unit helpers & supervisor --------------------------------

fn unit_service_state(id: &str) -> (bool, String) {
    crate::platform::user_unit_state(&vpn_unit_name(id))
}

fn start_supervisor_unit(id: &str) -> bool {
    if which("systemctl").is_none() {
        return false;
    }
    let unit = vpn_unit_name(id);
    Command::new("systemctl")
        .args(["--user", "start", &unit])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

fn stop_supervisor_unit(id: &str) -> bool {
    if which("systemctl").is_none() {
        return false;
    }
    let unit = vpn_unit_name(id);
    let ok = Command::new("systemctl")
        .args(["--user", "stop", &unit])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false);
    let _ = Command::new("systemctl")
        .args(["--user", "reset-failed", &unit])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
    ok
}

fn maybe_notify(summary: &str, body: &str) {
    if !has_graphical_display() || which("notify-send").is_none() {
        return;
    }
    let _ = Command::new("notify-send")
        .args(["-a", "dotfiles", "-t", "5000", summary, body])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
}

fn acquire_supervisor_lock(paths: &VpnPaths, id: &str) -> Result<Option<File>, VpnError> {
    let path = paths.supervisor_lock_path(id);
    if let Some(parent) = path.parent() {
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(parent)
            .map_err(|e| VpnError::Message(format!("could not create lock dir: {e}")))?;
    }
    let fh = OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .mode(0o600)
        .open(&path)
        .map_err(|e| VpnError::Message(format!("could not open {}: {e}", path.display())))?;
    let rc = unsafe { libc::flock(fh.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
    if rc == 0 {
        return Ok(Some(fh));
    }
    let err = io::Error::last_os_error();
    if err.raw_os_error() == Some(libc::EWOULDBLOCK) || err.raw_os_error() == Some(libc::EAGAIN) {
        return Ok(None);
    }
    Err(VpnError::Message(format!(
        "could not lock {}: {err}",
        path.display()
    )))
}

fn acquire_connect_lock(paths: &VpnPaths, id: &str) -> Result<File, VpnError> {
    let path = paths.connect_lock_path(id);
    if let Some(parent) = path.parent() {
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(parent)
            .map_err(|e| VpnError::Message(format!("could not create lock dir: {e}")))?;
    }
    let fh = OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .mode(0o600)
        .open(&path)
        .map_err(|e| VpnError::Message(format!("could not open {}: {e}", path.display())))?;
    loop {
        let rc = unsafe { libc::flock(fh.as_raw_fd(), libc::LOCK_EX) };
        if rc == 0 {
            return Ok(fh);
        }
        let err = io::Error::last_os_error();
        if err.kind() == io::ErrorKind::Interrupted {
            if STOP_REQUESTED.load(Ordering::Relaxed) {
                return Err(VpnError::Message("cancelled".to_string()));
            }
            continue;
        }
        return Err(VpnError::Message(format!(
            "could not acquire connect lock {}: {err}",
            path.display()
        )));
    }
}

fn sleep_interruptible(total: Duration) {
    let deadline = Instant::now() + total;
    while !STOP_REQUESTED.load(Ordering::Relaxed) && Instant::now() < deadline {
        let step = (deadline - Instant::now()).min(Duration::from_millis(500));
        thread::sleep(step);
    }
}

fn can_reuse_active_tunnel(
    want_tcp: bool,
    nm_udp_disabled: impl FnOnce() -> bool,
    esp_udp_active: impl FnOnce() -> bool,
) -> bool {
    !want_tcp || (nm_udp_disabled() && !esp_udp_active())
}

#[derive(Debug, Clone, Copy)]
struct ConnectOptions {
    abort_on_mesh: bool,
    allow_gui: bool,
    force_tcp: bool,
    wait_retry: Option<Duration>,
}

fn connect_profile_unlocked(
    paths: &VpnPaths,
    profile: &ResolvedVpnProfile,
    options: ConnectOptions,
    uerr: &Ui,
) -> Result<Option<u64>, VpnError> {
    if profile.provider == VpnProviderKind::GlobalProtect {
        return Err(VpnError::Message(format!(
            "profile '{}' uses provider 'globalprotect' (reserved for PolyU; configure portal & SAML extractor once PolyU NetID is active)",
            profile.id
        )));
    }
    // Recheck while holding the connect lock so concurrent SSH panes or supervisor
    // retries share an already-healthy tunnel with matching transport.
    let want_tcp = resolve_disable_udp(options.force_tcp);
    if nm_connection_state(&profile.name).as_deref() == Some("activated")
        && can_reuse_active_tunnel(
            want_tcp,
            || nm_vpn_udp_disabled(&profile.name),
            detect_esp_udp_active,
        )
        && let Some(rtt) = probe_active_tunnel(profile, Duration::from_millis(800))
    {
        profile.write_state(paths, |st| {
            st.phase = "on".to_string();
            st.rtt_ms = Some(rtt);
            st.last_verified_epoch = Some(now_epoch());
            st.detail = None;
        });
        return Ok(Some(rtt));
    }

    if options.abort_on_mesh && mesh_dropin_present() {
        return Ok(None);
    }
    let browser = find_browser()?;
    ensure_nm_connection(profile, options.force_tcp)?;
    let profile_dir = paths.chrome_profile_dir(&profile.id);
    let dsid = authenticate_portal(
        paths,
        profile,
        &browser,
        &profile_dir,
        AuthOptions {
            allow_gui: options.allow_gui,
            interactive_timeout: INTERACTIVE_LOGIN_TIMEOUT,
            wait_retry: options.wait_retry,
        },
        uerr,
    )?;
    if options.abort_on_mesh && mesh_dropin_present() {
        return Ok(None);
    }
    connect_nm(&profile.name, profile.provider, &dsid, &profile.portal)?;
    let rtt = probe_active_tunnel(profile, PROBE_TIMEOUT);
    let verified = rtt.map(|_| now_epoch());
    profile.write_state(paths, |st| {
        st.phase = "on".to_string();
        st.rtt_ms = rtt;
        st.last_verified_epoch = verified;
        st.detail = None;
    });
    crate::wg::sync_wg_for_campus_change(true);
    Ok(rtt)
}

fn connect_profile_once(
    paths: &VpnPaths,
    profile: &ResolvedVpnProfile,
    options: ConnectOptions,
    uerr: &Ui,
) -> Result<Option<u64>, VpnError> {
    let _connect_lock = acquire_connect_lock(paths, &profile.id)?;
    connect_profile_unlocked(paths, profile, options, uerr)
}

fn cmd_supervise(target: &str) -> Result<i32> {
    install_signal_handlers();
    let paths = VpnPaths::from_env();
    let (catalog, configured) = load_local_catalog_and_configured();
    if !configured.iter().any(|id| id == target) {
        return Ok(0);
    }
    let profile = match resolve_profile(target, &catalog) {
        Ok(p) => p,
        Err(e) => {
            eprintln!("vpn-supervise({target}): {e}");
            return Ok(1);
        }
    };

    let _lock = match acquire_supervisor_lock(&paths, &profile.id) {
        Ok(Some(fh)) => fh,
        Ok(None) => return Ok(0), // another supervisor instance already holds the lock
        Err(e) => {
            eprintln!("vpn-supervise({}): {e}", profile.id);
            return Ok(1);
        }
    };

    let uerr = Ui::stderr();
    let mut last_probe: Option<Instant> = None;
    let mut backoff = Duration::from_secs(5);
    let mut esp_degraded_since: Option<Instant> = None;
    let mut notified_esp_degraded = false;
    let mut saw_esp_this_session = false;
    let mut esp_recovery_attempts: u32 = 0;
    let mut campus_standby_synced = false;

    while !STOP_REQUESTED.load(Ordering::Relaxed) {
        let nm_state = match nm_connection_state_checked(&profile.name) {
            Ok(st) => st,
            Err(e) => {
                eprintln!("vpn-supervise({}): {e}", profile.id);
                sleep_interruptible(SUPERVISE_TICK);
                continue;
            }
        };

        match nm_state.as_deref() {
            Some("activated") => {
                campus_standby_synced = false;
                if is_directly_on_campus(&profile, true) {
                    eprintln!(
                        "vpn-supervise({}): direct campus LAN detected; disconnecting tunnel into standby",
                        profile.id
                    );
                    if let Ok(_connect_lock) = acquire_connect_lock(&paths, &profile.id) {
                        let _ = disconnect_nm(&profile.name);
                        profile.write_state(&paths, |st| {
                            st.phase = "standby".to_string();
                            st.rtt_ms = None;
                            st.last_verified_epoch = None;
                            st.detail = Some("on campus network".to_string());
                        });
                    }
                    crate::wg::sync_wg_for_campus_change(true);
                    campus_standby_synced = true;
                    esp_degraded_since = None;
                    notified_esp_degraded = false;
                    saw_esp_this_session = false;
                    esp_recovery_attempts = 0;
                    last_probe = None;
                    sleep_interruptible(Duration::from_secs(15));
                    continue;
                }

                let due = match last_probe {
                    None => true,
                    Some(prev) => prev.elapsed() >= PROBE_INTERVAL,
                };

                if due {
                    last_probe = Some(Instant::now());
                    if let Some(rtt) = probe_active_tunnel(&profile, PROBE_TIMEOUT) {
                        backoff = Duration::from_secs(5);
                        let expect_esp = profile.provider.uses_ivanti_esp()
                            && !resolve_disable_udp(false)
                            && !nm_vpn_udp_disabled(&profile.name);
                        let esp_active = detect_esp_udp_active();
                        if !expect_esp || esp_active {
                            if expect_esp && esp_active {
                                saw_esp_this_session = true;
                                esp_recovery_attempts = 0;
                            }
                            esp_degraded_since = None;
                            notified_esp_degraded = false;
                            profile.write_state(&paths, |st| {
                                st.phase = "on".to_string();
                                st.rtt_ms = Some(rtt);
                                st.last_verified_epoch = Some(now_epoch());
                                st.detail = None;
                            });
                        } else {
                            let detail_msg = if saw_esp_this_session {
                                "ESP dropped to TLS fallback"
                            } else {
                                "running over TLS (UDP ESP unavailable)"
                            };
                            profile.write_state(&paths, |st| {
                                st.phase = "on".to_string();
                                st.rtt_ms = Some(rtt);
                                st.last_verified_epoch = Some(now_epoch());
                                st.detail = Some(detail_msg.to_string());
                            });
                            // Only attempt bounded idle recovery when ESP was previously active
                            // in this session and then dropped; never loop-disconnect on networks
                            // that block UDP :4500 altogether.
                            if saw_esp_this_session && esp_recovery_attempts < 1 {
                                let since = *esp_degraded_since.get_or_insert_with(Instant::now);
                                if since.elapsed() >= Duration::from_secs(ESP_DEGRADED_RECOVER_SECS) {
                                    if !has_active_tcp_ssh_or_transfer() && has_non_vpn_default_route() {
                                        if let Ok(_connect_lock) = acquire_connect_lock(&paths, &profile.id)
                                            && !detect_esp_udp_active()
                                            && !has_active_tcp_ssh_or_transfer()
                                        {
                                            eprintln!(
                                                "vpn-supervise({}): ESP degraded to TLS for >={}s while idle; cycling connection once to restore UDP ESP",
                                                profile.id, ESP_DEGRADED_RECOVER_SECS
                                            );
                                            esp_recovery_attempts += 1;
                                            saw_esp_this_session = false;
                                            let _ = disconnect_nm(&profile.name);
                                            profile.write_state(&paths, |st| {
                                                st.rtt_ms = None;
                                                st.last_verified_epoch = None;
                                            });
                                            esp_degraded_since = None;
                                            notified_esp_degraded = false;
                                            last_probe = None;
                                            continue;
                                        }
                                    } else if !notified_esp_degraded {
                                        maybe_notify(
                                            &format!("{} VPN", profile.name),
                                            "UDP ESP dropped to TLS fallback — will auto-recover once active SSH/transfer finishes",
                                        );
                                        notified_esp_degraded = true;
                                    }
                                }
                            }
                        }
                    } else {
                        // Invalidate ensure fast-path immediately on first missed probe.
                        profile.write_state(&paths, |st| {
                            st.last_verified_epoch = None;
                        });
                        if !has_non_vpn_default_route() {
                            sleep_interruptible(SUPERVISE_TICK);
                            continue;
                        }

                        // Fast confirmation rounds (~3s total) before taking recovery action.
                        let mut recovered_rtt = None;
                        for _ in 0..FAST_CONFIRM_ATTEMPTS {
                            if STOP_REQUESTED.load(Ordering::Relaxed) {
                                break;
                            }
                            thread::sleep(FAST_RETRY_DELAY);
                            if let Some(rtt) = probe_active_tunnel(&profile, PROBE_TIMEOUT) {
                                recovered_rtt = Some(rtt);
                                break;
                            }
                        }

                        if let Some(rtt) = recovered_rtt {
                            profile.write_state(&paths, |st| {
                                st.phase = "on".to_string();
                                st.rtt_ms = Some(rtt);
                                st.last_verified_epoch = Some(now_epoch());
                                st.detail = None;
                            });
                            sleep_interruptible(SUPERVISE_TICK);
                            continue;
                        }

                        if STOP_REQUESTED.load(Ordering::Relaxed) {
                            break;
                        }

                        // Serialize recovery and any teardown with `Ensure` via `connect_lock`.
                        let Ok(_connect_lock) = acquire_connect_lock(&paths, &profile.id) else {
                            sleep_interruptible(SUPERVISE_TICK);
                            continue;
                        };
                        if let Some(rtt) =
                            probe_active_tunnel(&profile, Duration::from_millis(1000))
                        {
                            profile.write_state(&paths, |st| {
                                st.phase = "on".to_string();
                                st.rtt_ms = Some(rtt);
                                st.last_verified_epoch = Some(now_epoch());
                                st.detail = None;
                            });
                            continue;
                        }
                        if campus_reachable_over_vpn(&profile) {
                            // Campus DNS hiccup while VPN data path is still passing TCP.
                            profile.write_state(&paths, |st| {
                                st.phase = "on".to_string();
                                st.last_verified_epoch = Some(now_epoch());
                                st.detail = None;
                            });
                            continue;
                        }

                        if !has_non_vpn_default_route() {
                            sleep_interruptible(SUPERVISE_TICK);
                            continue;
                        }
                        eprintln!(
                            "vpn-supervise({}): tunnel stalled; cycling dead connection",
                            profile.id
                        );
                        let _ = disconnect_nm(&profile.name);
                        profile.write_state(&paths, |st| {
                            st.rtt_ms = None;
                            st.last_verified_epoch = None;
                        });
                        last_probe = None;
                        continue;
                    }
                }
                sleep_interruptible(SUPERVISE_TICK);
            }
            Some("activating") => {
                sleep_interruptible(SUPERVISE_TICK);
            }
            _ => {
                esp_degraded_since = None;
                notified_esp_degraded = false;
                last_probe = None;

                if !has_non_vpn_default_route() {
                    campus_standby_synced = false;
                    saw_esp_this_session = false;
                    esp_recovery_attempts = 0;
                    profile.write_state(&paths, |st| {
                        st.phase = "waiting-network".to_string();
                        st.rtt_ms = None;
                        st.last_verified_epoch = None;
                        st.detail = Some("waiting for network route".to_string());
                    });
                    sleep_interruptible(SUPERVISE_TICK);
                    continue;
                }

                if is_directly_on_campus(&profile, false) {
                    saw_esp_this_session = false;
                    esp_recovery_attempts = 0;
                    profile.write_state(&paths, |st| {
                        st.phase = "standby".to_string();
                        st.rtt_ms = None;
                        st.last_verified_epoch = None;
                        st.detail = Some("on campus network".to_string());
                    });
                    if !campus_standby_synced {
                        crate::wg::sync_wg_for_campus_change(true);
                        campus_standby_synced = true;
                    }
                    sleep_interruptible(Duration::from_secs(15));
                    continue;
                }
                campus_standby_synced = false;

                // Background recovery strictly runs headless; never pop a GUI window unprompted.
                let keep_tcp = resolve_disable_udp(false) || nm_vpn_udp_disabled(&profile.name);
                eprintln!(
                    "vpn-supervise({}): reconnecting headless to {}",
                    profile.id, profile.portal
                );
                match connect_profile_once(
                    &paths,
                    &profile,
                    ConnectOptions {
                        abort_on_mesh: false,
                        allow_gui: false,
                        force_tcp: keep_tcp,
                        wait_retry: None,
                    },
                    &uerr,
                ) {
                    Ok(rtt) => {
                        eprintln!(
                            "vpn-supervise({}): connected (rtt={:?}ms)",
                            profile.id, rtt
                        );
                        last_probe = Some(Instant::now());
                        backoff = Duration::from_secs(5);
                    }
                    Err(VpnError::NeedsAuth(reason)) => {
                        eprintln!("vpn-supervise({}): paused ({reason})", profile.id);
                        profile.write_state(&paths, |st| {
                            st.phase = "needs-auth".to_string();
                            st.rtt_ms = None;
                            st.last_verified_epoch = None;
                            st.detail = Some(reason.clone());
                        });
                        maybe_notify(
                            &format!("{} VPN", profile.name),
                            &format!("{reason} — run `dotfiles network vpn on`"),
                        );
                        // Exit 0 so systemd `Restart=on-failure` does not loop on expired MFA.
                        return Ok(0);
                    }
                    Err(other) => {
                        eprintln!(
                            "vpn-supervise({}): reconnect failed ({other}); retrying in {}s",
                            profile.id,
                            backoff.as_secs()
                        );
                        profile.write_state(&paths, |st| {
                            st.phase = "retrying".to_string();
                            st.rtt_ms = None;
                            st.last_verified_epoch = None;
                            st.detail = Some(other.to_string());
                        });
                        sleep_interruptible(backoff);
                        backoff = (backoff * 2).min(Duration::from_secs(60));
                    }
                }
            }
        }
    }

    Ok(0)
}

// --- status snapshot & user CLI commands -----------------------------------

pub fn collect_vpn(
    configured_vpns: &[String],
    catalog: &BTreeMap<String, VpnProfileSpec>,
    live_probe_if_stale: bool,
) -> Option<VpnStatusReport> {
    let home = home_dir();
    let paths = VpnPaths::from_env();
    let template_present = home
        .join(".config/systemd/user")
        .join(VPN_TEMPLATE_UNIT)
        .is_file();
    if configured_vpns.is_empty() {
        return None;
    }

    let openconnect_plugin = openconnect_plugin_present();
    let browser = find_browser().ok();
    let now = now_epoch();

    let entries = configured_vpns
        .iter()
        .map(|id| {
            let resolved = resolve_profile(id, catalog).unwrap_or(ResolvedVpnProfile {
                id: id.clone(),
                name: id.clone(),
                provider: VpnProviderKind::IvantiPulse,
                portal: String::new(),
                campus_ssh_host: String::new(),
                campus_probe_endpoint: String::new(),
                allow_stored_credentials: false,
            });
            let (svc_active, service_state) = unit_service_state(id);
            let nm_state = nm_connection_state(&resolved.name);
            let address = if nm_state.as_deref() == Some("activated") {
                nm_connection_address(&resolved.name)
            } else {
                None
            };
            let transport = if nm_state.as_deref() == Some("activated") {
                Some(if detect_esp_udp_active() { "esp" } else { "tls" }.to_string())
            } else {
                None
            };

            let rt = read_runtime_state(&paths, id);
            let rt_fresh = now.saturating_sub(rt.updated_epoch) <= RUNTIME_FRESH_SECS;
            let mut rtt_ms = if nm_state.as_deref() == Some("activated") && rt_fresh {
                rt.rtt_ms
            } else {
                None
            };
            let mut probed_timeout = false;
            if nm_state.as_deref() == Some("activated") && rtt_ms.is_none() && live_probe_if_stale {
                rtt_ms = probe_active_tunnel(&resolved, Duration::from_millis(800));
                probed_timeout = rtt_ms.is_none();
            }

            let state = match nm_state.as_deref() {
                Some("activated") => {
                    if probed_timeout {
                        "stalled".to_string()
                    } else {
                        "on".to_string()
                    }
                }
                Some("activating") => "connecting".to_string(),
                _ if svc_active && rt.phase == "standby" => "standby".to_string(),
                _ if svc_active && (rt.phase == "retrying" || rt.phase == "waiting-network") => {
                    "connecting".to_string()
                }
                _ if rt.phase == "needs-auth" => "needs-auth".to_string(),
                _ => "off".to_string(),
            };

            let detail = match state.as_str() {
                "stalled" => Some("tunnel up in NetworkManager, but DNS probe timed out".to_string()),
                "standby" | "needs-auth" | "connecting" => rt.detail.clone(),
                "on" if transport.as_deref() == Some("tls") => rt.detail.clone(),
                _ => None,
            };

            let credentials_hint = rt.credentials_stored.unwrap_or_else(|| {
                paths.chrome_profile_dir(id).exists()
            });

            VpnEntry {
                id: id.clone(),
                name: resolved.name,
                provider: resolved.provider.as_str().to_string(),
                portal: resolved.portal,
                unit: vpn_unit_name(id),
                state,
                nm_state,
                service_state,
                address,
                rtt_ms,
                transport,
                credentials_hint,
                detail,
            }
        })
        .collect();

    Some(VpnStatusReport {
        template_present,
        openconnect_plugin,
        browser,
        entries,
    })
}

fn vpn_sysfs_iface_up() -> bool {
    let Ok(entries) = fs::read_dir("/sys/class/net") else {
        return false;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if !(name.starts_with("vpn") || name.starts_with("tun")) {
            continue;
        }
        let dir = entry.path();
        if let Ok(st) = fs::read_to_string(dir.join("operstate"))
            && st.trim() == "up"
        {
            return true;
        }
        if let Ok(flags) = fs::read_to_string(dir.join("flags"))
            && let Ok(val) =
                u32::from_str_radix(flags.trim().trim_start_matches("0x").trim_start_matches("0X"), 16)
            && (val & 0x1) != 0
        {
            return true;
        }
    }
    false
}

/// Zero-subprocess bootstrap VPN status for instant TUI first paint.
/// Reads only local unit presence, `/sys/class/net`, `/proc/net/udp`, and the
/// supervisor runtime JSON; live NetworkManager / systemd state hydrates asynchronously.
pub(crate) fn collect_vpn_bootstrap(
    configured_vpns: &[String],
    catalog: &BTreeMap<String, VpnProfileSpec>,
) -> Option<VpnStatusReport> {
    let home = home_dir();
    let paths = VpnPaths::from_env();
    let template_present = home
        .join(".config/systemd/user")
        .join(VPN_TEMPLATE_UNIT)
        .is_file();
    if configured_vpns.is_empty() {
        return None;
    }

    let openconnect_plugin = openconnect_plugin_present();
    let iface_up = vpn_sysfs_iface_up();
    let now = now_epoch();

    let entries = configured_vpns
        .iter()
        .map(|id| {
            let resolved = resolve_profile(id, catalog).unwrap_or(ResolvedVpnProfile {
                id: id.clone(),
                name: id.clone(),
                provider: VpnProviderKind::IvantiPulse,
                portal: String::new(),
                campus_ssh_host: String::new(),
                campus_probe_endpoint: String::new(),
                allow_stored_credentials: false,
            });
            let rt = read_runtime_state(&paths, id);
            let rt_fresh = now.saturating_sub(rt.updated_epoch) <= RUNTIME_FRESH_SECS;
            let state = if iface_up {
                "on".to_string()
            } else if rt_fresh && rt.phase == "standby" {
                "standby".to_string()
            } else if rt_fresh && matches!(rt.phase.as_str(), "retrying" | "waiting-network") {
                "connecting".to_string()
            } else if rt.phase == "needs-auth" {
                "needs-auth".to_string()
            } else {
                "off".to_string()
            };
            let transport = if state == "on" {
                Some(if detect_esp_udp_active() { "esp" } else { "tls" }.to_string())
            } else {
                None
            };
            let rtt_ms = if state == "on" && rt_fresh {
                rt.rtt_ms
            } else {
                None
            };
            let credentials_hint = rt.credentials_stored.unwrap_or_else(|| {
                paths.chrome_profile_dir(id).exists()
            });
            VpnEntry {
                id: id.clone(),
                name: resolved.name,
                provider: resolved.provider.as_str().to_string(),
                portal: resolved.portal,
                unit: vpn_unit_name(id),
                state,
                nm_state: iface_up.then(|| "activated".to_string()),
                service_state: "checking".to_string(),
                address: None,
                rtt_ms,
                transport,
                credentials_hint,
                detail: None,
            }
        })
        .collect();

    Some(VpnStatusReport {
        template_present,
        openconnect_plugin,
        browser: None,
        entries,
    })
}

fn single_target_id<'a>(explicit: Option<&'a str>, configured: &'a [String]) -> Result<&'a str, VpnError> {
    if let Some(id) = explicit {
        return Ok(id);
    }
    match configured {
        [only] => Ok(only),
        [] => Err(VpnError::Message("no VPN profiles configured".to_string())),
        many => Err(VpnError::Message(format!(
            "multiple VPN profiles configured ({}) — specify one explicitly",
            many.join(", ")
        ))),
    }
}

fn select_single_target(
    explicit: Option<&str>,
    configured: &[String],
    catalog: &BTreeMap<String, VpnProfileSpec>,
) -> Result<ResolvedVpnProfile, VpnError> {
    let profile = resolve_profile(single_target_id(explicit, configured)?, catalog)?;
    if !configured.iter().any(|c| c == &profile.id) {
        return Err(VpnError::Message(format!(
            "VPN profile '{}' is not selected on this machine", profile.id
        )));
    }
    Ok(profile)
}

struct TeardownTarget {
    id: String,
    name: String,
}

fn teardown_target(
    paths: &VpnPaths,
    id: &str,
    catalog: &BTreeMap<String, VpnProfileSpec>,
) -> Result<TeardownTarget, VpnError> {
    if !crate::provider_exec::valid_id(id, 64) {
        return Err(VpnError::Message(format!("invalid VPN profile id '{id}'")));
    }
    // Reconcile may retire the machine selection and catalog entry together.
    let name = match catalog.get(id) {
        Some(spec) if spec.name.is_empty() => id.to_string(),
        Some(spec) => spec.name.clone(),
        None => read_runtime_state(paths, id).connection_name.unwrap_or_else(|| id.to_string()),
    };
    Ok(TeardownTarget { id: id.to_string(), name })
}

fn disconnect_target(paths: &VpnPaths, target: &TeardownTarget) -> Result<bool, VpnError> {
    let changed = nm_connection_exists(&target.name) && disconnect_nm(&target.name)?;
    write_runtime_state(paths, &target.id, |st| {
        st.connection_name = Some(target.name.clone());
        st.phase = "off".to_string();
        st.rtt_ms = None;
        st.last_verified_epoch = None;
        st.detail = None;
    });
    Ok(changed)
}

pub fn set_vpn_targets_off(targets: &[String], catalog: &BTreeMap<String, VpnProfileSpec>) -> bool {
    let paths = VpnPaths::from_env();
    let mut all_ok = true;
    for id in targets {
        let Ok(target) = teardown_target(&paths, id, catalog) else {
            all_ok = false;
            continue;
        };
        let _ = stop_supervisor_unit(id);
        all_ok &= disconnect_target(&paths, &target).is_ok();
    }
    crate::wg::sync_wg_for_campus_change(false);
    all_ok
}

/// Zero-subprocess `<1ms` fast-path for SSH `Match ... exec "dotfiles network vpn ensure ..."`.
/// Runs before loading deployed data or invoking `nmcli`.
fn mesh_dropin_at(home: &Path) -> bool {
    home.join(crate::mesh::DROPIN).is_file()
}

pub fn mesh_dropin_present() -> bool {
    mesh_dropin_at(&home_dir())
}

fn try_ensure_fast_path(target: Option<&str>) -> bool {
    if mesh_dropin_present()
        || env::var("DOTFILES_AGENT_JAIL").as_deref() == Ok("1")
        || env::var("DOTFILES_VPN_AUTO").as_deref() == Ok("0")
        || env::var("DOTFILES_PASSIVE_PROBE").as_deref() == Ok("1")
    {
        return true;
    }
    let has_tty = env::var("DOTFILES_VPN_FORCE_TTY").as_deref() == Ok("1")
        || OpenOptions::new().read(true).open("/dev/tty").is_ok();
    if !has_tty {
        return true;
    }
    let Some(id) = target else {
        return false;
    };
    let paths = VpnPaths::from_env();
    let rt = read_runtime_state(&paths, id);
    is_ensure_cache_fresh(&rt, now_epoch(), has_up_tunnel_netdev())
}

pub fn cmd_vpn(action: Option<VpnAction>) -> Result<i32> {
    match action.unwrap_or(VpnAction::Status {
        json: false,
        target: None,
    }) {
        VpnAction::Status { json, target } => cmd_status(json, target.as_deref()),
        VpnAction::Supervise { target } => cmd_supervise(&target),
        VpnAction::Ensure { target, probe } => {
            if try_ensure_fast_path(target.as_deref()) {
                return Ok(0);
            }
            match run_user_action(VpnAction::Ensure { target, probe }) {
                Ok(code) => Ok(code),
                Err(e) => {
                    Ui::stderr().print_err_stderr("vpn", Some(&e.to_string()));
                    Ok(1)
                }
            }
        }
        other => match run_user_action(other) {
            Ok(code) => Ok(code),
            Err(e) => {
                Ui::stderr().print_err_stderr("vpn", Some(&e.to_string()));
                Ok(1)
            }
        },
    }
}

fn cmd_status(json_out: bool, explicit_target: Option<&str>) -> Result<i32> {
    let (catalog, mut configured) = load_catalog_and_configured();
    if let Some(t) = explicit_target {
        configured = vec![t.to_string()];
    }

    if configured.is_empty() && !json_out {
        println!("No VPN profiles configured.");
        return Ok(0);
    }
    let report = collect_vpn(&configured, &catalog, true).unwrap_or_else(|| VpnStatusReport {
        template_present: false,
        openconnect_plugin: openconnect_plugin_present(),
        browser: find_browser().ok(),
        entries: Vec::new(),
    });

    if json_out {
        println!("{}", serde_json::to_string_pretty(&report)?);
        return Ok(0);
    }

    let u = Ui::stdout();
    let sep = u.sep();
    u.print_header("vpn", Some("campus SSL VPN"), None);
    println!();

    for e in &report.entries {
        let (icon_kind, styled_state) = match e.state.as_str() {
            "on" => ("on", u.green("on")),
            "standby" => ("ok", u.cyan("standby")),
            "connecting" => ("warn", u.yellow("connecting")),
            "needs-auth" => ("warn", u.yellow("needs-auth")),
            "stalled" => ("warn", u.yellow("stalled")),
            _ => ("off", u.dim("off")),
        };
        let mut parts = vec![format!("{styled_state} {}", u.dim(&e.name))];
        if let Some(addr) = &e.address {
            parts.push(addr.clone());
        }
        if let Some(tr) = &e.transport {
            if tr == "esp" {
                parts.push(u.green("esp"));
            } else {
                parts.push(u.yellow(tr));
            }
        }
        if let Some(rtt) = e.rtt_ms {
            parts.push(u.green(&format!("{rtt} ms")));
        }
        parts.push(format!("{} {}", u.dim("unit"), e.service_state));
        if let Some(detail) = &e.detail {
            parts.push(u.yellow(detail));
        }
        u.print_status_row(icon_kind, &e.id, &parts.join(&sep));
    }

    println!();
    u.print_kv(
        "plugin",
        12,
        &if report.openconnect_plugin {
            u.green("network-manager-openconnect present")
        } else {
            u.yellow("missing (run `dotfiles sync`)")
        },
    );
    u.print_kv(
        "browser",
        12,
        report.browser.as_deref().unwrap_or("missing (install Google Chrome)"),
    );
    Ok(0)
}

fn run_user_action(action: VpnAction) -> Result<i32, VpnError> {
    let paths = VpnPaths::from_env();
    let u = Ui::stdout();
    let uerr = Ui::stderr();
    let (catalog, configured) = load_local_catalog_and_configured();

    match action {
        VpnAction::On { target, tcp, wait } => {
            install_signal_handlers();
            let profile = select_single_target(target.as_deref(), &configured, &catalog)?;
            let nm_state = nm_connection_state(&profile.name);
            let nm_active = nm_state.is_some();
            let want_tcp = resolve_disable_udp(tcp);
            let cur_tcp = nm_vpn_udp_disabled(&profile.name);
            let want_proto = profile.provider.nm_protocol();
            let proto_matches = nm_vpn_protocol(&profile.name)
                .as_deref()
                .is_none_or(|p| p == want_proto);
            let esp_ready = !profile.provider.uses_ivanti_esp() || want_tcp || detect_esp_udp_active();
            if nm_state.as_deref() == Some("activated")
                && want_tcp == cur_tcp
                && proto_matches
                && esp_ready
                && let Some(rtt) = probe_active_tunnel(&profile, Duration::from_millis(800))
            {
                if which("systemctl").is_some() && !start_supervisor_unit(&profile.id) {
                    uerr.print_warn_stderr(
                        &format!("could not start {}", vpn_unit_name(&profile.id)),
                        None,
                    );
                }
                let addr = nm_connection_address(&profile.name).unwrap_or_default();
                u.print_status_row(
                    "on",
                    &profile.id,
                    &format!("already connected ({addr} · {rtt} ms)"),
                );
                return Ok(0);
            }

            if is_directly_on_campus(&profile, nm_active) {
                profile.write_state(&paths, |st| {
                    st.phase = "standby".to_string();
                    st.rtt_ms = None;
                    st.last_verified_epoch = None;
                    st.detail = Some("on campus network".to_string());
                });
                let sup_ok = start_supervisor_unit(&profile.id);
                if which("systemctl").is_some() && !sup_ok {
                    uerr.print_warn_stderr(
                        &format!("could not start {}", vpn_unit_name(&profile.id)),
                        None,
                    );
                }
                u.print_ok(
                    &format!("vpn {} standby", profile.id),
                    Some("already on campus LAN — supervisor armed for off-campus transitions"),
                );
                crate::wg::sync_wg_for_campus_change(true);
                return Ok(0);
            }

            if nm_active && (want_tcp != cur_tcp || !proto_matches || !esp_ready) {
                let _connect_lock = acquire_connect_lock(&paths, &profile.id)?;
                let _ = disconnect_nm(&profile.name);
            }

            let rtt = connect_profile_once(
                &paths,
                &profile,
                ConnectOptions {
                    abort_on_mesh: false,
                    allow_gui: true,
                    force_tcp: want_tcp,
                    wait_retry: wait.then_some(WAIT_RETRY_BASE),
                },
                &uerr,
            )?;
            if which("systemctl").is_some() && !start_supervisor_unit(&profile.id) {
                uerr.print_warn_stderr(
                    &format!("connected, but could not start {}", vpn_unit_name(&profile.id)),
                    None,
                );
            }
            let addr = nm_connection_address(&profile.name).unwrap_or_else(|| "up".to_string());
            let detail = match rtt {
                Some(ms) => format!("{} · {addr} · {ms} ms", profile.name),
                None => format!("{} · {addr}", profile.name),
            };
            u.print_ok(&format!("vpn {} on", profile.id), Some(&detail));
            Ok(0)
        }
        VpnAction::Off { target } => {
            let ids = target.as_ref().map(std::slice::from_ref).unwrap_or(&configured);
            if ids.is_empty() {
                return Ok(0);
            }
            let mut any_changed = false;
            for id in ids {
                let p = teardown_target(&paths, id, &catalog)?;
                let (was_svc, _) = unit_service_state(&p.id);
                if !stop_supervisor_unit(&p.id) && was_svc {
                    uerr.print_warn_stderr(
                        &format!("could not stop {}", vpn_unit_name(&p.id)),
                        None,
                    );
                }
                let was_nm = disconnect_target(&paths, &p)?;
                if was_svc || was_nm {
                    any_changed = true;
                }
            }
            let joined = ids.join(", ");
            crate::wg::sync_wg_for_campus_change(false);
            if any_changed {
                u.print_ok("vpn off", Some(&joined));
            } else {
                u.print_status_row("off", "vpn", &u.dim(&format!("already disconnected ({joined})")));
            }
            Ok(0)
        }
        VpnAction::Toggle { target } => {
            let profile = select_single_target(target.as_deref(), &configured, &catalog)?;
            let (svc_active, _) = unit_service_state(&profile.id);
            let nm_up = nm_connection_state(&profile.name).is_some();
            if svc_active || nm_up {
                run_user_action(VpnAction::Off {
                    target: Some(profile.id),
                })
            } else {
                run_user_action(VpnAction::On {
                    target: Some(profile.id),
                    tcp: false,
                    wait: false,
                })
            }
        }
        VpnAction::Remember { target, rbw } => {
            let profile = select_single_target(target.as_deref(), &configured, &catalog)?;
            let (user, password) = if let Some(item) = rbw {
                let strict_data = deployed_context_strict(&home_dir())
                    .map(|(_, d)| d)
                    .unwrap_or_default();
                require_personal(&strict_data)?;
                fetch_rbw_sign_in(&item)?
            } else {
                if !io::stdin().is_terminal() {
                    return Err(VpnError::Message(
                        "remember reads from an interactive terminal (or pass `--rbw <item>`)".to_string(),
                    ));
                }
                print!("{} ID: ", profile.name);
                io::stdout()
                    .flush()
                    .map_err(|e| VpnError::Message(e.to_string()))?;
                let mut user_line = String::new();
                io::stdin()
                    .read_line(&mut user_line)
                    .map_err(|e| VpnError::Message(e.to_string()))?;
                let u_trimmed = user_line.trim().to_string();
                let pw = prompt_password_tty(&format!("{} password: ", profile.name))?;
                if u_trimmed.is_empty() || pw.is_empty() {
                    return Err(VpnError::Message(
                        "nothing stored: both an ID and a password are required".to_string(),
                    ));
                }
                (u_trimmed, pw)
            };

            keyring_store_sign_in(&paths, &profile.id, &profile.name, &user, &password)?;
            u.print_ok(
                &format!("vpn {} credentials saved", profile.id),
                Some("stored in login keyring — headless sign-in active"),
            );
            Ok(0)
        }
        VpnAction::Forget { target } => {
            let id = single_target_id(target.as_deref(), &configured)?;
            let profile = teardown_target(&paths, id, &catalog)?;
            let profile_dir = paths.chrome_profile_dir(&profile.id);
            if profile_in_use(&profile_dir, 0) {
                return Err(VpnError::Message(
                    "a Chrome login window is still open; close it before running forget"
                        .to_string(),
                ));
            }

            let _ = stop_supervisor_unit(&profile.id);
            let mut removed = Vec::new();
            if nm_connection_exists(&profile.name) {
                if !nm_connection_is_openconnect_vpn(&profile.name) {
                    return Err(VpnError::Message(format!(
                        "refusing to delete non-OpenConnect VPN NetworkManager connection '{}'",
                        profile.name
                    )));
                }
                let (rc, _, err) = nmcli_capture(&["connection", "delete", &profile.name])?;
                if rc != 0 {
                    return Err(VpnError::Message(format!(
                        "could not delete NetworkManager connection '{}': {}",
                        profile.name,
                        first_line(&err)
                    )));
                }
                removed.push(format!("NetworkManager connection '{}'", profile.name));
            }
            if profile_dir.exists() {
                fs::remove_dir_all(&profile_dir)
                    .map_err(|e| VpnError::Message(format!("could not remove profile: {e}")))?;
                removed.push("browser profile".to_string());
            }
            if keyring_clear_sign_in(&paths, &profile.id) {
                removed.push("stored keyring sign-in".to_string());
            }
            let _ = fs::remove_file(paths.runtime_state_path(&profile.id));

            if removed.is_empty() {
                u.print_status_row("off", &profile.id, &u.dim("nothing to remove"));
            } else {
                u.print_ok(
                    &format!("vpn {} forgotten", profile.id),
                    Some(&removed.join(", ")),
                );
            }
            Ok(0)
        }
        VpnAction::Logs { target, lines } => {
            let profile = select_single_target(target.as_deref(), &configured, &catalog)?;
            if which("journalctl").is_none() {
                return Err(VpnError::Message("journalctl not found on PATH".to_string()));
            }
            let unit = vpn_unit_name(&profile.id);
            let n_str = lines.to_string();
            u.print_header("vpn logs", Some(&unit), None);
            let _ = Command::new("journalctl")
                .args(["--user", "-u", &unit, "-n", &n_str, "--no-pager"])
                .status();
            println!();
            u.print_step("openconnect", None);
            let _ = Command::new("journalctl")
                .args(["-b", "-n", &n_str, "--no-pager", "_COMM=openconnect"])
                .status();
            Ok(0)
        }
        VpnAction::Ensure { target, probe } => {
            // Residual SSH drop-ins must not reactivate deselected profiles.
            if mesh_dropin_present() || configured.is_empty()
                || target.as_ref().is_some_and(|id| !configured.contains(id))
                || env::var("DOTFILES_AGENT_JAIL").as_deref() == Ok("1")
                || env::var("DOTFILES_VPN_AUTO").as_deref() == Ok("0")
                || env::var("DOTFILES_PASSIVE_PROBE").as_deref() == Ok("1")
            {
                return Ok(0);
            }
            let has_tty = env::var("DOTFILES_VPN_FORCE_TTY").as_deref() == Ok("1")
                || OpenOptions::new().read(true).open("/dev/tty").is_ok();
            if !has_tty {
                return Ok(0);
            }

            let profile = select_single_target(target.as_deref(), &configured, &catalog)?;
            let endpoint = probe.as_deref().and_then(campus_endpoint)
                .or_else(|| resolve_campus_probe_endpoint(&profile));
            let targets: Vec<_> = campus_destinations(endpoint).collect();
            let reachable = || targets.iter().any(|addr| {
                TcpStream::connect_timeout(addr, Duration::from_millis(350)).is_ok()
            });
            if reachable() {
                return Ok(0);
            }

            // Mesh may have taken over while another VPN operation held the lock.
            let _connect_lock = acquire_connect_lock(&paths, &profile.id)?;
            if mesh_dropin_present() {
                return Ok(0);
            }
            if reachable() {
                return Ok(0);
            }
            if let Some(rtt) = probe_active_tunnel(&profile, Duration::from_millis(1200)) {
                profile.write_state(&paths, |st| {
                    st.phase = "on".to_string();
                    st.rtt_ms = Some(rtt);
                    st.last_verified_epoch = Some(now_epoch());
                    st.detail = None;
                });
                return Ok(0);
            }

            // Mesh can take over during the post-lock probes or the NM query.
            if mesh_dropin_present() {
                return Ok(0);
            }
            if nm_connection_state_checked(&profile.name)?.as_deref() == Some("activated") {
                if mesh_dropin_present() {
                    return Ok(0);
                }
                let _ = nmcli_capture(&["connection", "down", &profile.name]);
                profile.write_state(&paths, |st| {
                    st.rtt_ms = None;
                    st.last_verified_epoch = None;
                });
            }

            if mesh_dropin_present() {
                return Ok(0);
            }
            uerr.print_note_stderr(
                &format!("connecting {} VPN...", profile.name),
                None,
            );
            let options = ConnectOptions {
                abort_on_mesh: true,
                allow_gui: true,
                force_tcp: false,
                wait_retry: None,
            };
            let rtt = connect_profile_unlocked(&paths, &profile, options, &uerr)?;
            if options.abort_on_mesh && mesh_dropin_present() {
                return Ok(0);
            }
            if which("systemctl").is_some() && !start_supervisor_unit(&profile.id) {
                uerr.print_warn_stderr(
                    &format!("connected, but could not start {}", vpn_unit_name(&profile.id)),
                    None,
                );
            }
            if let Some(ms) = rtt {
                uerr.print_note_stderr(
                    &format!("{} VPN connected ({ms} ms)", profile.name),
                    None,
                );
            }
            Ok(0)
        }
        VpnAction::Status { .. } | VpnAction::Supervise { .. } => Ok(0),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;
    use std::sync::{Arc, Mutex};

    #[test]
    fn campus_probe_prefers_explicit_then_rescue_and_never_mesh() {
        for (raw, want) in [
            ("probe.invalid", "probe.invalid:22"),
            ("192.0.2.1:2345", "192.0.2.1:2345"),
            ("100.63.255.255", "100.63.255.255:22"),
            ("100.128.0.0", "100.128.0.0:22"),
        ] {
            assert_eq!(
                resolve_campus_with(raw, "peer", |_| panic!("unexpected SSH")).as_deref(),
                Some(want)
            );
        }
        for bad in [
            "localhost",
            "127.1.0.2",
            "::1",
            "[::ffff:100.64.0.1]:22",
            "probe.invalid\n",
            "100.64.0.0",
            "100.127.255.255:22",
            "peer:0",
            "peer:65536",
            "-oBad",
        ] {
            assert!(
                resolve_campus_with(bad, "peer", |_| panic!("unexpected SSH")).is_none(),
                "{bad:?}"
            );
        }
        assert_eq!(
            resolve_campus_with("", "peer", |s| {
                assert_eq!(s, "peer-campus");
                Some("192.0.2.2:2222".into())
            })
            .as_deref(),
            Some("192.0.2.2:2222")
        );
        for rescue in [None, Some("100.64.10.1:22")] {
            let mut calls = Vec::new();
            assert_eq!(
                resolve_campus_with("", "peer", |s| {
                    calls.push(s.to_string());
                    if s == "peer" {
                        Some("192.0.2.3:22".into())
                    } else {
                        rescue.map(str::to_owned)
                    }
                })
                .as_deref(),
                Some("192.0.2.3:22")
            );
            assert_eq!(calls, ["peer-campus", "peer"]);
        }
        assert!(resolve_campus_with("", "peer", |_| Some("100.64.11.2:22".into())).is_none());
    }

    #[test]
    fn ensure_rechecks_mesh_after_waiting_for_connect_lock() {
        if env::var_os("TEST_MESH_LOCK_CHILD").is_some() {
            let action = VpnAction::Ensure {
                target: Some("sample".into()),
                probe: None,
            };
            assert_eq!(cmd_vpn(Some(action)).unwrap(), 0);
            return;
        }
        let home = env::temp_dir().join(format!("mesh-lock-{}", std::process::id()));
        let config = home.join(".config/dotfiles/context.json");
        fs::create_dir_all(config.parent().unwrap()).unwrap();
        let mut context = json!({
            "schema_version":2,"source_dir":"source","working_tree":"home","host":"first",
            "hosts":{"first":{"bundles":[]}}
        });
        context["generation"] = json!(crate::infra::canonical_generation(
            &serde_json::from_value(context.clone()).unwrap()
        ).unwrap());
        fs::write(&config, context.to_string()).unwrap();
        fs::set_permissions(&config, fs::Permissions::from_mode(0o600)).unwrap();
        let fleet = config.with_file_name("fleet.json");
        context["vpns"] = json!({"sample": {
            "clients":["first"], "name":"sample", "provider":"ivanti-nc",
            "portal":"https://vpn.invalid", "campus_ssh_host":"first"
        }});
        fs::write(&fleet, context.to_string()).unwrap();
        fs::set_permissions(&fleet, fs::Permissions::from_mode(0o600)).unwrap();
        let nmcli = home.join("nmcli");
        fs::write(
            &nmcli,
            "#!/bin/sh\necho called >> \"$HOME/calls\"\nexit 1\n",
        )
        .unwrap();
        fs::set_permissions(&nmcli, fs::Permissions::from_mode(0o755)).unwrap();
        let paths = VpnPaths::under_root(&home);
        let lock = acquire_connect_lock(&paths, "sample").unwrap();
        let mut command = Command::new(env::current_exe().unwrap());
        command
            .args([
                "--exact",
                "vpn::tests::ensure_rechecks_mesh_after_waiting_for_connect_lock",
            ])
            .env_clear()
            .env("HOME", &home)
            .env("PATH", &home)
            .env("TEST_MESH_LOCK_CHILD", "1")
            .env("DOTFILES_VPN_FORCE_TTY", "1");
        let mut child = command.spawn().unwrap();
        let fds = format!("/proc/{}/fd", child.id());
        let deadline = Instant::now() + Duration::from_secs(3);
        while !fs::read_dir(&fds).unwrap().flatten().any(|fd| {
            fs::read_link(fd.path()).is_ok_and(|p| p == paths.connect_lock_path("sample"))
        }) {
            assert!(child.try_wait().unwrap().is_none() && Instant::now() < deadline);
            thread::sleep(Duration::from_millis(10));
        }
        let dropin = home.join(crate::mesh::DROPIN);
        fs::create_dir_all(dropin.parent().unwrap()).unwrap();
        fs::write(&dropin, "# Managed by dotfiles network mesh\n").unwrap();
        drop(lock);
        assert!(child.wait().unwrap().success());
        assert!(!home.join("calls").exists());

        // Publish from a probe or the inner reuse query. No NM, browser,
        // or supervisor command may follow takeover.
        fs::write(
            &nmcli,
            r#"#!/bin/sh
echo "$0 $*" >> "$HOME/calls"
case "$*" in
    *IP4.DNS*) [ "$TAKEOVER" = dns ] || exit 0 ;;
    *NAME,STATE*)
        if [ "$TAKEOVER" = reuse ]; then
            echo "sample:inactive"
            [ -e "$HOME/queried" ] || { : > "$HOME/queried"; exit 0; }
        else
            echo "sample:$TAKEOVER"
        fi ;;
    *) exit 1 ;;
esac
echo '# Managed by dotfiles network mesh' > "$HOME/.ssh/config.d/10-dotfiles-mesh.conf"
"#,
        )
        .unwrap();
        for tool in ["google-chrome", "systemctl"] {
            fs::hard_link(&nmcli, home.join(tool)).unwrap();
        }
        for (phase, expected) in [("dns", 1), ("activated", 2), ("inactive", 2), ("reuse", 3)] {
            fs::remove_file(&dropin).unwrap();
            fs::write(home.join("calls"), "").unwrap();
            assert!(command.env("TAKEOVER", phase).status().unwrap().success());
            assert!(dropin.is_file());
            let calls = fs::read_to_string(home.join("calls")).unwrap();
            assert_eq!(calls.lines().count(), expected, "{phase}: {calls}");
            assert!(!calls.contains("connection down"));
        }
        fs::remove_dir_all(home).unwrap();
    }

    #[test]
    fn campus_candidates_keep_both_families_and_skip_overlay_addresses() {
        let answers: [SocketAddr; 4] = [
            "[2001:db8::1]:22".parse().unwrap(),
            "100.64.10.1:22".parse().unwrap(),
            "127.0.0.1:22".parse().unwrap(),
            "192.0.2.1:22".parse().unwrap(),
        ];
        let targets: Vec<_> = campus_destinations(Some(&answers[..])).collect();
        assert_eq!(targets, [answers[0], answers[3]]);
    }

    #[test]
    fn physical_route_and_mesh_ensure_guard() {
        assert!(
            parse_route_get_dev("192.0.2.1 via 192.0.2.2 dev wlan0 src 192.0.2.3")
                .is_some_and(is_physical_lan_dev)
        );
        assert_eq!(classify_route("unreachable"), RouteKind::Other);
        for dev in ["mesh0", "wg0", "lo", "tap1", "ppp0"] {
            assert_eq!(classify_route(&format!("dev {dev}")), RouteKind::Other);
        }
        for dev in ["vpn0", "tun2"] {
            assert_eq!(classify_route(&format!("dev {dev}")), RouteKind::Vpn);
        }
        assert_eq!(classify_route("dev wlan0"), RouteKind::Physical);
        for dev in [
            "mesh0",
            "mesh-test",
            "lo",
            "vpn0",
            "tun1",
            "tap0",
            "wg0",
            "ppp0",
        ] {
            assert!(!is_physical_lan_dev(dev));
        }
        let home = std::env::temp_dir().join(format!("vpn-mesh-test-{}", std::process::id()));
        let file = home.join(crate::mesh::DROPIN);
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        assert!(!mesh_dropin_at(&home));
        fs::write(&file, "").unwrap();
        assert!(mesh_dropin_at(&home));
        fs::remove_dir_all(home).unwrap();
    }

    #[test]
    fn url_and_domain_boundaries_enforce_https_and_suffix_rules() {
        let portal = parse_portal_url("https://sslvpn.example.edu").expect("valid https url");
        assert_eq!(portal.scheme, "https");
        assert_eq!(portal.host, "sslvpn.example.edu");
        assert_eq!(portal.port, None);
        assert_eq!(login_domain(&portal.host).as_deref(), Some("example.edu"));

        // Plain http is rejected for non-loopback hosts, allowed on *.localhost for stand-in tests.
        assert!(parse_portal_url("http://sslvpn.example.edu").is_err());
        let local = parse_portal_url("http://sslvpn.example.localhost:43210/").expect("loopback http");
        assert_eq!(local.scheme, "http");
        assert_eq!(local.host, "sslvpn.example.localhost");
        assert_eq!(local.port, Some(43210));
        assert_eq!(login_domain(&local.host).as_deref(), Some("example.localhost"));

        // Raw IPs and single-label suffixes never get autofill domains.
        assert_eq!(login_domain("127.0.0.1"), None);
        assert_eq!(login_domain("example.edu"), None);

        // Control characters / newlines rejected so nmcli secrets cannot be injected.
        assert!(parse_portal_url("https://sslvpn.example.edu\nfoo:bar").is_err());

        // Cookie domain matching follows RFC 6265: host-only must match exact portal host;
        // leading-dot domain cookies match portal host or its parent domain only.
        let cookies = vec![
            json!({"name": "DSID", "domain": "evil-sslvpn.example.edu", "value": "bad1"}),
            json!({"name": "DSID", "domain": "example.edu", "value": "bad2"}),
            json!({"name": "DSID", "domain": "child.sslvpn.example.edu", "value": "bad3"}),
            json!({"name": "DSLastAccess", "domain": "sslvpn.example.edu", "value": "bad4"}),
            json!({"name": "DSID", "domain": "sslvpn.example.edu", "value": ""}),
            json!({"name": "DSID", "domain": ".sslvpn.example.edu", "value": "good-dsid"}),
        ];
        assert_eq!(
            find_dsid_in_cookies(&cookies, "sslvpn.example.edu").as_deref(),
            Some("good-dsid")
        );
        assert_eq!(find_dsid_in_cookies(&cookies[..5], "sslvpn.example.edu"), None);
        let parent_domain_cookie = vec![json!({"name": "DSID", "domain": ".example.edu", "value": "parent-ok"})];
        assert_eq!(
            find_dsid_in_cookies(&parent_domain_cookie, "sslvpn.example.edu").as_deref(),
            Some("parent-ok")
        );

        // Multi-byte UTF-8 password bytes round-trip cleanly without ISO-8859-1 corruption.
        let utf8_pw = "p a$s'\"\\wörd-密码";
        assert_eq!(
            decode_tty_password_bytes(utf8_pw.as_bytes().to_vec()).unwrap(),
            utf8_pw
        );
    }

    #[test]
    fn rbw_needs_personal_active_machine() {
        let mut data = crate::model::ChezmoiData::default();
        assert!(require_personal(&data).is_err());
        data.host = "box".into();
        data.hosts.insert(
            "box".into(),
            crate::model::HostSpec {
                trust: Some(crate::model::Trust::Shared),
                bundles: Some(vec!["core".into()]),
                ..Default::default()
            },
        );
        assert!(require_personal(&data).is_err());
        data.hosts.get_mut("box").unwrap().trust = Some(crate::model::Trust::Personal);
        require_personal(&data).unwrap();
    }

    #[test]
    fn rbw_credential_parser_handles_raw_json_and_full_text() {
        let raw_json = r#"{"id":"1","name":"Campus","data":{"username":"s1234567","password":"p a$s\"wörd"}}"#;
        let (u, p) = parse_rbw_credentials(raw_json).expect("parse raw json");
        assert_eq!(u, "s1234567");
        assert_eq!(p, "p a$s\"wörd");

        let full_txt = "top-secret-pw\nUsername: s7654321\nURI: https://sslvpn.example.edu\n";
        let (u2, p2) = parse_rbw_credentials(full_txt).expect("parse --full");
        assert_eq!(u2, "s7654321");
        assert_eq!(p2, "top-secret-pw");

        assert!(parse_rbw_credentials(r#"{"data":{"username":"only-user"}}"#).is_err());
    }

    #[test]
    fn closed_loop_dns_probe_verifies_txid_and_rejects_spoofed_ids() {
        let server = UdpSocket::bind("127.0.0.1:0").expect("bind mock dns");
        let server_addr = server.local_addr().expect("local addr").to_string();

        // Responder 1: echoes a valid DNS response (QR=1) with matching TXID.
        let handle = thread::spawn(move || {
            let mut buf = [0u8; 512];
            let (n, client) = server.recv_from(&mut buf).expect("recv query");
            assert!(n > 12);
            let mut reply = buf[..n].to_vec();
            reply[2] |= 0x80; // QR=1 response
            server.send_to(&reply, client).expect("send reply");
        });

        let rtt = probe_dns_server(&server_addr, "sslvpn.example.edu", Duration::from_secs(2));
        handle.join().expect("join dns");
        assert!(rtt.is_some(), "expected verified DNS RTT");

        // Responder 2: replies with wrong TXID -> probe must reject and time out.
        let bad_server = UdpSocket::bind("127.0.0.1:0").expect("bind bad dns");
        let bad_addr = bad_server.local_addr().expect("bad addr").to_string();
        let bad_handle = thread::spawn(move || {
            let mut buf = [0u8; 512];
            let (n, client) = bad_server.recv_from(&mut buf).expect("recv query");
            let mut reply = buf[..n].to_vec();
            reply[0] ^= 0xff; // corrupt TXID
            reply[2] |= 0x80;
            let _ = bad_server.send_to(&reply, client);
        });

        let bad_rtt =
            probe_dns_server(&bad_addr, "sslvpn.example.edu", Duration::from_millis(150));
        bad_handle.join().expect("join bad dns");
        assert!(bad_rtt.is_none(), "mismatched TXID must be rejected");
    }

    #[test]
    fn vpn_defaults_require_machine_selection() {
        let catalog = BTreeMap::from([("campus".to_string(), VpnProfileSpec {
            provider: "ivanti-nc".into(),
            portal: "https://vpn.example.edu".into(),
            ..Default::default()
        })]);
        assert!(select_single_target(None, &[], &catalog).is_err());
        assert!(matches!(
            select_single_target(Some("campus"), &[], &catalog),
            Err(VpnError::Message(msg)) if msg == "VPN profile 'campus' is not selected on this machine"
        ));
        assert!(collect_vpn(&[], &catalog, false).is_none());
        assert!(collect_vpn_bootstrap(&[], &catalog).is_none());
        let profile = select_single_target(None, &["campus".into()], &catalog).unwrap();
        assert_eq!(profile.id, "campus");
    }

    #[test]
    fn retired_teardown_uses_saved_connection_or_safe_id() {
        let tmp = env::temp_dir().join(format!("dotfiles-vpn-retired-{}", std::process::id()));
        let paths = VpnPaths::under_root(&tmp);
        let mut catalog = BTreeMap::from([("campus".to_string(), VpnProfileSpec {
            name: "Campus VPN".into(),
            provider: "ivanti-nc".into(),
            portal: "https://vpn.example.edu".into(),
            ..Default::default()
        })]);
        resolve_profile("campus", &catalog).unwrap().write_state(&paths, |st| {
            st.phase = "standby".into();
        });
        catalog.clear();
        assert_eq!(teardown_target(&paths, "campus", &catalog).unwrap().name, "Campus VPN");
        assert_eq!(teardown_target(&paths, "old", &catalog).unwrap().name, "old");
        assert!(teardown_target(&paths, "../bad", &catalog).is_err());
        fs::remove_dir_all(tmp).unwrap();
    }

    #[test]
    fn connect_nm_streams_dsid_over_unlinked_pipe_and_never_in_argv_or_env() {
        let tmp = env::temp_dir().join(format!("dotfiles-vpn-nm-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(&tmp).expect("mkdir tmp");
        fs::set_permissions(&tmp, fs::Permissions::from_mode(0o700)).expect("chmod 0700 tmp");

        let fake_nmcli = tmp.join("fake-nmcli");
        let argv_file = tmp.join("argv.txt");
        let env_check_file = tmp.join("env-check.txt");
        let pipe_file = tmp.join("secrets.txt");
        let canary = "dsid-secret-canary-98765";
        let script = format!(
            "#!/bin/sh\nset -eu\nprintf '%s\\n' \"$@\" > '{}'\nif env | grep -Fq '{}'; then echo LEAKED > '{}'; else echo CLEAN > '{}'; fi\nlast=\"\"\nfor arg in \"$@\"; do last=\"$arg\"; done\ncat \"$last\" > '{}'\n",
            argv_file.display(),
            canary,
            env_check_file.display(),
            env_check_file.display(),
            pipe_file.display()
        );
        fs::write(&fake_nmcli, script).expect("write fake nmcli");
        fs::set_permissions(&fake_nmcli, fs::Permissions::from_mode(0o755)).expect("chmod");

        assert!(
            connect_nm_with_bin(
                &fake_nmcli,
                "Campus",
                VpnProviderKind::IvantiPulse,
                "bad\ninjection",
                "https://sslvpn.example.edu"
            )
            .is_err()
        );

        connect_nm_with_bin(
            &fake_nmcli,
            "Campus",
            VpnProviderKind::IvantiPulse,
            canary,
            "https://sslvpn.example.edu",
        )
        .expect("connect_nm_with_bin pulse");

        let argv_txt = fs::read_to_string(&argv_file).expect("read argv");
        let env_check = fs::read_to_string(&env_check_file).expect("read env check");
        let secrets_txt = fs::read_to_string(&pipe_file).expect("read secrets");

        assert!(!argv_txt.contains(canary), "DSID leaked into nmcli argv!");
        assert_eq!(env_check.trim(), "CLEAN", "DSID leaked into nmcli env!");
        assert!(argv_txt.contains("/dev/fd/"));
        assert_eq!(
            secrets_txt,
            format!(
                "vpn.secrets.cookie:{canary}\nvpn.secrets.gateway:https://sslvpn.example.edu\nvpn.secrets.gwcert:\nvpn.secrets.resolve:\n"
            )
        );

        connect_nm_with_bin(
            &fake_nmcli,
            "Campus",
            VpnProviderKind::IvantiNc,
            canary,
            "https://sslvpn.example.edu",
        )
        .expect("connect_nm_with_bin nc");

        let nc_secrets_txt = fs::read_to_string(&pipe_file).expect("read nc secrets");
        assert_eq!(
            nc_secrets_txt,
            format!(
                "vpn.secrets.cookie:DSID={canary}\nvpn.secrets.gateway:https://sslvpn.example.edu\nvpn.secrets.gwcert:\nvpn.secrets.resolve:\n"
            )
        );
        let _ = fs::remove_dir_all(&tmp);
    }

    // Minimal stand-in HTTP server emulating a portal + ADFS + optional Duo prompt
    // on `sslvpn.example.localhost`, `websso1.example.localhost`, and `duo.other.localhost`.
    const ADFS_HTML: &str = r#"<!doctype html>
<meta charset="utf-8"><title>Sign In</title>
<form method="post" id="loginForm" action="/adfs/ls/">
<span id="errorText" role="alert">__ERR__</span>
<input id="userNameInput" name="UserName" type="email">
<input id="passwordInput" name="Password" type="password">
<span id="submitButton" role="button" onclick="return Login.submitLoginRequest();">Sign in</span>
</form>
<script>
var Login = {
  submitLoginRequest: function () {
    var name = document.getElementById("userNameInput");
    if (name.value.indexOf("@") < 0) { name.value += "@example.edu"; }
    document.forms["loginForm"].submit();
    return false;
  }
};
</script>"#;

    #[derive(Default)]
    struct StandInState {
        expected_user: String,
        expected_pass: String,
        dsid: String,
        error_on_load: String,
        require_duo_on_headless: bool,
        duo_auto_transition: bool,
        hang_duo: bool,
        confirm_html: Option<String>,
        reject_confirm: bool,
        redirect_path: Option<String>,
        max_sessions_failures: usize,
        post_login_redirect: Option<String>,
        signed_in: bool,
        confirmed: bool,
        posts: Vec<(String, String)>,
        confirm_posts: Vec<String>,
        confirm_page_hits: usize,
        duo_hits: usize,
        portal_root_hits: usize,
    }

    fn spawn_stand_in_portal(state: Arc<Mutex<StandInState>>) -> (u16, Arc<AtomicBool>) {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind stand-in");
        let port = listener.local_addr().expect("port").port();
        listener.set_nonblocking(true).expect("nonblocking");
        let stop = Arc::new(AtomicBool::new(false));
        let stop_clone = Arc::clone(&stop);

        thread::spawn(move || {
            while !stop_clone.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let st = Arc::clone(&state);
                        thread::spawn(move || {
                            let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
                            let mut buf = vec![0u8; 16384];
                            let mut read_total = 0usize;
                            let mut header_end = None;
                            let mut content_len = 0usize;
                            while let Ok(n) = stream.read(&mut buf[read_total..]) {
                                if n == 0 {
                                    break;
                                }
                                read_total += n;
                                if header_end.is_none()
                                    && let Some(pos) = buf[..read_total]
                                        .windows(4)
                                        .position(|w| w == b"\r\n\r\n")
                                {
                                    header_end = Some(pos + 4);
                                    let hdr = String::from_utf8_lossy(&buf[..pos]);
                                    for line in hdr.lines() {
                                        if let Some(cl) = line
                                            .to_ascii_lowercase()
                                            .strip_prefix("content-length:")
                                        {
                                            content_len = cl.trim().parse().unwrap_or(0);
                                        }
                                    }
                                }
                                if let Some(he) = header_end
                                    && read_total >= he + content_len
                                {
                                    break;
                                }
                            }
                            let Some(he) = header_end else { return };
                            let req_head = String::from_utf8_lossy(&buf[..he]);
                            let first = req_head.lines().next().unwrap_or("");
                            let is_post = first.starts_with("POST ");
                            let mut host = "";
                            for line in req_head.lines() {
                                if line.len() > 5 && line[..5].eq_ignore_ascii_case("host:") {
                                    host = line[5..].trim().split(':').next().unwrap_or("");
                                }
                            }
                            let body = String::from_utf8_lossy(&buf[he..read_total]);

                            let req_path = first.split_whitespace().nth(1).unwrap_or("");
                            let mut guard = st.lock().unwrap();
                            let resp = if req_path == "/favicon.ico" {
                                "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_string()
                            } else if host == "sslvpn.example.localhost" {
                                if is_post && first.contains("/login.cgi") {
                                    guard.confirm_posts.push(body.into_owned());
                                    if guard.reject_confirm {
                                        format!(
                                            "HTTP/1.1 302 Found\r\nLocation: http://sslvpn.example.localhost:{port}/dana-na/auth/url_default/welcome.cgi?p=user%2Dconfirm\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                                        )
                                    } else {
                                        guard.confirmed = true;
                                        format!(
                                            "HTTP/1.1 302 Found\r\nLocation: http://sslvpn.example.localhost:{port}/dana/user/\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                                        )
                                    }
                                } else if guard.signed_in {
                                    if let Some(path) = guard.post_login_redirect.clone() {
                                        if first.contains(&path) {
                                            let html = "<!doctype html><title>SSL VPN</title>";
                                            format!(
                                                "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                                                html.len(),
                                                html
                                            )
                                        } else {
                                            guard.portal_root_hits += 1;
                                            format!(
                                                "HTTP/1.1 302 Found\r\nLocation: http://sslvpn.example.localhost:{port}{path}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                                            )
                                        }
                                    } else if let Some(html) = guard.confirm_html.clone()
                                        && !guard.confirmed
                                    {
                                        if first.contains("p=user%2Dconfirm") {
                                            guard.confirm_page_hits += 1;
                                            format!(
                                                "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                                                html.len(),
                                                html
                                            )
                                        } else {
                                            format!(
                                                "HTTP/1.1 302 Found\r\nLocation: http://sslvpn.example.localhost:{port}/dana-na/auth/url_default/welcome.cgi?p=user%2Dconfirm\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                                            )
                                        }
                                    } else {
                                        let html = "<!doctype html><title>portal</title>";
                                        format!(
                                            "HTTP/1.1 200 OK\r\nSet-Cookie: DSID={}; Path=/; HttpOnly\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                                            guard.dsid,
                                            html.len(),
                                            html
                                        )
                                    }
                                } else if let Some(path) = guard.redirect_path.clone() {
                                    if first.contains(&path) {
                                        let html = "<!doctype html><title>SSL VPN</title>";
                                        format!(
                                            "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                                            html.len(),
                                            html
                                        )
                                    } else {
                                        guard.portal_root_hits += 1;
                                        format!(
                                            "HTTP/1.1 302 Found\r\nLocation: http://sslvpn.example.localhost:{port}{path}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                                        )
                                    }
                                } else if first.contains("p=max%2Dsessions") {
                                    let html = "<!doctype html><title>SSL VPN</title>";
                                    format!(
                                        "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                                        html.len(),
                                        html
                                    )
                                } else if guard.max_sessions_failures > 0 {
                                    guard.portal_root_hits += 1;
                                    guard.max_sessions_failures -= 1;
                                    format!(
                                        "HTTP/1.1 302 Found\r\nLocation: http://sslvpn.example.localhost:{port}/dana-na/auth/url_default/welcome.cgi?p=max%2Dsessions\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                                    )
                                } else {
                                    guard.portal_root_hits += 1;
                                    format!(
                                        "HTTP/1.1 302 Found\r\nLocation: http://websso1.example.localhost:{port}/adfs/ls/\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                                    )
                                }
                            } else if host == "duo.other.localhost" {
                                guard.duo_hits += 1;
                                if guard.hang_duo {
                                    drop(guard);
                                    thread::sleep(Duration::from_secs(15));
                                    return;
                                }
                                if guard.duo_auto_transition {
                                    if first.contains("/complete") {
                                        guard.signed_in = true;
                                        format!(
                                            "HTTP/1.1 302 Found\r\nLocation: http://sslvpn.example.localhost:{port}/\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                                        )
                                    } else {
                                        let html = "<!doctype html><title>Duo</title><p id='msg'>Checking your device...</p><script>setTimeout(function(){document.getElementById('msg').textContent='Success! Logging you in...';},700);setTimeout(function(){location.href='/complete';},1500);</script>";
                                        format!(
                                            "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                                            html.len(),
                                            html
                                        )
                                    }
                                } else if guard.duo_hits >= 2 {
                                    // First visit (headless) stalls on Duo prompt; second visit (`--app` escalation) approves!
                                    guard.signed_in = true;
                                    format!(
                                        "HTTP/1.1 302 Found\r\nLocation: http://sslvpn.example.localhost:{port}/\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                                    )
                                } else {
                                    let html = "<!doctype html><title>Duo Prompt</title><p>Approve Push</p>";
                                    format!(
                                        "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                                        html.len(),
                                        html
                                    )
                                }
                            } else if is_post {
                                let mut u_val = String::new();
                                let mut p_val = String::new();
                                for pair in body.split('&') {
                                    if let Some((k, v)) = pair.split_once('=') {
                                        let dec = percent_decode(v);
                                        if k == "UserName" {
                                            u_val = dec;
                                        } else if k == "Password" {
                                            p_val = dec;
                                        }
                                    }
                                }
                                guard.posts.push((u_val.clone(), p_val.clone()));
                                if u_val == guard.expected_user && p_val == guard.expected_pass {
                                    if guard.require_duo_on_headless {
                                        format!(
                                            "HTTP/1.1 302 Found\r\nLocation: http://duo.other.localhost:{port}/frame/prompt\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                                        )
                                    } else {
                                        guard.signed_in = true;
                                        format!(
                                            "HTTP/1.1 302 Found\r\nLocation: http://sslvpn.example.localhost:{port}/\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                                        )
                                    }
                                } else {
                                    let html = ADFS_HTML.replace("__ERR__", "Incorrect user ID or password.");
                                    format!(
                                        "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                                        html.len(),
                                        html
                                    )
                                }
                            } else {
                                let html = ADFS_HTML.replace("__ERR__", &guard.error_on_load);
                                format!(
                                    "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                                    html.len(),
                                    html
                                )
                            };
                            drop(guard);
                            let _ = stream.write_all(resp.as_bytes());
                        });
                    }
                    Err(ref e) if e.kind() == io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(15));
                    }
                    Err(_) => break,
                }
            }
        });
        (port, stop)
    }

    fn make_headless_test_browser(dir: &Path) -> Option<PathBuf> {
        let real = find_browser().ok()?;
        let wrapper = dir.join("chrome-test-wrapper");
        // Force `--headless=new --no-sandbox --disable-gpu` inside sandboxed CI/agent-jail
        // test runners while recording every invocation's argv so tests can verify escalation
        // and confirm passwords never appear in argv.
        let log_path = dir.join("chrome-argv.log");
        let script = format!(
            "#!/bin/sh\nunset DBUS_SESSION_BUS_ADDRESS\nprintf '%s\\n' \"$*\" >> '{}'\nexec '{}' --headless=new --no-sandbox --disable-gpu --disable-dev-shm-usage --password-store=basic --use-mock-keychain --host-resolver-rules='MAP *.localhost 127.0.0.1' \"$@\"\n",
            log_path.display(),
            real
        );
        fs::write(&wrapper, script).ok()?;
        fs::set_permissions(&wrapper, fs::Permissions::from_mode(0o755)).ok()?;
        Some(wrapper)
    }

    #[test]
    fn headless_chrome_autofills_once_and_escalates_on_duo_without_leaking_secrets() {
        let tmp = env::temp_dir().join(format!("dotfiles-vpn-cdp-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(&tmp).expect("mkdir tmp");
        let Some(wrapper) = make_headless_test_browser(&tmp) else {
            let _ = fs::remove_dir_all(&tmp);
            return; // skip cleanly when no Chrome/Chromium is installed
        };
        let browser_str = wrapper.to_string_lossy().into_owned();
        let uerr = Ui::stderr();

        let test_paths = VpnPaths::under_root(&tmp);

        let test_grace = Duration::from_millis(1200);

        // 1. Happy path: silent headless sign-in fills Campus once and returns DSID.
        let secret_pw = "p a$s'\"\\wörd-canary";
        let state1 = Arc::new(Mutex::new(StandInState {
            expected_user: "s1234567@example.edu".to_string(),
            expected_pass: secret_pw.to_string(),
            dsid: "dsid-happy-123".to_string(),
            ..Default::default()
        }));
        let (port1, stop1) = spawn_stand_in_portal(Arc::clone(&state1));
        let url1 = format!("http://sslvpn.example.localhost:{port1}/");
        let parsed1 = parse_portal_url(&url1).unwrap();
        let res1 = run_browser_attempt(
            BrowserAttempt {
                paths: &test_paths,
                profile_id: "campus",
                browser: &browser_str,
                profile_dir: &tmp.join("p1"),
                portal_url: &url1,
                parsed_portal: &parsed1,
                headless: true,
                timeout: Duration::from_secs(30),
                mfa_grace: test_grace,
                sign_in: Some(("s1234567".to_string(), secret_pw.to_string())),
                clear_keyring_on_reject: false,
                wait_retry: None,
                notify_on_slot: None,
            },
            &uerr,
        )
        .expect("happy attempt");
        stop1.store(true, Ordering::Relaxed);
        match res1 {
            AttemptResult::Authenticated(dsid) => assert_eq!(dsid, "dsid-happy-123"),
            other => panic!("expected Authenticated, got {other:?}"),
        }
        assert_eq!(
            state1.lock().unwrap().posts,
            vec![("s1234567@example.edu".to_string(), secret_pw.to_string())]
        );
        let argv_log = fs::read_to_string(tmp.join("chrome-argv.log")).unwrap_or_default();
        assert!(!argv_log.contains("canary"), "password leaked into Chrome argv!");
        assert!(argv_log.contains("--no-proxy-server"));
        assert!(argv_log.contains("--remote-debugging-pipe"));

        // 2. Wrong password: submitted at most once and triggers PasswordRejected -> EscalateToGui(keep=false).
        let state2 = Arc::new(Mutex::new(StandInState {
            expected_user: "s1234567@example.edu".to_string(),
            expected_pass: "right-pw".to_string(),
            dsid: "dsid-never".to_string(),
            ..Default::default()
        }));
        let (port2, stop2) = spawn_stand_in_portal(Arc::clone(&state2));
        let url2 = format!("http://sslvpn.example.localhost:{port2}/");
        let parsed2 = parse_portal_url(&url2).unwrap();
        let res2 = run_browser_attempt(
            BrowserAttempt {
                paths: &test_paths,
                profile_id: "campus",
                browser: &browser_str,
                profile_dir: &tmp.join("p2"),
                portal_url: &url2,
                parsed_portal: &parsed2,
                headless: true,
                timeout: Duration::from_secs(30),
                mfa_grace: test_grace,
                sign_in: Some(("s1234567".to_string(), "wrong-pw".to_string())),
                clear_keyring_on_reject: false,
                wait_retry: None,
                notify_on_slot: None,
            },
            &uerr,
        )
        .expect("rejected attempt");
        stop2.store(true, Ordering::Relaxed);
        assert_eq!(state2.lock().unwrap().posts.len(), 1, "wrong password must never be posted twice");
        match res2 {
            AttemptResult::EscalateToGui {
                keep_credentials, ..
            } => assert!(!keep_credentials),
            other => panic!("expected EscalateToGui(keep_credentials=false), got {other:?}"),
        }

        // 3. Static Duo interactive prompt in headless escalates cleanly with keep_credentials=true,
        //    and Phase 2 (`--app=`) completes Duo and retrieves DSID.
        let state3 = Arc::new(Mutex::new(StandInState {
            expected_user: "s1234567@example.edu".to_string(),
            expected_pass: "right-pw".to_string(),
            dsid: "dsid-after-duo".to_string(),
            require_duo_on_headless: true,
            ..Default::default()
        }));
        let (port3, stop3) = spawn_stand_in_portal(Arc::clone(&state3));
        let url3 = format!("http://sslvpn.example.localhost:{port3}/");
        let parsed3 = parse_portal_url(&url3).unwrap();
        let phase1 = run_browser_attempt(
            BrowserAttempt {
                paths: &test_paths,
                profile_id: "campus",
                browser: &browser_str,
                profile_dir: &tmp.join("p3"),
                portal_url: &url3,
                parsed_portal: &parsed3,
                headless: true,
                timeout: Duration::from_secs(30),
                mfa_grace: test_grace,
                sign_in: Some(("s1234567".to_string(), "right-pw".to_string())),
                clear_keyring_on_reject: false,
                wait_retry: None,
                notify_on_slot: None,
            },
            &uerr,
        )
        .expect("duo headless phase1");
        match phase1 {
            AttemptResult::EscalateToGui {
                keep_credentials, ..
            } => assert!(keep_credentials, "valid ADFS password should carry to --app Duo popup"),
            other => panic!("expected Duo escalation, got {other:?}"),
        }
        let phase2 = run_browser_attempt(
            BrowserAttempt {
                paths: &test_paths,
                profile_id: "campus",
                browser: &browser_str,
                profile_dir: &tmp.join("p3"),
                portal_url: &url3,
                parsed_portal: &parsed3,
                headless: false,
                timeout: Duration::from_secs(30),
                mfa_grace: test_grace,
                sign_in: Some(("s1234567".to_string(), "right-pw".to_string())),
                clear_keyring_on_reject: false,
                wait_retry: None,
                notify_on_slot: None,
            },
            &uerr,
        )
        .expect("duo --app phase2");
        stop3.store(true, Ordering::Relaxed);
        match phase2 {
            AttemptResult::Authenticated(dsid) => assert_eq!(dsid, "dsid-after-duo"),
            other => panic!("expected Authenticated after Duo escalation, got {other:?}"),
        }
        let argv_after = fs::read_to_string(tmp.join("chrome-argv.log")).unwrap_or_default();
        assert!(argv_after.contains(&format!("--app={url3}")));

        // 4. Slow/unreachable Duo navigation must return a transient VpnError::Message
        //    (so supervisor retries with backoff) rather than EscalateToGui / NeedsAuth.
        let state4 = Arc::new(Mutex::new(StandInState {
            expected_user: "s1234567@example.edu".to_string(),
            expected_pass: "right-pw".to_string(),
            dsid: "dsid-never".to_string(),
            require_duo_on_headless: true,
            hang_duo: true,
            ..Default::default()
        }));
        let (port4, stop4) = spawn_stand_in_portal(Arc::clone(&state4));
        let url4 = format!("http://sslvpn.example.localhost:{port4}/");
        let parsed4 = parse_portal_url(&url4).unwrap();
        let res4 = run_browser_attempt(
            BrowserAttempt {
                paths: &test_paths,
                profile_id: "campus",
                browser: &browser_str,
                profile_dir: &tmp.join("p4"),
                portal_url: &url4,
                parsed_portal: &parsed4,
                headless: true,
                timeout: Duration::from_secs(12),
                mfa_grace: test_grace,
                sign_in: Some(("s1234567".to_string(), "right-pw".to_string())),
                clear_keyring_on_reject: false,
                wait_retry: None,
                notify_on_slot: None,
            },
            &uerr,
        );
        stop4.store(true, Ordering::Relaxed);
        match res4 {
            Err(VpnError::Message(_)) => {}
            other => panic!(
                "slow/stalled Duo navigation must return transient Err(Message), got {other:?}"
            ),
        }

        // 5. Transitioning Duo page (Remembered Device auto-pass) resets the stability timer
        //    even when total Duo residence exceeds `mfa_grace`, completing silently without NeedsAuth.
        let state5 = Arc::new(Mutex::new(StandInState {
            expected_user: "s1234567@example.edu".to_string(),
            expected_pass: "right-pw".to_string(),
            dsid: "dsid-remembered-device".to_string(),
            require_duo_on_headless: true,
            duo_auto_transition: true,
            ..Default::default()
        }));
        let (port5, stop5) = spawn_stand_in_portal(Arc::clone(&state5));
        let url5 = format!("http://sslvpn.example.localhost:{port5}/");
        let parsed5 = parse_portal_url(&url5).unwrap();
        let res5 = run_browser_attempt(
            BrowserAttempt {
                paths: &test_paths,
                profile_id: "campus",
                browser: &browser_str,
                profile_dir: &tmp.join("p5"),
                portal_url: &url5,
                parsed_portal: &parsed5,
                headless: true,
                timeout: Duration::from_secs(20),
                mfa_grace: test_grace,
                sign_in: Some(("s1234567".to_string(), "right-pw".to_string())),
                clear_keyring_on_reject: false,
                wait_retry: None,
                notify_on_slot: None,
            },
            &uerr,
        )
        .expect("remembered device duo transition");
        stop5.store(true, Ordering::Relaxed);
        match res5 {
            AttemptResult::Authenticated(dsid) => assert_eq!(dsid, "dsid-remembered-device"),
            other => panic!("expected silent Authenticated for transitioning Duo, got {other:?}"),
        }

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn headless_chrome_confirms_ivanti_open_sessions_and_escalates_when_unhandled() {
        let tmp = env::temp_dir().join(format!("dotfiles-vpn-confirm-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(&tmp).expect("mkdir tmp");
        let Some(wrapper) = make_headless_test_browser(&tmp) else {
            let _ = fs::remove_dir_all(&tmp);
            return;
        };
        let browser_str = wrapper.to_string_lossy().into_owned();
        let uerr = Ui::stderr();
        let test_paths = VpnPaths::under_root(&tmp);
        let test_grace = Duration::from_millis(1200);

        let run_case = |subdir: &str,
                        state: StandInState,
                        headless: bool,
                        timeout: Duration|
         -> (Result<AttemptResult, VpnError>, StandInState) {
            let shared = Arc::new(Mutex::new(state));
            let (port, stop) = spawn_stand_in_portal(Arc::clone(&shared));
            let url = format!("http://sslvpn.example.localhost:{port}/");
            let parsed = parse_portal_url(&url).unwrap();
            let res = run_browser_attempt(
                BrowserAttempt {
                    paths: &test_paths,
                    profile_id: "campus",
                    browser: &browser_str,
                    profile_dir: &tmp.join(subdir),
                    portal_url: &url,
                    parsed_portal: &parsed,
                    headless,
                    timeout,
                    mfa_grace: test_grace,
                    sign_in: Some(("s1234567".to_string(), "right-pw".to_string())),
                    clear_keyring_on_reject: false,
                    wait_retry: None,
                    notify_on_slot: None,
                },
                &uerr,
            );
            stop.store(true, Ordering::Relaxed);
            let final_state = std::mem::take(&mut *shared.lock().unwrap());
            (res, final_state)
        };

        // 1. Ivanti New-UX "Confirmation Open Sessions" (`welcome.cgi?p=user%2Dconfirm`) with a
        //    single `postfixSID` checkbox unlocking disabled `<button name="btnContinue">`.
        let single_session_html = r#"<!doctype html>
<meta charset="utf-8"><title>Campus SSL VPN - Confirmation Open Sessions</title>
<form name="frmConfirmation" method="post" action="/dana-na/auth/url_default/login.cgi">
  <input type="hidden" name="FormDataStr" value="tok-single">
  <input type="checkbox" id="postfixSID_1" name="postfixSID" value="sid-old-1" onclick="syncBtn()">
  <button type="submit" id="btnContinue_1" name="btnContinue" value="Close Selected Sessions and Log in" disabled>Close Selected Sessions and Log in</button>
</form>
<script>
function syncBtn() {
  var any = Array.from(document.querySelectorAll('input[name="postfixSID"]')).some(function(c){ return c.checked; });
  document.getElementById("btnContinue_1").disabled = !any;
}
</script>"#;
        let (res1, st1) = run_case(
            "c1",
            StandInState {
                expected_user: "s1234567@example.edu".to_string(),
                expected_pass: "right-pw".to_string(),
                dsid: "dsid-single-session".to_string(),
                require_duo_on_headless: true,
                duo_auto_transition: true,
                confirm_html: Some(single_session_html.to_string()),
                ..Default::default()
            },
            true,
            Duration::from_secs(20),
        );
        match res1.expect("single open session confirm") {
            AttemptResult::Authenticated(dsid) => assert_eq!(dsid, "dsid-single-session"),
            other => panic!("expected Authenticated after single-session confirm, got {other:?}"),
        }
        assert_eq!(st1.confirm_posts.len(), 1, "confirmation form should submit once");
        assert!(st1.confirm_posts[0].contains("FormDataStr=tok-single"));
        assert!(st1.confirm_posts[0].contains("postfixSID=sid-old-1"));
        assert!(st1.confirm_posts[0].contains("btnContinue="));

        // 2. Already-enabled `btnContinue` submits directly without checking optional `postfixSID`
        //    checkboxes.
        let enabled_confirm_html = r#"<!doctype html>
<meta charset="utf-8"><title>Confirmation</title>
<form name="frmConfirmation" method="post" action="/dana-na/auth/url_default/login.cgi">
  <input type="hidden" name="FormDataStr" value="tok-enabled">
  <input type="checkbox" name="postfixSID" value="sid-other-device">
  <input type="submit" name="btnContinue" value="Continue the session">
</form>"#;
        let (res2, st2) = run_case(
            "c2",
            StandInState {
                dsid: "dsid-enabled-confirm".to_string(),
                signed_in: true,
                confirm_html: Some(enabled_confirm_html.to_string()),
                ..Default::default()
            },
            true,
            Duration::from_secs(20),
        );
        match res2.expect("already-enabled confirm") {
            AttemptResult::Authenticated(dsid) => assert_eq!(dsid, "dsid-enabled-confirm"),
            other => panic!("expected Authenticated for enabled frmConfirmation, got {other:?}"),
        }
        assert_eq!(st2.confirm_posts.len(), 1);
        assert!(st2.confirm_posts[0].contains("FormDataStr=tok-enabled"));
        assert!(st2.confirm_posts[0].contains("btnContinue="));
        assert!(
            !st2.confirm_posts[0].contains("postfixSID="),
            "enabled btnContinue must not check optional postfixSID boxes: {}",
            st2.confirm_posts[0]
        );

        // 3. Multiple open sessions with disabled `btnContinue` are ambiguous and escalate
        //    without terminating any session.
        let multi_session_html = r#"<!doctype html>
<meta charset="utf-8"><title>Campus SSL VPN - Confirmation Open Sessions</title>
<form name="frmConfirmation" method="post" action="/dana-na/auth/url_default/login.cgi">
  <input type="hidden" name="FormDataStr" value="tok-multi">
  <input type="checkbox" name="postfixSID" value="sid-old-1">
  <input type="checkbox" name="postfixSID" value="sid-old-2">
  <button type="submit" name="btnContinue" disabled>Close Selected Sessions and Log in</button>
</form>"#;
        let (res3, st3) = run_case(
            "c3",
            StandInState {
                dsid: "dsid-never".to_string(),
                signed_in: true,
                confirm_html: Some(multi_session_html.to_string()),
                ..Default::default()
            },
            true,
            Duration::from_secs(20),
        );
        match res3.expect("multi-session confirm escalates") {
            AttemptResult::EscalateToGui {
                keep_credentials, ..
            } => assert!(keep_credentials),
            other => panic!("expected EscalateToGui(keep_credentials=true), got {other:?}"),
        }
        assert!(
            st3.confirm_posts.is_empty(),
            "ambiguous multi-session confirmation must not auto-submit"
        );

        // 4. Gateway-rejected / redisplayed `frmConfirmation` escalates immediately after one
        //    submission instead of hanging until headless timeout.
        let started4 = Instant::now();
        let (res4, st4) = run_case(
            "c4",
            StandInState {
                dsid: "dsid-never".to_string(),
                signed_in: true,
                confirm_html: Some(single_session_html.to_string()),
                reject_confirm: true,
                ..Default::default()
            },
            true,
            Duration::from_secs(20),
        );
        match res4.expect("redisplayed confirm escalates") {
            AttemptResult::EscalateToGui {
                keep_credentials, ..
            } => assert!(keep_credentials),
            other => panic!("expected EscalateToGui on redisplayed confirm, got {other:?}"),
        }
        assert_eq!(st4.confirm_posts.len(), 1, "rejected confirmation must submit only once");
        assert!(st4.confirm_page_hits >= 2, "portal should have redisplayed confirmation");
        assert!(
            started4.elapsed() < Duration::from_secs(12),
            "redisplayed confirmation should escalate immediately instead of timing out"
        );

        // 5. Interactive `--app` mode (`headless: false`) leaves confirmation strictly to the user.
        let (res5, st5) = run_case(
            "c5",
            StandInState {
                dsid: "dsid-never".to_string(),
                signed_in: true,
                confirm_html: Some(single_session_html.to_string()),
                ..Default::default()
            },
            false,
            Duration::from_secs(4),
        );
        assert!(
            matches!(res5, Err(VpnError::Message(_))),
            "interactive mode should wait for user action rather than auto-submitting, got {res5:?}"
        );
        assert!(
            st5.confirm_page_hits >= 1,
            "interactive browser should have loaded the confirmation page"
        );
        assert!(
            st5.confirm_posts.is_empty(),
            "interactive mode must not auto-submit frmConfirmation"
        );

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn ivanti_url_rejection_and_safe_location_helpers() {
        let portal = parse_portal_url("https://sslvpn.example.edu/").unwrap();
        let tab = |u: &str| vec![("t1".to_string(), u.to_string())];

        assert!(
            detect_ivanti_portal_rejection(
                &tab("https://sslvpn.example.edu/dana-na/auth/url_default/welcome.cgi?p=max%2Dsessions"),
                &portal,
            )
            .is_some_and(|r| r.code == "max-sessions" && r.message.contains("max-sessions"))
        );
        assert!(
            detect_ivanti_portal_rejection(
                &tab("https://sslvpn.example.edu:443/dana-na/auth/welcome.cgi?x=1&p=license%2Dlimit#top"),
                &portal,
            )
            .is_some_and(|r| r.code == "license-limit" && r.message.contains("license-limit"))
        );
        assert!(
            detect_ivanti_portal_rejection(
                &tab("https://sslvpn.example.edu/dana-na/auth/welcome.cgi?p=max%2Duser%2Dsessions"),
                &portal,
            )
            .is_some_and(|r| r.code == "max-user-sessions" && r.message.contains("max-user-sessions"))
        );

        // Non-blocking codes, wrong port, or non-/dana-na/ paths never trip rejection.
        for ignored in [
            "https://sslvpn.example.edu/dana-na/auth/url_default/welcome.cgi?p=user%2Dconfirm",
            "https://sslvpn.example.edu/dana-na/auth/url_default/welcome.cgi?p=failed",
            "https://sslvpn.example.edu/dana-na/auth/url_default/welcome.cgi?p=logout",
            "https://sslvpn.example.edu:8443/dana-na/auth/welcome.cgi?p=max%2Dsessions",
            "https://sslvpn.example.edu/dana/user/index.cgi?p=max%2Dsessions",
        ] {
            assert_eq!(detect_ivanti_portal_rejection(&tab(ignored), &portal), None);
        }

        // Competing active auth tabs suppress stale error tabs; non-HTTP tabs do not.
        let competing = vec![
            (
                "t1".to_string(),
                "https://sslvpn.example.edu/dana-na/auth/welcome.cgi?p=max%2Dsessions".to_string(),
            ),
            (
                "t2".to_string(),
                "https://websso1.example.edu/adfs/ls/?SAMLRequest=secret".to_string(),
            ),
        ];
        assert_eq!(detect_ivanti_portal_rejection(&competing, &portal), None);
        let with_blank = vec![
            ("t0".to_string(), "about:blank".to_string()),
            competing[0].clone(),
        ];
        assert!(detect_ivanti_portal_rejection(&with_blank, &portal).is_some());

        // Safe timeout location keeps host + path and strips query/fragment tokens.
        assert_eq!(
            safe_page_location(&tab(
                "https://websso1.example.edu/adfs/ls/?SAMLRequest=secret-token#frag"
            ))
            .as_deref(),
            Some("websso1.example.edu/adfs/ls/")
        );
    }

    #[test]
    fn headless_chrome_fails_fast_on_ivanti_max_sessions_redirect() {
        let tmp = env::temp_dir().join(format!("dotfiles-vpn-max-sess-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(&tmp).expect("mkdir tmp");
        let Some(wrapper) = make_headless_test_browser(&tmp) else {
            let _ = fs::remove_dir_all(&tmp);
            return;
        };
        let browser_str = wrapper.to_string_lossy().into_owned();
        let state = Arc::new(Mutex::new(StandInState {
            redirect_path: Some("/dana-na/auth/url_default/welcome.cgi?p=max%2Dsessions".into()),
            ..Default::default()
        }));
        let (port, stop) = spawn_stand_in_portal(Arc::clone(&state));
        let url = format!("http://sslvpn.example.localhost:{port}/");
        let parsed = parse_portal_url(&url).unwrap();
        let res = run_browser_attempt(
            BrowserAttempt {
                paths: &VpnPaths::under_root(&tmp),
                profile_id: "campus",
                browser: &browser_str,
                profile_dir: &tmp.join("p"),
                portal_url: &url,
                parsed_portal: &parsed,
                headless: true,
                timeout: Duration::from_secs(20),
                mfa_grace: Duration::from_millis(1200),
                sign_in: Some(("s1234567".into(), "right-pw".into())),
                clear_keyring_on_reject: false,
                wait_retry: None,
                notify_on_slot: None,
            },
            &Ui::stderr(),
        );
        stop.store(true, Ordering::Relaxed);
        assert!(state.lock().unwrap().posts.is_empty());
        match res {
            Err(VpnError::Message(msg)) => assert!(msg.contains("max-sessions"), "got: {msg}"),
            other => panic!("expected max-sessions error, got {other:?}"),
        }
        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn wait_retry_delay_bounds_and_cli_flag() {
        use clap::Parser;
        #[derive(Parser)]
        struct TestCli {
            #[command(subcommand)]
            action: VpnAction,
        }

        for _ in 0..32 {
            let prod = wait_retry_delay(WAIT_RETRY_BASE);
            assert!(
                prod >= WAIT_RETRY_BASE && prod <= WAIT_RETRY_BASE + WAIT_RETRY_JITTER_MAX,
                "out of bounds: {prod:?}"
            );
            let fast = wait_retry_delay(Duration::from_millis(50));
            assert!(
                fast >= Duration::from_millis(50) && fast <= Duration::from_millis(75),
                "out of bounds: {fast:?}"
            );
        }
        assert_eq!(wait_retry_delay(Duration::ZERO), Duration::ZERO);

        let parsed_wait = TestCli::try_parse_from(["vpn", "on", "um", "--wait"]).unwrap();
        assert!(matches!(
            parsed_wait.action,
            VpnAction::On {
                target: Some(ref t),
                tcp: false,
                wait: true,
            } if t == "um"
        ));
        let parsed_default = TestCli::try_parse_from(["vpn", "on", "um"]).unwrap();
        assert!(matches!(
            parsed_default.action,
            VpnAction::On {
                target: Some(ref t),
                tcp: false,
                wait: false,
            } if t == "um"
        ));
    }

    #[test]
    fn headless_chrome_waits_for_max_sessions_slot_and_stops_on_non_retryable_or_post_sso() {
        let tmp = env::temp_dir().join(format!("dotfiles-vpn-wait-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(&tmp).expect("mkdir tmp");
        let Some(wrapper) = make_headless_test_browser(&tmp) else {
            let _ = fs::remove_dir_all(&tmp);
            return;
        };
        let browser_str = wrapper.to_string_lossy().into_owned();
        let test_paths = VpnPaths::under_root(&tmp);
        let uerr = Ui::stderr();

        // 1. Pre-SSO `max-sessions` retries inside the single Chrome process until a slot opens.
        let state1 = Arc::new(Mutex::new(StandInState {
            expected_user: "s1234567@example.edu".into(),
            expected_pass: "right-pw".into(),
            dsid: "dsid-after-wait".into(),
            max_sessions_failures: 2,
            ..Default::default()
        }));
        let (port1, stop1) = spawn_stand_in_portal(Arc::clone(&state1));
        let url1 = format!("http://sslvpn.example.localhost:{port1}/");
        let parsed1 = parse_portal_url(&url1).unwrap();
        let res1 = run_browser_attempt(
            BrowserAttempt {
                paths: &test_paths,
                profile_id: "campus",
                browser: &browser_str,
                profile_dir: &tmp.join("p1"),
                portal_url: &url1,
                parsed_portal: &parsed1,
                headless: true,
                timeout: Duration::from_secs(20),
                mfa_grace: Duration::from_millis(1200),
                sign_in: Some(("s1234567".into(), "right-pw".into())),
                clear_keyring_on_reject: false,
                wait_retry: Some(Duration::from_millis(50)),
                notify_on_slot: None,
            },
            &uerr,
        );
        stop1.store(true, Ordering::Relaxed);
        match res1 {
            Ok(AttemptResult::Authenticated(dsid)) => assert_eq!(dsid, "dsid-after-wait"),
            other => panic!("expected Authenticated after wait, got {other:?}"),
        }
        {
            let guard = state1.lock().unwrap();
            assert_eq!(guard.max_sessions_failures, 0);
            assert!(
                guard.portal_root_hits >= 3,
                "expected >=3 portal root hits, got {}",
                guard.portal_root_hits
            );
            assert_eq!(guard.posts.len(), 1, "credentials must be posted once");
        }
        let launches = fs::read_to_string(tmp.join("chrome-argv.log"))
            .unwrap_or_default()
            .lines()
            .count();
        assert_eq!(launches, 1, "wait retries must reuse the single Chrome process");

        // 2. Non-retryable `max-user-sessions` fails immediately even with `--wait`.
        let state2 = Arc::new(Mutex::new(StandInState {
            redirect_path: Some("/dana-na/auth/url_default/welcome.cgi?p=max%2Duser%2Dsessions".into()),
            ..Default::default()
        }));
        let (port2, stop2) = spawn_stand_in_portal(Arc::clone(&state2));
        let url2 = format!("http://sslvpn.example.localhost:{port2}/");
        let parsed2 = parse_portal_url(&url2).unwrap();
        let res2 = run_browser_attempt(
            BrowserAttempt {
                paths: &test_paths,
                profile_id: "campus",
                browser: &browser_str,
                profile_dir: &tmp.join("p2"),
                portal_url: &url2,
                parsed_portal: &parsed2,
                headless: true,
                timeout: Duration::from_secs(15),
                mfa_grace: Duration::from_millis(1200),
                sign_in: Some(("s1234567".into(), "right-pw".into())),
                clear_keyring_on_reject: false,
                wait_retry: Some(Duration::from_millis(50)),
                notify_on_slot: None,
            },
            &uerr,
        );
        stop2.store(true, Ordering::Relaxed);
        assert_eq!(state2.lock().unwrap().portal_root_hits, 1);
        match res2 {
            Err(VpnError::Message(msg)) => assert!(msg.contains("max-user-sessions"), "got: {msg}"),
            other => panic!("expected immediate max-user-sessions error, got {other:?}"),
        }

        // 3. Post-SSO `max-sessions` (slot taken during ADFS/SAML) never retries or re-submits.
        let state3 = Arc::new(Mutex::new(StandInState {
            expected_user: "s1234567@example.edu".into(),
            expected_pass: "right-pw".into(),
            dsid: "dsid-never".into(),
            post_login_redirect: Some(
                "/dana-na/auth/url_default/welcome.cgi?p=max%2Dsessions".into(),
            ),
            ..Default::default()
        }));
        let (port3, stop3) = spawn_stand_in_portal(Arc::clone(&state3));
        let url3 = format!("http://sslvpn.example.localhost:{port3}/");
        let parsed3 = parse_portal_url(&url3).unwrap();
        let res3 = run_browser_attempt(
            BrowserAttempt {
                paths: &test_paths,
                profile_id: "campus",
                browser: &browser_str,
                profile_dir: &tmp.join("p3"),
                portal_url: &url3,
                parsed_portal: &parsed3,
                headless: true,
                timeout: Duration::from_secs(15),
                mfa_grace: Duration::from_millis(1200),
                sign_in: Some(("s1234567".into(), "right-pw".into())),
                clear_keyring_on_reject: false,
                wait_retry: Some(Duration::from_millis(50)),
                notify_on_slot: None,
            },
            &uerr,
        );
        stop3.store(true, Ordering::Relaxed);
        {
            let guard = state3.lock().unwrap();
            assert_eq!(guard.posts.len(), 1, "post-SSO max-sessions must never re-submit");
        }
        match res3 {
            Err(VpnError::Message(msg)) => assert!(msg.contains("max-sessions"), "got: {msg}"),
            other => panic!("expected post-SSO max-sessions failure, got {other:?}"),
        }

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn active_tunnel_reuse_respects_tcp_transport_requirement() {
        assert!(can_reuse_active_tunnel(
            false,
            || panic!("nm_udp_disabled should not run when TCP is not forced"),
            || panic!("esp_udp_active should not run when TCP is not forced"),
        ));
        assert!(can_reuse_active_tunnel(true, || true, || false));
        assert!(!can_reuse_active_tunnel(true, || true, || true));
        assert!(!can_reuse_active_tunnel(
            true,
            || false,
            || panic!("esp_udp_active should not run when disable_udp=no"),
        ));
    }

    #[test]
    fn chrome_proxy_split_args_pair_proxy_server_and_bypass_without_loopback_removal() {
        let portal = parse_portal_url("https://sslvpn.example.edu").unwrap();
        assert_eq!(
            chrome_proxy_args_for_candidate(&portal, Some("socks5h://127.0.0.1:1080"), false),
            vec![
                "--proxy-server=socks5://127.0.0.1:1080".to_string(),
                "--proxy-bypass-list=sslvpn.example.edu;*.example.edu".to_string(),
            ]
        );
        assert_eq!(
            chrome_proxy_args_for_candidate(&portal, Some("http://127.0.0.1:1080/"), false),
            vec![
                "--proxy-server=http://127.0.0.1:1080".to_string(),
                "--proxy-bypass-list=sslvpn.example.edu;*.example.edu".to_string(),
            ]
        );
        // Reject embedded credentials, control chars, unsupported schemes, and loopback test URLs.
        assert_eq!(
            chrome_proxy_args_for_candidate(&portal, Some("http://user:pw@127.0.0.1:1080"), false),
            vec!["--no-proxy-server".to_string()]
        );
        assert_eq!(
            chrome_proxy_args_for_candidate(&portal, Some("http://127.0.0.1:1080\nfoo"), false),
            vec!["--no-proxy-server".to_string()]
        );
        let local = parse_portal_url("http://sslvpn.example.localhost:12345/").unwrap();
        assert_eq!(
            chrome_proxy_args_for_candidate(&local, Some("http://127.0.0.1:1080"), false),
            vec!["--no-proxy-server".to_string()]
        );
    }

    #[test]
    fn ensure_fast_path_requires_fresh_verified_epoch_and_up_tunnel() {
        let mut rt = VpnRuntimeFile {
            connection_name: None,
            phase: "on".to_string(),
            rtt_ms: Some(12),
            updated_epoch: 1000,
            last_verified_epoch: Some(995),
            credentials_stored: Some(true),
            detail: None,
        };
        assert!(is_ensure_cache_fresh(&rt, 1005, true));
        assert!(!is_ensure_cache_fresh(&rt, 1005, false));
        assert!(!is_ensure_cache_fresh(&rt, 1020, true));

        // Credential update bumps updated_epoch, but cleared last_verified_epoch stays stale.
        rt.last_verified_epoch = None;
        assert!(!is_ensure_cache_fresh(&rt, 1000, true));
    }

    #[test]
    fn proc_net_udp_parser_detects_active_esp_port_4500() {
        let with_esp = "\
  sl  local_address rem_address   st tx_queue rx_queue tr tm->when retrnsmt   uid  timeout inode ref pointer drops
   1: 6C08A8C0:E101 010440A1:1194 01 00000000:00000000 00:00000000 00000000   121        0 12345 2 0000000000000000 0
";
        assert!(parse_proc_net_udp_has_esp(with_esp));

        let unconnected_only = "\
  sl  local_address rem_address   st tx_queue rx_queue tr tm->when retrnsmt   uid  timeout inode ref pointer drops
   1: 00000000:1194 00000000:0000 07 00000000:00000000 00:00000000 00000000   121        0 12345 2 0000000000000000 0
   2: 6C08A8C0:C350 050505DF:0035 01 00000000:00000000 00:00000000 00000000  1000        0 12346 2 0000000000000000 0
";
        assert!(!parse_proc_net_udp_has_esp(unconnected_only));
        assert!(!parse_proc_net_udp_has_esp(""));
    }

    #[test]
    fn provider_kind_parses_ivanti_and_gp() {
        assert_eq!(
            VpnProviderKind::parse("ivanti-pulse").unwrap(),
            VpnProviderKind::IvantiPulse
        );
        assert_eq!(
            VpnProviderKind::parse("pulse").unwrap(),
            VpnProviderKind::IvantiPulse
        );
        assert_eq!(VpnProviderKind::parse("ivanti-nc").unwrap(), VpnProviderKind::IvantiNc);
        assert_eq!(VpnProviderKind::parse("nc").unwrap(), VpnProviderKind::IvantiNc);
        assert_eq!(VpnProviderKind::parse("").unwrap(), VpnProviderKind::IvantiNc);
        assert_eq!(VpnProviderKind::parse("globalprotect").unwrap(), VpnProviderKind::GlobalProtect);
        assert!(VpnProviderKind::parse("unknown").is_err());
        assert_eq!(
            VpnProviderKind::IvantiPulse.format_nm_cookie_secret("abc"),
            "abc"
        );
        assert_eq!(
            VpnProviderKind::IvantiNc.format_nm_cookie_secret("abc"),
            "DSID=abc"
        );
        assert_eq!(
            parse_nm_vpn_data_field(
                "cookie-flags = 2, disable_udp = no, gateway = sslvpn.example.edu, protocol = pulse",
                "protocol"
            )
            .as_deref(),
            Some("pulse")
        );
        assert_eq!(
            parse_nm_vpn_data_field("protocol=nc,disable_udp=no", "protocol").as_deref(),
            Some("nc")
        );
    }

    #[test]
    fn mfa_stability_tracker_resets_on_transitions_and_splits_fg_bg_budgets() {
        let t0 = Instant::now();
        let grace = Duration::from_secs(15);
        let mut tracker = MfaStabilityTracker::default();

        assert!(!tracker.observe_static("https://duo/prompt\nChecking device".into(), t0, grace));
        assert!(!tracker.observe_static(
            "https://duo/prompt\nChecking device".into(),
            t0 + Duration::from_secs(10),
            grace
        ));
        // Page text transition resets the stability clock.
        assert!(!tracker.observe_static(
            "https://duo/prompt\nSuccess! Logging you in".into(),
            t0 + Duration::from_secs(11),
            grace
        ));
        assert!(!tracker.observe_static(
            "https://duo/prompt\nSuccess! Logging you in".into(),
            t0 + Duration::from_secs(20),
            grace
        ));
        // Only after a full `grace` of visibly unchanged content does it escalate.
        assert!(tracker.observe_static(
            "https://duo/prompt\nSuccess! Logging you in".into(),
            t0 + Duration::from_secs(26),
            grace
        ));

        // Loading / navigation clears the tracker cleanly.
        tracker.reset();
        assert!(!tracker.observe_static(
            "https://duo/prompt\nApprove push".into(),
            t0 + Duration::from_secs(30),
            grace
        ));

        // Background headless gets more runway than interactive foreground escalation.
        assert_eq!(DEFAULT_HEADLESS_FG_MFA_GRACE, Duration::from_secs(6));
        assert_eq!(DEFAULT_HEADLESS_BG_MFA_GRACE, Duration::from_secs(15));
        assert_eq!(
            headless_total_timeout(true, DEFAULT_HEADLESS_FG_MFA_GRACE),
            Duration::from_secs(30)
        );
        assert_eq!(
            headless_total_timeout(false, DEFAULT_HEADLESS_BG_MFA_GRACE),
            Duration::from_secs(45)
        );
        assert_eq!(
            headless_total_timeout(false, Duration::from_secs(30)),
            Duration::from_secs(50)
        );
    }

    #[test]
    fn busy_ssh_cmdline_classifier_ignores_idle_mux_and_waypipe() {
        assert!(!is_busy_ssh_cmdline("ssh", b"ssh: /tmp/ssh-1000-abc [mux]\0"));
        assert!(!is_busy_ssh_cmdline("ssh", b"ssh\0-G\0hub\0"));
        assert!(!is_busy_ssh_cmdline("ssh", b"ssh\0-O\0check\0host-a\0"));
        assert!(!is_busy_ssh_cmdline("ssh", b"ssh\0-N\0-R\0/tmp/waypipe.sock\0host-a\0"));
        assert!(is_busy_ssh_cmdline("ssh", b"ssh\0host-a\0"));
        assert!(is_busy_ssh_cmdline("rsync", b"rsync\0-az\0host-a-bulk:/data/\0.\0"));
        assert!(is_busy_ssh_cmdline("scp", b"scp\0a\0host-a-bulk:/tmp/\0"));
        assert!(is_busy_ssh_cmdline("sftp", b"sftp\0host-a-bulk\0"));
        assert!(!is_busy_ssh_cmdline(
            "mosh-client",
            b"mosh-client\x00100.64.0.2\x0060001\x00"
        ));
    }

    #[test]
    fn vpn_locks_create_private_state_ancestors() {
        for (idx, acquire) in [
            ("supervisor", true),
            ("connect", false),
        ] {
            let root = std::env::temp_dir().join(format!(
                "dotfiles-vpn-lock-perms-{}-{idx}",
                std::process::id(),
            ));
            let _ = fs::remove_dir_all(&root);
            fs::create_dir_all(&root).unwrap();
            let paths = VpnPaths::under_root(&root);
            if acquire {
                let guard = acquire_supervisor_lock(&paths, "demo").unwrap();
                assert!(guard.is_some());
            } else {
                let _guard = acquire_connect_lock(&paths, "demo").unwrap();
            }
            for dir in [
                root.join(".local"),
                root.join(".local/state"),
                root.join(".local/state/dotfiles"),
                root.join(".local/state/dotfiles/vpn"),
            ] {
                let mode = fs::symlink_metadata(&dir).unwrap().permissions().mode() & 0o777;
                assert_eq!(mode, 0o700, "{idx}: {} had mode {:o}", dir.display(), mode);
            }
            let _ = fs::remove_dir_all(&root);
        }
    }
}
