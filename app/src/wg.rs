use crate::infra::{
    active_machine_name, deployed_context, deployed_context_strict, deployed_local_target, home_dir, which,
    xdg_state_home,
};
use crate::process::{run_capture, run_probe};
use crate::model::WgDoctorCheck;
use crate::ui::Ui;
use crate::underlay;
use anyhow::{Context, Result, anyhow, bail};
use clap::Subcommand;
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};
use std::env;
use std::fs::{self, File, OpenOptions};
use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::{Ipv4Addr, SocketAddr, TcpStream};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

pub const WG_UNIT: &str = "wg.service";
pub const WG_IFACE: &str = "wg0";
/// Human-readable NetworkManager connection profile name shown in desktop VPN trays.
/// Decoupled from `WG_IFACE` (`wg0`), which remains the Linux kernel interface name.
pub const DEFAULT_CONNECTION_NAME: &str = "dotfiles-wg";
pub const WG_SUBNET_CIDR: &str = "100.64.0.0/24";
pub const WG_SUBNET_PREFIX: u8 = 24;
pub const DEFAULT_LISTEN_PORT: u16 = 28518;
pub const DEFAULT_MTU: u16 = 1280;
pub const DEFAULT_PERSISTENT_KEEPALIVE: u16 = 25;

const MIN_SING_BOX_VERSION: (u32, u32, u32) = (1, 14, 0);
const CAMPUS_PROBE_TIMEOUT: Duration = Duration::from_millis(350);
const WG_BANNER_TIMEOUT: Duration = Duration::from_millis(1200);
const RESPONDER_WATCH_INTERVAL: Duration = Duration::from_secs(5);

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

struct FileLock {
    _file: File,
}

impl FileLock {
    fn acquire_blocking(path: &Path) -> Result<Self> {
        if let Some(parent) = path.parent() {
            ensure_private_dir(parent)?;
        }
        refuse_symlink(path)?;
        let file = OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .mode(0o600)
            .open(path)
            .with_context(|| format!("open lock {}", path.display()))?;
        // SAFETY: `file` owns a valid open file descriptor.
        let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX) };
        if rc != 0 {
            return Err(io::Error::last_os_error())
                .with_context(|| format!("lock {}", path.display()));
        }
        Ok(Self { _file: file })
    }

    fn try_acquire_nonblocking(path: &Path) -> Result<Option<Self>> {
        if let Some(parent) = path.parent() {
            ensure_private_dir(parent)?;
        }
        refuse_symlink(path)?;
        let file = OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .mode(0o600)
            .open(path)
            .with_context(|| format!("open lock {}", path.display()))?;
        // SAFETY: `file` owns a valid open file descriptor.
        let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
        if rc != 0 {
            let err = io::Error::last_os_error();
            if err.raw_os_error() == Some(libc::EWOULDBLOCK) {
                return Ok(None);
            }
            return Err(err).with_context(|| format!("lock {}", path.display()));
        }
        Ok(Some(Self { _file: file }))
    }
}

#[derive(Subcommand, Debug)]
pub enum WgAction {
    /// Show WireGuard mesh status, backend, route, and live RTT probe (default)
    Status {
        /// Emit machine-readable JSON
        #[arg(long)]
        json: bool,
    },
    /// Generate or verify this host's local WireGuard keypair and print only the public key
    Init {
        /// Print only the 44-character base64 public key on stdout
        #[arg(long)]
        quiet: bool,
    },
    /// Collect public keys from mesh peers over SSH, encrypt topology.toml, and activate remote peers
    Bootstrap {
        /// Hub host alias (default: topology or configured hub)
        #[arg(long)]
        hub: Option<String>,
        /// Responder host alias (default: topology or configured responder)
        #[arg(long)]
        responder: Option<String>,
        /// Hub UDP listen port (default: 28518)
        #[arg(long)]
        listen_port: Option<u16>,
        /// Only generate and encrypt topology.toml locally without pushing to remote peers
        #[arg(long)]
        local_only: bool,
        /// Show planned actions without modifying remote hosts or chezmoi source
        #[arg(long)]
        dry_run: bool,
    },
    /// Run WireGuard service in the foreground (invoked by wg.service on hub/responder)
    Run,
    /// Enable WireGuard mesh (kernel wg0 via NetworkManager on peers; wg.service on hub/responder)
    On,
    /// Remove SSH drop-in and deactivate WireGuard mesh
    Off {
        /// Retire managed NetworkManager profiles too, preserving keys and topology
        #[arg(long)]
        retire: bool,
    },
    /// Toggle WireGuard mesh on or off
    Toggle,
    /// Refresh WireGuard configuration and reactivate
    Restart,
    /// Internal SSH Match exec helper: ensure campus VPN and kernel wg0 are up
    #[command(hide = true)]
    Ensure,
    /// Pure non-activating refresh of existing ~/.ssh/config.d/10-dotfiles-wg.conf
    #[command(hide = true)]
    RefreshSsh,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct WgPeer {
    pub role: String,
    pub address: String,
    pub public_key: String,
    #[serde(default = "default_ssh_port")]
    pub ssh_port: u16,
    #[serde(default = "default_keepalive")]
    pub persistent_keepalive: u16,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub endpoint: Option<String>,
}

fn default_ssh_port() -> u16 {
    22
}

fn default_keepalive() -> u16 {
    DEFAULT_PERSISTENT_KEEPALIVE
}

impl WgPeer {
    pub fn ipv4(&self) -> Result<Ipv4Addr> {
        parse_ipv4_cidr32(&self.address)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct WgTopology {
    #[serde(default)]
    pub connection_name: Option<String>,
    pub hub: String,
    pub listen_port: u16,
    pub mtu: u16,
    pub peers: BTreeMap<String, WgPeer>,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct WgStatusReport {
    pub machine: String,
    pub role: Option<String>,
    pub backend: String,
    pub state: String,
    pub active: bool,
    pub enabled: bool,
    pub service_state: String,
    pub unit_present: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sing_box: Option<String>,
    pub key_present: bool,
    pub topology_present: bool,
    pub address: Option<String>,
    pub mtu: Option<u16>,
    pub dropin_present: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub dropin_stale: bool,
    pub route: Option<String>,
    pub hub_reachable: Option<bool>,
    pub rtt_ms: Option<u64>,
    pub linger: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

#[derive(Debug, Clone)]
struct WgPaths {
    home: PathBuf,
    /// Canonical `~/.local/share/dotfiles/wg` — NEVER shifted by `XDG_DATA_HOME`,
    /// guaranteeing secret-bearing files stay inside `policy.toml` / `agent-jail` /
    /// Codex `key-guard` masks.
    data_dir: PathBuf,
    state_dir: PathBuf,
    /// Canonical `~/.config/dotfiles/wireguard` matching chezmoi's deployed path.
    config_dir: PathBuf,
    private_key: PathBuf,
    public_key: PathBuf,
    runtime_config: PathBuf,
    enabled_file: PathBuf,
    init_lock: PathBuf,
    lifecycle_lock: PathBuf,
    run_lock: PathBuf,
    topology: PathBuf,
    ssh_dropin: PathBuf,
    unit_file: PathBuf,
}

impl WgPaths {
    fn from_home(home: &Path) -> Self {
        let use_xdg = home == home_dir();
        let state_root = if use_xdg {
            xdg_state_home(home)
        } else {
            home.join(".local/state")
        };
        let data_dir = home.join(".local/share/dotfiles/wg");
        let state_dir = state_root.join("dotfiles/wg");
        let config_dir = home.join(".config/dotfiles/wireguard");
        Self {
            home: home.to_path_buf(),
            private_key: data_dir.join("private.key"),
            public_key: data_dir.join("public.key"),
            runtime_config: data_dir.join("runtime-config.json"),
            enabled_file: state_dir.join("enabled"),
            init_lock: state_dir.join("init.lock"),
            lifecycle_lock: state_dir.join("lifecycle.lock"),
            run_lock: state_dir.join("run.lock"),
            topology: config_dir.join("topology.toml"),
            ssh_dropin: home.join(".ssh/config.d/10-dotfiles-wg.conf"),
            unit_file: home.join(".config/systemd/user").join(WG_UNIT),
            data_dir,
            state_dir,
            config_dir,
        }
    }

    fn from_env() -> Self {
        Self::from_home(&home_dir())
    }
}

// Missing fleet data is not evidence that the initiator needs no VPN.
fn local_machine_and_vpns() -> Result<(String, Vec<String>)> {
    let (_, data) = deployed_context_strict(&home_dir())
        .filter(|(_, d)| d.active_target().is_ok_and(|m| m.wg))
        .context("WireGuard not configured for this machine; check fleet.json or run `dotfiles sync`")?;
    Ok((data.active_target_name().to_owned(), data.vpns_for(&data.host)))
}

fn connection_name(topo: Option<&WgTopology>) -> String {
    topo.and_then(|t| t.connection_name.clone())
        .or_else(|| {
            deployed_context_strict(&home_dir())
                .and_then(|(_, d)| d.wireguard.connection_name)
        })
        .unwrap_or_else(|| DEFAULT_CONNECTION_NAME.to_string())
}

fn validate_connection_name(name: &str) -> Result<()> {
    if name.trim().is_empty() || name.chars().any(|c| c.is_control() || matches!(c, '\'' | '"' | '\\')) {
        bail!("invalid NetworkManager connection name");
    }
    Ok(())
}

type SingBoxVersionRank = ((u32, u32, u32), bool);

fn parse_sing_box_version_output(output: &str) -> Result<(SingBoxVersionRank, bool, bool)> {
    let mut version = None;
    let mut has_wg = false;
    let mut has_gvisor = false;
    for line in output.lines() {
        let trimmed = line.trim();
        if let Some(rest) = trimmed.strip_prefix("sing-box version ") {
            let ver_token = rest.split_whitespace().next().unwrap_or("");
            let release = ver_token.trim_start_matches('v').split('+').next().unwrap_or("");
            let mut parts = release.splitn(2, '-');
            let core = parts.next().unwrap_or("");
            let is_stable = parts.next().is_none();
            let nums: Vec<u32> = core
                .split('.')
                .filter_map(|p| p.parse::<u32>().ok())
                .collect();
            if nums.len() >= 2 {
                let ver = (nums[0], nums[1], nums.get(2).copied().unwrap_or(0));
                version = Some((ver, is_stable));
            }
        } else if let Some(tags) = trimmed.strip_prefix("Tags:") {
            for tag in tags.split(',').map(str::trim) {
                if tag == "with_wireguard" {
                    has_wg = true;
                } else if tag == "with_gvisor" {
                    has_gvisor = true;
                }
            }
        }
    }
    let ver = version.ok_or_else(|| anyhow!("unrecognized `sing-box version` output"))?;
    Ok((ver, has_wg, has_gvisor))
}

fn verify_sing_box_binary(bin: &Path) -> Result<SingBoxVersionRank> {
    let (rc, stdout, stderr) = crate::process::capture(
        Command::new(bin).arg("version"),
        Duration::from_secs(10),
    ).with_context(|| format!("run {} version", bin.display()))?;
    if rc != 0 {
        bail!("{} version exited non-zero", bin.display());
    }
    let text = format!("{stdout}\n{stderr}");
    let ((ver, is_stable), has_wg, has_gvisor) = parse_sing_box_version_output(&text)?;
    if ver < MIN_SING_BOX_VERSION {
        bail!(
            "{} is sing-box {}.{}.{} (need >= {}.{}.{})",
            bin.display(),
            ver.0,
            ver.1,
            ver.2,
            MIN_SING_BOX_VERSION.0,
            MIN_SING_BOX_VERSION.1,
            MIN_SING_BOX_VERSION.2
        );
    }
    if !has_wg || !has_gvisor {
        bail!(
            "{} missing required build tags (with_wireguard={has_wg}, with_gvisor={has_gvisor})",
            bin.display()
        );
    }
    Ok((ver, is_stable))
}

/// Locate a compatible `sing-box` 1.14+ (`with_wireguard`, `with_gvisor`) binary (used on `hub`).
pub fn find_sing_box_checked(home: &Path) -> (Option<PathBuf>, Option<String>) {
    find_sing_box_with_paths(
        home,
        env::var_os("DOTFILES_SING_BOX_BIN").map(PathBuf::from),
        which("sing-box"),
    )
}

fn find_sing_box_with_paths(
    home: &Path,
    override_bin: Option<PathBuf>,
    path_bin: Option<PathBuf>,
) -> (Option<PathBuf>, Option<String>) {
    let mut first_incompat = None;
    let mut seen = BTreeSet::new();
    let mut probe = |bin: &Path| {
        if !is_executable_file(bin) || !seen.insert(bin.to_owned()) {
            return None;
        }
        verify_sing_box_binary(bin)
            .inspect_err(|err| {
                first_incompat.get_or_insert_with(|| err.to_string());
            })
            .ok()
    };

    for bin in override_bin.into_iter().chain([
        home.join(".local/opt/dotfiles/bin/sing-box"),
        home.join(".local/share/mise/shims/sing-box"),
        home.join(".pixi/bin/sing-box"),
        home.join(".local/bin/sing-box"),
    ]).chain(path_bin)
    {
        if probe(&bin).is_some() {
            return (Some(bin), None);
        }
    }

    (None, first_incompat)
}

fn is_executable_file(path: &Path) -> bool {
    fs::metadata(path)
        .map(|m| m.is_file() && (m.permissions().mode() & 0o111 != 0))
        .unwrap_or(false)
}

fn refuse_symlink(path: &Path) -> Result<()> {
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_symlink() => {
            bail!("refusing symlink at {}", path.display())
        }
        _ => Ok(()),
    }
}

fn ensure_private_dir(dir: &Path) -> Result<()> {
    refuse_symlink(dir)?;
    if dir.exists() && !dir.is_dir() {
        bail!("expected directory at {}", dir.display());
    }
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(dir)
        .with_context(|| format!("create {}", dir.display()))?;
    refuse_symlink(dir)?;
    fs::set_permissions(dir, fs::Permissions::from_mode(0o700))
        .with_context(|| format!("chmod 0700 {}", dir.display()))?;
    Ok(())
}

fn write_atomic_private(path: &Path, content: &str) -> Result<()> {
    let parent = path
        .parent()
        .ok_or_else(|| anyhow!("missing parent directory for {}", path.display()))?;
    refuse_symlink(parent)?;
    refuse_symlink(path)?;

    let pid = std::process::id();
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.subsec_nanos())
        .unwrap_or(0);
    let tmp_name = format!(
        ".{}.tmp.{pid}.{nanos}",
        path.file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("dotfiles-wg")
    );
    let tmp_path = parent.join(tmp_name);
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&tmp_path)
        .with_context(|| format!("open temp file {}", tmp_path.display()))?;
    if let Err(err) = file
        .write_all(content.as_bytes())
        .and_then(|_| file.sync_all())
    {
        let _ = fs::remove_file(&tmp_path);
        return Err(err).with_context(|| format!("write {}", tmp_path.display()));
    }
    drop(file);
    fs::set_permissions(&tmp_path, fs::Permissions::from_mode(0o600))
        .with_context(|| format!("chmod 0600 {}", tmp_path.display()))?;
    fs::rename(&tmp_path, path)
        .with_context(|| format!("rename {} -> {}", tmp_path.display(), path.display()))?;
    Ok(())
}

fn check_private_file_mode(path: &Path) -> Result<()> {
    let meta = fs::symlink_metadata(path)
        .with_context(|| format!("stat {}", path.display()))?;
    if meta.file_type().is_symlink() {
        bail!("refusing symlink at {}", path.display());
    }
    if !meta.is_file() {
        bail!("expected regular file at {}", path.display());
    }
    let mode = meta.permissions().mode() & 0o7777;
    if mode & 0o077 != 0 {
        bail!(
            "{} has loose permissions 0o{mode:o} (expected 0o600)",
            path.display()
        );
    }
    Ok(())
}

fn create_cloexec_pipe() -> Result<(OwnedFd, OwnedFd)> {
    let mut fds = [0 as libc::c_int; 2];
    // SAFETY: `fds` is a valid 2-int buffer for `pipe2`.
    let rc = unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) };
    if rc != 0 {
        return Err(io::Error::last_os_error()).context("pipe2");
    }
    // SAFETY: `pipe2` succeeded and returned two newly allocated descriptors.
    unsafe { Ok((OwnedFd::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1]))) }
}

// --- Base64 & RFC 7748 X25519 key derivation (zero external crates) --------

fn decode_wg_key_bytes(raw: &str) -> Option<[u8; 32]> {
    let s = raw.trim();
    let bytes = s.as_bytes();
    if bytes.len() != 44 || bytes[43] != b'=' {
        return None;
    }
    let decode = |b: u8| -> Option<u8> {
        match b {
            b'A'..=b'Z' => Some(b - b'A'),
            b'a'..=b'z' => Some(b - b'a' + 26),
            b'0'..=b'9' => Some(b - b'0' + 52),
            b'+' => Some(62),
            b'/' => Some(63),
            _ => None,
        }
    };
    let mut vals = [0u8; 43];
    for (i, &b) in bytes[..43].iter().enumerate() {
        vals[i] = decode(b)?;
    }
    if vals[42] & 0b11 != 0 {
        return None;
    }
    let mut out = [0u8; 32];
    for g in 0..10 {
        let v0 = vals[g * 4];
        let v1 = vals[g * 4 + 1];
        let v2 = vals[g * 4 + 2];
        let v3 = vals[g * 4 + 3];
        out[g * 3] = (v0 << 2) | (v1 >> 4);
        out[g * 3 + 1] = (v1 << 4) | (v2 >> 2);
        out[g * 3 + 2] = (v2 << 6) | v3;
    }
    out[30] = (vals[40] << 2) | (vals[41] >> 4);
    out[31] = (vals[41] << 4) | (vals[42] >> 2);
    Some(out)
}

fn encode_wg_key_bytes(bytes: &[u8; 32]) -> String {
    const ALPHABET: &[u8; 64] =
        b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(44);
    for chunk in bytes.chunks(3) {
        let b0 = chunk[0] as usize;
        let b1 = chunk.get(1).copied().unwrap_or(0) as usize;
        let b2 = chunk.get(2).copied().unwrap_or(0) as usize;
        out.push(ALPHABET[b0 >> 2] as char);
        out.push(ALPHABET[((b0 & 0x03) << 4) | (b1 >> 4)] as char);
        if chunk.len() > 1 {
            out.push(ALPHABET[((b1 & 0x0f) << 2) | (b2 >> 6)] as char);
        } else {
            out.push('=');
        }
        if chunk.len() > 2 {
            out.push(ALPHABET[b2 & 0x3f] as char);
        } else {
            out.push('=');
        }
    }
    out
}

/// Validate a standard base64-encoded 32-byte WireGuard Curve25519 key (44 chars).
pub fn is_valid_wg_key(raw: &str) -> bool {
    decode_wg_key_bytes(raw).is_some()
}

type Gf = [i64; 16];

fn gf_car(o: &mut Gf) {
    for i in 0..16 {
        o[i] += 1 << 16;
        let c = o[i] >> 16;
        o[(i + 1) * usize::from(i < 15)] += c - 1 + 37 * (c - 1) * i64::from(i == 15);
        o[i] -= c << 16;
    }
}

fn gf_sel(p: &mut Gf, q: &mut Gf, b: i64) {
    let c = !(b - 1);
    for i in 0..16 {
        let t = c & (p[i] ^ q[i]);
        p[i] ^= t;
        q[i] ^= t;
    }
}

fn gf_add(a: &Gf, b: &Gf) -> Gf {
    let mut o = [0i64; 16];
    for i in 0..16 {
        o[i] = a[i] + b[i];
    }
    o
}

fn gf_sub(a: &Gf, b: &Gf) -> Gf {
    let mut o = [0i64; 16];
    for i in 0..16 {
        o[i] = a[i] - b[i];
    }
    o
}

fn gf_mul(a: &Gf, b: &Gf) -> Gf {
    let mut t = [0i64; 31];
    for i in 0..16 {
        for j in 0..16 {
            t[i + j] += a[i] * b[j];
        }
    }
    for i in 0..15 {
        t[i] += 38 * t[i + 16];
    }
    let mut o = [0i64; 16];
    o.copy_from_slice(&t[..16]);
    gf_car(&mut o);
    gf_car(&mut o);
    o
}

fn gf_sq(a: &Gf) -> Gf {
    gf_mul(a, a)
}

fn gf_inv(i: &Gf) -> Gf {
    let mut c = *i;
    for a in (0..=253).rev() {
        c = gf_sq(&c);
        if a != 2 && a != 4 {
            c = gf_mul(&c, i);
        }
    }
    c
}

fn gf_pack(n: &Gf) -> [u8; 32] {
    let mut t = *n;
    gf_car(&mut t);
    gf_car(&mut t);
    gf_car(&mut t);
    let mut m = [0i64; 16];
    for _ in 0..2 {
        m[0] = t[0] - 0xffed;
        for i in 1..15 {
            m[i] = t[i] - 0xffff - ((m[i - 1] >> 16) & 1);
            m[i - 1] &= 0xffff;
        }
        m[15] = t[15] - 0x7fff - ((m[14] >> 16) & 1);
        let b = (m[15] >> 16) & 1;
        m[14] &= 0xffff;
        gf_sel(&mut t, &mut m, 1 - b);
    }
    let mut out = [0u8; 32];
    for i in 0..16 {
        out[2 * i] = (t[i] & 0xff) as u8;
        out[2 * i + 1] = ((t[i] >> 8) & 0xff) as u8;
    }
    out
}

/// Constant-time RFC 7748 X25519 public key derivation (`u = 9`).
pub fn derive_x25519_public_key_b64(private_key_b64: &str) -> Result<String> {
    let mut z = decode_wg_key_bytes(private_key_b64)
        .ok_or_else(|| anyhow!("invalid WireGuard private key encoding"))?;
    z[0] &= 248;
    z[31] = (z[31] & 127) | 64;

    let mut x = [0i64; 16];
    x[0] = 9;
    let mut a = [0i64; 16];
    a[0] = 1;
    let mut b = x;
    let mut c = [0i64; 16];
    let mut d = [0i64; 16];
    d[0] = 1;
    let mut c121665 = [0i64; 16];
    c121665[0] = 0xdb41;
    c121665[1] = 1;

    for i in (0..=254).rev() {
        let r = i64::from((z[i >> 3] >> (i & 7)) & 1);
        gf_sel(&mut a, &mut b, r);
        gf_sel(&mut c, &mut d, r);
        let e = gf_add(&a, &c);
        a = gf_sub(&a, &c);
        c = gf_add(&b, &d);
        b = gf_sub(&b, &d);
        d = gf_sq(&e);
        let f = gf_sq(&a);
        a = gf_mul(&c, &a);
        c = gf_mul(&b, &e);
        let e2 = gf_add(&a, &c);
        a = gf_sub(&a, &c);
        b = gf_sq(&a);
        c = gf_sub(&d, &f);
        a = gf_mul(&c, &c121665);
        a = gf_add(&a, &d);
        c = gf_mul(&c, &a);
        a = gf_mul(&d, &f);
        d = gf_mul(&b, &x);
        b = gf_sq(&e2);
        gf_sel(&mut a, &mut b, r);
        gf_sel(&mut c, &mut d, r);
    }

    let inv_c = gf_inv(&c);
    let pub_gf = gf_mul(&a, &inv_c);
    Ok(encode_wg_key_bytes(&gf_pack(&pub_gf)))
}

fn generate_random_wg_private_key() -> Result<String> {
    let mut bytes = [0u8; 32];
    let mut f = File::open("/dev/urandom").context("open /dev/urandom")?;
    f.read_exact(&mut bytes).context("read /dev/urandom")?;
    // Clamp per RFC 7748 Section 5 (matches WireGuard / sing-box keygen).
    bytes[0] &= 248;
    bytes[31] = (bytes[31] & 127) | 64;
    Ok(encode_wg_key_bytes(&bytes))
}

// --- Strict topology.toml parser & serializer ------------------------------

pub fn parse_ipv4_cidr32(raw: &str) -> Result<Ipv4Addr> {
    let s = raw.trim();
    let Some((ip_part, prefix)) = s.split_once('/') else {
        bail!("invalid WireGuard address {s:?}: expected IPv4/32");
    };
    if prefix != "32" {
        bail!("invalid WireGuard address {s:?}: prefix must be /32");
    }
    ip_part
        .parse::<Ipv4Addr>()
        .with_context(|| format!("invalid IPv4 address in {s:?}"))
}

fn parse_toml_string(val: &str, lineno: usize) -> Result<String> {
    let trimmed = val.trim();
    if trimmed.len() >= 2 && trimmed.starts_with('"') && trimmed.ends_with('"') {
        let inner = &trimmed[1..trimmed.len() - 1];
        let mut out = String::with_capacity(inner.len());
        let mut chars = inner.chars();
        while let Some(c) = chars.next() {
            if c == '\\' {
                match chars.next() {
                    Some('\\') => out.push('\\'),
                    Some('"') => out.push('"'),
                    Some('n') => out.push('\n'),
                    Some('t') => out.push('\t'),
                    Some(other) => bail!("topology.toml:{lineno}: unsupported escape \\{other}"),
                    None => bail!("topology.toml:{lineno}: trailing backslash"),
                }
            } else {
                out.push(c);
            }
        }
        return Ok(out);
    }
    if trimmed.len() >= 2 && trimmed.starts_with('\'') && trimmed.ends_with('\'') {
        return Ok(trimmed[1..trimmed.len() - 1].to_string());
    }
    bail!("topology.toml:{lineno}: expected quoted string, got {trimmed:?}");
}

fn strip_toml_comment(line: &str) -> &str {
    let mut in_dq = false;
    let mut in_sq = false;
    let mut escaped = false;
    for (idx, ch) in line.char_indices() {
        if escaped {
            escaped = false;
            continue;
        }
        match ch {
            '\\' if in_dq => escaped = true,
            '"' if !in_sq => in_dq = !in_dq,
            '\'' if !in_dq => in_sq = !in_sq,
            '#' if !in_dq && !in_sq => return &line[..idx],
            _ => {}
        }
    }
    line
}

fn parse_toml_u16(val: &str, lineno: usize, field: &str) -> Result<u16> {
    val.trim()
        .parse::<u16>()
        .with_context(|| format!("topology.toml:{lineno}: invalid integer for {field}: {val:?}"))
}

pub fn parse_topology_toml(text: &str) -> Result<WgTopology> {
    let mut hub = None;
    let mut connection_name = None;
    let mut listen_port = DEFAULT_LISTEN_PORT;
    let mut mtu = DEFAULT_MTU;
    let mut raw_peers: BTreeMap<String, BTreeMap<String, (usize, String)>> = BTreeMap::new();
    let mut current_peer: Option<String> = None;

    for (idx, raw_line) in text.lines().enumerate() {
        let lineno = idx + 1;
        let line = strip_toml_comment(raw_line).trim();
        if line.is_empty() {
            continue;
        }
        if line.starts_with('[') && line.ends_with(']') {
            let header = line[1..line.len() - 1].trim();
            let Some(peer_name) = header.strip_prefix("peers.") else {
                bail!("topology.toml:{lineno}: unsupported table [{header}]");
            };
            let peer_name = peer_name.trim().trim_matches('"');
            if peer_name.is_empty()
                || !peer_name
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
            {
                bail!("topology.toml:{lineno}: invalid peer name {peer_name:?}");
            }
            if raw_peers.contains_key(peer_name) {
                bail!("topology.toml:{lineno}: duplicate table [peers.{peer_name}]");
            }
            raw_peers.insert(peer_name.to_string(), BTreeMap::new());
            current_peer = Some(peer_name.to_string());
            continue;
        }
        let Some((k, v)) = line.split_once('=') else {
            bail!("topology.toml:{lineno}: expected key = value");
        };
        let key = k.trim();
        let val = v.trim();
        if let Some(peer_name) = &current_peer {
            let tbl = raw_peers.get_mut(peer_name).expect("inserted above");
            if tbl
                .insert(key.to_string(), (lineno, val.to_string()))
                .is_some()
            {
                bail!("topology.toml:{lineno}: duplicate key {key:?} in [peers.{peer_name}]");
            }
        } else {
            match key {
                "hub" => hub = Some(parse_toml_string(val, lineno)?),
                "connection_name" => connection_name = Some(parse_toml_string(val, lineno)?),
                "listen_port" => listen_port = parse_toml_u16(val, lineno, "listen_port")?,
                "mtu" => mtu = parse_toml_u16(val, lineno, "mtu")?,
                // Tolerate legacy loopback port-forward keys from pre-L3 encrypted topology files.
                "local_ssh_port" | "responder_local_ssh_port" => {
                    let _ = parse_toml_u16(val, lineno, key)?;
                }
                other => bail!("topology.toml:{lineno}: unknown top-level key {other:?}"),
            }
        }
    }

    let mut peers = BTreeMap::new();
    for (name, fields) in raw_peers {
        let mut role = None;
        let mut address = None;
        let mut public_key = None;
        let mut ssh_port = 22u16;
        let mut persistent_keepalive = DEFAULT_PERSISTENT_KEEPALIVE;
        let mut endpoint = None;

        for (k, (lineno, v)) in fields {
            match k.as_str() {
                "role" => role = Some(parse_toml_string(&v, lineno)?),
                "address" => address = Some(parse_toml_string(&v, lineno)?),
                "public_key" => public_key = Some(parse_toml_string(&v, lineno)?),
                "ssh_port" => ssh_port = parse_toml_u16(&v, lineno, "ssh_port")?,
                "target_ssh_port" => {
                    let _ = parse_toml_u16(&v, lineno, "target_ssh_port")?;
                }
                "persistent_keepalive" => {
                    persistent_keepalive = parse_toml_u16(&v, lineno, "persistent_keepalive")?
                }
                "endpoint" => endpoint = Some(parse_toml_string(&v, lineno)?),
                other => bail!("topology.toml:{lineno}: unknown key {other:?} in [peers.{name}]"),
            }
        }

        let role = role.ok_or_else(|| anyhow!("[peers.{name}] missing required key 'role'"))?;
        let address =
            address.ok_or_else(|| anyhow!("[peers.{name}] missing required key 'address'"))?;
        let public_key = public_key
            .ok_or_else(|| anyhow!("[peers.{name}] missing required key 'public_key'"))?;
        peers.insert(
            name,
            WgPeer {
                role,
                address,
                public_key,
                ssh_port,
                persistent_keepalive,
                endpoint,
            },
        );
    }

    let topo = WgTopology {
        connection_name,
        hub: hub.or_else(|| peers.iter().find(|(_, p)| p.role == "hub").map(|(name, _)| name.clone()))
            .context("missing hub peer")?,
        listen_port,
        mtu,
        peers,
    };
    validate_topology(&topo)?;
    Ok(topo)
}

fn is_wg_host(ip: Ipv4Addr) -> bool {
    matches!(ip.octets(), [100, 64, 0, 1..=254])
}

pub fn validate_topology(topo: &WgTopology) -> Result<()> {
    if let Some(name) = &topo.connection_name {
        validate_connection_name(name)?;
    }
    if topo.listen_port == 0 {
        bail!("topology listen_port must be > 0");
    }
    if !(576..=1420).contains(&topo.mtu) {
        bail!("topology mtu {} out of range (576..=1420)", topo.mtu);
    }
    let Some(hub_peer) = topo.peers.get(&topo.hub) else {
        bail!("topology hub {:?} missing from [peers.*]", topo.hub);
    };
    if hub_peer.role != "hub" {
        bail!(
            "topology hub {:?} must have role = \"hub\" (got {:?})",
            topo.hub,
            hub_peer.role
        );
    }
    let mut hub_count = 0usize;
    let mut responder_count = 0usize;
    let mut seen_ips = BTreeSet::new();
    let mut seen_pubkeys = BTreeSet::new();
    for (name, peer) in &topo.peers {
        match peer.role.as_str() {
            "hub" => hub_count += 1,
            "responder" => responder_count += 1,
            "initiator" => {}
            other => bail!("peer {name:?} has invalid role {other:?}"),
        }
        let ip = peer.ipv4().with_context(|| format!("peer {name:?}"))?;
        if !is_wg_host(ip) {
            bail!(
                "peer {name:?} address {} must be a host /32 inside {WG_SUBNET_CIDR}",
                peer.address
            );
        }
        if !seen_ips.insert(ip) {
            bail!("duplicate WireGuard peer address {}", peer.address);
        }
        if !is_valid_wg_key(&peer.public_key) {
            bail!("peer {name:?} has invalid WireGuard public_key");
        }
        if !seen_pubkeys.insert(peer.public_key.trim().to_string()) {
            bail!("duplicate WireGuard peer public_key on {name:?}");
        }
        if peer.ssh_port == 0 {
            bail!("peer {name:?} ssh_port must be > 0");
        }
    }
    if hub_count != 1 {
        bail!("topology must have exactly one hub peer (found {hub_count})");
    }
    if responder_count == 0 {
        bail!("topology must declare at least one responder peer");
    }
    Ok(())
}

pub fn serialize_topology_toml(topo: &WgTopology) -> String {
    let mut out = String::new();
    out.push_str("# WireGuard L3 mesh topology (encrypted at rest via chezmoi age).\n");
    out.push_str("# Campus UDP hub endpoint is resolved dynamically via `DOTFILES_VPN_AUTO=0 ssh -G <hub>`.\n\n");
    out.push_str(&format!("hub = \"{}\"\n", topo.hub));
    if let Some(name) = &topo.connection_name {
        out.push_str(&format!("connection_name = \"{name}\"\n"));
    }
    out.push_str(&format!("listen_port = {}\n", topo.listen_port));
    out.push_str(&format!("mtu = {}\n", topo.mtu));
    for (name, peer) in &topo.peers {
        out.push_str(&format!("\n[peers.{name}]\n"));
        out.push_str(&format!("role = \"{}\"\n", peer.role));
        out.push_str(&format!("address = \"{}\"\n", peer.address));
        out.push_str(&format!("public_key = \"{}\"\n", peer.public_key.trim()));
        if peer.ssh_port != 22 {
            out.push_str(&format!("ssh_port = {}\n", peer.ssh_port));
        }
        if peer.role == "responder"
            || (peer.role != "hub" && peer.persistent_keepalive != DEFAULT_PERSISTENT_KEEPALIVE)
        {
            out.push_str(&format!(
                "persistent_keepalive = {}\n",
                peer.persistent_keepalive
            ));
        }
        if let Some(ep) = &peer.endpoint {
            out.push_str(&format!("endpoint = \"{ep}\"\n"));
        }
    }
    out
}

fn load_topology(paths: &WgPaths) -> Result<WgTopology> {
    refuse_symlink(&paths.topology)?;
    let raw = fs::read_to_string(&paths.topology)
        .with_context(|| format!("read {}", paths.topology.display()))?;
    parse_topology_toml(&raw)
}

fn load_private_key(paths: &WgPaths) -> Result<String> {
    check_private_file_mode(&paths.private_key)?;
    let key = fs::read_to_string(&paths.private_key)
        .with_context(|| format!("read {}", paths.private_key.display()))?;
    let trimmed = key.trim().to_string();
    if !is_valid_wg_key(&trimmed) {
        bail!(
            "invalid WireGuard private key in {}",
            paths.private_key.display()
        );
    }
    Ok(trimmed)
}

/// Redact WireGuard private keys from sing-box stdout/stderr before logging.
pub fn redact_private_key(text: &str, secret: Option<&str>) -> String {
    let mut out = text.to_string();
    if let Some(s) = secret {
        let trimmed = s.trim();
        if !trimmed.is_empty() {
            out = out.replace(trimmed, "[REDACTED]");
        }
    }
    let mut redacted_lines = Vec::new();
    for line in out.lines() {
        redacted_lines.push(redact_line_patterns(line));
    }
    let mut joined = redacted_lines.join("\n");
    if out.ends_with('\n') {
        joined.push('\n');
    }
    joined
}

fn redact_line_patterns(line: &str) -> String {
    let mut cur = line.to_string();
    let mut search_from = 0;
    while let Some(pos) = cur[search_from..].find("\"private_key\"") {
        let abs = search_from + pos + "\"private_key\"".len();
        let rest = &cur[abs..];
        if let Some(colon) = rest.find(':') {
            let after_colon = &rest[colon + 1..];
            let ws_len = after_colon.len() - after_colon.trim_start().len();
            let val_start = abs + colon + 1 + ws_len;
            if cur[val_start..].starts_with('"') {
                let inner_start = val_start + 1;
                if let Some(end_rel) = cur[inner_start..].find('"') {
                    let inner_end = inner_start + end_rel;
                    cur.replace_range(inner_start..inner_end, "[REDACTED]");
                    search_from = inner_start + "[REDACTED]".len() + 1;
                    continue;
                }
            }
        }
        search_from = abs;
    }
    if let Some(pos) = cur.find("PrivateKey:") {
        let after = pos + "PrivateKey:".len();
        cur.replace_range(after.., " [REDACTED]");
    }
    cur
}

fn parse_endpoint_host_port(ep: &str, default_port: u16) -> Result<(String, u16)> {
    let trimmed = ep.trim();
    if let Some((host, port_str)) = trimmed.rsplit_once(':')
        && !host.is_empty()
        && let Ok(port) = port_str.parse::<u16>()
    {
        return Ok((host.to_string(), port));
    }
    if trimmed.is_empty() {
        bail!("empty WireGuard hub endpoint");
    }
    Ok((trimmed.to_string(), default_port))
}

fn resolve_hub_udp_endpoint(topo: &WgTopology) -> Result<(String, u16)> {
    let hub = topo
        .peers
        .get(&topo.hub)
        .ok_or_else(|| anyhow!("missing hub peer {:?}", topo.hub))?;
    if let Some(ep) = &hub.endpoint {
        return parse_endpoint_host_port(ep, topo.listen_port);
    }
    let ssh_ep = underlay::endpoint(&topo.hub).ok_or_else(|| {
        anyhow!(
            "unable to resolve campus hostname for hub {:?} via `DOTFILES_VPN_AUTO=0 ssh -G {}`",
            topo.hub,
            topo.hub
        )
    })?;
    let host = ssh_ep
        .rsplit_once(':')
        .map(|(h, _)| h)
        .unwrap_or(&ssh_ep)
        .to_string();
    Ok((host, topo.listen_port))
}

/// Build the minimal 2-rule sing-box 1.14+ subnet hub config for `role == "hub"`.
/// Relays all TCP + UDP across mesh peers (`100.64.0.0/24`) and terminates mesh traffic
/// addressed to the hub's own `/32` IP (`127.0.0.1/32` after sing-box rewrite) onto local loopback.
pub fn build_hub_sing_box_config(
    machine: &str,
    topo: &WgTopology,
    private_key: &str,
) -> Result<Value> {
    validate_topology(topo)?;
    if !is_valid_wg_key(private_key) {
        bail!("invalid WireGuard private key");
    }
    let self_peer = topo
        .peers
        .get(machine)
        .ok_or_else(|| anyhow!("machine {machine:?} is not listed in topology.toml"))?;
    if self_peer.role != "hub" {
        bail!(
            "sing-box config applies only to hub peers ({machine:?} has role {:?})",
            self_peer.role
        );
    }

    let non_hub: Vec<&WgPeer> = topo
        .peers
        .iter()
        .filter(|(name, _)| name.as_str() != machine)
        .map(|(_, p)| p)
        .collect();
    let peers_json: Vec<Value> = non_hub
        .iter()
        .map(|p| {
            json!({
                "public_key": p.public_key.trim(),
                "allowed_ips": [p.address],
            })
        })
        .collect();
    let peer_cidrs: Vec<String> = non_hub.iter().map(|p| p.address.clone()).collect();

    let mut rules: Vec<Value> = Vec::new();
    if !peer_cidrs.is_empty() {
        // 1. Peer-to-peer L4 relay (all TCP + UDP, e.g. SSH, Mosh, Waypipe).
        rules.push(json!({
            "inbound": ["wg"],
            "source_ip_cidr": peer_cidrs,
            "ip_cidr": peer_cidrs,
            "action": "route",
            "outbound": "wg",
        }));
        // 2. Peer-to-hub SSH ingress only: sing-box rewrites packets addressed to hub's
        //    own /32 into 127.0.0.1/32 before route.rules run. Restrict strictly to the
        //    hub's declared TCP SSH port so unrelated loopback services on the shared hub
        //    are never exposed to mesh peers.
        rules.push(json!({
            "inbound": ["wg"],
            "network": "tcp",
            "source_ip_cidr": peer_cidrs,
            "ip_cidr": ["127.0.0.1/32"],
            "port": [self_peer.ssh_port],
            "action": "route",
            "outbound": "direct",
            "override_address": "127.0.0.1",
        }));
    }
    rules.push(json!({
        "inbound": ["wg"],
        "action": "reject",
    }));

    Ok(json!({
        "log": { "level": "warn" },
        "endpoints": [{
            "type": "wireguard",
            "tag": "wg",
            "system": false,
            "mtu": topo.mtu,
            "address": [self_peer.address],
            "private_key": private_key.trim(),
            "listen_port": topo.listen_port,
            "peers": peers_json,
        }],
        "outbounds": [
            { "type": "direct", "tag": "direct" }
        ],
        "route": {
            "auto_detect_interface": false,
            "final": "direct",
            "rules": rules,
        },
    }))
}

// --- NetworkManager kernel WireGuard (`wg0`) helpers -----------------------

fn sys_net_wg_dir() -> PathBuf {
    if let Ok(base) = env::var("DOTFILES_WG_SYS_NET") {
        let trimmed = base.trim();
        if !trimmed.is_empty() {
            return PathBuf::from(trimmed).join(WG_IFACE);
        }
    }
    PathBuf::from("/sys/class/net").join(WG_IFACE)
}

pub fn wg0_iface_up() -> bool {
    let dir = sys_net_wg_dir();
    if !dir.exists() {
        return false;
    }
    let flags_path = dir.join("flags");
    if let Ok(raw) = fs::read_to_string(&flags_path) {
        let hex = raw.trim().trim_start_matches("0x").trim_start_matches("0X");
        return u32::from_str_radix(hex, 16).is_ok_and(|f| (f & 0x1) != 0);
    }
    // Synthetic test directories under DOTFILES_WG_SYS_NET may omit `flags`.
    env::var("DOTFILES_WG_SYS_NET")
        .ok()
        .is_some_and(|v| !v.trim().is_empty())
}

fn current_username() -> String {
    if let Ok(u) = env::var("USER")
        && !u.is_empty()
    {
        return u;
    }
    run_probe("id", &["-un"]).1
}

fn is_safe_gvariant_token(s: &str) -> bool {
    !s.is_empty()
        && !s
            .chars()
            .any(|c| c.is_control() || c.is_whitespace() || matches!(c, '\'' | '"' | '\\'))
}

/// Build the exact NetworkManager `a{sa{sv}}` GVariant string for user-scoped kernel `wg0`
/// (displayed in desktop VPN trays as `conn_name`).
/// Uses `private-key-flags = 2` (`NOT_SAVED`) so the private key is never stored under `/etc`.
#[allow(clippy::too_many_arguments)]
fn format_nm_wg_gvariant(
    conn_name: &str,
    user: &str,
    self_ip: Ipv4Addr,
    mtu: u16,
    hub_pubkey: &str,
    hub_endpoint: &str,
    keepalive: u16,
    existing_uuid: Option<&str>,
) -> Result<String> {
    validate_connection_name(conn_name)?;
    if !is_safe_gvariant_token(user) {
        bail!("unsafe username for NetworkManager permissions: {user:?}");
    }
    if !is_valid_wg_key(hub_pubkey) {
        bail!("invalid hub WireGuard public key");
    }
    if !is_safe_gvariant_token(hub_endpoint) {
        bail!("unsafe WireGuard hub endpoint: {hub_endpoint:?}");
    }
    let uuid_part = match existing_uuid {
        Some(u) => {
            if !is_safe_gvariant_token(u) {
                bail!("unsafe NetworkManager connection uuid: {u:?}");
            }
            format!("'uuid': <'{u}'>, ")
        }
        None => String::new(),
    };
    let pub_trimmed = hub_pubkey.trim();
    Ok(format!(
        "{{'connection': {{{uuid_part}'id': <'{conn_name}'>, 'type': <'wireguard'>, 'interface-name': <'{WG_IFACE}'>, 'autoconnect': <false>, 'permissions': <['user:{user}:']>}}, 'wireguard': {{'mtu': <uint32 {mtu}>, 'private-key-flags': <uint32 2>, 'peers': <[{{'public-key': <'{pub_trimmed}'>, 'endpoint': <'{hub_endpoint}'>, 'persistent-keepalive': <uint32 {keepalive}>, 'allowed-ips': <['{WG_SUBNET_CIDR}']>}}]>}}, 'ipv4': {{'method': <'manual'>, 'address-data': <[{{'address': <'{self_ip}'>, 'prefix': <uint32 {WG_SUBNET_PREFIX}>}}]>, 'never-default': <true>}}, 'ipv6': {{'method': <'disabled'>}}}}"
    ))
}

fn nm_permissions_owned_by(perms: &str, user: &str) -> bool {
    let entries: Vec<&str> = perms
        .split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .collect();
    let expected = format!("user:{user}");
    let expected_colon = format!("user:{user}:");
    entries.len() == 1 && (entries[0] == expected || entries[0] == expected_colon)
}

fn validate_nm_wg_profile(conn_id: &str, output: &str, user: &str) -> Result<String> {
    // nmcli prints one set of fields per matching profile. Never combine duplicates.
    let mut fields = BTreeMap::new();
    for line in output.lines().filter(|line| !line.is_empty()) {
        let (key, value) = line.split_once(':').context("invalid NetworkManager metadata")?;
        if fields.insert(key, value).is_some() {
            bail!("refusing to modify ambiguous NetworkManager profile '{conn_id}'");
        }
    }
    let field = |key| fields.get(key).copied().unwrap_or_default();
    let uuid = field("connection.uuid");
    if uuid.is_empty() {
        bail!("missing NetworkManager metadata for '{conn_id}'");
    }
    let address = field("ipv4.addresses")
        .split_once('/')
        .filter(|(_, prefix)| prefix.parse() == Ok(WG_SUBNET_PREFIX))
        .and_then(|(ip, _)| ip.parse().ok());
    if field("connection.id") != conn_id
        || field("connection.type") != "wireguard"
        || field("connection.interface-name") != WG_IFACE
        || !nm_permissions_owned_by(field("connection.permissions"), user)
        || !address.is_some_and(is_wg_host)
    {
        bail!(
            "refusing to modify unrelated NetworkManager profile '{conn_id}'; expected user-owned wireguard profile on '{WG_IFACE}' in {WG_SUBNET_CIDR} for {user:?}"
        );
    }
    Ok(uuid.to_owned())
}

fn nm_wg_lookup_managed_uuid_by_id(nmcli: &str, conn_id: &str, user: &str) -> Result<Option<String>> {
    let (rc, out, err) = run_probe(
        nmcli,
        &[
            "-t", "-e", "no",
            "-f",
            "connection.uuid,connection.id,connection.type,connection.interface-name,connection.permissions,ipv4.addresses",
            "connection",
            "show",
            "id",
            conn_id,
        ],
    );
    // Only nmcli's documented NOT_FOUND status means the ID is absent.
    if rc == 10 {
        return Ok(None);
    }
    if rc != 0 {
        bail!("nmcli connection show '{conn_id}' failed (exit {rc}): {err}");
    }
    validate_nm_wg_profile(conn_id, &out, user).map(Some)
}

/// Inspect NetworkManager for an existing managed WireGuard connection (`conn_name`,
/// falling back to legacy `WG_IFACE` for seamless in-place rename) owned exclusively by `user`
/// with type `wireguard` and interface `wg0`. Returns `Err` on collision with an
/// unrelated/system profile so we never overwrite or disconnect another connection.
fn nm_wg_existing_managed_uuid(nmcli: &str, conn_name: &str, user: &str) -> Result<Option<String>> {
    if let Some(uuid) = nm_wg_lookup_managed_uuid_by_id(nmcli, conn_name, user)? {
        return Ok(Some(uuid));
    }
    if conn_name != WG_IFACE {
        return nm_wg_lookup_managed_uuid_by_id(nmcli, WG_IFACE, user);
    }
    Ok(None)
}

fn format_udp_host_port(host: &str, port: u16) -> String {
    if host.contains(':') && !host.starts_with('[') {
        format!("[{host}]:{port}")
    } else {
        format!("{host}:{port}")
    }
}

fn parse_gdbus_object_path(output: &str) -> Option<String> {
    let start = output.find("'/org/freedesktop/NetworkManager/Settings/")?;
    let rest = &output[start + 1..];
    let end = rest.find('\'')?;
    Some(rest[..end].to_string())
}

fn ensure_nm_wg_connection(
    machine: &str,
    topo: &WgTopology,
) -> Result<String> {
    if which("nmcli").is_none() {
        bail!("nmcli not found; NetworkManager is required for kernel WireGuard");
    }
    if which("gdbus").is_none() {
        bail!("gdbus not found; libglib2.0-bin is required to configure NetworkManager WireGuard");
    }
    let self_peer = topo
        .peers
        .get(machine)
        .ok_or_else(|| anyhow!("machine {machine:?} not found in topology.toml"))?;
    let hub_peer = topo
        .peers
        .get(&topo.hub)
        .ok_or_else(|| anyhow!("hub peer {:?} not found in topology.toml", topo.hub))?;
    let self_ip = self_peer.ipv4()?;
    let (hub_host, hub_port) = resolve_hub_udp_endpoint(topo)?;
    let hub_endpoint = format_udp_host_port(&hub_host, hub_port);
    let user = current_username();
    let conn_name = connection_name(Some(topo));
    validate_connection_name(&conn_name)?;
    let existing_uuid = nm_wg_existing_managed_uuid("nmcli", &conn_name, &user)?;
    let gvariant = format_nm_wg_gvariant(
        &conn_name,
        &user,
        self_ip,
        topo.mtu,
        &hub_peer.public_key,
        &hub_endpoint,
        self_peer.persistent_keepalive,
        existing_uuid.as_deref(),
    )?;

    if let Some(uuid) = existing_uuid {
        let (rc, out, err) = run_capture(
            "gdbus",
            &[
                "call",
                "--system",
                "--dest",
                "org.freedesktop.NetworkManager",
                "--object-path",
                "/org/freedesktop/NetworkManager/Settings",
                "--method",
                "org.freedesktop.NetworkManager.Settings.GetConnectionByUuid",
                &uuid,
            ],
        );
        if rc != 0 {
            bail!("NetworkManager GetConnectionByUuid({uuid}) failed: {err}");
        }
        let Some(obj_path) = parse_gdbus_object_path(&out) else {
            bail!("unexpected GetConnectionByUuid output: {out}");
        };
        let (u_rc, _, u_err) = run_capture(
            "gdbus",
            &[
                "call",
                "--system",
                "--dest",
                "org.freedesktop.NetworkManager",
                "--object-path",
                &obj_path,
                "--method",
                "org.freedesktop.NetworkManager.Settings.Connection.Update",
                &gvariant,
            ],
        );
        if u_rc != 0 {
            bail!("NetworkManager Update('{conn_name}') failed: {u_err}");
        }
        Ok(uuid)
    } else {
        let (a_rc, _, a_err) = run_capture(
            "gdbus",
            &[
                "call",
                "--system",
                "--dest",
                "org.freedesktop.NetworkManager",
                "--object-path",
                "/org/freedesktop/NetworkManager/Settings",
                "--method",
                "org.freedesktop.NetworkManager.Settings.AddConnection",
                &gvariant,
            ],
        );
        if a_rc != 0 {
            bail!("NetworkManager AddConnection('{conn_name}') failed: {a_err}");
        }
        nm_wg_lookup_managed_uuid_by_id("nmcli", &conn_name, &user)?
            .ok_or_else(|| anyhow!("NetworkManager created '{conn_name}' but UUID lookup failed"))
    }
}

/// Activate NetworkManager `wg0` streaming `wireguard.private-key` over an unlinked `/dev/fd` pipe.
/// Never writes the private key to `/etc/NetworkManager/system-connections`, argv, or env.
fn activate_nm_wg0_with_bin(nmcli_bin: &Path, conn_target: &str, private_key: &str) -> Result<()> {
    let trimmed = private_key.trim();
    if !is_valid_wg_key(trimmed) {
        bail!("refusing to activate wg0 with invalid WireGuard private key");
    }
    let secret_payload = format!("wireguard.private-key:{trimmed}\n");
    let (read_fd, write_fd) = create_cloexec_pipe()?;
    File::from(write_fd)
        .write_all(secret_payload.as_bytes())
        .context("write wg0 private-key pipe")?;

    let raw_read = read_fd.as_raw_fd();
    let fd_path = format!("/dev/fd/{raw_read}");

    let mut cmd = Command::new(nmcli_bin);
    cmd.args([
        "--wait",
        "15",
        "connection",
        "up",
        "uuid",
        conn_target,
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

    let out = cmd.output().context("execute nmcli connection up wg0")?;
    drop(read_fd);

    if !out.status.success() {
        let stderr = redact_private_key(&String::from_utf8_lossy(&out.stderr), Some(trimmed));
        bail!(
            "nmcli connection up '{conn_target}' ({WG_IFACE}) failed: {}",
            stderr.trim()
        );
    }
    Ok(())
}

fn activate_nm_wg0(uuid: &str, private_key: &str) -> Result<()> {
    let nmcli = which("nmcli").ok_or_else(|| anyhow!("nmcli not found on PATH"))?;
    activate_nm_wg0_with_bin(&nmcli, uuid, private_key)
}

fn deactivate_nm_wg0(topo: Option<&WgTopology>) -> Result<()> {
    if which("nmcli").is_none() {
        return Ok(());
    }
    let user = current_username();
    let conn_name = connection_name(topo);
    validate_connection_name(&conn_name)?;
    down_nm_wg0("nmcli", &conn_name, &user, wg0_iface_up)
}

fn down_nm_wg0(nmcli: &str, conn_name: &str, user: &str, up: impl Fn() -> bool) -> Result<()> {
    let Some(uuid) = nm_wg_existing_managed_uuid(nmcli, conn_name, user)? else {
        return Ok(());
    };
    if !up() {
        return Ok(());
    }
    let (rc, _, err) = run_capture(nmcli, &["connection", "down", "uuid", &uuid]);
    if rc != 0 && up() {
        bail!(
            "nmcli connection down '{conn_name}' ({uuid}) failed: {}",
            err.trim()
        );
    }
    Ok(())
}

fn retire_nm_wg0(nmcli: &str, conn_name: &str, user: &str) -> Result<()> {
    validate_connection_name(conn_name)?;
    // Legacy name migration is not authorization to delete a different profile.
    let retired = nm_wg_lookup_managed_uuid_by_id(nmcli, conn_name, user)?;
    if let Some(uuid) = retired.as_deref() {
        let (rc, _, err) = run_probe(nmcli, &["connection", "delete", "uuid", uuid]);
        if rc != 0 {
            bail!("nmcli connection delete uuid {uuid} failed (exit {rc}): {err}");
        }
    }

    // A successful delete isn't proof. Include inactive profiles, and catch renamed
    // or recreated wg0 connections even if the old topology is no longer deployed.
    let (rc, out, err) = run_probe(nmcli, &["-t", "-f", "UUID,TYPE", "connection", "show"]);
    if rc != 0 {
        bail!("cannot verify NetworkManager retirement (exit {rc}): {err}");
    }
    for line in out.lines() {
        let (uuid, kind) = line.split_once(':').context("invalid NetworkManager inventory")?;
        if uuid.is_empty() || kind.is_empty() || kind.contains(':') || retired.as_deref() == Some(uuid) {
            bail!("cannot confirm removal of NetworkManager profile {uuid}");
        }
        if kind == "wireguard" {
            let (rc, iface, _) = run_probe(nmcli, &[
                "-g", "connection.interface-name", "connection", "show", "uuid", uuid,
            ]);
            if rc != 0 || iface.is_empty() || iface.contains('\n') || iface == WG_IFACE {
                bail!("cannot confirm {WG_IFACE} retirement: check NetworkManager profile {uuid}");
            }
        }
    }
    Ok(())
}

// --- SSH drop-in rendering -------------------------------------------------

fn resolve_ssh_user_for_host(alias: &str, hub: &str) -> Option<String> {
    if let Ok(override_user) = env::var("DOTFILES_WG_SSH_USER") {
        let trimmed = override_user.trim();
        if !trimmed.is_empty() && is_safe_ssh_token(trimmed) {
            return Some(trimmed.to_string());
        }
    }
    which("ssh")?;
    for candidate in [alias, &format!("{alias}-{hub}")] {
        let (rc, stdout, _) = crate::process::capture(
            Command::new("ssh").args(["-G", candidate]).env("DOTFILES_PASSIVE_PROBE", "1").env("DOTFILES_VPN_AUTO", "0"),
            Duration::from_secs(10),
        )?;
        if rc != 0 {
            continue;
        }
        for line in stdout.lines() {
            if let Some(u) = line.strip_prefix("user ") {
                let u = u.trim();
                if !u.is_empty() && is_safe_ssh_token(u) {
                    return Some(u.to_string());
                }
            }
        }
    }
    None
}

fn is_safe_ssh_token(s: &str) -> bool {
    !s.is_empty()
        && s.chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
}

pub struct SshPeerTarget<'a> {
    pub alias: &'a str,
    pub ip: Ipv4Addr,
    pub port: u16,
    pub user: Option<&'a str>,
}

pub fn render_ssh_dropin(responder: SshPeerTarget<'_>, hub: SshPeerTarget<'_>) -> String {
    let wg_alias = format!("{}-wg", responder.alias);
    let bulk_alias = format!("{}-bulk", responder.alias);
    let hub_wg_alias = format!("{}-wg", hub.alias);
    let user_line = responder
        .user
        .filter(|u| is_safe_ssh_token(u))
        .map(|u| format!("    User {u}\n"))
        .unwrap_or_default();
    let hub_user_line = hub
        .user
        .or(responder.user)
        .filter(|u| is_safe_ssh_token(u))
        .map(|u| format!("    User {u}\n"))
        .unwrap_or_default();
    let resp_port_line = if responder.port != 22 {
        format!("    Port {}\n", responder.port)
    } else {
        String::new()
    };
    let hub_port_line = if hub.port != 22 {
        format!("    Port {}\n", hub.port)
    } else {
        String::new()
    };

    let mut out = String::new();
    out.push_str(INITIATOR_HEADER);
    out.push_str(&format!(
        "Match host {},{wg_alias},{bulk_alias},{hub_wg_alias} exec \"test x$DOTFILES_AGENT_JAIL != x1 && test x$DOTFILES_PASSIVE_PROBE != x1 && test x$DOTFILES_VPN_AUTO != x0 && PATH=$HOME/.local/share/mise/shims:$HOME/.local/opt/dotfiles/bin:$PATH dotfiles network wg ensure\"\n\n",
        responder.alias
    ));

    out.push_str(&format!("Host {} {wg_alias}\n", responder.alias));
    out.push_str(&format!("    HostName {}\n", responder.ip));
    out.push_str(&resp_port_line);
    out.push_str(&user_line);
    out.push_str(&format!("    HostKeyAlias {}\n", responder.alias));
    out.push_str("    ProxyJump none\n");

    out.push_str(&format!("\nHost {bulk_alias}\n"));
    out.push_str(&format!("    HostName {}\n", responder.ip));
    out.push_str(&resp_port_line);
    out.push_str(&user_line);
    out.push_str(&format!("    HostKeyAlias {}\n", responder.alias));
    out.push_str("    ProxyJump none\n");
    out.push_str("    ControlMaster no\n");
    out.push_str("    ControlPath none\n");

    out.push_str(&format!("\nHost {hub_wg_alias}\n"));
    out.push_str(&format!("    HostName {}\n", hub.ip));
    out.push_str(&hub_port_line);
    out.push_str(&hub_user_line);
    out.push_str(&format!("    HostKeyAlias {}\n", hub.alias));
    out.push_str("    ProxyJump none\n");
    out
}

pub fn render_responder_ssh_dropin(
    initiator: SshPeerTarget<'_>,
    hub: SshPeerTarget<'_>,
) -> String {
    let wg_alias = format!("{}-wg", initiator.alias);
    let bulk_alias = format!("{}-bulk", initiator.alias);
    let hub_wg_alias = format!("{}-wg", hub.alias);
    let user_line = initiator
        .user
        .filter(|u| is_safe_ssh_token(u))
        .map(|u| format!("    User {u}\n"))
        .unwrap_or_default();
    let hub_user_line = hub
        .user
        .or(initiator.user)
        .filter(|u| is_safe_ssh_token(u))
        .map(|u| format!("    User {u}\n"))
        .unwrap_or_default();
    let init_port_line = if initiator.port != 22 {
        format!("    Port {}\n", initiator.port)
    } else {
        String::new()
    };
    let hub_port_line = if hub.port != 22 {
        format!("    Port {}\n", hub.port)
    } else {
        String::new()
    };

    let mut out = String::new();
    out.push_str(RESPONDER_HEADER);
    out.push_str(&format!(
        "Match host {},{wg_alias},{bulk_alias},{hub_wg_alias} exec \"test x$DOTFILES_AGENT_JAIL != x1 && test x$DOTFILES_PASSIVE_PROBE != x1 && test x$DOTFILES_VPN_AUTO != x0 && PATH=$HOME/.local/share/mise/shims:$HOME/.local/opt/dotfiles/bin:$PATH dotfiles network wg ensure\"\n\n",
        initiator.alias
    ));

    out.push_str(&format!("Host {} {wg_alias}\n", initiator.alias));
    out.push_str(&format!("    HostName {}\n", initiator.ip));
    out.push_str(&init_port_line);
    out.push_str(&user_line);
    out.push_str(&format!("    HostKeyAlias {}\n", initiator.alias));
    out.push_str("    ProxyJump none\n");
    out.push_str("    ConnectTimeout 4\n");

    out.push_str(&format!("\nHost {bulk_alias}\n"));
    out.push_str(&format!("    HostName {}\n", initiator.ip));
    out.push_str(&init_port_line);
    out.push_str(&user_line);
    out.push_str(&format!("    HostKeyAlias {}\n", initiator.alias));
    out.push_str("    ProxyJump none\n");
    out.push_str("    ConnectTimeout 4\n");
    out.push_str("    ControlMaster no\n");
    out.push_str("    ControlPath none\n");

    out.push_str(&format!("\nHost {hub_wg_alias}\n"));
    out.push_str(&format!("    HostName {}\n", hub.ip));
    out.push_str(&hub_port_line);
    out.push_str(&hub_user_line);
    out.push_str(&format!("    HostKeyAlias {}\n", hub.alias));
    out.push_str("    ProxyJump none\n");
    out
}

fn write_ssh_dropin_file(paths: &WgPaths, content: &str) -> Result<()> {
    let dropin_dir = paths
        .ssh_dropin
        .parent()
        .ok_or_else(|| anyhow!("missing ssh drop-in parent"))?;
    fs::DirBuilder::new().recursive(true).mode(0o700).create(dropin_dir)?;
    write_atomic_private(&paths.ssh_dropin, content)
}

fn write_initiator_ssh_dropin(paths: &WgPaths, topo: &WgTopology) -> Result<()> {
    let responder = primary_responder_name(topo)?;
    let resp_peer = topo
        .peers
        .get(&responder)
        .ok_or_else(|| anyhow!("responder peer missing"))?;
    let hub_peer = topo
        .peers
        .get(&topo.hub)
        .ok_or_else(|| anyhow!("hub peer missing"))?;
    let ssh_user = resolve_ssh_user_for_host(&responder, &topo.hub);
    let hub_user = resolve_ssh_user_for_host(&topo.hub, &topo.hub);
    let content = render_ssh_dropin(
        SshPeerTarget {
            alias: &responder,
            ip: resp_peer.ipv4()?,
            port: resp_peer.ssh_port,
            user: ssh_user.as_deref(),
        },
        SshPeerTarget {
            alias: &topo.hub,
            ip: hub_peer.ipv4()?,
            port: hub_peer.ssh_port,
            user: hub_user.as_deref(),
        },
    );
    write_ssh_dropin_file(paths, &content)
}

fn write_responder_ssh_dropin(paths: &WgPaths, topo: &WgTopology, initiator: &str) -> Result<()> {
    let init_peer = topo
        .peers
        .get(initiator)
        .ok_or_else(|| anyhow!("initiator peer missing"))?;
    let hub_peer = topo
        .peers
        .get(&topo.hub)
        .ok_or_else(|| anyhow!("hub peer missing"))?;
    let ssh_user = resolve_ssh_user_for_host(initiator, &topo.hub);
    let hub_user = resolve_ssh_user_for_host(&topo.hub, &topo.hub);
    let content = render_responder_ssh_dropin(
        SshPeerTarget {
            alias: initiator,
            ip: init_peer.ipv4()?,
            port: init_peer.ssh_port,
            user: ssh_user.as_deref(),
        },
        SshPeerTarget {
            alias: &topo.hub,
            ip: hub_peer.ipv4()?,
            port: hub_peer.ssh_port,
            user: hub_user.as_deref(),
        },
    );
    write_ssh_dropin_file(paths, &content)
}

fn strip_ssh_user_lines(content: &str) -> String {
    content
        .lines()
        .filter(|line| !line.starts_with("    User "))
        .collect::<Vec<_>>()
        .join("\n")
}

fn expected_ssh_dropin_skeleton(machine: &str, topo: &WgTopology) -> Option<String> {
    let role = topo.peers.get(machine)?.role.as_str();
    let hub_peer = topo.peers.get(&topo.hub)?;
    let hub_target = SshPeerTarget {
        alias: &topo.hub,
        ip: hub_peer.ipv4().ok()?,
        port: hub_peer.ssh_port,
        user: None,
    };
    match role {
        "initiator" => {
            let responder = primary_responder_name(topo).ok()?;
            let resp_peer = topo.peers.get(&responder)?;
            Some(render_ssh_dropin(
                SshPeerTarget {
                    alias: &responder,
                    ip: resp_peer.ipv4().ok()?,
                    port: resp_peer.ssh_port,
                    user: None,
                },
                hub_target,
            ))
        }
        "responder" => {
            let initiator = primary_initiator_name(topo)?;
            let init_peer = topo.peers.get(&initiator)?;
            Some(render_responder_ssh_dropin(
                SshPeerTarget {
                    alias: &initiator,
                    ip: init_peer.ipv4().ok()?,
                    port: init_peer.ssh_port,
                    user: None,
                },
                hub_target,
            ))
        }
        _ => None,
    }
}

pub fn is_ssh_dropin_stale(
    dropin_content: &str,
    machine: &str,
    topo: Option<&WgTopology>,
) -> bool {
    if let Some(t) = topo
        && let Some(expected) = expected_ssh_dropin_skeleton(machine, t)
    {
        return strip_ssh_user_lines(dropin_content) != strip_ssh_user_lines(&expected);
    }
    !dropin_content.contains("dotfiles network wg ensure")
}

const INITIATOR_HEADER: &str = "# Managed by `dotfiles network wg` (kernel L3 wg0). Removed automatically on `wg off`.\n";
const RESPONDER_HEADER: &str = "# Managed by `dotfiles network wg` (role: responder, kernel L3 wg0). Removed automatically on `wg off`.\n";

fn remove_ssh_dropin(paths: &WgPaths) -> Result<bool> {
    let path = &paths.ssh_dropin;
    // SAFETY: getuid has no preconditions.
    let uid = unsafe { libc::getuid() };
    for dir in [paths.home.join(".ssh"), paths.home.join(".ssh/config.d")] {
        let meta = match dir.symlink_metadata() {
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(false),
            result => result?,
        };
        if !meta.is_dir() || meta.uid() != uid || meta.mode() & 0o022 != 0 {
            bail!("unsafe SSH directory {}", dir.display());
        }
    }
    let Some(content) = crate::infra::read_config_file(path, 0o022)
        .with_context(|| format!("refusing unsafe {}", path.display()))? else {
        return Ok(false);
    };
    let headers = [
        INITIATOR_HEADER,
        RESPONDER_HEADER,
        "# Managed by `dotfiles host wg` (kernel L3 wg0). Removed automatically on `wg off`.\n",
        "# Managed by `dotfiles host wg` (role: responder, kernel L3 wg0). Removed automatically on `wg off`.\n",
    ];
    if !headers.iter().any(|h| content.starts_with(h.as_bytes())) {
        bail!("refusing to remove unmanaged {}", path.display());
    }
    fs::remove_file(path).with_context(|| format!("remove {}", path.display()))?;
    Ok(true)
}

fn primary_responder_name(topo: &WgTopology) -> Result<String> {
    topo.peers
        .iter()
        .find(|(_, p)| p.role == "responder")
        .map(|(name, _)| name.clone())
        .ok_or_else(|| anyhow!("no responder peer declared in topology.toml"))
}

fn primary_initiator_name(topo: &WgTopology) -> Option<String> {
    topo.peers
        .iter()
        .find(|(_, p)| p.role == "initiator")
        .map(|(name, _)| name.clone())
}

// --- OpenSSH public key helpers (for bidirectional pairing in bootstrap) ---

fn is_supported_openssh_key_type(s: &str) -> bool {
    matches!(
        s,
        "ssh-ed25519"
            | "ssh-rsa"
            | "ecdsa-sha2-nistp256"
            | "ecdsa-sha2-nistp384"
            | "ecdsa-sha2-nistp521"
    )
}

fn is_valid_openssh_key_b64(kb64: &str) -> bool {
    kb64.len() >= 32
        && kb64
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'/' | b'='))
}

/// Extract `(key_type, key_b64)` from an existing `authorized_keys` line, including
/// lines with leading OpenSSH options such as `from="10.0.0.1",no-port-forwarding ssh-ed25519 ...`.
pub fn extract_existing_pubkey_identity(line: &str) -> Option<(String, String)> {
    let trimmed = line.trim();
    if trimmed.is_empty() || trimmed.starts_with('#') {
        return None;
    }
    let bytes = trimmed.as_bytes();
    let mut i = 0usize;
    let mut tokens: Vec<&str> = Vec::new();
    while i < bytes.len() {
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if i >= bytes.len() {
            break;
        }
        let start = i;
        let mut in_quotes = false;
        let mut escaped = false;
        while i < bytes.len() {
            let b = bytes[i];
            if escaped {
                escaped = false;
                i += 1;
                continue;
            }
            if b == b'\\' && in_quotes {
                escaped = true;
                i += 1;
                continue;
            }
            if b == b'"' {
                in_quotes = !in_quotes;
                i += 1;
                continue;
            }
            if !in_quotes && b.is_ascii_whitespace() {
                break;
            }
            i += 1;
        }
        tokens.push(&trimmed[start..i]);
        if tokens.len() >= 3 {
            break;
        }
    }
    if tokens.len() >= 2
        && is_supported_openssh_key_type(tokens[0])
        && is_valid_openssh_key_b64(tokens[1])
    {
        return Some((tokens[0].to_string(), tokens[1].to_string()));
    }
    if tokens.len() >= 3
        && is_supported_openssh_key_type(tokens[1])
        && is_valid_openssh_key_b64(tokens[2])
    {
        return Some((tokens[1].to_string(), tokens[2].to_string()));
    }
    None
}

pub fn is_valid_openssh_pubkey_line(line: &str) -> Option<(String, String, String)> {
    if line.bytes().any(|b| b < 0x20 || b == 0x7f) {
        return None;
    }
    let fields: Vec<&str> = line.split_whitespace().collect();
    if fields.len() < 2 {
        return None;
    }
    let ktype = fields[0];
    let kb64 = fields[1];
    if !is_supported_openssh_key_type(ktype) || !is_valid_openssh_key_b64(kb64) {
        return None;
    }
    let canonical = if fields.len() >= 3 {
        let comment = fields[2..].join(" ");
        format!("{ktype} {kb64} {comment}")
    } else {
        format!("{ktype} {kb64}")
    };
    Some((ktype.to_string(), kb64.to_string(), canonical))
}

fn ensure_authorized_keys_entries(home: &Path, pubkey_lines: &[String]) -> Result<usize> {
    let lock_paths = WgPaths::from_home(home);
    let _lock = FileLock::acquire_blocking(&lock_paths.lifecycle_lock)?;
    let ssh_dir = home.join(".ssh");
    if !ssh_dir.exists() {
        fs::create_dir_all(&ssh_dir)?;
        let _ = fs::set_permissions(&ssh_dir, fs::Permissions::from_mode(0o700));
    }
    let ak_path = ssh_dir.join("authorized_keys");
    refuse_symlink(&ak_path)?;
    let existing_raw = if ak_path.exists() {
        let meta = fs::symlink_metadata(&ak_path)?;
        if meta.permissions().mode() & 0o077 != 0 {
            let _ = fs::set_permissions(&ak_path, fs::Permissions::from_mode(0o600));
        }
        fs::read_to_string(&ak_path)
            .with_context(|| format!("read {}", ak_path.display()))?
    } else {
        String::new()
    };
    let mut seen: BTreeSet<(String, String)> = BTreeSet::new();
    for line in existing_raw.lines() {
        if let Some((kt, kb)) = extract_existing_pubkey_identity(line) {
            seen.insert((kt, kb));
        }
    }
    let mut to_add: Vec<String> = Vec::new();
    for line in pubkey_lines {
        if let Some((kt, kb, canonical)) = is_valid_openssh_pubkey_line(line)
            && seen.insert((kt, kb))
        {
            to_add.push(canonical);
        }
    }
    if to_add.is_empty() {
        return Ok(0);
    }
    let mut out = existing_raw;
    if !out.is_empty() && !out.ends_with('\n') {
        out.push('\n');
    }
    for entry in &to_add {
        out.push_str(entry);
        out.push('\n');
    }
    write_atomic_private(&ak_path, &out)?;
    Ok(to_add.len())
}

// --- Systemd & network probes ----------------------------------------------

fn unit_service_state() -> (bool, bool, String) {
    let (active, state) = crate::platform::user_unit_state(WG_UNIT);
    (active, crate::platform::user_unit_enabled(WG_UNIT), state)
}

fn systemctl_user(args: &[&str]) -> Result<bool> {
    if which("systemctl").is_none() {
        return Ok(false);
    }
    let st = Command::new("systemctl")
        .arg("--user")
        .args(args)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()?;
    Ok(st.success())
}

fn check_linger() -> Option<String> {
    which("loginctl")?;
    let user = env::var("USER").ok().filter(|u| !u.is_empty())?;
    let (rc, out, _) = run_probe("loginctl", &["show-user", &user, "-p", "Linger"]);
    if rc != 0 {
        return None;
    }
    out.strip_prefix("Linger=").map(|v| v.trim().to_string())
}

#[derive(Debug, Clone)]
struct RouteInfo {
    dev: String,
    is_vpn: bool,
}

fn route_info(host: &str) -> Option<RouteInfo> {
    which("ip")?;
    let host_only = host.rsplit_once(':').map(|(h, _)| h).unwrap_or(host);
    let (rc, out, _) = run_probe("ip", &["-4", "-o", "route", "get", host_only]);
    if rc != 0 || out.is_empty() {
        return None;
    }
    let tokens: Vec<&str> = out.split_whitespace().collect();
    let mut dev = String::new();
    for win in tokens.windows(2) {
        if win[0] == "dev" {
            dev = win[1].to_string();
            break;
        }
    }
    if dev.is_empty() {
        return None;
    }
    let is_vpn = dev.starts_with("vpn")
        || dev.starts_with("tun")
        || dev.starts_with("tap")
        || dev.starts_with("ppp");
    Some(RouteInfo { dev, is_vpn })
}

fn tcp_reachable(host_port: &str, timeout: Duration) -> bool {
    let Ok(addrs) = std::net::ToSocketAddrs::to_socket_addrs(&host_port) else {
        return false;
    };
    for addr in addrs {
        if TcpStream::connect_timeout(&addr, timeout).is_ok() {
            return true;
        }
    }
    false
}

fn probe_ssh_banner_rtt(ip: Ipv4Addr, port: u16, timeout: Duration) -> Option<u64> {
    let addr = SocketAddr::from((ip, port));
    let start = Instant::now();
    let mut stream = TcpStream::connect_timeout(&addr, timeout).ok()?;
    let _ = stream.set_read_timeout(Some(timeout));
    let mut buf = [0u8; 64];
    let n = stream.read(&mut buf).ok()?;
    if n >= 4 && buf[..n].starts_with(b"SSH-") {
        Some(start.elapsed().as_millis() as u64)
    } else {
        None
    }
}

fn known_hosts_has_alias(home: &Path, alias: &str) -> bool {
    let kh = home.join(".ssh/known_hosts");
    if !kh.is_file() || which("ssh-keygen").is_none() {
        return false;
    }
    let kh_str = kh.to_string_lossy();
    let (rc, out, _) = run_probe("ssh-keygen", &["-F", alias, "-f", &kh_str]);
    rc == 0 && !out.is_empty()
}

/// Sync initiator kernel `wg0` up/down when campus VPN connects or disconnects.
/// Never restarts an already-active `wg0` so kernel roaming preserves open sockets.
pub fn sync_wg_for_campus_change(campus_available: bool) {
    if env::var("DOTFILES_AGENT_JAIL").as_deref() == Ok("1") {
        return;
    }
    let paths = WgPaths::from_env();
    let (machine, _) = deployed_local_target();
    if machine.is_empty() {
        return;
    }
    let Ok(topo) = load_topology(&paths) else {
        return;
    };
    if topo.peers.get(&machine).map(|p| p.role.as_str()) != Some("initiator") {
        return;
    }
    let Ok(_lock) = FileLock::acquire_blocking(&paths.lifecycle_lock) else {
        return;
    };
    let is_enabled = paths.enabled_file.is_file() || paths.ssh_dropin.is_file();
    if !is_enabled {
        return;
    }
    if campus_available {
        if !wg0_iface_up()
            && let Ok(priv_key) = load_private_key(&paths)
            && let Ok(uuid) = ensure_nm_wg_connection(&machine, &topo)
        {
            let _ = activate_nm_wg0(&uuid, &priv_key);
        }
    } else if wg0_iface_up() {
        let direct_lan = underlay::endpoint(&topo.hub)
            .is_some_and(|ep| {
                route_info(&ep).is_some_and(|ri| !ri.is_vpn && ri.dev != "lo")
                    && tcp_reachable(&ep, CAMPUS_PROBE_TIMEOUT)
            });
        if !direct_lan {
            let _ = deactivate_nm_wg0(Some(&topo));
        }
    }
}

// --- Status & doctor evaluation --------------------------------------------

/// Collect WireGuard mesh status.
/// When `live_probe == false` (TUI startup and `dotfiles hardware status`), performs
/// ZERO `ssh -G` invocations and ZERO network probes — reading only local state.
pub fn collect_wg(
    machine: &str,
    wg_enabled_on_machine: bool,
    vpns: &[String],
    live_probe: bool,
) -> Option<WgStatusReport> {
    let paths = WgPaths::from_env();
    let unit_present = paths.unit_file.is_file();
    let topo = load_topology(&paths).ok();
    let topology_present = paths.topology.is_file();
    let key_present = paths.private_key.is_file();
    let self_peer = topo.as_ref().and_then(|t| t.peers.get(machine));
    let role = self_peer.map(|p| p.role.clone());
    let address = self_peer.map(|p| p.address.clone());
    let mtu = topo.as_ref().map(|t| t.mtu);

    if !wg_enabled_on_machine && !unit_present && !topology_present {
        return None;
    }

    let is_hub = role.as_deref() == Some("hub");
    let is_initiator = role.as_deref() == Some("initiator")
        || (role.is_none() && !vpns.is_empty());
    let is_responder = role.as_deref() == Some("responder");
    let backend = if is_hub {
        "sing-box".to_string()
    } else {
        "nm-wireguard".to_string()
    };

    let (sing_box, sing_box_err) = if is_hub {
        let (sb, err) = find_sing_box_checked(&paths.home);
        (sb.map(|p| p.to_string_lossy().into_owned()), err)
    } else {
        (None, None)
    };

    let dropin_present = paths.ssh_dropin.is_file();
    let dropin_stale = (is_initiator || is_responder)
        && dropin_present
        && fs::read_to_string(&paths.ssh_dropin)
            .ok()
            .is_some_and(|txt| is_ssh_dropin_stale(&txt, machine, topo.as_ref()));
    let linger = if is_hub || is_responder {
        check_linger()
    } else {
        None
    };

    let (svc_active, svc_enabled, svc_state) = unit_service_state();
    let iface_up = wg0_iface_up();
    let (active, enabled, service_state) = if is_hub {
        (svc_active, svc_enabled, svc_state)
    } else if is_initiator {
        let en = paths.enabled_file.is_file() || dropin_present;
        let st = if iface_up {
            "active".to_string()
        } else if en {
            "standby".to_string()
        } else {
            "inactive".to_string()
        };
        (iface_up, en, st)
    } else {
        // responder: kernel wg0 supervised by wg.service (for boot persistence with linger)
        (iface_up, svc_enabled || dropin_present, svc_state)
    };

    let has_vpn_profile = !vpns.is_empty();
    let campus_vpn_active = has_vpn_profile && underlay::active(vpns);

    let mut route: Option<String> = None;
    let mut hub_reachable: Option<bool> = None;
    let mut rtt_ms: Option<u64> = None;
    let mut detail: Option<String> = sing_box_err;

    if is_initiator {
        if !live_probe {
            if campus_vpn_active {
                route = Some("vpn0".to_string());
            } else if iface_up {
                route = Some(format!("kernel {WG_IFACE}"));
            } else if has_vpn_profile {
                route = Some("standby (vpn off)".to_string());
            }
        } else {
            let campus_ssh_ep = topo.as_ref().and_then(|t| underlay::endpoint(&t.hub));
            if campus_vpn_active {
                route = Some("vpn0".to_string());
            } else if let Some(ep) = &campus_ssh_ep {
                if let Some(ri) = route_info(ep) {
                    if ri.is_vpn {
                        route = Some(ri.dev);
                    } else {
                        let reach = tcp_reachable(ep, CAMPUS_PROBE_TIMEOUT);
                        hub_reachable = Some(reach);
                        if reach {
                            route = Some(format!("campus LAN ({})", ri.dev));
                        } else if has_vpn_profile {
                            route = Some("off-campus (vpn off)".to_string());
                        } else {
                            route = Some(format!("unreachable ({})", ri.dev));
                        }
                    }
                } else if has_vpn_profile {
                    hub_reachable = Some(false);
                    route = Some("off-campus (vpn off)".to_string());
                }
            } else if has_vpn_profile {
                hub_reachable = Some(false);
                route = Some("off-campus (vpn off)".to_string());
            }

            if iface_up
                && let Some(t) = &topo
                && let Ok(resp_name) = primary_responder_name(t)
                && let Some(resp_peer) = t.peers.get(&resp_name)
                && let Ok(resp_ip) = resp_peer.ipv4()
                && !matches!(route.as_deref(), Some("off-campus (vpn off)"))
            {
                if let Some(ms) = probe_ssh_banner_rtt(resp_ip, resp_peer.ssh_port, WG_BANNER_TIMEOUT)
                {
                    rtt_ms = Some(ms);
                    hub_reachable = Some(true);
                } else if let Some(ep) = &campus_ssh_ep {
                    let reach =
                        hub_reachable.unwrap_or_else(|| tcp_reachable(ep, CAMPUS_PROBE_TIMEOUT));
                    hub_reachable = Some(reach);
                    if reach {
                        detail.get_or_insert_with(|| {
                            format!("hub reachable, but end-to-end WG SSH probe to {resp_name} timed out")
                        });
                    } else if campus_vpn_active
                        || route.as_deref().is_some_and(|r| r.starts_with("vpn"))
                    {
                        detail.get_or_insert_with(|| {
                            "hub campus endpoint unreachable over vpn0 (tunnel may be stalled — run `dotfiles network vpn on`)"
                                .to_string()
                        });
                    } else {
                        detail.get_or_insert_with(|| "hub campus endpoint unreachable".to_string());
                    }
                }
            }
        }
    } else if is_responder {
        if !live_probe {
            route = Some(if iface_up {
                format!("kernel {WG_IFACE}")
            } else {
                "inactive".to_string()
            });
        } else if let Some(t) = &topo
            && let Some(ep) = underlay::endpoint(&t.hub)
        {
            if let Some(ri) = route_info(&ep) {
                route = Some(format!("campus LAN ({})", ri.dev));
            }
            hub_reachable = Some(tcp_reachable(&ep, CAMPUS_PROBE_TIMEOUT));
            if iface_up
                && hub_reachable != Some(false)
                && let Some(init_name) = primary_initiator_name(t)
                && let Some(init_peer) = t.peers.get(&init_name)
                && let Ok(init_ip) = init_peer.ipv4()
                && let Some(ms) =
                    probe_ssh_banner_rtt(init_ip, init_peer.ssh_port, Duration::from_millis(600))
            {
                rtt_ms = Some(ms);
            }
        }
    } else if is_hub {
        route = Some(format!(
            "UDP :{}",
            topo.as_ref()
                .map(|t| t.listen_port)
                .unwrap_or(DEFAULT_LISTEN_PORT)
        ));
    }

    if has_vpn_profile
        && let Some(m) = mtu
        && m > DEFAULT_MTU
    {
        detail.get_or_insert_with(|| {
            format!("topology mtu={m} exceeds 1280 (risk of fragmentation inside vpn0)")
        });
    }

    if dropin_stale {
        detail.get_or_insert_with(|| {
            "~/.ssh/config.d/10-dotfiles-wg.conf is out of date (run `dotfiles network wg on`)"
                .to_string()
        });
    }

    let state = if !topology_present || !key_present {
        if active || enabled {
            detail.get_or_insert_with(|| {
                if !key_present {
                    "private.key missing — run `dotfiles network wg init`".to_string()
                } else {
                    "topology.toml missing — run `dotfiles network wg bootstrap`".to_string()
                }
            });
            "warn".to_string()
        } else {
            "uninitialized".to_string()
        }
    } else if is_hub && sing_box.is_none() {
        detail.get_or_insert_with(|| {
            "compatible sing-box 1.14+ (with_wireguard, with_gvisor) binary not found".to_string()
        });
        "warn".to_string()
    } else if is_initiator && enabled && !active {
        if has_vpn_profile && !campus_vpn_active {
            if dropin_stale { "warn" } else { "standby" }.to_string()
        } else {
            detail.get_or_insert_with(|| {
                "wg enabled on initiator but kernel wg0 is down (run `dotfiles network wg on`)"
                    .to_string()
            });
            "warn".to_string()
        }
    } else if active {
        if is_initiator
            && has_vpn_profile
            && !campus_vpn_active
            && matches!(
                route.as_deref(),
                Some("off-campus (vpn off)") | Some("standby (vpn off)")
            )
        {
            if dropin_stale { "warn" } else { "standby" }.to_string()
        } else if detail.is_some() || (is_responder && hub_reachable == Some(false)) {
            "warn".to_string()
        } else {
            "on".to_string()
        }
    } else if is_responder && enabled && !active {
        detail.get_or_insert_with(|| format!("kernel {WG_IFACE} is down (wg.service {service_state})"));
        "warn".to_string()
    } else if matches!(service_state.as_str(), "activating" | "reloading" | "failed") {
        "warn".to_string()
    } else {
        "off".to_string()
    };

    Some(WgStatusReport {
        machine: machine.to_string(),
        role,
        backend,
        state,
        active,
        enabled,
        service_state,
        unit_present,
        sing_box,
        key_present,
        topology_present,
        address,
        mtu,
        dropin_present,
        dropin_stale,
        route,
        hub_reachable,
        rtt_ms,
        linger,
        detail,
    })
}

/// Zero-subprocess bootstrap WireGuard status for instant TUI first paint.
/// Reads only local `topology.toml`, `/sys/class/net/wg0`, and state marker files.
pub(crate) fn collect_wg_bootstrap(
    machine: &str,
    wg_enabled_on_machine: bool,
    vpns: &[String],
    campus_vpn_active: bool,
) -> Option<WgStatusReport> {
    if !wg_enabled_on_machine {
        return None;
    }
    let paths = WgPaths::from_env();
    let unit_present = paths.unit_file.is_file();
    let topo = load_topology(&paths).ok();
    let topology_present = paths.topology.is_file();
    let key_present = paths.private_key.is_file();
    let self_peer = topo.as_ref().and_then(|t| t.peers.get(machine));
    let role = self_peer.map(|p| p.role.clone());
    let address = self_peer.map(|p| p.address.clone());
    let mtu = topo.as_ref().map(|t| t.mtu);

    let is_hub = role.as_deref() == Some("hub");
    let is_initiator = role.as_deref() == Some("initiator")
        || (role.is_none() && !vpns.is_empty());
    let is_responder = role.as_deref() == Some("responder");
    let backend = if is_hub {
        "sing-box".to_string()
    } else {
        "nm-wireguard".to_string()
    };
    let dropin_present = paths.ssh_dropin.is_file();
    let dropin_stale = (is_initiator || is_responder)
        && dropin_present
        && fs::read_to_string(&paths.ssh_dropin)
            .ok()
            .is_some_and(|txt| is_ssh_dropin_stale(&txt, machine, topo.as_ref()));
    let iface_up = wg0_iface_up();
    let enabled = paths.enabled_file.is_file() || dropin_present;
    let active = if is_hub { false } else { iface_up };
    let service_state = if active {
        "active".to_string()
    } else if enabled {
        "standby".to_string()
    } else {
        "checking".to_string()
    };
    let route = if is_initiator {
        if campus_vpn_active {
            Some("vpn0".to_string())
        } else if iface_up {
            Some(format!("kernel {WG_IFACE}"))
        } else {
            None
        }
    } else if is_hub {
        Some(format!(
            "UDP :{}",
            topo.as_ref()
                .map(|t| t.listen_port)
                .unwrap_or(DEFAULT_LISTEN_PORT)
        ))
    } else if iface_up {
        Some(format!("kernel {WG_IFACE}"))
    } else {
        None
    };
    let state = if !topology_present || !key_present {
        if active || enabled {
            "warn".to_string()
        } else {
            "uninitialized".to_string()
        }
    } else if dropin_stale {
        "warn".to_string()
    } else if active {
        "on".to_string()
    } else if enabled {
        "standby".to_string()
    } else {
        "off".to_string()
    };

    Some(WgStatusReport {
        machine: machine.to_string(),
        role,
        backend,
        state,
        active,
        enabled,
        service_state,
        unit_present,
        sing_box: None,
        key_present,
        topology_present,
        address,
        mtu,
        dropin_present,
        dropin_stale,
        route,
        hub_reachable: None,
        rtt_ms: None,
        linger: None,
        detail: dropin_stale.then(|| {
            "~/.ssh/config.d/10-dotfiles-wg.conf is out of date (run `dotfiles network wg on`)"
                .to_string()
        }),
    })
}

/// Evaluate scene-aware `dotfiles doctor` WireGuard check.
pub fn check_wg_doctor(
    machine: &str,
    wg_enabled_on_machine: bool,
    vpns: &[String],
    live_probe: bool,
) -> Option<WgDoctorCheck> {
    let report = collect_wg(machine, wg_enabled_on_machine, vpns, live_probe)?;
    Some(evaluate_wg_doctor(&report))
}

pub fn evaluate_wg_doctor(report: &WgStatusReport) -> WgDoctorCheck {
    let mut issues = Vec::new();
    let mut status = "ok".to_string();

    if report.state == "uninitialized" {
        return WgDoctorCheck {
            status,
            state: report.state.clone(),
            role: report.role.clone(),
            route: report.route.clone(),
            hub_reachable: report.hub_reachable,
            linger: report.linger.clone(),
            rtt_ms: None,
            issues,
        };
    }

    let is_hub = report.role.as_deref() == Some("hub");
    let is_responder = report.role.as_deref() == Some("responder");
    let is_initiator = report.role.as_deref() == Some("initiator");

    if is_hub && report.sing_box.is_none() {
        issues.push(
            report.detail.clone().unwrap_or_else(|| {
                "compatible sing-box 1.14+ (with_wireguard, with_gvisor) binary not found"
                    .to_string()
            }),
        );
        status = "warn".to_string();
    }
    if (is_hub || is_responder) && !report.unit_present {
        issues.push("~/.config/systemd/user/wg.service missing (run `dotfiles sync`)".to_string());
        status = "warn".to_string();
    }
    if (is_hub || is_responder)
        && (report.enabled || report.active)
        && report.linger.as_deref() != Some("yes")
    {
        issues.push(format!(
            "loginctl Linger={} on {} (expected Linger=yes so wg.service survives logout)",
            report.linger.as_deref().unwrap_or("unknown"),
            report.machine
        ));
        status = "warn".to_string();
    }
    if report.dropin_stale {
        issues.push(
            "~/.ssh/config.d/10-dotfiles-wg.conf is out of date (run `dotfiles network wg on`)"
                .to_string(),
        );
        status = "warn".to_string();
    }
    if report.state == "standby" {
        return WgDoctorCheck {
            status: if issues.is_empty() { "ok" } else { "warn" }.to_string(),
            state: "standby".to_string(),
            role: report.role.clone(),
            route: report.route.clone(),
            hub_reachable: report.hub_reachable,
            linger: report.linger.clone(),
            rtt_ms: None,
            issues,
        };
    }
    if is_responder && report.active && report.hub_reachable == Some(false) {
        issues.push("hub campus endpoint unreachable from responder".to_string());
        status = "warn".to_string();
    }
    if let Some(d) = &report.detail
        && !issues.contains(d)
    {
        issues.push(d.clone());
        status = "warn".to_string();
    } else if report.state == "warn" && issues.is_empty() {
        issues.push(format!("wg state is {}", report.service_state));
        status = "warn".to_string();
    }
    if (is_initiator || is_responder) && (report.active || report.enabled) && !report.dropin_present
    {
        issues.push(
            "wg active without ~/.ssh/config.d/10-dotfiles-wg.conf (run `dotfiles network wg on`)"
                .to_string(),
        );
        status = "warn".to_string();
    }

    WgDoctorCheck {
        status,
        state: report.state.clone(),
        role: report.role.clone(),
        route: report.route.clone(),
        hub_reachable: report.hub_reachable,
        linger: report.linger.clone(),
        rtt_ms: report.rtt_ms,
        issues,
    }
}

// --- CLI dispatch & subcommands --------------------------------------------

pub fn cmd_wg(action: Option<WgAction>) -> Result<i32> {
    match action.unwrap_or(WgAction::Status { json: false }) {
        WgAction::Status { json } => cmd_status(json),
        WgAction::Init { quiet } => cmd_init(quiet),
        WgAction::Bootstrap {
            hub,
            responder,
            listen_port,
            local_only,
            dry_run,
        } => cmd_bootstrap(
            hub.as_deref(),
            responder.as_deref(),
            listen_port,
            local_only,
            dry_run,
        ),
        WgAction::Run => cmd_run(),
        WgAction::On => cmd_on(),
        WgAction::Off { retire } => cmd_off(retire),
        WgAction::Toggle => cmd_toggle(),
        WgAction::Restart => cmd_restart(),
        WgAction::Ensure => cmd_ensure(),
        WgAction::RefreshSsh => cmd_refresh_ssh(),
    }
}

fn cmd_status(json_out: bool) -> Result<i32> {
    let (_, data) = deployed_context(&home_dir());
    let machine = active_machine_name(&data);
    let wg_declared = data.resolve_target(&machine).map_or(true, |m| m.wg);
    let vpns = data.vpns_for(&machine);
    let report = collect_wg(&machine, wg_declared, &vpns, true).unwrap_or_else(|| WgStatusReport {
        machine: machine.clone(),
        role: None,
        backend: "nm-wireguard".to_string(),
        state: "off".to_string(),
        active: false,
        enabled: false,
        service_state: "inactive".to_string(),
        unit_present: false,
        sing_box: None,
        key_present: false,
        topology_present: false,
        address: None,
        mtu: None,
        dropin_present: false,
        dropin_stale: false,
        route: None,
        hub_reachable: None,
        rtt_ms: None,
        linger: None,
        detail: Some("wg not enabled on this machine profile".to_string()),
    });

    if json_out {
        println!("{}", serde_json::to_string_pretty(&report)?);
        return Ok(0);
    }

    let u = Ui::stdout();
    let sep = u.sep();
    u.print_header("wg", Some("WireGuard L3 mesh"), None);
    println!();

    let (icon_kind, styled_state) = match report.state.as_str() {
        "on" => ("on", u.green("on")),
        "standby" => ("ok", u.cyan("standby")),
        "uninitialized" => ("off", u.dim("uninitialized")),
        "warn" => ("warn", u.yellow("warn")),
        _ => ("off", u.dim("off")),
    };

    let mut parts = vec![styled_state];
    if let Some(role) = &report.role {
        parts.push(format!("{} {role}", u.dim("role")));
    }
    parts.push(u.dim(&report.backend));
    if let Some(addr) = &report.address {
        parts.push(u.dim(addr));
    }
    if let Some(route) = &report.route {
        parts.push(format!("{} {route}", u.dim("route")));
    }
    if let Some(ms) = report.rtt_ms {
        parts.push(u.green(&format!("{ms} ms")));
    }
    if let Some(linger) = &report.linger {
        parts.push(format!("{} {linger}", u.dim("linger")));
    }
    u.print_status_row(icon_kind, &report.machine, &parts.join(&sep));

    if let Some(bin) = &report.sing_box {
        u.print_detail("dim", &format!("sing-box: {bin}"));
    } else if report.role.as_deref() == Some("hub") {
        u.print_detail("warn", "sing-box: compatible 1.14+ binary not found");
    }
    if report.role.as_deref() == Some("responder") && report.active {
        let peer_name = load_topology(&WgPaths::from_env())
            .ok()
            .and_then(|t| primary_initiator_name(&t))
            .unwrap_or_else(|| "initiator".to_string());
        if let Some(ms) = report.rtt_ms {
            u.print_detail("dim", &format!("peer {peer_name}: online ({ms} ms)"));
        } else {
            u.print_detail("dim", &format!("peer {peer_name}: standby / offline"));
        }
    }
    if report.state == "uninitialized" {
        u.print_detail(
            "dim",
            "run `dotfiles network wg bootstrap` on an initiator (or `dotfiles network wg init` locally)",
        );
    }
    if let Some(detail) = &report.detail {
        u.print_detail("warn", detail);
    }
    Ok(0)
}

fn generate_or_load_keypair(paths: &WgPaths) -> Result<(String, bool)> {
    let _lock = FileLock::acquire_blocking(&paths.init_lock)?;
    ensure_private_dir(&paths.data_dir)?;

    // `private.key` is strictly authoritative: if it already exists, NEVER overwrite it.
    if paths.private_key.exists() || fs::symlink_metadata(&paths.private_key).is_ok() {
        check_private_file_mode(&paths.private_key)?;
        let priv_key = fs::read_to_string(&paths.private_key)?.trim().to_string();
        let derived_pub = derive_x25519_public_key_b64(&priv_key)?;
        let needs_pub_write = match fs::read_to_string(&paths.public_key) {
            Ok(existing) => existing.trim() != derived_pub,
            Err(_) => true,
        };
        if needs_pub_write {
            write_atomic_private(&paths.public_key, &format!("{derived_pub}\n"))?;
        }
        return Ok((derived_pub, false));
    }

    let priv_key = generate_random_wg_private_key()?;
    let derived_pub = derive_x25519_public_key_b64(&priv_key)?;
    write_atomic_private(&paths.private_key, &format!("{priv_key}\n"))?;
    write_atomic_private(&paths.public_key, &format!("{derived_pub}\n"))?;
    Ok((derived_pub, true))
}

fn cmd_init(quiet: bool) -> Result<i32> {
    let paths = WgPaths::from_env();
    match generate_or_load_keypair(&paths) {
        Ok((pub_key, created)) => {
            if quiet {
                println!("{pub_key}");
            } else {
                Ui::stderr().print_ok(
                    if created {
                        "generated WireGuard keypair"
                    } else {
                        "WireGuard keypair already present"
                    },
                    Some(&paths.data_dir.display().to_string()),
                );
                println!("{pub_key}");
            }
            Ok(0)
        }
        Err(err) => {
            Ui::stderr().print_err_stderr("wg init failed", Some(&err.to_string()));
            Ok(1)
        }
    }
}

fn ssh_remote_path_prefix() -> &'static str {
    "PATH=\"$HOME/.local/share/mise/shims:$HOME/.local/opt/dotfiles/bin:$HOME/.pixi/bin:$HOME/.local/bin:$PATH\""
}

fn run_remote_ssh_capture(candidates: &[String], remote_cmd: &str) -> Result<(String, String)> {
    let mut last_err = String::new();
    for host in candidates {
        let out = Command::new("ssh")
            .args([
                "-o",
                "BatchMode=yes",
                "-o",
                "ConnectTimeout=5",
                host,
                remote_cmd,
            ])
            .stdin(Stdio::null())
            .output()
            .with_context(|| format!("invoke ssh {host}"))?;
        if out.status.success() {
            return Ok((
                host.clone(),
                String::from_utf8_lossy(&out.stdout).trim().to_string(),
            ));
        }
        last_err = format!("{host}: {}", String::from_utf8_lossy(&out.stderr).trim());
    }
    bail!("SSH command failed across {:?}: {last_err}", candidates)
}

fn run_remote_ssh_stdin(host: &str, remote_cmd: &str, stdin_bytes: &[u8]) -> Result<()> {
    let mut child = Command::new("ssh")
        .args(["-o", "BatchMode=yes", "-o", "ConnectTimeout=5", host, remote_cmd])
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .with_context(|| format!("spawn ssh {host}"))?;
    if let Some(mut stdin) = child.stdin.take() {
        stdin.write_all(stdin_bytes)?;
    }
    let out = child.wait_with_output()?;
    if !out.status.success() {
        bail!(
            "ssh {host} failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    Ok(())
}

const REMOTE_DEPLOY_TOPOLOGY_SH_TEMPLATE: &str = "set -eu; mkdir -p \"$HOME/.config/dotfiles\" && install -d -m 700 \"$HOME/.config/dotfiles/wireguard\" && umask 077 && tmp=$(mktemp \"$HOME/.config/dotfiles/wireguard/.topology.toml.XXXXXX\") && trap 'rm -f \"$tmp\"' EXIT && cat >\"$tmp\" && chmod 0600 \"$tmp\" && mv -f \"$tmp\" \"$HOME/.config/dotfiles/wireguard/topology.toml\" && trap - EXIT && if systemctl --user is-active --quiet wg.service; then __DOTFILES_PATH_PREFIX__ dotfiles network wg restart; else __DOTFILES_PATH_PREFIX__ dotfiles network wg on; fi";

const REMOTE_FETCH_USER_PUBKEY_INNER_SH: &str = "found=0; for f in \"$HOME\"/.ssh/id_ed25519.pub \"$HOME\"/.ssh/id_ecdsa.pub \"$HOME\"/.ssh/id_rsa.pub; do if [ -f \"$f\" ]; then cat \"$f\"; found=1; break; fi; done; [ \"$found\" -eq 1 ]";

const REMOTE_PIN_KNOWN_HOST_SH: &str = "set -eu; mkdir -p \"$HOME/.ssh\" && chmod 700 \"$HOME/.ssh\" && kh=\"$HOME/.ssh/known_hosts\" && if [ -L \"$kh\" ]; then echo 'refusing symlink known_hosts' >&2; exit 1; fi && touch \"$kh\" && line=$(cat) && alias=$(printf '%s' \"$line\" | awk '{print $1}') && kb=$(printf '%s' \"$line\" | awk '{print $3}') && existing=$(ssh-keygen -F \"$alias\" -f \"$kh\" 2>/dev/null || true) && if [ -n \"$existing\" ]; then if printf '%s\\n' \"$existing\" | grep -Fq -- \"$kb\"; then exit 0; else echo \"host key mismatch for $alias in remote known_hosts (run ssh-keygen -R $alias)\" >&2; exit 2; fi; else { if [ -s \"$kh\" ] && [ \"$(tail -c 1 \"$kh\" | wc -l)\" -eq 0 ]; then printf '\\n' >> \"$kh\"; fi; printf '%s\\n' \"$line\" >> \"$kh\"; }; fi";

fn cmd_bootstrap(
    hub_arg: Option<&str>,
    responder_arg: Option<&str>,
    listen_port_arg: Option<u16>,
    local_only: bool,
    dry_run: bool,
) -> Result<i32> {
    let u = Ui::stdout();
    let uerr = Ui::stderr();
    let paths = WgPaths::from_env();
    let (machine, _) = deployed_local_target();
    if machine.is_empty() {
        uerr.print_err_stderr("unable to determine machine name from chezmoi data", None);
        return Ok(1);
    }

    let existing = if paths.topology.exists() || fs::symlink_metadata(&paths.topology).is_ok() {
        Some(
            load_topology(&paths)
                .context("existing topology.toml is invalid; fix or remove it before bootstrap")?,
        )
    } else {
        None
    };

    let defaults = deployed_context_strict(&paths.home)
        .map(|(_, d)| d.wireguard)
        .unwrap_or_default();
    let hub_name = hub_arg.map(str::to_owned)
        .or_else(|| existing.as_ref().map(|t| t.hub.clone()))
        .or(defaults.hub).context("specify --hub or configure wireguard.hub")?;
    let responder_name = responder_arg.map(str::to_owned)
        .or_else(|| existing.as_ref().and_then(|t| primary_responder_name(t).ok()))
        .or(defaults.responder).context("specify --responder or configure wireguard.responder")?;

    let listen_port = listen_port_arg
        .or_else(|| existing.as_ref().map(|t| t.listen_port))
        .unwrap_or(DEFAULT_LISTEN_PORT);
    let mtu = existing.as_ref().map(|t| t.mtu).unwrap_or(DEFAULT_MTU);

    if dry_run {
        u.print_header("wg bootstrap", Some("dry-run"), None);
        u.print_detail(
            "dim",
            &format!("local={machine}, hub={hub_name}:{listen_port}, responder={responder_name}, mtu={mtu}"),
        );
        u.print_detail(
            "dim",
            if local_only {
                "mode: local-only (collect public keys + encrypt topology.toml via chezmoi)"
            } else {
                "mode: full (collect public keys, encrypt via chezmoi, deploy topology.toml, activate hub/responder, pin host keys)"
            },
        );
        return Ok(0);
    }

    let has_existing_initiator = existing
        .as_ref()
        .is_some_and(|t| t.peers.values().any(|p| p.role == "initiator"));
    if (machine == hub_name || machine == responder_name) && !has_existing_initiator {
        uerr.print_err_stderr(
            &format!("cannot bootstrap initial topology from {machine:?} (hub/responder)"),
            Some("run `dotfiles network wg bootstrap` on an initiator host; use `dotfiles network wg init` here"),
        );
        return Ok(1);
    }

    let overlay = crate::overlay::writable(crate::overlay::Tier::Shared)?
        .map(|data| {
            if data.secrets.shared.age_recipient.is_empty() { bail!("shared age recipient missing"); }
            crate::overlay::Prepared::new(crate::overlay::Tier::Shared, &data, &[paths.topology.display().to_string()])
        }).transpose()?;
    let (local_pub, _) = generate_or_load_keypair(&paths)?;
    u.print_step(&format!("local ({machine})"), Some("public key ready"));

    let mut peer_pubs: BTreeMap<String, String> = BTreeMap::new();
    peer_pubs.insert(machine.clone(), local_pub);

    let mut active_ssh_host: BTreeMap<String, String> = BTreeMap::new();
    let remote_init_cmd = format!("{} dotfiles network wg init --quiet", ssh_remote_path_prefix());

    for remote in [&hub_name, &responder_name] {
        if remote == &machine {
            continue;
        }
        let mut candidates = Vec::new();
        if remote == &responder_name && responder_name != hub_name {
            candidates.push(format!("{responder_name}-{hub_name}"));
        }
        candidates.push(remote.clone());
        let (used_host, pub_out) = run_remote_ssh_capture(&candidates, &remote_init_cmd)?;
        let last_line = pub_out.lines().last().unwrap_or("").trim().to_string();
        if !is_valid_wg_key(&last_line) {
            bail!("remote {used_host} returned invalid WireGuard public key");
        }
        u.print_step(
            &format!("remote ({remote} via {used_host})"),
            Some("public key collected"),
        );
        peer_pubs.insert(remote.clone(), last_line);
        active_ssh_host.insert(remote.clone(), used_host);
    }

    let mut peers = existing
        .as_ref()
        .map(|t| t.peers.clone())
        .unwrap_or_default();

    let upsert_peer = |peers: &mut BTreeMap<String, WgPeer>,
                       name: &str,
                       role: &str,
                       default_addr: &str,
                       pub_key: &str| {
        if let Some(p) = peers.get_mut(name) {
            p.role = role.to_string();
            p.public_key = pub_key.to_string();
        } else {
            peers.insert(
                name.to_string(),
                WgPeer {
                    role: role.to_string(),
                    address: default_addr.to_string(),
                    public_key: pub_key.to_string(),
                    ssh_port: 22,
                    persistent_keepalive: DEFAULT_PERSISTENT_KEEPALIVE,
                    endpoint: None,
                },
            );
        }
    };

    if let Some(k) = peer_pubs.get(&hub_name) {
        upsert_peer(&mut peers, &hub_name, "hub", "100.64.0.1/32", k);
    }
    if let Some(k) = peer_pubs.get(&responder_name) {
        upsert_peer(&mut peers, &responder_name, "responder", "100.64.0.2/32", k);
    }
    if machine != hub_name
        && machine != responder_name
        && let Some(k) = peer_pubs.get(&machine)
    {
        upsert_peer(&mut peers, &machine, "initiator", "100.64.0.3/32", k);
    }

    let topo = WgTopology {
        connection_name: existing
            .as_ref()
            .and_then(|t| t.connection_name.clone())
            .or(defaults.connection_name),
        hub: hub_name.clone(),
        listen_port,
        mtu,
        peers,
    };
    validate_topology(&topo)?;
    let toml_text = serialize_topology_toml(&topo);

    if let Some(dotfiles_cfg) = paths.config_dir.parent() {
        fs::create_dir_all(dotfiles_cfg)?;
    }
    ensure_private_dir(&paths.config_dir)?;
    write_atomic_private(&paths.topology, &toml_text)?;
    u.print_step("topology.toml", Some(&paths.topology.display().to_string()));

    let encrypted_src = if let Some(mut tier) = overlay {
        tier.add(&paths.topology, false)?;
        tier.source(&paths.topology)?
    } else {
        let (rc, source, _) = run_capture("chezmoi", &["source-path"]);
        if rc != 0 || source.is_empty() { bail!("unable to resolve chezmoi source-path"); }
        let path = PathBuf::from(source)
            .join("private_dot_config/dotfiles/private_wireguard/encrypted_private_topology.toml.age");
        let topo = paths.topology.to_string_lossy();
        let args = if path.is_file() { vec!["re-add", topo.as_ref()] } else { vec!["add", "--encrypt", topo.as_ref()] };
        let (rc, _, err) = run_capture("chezmoi", &args);
        if rc != 0 { bail!("chezmoi {} failed: {err}", args.join(" ")); }
        path
    };
    let head_bytes = fs::read(&encrypted_src)
        .with_context(|| format!("verify encrypted file {}", encrypted_src.display()))?;
    if !crate::overlay::age_ciphertext(&head_bytes) {
        bail!(
            "{} does not start with a valid age ciphertext header",
            encrypted_src.display()
        );
    }
    u.print_step(
        "encrypted source",
        Some(&encrypted_src.display().to_string()),
    );

    if !local_only {
        let deploy_cmd = REMOTE_DEPLOY_TOPOLOGY_SH_TEMPLATE
            .replace("__DOTFILES_PATH_PREFIX__", ssh_remote_path_prefix());
        for remote in [&hub_name, &responder_name] {
            if let Some(ssh_host) = active_ssh_host.get(remote) {
                run_remote_ssh_stdin(ssh_host, &deploy_cmd, toml_text.as_bytes())?;
                u.print_step(
                    &format!("activated {remote}"),
                    Some("topology staged atomically + wg active"),
                );
            }
        }
        if !known_hosts_has_alias(&paths.home, &responder_name)
            && let Some(resp_ssh) = active_ssh_host.get(&responder_name)
            && let Ok((_, host_pub)) = run_remote_ssh_capture(
                std::slice::from_ref(resp_ssh),
                "cat /etc/ssh/ssh_host_ed25519_key.pub",
            )
        {
            let fields: Vec<&str> = host_pub.split_whitespace().collect();
            if fields.len() >= 2 && fields[0].starts_with("ssh-") {
                let kh = paths.home.join(".ssh/known_hosts");
                if let Some(parent) = kh.parent() {
                    let _ = fs::create_dir_all(parent);
                }
                if let Ok(mut f) = OpenOptions::new().create(true).append(true).open(&kh) {
                    let _ = writeln!(f, "{responder_name} {} {}", fields[0], fields[1]);
                    u.print_step(
                        "known_hosts",
                        Some(&format!("pinned {responder_name} ({})", fields[0])),
                    );
                }
            }
        }
        if machine != hub_name
            && machine != responder_name
            && let Some(resp_ssh) = active_ssh_host.get(&responder_name)
        {
            let fetch_pubkey_cmd = format!("sh -c '{REMOTE_FETCH_USER_PUBKEY_INNER_SH}'");
            let (_, resp_user_pub) =
                run_remote_ssh_capture(std::slice::from_ref(resp_ssh), &fetch_pubkey_cmd)
                    .with_context(|| {
                        format!(
                            "failed to collect SSH public key from {responder_name} (~/.ssh/id_{{ed25519,ecdsa,rsa}}.pub)"
                        )
                    })?;
            let pub_lines: Vec<String> = resp_user_pub.lines().map(str::to_string).collect();
            if !pub_lines
                .iter()
                .any(|l| is_valid_openssh_pubkey_line(l).is_some())
            {
                bail!("{responder_name} returned no valid OpenSSH public key line");
            }
            let added = ensure_authorized_keys_entries(&paths.home, &pub_lines)?;
            u.print_step(
                "authorized_keys",
                Some(&if added > 0 {
                    format!("authorized {added} {responder_name} SSH public key(s) on {machine}")
                } else {
                    format!("{responder_name} SSH public key already authorized on {machine}")
                }),
            );

            let local_host_pub_path = env::var("DOTFILES_WG_LOCAL_HOST_PUBKEY")
                .ok()
                .filter(|v| !v.trim().is_empty())
                .map(PathBuf::from)
                .unwrap_or_else(|| PathBuf::from("/etc/ssh/ssh_host_ed25519_key.pub"));
            if is_safe_ssh_token(&machine)
                && let Ok(raw_host_pub) = fs::read_to_string(&local_host_pub_path)
            {
                let Some((kt, kb, _)) = is_valid_openssh_pubkey_line(raw_host_pub.trim()) else {
                    bail!("local sshd host key {} is malformed", local_host_pub_path.display());
                };
                let pin_line = format!("{machine} {kt} {kb}\n");
                run_remote_ssh_stdin(resp_ssh, REMOTE_PIN_KNOWN_HOST_SH, pin_line.as_bytes())?;
                u.print_step(
                    "remote known_hosts",
                    Some(&format!("pinned {machine} ({kt}) on {responder_name}")),
                );
            }
        }
    }

    u.print_ok(
        "wg bootstrap complete",
        Some("next: `dotfiles network wg on` (and commit encrypted_private_topology.toml.age)"),
    );
    Ok(0)
}

// --- Service runner (`wg.service`: hub sing-box / responder NM keeper) -----

struct HubCleanupGuard {
    runtime_config: PathBuf,
}

impl Drop for HubCleanupGuard {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.runtime_config);
    }
}

fn spawn_redacted_pipe<R: Read + Send + 'static>(reader: R, secret: String) {
    thread::spawn(move || {
        let buf = BufReader::new(reader);
        for line in buf.lines().map_while(Result::ok) {
            let clean = redact_private_key(&line, Some(&secret));
            eprintln!("{clean}");
        }
    });
}

fn terminate_child(child: &mut Child) {
    let pid = child.id() as libc::pid_t;
    // SAFETY: `pid` is our live child process id.
    unsafe {
        libc::kill(pid, libc::SIGTERM);
    }
    let deadline = Instant::now() + Duration::from_secs(3);
    while Instant::now() < deadline {
        if let Ok(Some(_)) = child.try_wait() {
            return;
        }
        thread::sleep(Duration::from_millis(50));
    }
    let _ = child.kill();
    let _ = child.wait();
}

fn cmd_run() -> Result<i32> {
    install_signal_handlers();
    let paths = WgPaths::from_env();
    let Some(_run_lock) = FileLock::try_acquire_nonblocking(&paths.run_lock)? else {
        bail!("another `dotfiles network wg run` instance is already running");
    };

    let (_, data) = deployed_context_strict(&paths.home).unwrap_or_default();
    let machine = data.active_target_name().to_owned();
    if machine.is_empty() {
        bail!("unable to determine machine name for `dotfiles network wg run`");
    }
    let topo = load_topology(&paths)?;
    let private_key = load_private_key(&paths)?;
    let role = topo
        .peers
        .get(&machine)
        .map(|p| p.role.as_str())
        .ok_or_else(|| anyhow!("machine {machine:?} not found in topology.toml"))?;

    match role {
        "hub" => run_hub(&paths, &machine, &topo, &private_key),
        "responder" => run_responder_keeper(&paths, &machine, &topo, &private_key),
        "initiator" => {
            eprintln!("dotfiles-wg: initiator uses daemonless NetworkManager wg0; retiring legacy wg.service");
            let _ = systemctl_user(&["disable", WG_UNIT]);
            if paths.enabled_file.is_file() || paths.ssh_dropin.is_file() {
                let _ = ensure_private_dir(&paths.state_dir);
                let _ = write_atomic_private(&paths.enabled_file, "1\n");
                let _ = write_initiator_ssh_dropin(&paths, &topo);
                let vpns = data.vpns_for(&machine);
                let campus_ok = (!vpns.is_empty() && underlay::active(&vpns))
                    || underlay::endpoint(&topo.hub)
                        .is_some_and(|ep| tcp_reachable(&ep, CAMPUS_PROBE_TIMEOUT));
                if campus_ok
                    && !wg0_iface_up()
                    && let Ok(uuid) = ensure_nm_wg_connection(&machine, &topo)
                {
                    let _ = activate_nm_wg0(&uuid, &private_key);
                }
            }
            Ok(0)
        }
        other => bail!("unsupported WireGuard peer role {other:?}"),
    }
}

fn run_hub(paths: &WgPaths, machine: &str, topo: &WgTopology, private_key: &str) -> Result<i32> {
    let (sb_opt, sb_err) = find_sing_box_checked(&paths.home);
    let sb = sb_opt.ok_or_else(|| {
        anyhow!(
            "{}",
            sb_err.unwrap_or_else(|| "compatible sing-box 1.14+ binary not found".to_string())
        )
    })?;
    let cfg_val = build_hub_sing_box_config(machine, topo, private_key)?;
    let cfg_json = serde_json::to_string_pretty(&cfg_val)?;
    ensure_private_dir(&paths.data_dir)?;
    write_atomic_private(&paths.runtime_config, &cfg_json)?;
    let _guard = HubCleanupGuard {
        runtime_config: paths.runtime_config.clone(),
    };

    let check_out = Command::new(&sb)
        .args(["check", "-c", &paths.runtime_config.to_string_lossy()])
        .stdin(Stdio::null())
        .output()
        .with_context(|| format!("run {} check", sb.display()))?;
    if !check_out.status.success() {
        let combined = format!(
            "{}{}",
            String::from_utf8_lossy(&check_out.stdout),
            String::from_utf8_lossy(&check_out.stderr)
        );
        bail!(
            "sing-box check failed: {}",
            redact_private_key(&combined, Some(private_key)).trim()
        );
    }

    let mut child = Command::new(&sb)
        .args(["run", "-c", &paths.runtime_config.to_string_lossy()])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .with_context(|| format!("spawn {} run", sb.display()))?;

    if let Some(stdout) = child.stdout.take() {
        spawn_redacted_pipe(stdout, private_key.to_string());
    }
    if let Some(stderr) = child.stderr.take() {
        spawn_redacted_pipe(stderr, private_key.to_string());
    }

    loop {
        if STOP_REQUESTED.load(Ordering::Relaxed) {
            terminate_child(&mut child);
            return Ok(0);
        }
        if let Some(status) = child.try_wait()? {
            return Ok(status.code().unwrap_or(1));
        }
        thread::sleep(Duration::from_millis(250));
    }
}

fn run_responder_keeper(
    paths: &WgPaths,
    machine: &str,
    topo: &WgTopology,
    private_key: &str,
) -> Result<i32> {
    let uuid = ensure_nm_wg_connection(machine, topo)?;
    if !wg0_iface_up() {
        activate_nm_wg0(&uuid, private_key)?;
    }
    if let Some(init_name) = primary_initiator_name(topo) {
        let _ = write_responder_ssh_dropin(paths, topo, &init_name);
    }
    let mut last_check = Instant::now();
    while !STOP_REQUESTED.load(Ordering::Relaxed) {
        if last_check.elapsed() >= RESPONDER_WATCH_INTERVAL {
            last_check = Instant::now();
            if !wg0_iface_up()
                && let Err(err) = ensure_nm_wg_connection(machine, topo)
                    .and_then(|u| activate_nm_wg0(&u, private_key))
            {
                eprintln!("dotfiles-wg: failed to restore kernel {WG_IFACE}: {err}");
            }
        }
        thread::sleep(Duration::from_millis(500));
    }
    Ok(0)
}

// --- Lifecycle operations (on / off / toggle / restart / ensure) -----------

#[derive(Debug)]
struct WgOpError {
    title: String,
    detail: Option<String>,
}

impl std::fmt::Display for WgOpError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match &self.detail {
            Some(d) if !d.is_empty() => write!(f, "{}: {d}", self.title),
            _ => write!(f, "{}", self.title),
        }
    }
}

impl std::error::Error for WgOpError {}

fn op_err(title: impl Into<String>, detail: Option<String>) -> anyhow::Error {
    anyhow::Error::new(WgOpError {
        title: title.into(),
        detail,
    })
}

fn run_cli_op(res: Result<(String, Option<String>)>) -> Result<i32> {
    match res {
        Ok((title, detail)) => {
            Ui::stdout().print_ok(&title, detail.as_deref());
            Ok(0)
        }
        Err(err) => {
            if let Some(op) = err.downcast_ref::<WgOpError>() {
                Ui::stderr().print_err_stderr(&op.title, op.detail.as_deref());
                Ok(1)
            } else {
                Err(err)
            }
        }
    }
}

fn disable_legacy_initiator_unit() {
    let (active, enabled, _) = unit_service_state();
    if active || enabled {
        let _ = systemctl_user(&["disable", "--now", WG_UNIT]);
        let _ = systemctl_user(&["reset-failed", WG_UNIT]);
    }
}

fn on_inner(paths: &WgPaths) -> Result<(String, Option<String>)> {
    let _lock = FileLock::acquire_blocking(&paths.lifecycle_lock)?;
    let (machine, vpns) = local_machine_and_vpns()?;
    if !paths.private_key.is_file() {
        return Err(op_err(
            "WireGuard private key missing",
            Some("run `dotfiles network wg init` or `dotfiles network wg bootstrap` first".to_string()),
        ));
    }
    let topo = load_topology(paths)
        .map_err(|err| op_err("WireGuard topology unavailable", Some(err.to_string())))?;
    let role = topo
        .peers
        .get(&machine)
        .map(|p| p.role.as_str())
        .unwrap_or("");
    if role.is_empty() {
        return Err(op_err(
            format!("machine {machine:?} not found in topology.toml"),
            None,
        ));
    }

    match role {
        "hub" => {
            let (sb_opt, sb_err) = find_sing_box_checked(&paths.home);
            if sb_opt.is_none() {
                return Err(op_err("compatible sing-box 1.14+ binary missing", sb_err));
            }
            if !systemctl_user(&["enable", "--now", WG_UNIT])? {
                return Err(op_err(
                    "failed to enable/start wg.service",
                    Some(WG_UNIT.to_string()),
                ));
            }
            let (active, _, state) = unit_service_state();
            if !active {
                return Err(op_err(
                    format!("wg.service failed to stay active ({state})"),
                    Some("check `journalctl --user -u wg.service -n 30`".to_string()),
                ));
            }
            Ok(("wg on".to_string(), Some(format!("{WG_UNIT} (hub)"))))
        }
        "responder" => {
            let priv_key = load_private_key(paths)
                .map_err(|e| op_err("WireGuard private key invalid", Some(e.to_string())))?;
            let uuid = ensure_nm_wg_connection(&machine, &topo)
                .map_err(|e| op_err("failed to configure NetworkManager wg0", Some(e.to_string())))?;
            if !wg0_iface_up() {
                activate_nm_wg0(&uuid, &priv_key)
                    .map_err(|e| op_err("failed to activate kernel wg0", Some(e.to_string())))?;
            }
            if paths.unit_file.is_file() && !systemctl_user(&["enable", "--now", WG_UNIT])? {
                return Err(op_err(
                    "failed to enable/start wg.service",
                    Some(WG_UNIT.to_string()),
                ));
            }
            if let Some(init_name) = primary_initiator_name(&topo) {
                write_responder_ssh_dropin(paths, &topo, &init_name)?;
            }
            let self_ip = topo.peers[&machine]
                .ipv4()
                .map_err(|e| op_err("invalid WireGuard address", Some(e.to_string())))?;
            Ok((
                "wg on".to_string(),
                Some(format!("kernel {WG_IFACE} ({self_ip}/24) · {}", paths.ssh_dropin.display())),
            ))
        }
        "initiator" => {
            let priv_key = load_private_key(paths)
                .map_err(|e| op_err("WireGuard private key invalid", Some(e.to_string())))?;
            disable_legacy_initiator_unit();
            let uuid = ensure_nm_wg_connection(&machine, &topo)
                .map_err(|e| op_err("failed to configure NetworkManager wg0", Some(e.to_string())))?;

            let campus_vpn_active = !vpns.is_empty() && underlay::active(&vpns);
            let hub_ep = resolve_hub_udp_endpoint(&topo).ok();
            let loopback_hub = hub_ep.as_ref().is_some_and(|(h, _)| h == "127.0.0.1");
            let direct_lan = underlay::endpoint(&topo.hub)
                .is_some_and(|ep| tcp_reachable(&ep, CAMPUS_PROBE_TIMEOUT));

            let activated = if campus_vpn_active || direct_lan || loopback_hub || vpns.is_empty() {
                if !wg0_iface_up() {
                    activate_nm_wg0(&uuid, &priv_key).map_err(|e| {
                        op_err("failed to activate kernel wg0", Some(e.to_string()))
                    })?;
                }
                true
            } else {
                false
            };

            ensure_private_dir(&paths.state_dir)?;
            write_atomic_private(&paths.enabled_file, "1\n")?;
            write_initiator_ssh_dropin(paths, &topo)?;

            let self_ip = topo.peers[&machine]
                .ipv4()
                .map_err(|e| op_err("invalid WireGuard address", Some(e.to_string())))?;
            if activated {
                Ok((
                    "wg on".to_string(),
                    Some(format!("kernel {WG_IFACE} ({self_ip}/24) · {}", paths.ssh_dropin.display())),
                ))
            } else {
                Ok((
                    "wg standby".to_string(),
                    Some(format!("armed for campus LAN/VPN · {}", paths.ssh_dropin.display())),
                ))
            }
        }
        other => Err(op_err(format!("unsupported WireGuard peer role {other:?}"), None)),
    }
}

fn cmd_on() -> Result<i32> {
    let paths = WgPaths::from_env();
    run_cli_op(on_inner(&paths))
}

fn retire_service() -> Result<()> {
    let (rc, units, err) = run_probe("systemctl", &[
        "--user", "list-units", "--all", "--plain", "--no-legend", WG_UNIT,
    ]);
    if rc != 0 {
        bail!("cannot check {WG_UNIT}: {err}");
    }
    // A dangling dependency may leave an unloaded, inactive entry in --all.
    let mut fields = units.split_whitespace();
    let unloaded = fields.nth(1) == Some("not-found") && fields.next() == Some("inactive");
    if !units.is_empty() && !unloaded {
        if !systemctl_user(&["stop", WG_UNIT])? {
            bail!("failed to stop {WG_UNIT}");
        }
        let _ = systemctl_user(&["reset-failed", WG_UNIT]);
    }
    let (rc, state, err) = run_probe("systemctl", &["--user", "is-enabled", WG_UNIT]);
    let disable: &[&str] = match (rc, state.as_str()) {
        (1, "disabled") | (4, "not-found") => return Ok(()),
        (0, "enabled") => &["disable", WG_UNIT],
        (0, "enabled-runtime") => &["disable", "--runtime", WG_UNIT],
        _ => bail!("cannot check whether {WG_UNIT} is enabled (exit {rc}, state {state:?}): {err}"),
    };
    if !systemctl_user(disable)? {
        bail!("failed to disable {WG_UNIT}");
    }
    Ok(())
}

fn off_inner(paths: &WgPaths, retire: bool) -> Result<(String, Option<String>)> {
    let _lock = FileLock::acquire_blocking(&paths.lifecycle_lock)?;
    if retire {
        retire_service()?;
    }
    let dropin_removed = remove_ssh_dropin(paths)?;
    match fs::remove_file(&paths.enabled_file) {
        Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e.into()),
        _ => {}
    }
    let topo = load_topology(paths).ok();
    let (machine, _) = deployed_local_target();
    let is_hub = topo.as_ref().and_then(|t| t.peers.get(&machine)).is_some_and(|p| p.role == "hub");
    if retire {
        if !is_hub && (which("nmcli").is_some() || Path::new("/sys/class/net").join(WG_IFACE).exists()) {
            // Destructive operations must not trust the caller's $USER.
            // SAFETY: getuid has no preconditions.
            let (name, _) = crate::infra::passwd_entry(unsafe { libc::getuid() })
                .context("cannot identify current NetworkManager user")?;
            retire_nm_wg0("nmcli", &connection_name(topo.as_ref()), &String::from_utf8(name)?)?;
        }
        return Ok(("wg retired".to_string(), None));
    }
    let mut stop_ok = true;
    if which("systemctl").is_some() {
        let (was_active, was_enabled, state) = unit_service_state();
        if was_active || was_enabled || matches!(state.as_str(), "activating" | "reloading" | "failed") {
            stop_ok = systemctl_user(&["disable", "--now", WG_UNIT])?;
            let _ = systemctl_user(&["reset-failed", WG_UNIT]);
        }
    }
    if !is_hub {
        deactivate_nm_wg0(topo.as_ref())
            .map_err(|e| op_err(format!("failed to deactivate kernel {WG_IFACE}"), Some(e.to_string())))?;
    }

    if stop_ok {
        let detail = if is_hub {
            format!("{WG_UNIT} stopped")
        } else if dropin_removed {
            format!("{WG_IFACE} down · removed 10-dotfiles-wg.conf")
        } else {
            format!("{WG_IFACE} down")
        };
        Ok(("wg off".to_string(), Some(detail)))
    } else {
        Err(op_err(
            "failed to stop/disable wg.service",
            Some(WG_UNIT.to_string()),
        ))
    }
}

fn cmd_off(retire: bool) -> Result<i32> {
    let paths = WgPaths::from_env();
    run_cli_op(off_inner(&paths, retire))
}

fn cmd_toggle() -> Result<i32> {
    let paths = WgPaths::from_env();
    let (machine, _) = deployed_local_target();
    let role = load_topology(&paths)
        .ok()
        .and_then(|t| t.peers.get(&machine).map(|p| p.role.clone()));
    let is_on = match role.as_deref() {
        Some("hub") => unit_service_state().0,
        _ => wg0_iface_up() || paths.enabled_file.is_file() || paths.ssh_dropin.is_file(),
    };
    if is_on { cmd_off(false) } else { cmd_on() }
}

fn restart_inner(paths: &WgPaths) -> Result<(String, Option<String>)> {
    let _lock = FileLock::acquire_blocking(&paths.lifecycle_lock)?;
    let (machine, vpns) = local_machine_and_vpns()?;
    let topo = load_topology(paths)
        .map_err(|err| op_err("WireGuard topology unavailable", Some(err.to_string())))?;
    let role = topo
        .peers
        .get(&machine)
        .map(|p| p.role.as_str())
        .unwrap_or("");
    match role {
        "hub" => {
            if !systemctl_user(&["restart", WG_UNIT])? {
                return Err(op_err("failed to restart wg.service", Some(WG_UNIT.to_string())));
            }
            Ok(("wg restarted".to_string(), Some(format!("{WG_UNIT} (hub)"))))
        }
        "responder" => {
            let priv_key = load_private_key(paths)?;
            let uuid = ensure_nm_wg_connection(&machine, &topo)?;
            deactivate_nm_wg0(Some(&topo))?;
            activate_nm_wg0(&uuid, &priv_key)?;
            if paths.unit_file.is_file() && unit_service_state().0 && !systemctl_user(&["restart", WG_UNIT])? {
                return Err(op_err("failed to restart wg.service", Some(WG_UNIT.to_string())));
            }
            if let Some(init_name) = primary_initiator_name(&topo) {
                write_responder_ssh_dropin(paths, &topo, &init_name)?;
            }
            Ok(("wg restarted".to_string(), Some(format!("kernel {WG_IFACE}"))))
        }
        "initiator" => {
            let priv_key = load_private_key(paths)?;
            disable_legacy_initiator_unit();
            let uuid = ensure_nm_wg_connection(&machine, &topo)?;
            deactivate_nm_wg0(Some(&topo))?;
            let campus_vpn_active = !vpns.is_empty() && underlay::active(&vpns);
            let direct_lan = underlay::endpoint(&topo.hub)
                .is_some_and(|ep| tcp_reachable(&ep, CAMPUS_PROBE_TIMEOUT));
            if campus_vpn_active || direct_lan || vpns.is_empty() {
                activate_nm_wg0(&uuid, &priv_key)?;
            }
            ensure_private_dir(&paths.state_dir)?;
            write_atomic_private(&paths.enabled_file, "1\n")?;
            write_initiator_ssh_dropin(paths, &topo)?;
            Ok(("wg restarted".to_string(), Some(format!("kernel {WG_IFACE}"))))
        }
        other => Err(op_err(format!("unsupported WireGuard peer role {other:?}"), None)),
    }
}

fn cmd_restart() -> Result<i32> {
    let paths = WgPaths::from_env();
    run_cli_op(restart_inner(&paths))
}

fn cmd_ensure() -> Result<i32> {
    if env::var("DOTFILES_AGENT_JAIL").as_deref() == Ok("1")
        || env::var("DOTFILES_VPN_AUTO").as_deref() == Ok("0")
        || env::var("DOTFILES_PASSIVE_PROBE").as_deref() == Ok("1")
    {
        return Ok(0);
    }
    let paths = WgPaths::from_env();
    if !paths.ssh_dropin.is_file() {
        return Ok(0);
    }

    let up = wg0_iface_up();
    if up && !paths.home.join(".config/systemd/user/vpn@.service").is_file() {
        return Ok(0);
    }
    let Ok((machine, vpns)) = local_machine_and_vpns() else {
        return Ok(0);
    };
    if up && underlay::ready(&vpns) {
        return Ok(0);
    }
    let Ok(topo) = load_topology(&paths) else {
        return Ok(0);
    };
    // Recovery may call sync_wg_for_campus_change, which takes lifecycle_lock.
    // Never hold that lock while checking or starting the underlay.
    underlay::ensure(&vpns, &topo.hub, |ep| tcp_reachable(ep, CAMPUS_PROBE_TIMEOUT));

    let _lock = FileLock::acquire_blocking(&paths.lifecycle_lock)?;
    if !paths.ssh_dropin.is_file() {
        return Ok(0);
    }

    if !wg0_iface_up()
        && let Ok(priv_key) = load_private_key(&paths)
        && let Ok(uuid) = ensure_nm_wg_connection(&machine, &topo)
    {
        let _ = activate_nm_wg0(&uuid, &priv_key);
    }
    Ok(0)
}

/// Pure non-activating refresh of an existing `~/.ssh/config.d/10-dotfiles-wg.conf`.
/// Never touches NetworkManager (`nmcli`), `wg0`, `systemctl`, or `enabled_file`.
fn refresh_ssh_inner(paths: &WgPaths, machine: &str) -> Result<bool> {
    if !paths.ssh_dropin.is_file() {
        return Ok(false);
    }
    let _lock = FileLock::acquire_blocking(&paths.lifecycle_lock)?;
    if !paths.ssh_dropin.is_file() {
        return Ok(false);
    }
    let topo = load_topology(paths)
        .map_err(|err| op_err("WireGuard topology unavailable", Some(err.to_string())))?;
    let role = topo
        .peers
        .get(machine)
        .map(|p| p.role.as_str())
        .unwrap_or("");
    match role {
        "initiator" => {
            write_initiator_ssh_dropin(paths, &topo)?;
            Ok(true)
        }
        "responder" => {
            if let Some(init_name) = primary_initiator_name(&topo) {
                write_responder_ssh_dropin(paths, &topo, &init_name)?;
                Ok(true)
            } else {
                Ok(false)
            }
        }
        "hub" => Ok(false),
        "" => Err(op_err(
            format!("machine {machine:?} not found in topology.toml"),
            None,
        )),
        other => Err(op_err(
            format!("unsupported WireGuard peer role {other:?}"),
            None,
        )),
    }
}

fn cmd_refresh_ssh() -> Result<i32> {
    let paths = WgPaths::from_env();
    if !paths.ssh_dropin.is_file() {
        return Ok(0);
    }
    let (machine, _) = deployed_local_target();
    match refresh_ssh_inner(&paths, &machine) {
        Ok(_) => Ok(0),
        Err(err) => {
            if let Some(op) = err.downcast_ref::<WgOpError>() {
                Ui::stderr().print_err_stderr(&op.title, op.detail.as_deref());
                Ok(1)
            } else {
                Err(err)
            }
        }
    }
}

/// Public inline helpers for TUI actions (silent; never write to stdout/stderr in raw mode).
pub fn set_wg_inline(enable: bool) -> Result<String> {
    let paths = WgPaths::from_env();
    let (title, _) = if enable {
        on_inner(&paths)?
    } else {
        off_inner(&paths, false)?
    };
    Ok(title)
}

pub fn restart_wg_inline() -> Result<String> {
    let paths = WgPaths::from_env();
    let (title, _) = restart_inner(&paths)?;
    Ok(title)
}

/// Check `~/.local/share/dotfiles/wg` and `private.key` permissions for `dotfiles doctor`.
pub fn check_wg_secret_permissions(home: &Path, in_jail: bool) -> Vec<String> {
    let mut issues = Vec::new();
    let paths = WgPaths::from_home(home);
    if let Ok(meta) = fs::symlink_metadata(&paths.data_dir) {
        if meta.file_type().is_symlink() {
            issues.push("~/.local/share/dotfiles/wg must not be a symlink".to_string());
        } else if meta.is_dir() && !(in_jail && meta.permissions().mode() == 0) {
            let mode = meta.permissions().mode() & 0o7777;
            if mode & 0o077 != 0 {
                issues.push(format!(
                    "~/.local/share/dotfiles/wg permissions 0o{mode:o} (expected 0o700)"
                ));
            }
        }
    }
    if let Ok(meta) = fs::symlink_metadata(&paths.private_key) {
        if meta.file_type().is_symlink() {
            issues.push("~/.local/share/dotfiles/wg/private.key must not be a symlink".to_string());
        } else if meta.is_file() {
            let mode = meta.permissions().mode() & 0o7777;
            if mode & 0o077 != 0 {
                issues.push(format!(
                    "~/.local/share/dotfiles/wg/private.key permissions 0o{mode:o} (expected 0o600)"
                ));
            }
        }
    }
    issues
}

#[cfg(test)]
mod tests {
    use super::*;

    // Real keypair produced by `sing-box version 1.14.3 generate wg-keypair`.
    const SAMPLE_PRIV_A: &str = "+MY09NzXzzA4eiiw6vxb6A67jfY2hh/GWzxbzwj/IUo=";
    const SAMPLE_PUB_A: &str = "DCOyqJI2iEt7S/jFHow2QvzQozaWxF6rlbr0fkiAnlI=";
    const SAMPLE_PUB_B: &str = "ECPyqJI2iEt7S/jFHow2QvzQozaWxF6rlbr0fkiAnlI=";
    const SAMPLE_PUB_C: &str = "FCPyqJI2iEt7S/jFHow2QvzQozaWxF6rlbr0fkiAnlI=";

    #[test]
    fn topology_must_be_age_ciphertext() {
        use crate::overlay::age_ciphertext;
        assert!(age_ciphertext(b"age-encryption.org/v1\n"));
        assert!(age_ciphertext(b"-----BEGIN AGE ENCRYPTED FILE-----\n"));
        assert!(!age_ciphertext(serialize_topology_toml(&sample_topology()).as_bytes()));
    }

    fn sample_topology() -> WgTopology {
        let mut peers = BTreeMap::new();
        peers.insert(
            "mesh-hub".to_string(),
            WgPeer {
                role: "hub".to_string(),
                address: "100.64.0.1/32".to_string(),
                public_key: SAMPLE_PUB_A.to_string(),
                ssh_port: 22,
                persistent_keepalive: 25,
                endpoint: Some("127.0.0.1:28518".to_string()),
            },
        );
        peers.insert(
            "host-a".to_string(),
            WgPeer {
                role: "responder".to_string(),
                address: "100.64.0.2/32".to_string(),
                public_key: SAMPLE_PUB_B.to_string(),
                ssh_port: 22,
                persistent_keepalive: 25,
                endpoint: None,
            },
        );
        peers.insert(
            "host-b".to_string(),
            WgPeer {
                role: "initiator".to_string(),
                address: "100.64.0.3/32".to_string(),
                public_key: SAMPLE_PUB_C.to_string(),
                ssh_port: 22,
                persistent_keepalive: 25,
                endpoint: None,
            },
        );
        WgTopology {
            connection_name: None,
            hub: "mesh-hub".to_string(),
            listen_port: 28518,
            mtu: 1280,
            peers,
        }
    }

    #[test]
    fn validates_wireguard_keys_derives_x25519_and_parses_cidr32() {
        assert!(is_valid_wg_key(SAMPLE_PRIV_A));
        assert!(is_valid_wg_key(SAMPLE_PUB_A));
        assert_eq!(
            derive_x25519_public_key_b64(SAMPLE_PRIV_A).unwrap(),
            SAMPLE_PUB_A
        );
        let rfc_priv: [u8; 32] = [
            0x77, 0x07, 0x6d, 0x0a, 0x73, 0x18, 0xa5, 0x7d, 0x3c, 0x16, 0xc1, 0x72, 0x51, 0xb2,
            0x66, 0x45, 0xdf, 0x4c, 0x2f, 0x87, 0xeb, 0xc0, 0x99, 0x2a, 0xb1, 0x77, 0xfb, 0xa5,
            0x1d, 0xb9, 0x2c, 0x2a,
        ];
        let rfc_pub: [u8; 32] = [
            0x85, 0x20, 0xf0, 0x09, 0x89, 0x30, 0xa7, 0x54, 0x74, 0x8b, 0x7d, 0xdc, 0xb4, 0x3e,
            0xf7, 0x5a, 0x0d, 0xbf, 0x3a, 0x0d, 0x26, 0x38, 0x1a, 0xf4, 0xeb, 0xa4, 0xa9, 0x8e,
            0xaa, 0x9b, 0x4e, 0x6a,
        ];
        assert_eq!(
            derive_x25519_public_key_b64(&encode_wg_key_bytes(&rfc_priv)).unwrap(),
            encode_wg_key_bytes(&rfc_pub)
        );
        assert!(!is_valid_wg_key("too-short"));
        assert!(!is_valid_wg_key(
            "DCOyqJI2iEt7S/jFHow2QvzQozaWxF6rlbr0fkiAnlJ="
        ));
        assert!(parse_ipv4_cidr32("100.64.0.1/32").is_ok());
        assert!(parse_ipv4_cidr32("100.64.0.1/24").is_err());
    }

    #[test]
    fn parses_sing_box_version_and_required_tags() {
        let ok_out = "sing-box version 1.14.3\n\nTags: with_gvisor,with_wireguard,with_quic\n";
        let (ver, wg, gv) = parse_sing_box_version_output(ok_out).unwrap();
        assert_eq!(ver, ((1, 14, 3), true));
        assert!(wg && gv);

        let old_out = "sing-box version 1.12.9\nTags: with_gvisor,with_wireguard\n";
        let ((ver_old, _), _, _) = parse_sing_box_version_output(old_out).unwrap();
        assert!(ver_old < MIN_SING_BOX_VERSION);
    }

    const REQUIRED_TAGS: &str = "with_wireguard,with_gvisor";

    #[test]
    fn finds_compatible_sing_box_after_incompatible_override() {
        let home = env::temp_dir().join(format!("wg-bins-{}", std::process::id()));
        let bin = home.join(".local/bin/sing-box");
        let old = home.join("old");
        fs::create_dir_all(bin.parent().unwrap()).unwrap();
        for (path, version) in [(&old, "1.13.9"), (&bin, "1.14.9")] {
            fs::write(
                path,
                format!("#!/bin/sh\necho 'sing-box version {version}'\necho 'Tags: {REQUIRED_TAGS}'\n"),
            ).unwrap();
            fs::set_permissions(path, fs::Permissions::from_mode(0o700)).unwrap();
        }
        assert_eq!(find_sing_box_with_paths(&home, Some(old), None), (Some(bin), None));
        fs::remove_dir_all(home).unwrap();
    }

    #[test]
    fn wg_init_preserves_authoritative_private_key_and_repairs_public_key() {
        let base = env::temp_dir().join(format!("dotfiles-wg-init-repair-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        let paths = WgPaths::from_home(&base);
        ensure_private_dir(&paths.data_dir).unwrap();
        write_atomic_private(&paths.private_key, &format!("{SAMPLE_PRIV_A}\n")).unwrap();
        let (pub_key, created) = generate_or_load_keypair(&paths).unwrap();
        assert!(!created);
        assert_eq!(pub_key, SAMPLE_PUB_A);
        assert_eq!(
            fs::read_to_string(&paths.public_key).unwrap().trim(),
            SAMPLE_PUB_A
        );
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn topology_supplies_connection_name_and_hub_role() {
        let mut topo = sample_topology();
        topo.connection_name = Some("Demo Mesh".into());
        let text = serialize_topology_toml(&topo);
        let legacy = text.lines().filter(|l| !l.starts_with("hub =")).collect::<Vec<_>>().join("\n");
        assert_eq!(parse_topology_toml(&legacy).unwrap(), topo);
        assert_eq!(connection_name(Some(&topo)), "Demo Mesh");
        assert!(parse_topology_toml(&text.replace("Demo Mesh", "bad'name")).is_err());
    }

    #[test]
    fn topology_roundtrip_and_legacy_port_keys_tolerated() {
        let topo = sample_topology();
        let text = serialize_topology_toml(&topo);
        let parsed = parse_topology_toml(&text).expect("roundtrip parses");
        assert_eq!(parsed, topo);

        // Existing encrypted topology.toml files from v0.8.0 include local_ssh_port keys.
        let with_legacy = text.replace(
            "mtu = 1280\n",
            "mtu = 1280\nlocal_ssh_port = 28022\nresponder_local_ssh_port = 28023\n",
        );
        assert_eq!(parse_topology_toml(&with_legacy).unwrap(), topo);

        let bad_cidr = text.replace("100.64.0.2/32", "100.64.0.2/24");
        assert!(parse_topology_toml(&bad_cidr).is_err());

        let outside_subnet = text.replace("100.64.0.2/32", "10.99.0.2/32");
        assert!(parse_topology_toml(&outside_subnet).is_err());

        let dup_ip = text.replace("100.64.0.3/32", "100.64.0.2/32");
        assert!(parse_topology_toml(&dup_ip).is_err());
    }

    #[test]
    fn builds_minimal_two_rule_subnet_hub_sing_box_config() {
        let topo = sample_topology();
        let hub = build_hub_sing_box_config("mesh-hub", &topo, SAMPLE_PRIV_A).unwrap();
        assert_eq!(hub["endpoints"][0]["system"], json!(false));
        assert_eq!(hub["endpoints"][0]["mtu"], json!(1280));
        assert_eq!(hub["endpoints"][0]["listen_port"], json!(28518));
        assert_eq!(hub["route"]["auto_detect_interface"], json!(false));

        let rules = hub["route"]["rules"].as_array().unwrap();
        assert_eq!(rules.len(), 3);
        // Rule 0: peer-to-peer all protocols (TCP + UDP, no port restriction)
        assert_eq!(rules[0]["inbound"], json!(["wg"]));
        assert_eq!(rules[0]["outbound"], json!("wg"));
        assert!(rules[0].get("network").is_none());
        assert!(rules[0].get("port").is_none());
        assert_eq!(
            rules[0]["source_ip_cidr"],
            json!(["100.64.0.2/32", "100.64.0.3/32"])
        );
        assert_eq!(
            rules[0]["ip_cidr"],
            json!(["100.64.0.2/32", "100.64.0.3/32"])
        );
        // Rule 1: peer-to-hub SSH loopback ingress only (100.64.0.1 rewritten to 127.0.0.1/32)
        assert_eq!(rules[1]["network"], json!("tcp"));
        assert_eq!(rules[1]["ip_cidr"], json!(["127.0.0.1/32"]));
        assert_eq!(rules[1]["port"], json!([22]));
        assert_eq!(rules[1]["outbound"], json!("direct"));
        assert_eq!(rules[1]["override_address"], json!("127.0.0.1"));
        // Rule 2: reject everything else
        assert_eq!(rules[2]["action"], json!("reject"));

        assert!(build_hub_sing_box_config("host-b", &topo, SAMPLE_PRIV_A).is_err());
    }

    #[test]
    fn off_keeps_the_profile_but_retirement_deletes_and_verifies_it_while_down() {
        let dir = env::temp_dir().join(format!("wg-retire-{}", std::process::id()));
        fs::create_dir(&dir).unwrap();
        let bin = dir.join("nmcli");
        fs::write(&bin, r#"#!/bin/sh
set -eu
cd "${0%/*}"
uuid=11111111-2222-3333-4444-555555555555
case "$*" in
    *"connection show id dotfiles-wg")
        [ ! -e offline ] || exit 8
        [ -e profile ] || exit 10
        printf 'connection.uuid:%s\nconnection.id:dotfiles-wg\nconnection.type:wireguard\nconnection.interface-name:wg0\nconnection.permissions:user:alice:\nipv4.addresses:100.64.0.3/24\n' "$uuid" ;;
    *"connection show id wg0") exit 10 ;;
    "connection down uuid $uuid") rm up ;;
    "connection delete uuid $uuid")
        [ ! -e up ] || exit 1
        [ -e sticky ] || rm profile ;;
    "-t -f UUID,TYPE connection show")
        [ ! -e profile ] || echo "$uuid:wireguard" ;;
    *) exit 2 ;;
esac
"#).unwrap();
        fs::set_permissions(&bin, fs::Permissions::from_mode(0o700)).unwrap();
        let nmcli = bin.to_str().unwrap();
        let profile = dir.join("profile");
        let up = dir.join("up");
        File::create(&profile).unwrap();
        File::create(&up).unwrap();
        down_nm_wg0(nmcli, DEFAULT_CONNECTION_NAME, "alice", || up.exists()).unwrap();
        assert!(!up.exists() && profile.exists());
        let retire = || retire_nm_wg0(nmcli, DEFAULT_CONNECTION_NAME, "alice");
        File::create(dir.join("offline")).unwrap();
        assert!(retire().unwrap_err().to_string().contains("exit 8"));
        fs::remove_file(dir.join("offline")).unwrap();
        assert!(retire_nm_wg0(nmcli, DEFAULT_CONNECTION_NAME, "bob").is_err());
        assert!(profile.exists());
        File::create(dir.join("sticky")).unwrap();
        assert!(retire().unwrap_err().to_string().contains("cannot confirm removal"));
        fs::remove_file(dir.join("sticky")).unwrap();
        retire().unwrap();
        assert!(!profile.exists());
        retire().unwrap();
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn retirement_leaves_unrelated_private_wg0_untouched() {
        let dir = env::temp_dir().join(format!("wg-private-{}", std::process::id()));
        fs::create_dir(&dir).unwrap();
        let bin = dir.join("nmcli");
        fs::write(&bin, r#"#!/bin/sh
cd "${0%/*}" || exit 1
case "$*" in
    *"connection show id dotfiles-wg") exit 10 ;;
    *"connection show id wg0")
        touch queried
        printf 'connection.uuid:private\nconnection.id:wg0\nconnection.type:wireguard\nconnection.interface-name:wg0\nconnection.permissions:user:alice:\nipv4.addresses:10.8.0.2/24\n' ;;
    "connection delete uuid private") touch deleted ;;
    "-t -f UUID,TYPE connection show") echo private:wireguard ;;
    "-g connection.interface-name connection show uuid private") echo wg0 ;;
    *) exit 2 ;;
esac
"#).unwrap();
        fs::set_permissions(&bin, fs::Permissions::from_mode(0o700)).unwrap();
        let retire = |id| retire_nm_wg0(bin.to_str().unwrap(), id, "alice").unwrap_err().to_string();
        assert!(retire(DEFAULT_CONNECTION_NAME).contains("cannot confirm wg0 retirement"));
        assert!(!dir.join("queried").exists());
        assert!(retire(WG_IFACE).contains("unrelated NetworkManager profile"));
        assert!(!dir.join("deleted").exists());
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn removes_only_regular_managed_wg_dropins() {
        let home = env::temp_dir().join(format!("wg-dropin-{}", std::process::id()));
        let paths = WgPaths::from_home(&home);
        let path = &paths.ssh_dropin;
        fs::create_dir(&home).unwrap();
        write_ssh_dropin_file(&paths, INITIATOR_HEADER).unwrap();
        for dir in [home.join(".ssh"), home.join(".ssh/config.d")] {
            assert_eq!(dir.metadata().unwrap().mode() & 0o777, 0o700);
        }
        assert!(remove_ssh_dropin(&paths).unwrap());
        let target = home.join("target");
        write_atomic_private(&target, INITIATOR_HEADER).unwrap();
        std::os::unix::fs::symlink(&target, path).unwrap();
        assert!(remove_ssh_dropin(&paths).is_err() && path.is_symlink() && target.exists());
        fs::remove_file(path).unwrap();
        write_atomic_private(path, "Host mine\n").unwrap();
        assert!(remove_ssh_dropin(&paths).is_err() && path.exists());
        for header in [INITIATOR_HEADER, RESPONDER_HEADER] {
            for header in [header.to_owned(), header.replace("network wg", "host wg")] {
                write_atomic_private(path, &format!("{header}Host peer\n")).unwrap();
                assert!(remove_ssh_dropin(&paths).unwrap() && !path.exists());
                assert!(!remove_ssh_dropin(&paths).unwrap());
            }
        }
        fs::remove_dir_all(home).unwrap();
    }

    #[test]
    fn formats_nm_wg_gvariant_and_streams_private_key_via_pipe() {
        let gv = format_nm_wg_gvariant(
            "Demo Mesh",
            "alice",
            Ipv4Addr::new(100, 64, 0, 3),
            1280,
            SAMPLE_PUB_A,
            "198.51.100.1:28518",
            25,
            None,
        )
        .unwrap();
        assert!(gv.contains("'id': <'Demo Mesh'>"));
        assert!(gv.contains("'interface-name': <'wg0'>"));
        assert!(gv.contains("'permissions': <['user:alice:']>"));
        assert!(gv.contains("'private-key-flags': <uint32 2>"));
        assert!(gv.contains("'allowed-ips': <['100.64.0.0/24']>"));
        assert!(gv.contains("'address': <'100.64.0.3'>"));
        assert!(gv.contains("'never-default': <true>"));
        assert!(!gv.contains("'uuid':"));

        let valid = "connection.uuid:11111111-2222-3333-4444-555555555555\nconnection.id:dotfiles-wg\nconnection.type:wireguard\nconnection.interface-name:wg0\nconnection.permissions:user:alice\nipv4.addresses:100.64.0.3/24\n";
        let validate = |out: &str| validate_nm_wg_profile(DEFAULT_CONNECTION_NAME, out, "alice");
        assert_eq!(validate(valid).unwrap(), "11111111-2222-3333-4444-555555555555");
        assert!(validate("").is_err());
        assert!(validate_nm_wg_profile(DEFAULT_CONNECTION_NAME, valid, "bob").is_err());
        assert!(validate(&valid.replace("dotfiles-wg", "wg0")).is_err());
        assert!(validate(&valid.replace("wg0", "wg1")).is_err());
        assert!(validate(&valid.replace("wireguard", "802-3-ethernet")).is_err());
        assert!(validate(&valid.replace("100.64.0.3/24", "10.8.0.2/24")).is_err());
        assert!(validate(&valid.replace("/24", "/32")).is_err());
        assert!(validate(&format!("{valid}{valid}")).unwrap_err().to_string().contains("ambiguous NetworkManager profile"));

        assert_eq!(format_udp_host_port("198.51.100.1", 28518), "198.51.100.1:28518");
        assert_eq!(format_udp_host_port("2001:db8::1", 28518), "[2001:db8::1]:28518");
        assert!(nm_permissions_owned_by("user:alice", "alice"));
        assert!(nm_permissions_owned_by("user:alice:", "alice"));
        assert!(!nm_permissions_owned_by("", "alice"));
        assert!(!nm_permissions_owned_by("user:bob", "alice"));
        assert!(!nm_permissions_owned_by("user:alice,user:bob", "alice"));

        let gv_upd = format_nm_wg_gvariant(
            "Demo Mesh",
            "alice",
            Ipv4Addr::new(100, 64, 0, 2),
            1280,
            SAMPLE_PUB_A,
            "198.51.100.1:28518",
            25,
            Some("11111111-2222-3333-4444-555555555555"),
        )
        .unwrap();
        assert!(gv_upd.contains("'uuid': <'11111111-2222-3333-4444-555555555555'>"));

        // Reject injection attempts.
        assert!(format_nm_wg_gvariant(
            "Demo Mesh",
            "alice'bad",
            Ipv4Addr::new(100, 64, 0, 3),
            1280,
            SAMPLE_PUB_A,
            "198.51.100.1:28518",
            25,
            None,
        )
        .is_err());

        // Verify activate_nm_wg0_with_bin streams private key via /dev/fd without argv/env leak.
        let tmp = env::temp_dir().join(format!("dotfiles-wg-nm-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(&tmp).unwrap();
        let fake_nmcli = tmp.join("fake-nmcli");
        let argv_file = tmp.join("argv.txt");
        let pipe_file = tmp.join("secret.txt");
        let script = format!(
            "#!/bin/sh\nset -eu\nprintf '%s\\n' \"$@\" > '{}'\nlast=\"\"\nfor a in \"$@\"; do last=\"$a\"; done\ncat \"$last\" > '{}'\n",
            argv_file.display(),
            pipe_file.display()
        );
        fs::write(&fake_nmcli, script).unwrap();
        fs::set_permissions(&fake_nmcli, fs::Permissions::from_mode(0o755)).unwrap();

        activate_nm_wg0_with_bin(
            &fake_nmcli,
            "11111111-2222-3333-4444-555555555555",
            SAMPLE_PRIV_A,
        )
        .unwrap();
        let argv_txt = fs::read_to_string(&argv_file).unwrap();
        let secret_txt = fs::read_to_string(&pipe_file).unwrap();
        assert!(!argv_txt.contains(SAMPLE_PRIV_A), "private key leaked in argv");
        assert!(argv_txt.contains("uuid\n11111111-2222-3333-4444-555555555555"));
        assert!(argv_txt.contains("/dev/fd/"));
        assert_eq!(secret_txt, format!("wireguard.private-key:{SAMPLE_PRIV_A}\n"));
        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn redacts_private_keys_from_logs() {
        let log = format!(
            "FATAL: bad config {{\"private_key\": \"{SAMPLE_PRIV_A}\"}}\nPrivateKey: {SAMPLE_PRIV_A}\nraw={SAMPLE_PRIV_A}\n"
        );
        let clean = redact_private_key(&log, Some(SAMPLE_PRIV_A));
        assert!(!clean.contains(SAMPLE_PRIV_A), "{clean}");
        assert!(clean.contains("[REDACTED]"), "{clean}");
    }

    #[test]
    fn underlay_skips_recovery_on_lan_or_passive_probe() {
        const CHILD: &str = "DOTFILES_TEST_UNDERLAY";
        if let Ok(mode) = env::var(CHILD) {
            let profiles = ["campus".to_string()];
            let direct = mode == "lan";
            assert_eq!(underlay::ready(&profiles), !direct);
            let mut probed = false;
            underlay::ensure(&profiles, "hub", |ep| {
                assert_eq!(ep, "192.0.2.1:22");
                probed = true;
                direct
            });
            assert!(probed);
            assert!(!home_dir().join("recovery").exists());
            return;
        }

        // Isolate environment changes and detect any attempt to load VPN configuration.
        let root = env::temp_dir().join(format!("wg-underlay-{}", std::process::id()));
        fs::create_dir(&root).unwrap();
        for (name, script) in [
            ("ssh", "test x$DOTFILES_PASSIVE_PROBE = x1 && test x$DOTFILES_VPN_AUTO = x0 && echo 'hostname 192.0.2.1'"),
            ("chezmoi", ": > \"$HOME/recovery\"; exit 1"),
        ] {
            let path = root.join(name);
            fs::write(&path, format!("#!/bin/sh\n{script}\n")).unwrap();
            fs::set_permissions(path, fs::Permissions::from_mode(0o700)).unwrap();
        }
        for mode in ["lan", "DOTFILES_PASSIVE_PROBE", "DOTFILES_VPN_AUTO"] {
            let mut child = Command::new(env::current_exe().unwrap());
            child.args(["--exact", std::thread::current().name().unwrap()])
                .env_clear().env("HOME", &root).env("PATH", &root)
                .env("DOTFILES_VPN_FORCE_TTY", "1").env(CHILD, mode);
            if mode != "lan" {
                child.env(mode, if mode == "DOTFILES_VPN_AUTO" { "0" } else { "1" });
            }
            assert!(child.status().unwrap().success());
        }
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn renders_l3_initiator_and_responder_ssh_dropins() {
        let lap = render_ssh_dropin(
            SshPeerTarget {
                alias: "host-a",
                ip: Ipv4Addr::new(100, 64, 0, 2),
                port: 22,
                user: Some("alice"),
            },
            SshPeerTarget {
                alias: "mesh-hub",
                ip: Ipv4Addr::new(100, 64, 0, 1),
                port: 2222,
                user: Some("alice"),
            },
        );
        assert!(lap.contains("Match host host-a,host-a-wg,host-a-bulk,mesh-hub-wg exec"));
        assert!(lap.contains("Host host-a host-a-wg\n"));
        assert!(lap.contains("HostName 100.64.0.2\n"));
        assert!(lap.contains("Host host-a-bulk\n"));
        assert!(lap.contains("Host mesh-hub-wg\n"));
        assert!(lap.contains("HostName 100.64.0.1\n    Port 2222\n"));
        assert!(!lap.contains("Port 28022"));

        let ws = render_responder_ssh_dropin(
            SshPeerTarget {
                alias: "host-b",
                ip: Ipv4Addr::new(100, 64, 0, 3),
                port: 2200,
                user: Some("alice"),
            },
            SshPeerTarget {
                alias: "mesh-hub",
                ip: Ipv4Addr::new(100, 64, 0, 1),
                port: 22,
                user: Some("alice"),
            },
        );
        assert!(ws.contains("Match host host-b,host-b-wg,host-b-bulk,mesh-hub-wg exec"));
        assert!(ws.contains("Host host-b host-b-wg\n"));
        assert!(ws.contains("HostName 100.64.0.3\n    Port 2200\n"));
        assert!(ws.contains("ConnectTimeout 4\n"));
        for dropin in [&lap, &ws] {
            assert!(dropin.contains("test x$DOTFILES_PASSIVE_PROBE != x1 && "));
        }
        assert!(ws.contains("Host host-b-bulk\n"));
        assert!(ws.contains("Host mesh-hub-wg\n"));
    }

    #[test]
    fn validates_openssh_pubkeys_and_deduplicates_authorized_keys() {
        let valid_a = "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIFlfi86D4DfnSSXQ3gARdiKei04GfjdNWGP3BiDyvVkd host-a-test";
        let valid_a_dup = "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIFlfi86D4DfnSSXQ3gARdiKei04GfjdNWGP3BiDyvVkd renamed";
        let injected = "command=\"/bin/sh\" ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIFlfi86D4DfnSSXQ3gARdiKei04GfjdNWGP3BiDyvVkd";
        assert!(is_valid_openssh_pubkey_line(valid_a).is_some());
        assert!(is_valid_openssh_pubkey_line(injected).is_none());

        let restricted = format!("from=\"10.0.0.1\",command=\"echo hi\" {valid_a}");
        assert!(extract_existing_pubkey_identity(&restricted).is_some());

        let base = env::temp_dir().join(format!("dotfiles-wg-ak-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(base.join(".ssh")).unwrap();
        let ak = base.join(".ssh/authorized_keys");
        fs::write(&ak, format!("{restricted}\n")).unwrap();
        fs::set_permissions(&ak, fs::Permissions::from_mode(0o644)).unwrap();

        let added_existing = ensure_authorized_keys_entries(
            &base,
            &[valid_a.to_string(), injected.to_string()],
        )
        .unwrap();
        assert_eq!(added_existing, 0);
        assert_eq!(fs::metadata(&ak).unwrap().permissions().mode() & 0o777, 0o600);

        let _ = fs::remove_file(&ak);
        assert_eq!(
            ensure_authorized_keys_entries(&base, &[valid_a.to_string(), injected.to_string()])
                .unwrap(),
            1
        );
        assert_eq!(
            ensure_authorized_keys_entries(&base, &[valid_a_dup.to_string()]).unwrap(),
            0
        );
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn detects_loose_wg_secret_permissions_under_canonical_path() {
        let base = env::temp_dir().join(format!("dotfiles-wg-perm-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        let wg_dir = base.join(".local/share/dotfiles/wg");
        fs::create_dir_all(&wg_dir).unwrap();
        fs::set_permissions(&wg_dir, fs::Permissions::from_mode(0o755)).unwrap();
        let pk = wg_dir.join("private.key");
        fs::write(&pk, format!("{SAMPLE_PRIV_A}\n")).unwrap();
        fs::set_permissions(&pk, fs::Permissions::from_mode(0o644)).unwrap();

        let issues = check_wg_secret_permissions(&base, false);
        assert_eq!(issues.len(), 2, "{issues:?}");

        fs::set_permissions(&wg_dir, fs::Permissions::from_mode(0o700)).unwrap();
        fs::set_permissions(&pk, fs::Permissions::from_mode(0o600)).unwrap();
        assert!(check_wg_secret_permissions(&base, false).is_empty());

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn doctor_evaluates_kernel_initiator_responder_and_hub() {
        let standby = WgStatusReport {
            machine: "host-b".to_string(),
            role: Some("initiator".to_string()),
            backend: "nm-wireguard".to_string(),
            state: "standby".to_string(),
            active: false,
            enabled: true,
            service_state: "standby".to_string(),
            unit_present: false,
            sing_box: None,
            key_present: true,
            topology_present: true,
            address: Some("100.64.0.3/32".to_string()),
            mtu: Some(1280),
            dropin_present: true,
            dropin_stale: false,
            route: Some("off-campus (vpn off)".to_string()),
            hub_reachable: Some(false),
            rtt_ms: None,
            linger: None,
            detail: None,
        };
        let doc_standby = evaluate_wg_doctor(&standby);
        assert_eq!(doc_standby.status, "ok");
        assert!(doc_standby.issues.is_empty());

        let responder_down = WgStatusReport {
            machine: "host-a".to_string(),
            role: Some("responder".to_string()),
            backend: "nm-wireguard".to_string(),
            state: "warn".to_string(),
            active: true,
            enabled: true,
            service_state: "active".to_string(),
            unit_present: true,
            sing_box: None,
            key_present: true,
            topology_present: true,
            address: Some("100.64.0.2/32".to_string()),
            mtu: Some(1280),
            dropin_present: false,
            dropin_stale: false,
            route: Some("campus LAN (eno1)".to_string()),
            hub_reachable: Some(false),
            rtt_ms: None,
            linger: Some("no".to_string()),
            detail: None,
        };
        let doc_resp = evaluate_wg_doctor(&responder_down);
        assert_eq!(doc_resp.status, "warn");
        assert!(doc_resp.issues.iter().any(|i| i.contains("Linger=no")));
        assert!(doc_resp.issues.iter().any(|i| i.contains("unreachable")));

        let responder_ok = WgStatusReport {
            machine: "host-a".to_string(),
            role: Some("responder".to_string()),
            backend: "nm-wireguard".to_string(),
            state: "on".to_string(),
            active: true,
            enabled: true,
            service_state: "active".to_string(),
            unit_present: true,
            sing_box: None,
            key_present: true,
            topology_present: true,
            address: Some("100.64.0.2/32".to_string()),
            mtu: Some(1280),
            dropin_present: true,
            dropin_stale: false,
            route: Some("campus LAN (eno1)".to_string()),
            hub_reachable: Some(true),
            rtt_ms: None,
            linger: Some("yes".to_string()),
            detail: None,
        };
        let doc_ok = evaluate_wg_doctor(&responder_ok);
        assert_eq!(doc_ok.status, "ok", "{:?}", doc_ok.issues);

        let standby_stale = WgStatusReport {
            dropin_stale: true,
            ..standby
        };
        let doc_stale = evaluate_wg_doctor(&standby_stale);
        assert_eq!(doc_stale.status, "warn");
        assert!(
            doc_stale
                .issues
                .iter()
                .any(|i| i.contains("10-dotfiles-wg.conf") && i.contains("dotfiles network wg on")),
            "{:?}",
            doc_stale.issues
        );
    }

    #[test]
    fn dropin_stale_detection_catches_legacy_cli_and_topology_drift() {
        let topo = sample_topology();
        let fresh_init = render_ssh_dropin(
            SshPeerTarget {
                alias: "host-a",
                ip: Ipv4Addr::new(100, 64, 0, 2),
                port: 22,
                user: Some("alice"),
            },
            SshPeerTarget {
                alias: "mesh-hub",
                ip: Ipv4Addr::new(100, 64, 0, 1),
                port: 22,
                user: Some("bob"),
            },
        );
        assert!(!is_ssh_dropin_stale(&fresh_init, "host-b", Some(&topo)));

        let fresh_init_no_user = render_ssh_dropin(
            SshPeerTarget {
                alias: "host-a",
                ip: Ipv4Addr::new(100, 64, 0, 2),
                port: 22,
                user: None,
            },
            SshPeerTarget {
                alias: "mesh-hub",
                ip: Ipv4Addr::new(100, 64, 0, 1),
                port: 22,
                user: None,
            },
        );
        assert!(!is_ssh_dropin_stale(
            &fresh_init_no_user,
            "host-b",
            Some(&topo)
        ));

        let legacy_init = fresh_init.replace("dotfiles network wg", "dotfiles host wg");
        assert!(is_ssh_dropin_stale(&legacy_init, "host-b", Some(&topo)));
        assert!(is_ssh_dropin_stale(&legacy_init, "host-b", None));
        assert!(!is_ssh_dropin_stale(&fresh_init, "host-b", None));

        let drifted_ip = fresh_init.replace("100.64.0.2", "100.64.0.99");
        assert!(is_ssh_dropin_stale(&drifted_ip, "host-b", Some(&topo)));

        let fresh_resp = render_responder_ssh_dropin(
            SshPeerTarget {
                alias: "host-b",
                ip: Ipv4Addr::new(100, 64, 0, 3),
                port: 22,
                user: Some("alice"),
            },
            SshPeerTarget {
                alias: "mesh-hub",
                ip: Ipv4Addr::new(100, 64, 0, 1),
                port: 22,
                user: Some("bob"),
            },
        );
        assert!(!is_ssh_dropin_stale(&fresh_resp, "host-a", Some(&topo)));
        let legacy_resp = fresh_resp.replace("dotfiles network wg", "dotfiles host wg");
        assert!(is_ssh_dropin_stale(
            &legacy_resp,
            "host-a",
            Some(&topo)
        ));
    }

    #[test]
    fn refresh_ssh_updates_existing_dropin_and_is_noop_when_absent() {
        let base = env::temp_dir().join(format!("dotfiles-wg-refresh-ssh-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(&base).unwrap();
        let paths = WgPaths::from_home(&base);
        let topo = sample_topology();
        fs::create_dir_all(&paths.config_dir).unwrap();
        fs::write(&paths.topology, serialize_topology_toml(&topo)).unwrap();

        // 1. Absent drop-in -> silent no-op; never creates drop-in or enabled_file.
        assert!(!refresh_ssh_inner(&paths, "host-b").unwrap());
        assert!(!paths.ssh_dropin.exists());
        assert!(!paths.enabled_file.exists());

        // 2. Existing stale initiator drop-in -> rewritten cleanly without touching enabled_file.
        fs::create_dir_all(paths.ssh_dropin.parent().unwrap()).unwrap();
        fs::write(
            &paths.ssh_dropin,
            "# stale\nMatch host host-a exec \"dotfiles host wg ensure\"\nHost host-a\n    HostName 100.64.0.99\n",
        )
        .unwrap();
        assert!(refresh_ssh_inner(&paths, "host-b").unwrap());
        let updated_init = fs::read_to_string(&paths.ssh_dropin).unwrap();
        assert!(!is_ssh_dropin_stale(&updated_init, "host-b", Some(&topo)));
        assert!(updated_init.contains("HostName 100.64.0.2"));
        assert!(!paths.enabled_file.exists(), "refresh-ssh must never touch enabled_file");

        // 3. Existing stale responder drop-in -> rewritten cleanly without touching enabled_file.
        fs::write(&paths.ssh_dropin, "# stale responder\n").unwrap();
        assert!(refresh_ssh_inner(&paths, "host-a").unwrap());
        let updated_resp = fs::read_to_string(&paths.ssh_dropin).unwrap();
        assert!(!is_ssh_dropin_stale(&updated_resp, "host-a", Some(&topo)));
        assert!(updated_resp.contains("HostName 100.64.0.3"));
        assert!(!paths.enabled_file.exists());

        // 4. Hub role -> no-op even when file exists.
        fs::write(&paths.ssh_dropin, "# keep-hub-noop\n").unwrap();
        assert!(!refresh_ssh_inner(&paths, "mesh-hub").unwrap());
        assert_eq!(
            fs::read_to_string(&paths.ssh_dropin).unwrap(),
            "# keep-hub-noop\n"
        );
        assert!(!paths.enabled_file.exists());

        let _ = fs::remove_dir_all(&base);
    }
}
