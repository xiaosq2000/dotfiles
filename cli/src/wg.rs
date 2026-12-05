use crate::doctor::{
    home_dir, load_chezmoi_data, run_capture, which, xdg_state_home,
};
use crate::model::WgDoctorCheck;
use crate::ui::Ui;
use crate::vpn;
use anyhow::{Context, Result, anyhow, bail};
use clap::Subcommand;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};
use std::env;
use std::fs::{self, File, OpenOptions};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{Ipv4Addr, SocketAddr, TcpStream, UdpSocket};
use std::os::fd::AsRawFd;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

pub const WG_UNIT: &str = "wg.service";
pub const DEFAULT_HUB: &str = "imrl";
pub const DEFAULT_RESPONDER: &str = "workstation";
pub const DEFAULT_LISTEN_PORT: u16 = 28518;
pub const DEFAULT_MTU: u16 = 1280;
pub const DEFAULT_LOCAL_SSH_PORT: u16 = 28022;
pub const DEFAULT_RESPONDER_LOCAL_SSH_PORT: u16 = 28023;
pub const DEFAULT_PERSISTENT_KEEPALIVE: u16 = 25;

const MIN_SING_BOX_VERSION: (u32, u32, u32) = (1, 14, 0);
const DPD_PROBE_INTERVAL: Duration = Duration::from_secs(10);
const ROUTE_CHECK_INTERVAL: Duration = Duration::from_secs(5);
const ENSURE_FRESH_SECS: u64 = 15;
const CAMPUS_PROBE_TIMEOUT: Duration = Duration::from_millis(350);
const WG_BANNER_TIMEOUT: Duration = Duration::from_millis(1200);
const LISTENER_READY_TIMEOUT: Duration = Duration::from_secs(3);
const SSH_VERIFY_TIMEOUT: Duration = Duration::from_secs(12);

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
            return Err(std::io::Error::last_os_error())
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
            let err = std::io::Error::last_os_error();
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
    /// Show userspace WireGuard mesh status, route, and live RTT probe (default)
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
    /// Collect public keys from mesh peers over SSH, encrypt topology.toml, and enable remote units
    Bootstrap {
        /// Hub host alias (default: imrl)
        #[arg(long)]
        hub: Option<String>,
        /// Responder host alias (default: workstation)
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
    /// Run supervised sing-box WireGuard endpoint in the foreground (invoked by wg.service)
    Run,
    /// Enable and start wg.service (and install laptop SSH drop-in once listener is ready)
    On,
    /// Remove laptop SSH drop-in immediately, then stop and disable wg.service
    Off,
    /// Toggle wg.service on or off
    Toggle,
    /// Restart wg.service and refresh laptop SSH drop-in once listener is ready
    Restart,
    /// Promote laptop default `workstation` and `workstation-bulk` aliases onto WireGuard
    Promote {
        /// Skip dual-path SSH identity and known_hosts verification
        #[arg(long)]
        force: bool,
    },
    /// Demote laptop SSH drop-in back to canary mode (`workstation-wg` only)
    Demote,
    /// Internal SSH Match exec helper: ensure campus VPN and fresh wg.service socket binding
    #[command(hide = true)]
    Ensure,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WgPeer {
    pub role: String,
    pub address: String,
    pub public_key: String,
    #[serde(default = "default_ssh_port")]
    pub ssh_port: u16,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_ssh_port: Option<u16>,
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

    pub fn effective_target_ssh_port(&self) -> u16 {
        self.target_ssh_port.unwrap_or(self.ssh_port)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WgTopology {
    pub hub: String,
    pub listen_port: u16,
    pub mtu: u16,
    pub local_ssh_port: u16,
    #[serde(default = "default_responder_local_ssh_port")]
    pub responder_local_ssh_port: u16,
    pub peers: BTreeMap<String, WgPeer>,
}

fn default_responder_local_ssh_port() -> u16 {
    DEFAULT_RESPONDER_LOCAL_SSH_PORT
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct WgRuntimeState {
    #[serde(default)]
    active_route_sig: String,
    #[serde(default)]
    uses_lan: bool,
    #[serde(default)]
    hub_endpoint: String,
    #[serde(default)]
    local_ssh_port: u16,
    #[serde(default)]
    verified_epoch: u64,
    #[serde(default)]
    pid: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct WgStatusReport {
    pub machine: String,
    pub role: Option<String>,
    pub state: String,
    pub active: bool,
    pub enabled: bool,
    pub service_state: String,
    pub unit_present: bool,
    pub sing_box: Option<String>,
    pub key_present: bool,
    pub topology_present: bool,
    pub address: Option<String>,
    pub mtu: Option<u16>,
    pub local_ssh_port: Option<u16>,
    pub mode: Option<String>,
    pub dropin_present: bool,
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
    /// Codex `key-guard` / `run_before_05-masked-dirs.sh.tmpl` masks.
    data_dir: PathBuf,
    state_dir: PathBuf,
    /// Canonical `~/.config/dotfiles/wireguard` matching chezmoi's deployed path.
    config_dir: PathBuf,
    private_key: PathBuf,
    public_key: PathBuf,
    runtime_config: PathBuf,
    mode_file: PathBuf,
    runtime_state: PathBuf,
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
            mode_file: state_dir.join("mode"),
            runtime_state: state_dir.join("runtime.json"),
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

fn now_epoch() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn current_machine_and_vpns() -> (String, Vec<String>) {
    if let Ok(override_m) = env::var("DOTFILES_MACHINE") {
        let trimmed = override_m.trim().to_string();
        if !trimmed.is_empty() {
            let vpns = load_chezmoi_data()
                .ok()
                .and_then(|d| d.machines.get(&trimmed).map(|m| m.vpns.clone()))
                .unwrap_or_default();
            return (trimmed, vpns);
        }
    }
    load_chezmoi_data()
        .ok()
        .map(|d| {
            let vpns = d
                .machines
                .get(&d.machine)
                .map(|m| m.vpns.clone())
                .unwrap_or_default();
            (d.machine, vpns)
        })
        .unwrap_or_default()
}

fn parse_sing_box_version_output(output: &str) -> Result<((u32, u32, u32), bool, bool)> {
    let mut version: Option<(u32, u32, u32)> = None;
    let mut has_wg = false;
    let mut has_gvisor = false;
    for line in output.lines() {
        let trimmed = line.trim();
        if let Some(rest) = trimmed.strip_prefix("sing-box version ") {
            let ver_token = rest.split_whitespace().next().unwrap_or("");
            let core = ver_token
                .trim_start_matches('v')
                .split(['-', '+'])
                .next()
                .unwrap_or("");
            let nums: Vec<u32> = core
                .split('.')
                .filter_map(|p| p.parse::<u32>().ok())
                .collect();
            if nums.len() >= 2 {
                version = Some((nums[0], nums[1], nums.get(2).copied().unwrap_or(0)));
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

fn verify_sing_box_binary(bin: &Path) -> Result<()> {
    let out = Command::new(bin)
        .arg("version")
        .stdin(Stdio::null())
        .output()
        .with_context(|| format!("run {} version", bin.display()))?;
    if !out.status.success() {
        bail!("{} version exited non-zero", bin.display());
    }
    let text = format!(
        "{}\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let (ver, has_wg, has_gvisor) = parse_sing_box_version_output(&text)?;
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
    Ok(())
}

/// Locate a compatible `sing-box` 1.14+ (`with_wireguard`, `with_gvisor`) binary.
/// Returns `(compatible_path, optional_diagnostic_if_only_incompatible_found)`.
pub fn find_sing_box_checked(home: &Path) -> (Option<PathBuf>, Option<String>) {
    let mut candidates = Vec::new();
    if let Ok(override_bin) = env::var("DOTFILES_SING_BOX_BIN") {
        let p = PathBuf::from(override_bin);
        if is_executable_file(&p) {
            candidates.push(p);
        }
    }
    for p in [
        home.join(".local/opt/dotfiles/bin/sing-box"),
        home.join(".local/share/sbc/bin/sing-box"),
        home.join(".local/share/mise/shims/sing-box"),
        home.join(".pixi/bin/sing-box"),
        home.join(".local/bin/sing-box"),
    ] {
        if is_executable_file(&p) && !candidates.contains(&p) {
            candidates.push(p);
        }
    }
    if let Some(p) = which("sing-box")
        && !candidates.contains(&p)
    {
        candidates.push(p);
    }

    let mut first_incompat: Option<String> = None;
    for cand in candidates {
        match verify_sing_box_binary(&cand) {
            Ok(()) => return (Some(cand), None),
            Err(err) => {
                if first_incompat.is_none() {
                    first_incompat = Some(err.to_string());
                }
            }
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
    fs::create_dir_all(dir).with_context(|| format!("create {}", dir.display()))?;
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
    let mut hub = DEFAULT_HUB.to_string();
    let mut listen_port = DEFAULT_LISTEN_PORT;
    let mut mtu = DEFAULT_MTU;
    let mut local_ssh_port = DEFAULT_LOCAL_SSH_PORT;
    let mut responder_local_ssh_port = DEFAULT_RESPONDER_LOCAL_SSH_PORT;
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
                "hub" => hub = parse_toml_string(val, lineno)?,
                "listen_port" => listen_port = parse_toml_u16(val, lineno, "listen_port")?,
                "mtu" => mtu = parse_toml_u16(val, lineno, "mtu")?,
                "local_ssh_port" => {
                    local_ssh_port = parse_toml_u16(val, lineno, "local_ssh_port")?
                }
                "responder_local_ssh_port" => {
                    responder_local_ssh_port =
                        parse_toml_u16(val, lineno, "responder_local_ssh_port")?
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
        let mut target_ssh_port = None;
        let mut persistent_keepalive = DEFAULT_PERSISTENT_KEEPALIVE;
        let mut endpoint = None;

        for (k, (lineno, v)) in fields {
            match k.as_str() {
                "role" => role = Some(parse_toml_string(&v, lineno)?),
                "address" => address = Some(parse_toml_string(&v, lineno)?),
                "public_key" => public_key = Some(parse_toml_string(&v, lineno)?),
                "ssh_port" => ssh_port = parse_toml_u16(&v, lineno, "ssh_port")?,
                "target_ssh_port" => {
                    target_ssh_port = Some(parse_toml_u16(&v, lineno, "target_ssh_port")?)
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
                target_ssh_port,
                persistent_keepalive,
                endpoint,
            },
        );
    }

    let topo = WgTopology {
        hub,
        listen_port,
        mtu,
        local_ssh_port,
        responder_local_ssh_port,
        peers,
    };
    validate_topology(&topo)?;
    Ok(topo)
}

pub fn validate_topology(topo: &WgTopology) -> Result<()> {
    if topo.listen_port == 0 {
        bail!("topology listen_port must be > 0");
    }
    if topo.local_ssh_port == 0 {
        bail!("topology local_ssh_port must be > 0");
    }
    if topo.responder_local_ssh_port == 0 {
        bail!("topology responder_local_ssh_port must be > 0");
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
    out.push_str("# Userspace WireGuard mesh topology (encrypted at rest via chezmoi age).\n");
    out.push_str("# Campus UDP hub endpoint is resolved dynamically via `DOTFILES_VPN_AUTO=0 ssh -G <hub>`.\n\n");
    out.push_str(&format!("hub = \"{}\"\n", topo.hub));
    out.push_str(&format!("listen_port = {}\n", topo.listen_port));
    out.push_str(&format!("mtu = {}\n", topo.mtu));
    out.push_str(&format!("local_ssh_port = {}\n", topo.local_ssh_port));
    if topo.responder_local_ssh_port != DEFAULT_RESPONDER_LOCAL_SSH_PORT {
        out.push_str(&format!(
            "responder_local_ssh_port = {}\n",
            topo.responder_local_ssh_port
        ));
    }
    for (name, peer) in &topo.peers {
        out.push_str(&format!("\n[peers.{name}]\n"));
        out.push_str(&format!("role = \"{}\"\n", peer.role));
        out.push_str(&format!("address = \"{}\"\n", peer.address));
        out.push_str(&format!("public_key = \"{}\"\n", peer.public_key.trim()));
        if peer.role == "responder" {
            out.push_str(&format!("ssh_port = {}\n", peer.ssh_port));
            if let Some(target_port) = peer.target_ssh_port {
                out.push_str(&format!("target_ssh_port = {target_port}\n"));
            }
            out.push_str(&format!(
                "persistent_keepalive = {}\n",
                peer.persistent_keepalive
            ));
        } else if peer.role == "initiator" {
            if peer.ssh_port != 22 {
                out.push_str(&format!("ssh_port = {}\n", peer.ssh_port));
            }
            if let Some(target_port) = peer.target_ssh_port {
                out.push_str(&format!("target_ssh_port = {target_port}\n"));
            }
            if peer.persistent_keepalive != DEFAULT_PERSISTENT_KEEPALIVE {
                out.push_str(&format!(
                    "persistent_keepalive = {}\n",
                    peer.persistent_keepalive
                ));
            }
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
    let ssh_ep = vpn::resolve_ssh_campus_endpoint_pub(&topo.hub).ok_or_else(|| {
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

fn allocate_loopback_port() -> Result<u16> {
    let sock = UdpSocket::bind("127.0.0.1:0").context("allocate loopback DPD probe UDP port")?;
    Ok(sock.local_addr()?.port())
}

/// Build an empirically verified sing-box 1.14+ JSON config for `machine`.
/// Returns `(config_json, optional_dpd_probe_port, optional_hub_host)`.
pub fn build_sing_box_config(
    machine: &str,
    topo: &WgTopology,
    private_key: &str,
    hub_endpoint_override: Option<(String, u16)>,
    dpd_probe_port: Option<u16>,
    initiator_keepalive_active: bool,
) -> Result<(Value, Option<u16>, Option<String>)> {
    validate_topology(topo)?;
    if !is_valid_wg_key(private_key) {
        bail!("invalid WireGuard private key");
    }
    let self_peer = topo
        .peers
        .get(machine)
        .ok_or_else(|| anyhow!("machine {machine:?} is not listed in topology.toml"))?;
    let hub_peer = topo
        .peers
        .get(&topo.hub)
        .ok_or_else(|| anyhow!("hub peer {:?} missing", topo.hub))?;

    let responders: Vec<(&String, &WgPeer)> = topo
        .peers
        .iter()
        .filter(|(_, p)| p.role == "responder")
        .collect();
    let initiators: Vec<(&String, &WgPeer)> = topo
        .peers
        .iter()
        .filter(|(_, p)| p.role == "initiator")
        .collect();

    match self_peer.role.as_str() {
        "hub" => {
            let peers_json: Vec<Value> = topo
                .peers
                .iter()
                .filter(|(name, _)| name.as_str() != machine)
                .map(|(_, p)| {
                    json!({
                        "public_key": p.public_key.trim(),
                        "allowed_ips": [p.address],
                    })
                })
                .collect();

            let initiator_cidrs: Vec<String> =
                initiators.iter().map(|(_, p)| p.address.clone()).collect();
            let responder_cidrs: Vec<String> =
                responders.iter().map(|(_, p)| p.address.clone()).collect();
            let mut rules: Vec<Value> = Vec::new();
            if !initiator_cidrs.is_empty() {
                for (_, resp) in &responders {
                    rules.push(json!({
                        "inbound": ["wg"],
                        "network": ["tcp"],
                        "source_ip_cidr": initiator_cidrs,
                        "ip_cidr": [resp.address],
                        "port": [resp.ssh_port],
                        "action": "route",
                        "outbound": "wg",
                    }));
                }
            }
            if !responder_cidrs.is_empty() {
                for (_, init) in &initiators {
                    rules.push(json!({
                        "inbound": ["wg"],
                        "network": ["tcp"],
                        "source_ip_cidr": responder_cidrs,
                        "ip_cidr": [init.address],
                        "port": [init.ssh_port],
                        "action": "route",
                        "outbound": "wg",
                    }));
                }
            }
            rules.push(json!({
                "inbound": ["wg"],
                "action": "reject",
            }));

            let cfg = json!({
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
            });
            Ok((cfg, None, None))
        }
        "responder" => {
            let (hub_host, hub_port) = match hub_endpoint_override {
                Some(ep) => ep,
                None => resolve_hub_udp_endpoint(topo)?,
            };
            let probe_port = match dpd_probe_port {
                Some(p) => p,
                None => allocate_loopback_port()?,
            };
            let hub_ip = hub_peer.ipv4()?.to_string();
            let target_port = self_peer.effective_target_ssh_port();

            let mut allowed_ips = vec![hub_peer.address.clone()];
            for (_, init) in &initiators {
                if !allowed_ips.contains(&init.address) {
                    allowed_ips.push(init.address.clone());
                }
            }

            let mut inbounds = vec![json!({
                "type": "direct",
                "tag": "dpd-probe",
                "listen": "127.0.0.1",
                "listen_port": probe_port,
                "network": "udp",
                "override_address": hub_ip,
                "override_port": 9,
            })];
            let mut rules = vec![json!({
                "inbound": ["dpd-probe"],
                "network": ["udp"],
                "ip_cidr": [hub_peer.address],
                "port": [9],
                "action": "route",
                "outbound": "wg",
            })];

            if let Some(init_name) = primary_initiator_name(topo)
                && let Some(init_peer) = topo.peers.get(&init_name)
            {
                let init_ip = init_peer.ipv4()?.to_string();
                inbounds.push(json!({
                    "type": "direct",
                    "tag": "ssh-in",
                    "listen": "127.0.0.1",
                    "listen_port": topo.responder_local_ssh_port,
                    "network": "tcp",
                    "override_address": init_ip,
                    "override_port": init_peer.ssh_port,
                }));
                rules.push(json!({
                    "inbound": ["ssh-in"],
                    "network": ["tcp"],
                    "ip_cidr": [init_peer.address],
                    "port": [init_peer.ssh_port],
                    "action": "route",
                    "outbound": "wg",
                }));
            }

            // NOTE: sing-box 1.14+ endpoint/wireguard rewrites packets destined to
            // the endpoint's own /32 address into 127.0.0.1 before route.rules run.
            rules.push(json!({
                "inbound": ["wg"],
                "network": ["tcp"],
                "source_ip_cidr": [hub_peer.address],
                "ip_cidr": ["127.0.0.1/32"],
                "port": [self_peer.ssh_port],
                "action": "route",
                "outbound": "direct",
                "override_address": "127.0.0.1",
                "override_port": target_port,
            }));
            rules.push(json!({
                "action": "reject",
            }));

            let cfg = json!({
                "log": { "level": "warn" },
                "inbounds": inbounds,
                "endpoints": [{
                    "type": "wireguard",
                    "tag": "wg",
                    "system": false,
                    "mtu": topo.mtu,
                    "address": [self_peer.address],
                    "private_key": private_key.trim(),
                    "peers": [{
                        "address": hub_host,
                        "port": hub_port,
                        "public_key": hub_peer.public_key.trim(),
                        "allowed_ips": allowed_ips,
                        "persistent_keepalive_interval": self_peer.persistent_keepalive,
                    }],
                }],
                "outbounds": [
                    { "type": "direct", "tag": "direct" }
                ],
                "route": {
                    "auto_detect_interface": false,
                    "final": "direct",
                    "rules": rules,
                },
            });
            Ok((cfg, Some(probe_port), Some(hub_host)))
        }
        "initiator" => {
            let (hub_host, hub_port) = match hub_endpoint_override {
                Some(ep) => ep,
                None => resolve_hub_udp_endpoint(topo)?,
            };
            let (_, resp) = responders
                .first()
                .ok_or_else(|| anyhow!("no responder peer found in topology.toml"))?;
            let resp_ip = resp.ipv4()?.to_string();
            let hub_ip = hub_peer.ipv4()?.to_string();
            // Default laptop loopback destination strictly to 22 (managed loopback sshd)
            // independent of mesh-facing `ssh_port`, unless explicitly overridden for tests.
            let target_port = self_peer.target_ssh_port.unwrap_or(22);

            let mut allowed_ips = vec![hub_peer.address.clone()];
            for (_, r) in &responders {
                if !allowed_ips.contains(&r.address) {
                    allowed_ips.push(r.address.clone());
                }
            }

            let mut inbounds = Vec::new();
            let mut rules = Vec::new();
            let active_dpd_port = if initiator_keepalive_active {
                let probe_port = match dpd_probe_port {
                    Some(p) => p,
                    None => allocate_loopback_port()?,
                };
                inbounds.push(json!({
                    "type": "direct",
                    "tag": "dpd-probe",
                    "listen": "127.0.0.1",
                    "listen_port": probe_port,
                    "network": "udp",
                    "override_address": hub_ip,
                    "override_port": 9,
                }));
                rules.push(json!({
                    "inbound": ["dpd-probe"],
                    "network": ["udp"],
                    "ip_cidr": [hub_peer.address],
                    "port": [9],
                    "action": "route",
                    "outbound": "wg",
                }));
                Some(probe_port)
            } else {
                None
            };

            inbounds.push(json!({
                "type": "direct",
                "tag": "ssh-in",
                "listen": "127.0.0.1",
                "listen_port": topo.local_ssh_port,
                "network": "tcp",
                "override_address": resp_ip,
                "override_port": resp.ssh_port,
            }));
            rules.push(json!({
                "inbound": ["ssh-in"],
                "network": ["tcp"],
                "ip_cidr": [resp.address],
                "port": [resp.ssh_port],
                "action": "route",
                "outbound": "wg",
            }));
            // Accept bidirectional SSH from responder via hub into laptop's loopback sshd.
            rules.push(json!({
                "inbound": ["wg"],
                "network": ["tcp"],
                "source_ip_cidr": [hub_peer.address],
                "ip_cidr": ["127.0.0.1/32"],
                "port": [self_peer.ssh_port],
                "action": "route",
                "outbound": "direct",
                "override_address": "127.0.0.1",
                "override_port": target_port,
            }));
            rules.push(json!({
                "action": "reject",
            }));

            // When on campus LAN or vpn0, enable persistent keepalive + DPD so responder
            // can initiate SSH to laptop at any time; omit both off-campus for zero battery drain.
            let peer_obj = if initiator_keepalive_active {
                json!({
                    "address": hub_host,
                    "port": hub_port,
                    "public_key": hub_peer.public_key.trim(),
                    "allowed_ips": allowed_ips,
                    "persistent_keepalive_interval": self_peer.persistent_keepalive,
                })
            } else {
                json!({
                    "address": hub_host,
                    "port": hub_port,
                    "public_key": hub_peer.public_key.trim(),
                    "allowed_ips": allowed_ips,
                })
            };

            let cfg = json!({
                "log": { "level": "warn" },
                "inbounds": inbounds,
                "endpoints": [{
                    "type": "wireguard",
                    "tag": "wg",
                    "system": false,
                    "mtu": topo.mtu,
                    "address": [self_peer.address],
                    "private_key": private_key.trim(),
                    "peers": [peer_obj],
                }],
                "outbounds": [
                    { "type": "direct", "tag": "direct" }
                ],
                "route": {
                    "auto_detect_interface": false,
                    "final": "direct",
                    "rules": rules,
                },
            });
            Ok((cfg, active_dpd_port, Some(hub_host)))
        }
        other => bail!("unsupported WireGuard peer role {other:?}"),
    }
}

fn read_routing_mode(paths: &WgPaths) -> String {
    match fs::read_to_string(&paths.mode_file) {
        Ok(raw) if raw.trim() == "default" => "default".to_string(),
        _ => "canary".to_string(),
    }
}

fn write_routing_mode(paths: &WgPaths, mode: &str) -> Result<()> {
    ensure_private_dir(&paths.state_dir)?;
    write_atomic_private(&paths.mode_file, &format!("{mode}\n"))
}

fn read_runtime_state(paths: &WgPaths) -> WgRuntimeState {
    fs::read_to_string(&paths.runtime_state)
        .ok()
        .and_then(|s| serde_json::from_str::<WgRuntimeState>(&s).ok())
        .unwrap_or_default()
}

fn write_runtime_state(paths: &WgPaths, st: &WgRuntimeState) {
    if ensure_private_dir(&paths.state_dir).is_ok()
        && let Ok(text) = serde_json::to_string_pretty(st)
    {
        let _ = write_atomic_private(&paths.runtime_state, &format!("{text}\n"));
    }
}

fn resolve_ssh_user_for_host(alias: &str) -> Option<String> {
    if let Ok(override_user) = env::var("DOTFILES_WG_SSH_USER") {
        let trimmed = override_user.trim();
        if !trimmed.is_empty() && is_safe_ssh_token(trimmed) {
            return Some(trimmed.to_string());
        }
    }
    which("ssh")?;
    for candidate in [alias, &format!("{alias}-imrl")] {
        let out = Command::new("ssh")
            .args(["-G", candidate])
            .env("DOTFILES_VPN_AUTO", "0")
            .stdin(Stdio::null())
            .output()
            .ok()?;
        if !out.status.success() {
            continue;
        }
        let stdout = String::from_utf8_lossy(&out.stdout);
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

pub fn render_ssh_dropin(
    mode: &str,
    local_ssh_port: u16,
    responder: &str,
    ssh_user: Option<&str>,
) -> String {
    let wg_alias = format!("{responder}-wg");
    let bulk_alias = format!("{responder}-bulk");
    let user_line = ssh_user
        .filter(|u| is_safe_ssh_token(u))
        .map(|u| format!("    User {u}\n"))
        .unwrap_or_default();

    let match_hosts = if mode == "default" {
        format!("{wg_alias},{responder},{bulk_alias}")
    } else {
        wg_alias.clone()
    };

    let mut out = String::new();
    out.push_str(&format!(
        "# Managed by `dotfiles host wg` (mode: {mode}). Removed automatically on `wg off`.\n"
    ));
    out.push_str(&format!(
        "Match host {match_hosts} exec \"test x$DOTFILES_AGENT_JAIL != x1 && test x$DOTFILES_VPN_AUTO != x0 && PATH=$HOME/.local/share/mise/shims:$HOME/.local/opt/dotfiles/bin:$PATH dotfiles host wg ensure\"\n\n"
    ));

    if mode == "default" {
        out.push_str(&format!("Host {wg_alias} {responder}\n"));
    } else {
        out.push_str(&format!("Host {wg_alias}\n"));
    }
    out.push_str("    HostName 127.0.0.1\n");
    out.push_str(&format!("    Port {local_ssh_port}\n"));
    out.push_str(&user_line);
    out.push_str(&format!("    HostKeyAlias {responder}\n"));
    out.push_str("    ProxyJump none\n");

    if mode == "default" {
        out.push_str(&format!("\nHost {bulk_alias}\n"));
        out.push_str("    HostName 127.0.0.1\n");
        out.push_str(&format!("    Port {local_ssh_port}\n"));
        out.push_str(&user_line);
        out.push_str(&format!("    HostKeyAlias {responder}\n"));
        out.push_str("    ProxyJump none\n");
        out.push_str("    ControlMaster no\n");
        out.push_str("    ControlPath none\n");
    }
    out
}

pub fn render_responder_ssh_dropin(
    local_ssh_port: u16,
    initiator: &str,
    ssh_user: Option<&str>,
) -> String {
    let wg_alias = format!("{initiator}-wg");
    let bulk_alias = format!("{initiator}-bulk");
    let user_line = ssh_user
        .filter(|u| is_safe_ssh_token(u))
        .map(|u| format!("    User {u}\n"))
        .unwrap_or_default();

    let mut out = String::new();
    out.push_str(
        "# Managed by `dotfiles host wg` (role: responder). Removed automatically on `wg off`.\n",
    );
    out.push_str(&format!(
        "Match host {initiator},{wg_alias},{bulk_alias} exec \"test x$DOTFILES_AGENT_JAIL != x1 && test x$DOTFILES_VPN_AUTO != x0 && PATH=$HOME/.local/share/mise/shims:$HOME/.local/opt/dotfiles/bin:$PATH dotfiles host wg ensure\"\n\n"
    ));

    out.push_str(&format!("Host {initiator} {wg_alias}\n"));
    out.push_str("    HostName 127.0.0.1\n");
    out.push_str(&format!("    Port {local_ssh_port}\n"));
    out.push_str(&user_line);
    out.push_str(&format!("    HostKeyAlias {initiator}\n"));
    out.push_str("    ProxyJump none\n");
    out.push_str("    ConnectTimeout 4\n");

    out.push_str(&format!("\nHost {bulk_alias}\n"));
    out.push_str("    HostName 127.0.0.1\n");
    out.push_str(&format!("    Port {local_ssh_port}\n"));
    out.push_str(&user_line);
    out.push_str(&format!("    HostKeyAlias {initiator}\n"));
    out.push_str("    ProxyJump none\n");
    out.push_str("    ConnectTimeout 4\n");
    out.push_str("    ControlMaster no\n");
    out.push_str("    ControlPath none\n");
    out
}

fn write_responder_ssh_dropin(paths: &WgPaths, topo: &WgTopology, initiator: &str) -> Result<()> {
    let ssh_user = resolve_ssh_user_for_host(initiator);
    let content = render_responder_ssh_dropin(
        topo.responder_local_ssh_port,
        initiator,
        ssh_user.as_deref(),
    );
    let dropin_dir = paths
        .ssh_dropin
        .parent()
        .ok_or_else(|| anyhow!("missing ssh drop-in parent"))?;
    if !dropin_dir.exists() {
        fs::create_dir_all(dropin_dir)?;
        let _ = fs::set_permissions(dropin_dir, fs::Permissions::from_mode(0o700));
    }
    write_atomic_private(&paths.ssh_dropin, &content)
}

fn write_ssh_dropin(paths: &WgPaths, topo: &WgTopology, mode: &str) -> Result<()> {
    let responder = primary_responder_name(topo)?;
    let ssh_user = resolve_ssh_user_for_host(&responder);
    let content = render_ssh_dropin(mode, topo.local_ssh_port, &responder, ssh_user.as_deref());
    let dropin_dir = paths
        .ssh_dropin
        .parent()
        .ok_or_else(|| anyhow!("missing ssh drop-in parent"))?;
    if !dropin_dir.exists() {
        fs::create_dir_all(dropin_dir)?;
        let _ = fs::set_permissions(dropin_dir, fs::Permissions::from_mode(0o700));
    }
    write_atomic_private(&paths.ssh_dropin, &content)
}

fn remove_ssh_dropin(paths: &WgPaths) -> Result<()> {
    if paths.ssh_dropin.exists() || fs::symlink_metadata(&paths.ssh_dropin).is_ok() {
        fs::remove_file(&paths.ssh_dropin)
            .with_context(|| format!("remove {}", paths.ssh_dropin.display()))?;
    }
    Ok(())
}

fn primary_responder_name(topo: &WgTopology) -> Result<String> {
    if topo
        .peers
        .get(DEFAULT_RESPONDER)
        .is_some_and(|p| p.role == "responder")
    {
        return Ok(DEFAULT_RESPONDER.to_string());
    }
    topo.peers
        .iter()
        .find(|(_, p)| p.role == "responder")
        .map(|(name, _)| name.clone())
        .ok_or_else(|| anyhow!("no responder peer declared in topology.toml"))
}

fn primary_initiator_name(topo: &WgTopology) -> Option<String> {
    if topo
        .peers
        .get("laptop")
        .is_some_and(|p| p.role == "initiator")
    {
        return Some("laptop".to_string());
    }
    topo.peers
        .iter()
        .find(|(_, p)| p.role == "initiator")
        .map(|(name, _)| name.clone())
}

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

fn unit_service_state() -> (bool, bool, String) {
    if which("systemctl").is_none() {
        return (false, false, "unavailable".to_string());
    }
    let (_, out, _) = run_capture("systemctl", &["--user", "is-active", WG_UNIT]);
    let state = if out.is_empty() {
        "unknown".to_string()
    } else {
        out
    };
    let (en_rc, en_out, _) = run_capture("systemctl", &["--user", "is-enabled", WG_UNIT]);
    let enabled = en_rc == 0 && en_out == "enabled";
    (state == "active", enabled, state)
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

#[derive(Debug, Clone)]
struct RouteInfo {
    sig: String,
    dev: String,
    via: String,
    is_vpn: bool,
}

fn parse_arp_mac_for_gateway(arp_text: &str, gw_ip: &str, dev: &str) -> Option<String> {
    if gw_ip.is_empty() {
        return None;
    }
    for line in arp_text.lines().skip(1) {
        let cols: Vec<&str> = line.split_whitespace().collect();
        if cols.len() >= 6
            && cols[0] == gw_ip
            && cols[5] == dev
            && cols[3] != "00:00:00:00:00:00"
        {
            return Some(cols[3].to_ascii_lowercase());
        }
    }
    None
}

fn gateway_mac_for_route(ri: &RouteInfo) -> String {
    if ri.via.is_empty() {
        return String::new();
    }
    fs::read_to_string("/proc/net/arp")
        .ok()
        .and_then(|txt| parse_arp_mac_for_gateway(&txt, &ri.via, &ri.dev))
        .unwrap_or_default()
}

fn route_signature(host: &str) -> Option<RouteInfo> {
    which("ip")?;
    let host_only = host.rsplit_once(':').map(|(h, _)| h).unwrap_or(host);
    let (rc, out, _) = run_capture("ip", &["-4", "-o", "route", "get", host_only]);
    if rc != 0 || out.is_empty() {
        return None;
    }
    let tokens: Vec<&str> = out.split_whitespace().collect();
    let mut dev = String::new();
    let mut via = String::new();
    let mut src = String::new();
    for win in tokens.windows(2) {
        if win[0] == "dev" && dev.is_empty() {
            dev = win[1].to_string();
        } else if win[0] == "via" && via.is_empty() {
            via = win[1].to_string();
        } else if win[0] == "src" && src.is_empty() {
            src = win[1].to_string();
        }
    }
    if dev.is_empty() {
        return None;
    }
    let ifindex = fs::read_to_string(format!("/sys/class/net/{dev}/ifindex"))
        .map(|s| s.trim().to_string())
        .unwrap_or_default();
    let is_vpn = dev.starts_with("vpn")
        || dev.starts_with("tun")
        || dev.starts_with("tap")
        || dev.starts_with("ppp");
    let sig = format!("dev={dev} idx={ifindex} via={via} src={src}");
    Some(RouteInfo {
        sig,
        dev,
        via,
        is_vpn,
    })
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

fn probe_ssh_banner_rtt(port: u16, timeout: Duration) -> Option<u64> {
    let addr = SocketAddr::from(([127, 0, 0, 1], port));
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

fn local_port_listening(port: u16) -> bool {
    let addr = SocketAddr::from(([127, 0, 0, 1], port));
    TcpStream::connect_timeout(&addr, Duration::from_millis(120)).is_ok()
}

fn wait_for_wg_listener_ready(port: u16, timeout: Duration) -> bool {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        let (active, _, _) = unit_service_state();
        if active && local_port_listening(port) {
            return true;
        }
        thread::sleep(Duration::from_millis(75));
    }
    let (active, _, _) = unit_service_state();
    active && local_port_listening(port)
}

fn known_hosts_has_alias(home: &Path, alias: &str) -> bool {
    let kh = home.join(".ssh/known_hosts");
    if !kh.is_file() || which("ssh-keygen").is_none() {
        return false;
    }
    let kh_str = kh.to_string_lossy();
    let (rc, out, _) = run_capture("ssh-keygen", &["-F", alias, "-f", &kh_str]);
    rc == 0 && !out.is_empty()
}

fn ssh_verify_timeout() -> Duration {
    env::var("DOTFILES_WG_SSH_VERIFY_TIMEOUT_MS")
        .ok()
        .and_then(|v| v.parse::<u64>().ok())
        .filter(|&ms| ms >= 50)
        .map(Duration::from_millis)
        .unwrap_or(SSH_VERIFY_TIMEOUT)
}

fn verify_strict_ssh_alias(alias: &str) -> Result<()> {
    if which("ssh").is_none() {
        bail!("ssh binary not found");
    }
    let timeout = ssh_verify_timeout();
    let mut child = Command::new("ssh")
        .args([
            "-o",
            "BatchMode=yes",
            "-o",
            "ControlMaster=no",
            "-o",
            "ControlPath=none",
            "-o",
            "StrictHostKeyChecking=yes",
            "-o",
            "ConnectTimeout=5",
            "-o",
            "ServerAliveInterval=5",
            "-o",
            "ServerAliveCountMax=1",
            alias,
            "true",
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .process_group(0)
        .spawn()
        .with_context(|| format!("invoke ssh {alias}"))?;

    let stderr_handle = child.stderr.take().map(|mut pipe| {
        thread::spawn(move || {
            let mut buf = String::new();
            let _ = pipe.read_to_string(&mut buf);
            buf
        })
    });

    let deadline = Instant::now() + timeout;
    let status = loop {
        if let Some(st) = child.try_wait()? {
            break st;
        }
        if Instant::now() >= deadline {
            let pgid = child.id() as libc::pid_t;
            // SAFETY: `child` was spawned with `.process_group(0)`, so `-pgid` targets its process group.
            unsafe {
                libc::kill(-pgid, libc::SIGKILL);
            }
            let _ = child.wait();
            if let Some(handle) = stderr_handle {
                let _ = handle.join();
            }
            let dur_label = if timeout.as_millis() >= 1000 {
                format!("{}s", timeout.as_secs())
            } else {
                format!("{}ms", timeout.as_millis())
            };
            bail!("strict SSH check over {alias:?} timed out after {dur_label}");
        }
        thread::sleep(Duration::from_millis(40));
    };

    let err = stderr_handle
        .and_then(|h| h.join().ok())
        .unwrap_or_default()
        .trim()
        .to_string();
    if !status.success() {
        bail!("fresh strict SSH check over {alias:?} failed: {err}");
    }
    Ok(())
}

/// Atomic non-blocking restart hook invoked by `vpn.rs` when `vpn0` connects or reconnects.
pub fn try_restart_wg_if_active() {
    if which("systemctl").is_none() {
        return;
    }
    let _ = Command::new("systemctl")
        .args(["--user", "try-restart", "--no-block", WG_UNIT])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
}

/// Collect WireGuard mesh status.
/// When `live_probe == false` (TUI startup and `dotfiles host status`), performs
/// ZERO `ssh -G` invocations and ZERO network probes — reading only local state.
pub fn collect_wg(
    machine: &str,
    wg_enabled_on_machine: bool,
    vpns: &[String],
    live_probe: bool,
) -> Option<WgStatusReport> {
    let paths = WgPaths::from_env();
    let unit_present = paths.unit_file.is_file();
    if !wg_enabled_on_machine && !unit_present {
        return None;
    }

    let (sing_box_path, sing_box_err) = find_sing_box_checked(&paths.home);
    let sing_box = sing_box_path.map(|p| p.to_string_lossy().into_owned());
    let key_present = paths.private_key.is_file();
    let topology_present = paths.topology.is_file();
    let topo = load_topology(&paths).ok();
    let self_peer = topo.as_ref().and_then(|t| t.peers.get(machine));
    let role = self_peer.map(|p| p.role.clone());
    let address = self_peer.map(|p| p.address.clone());
    let mtu = topo.as_ref().map(|t| t.mtu);
    let local_ssh_port = topo.as_ref().and_then(|t| match role.as_deref() {
        Some("initiator") => Some(t.local_ssh_port),
        Some("responder") if primary_initiator_name(t).is_some() => Some(t.responder_local_ssh_port),
        _ => None,
    });

    let (active, enabled, service_state) = unit_service_state();
    let is_initiator = role.as_deref() == Some("initiator")
        || (role.is_none() && !vpns.is_empty());
    let mode = is_initiator.then(|| read_routing_mode(&paths));
    let dropin_present = paths.ssh_dropin.is_file();
    let linger = if matches!(role.as_deref(), Some("hub") | Some("responder")) {
        check_linger()
    } else {
        None
    };

    let has_vpn_profile = !vpns.is_empty();
    let campus_vpn_active = has_vpn_profile && vpn::has_active_campus_vpn(vpns);

    let mut route: Option<String> = None;
    let mut hub_reachable: Option<bool> = None;
    let mut rtt_ms: Option<u64> = None;
    let mut detail: Option<String> = sing_box_err;

    if is_initiator {
        if !live_probe {
            // Strictly zero `ssh -G` / zero network probe for fast TUI startup.
            let rt = read_runtime_state(&paths);
            if campus_vpn_active {
                route = Some("vpn0".to_string());
            } else if rt.uses_lan {
                route = Some("campus LAN".to_string());
            } else if has_vpn_profile {
                route = Some("standby (vpn off)".to_string());
            } else if !rt.active_route_sig.is_empty() && rt.active_route_sig != "none" {
                route = Some(rt.active_route_sig);
            }
        } else {
            let hub_alias = topo
                .as_ref()
                .map(|t| t.hub.as_str())
                .unwrap_or(DEFAULT_HUB);
            // Always resolve the SSH TCP endpoint separately from any WG UDP endpoint override.
            let campus_ssh_ep = vpn::resolve_ssh_campus_endpoint_pub(hub_alias);
            if campus_vpn_active {
                route = Some("vpn0".to_string());
            } else if let Some(ep) = &campus_ssh_ep {
                if let Some(ri) = route_signature(ep) {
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

            if active
                && let Some(port) = local_ssh_port
                && !matches!(route.as_deref(), Some("off-campus (vpn off)"))
            {
                if let Some(ms) = probe_ssh_banner_rtt(port, WG_BANNER_TIMEOUT) {
                    rtt_ms = Some(ms);
                    hub_reachable = Some(true);
                } else if let Some(ep) = &campus_ssh_ep {
                    let reach =
                        hub_reachable.unwrap_or_else(|| tcp_reachable(ep, CAMPUS_PROBE_TIMEOUT));
                    hub_reachable = Some(reach);
                    if reach {
                        detail.get_or_insert_with(|| {
                            "hub reachable, but end-to-end WG SSH probe to workstation timed out"
                                .to_string()
                        });
                    } else if campus_vpn_active
                        || route.as_deref().is_some_and(|r| r.starts_with("vpn"))
                    {
                        detail.get_or_insert_with(|| {
                            "hub campus endpoint unreachable over vpn0 (tunnel may be stalled — run `dotfiles host vpn on`, or `dotfiles host vpn off` if off-campus)"
                                .to_string()
                        });
                    } else {
                        detail.get_or_insert_with(|| "hub campus endpoint unreachable".to_string());
                    }
                }
            }
        }
    } else if role.as_deref() == Some("responder") {
        if !live_probe {
            let rt = read_runtime_state(&paths);
            if !rt.active_route_sig.is_empty() && rt.active_route_sig != "none" {
                route = Some("campus LAN".to_string());
            }
        } else if let Some(t) = &topo
            && let Some(ep) = vpn::resolve_ssh_campus_endpoint_pub(&t.hub)
        {
            if let Some(ri) = route_signature(&ep) {
                route = Some(format!("campus LAN ({})", ri.dev));
            }
            hub_reachable = Some(tcp_reachable(&ep, CAMPUS_PROBE_TIMEOUT));
            // Optional live RTT probe to initiator peer (e.g. laptop); timeout is normal
            // when laptop is asleep/off-campus and intentionally does NOT set `detail`.
            if active
                && hub_reachable != Some(false)
                && let Some(port) = local_ssh_port
                && let Some(ms) = probe_ssh_banner_rtt(port, Duration::from_millis(600))
            {
                rtt_ms = Some(ms);
            }
        }
    } else if role.as_deref() == Some("hub") {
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

    let state = if !topology_present || !key_present {
        if active || enabled {
            detail.get_or_insert_with(|| {
                if !key_present {
                    "private.key missing — run `dotfiles host wg init`".to_string()
                } else {
                    "topology.toml missing — run `dotfiles host wg bootstrap`".to_string()
                }
            });
            "warn".to_string()
        } else {
            "uninitialized".to_string()
        }
    } else if sing_box.is_none() {
        detail.get_or_insert_with(|| {
            "compatible sing-box 1.14+ (with_wireguard, with_gvisor) binary not found".to_string()
        });
        "warn".to_string()
    } else if active {
        if is_initiator
            && has_vpn_profile
            && !campus_vpn_active
            && matches!(
                route.as_deref(),
                Some("off-campus (vpn off)") | Some("standby (vpn off)")
            )
        {
            "standby".to_string()
        } else if detail.is_some()
            || (role.as_deref() == Some("responder") && hub_reachable == Some(false))
        {
            "warn".to_string()
        } else {
            "on".to_string()
        }
    } else if matches!(service_state.as_str(), "activating" | "reloading" | "failed") {
        "warn".to_string()
    } else {
        "off".to_string()
    };

    Some(WgStatusReport {
        machine: machine.to_string(),
        role,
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
        local_ssh_port,
        mode,
        dropin_present,
        route,
        hub_reachable,
        rtt_ms,
        linger,
        detail,
    })
}

/// Evaluate scene-aware `dotfiles doctor` WireGuard check.
/// Returns `None` on machines without `wg = true`.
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

    if report.sing_box.is_none() {
        issues.push(
            report.detail.clone().unwrap_or_else(|| {
                "compatible sing-box 1.14+ (with_wireguard, with_gvisor) binary not found"
                    .to_string()
            }),
        );
        status = "warn".to_string();
    }
    if !report.unit_present {
        issues.push("~/.config/systemd/user/wg.service missing (run `dotfiles sync`)".to_string());
        status = "warn".to_string();
    }
    if matches!(report.role.as_deref(), Some("hub") | Some("responder"))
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
    if report.role.as_deref() == Some("responder")
        && report.active
        && report.hub_reachable == Some(false)
    {
        issues.push("hub campus endpoint unreachable from responder".to_string());
        status = "warn".to_string();
    }
    if let Some(d) = &report.detail
        && !issues.contains(d)
    {
        issues.push(d.clone());
        status = "warn".to_string();
    } else if report.state == "warn" && issues.is_empty() {
        issues.push(format!("wg.service is {}", report.service_state));
        status = "warn".to_string();
    }
    if report.role.as_deref() == Some("initiator") && report.active && !report.dropin_present {
        issues.push(
            "wg.service active on initiator without ~/.ssh/config.d/10-dotfiles-wg.conf (run `dotfiles host wg on`)"
                .to_string(),
        );
        status = "warn".to_string();
    }
    if report.role.as_deref() == Some("responder")
        && report.active
        && report.local_ssh_port.is_some()
        && !report.dropin_present
    {
        issues.push(
            "wg.service active on responder without ~/.ssh/config.d/10-dotfiles-wg.conf (run `dotfiles host wg restart`)"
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
        WgAction::Off => cmd_off(),
        WgAction::Toggle => cmd_toggle(),
        WgAction::Restart => cmd_restart(),
        WgAction::Promote { force } => cmd_promote(force),
        WgAction::Demote => cmd_demote(),
        WgAction::Ensure => cmd_ensure(),
    }
}

fn cmd_status(json_out: bool) -> Result<i32> {
    let (machine, vpns) = current_machine_and_vpns();
    let wg_declared = load_chezmoi_data()
        .ok()
        .and_then(|d| d.machines.get(&machine).map(|m| m.wg))
        .unwrap_or(true);
    let report = collect_wg(&machine, wg_declared, &vpns, true).unwrap_or_else(|| {
        let (sb, sb_err) = find_sing_box_checked(&home_dir());
        WgStatusReport {
            machine: machine.clone(),
            role: None,
            state: "off".to_string(),
            active: false,
            enabled: false,
            service_state: "inactive".to_string(),
            unit_present: false,
            sing_box: sb.map(|p| p.to_string_lossy().into_owned()),
            key_present: false,
            topology_present: false,
            address: None,
            mtu: None,
            local_ssh_port: None,
            mode: None,
            dropin_present: false,
            route: None,
            hub_reachable: None,
            rtt_ms: None,
            linger: None,
            detail: sb_err.or_else(|| Some("wg not enabled on this machine profile".to_string())),
        }
    });

    if json_out {
        println!("{}", serde_json::to_string_pretty(&report)?);
        return Ok(0);
    }

    let u = Ui::stdout();
    let sep = u.sep();
    u.print_header("wg", Some("userspace WireGuard mesh"), None);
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
    if let Some(mode) = &report.mode {
        parts.push(format!("{} {mode}", u.dim("mode")));
    }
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
    } else {
        u.print_detail("warn", "sing-box: compatible 1.14+ binary not found");
    }
    if report.role.as_deref() == Some("responder")
        && report.active
        && report.local_ssh_port.is_some()
    {
        let peer_name = load_topology(&WgPaths::from_env())
            .ok()
            .and_then(|t| primary_initiator_name(&t))
            .unwrap_or_else(|| "laptop".to_string());
        if let Some(ms) = report.rtt_ms {
            u.print_detail("dim", &format!("peer {peer_name}: online ({ms} ms)"));
        } else {
            u.print_detail("dim", &format!("peer {peer_name}: standby / offline"));
        }
    }
    if report.state == "uninitialized" {
        u.print_detail(
            "dim",
            "run `dotfiles host wg bootstrap` on laptop (or `dotfiles host wg init` locally)",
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
    // Derive its exact RFC 7748 X25519 public half and atomically repair/verify `public.key`.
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

    let (sb_opt, sb_err) = find_sing_box_checked(&paths.home);
    let sb = sb_opt.ok_or_else(|| {
        anyhow!(
            "{}",
            sb_err.unwrap_or_else(|| {
                "compatible sing-box 1.14+ (with_wireguard, with_gvisor) binary not found"
                    .to_string()
            })
        )
    })?;
    let out = Command::new(&sb)
        .args(["generate", "wg-keypair"])
        .stdin(Stdio::null())
        .output()
        .with_context(|| format!("run {} generate wg-keypair", sb.display()))?;
    if !out.status.success() {
        let stderr = redact_private_key(&String::from_utf8_lossy(&out.stderr), None);
        bail!("sing-box generate wg-keypair failed: {}", stderr.trim());
    }
    let stdout = String::from_utf8_lossy(&out.stdout);
    let mut priv_key = None;
    let mut pub_key = None;
    for line in stdout.lines() {
        if let Some(v) = line.strip_prefix("PrivateKey:") {
            priv_key = Some(v.trim().to_string());
        } else if let Some(v) = line.strip_prefix("PublicKey:") {
            pub_key = Some(v.trim().to_string());
        }
    }
    let priv_key = priv_key.ok_or_else(|| anyhow!("missing PrivateKey in sing-box output"))?;
    let pub_key = pub_key.ok_or_else(|| anyhow!("missing PublicKey in sing-box output"))?;
    let verified_pub = derive_x25519_public_key_b64(&priv_key)?;
    if verified_pub != pub_key {
        bail!("sing-box returned mismatched WireGuard private/public keypair");
    }

    write_atomic_private(&paths.private_key, &format!("{priv_key}\n"))?;
    write_atomic_private(&paths.public_key, &format!("{verified_pub}\n"))?;
    Ok((verified_pub, true))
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
        last_err = format!(
            "{host}: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        );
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

const REMOTE_DEPLOY_TOPOLOGY_SH_TEMPLATE: &str = "set -eu; mkdir -p \"$HOME/.config/dotfiles\" && install -d -m 700 \"$HOME/.config/dotfiles/wireguard\" && umask 077 && tmp=$(mktemp \"$HOME/.config/dotfiles/wireguard/.topology.toml.XXXXXX\") && trap 'rm -f \"$tmp\"' EXIT && cat >\"$tmp\" && chmod 0600 \"$tmp\" && mv -f \"$tmp\" \"$HOME/.config/dotfiles/wireguard/topology.toml\" && trap - EXIT && if systemctl --user is-active --quiet wg.service; then __DOTFILES_PATH_PREFIX__ dotfiles host wg restart; else __DOTFILES_PATH_PREFIX__ dotfiles host wg on; fi";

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
    let (machine, _) = current_machine_and_vpns();
    if machine.is_empty() {
        uerr.print_err_stderr("unable to determine machine name from chezmoi data", None);
        return Ok(1);
    }

    let hub_name = hub_arg.unwrap_or(DEFAULT_HUB).to_string();
    let responder_name = responder_arg.unwrap_or(DEFAULT_RESPONDER).to_string();
    // Distinguish absent topology.toml from malformed existing topology.toml.
    let existing = if paths.topology.exists() || fs::symlink_metadata(&paths.topology).is_ok() {
        Some(
            load_topology(&paths)
                .context("existing topology.toml is invalid; fix or remove it before bootstrap")?,
        )
    } else {
        None
    };

    let listen_port = listen_port_arg
        .or_else(|| existing.as_ref().map(|t| t.listen_port))
        .unwrap_or(DEFAULT_LISTEN_PORT);
    let mtu = existing.as_ref().map(|t| t.mtu).unwrap_or(DEFAULT_MTU);
    let local_ssh_port = existing
        .as_ref()
        .map(|t| t.local_ssh_port)
        .unwrap_or(DEFAULT_LOCAL_SSH_PORT);
    let responder_local_ssh_port = existing
        .as_ref()
        .map(|t| t.responder_local_ssh_port)
        .unwrap_or(DEFAULT_RESPONDER_LOCAL_SSH_PORT);

    if dry_run {
        u.print_header("wg bootstrap", Some("dry-run"), None);
        u.print_detail(
            "dim",
            &format!("local={machine}, hub={hub_name}:{listen_port}, responder={responder_name}, mtu={mtu}, local_ssh_port={local_ssh_port}"),
        );
        u.print_detail(
            "dim",
            if local_only {
                "mode: local-only (collect public keys + encrypt topology.toml via chezmoi)"
            } else {
                "mode: full (collect public keys, encrypt via chezmoi, atomically deploy topology.toml and enable/reload wg.service on hub/responder, pin host key)"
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
            Some("run `dotfiles host wg bootstrap` on an initiator host (e.g. laptop); use `dotfiles host wg init` here"),
        );
        return Ok(1);
    }

    // 1. Local keypair
    let (local_pub, _) = generate_or_load_keypair(&paths)?;
    u.print_step(&format!("local ({machine})"), Some("public key ready"));

    // 2. Collect remote public keys (private keys stay strictly on each host)
    let mut peer_pubs: BTreeMap<String, String> = BTreeMap::new();
    peer_pubs.insert(machine.clone(), local_pub);

    let mut active_ssh_host: BTreeMap<String, String> = BTreeMap::new();
    let remote_init_cmd = format!("{} dotfiles host wg init --quiet", ssh_remote_path_prefix());

    for remote in [&hub_name, &responder_name] {
        if remote == &machine {
            continue;
        }
        // Prefer the independent reverse-tunnel fallback alias `{responder}-{hub}` first so
        // bootstrapping from an already-promoted laptop never severs its own SSH session when
        // restarting `wg.service` on the responder.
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

    // 3. Assemble topology preserving any existing custom addresses/ports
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
                    target_ssh_port: None,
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
        hub: hub_name.clone(),
        listen_port,
        mtu,
        local_ssh_port,
        responder_local_ssh_port,
        peers,
    };
    validate_topology(&topo)?;
    let toml_text = serialize_topology_toml(&topo);

    // CRITICAL: create ~/.config/dotfiles without changing its mode so chezmoi maps to
    // `private_dot_config/dotfiles/private_wireguard/encrypted_private_topology.toml.age`.
    if let Some(dotfiles_cfg) = paths.config_dir.parent() {
        fs::create_dir_all(dotfiles_cfg)?;
    }
    ensure_private_dir(&paths.config_dir)?;
    write_atomic_private(&paths.topology, &toml_text)?;
    u.print_step("topology.toml", Some(&paths.topology.display().to_string()));

    // 4. Encrypt into chezmoi source tree via `chezmoi add --encrypt` / `re-add`
    let (src_rc, src_out, _) = run_capture("chezmoi", &["source-path"]);
    if src_rc != 0 || src_out.is_empty() {
        bail!("unable to resolve `chezmoi source-path`");
    }
    let encrypted_src = PathBuf::from(&src_out)
        .join("private_dot_config/dotfiles/private_wireguard/encrypted_private_topology.toml.age");
    let topo_str = paths.topology.to_string_lossy().into_owned();
    let cz_args: Vec<&str> = if encrypted_src.is_file() {
        vec!["re-add", &topo_str]
    } else {
        vec!["add", "--encrypt", &topo_str]
    };
    let (add_rc, _, add_err) = run_capture("chezmoi", &cz_args);
    if add_rc != 0 {
        bail!("chezmoi {} failed: {add_err}", cz_args.join(" "));
    }
    let head_bytes = fs::read(&encrypted_src)
        .with_context(|| format!("verify encrypted file {}", encrypted_src.display()))?;
    if !(head_bytes.starts_with(b"-----BEGIN AGE ENCRYPTED FILE-----")
        || head_bytes.starts_with(b"age-encryption.org/v1"))
    {
        bail!(
            "{} does not start with a valid age ciphertext header",
            encrypted_src.display()
        );
    }
    u.print_step(
        "encrypted source",
        Some("private_dot_config/dotfiles/private_wireguard/encrypted_private_topology.toml.age"),
    );

    let units_script = paths.home.join(".chezmoiscripts/85-user-units.sh");
    let (apply_rc, _, apply_err) =
        run_capture("chezmoi", &["apply", &units_script.to_string_lossy()]);
    if apply_rc == 0 {
        u.print_step("user-units state", Some("reconciled 85-user-units.sh"));
    } else {
        uerr.print_warn_stderr(
            "85-user-units.sh not yet reconciled (run `dotfiles sync`)",
            (!apply_err.is_empty()).then_some(apply_err.as_str()),
        );
    }

    // 5. Atomically deploy topology.toml to remotes, reload/start wg.service, and pin host key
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
        // Bidirectional SSH pairing (responder -> initiator):
        // 1. Authorize ONLY responder's SSH public key(s) in initiator's host-local authorized_keys
        //    (never shared hub `imrl`).
        // 2. Pin initiator's local sshd ed25519 host key into responder's ~/.ssh/known_hosts.
        if machine != hub_name
            && machine != responder_name
            && let Some(resp_ssh) = active_ssh_host.get(&responder_name)
        {
            // Select the single primary responder user public key (preferring ed25519),
            // explicitly failing if none exists rather than letting the loop exit 1 on missing rsa.
            let fetch_pubkey_cmd = format!("sh -c '{REMOTE_FETCH_USER_PUBKEY_INNER_SH}'");
            let (_, resp_user_pub) = run_remote_ssh_capture(
                std::slice::from_ref(resp_ssh),
                &fetch_pubkey_cmd,
            )
            .with_context(|| {
                format!(
                    "failed to collect SSH public key from {responder_name} (~/.ssh/id_{{ed25519,ecdsa,rsa}}.pub)"
                )
            })?;
            let pub_lines: Vec<String> = resp_user_pub.lines().map(str::to_string).collect();
            let valid_count = pub_lines
                .iter()
                .filter(|l| is_valid_openssh_pubkey_line(l).is_some())
                .count();
            if valid_count == 0 {
                bail!(
                    "{responder_name} returned no valid OpenSSH public key line for authorized_keys pairing"
                );
            }
            let added = ensure_authorized_keys_entries(&paths.home, &pub_lines)?;
            if added > 0 {
                u.print_step(
                    "authorized_keys",
                    Some(&format!(
                        "authorized {added} {responder_name} SSH public key(s) on {machine}"
                    )),
                );
            } else {
                u.print_step(
                    "authorized_keys",
                    Some(&format!(
                        "{responder_name} SSH public key already authorized on {machine}"
                    )),
                );
            }

            let local_host_pub_path = env::var("DOTFILES_WG_LOCAL_HOST_PUBKEY")
                .ok()
                .filter(|v| !v.trim().is_empty())
                .map(PathBuf::from)
                .unwrap_or_else(|| PathBuf::from("/etc/ssh/ssh_host_ed25519_key.pub"));
            if is_safe_ssh_token(&machine) {
                match fs::read_to_string(&local_host_pub_path) {
                    Ok(raw_host_pub) => {
                        let Some((kt, kb, _)) =
                            is_valid_openssh_pubkey_line(raw_host_pub.trim())
                        else {
                            bail!(
                                "local sshd host key {} is malformed",
                                local_host_pub_path.display()
                            );
                        };
                        let pin_line = format!("{machine} {kt} {kb}\n");
                        run_remote_ssh_stdin(resp_ssh, REMOTE_PIN_KNOWN_HOST_SH, pin_line.as_bytes()).with_context(
                            || {
                                format!(
                                    "failed to pin {machine} host key in {responder_name} ~/.ssh/known_hosts"
                                )
                            },
                        )?;
                        u.print_step(
                            "remote known_hosts",
                            Some(&format!("pinned {machine} ({kt}) on {responder_name}")),
                        );
                    }
                    Err(_) => {
                        uerr.print_warn_stderr(
                            &format!(
                                "local sshd host key missing ({})",
                                local_host_pub_path.display()
                            ),
                            Some("run `dotfiles sync` to install loopback openssh-server, then re-run `dotfiles host wg bootstrap`"),
                        );
                    }
                }
            }
        }
    }

    u.print_ok(
        "wg bootstrap complete",
        Some("next: `dotfiles host wg on` (and commit encrypted_private_topology.toml.age in chezmoi source)"),
    );
    Ok(0)
}

struct RuntimeCleanupGuard {
    runtime_config: PathBuf,
    runtime_state: PathBuf,
}

impl Drop for RuntimeCleanupGuard {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.runtime_config);
        let _ = fs::remove_file(&self.runtime_state);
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

fn poke_dpd_probe(port: u16) {
    let addr = SocketAddr::from(([127, 0, 0, 1], port));
    if let Ok(sock) = UdpSocket::bind("127.0.0.1:0") {
        let _ = sock.send_to(&[0u8], addr);
    }
}

struct SingBoxInstance {
    child: Child,
    dpd_port: Option<u16>,
    hub_host: Option<String>,
    active_route_sig: String,
    keepalive_active: bool,
}

const LAN_POSITIVE_CACHE_TTL: Duration = Duration::from_secs(300);

struct LanProbeCache {
    key: String,
    reachable: bool,
    checked_at: Instant,
}

fn detect_initiator_keepalive(
    hub_alias: &str,
    hub_host: &str,
    vpns: &[String],
    lan_cache: &mut Option<LanProbeCache>,
) -> (String, bool) {
    if let Ok(override_val) = env::var("DOTFILES_WG_INITIATOR_KEEPALIVE") {
        let on = override_val == "1";
        let sig = if hub_host == "127.0.0.1" {
            "loopback".to_string()
        } else {
            route_signature(hub_host)
                .filter(|ri| ri.dev != "lo")
                .map(|ri| ri.sig)
                .unwrap_or_else(|| "none".to_string())
        };
        return (sig, on);
    }
    if hub_host == "127.0.0.1" {
        return ("loopback".to_string(), true);
    }
    // Only treat the route as campus VPN when the configured campus VPN profile is genuinely
    // active in NetworkManager (never misclassify unrelated tun*/tap* interfaces such as sbc TUN).
    let vpn_active = !vpns.is_empty() && vpn::has_active_campus_vpn(vpns);
    let ri = route_signature(hub_host).filter(|r| r.dev != "lo");
    let sig = ri
        .as_ref()
        .map(|r| r.sig.clone())
        .unwrap_or_else(|| "none".to_string());
    if vpn_active {
        return (sig, true);
    }
    let Some(ri) = ri else {
        *lan_cache = None;
        return (sig, false);
    };
    // Include gateway ARP MAC (zero subprocesses) so two Wi-Fi networks sharing 192.168.1.1
    // produce distinct cache keys and never leak stale positive/negative classifications.
    let gw_mac = gateway_mac_for_route(&ri);
    let cache_key = format!("{}|gw={gw_mac}", ri.sig);
    if let Some(cached) = lan_cache
        && cached.key == cache_key
        && (!cached.reachable || cached.checked_at.elapsed() < LAN_POSITIVE_CACHE_TTL)
    {
        return (sig, cached.reachable);
    }
    let campus_ep = vpn::resolve_ssh_campus_endpoint_pub(hub_alias)
        .unwrap_or_else(|| format!("{hub_host}:22"));
    let reachable = tcp_reachable(&campus_ep, CAMPUS_PROBE_TIMEOUT);
    *lan_cache = Some(LanProbeCache {
        key: cache_key,
        reachable,
        checked_at: Instant::now(),
    });
    (sig, reachable)
}

fn effective_local_ssh_port(machine: &str, topo: &WgTopology) -> u16 {
    match topo.peers.get(machine).map(|p| p.role.as_str()) {
        Some("initiator") => topo.local_ssh_port,
        Some("responder") if primary_initiator_name(topo).is_some() => {
            topo.responder_local_ssh_port
        }
        _ => 0,
    }
}

fn start_sing_box_instance(
    sb: &Path,
    paths: &WgPaths,
    machine: &str,
    topo: &WgTopology,
    private_key: &str,
    initiator_keepalive_active: bool,
) -> Result<SingBoxInstance> {
    let (cfg_val, dpd_port, hub_host) = build_sing_box_config(
        machine,
        topo,
        private_key,
        None,
        None,
        initiator_keepalive_active,
    )?;
    let cfg_json = serde_json::to_string_pretty(&cfg_val)?;
    ensure_private_dir(&paths.data_dir)?;
    write_atomic_private(&paths.runtime_config, &cfg_json)?;

    let check_out = Command::new(sb)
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
        let redacted = redact_private_key(&combined, Some(private_key));
        bail!("sing-box check failed: {}", redacted.trim());
    }

    let route_sig = hub_host
        .as_deref()
        .and_then(|h| {
            if h == "127.0.0.1" {
                Some("loopback".to_string())
            } else {
                route_signature(h).filter(|ri| ri.dev != "lo").map(|ri| ri.sig)
            }
        })
        .unwrap_or_else(|| "none".to_string());

    let mut child = Command::new(sb)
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

    // Never assume a physical default route is campus LAN without live verification:
    // `uses_lan = false` and `verified_epoch = 0` force `wg ensure` to probe campus/VPN
    // on the first SSH attempt after startup or roaming.
    let rt = WgRuntimeState {
        active_route_sig: route_sig.clone(),
        uses_lan: false,
        hub_endpoint: hub_host.clone().unwrap_or_default(),
        local_ssh_port: effective_local_ssh_port(machine, topo),
        verified_epoch: 0,
        pid: child.id(),
    };
    write_runtime_state(paths, &rt);

    Ok(SingBoxInstance {
        child,
        dpd_port,
        hub_host,
        active_route_sig: route_sig,
        keepalive_active: initiator_keepalive_active,
    })
}

fn cmd_run() -> Result<i32> {
    install_signal_handlers();
    let paths = WgPaths::from_env();
    // Acquire exclusive supervisor lock BEFORE touching shared runtime files so a
    // stray foreground `wg run` can never overwrite or unlink a live service's state.
    let Some(_run_lock) = FileLock::try_acquire_nonblocking(&paths.run_lock)? else {
        bail!("another `dotfiles host wg run` supervisor is already running");
    };

    let (machine, vpns) = current_machine_and_vpns();
    if machine.is_empty() {
        bail!("unable to determine machine name for `dotfiles host wg run`");
    }
    let (sb_opt, sb_err) = find_sing_box_checked(&paths.home);
    let sb = sb_opt.ok_or_else(|| {
        anyhow!(
            "{}",
            sb_err.unwrap_or_else(|| "compatible sing-box 1.14+ binary not found".to_string())
        )
    })?;
    let topo = load_topology(&paths)?;
    let private_key = load_private_key(&paths)?;
    let _guard = RuntimeCleanupGuard {
        runtime_config: paths.runtime_config.clone(),
        runtime_state: paths.runtime_state.clone(),
    };

    let is_initiator = topo
        .peers
        .get(&machine)
        .is_some_and(|p| p.role == "initiator");
    let mut lan_cache: Option<LanProbeCache> = None;
    let initial_keepalive = if is_initiator {
        resolve_hub_udp_endpoint(&topo)
            .map(|(hub_host, _)| {
                detect_initiator_keepalive(&topo.hub, &hub_host, &vpns, &mut lan_cache).1
            })
            .unwrap_or(false)
    } else {
        false
    };

    let mut inst = start_sing_box_instance(
        &sb,
        &paths,
        &machine,
        &topo,
        &private_key,
        initial_keepalive,
    )?;

    let mut started_at = Instant::now();
    let mut initial_probe_done = inst.dpd_port.is_none();
    let mut last_probe = Instant::now();
    let mut last_route_check = Instant::now();
    let mut last_wall = SystemTime::now();
    let mut last_mono = Instant::now();

    loop {
        if STOP_REQUESTED.load(Ordering::Relaxed) {
            terminate_child(&mut inst.child);
            return Ok(0);
        }
        if let Some(status) = inst.child.try_wait()? {
            return Ok(status.code().unwrap_or(1));
        }

        // Detect suspend/resume via wall-clock jump vs monotonic elapsed time so laptop
        // immediately invalidates any cached LAN decision on wake.
        let now_wall = SystemTime::now();
        let now_mono = Instant::now();
        let mono_elapsed = now_mono.saturating_duration_since(last_mono);
        let wall_elapsed = now_wall.duration_since(last_wall).unwrap_or_default();
        let resumed_from_suspend = wall_elapsed > mono_elapsed + Duration::from_secs(15);
        last_wall = now_wall;
        last_mono = now_mono;
        if resumed_from_suspend {
            lan_cache = None;
        }

        if let Some(port) = inst.dpd_port {
            if !initial_probe_done && started_at.elapsed() >= Duration::from_millis(350) {
                poke_dpd_probe(port);
                initial_probe_done = true;
                last_probe = Instant::now();
            } else if initial_probe_done && last_probe.elapsed() >= DPD_PROBE_INTERVAL {
                poke_dpd_probe(port);
                last_probe = Instant::now();
            }
        }

        if let Some(host) = inst.hub_host.clone()
            && host != "127.0.0.1"
            && (resumed_from_suspend || last_route_check.elapsed() >= ROUTE_CHECK_INTERVAL)
        {
            last_route_check = Instant::now();
            let (new_sig, new_keepalive) = if is_initiator {
                detect_initiator_keepalive(&topo.hub, &host, &vpns, &mut lan_cache)
            } else {
                let sig = route_signature(&host)
                    .filter(|ri| ri.dev != "lo")
                    .map(|ri| ri.sig)
                    .unwrap_or_else(|| "none".to_string());
                (sig, false)
            };

            let route_changed = new_sig != "none" && new_sig != inst.active_route_sig;
            let keepalive_changed = is_initiator && new_keepalive != inst.keepalive_active;
            if route_changed || keepalive_changed {
                if route_changed {
                    eprintln!(
                        "dotfiles-wg: underlying route to hub changed ({} -> {new_sig}); rebinding sing-box",
                        inst.active_route_sig
                    );
                } else {
                    eprintln!(
                        "dotfiles-wg: initiator keepalive state changed ({} -> {new_keepalive}); rebinding sing-box",
                        inst.keepalive_active
                    );
                }
                terminate_child(&mut inst.child);
                let fresh_topo = load_topology(&paths).unwrap_or_else(|_| topo.clone());
                inst = start_sing_box_instance(
                    &sb,
                    &paths,
                    &machine,
                    &fresh_topo,
                    &private_key,
                    new_keepalive,
                )?;
                started_at = Instant::now();
                initial_probe_done = inst.dpd_port.is_none();
                last_probe = Instant::now();
            } else if new_sig == "none" && inst.active_route_sig != "none" {
                inst.active_route_sig = "none".to_string();
                let mut rt = read_runtime_state(&paths);
                rt.active_route_sig = "none".to_string();
                rt.uses_lan = false;
                rt.verified_epoch = 0;
                write_runtime_state(&paths, &rt);
            }
        }

        thread::sleep(Duration::from_millis(250));
    }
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

fn on_inner(paths: &WgPaths) -> Result<(String, Option<String>)> {
    let _lock = FileLock::acquire_blocking(&paths.lifecycle_lock)?;
    let (machine, _) = current_machine_and_vpns();
    if !paths.private_key.is_file() {
        return Err(op_err(
            "WireGuard private key missing",
            Some("run `dotfiles host wg init` or `dotfiles host wg bootstrap` first".to_string()),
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
    let (sb_opt, sb_err) = find_sing_box_checked(&paths.home);
    if sb_opt.is_none() {
        return Err(op_err("compatible sing-box 1.14+ binary missing", sb_err));
    }

    let (was_active, _, _) = unit_service_state();
    let expected_port = effective_local_ssh_port(&machine, &topo);
    if !systemctl_user(&["enable", "--now", WG_UNIT])? {
        return Err(op_err(
            "failed to enable/start wg.service",
            Some(WG_UNIT.to_string()),
        ));
    }
    // If an older wg.service process was already active without binding the expected local
    // listener (e.g. upgrading responder from 0.7.x to 0.8.0), restart it cleanly first.
    if was_active && expected_port > 0 && !local_port_listening(expected_port) {
        let _ = systemctl_user(&["restart", WG_UNIT]);
    }

    if role == "initiator" {
        if !wait_for_wg_listener_ready(topo.local_ssh_port, LISTENER_READY_TIMEOUT) {
            let _ = remove_ssh_dropin(paths);
            if !was_active {
                let _ = systemctl_user(&["disable", "--now", WG_UNIT]);
            }
            return Err(op_err(
                format!(
                    "wg.service did not become ready on 127.0.0.1:{}",
                    topo.local_ssh_port
                ),
                Some("check `journalctl --user -u wg.service -n 30`; drop-in was not installed".to_string()),
            ));
        }
        let mode = read_routing_mode(paths);
        write_ssh_dropin(paths, &topo, &mode)?;
        Ok((
            format!("wg on ({mode})"),
            Some(format!(
                "{WG_UNIT} · 127.0.0.1:{} · {}",
                topo.local_ssh_port,
                paths.ssh_dropin.display()
            )),
        ))
    } else if role == "responder"
        && let Some(init_name) = primary_initiator_name(&topo)
    {
        if !wait_for_wg_listener_ready(topo.responder_local_ssh_port, LISTENER_READY_TIMEOUT) {
            let _ = remove_ssh_dropin(paths);
            if !was_active {
                let _ = systemctl_user(&["disable", "--now", WG_UNIT]);
            }
            return Err(op_err(
                format!(
                    "wg.service did not become ready on 127.0.0.1:{}",
                    topo.responder_local_ssh_port
                ),
                Some("check `journalctl --user -u wg.service -n 30`; drop-in was not installed".to_string()),
            ));
        }
        write_responder_ssh_dropin(paths, &topo, &init_name)?;
        Ok((
            "wg on".to_string(),
            Some(format!(
                "{WG_UNIT} ({role}) · 127.0.0.1:{} · {}",
                topo.responder_local_ssh_port,
                paths.ssh_dropin.display()
            )),
        ))
    } else {
        let (active, _, state) = unit_service_state();
        if !active {
            return Err(op_err(
                format!("wg.service failed to stay active ({state})"),
                Some("check `journalctl --user -u wg.service -n 30`".to_string()),
            ));
        }
        Ok(("wg on".to_string(), Some(format!("{WG_UNIT} ({role})"))))
    }
}

fn cmd_on() -> Result<i32> {
    let paths = WgPaths::from_env();
    run_cli_op(on_inner(&paths))
}

fn off_inner(paths: &WgPaths) -> Result<(String, Option<String>)> {
    let _lock = FileLock::acquire_blocking(&paths.lifecycle_lock)?;
    // Remove local SSH drop-in FIRST so concurrent SSH immediately falls back
    // to the reverse tunnel and `wg ensure` sees the unit is intentionally off.
    let dropin_removed = paths.ssh_dropin.exists();
    remove_ssh_dropin(paths)?;

    let mut stop_ok = true;
    if which("systemctl").is_some() {
        let (was_active, was_enabled, state) = unit_service_state();
        let unit_exists = paths.unit_file.is_file()
            || was_active
            || was_enabled
            || matches!(state.as_str(), "activating" | "reloading" | "failed");
        if unit_exists {
            stop_ok = systemctl_user(&["disable", "--now", WG_UNIT])?;
            let _ = systemctl_user(&["reset-failed", WG_UNIT]);
            if stop_ok {
                let (still_active, _, _) = unit_service_state();
                if still_active {
                    stop_ok = false;
                }
            }
        }
    }
    if stop_ok {
        let detail = if dropin_removed {
            format!("{WG_UNIT} stopped · removed 10-dotfiles-wg.conf")
        } else {
            format!("{WG_UNIT} stopped")
        };
        Ok(("wg off".to_string(), Some(detail)))
    } else {
        Err(op_err(
            "failed to stop/disable wg.service",
            Some(WG_UNIT.to_string()),
        ))
    }
}

fn cmd_off() -> Result<i32> {
    let paths = WgPaths::from_env();
    run_cli_op(off_inner(&paths))
}

fn cmd_toggle() -> Result<i32> {
    let (active, _, state) = unit_service_state();
    if active || matches!(state.as_str(), "activating" | "reloading") {
        cmd_off()
    } else {
        cmd_on()
    }
}

fn restart_inner(paths: &WgPaths) -> Result<(String, Option<String>)> {
    let _lock = FileLock::acquire_blocking(&paths.lifecycle_lock)?;
    let (machine, _) = current_machine_and_vpns();
    if !systemctl_user(&["restart", WG_UNIT])? {
        return Err(op_err(
            "failed to restart wg.service",
            Some(WG_UNIT.to_string()),
        ));
    }
    if let Ok(topo) = load_topology(paths) {
        match topo.peers.get(&machine).map(|p| p.role.as_str()) {
            Some("initiator") => {
                if !wait_for_wg_listener_ready(topo.local_ssh_port, LISTENER_READY_TIMEOUT) {
                    let _ = remove_ssh_dropin(paths);
                    return Err(op_err(
                        format!(
                            "wg.service restarted but 127.0.0.1:{} is not ready",
                            topo.local_ssh_port
                        ),
                        Some("removed 10-dotfiles-wg.conf to preserve fallback; check `journalctl --user -u wg.service`".to_string()),
                    ));
                }
                let mode = read_routing_mode(paths);
                write_ssh_dropin(paths, &topo, &mode)?;
            }
            Some("responder") => {
                if let Some(init_name) = primary_initiator_name(&topo) {
                    if !wait_for_wg_listener_ready(
                        topo.responder_local_ssh_port,
                        LISTENER_READY_TIMEOUT,
                    ) {
                        let _ = remove_ssh_dropin(paths);
                        return Err(op_err(
                            format!(
                                "wg.service restarted but 127.0.0.1:{} is not ready",
                                topo.responder_local_ssh_port
                            ),
                            Some("removed 10-dotfiles-wg.conf; check `journalctl --user -u wg.service`".to_string()),
                        ));
                    }
                    write_responder_ssh_dropin(paths, &topo, &init_name)?;
                }
            }
            _ => {}
        }
    }
    Ok(("wg restarted".to_string(), Some(WG_UNIT.to_string())))
}

fn cmd_restart() -> Result<i32> {
    let paths = WgPaths::from_env();
    run_cli_op(restart_inner(&paths))
}

fn promote_inner(paths: &WgPaths, force: bool) -> Result<(String, Option<String>)> {
    let (machine, _) = current_machine_and_vpns();
    // Run read-only preflight and live SSH probes BEFORE acquiring `lifecycle_lock` so
    // OpenSSH `Match host ... exec "dotfiles host wg ensure"` cannot self-deadlock on the lock.
    let topo = load_topology(paths)?;
    if topo.peers.get(&machine).map(|p| p.role.as_str()) != Some("initiator") {
        return Err(op_err(
            "wg promote applies only on initiator hosts (e.g. laptop)",
            None,
        ));
    }
    let responder = primary_responder_name(&topo)?;
    let wg_alias = format!("{responder}-wg");
    let fallback_alias = format!("{responder}-{}", topo.hub);

    if !force {
        let (active, _, _) = unit_service_state();
        if !active || !paths.ssh_dropin.is_file() {
            return Err(op_err(
                "wg.service must be active in canary mode before promoting",
                Some("run `dotfiles host wg on` first, or pass `--force`".to_string()),
            ));
        }
        if !known_hosts_has_alias(&paths.home, &responder) {
            return Err(op_err(
                format!("host key for {responder:?} is not pinned in ~/.ssh/known_hosts"),
                Some(format!(
                    "connect once via `ssh {wg_alias}` to pin it, or pass `--force`"
                )),
            ));
        }
        if let Err(err) = verify_strict_ssh_alias(&wg_alias) {
            return Err(op_err(
                "WireGuard path verification failed",
                Some(err.to_string()),
            ));
        }
        if let Err(err) = verify_strict_ssh_alias(&fallback_alias) {
            return Err(op_err(
                "fallback SSH path verification failed",
                Some(err.to_string()),
            ));
        }
    }

    let _lock = FileLock::acquire_blocking(&paths.lifecycle_lock)?;
    let topo = load_topology(paths)?;
    let responder = primary_responder_name(&topo)?;
    let wg_alias = format!("{responder}-wg");
    let (active, enabled, _) = unit_service_state();
    if !force && (!active || !paths.ssh_dropin.is_file()) {
        return Err(op_err(
            "wg.service became inactive during verification",
            Some("run `dotfiles host wg on` and retry".to_string()),
        ));
    }

    write_routing_mode(paths, "default")?;
    if active || enabled || paths.ssh_dropin.exists() {
        write_ssh_dropin(paths, &topo, "default")?;
    }
    Ok((
        "wg promoted to default".to_string(),
        Some(format!(
            "{wg_alias}, {responder}, and {responder}-bulk now route via 127.0.0.1:{}",
            topo.local_ssh_port
        )),
    ))
}

fn cmd_promote(force: bool) -> Result<i32> {
    let paths = WgPaths::from_env();
    run_cli_op(promote_inner(&paths, force))
}

fn demote_inner(paths: &WgPaths) -> Result<(String, Option<String>)> {
    let _lock = FileLock::acquire_blocking(&paths.lifecycle_lock)?;
    let (machine, _) = current_machine_and_vpns();
    let topo = load_topology(paths)?;
    if topo.peers.get(&machine).map(|p| p.role.as_str()) != Some("initiator") {
        return Err(op_err(
            "wg demote applies only on initiator hosts (e.g. laptop)",
            None,
        ));
    }
    let responder = primary_responder_name(&topo)?;
    write_routing_mode(paths, "canary")?;
    let (active, enabled, _) = unit_service_state();
    if active || enabled || paths.ssh_dropin.exists() {
        write_ssh_dropin(paths, &topo, "canary")?;
    }
    Ok((
        "wg demoted to canary".to_string(),
        Some(format!(
            "only {responder}-wg uses WireGuard; {responder} uses fallback"
        )),
    ))
}

fn cmd_demote() -> Result<i32> {
    let paths = WgPaths::from_env();
    run_cli_op(demote_inner(&paths))
}

fn process_alive(pid: u32) -> bool {
    if pid == 0 {
        return false;
    }
    Path::new(&format!("/proc/{pid}")).exists()
}

fn cmd_ensure() -> Result<i32> {
    if env::var("DOTFILES_AGENT_JAIL").as_deref() == Ok("1")
        || env::var("DOTFILES_VPN_AUTO").as_deref() == Ok("0")
    {
        return Ok(0);
    }
    let paths = WgPaths::from_env();
    if !paths.ssh_dropin.is_file() {
        return Ok(0);
    }
    let rt = read_runtime_state(&paths);
    let now = now_epoch();

    // <1ms zero-subprocess fast path when runtime state is freshly verified and listener is up.
    if rt.verified_epoch > 0
        && now.saturating_sub(rt.verified_epoch) <= ENSURE_FRESH_SECS
        && rt.local_ssh_port > 0
        && process_alive(rt.pid)
        && (rt.uses_lan || vpn::is_fast_path_ready(Some("um")))
        && local_port_listening(rt.local_ssh_port)
    {
        return Ok(0);
    }

    let _lock = FileLock::acquire_blocking(&paths.lifecycle_lock)?;
    // Recheck desired state under lock so a concurrent `wg off` is never undone.
    if !paths.ssh_dropin.is_file() {
        return Ok(0);
    }

    let (machine, vpns) = current_machine_and_vpns();
    let topo = match load_topology(&paths) {
        Ok(t) => t,
        Err(_) => return Ok(0),
    };
    let target_port = match effective_local_ssh_port(&machine, &topo) {
        0 => topo.local_ssh_port,
        p => p,
    };
    let hub_ssh_probe = vpn::resolve_ssh_campus_endpoint_pub(&topo.hub);
    let mut direct_campus_ok = hub_ssh_probe
        .as_deref()
        .is_some_and(|ep| tcp_reachable(ep, CAMPUS_PROBE_TIMEOUT));
    let mut vpn_ok = false;

    if !direct_campus_ok && !vpns.is_empty() {
        vpn_ok = matches!(
            vpn::ensure_campus_for_wg(vpns.first().map(String::as_str), hub_ssh_probe.clone()),
            Ok(0)
        );
        if vpn_ok && let Some(ep) = &hub_ssh_probe {
            direct_campus_ok = tcp_reachable(ep, CAMPUS_PROBE_TIMEOUT);
        }
    }

    let cur_route = hub_ssh_probe.as_deref().and_then(route_signature);
    let cur_sig = cur_route
        .as_ref()
        .map(|ri| ri.sig.as_str())
        .unwrap_or("none");
    let rt_now = read_runtime_state(&paths);

    let (active, _, _) = unit_service_state();
    if !active {
        let _ = systemctl_user(&["start", WG_UNIT]);
    } else if cur_sig != "none" && cur_sig != rt_now.active_route_sig {
        let _ = systemctl_user(&["restart", WG_UNIT]);
    }
    let listener_ok = wait_for_wg_listener_ready(target_port, Duration::from_millis(1500));

    let mut updated = read_runtime_state(&paths);
    if updated.local_ssh_port == 0 {
        updated.local_ssh_port = target_port;
    }
    let is_vpn_route = cur_route.as_ref().is_some_and(|ri| ri.is_vpn);
    if listener_ok && (direct_campus_ok || vpn_ok) {
        updated.verified_epoch = now_epoch();
        updated.uses_lan = direct_campus_ok && !is_vpn_route;
        if cur_sig != "none" {
            updated.active_route_sig = cur_sig.to_string();
        }
    } else {
        updated.verified_epoch = 0;
        updated.uses_lan = false;
    }
    write_runtime_state(&paths, &updated);
    Ok(0)
}

/// Public inline helpers for TUI actions (silent; never write to stdout/stderr in raw mode).
pub fn set_wg_inline(enable: bool) -> Result<String> {
    let paths = WgPaths::from_env();
    let (title, _) = if enable {
        on_inner(&paths)?
    } else {
        off_inner(&paths)?
    };
    Ok(title)
}

pub fn restart_wg_inline() -> Result<String> {
    let paths = WgPaths::from_env();
    let (title, _) = restart_inner(&paths)?;
    Ok(title)
}

pub fn toggle_wg_mode_inline() -> Result<String> {
    let paths = WgPaths::from_env();
    let current = read_routing_mode(&paths);
    if current == "default" {
        demote_inner(&paths)?;
        Ok("WireGuard routing mode: canary.".to_string())
    } else {
        promote_inner(&paths, false)?;
        Ok("WireGuard routing mode: default.".to_string())
    }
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

    fn sample_topology() -> WgTopology {
        let mut peers = BTreeMap::new();
        peers.insert(
            "imrl".to_string(),
            WgPeer {
                role: "hub".to_string(),
                address: "100.64.0.1/32".to_string(),
                public_key: SAMPLE_PUB_A.to_string(),
                ssh_port: 22,
                target_ssh_port: None,
                persistent_keepalive: 25,
                endpoint: Some("127.0.0.1:28518".to_string()),
            },
        );
        peers.insert(
            "workstation".to_string(),
            WgPeer {
                role: "responder".to_string(),
                address: "100.64.0.2/32".to_string(),
                public_key: SAMPLE_PUB_B.to_string(),
                ssh_port: 22,
                target_ssh_port: None,
                persistent_keepalive: 25,
                endpoint: None,
            },
        );
        peers.insert(
            "laptop".to_string(),
            WgPeer {
                role: "initiator".to_string(),
                address: "100.64.0.3/32".to_string(),
                public_key: SAMPLE_PUB_C.to_string(),
                ssh_port: 22,
                target_ssh_port: None,
                persistent_keepalive: 25,
                endpoint: None,
            },
        );
        WgTopology {
            hub: "imrl".to_string(),
            listen_port: 28518,
            mtu: 1280,
            local_ssh_port: 28022,
            responder_local_ssh_port: DEFAULT_RESPONDER_LOCAL_SSH_PORT,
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
        // RFC 7748 Section 6.1 Alice private key -> Alice public key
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
        assert!(parse_ipv4_cidr32("100.64.0.1").is_err());
    }

    #[test]
    fn parses_sing_box_version_and_required_tags() {
        let ok_out = "sing-box version 1.14.3\n\nTags: with_gvisor,with_wireguard,with_quic\n";
        let (ver, wg, gv) = parse_sing_box_version_output(ok_out).unwrap();
        assert_eq!(ver, (1, 14, 3));
        assert!(wg && gv);

        let old_out = "sing-box version 1.12.9\nTags: with_gvisor,with_wireguard\n";
        let (ver_old, _, _) = parse_sing_box_version_output(old_out).unwrap();
        assert!(ver_old < MIN_SING_BOX_VERSION);
    }

    #[test]
    fn wg_init_preserves_authoritative_private_key_and_repairs_public_key() {
        let base = env::temp_dir().join(format!("dotfiles-wg-init-repair-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        let paths = WgPaths::from_home(&base);
        ensure_private_dir(&paths.data_dir).unwrap();
        // Write ONLY private.key (simulating crash between private.key and public.key rename).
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
    fn topology_roundtrip_and_validation() {
        let topo = sample_topology();
        let text = serialize_topology_toml(&topo);
        let parsed = parse_topology_toml(&text).expect("roundtrip parses");
        assert_eq!(parsed, topo);

        let bad_cidr = text.replace("100.64.0.2/32", "100.64.0.2/24");
        assert!(parse_topology_toml(&bad_cidr).is_err());

        let dup_ip = text.replace("100.64.0.3/32", "100.64.0.2/32");
        assert!(parse_topology_toml(&dup_ip).is_err());

        let dup_pk = text.replace(SAMPLE_PUB_C, SAMPLE_PUB_A);
        assert!(parse_topology_toml(&dup_pk).is_err());
    }

    #[test]
    fn builds_strict_sing_box_configs_for_all_three_roles() {
        let topo = sample_topology();

        let (hub, hub_dpd, _) =
            build_sing_box_config("imrl", &topo, SAMPLE_PRIV_A, None, None, false).unwrap();
        assert!(hub_dpd.is_none());
        assert_eq!(hub["endpoints"][0]["system"], json!(false));
        assert_eq!(hub["endpoints"][0]["mtu"], json!(1280));
        assert_eq!(hub["endpoints"][0]["listen_port"], json!(28518));
        assert_eq!(hub["route"]["auto_detect_interface"], json!(false));
        assert_eq!(
            hub["route"]["rules"][0]["source_ip_cidr"],
            json!(["100.64.0.3/32"])
        );
        assert_eq!(
            hub["route"]["rules"][0]["ip_cidr"],
            json!(["100.64.0.2/32"])
        );
        assert_eq!(
            hub["route"]["rules"][1]["source_ip_cidr"],
            json!(["100.64.0.2/32"])
        );
        assert_eq!(
            hub["route"]["rules"][1]["ip_cidr"],
            json!(["100.64.0.3/32"])
        );
        assert_eq!(hub["route"]["rules"][2]["action"], json!("reject"));

        let (ws, ws_dpd, _) =
            build_sing_box_config("workstation", &topo, SAMPLE_PRIV_A, None, Some(28519), false)
                .unwrap();
        assert_eq!(ws_dpd, Some(28519));
        assert_eq!(
            ws["endpoints"][0]["peers"][0]["persistent_keepalive_interval"],
            json!(25)
        );
        assert_eq!(
            ws["endpoints"][0]["peers"][0]["allowed_ips"],
            json!(["100.64.0.1/32", "100.64.0.3/32"])
        );
        assert_eq!(ws["inbounds"][0]["network"], json!("udp"));
        assert_eq!(ws["inbounds"][1]["tag"], json!("ssh-in"));
        assert_eq!(ws["inbounds"][1]["listen_port"], json!(28023));
        assert_eq!(ws["inbounds"][1]["override_address"], json!("100.64.0.3"));
        assert_eq!(ws["route"]["rules"][0]["inbound"], json!(["dpd-probe"]));
        assert_eq!(ws["route"]["rules"][0]["network"], json!(["udp"]));
        assert_eq!(ws["route"]["rules"][1]["inbound"], json!(["ssh-in"]));
        assert_eq!(ws["route"]["rules"][1]["ip_cidr"], json!(["100.64.0.3/32"]));
        assert_eq!(
            ws["route"]["rules"][2]["source_ip_cidr"],
            json!(["100.64.0.1/32"])
        );
        assert_eq!(
            ws["route"]["rules"][2]["ip_cidr"],
            json!(["127.0.0.1/32"])
        );
        assert_eq!(
            ws["route"]["rules"][2]["override_address"],
            json!("127.0.0.1")
        );
        assert_eq!(ws["route"]["rules"][3]["action"], json!("reject"));

        // Initiator off-campus (keepalive=false): zero background packets, still accepts inbound wg->127.0.0.1:22.
        let (lap_idle, lap_idle_dpd, _) =
            build_sing_box_config("laptop", &topo, SAMPLE_PRIV_A, None, None, false).unwrap();
        assert!(lap_idle_dpd.is_none());
        assert_eq!(lap_idle["inbounds"][0]["listen"], json!("127.0.0.1"));
        assert_eq!(lap_idle["inbounds"][0]["listen_port"], json!(28022));
        assert!(
            lap_idle["endpoints"][0]["peers"][0]
                .get("persistent_keepalive_interval")
                .is_none()
        );
        assert_eq!(lap_idle["route"]["rules"][0]["inbound"], json!(["ssh-in"]));
        assert_eq!(lap_idle["route"]["rules"][1]["inbound"], json!(["wg"]));
        assert_eq!(
            lap_idle["route"]["rules"][1]["override_address"],
            json!("127.0.0.1")
        );
        assert_eq!(lap_idle["route"]["rules"][2]["action"], json!("reject"));

        // Initiator on campus / vpn0 (keepalive=true): enables 25s keepalive + silent UDP DPD probe.
        let (lap_live, lap_live_dpd, _) =
            build_sing_box_config("laptop", &topo, SAMPLE_PRIV_A, None, Some(28520), true).unwrap();
        assert_eq!(lap_live_dpd, Some(28520));
        assert_eq!(lap_live["inbounds"][0]["tag"], json!("dpd-probe"));
        assert_eq!(lap_live["inbounds"][0]["network"], json!("udp"));
        assert_eq!(
            lap_live["endpoints"][0]["peers"][0]["persistent_keepalive_interval"],
            json!(25)
        );
        assert_eq!(lap_live["route"]["rules"][0]["inbound"], json!(["dpd-probe"]));
        assert_eq!(lap_live["route"]["rules"][1]["inbound"], json!(["ssh-in"]));
        assert_eq!(lap_live["route"]["rules"][2]["inbound"], json!(["wg"]));
        assert_eq!(lap_live["route"]["rules"][3]["action"], json!("reject"));
    }

    #[test]
    fn redacts_private_keys_from_logs() {
        let log = format!(
            "FATAL: bad config {{\"private_key\": \"{SAMPLE_PRIV_A}\"}}\nPrivateKey: {SAMPLE_PRIV_A}\nraw={SAMPLE_PRIV_A}\n"
        );
        let clean = redact_private_key(&log, Some(SAMPLE_PRIV_A));
        assert!(!clean.contains(SAMPLE_PRIV_A), "{clean}");
        assert!(clean.contains("[REDACTED]"), "{clean}");

        let other = "error: {\"private_key\": \"OTHER_SECRET_VALUE\"} and PrivateKey: OTHER2";
        let clean2 = redact_private_key(other, None);
        assert!(!clean2.contains("OTHER_SECRET_VALUE"), "{clean2}");
        assert!(!clean2.contains("OTHER2"), "{clean2}");
    }

    #[test]
    fn renders_canary_and_default_ssh_dropin() {
        let canary = render_ssh_dropin("canary", 28022, "workstation", Some("alice"));
        assert!(canary.contains("Match host workstation-wg exec"));
        assert!(canary.contains("Host workstation-wg\n"));
        assert!(!canary.contains("Host workstation-bulk"));
        assert!(canary.contains("HostKeyAlias workstation"));
        assert!(canary.contains("User alice"));

        let promoted = render_ssh_dropin("default", 28022, "workstation", Some("alice"));
        assert!(promoted.contains("Match host workstation-wg,workstation,workstation-bulk exec"));
        assert!(promoted.contains("Host workstation-wg workstation\n"));
        assert!(promoted.contains("Host workstation-bulk\n"));
        assert!(promoted.contains("ControlMaster no\n"));
        assert!(promoted.contains("ControlPath none\n"));

        let resp_dropin = render_responder_ssh_dropin(28023, "laptop", Some("alice"));
        assert!(resp_dropin.contains("Match host laptop,laptop-wg,laptop-bulk exec"));
        assert!(resp_dropin.contains("Host laptop laptop-wg\n"));
        assert!(resp_dropin.contains("Port 28023\n"));
        assert!(resp_dropin.contains("HostKeyAlias laptop\n"));
        assert!(resp_dropin.contains("ConnectTimeout 4\n"));
        assert!(resp_dropin.contains("Host laptop-bulk\n"));
        assert!(resp_dropin.contains("ControlMaster no\n"));
    }

    #[test]
    fn validates_openssh_pubkeys_and_deduplicates_authorized_keys() {
        // Real RFC 8709 ed25519 public key generated by `ssh-keygen -t ed25519`.
        let valid_a = "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIFlfi86D4DfnSSXQ3gARdiKei04GfjdNWGP3BiDyvVkd workstation-test";
        let valid_a_dup = "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIFlfi86D4DfnSSXQ3gARdiKei04GfjdNWGP3BiDyvVkd renamed";
        let injected = "command=\"/bin/sh\" ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIFlfi86D4DfnSSXQ3gARdiKei04GfjdNWGP3BiDyvVkd";
        assert!(is_valid_openssh_pubkey_line(valid_a).is_some());
        assert!(is_valid_openssh_pubkey_line(injected).is_none());
        assert!(is_valid_openssh_pubkey_line("ssh-ed25519 short").is_none());
        assert!(is_valid_openssh_pubkey_line("ssh-ed25519 AAAA\nbad").is_none());

        // Existing options-prefixed entry must be recognized so bootstrap never weakens it
        // by appending a second unrestricted copy.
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
        // Must still tighten loose mode even when no lines were appended.
        assert_eq!(fs::metadata(&ak).unwrap().permissions().mode() & 0o777, 0o600);
        let content_restricted = fs::read_to_string(&ak).unwrap();
        assert_eq!(content_restricted.lines().count(), 1);
        assert!(content_restricted.starts_with("from=\"10.0.0.1\""));

        // Fresh home without existing authorized_keys adds once and deduplicates renamed copies.
        let _ = fs::remove_file(&ak);
        let added1 = ensure_authorized_keys_entries(
            &base,
            &[valid_a.to_string(), injected.to_string()],
        )
        .unwrap();
        assert_eq!(added1, 1);
        let added2 = ensure_authorized_keys_entries(&base, &[valid_a_dup.to_string()]).unwrap();
        assert_eq!(added2, 0);
        let mode = fs::metadata(&ak).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
        let content = fs::read_to_string(&ak).unwrap();
        assert_eq!(content.lines().count(), 1);
        assert!(!content.contains("command="));
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn parses_proc_net_arp_gateway_mac() {
        let arp = "\
IP address       HW type     Flags       HW address            Mask     Device
192.168.1.1      0x1         0x2         aa:bb:cc:dd:ee:ff     *        wlan0
192.168.1.2      0x1         0x0         00:00:00:00:00:00     *        wlan0
";
        assert_eq!(
            parse_arp_mac_for_gateway(arp, "192.168.1.1", "wlan0").as_deref(),
            Some("aa:bb:cc:dd:ee:ff")
        );
        assert_eq!(parse_arp_mac_for_gateway(arp, "192.168.1.2", "wlan0"), None);
        assert_eq!(parse_arp_mac_for_gateway(arp, "192.168.1.1", "eth0"), None);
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
    fn doctor_treats_off_campus_standby_as_green_and_flags_responder_unreachable_or_no_linger() {
        let standby = WgStatusReport {
            machine: "laptop".to_string(),
            role: Some("initiator".to_string()),
            state: "standby".to_string(),
            active: true,
            enabled: true,
            service_state: "active".to_string(),
            unit_present: true,
            sing_box: Some("/usr/bin/sing-box".to_string()),
            key_present: true,
            topology_present: true,
            address: Some("100.64.0.3/32".to_string()),
            mtu: Some(1280),
            local_ssh_port: Some(28022),
            mode: Some("canary".to_string()),
            dropin_present: true,
            route: Some("off-campus (vpn off)".to_string()),
            hub_reachable: Some(false),
            rtt_ms: None,
            linger: None,
            detail: None,
        };
        let doc_standby = evaluate_wg_doctor(&standby);
        assert_eq!(doc_standby.status, "ok");
        assert_eq!(doc_standby.state, "standby");
        assert!(doc_standby.issues.is_empty());

        let responder_down = WgStatusReport {
            machine: "workstation".to_string(),
            role: Some("responder".to_string()),
            state: "warn".to_string(),
            active: true,
            enabled: true,
            service_state: "active".to_string(),
            unit_present: true,
            sing_box: Some("/usr/bin/sing-box".to_string()),
            key_present: true,
            topology_present: true,
            address: Some("100.64.0.2/32".to_string()),
            mtu: Some(1280),
            local_ssh_port: Some(28022),
            mode: None,
            dropin_present: false,
            route: Some("campus LAN (eno1)".to_string()),
            hub_reachable: Some(false),
            rtt_ms: None,
            linger: Some("no".to_string()),
            detail: None,
        };
        let doc_resp = evaluate_wg_doctor(&responder_down);
        assert_eq!(doc_resp.status, "warn");
        assert_eq!(doc_resp.hub_reachable, Some(false));
        assert!(doc_resp.issues.iter().any(|i| i.contains("Linger=no")));
        assert!(doc_resp.issues.iter().any(|i| i.contains("unreachable")));

        // Responder stays green `ok` when laptop is asleep/offline (rtt_ms: None) as long as
        // hub is reachable, linger is yes, and responder drop-in is present.
        let responder_laptop_asleep = WgStatusReport {
            machine: "workstation".to_string(),
            role: Some("responder".to_string()),
            state: "on".to_string(),
            active: true,
            enabled: true,
            service_state: "active".to_string(),
            unit_present: true,
            sing_box: Some("/usr/bin/sing-box".to_string()),
            key_present: true,
            topology_present: true,
            address: Some("100.64.0.2/32".to_string()),
            mtu: Some(1280),
            local_ssh_port: Some(28023),
            mode: None,
            dropin_present: true,
            route: Some("campus LAN (eno1)".to_string()),
            hub_reachable: Some(true),
            rtt_ms: None,
            linger: Some("yes".to_string()),
            detail: None,
        };
        let doc_asleep = evaluate_wg_doctor(&responder_laptop_asleep);
        assert_eq!(doc_asleep.status, "ok", "{:?}", doc_asleep.issues);
        assert!(doc_asleep.issues.is_empty());
    }
}
