//! EasyTier control plane. The system launcher owns runtime configuration;
//! the status probe never reads the manifest or requests identity material.
use crate::infra::{home_dir, in_agent_jail};
use crate::model::{MeshDoctorCheck, Trust};
use crate::process::capture;
use anyhow::{Context, Result, bail, ensure};
use clap::Subcommand;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File, OpenOptions};
use std::io::{ErrorKind, Read, Write};
use std::net::{Ipv4Addr, Ipv6Addr};
use std::os::fd::AsRawFd;
use std::os::unix::fs::{DirBuilderExt, FileTypeExt, MetadataExt, OpenOptionsExt};
use std::path::{Component, Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

const PERSONAL: &str = ".local/share/dotfiles/personal/mesh";
const STATE: &str = ".local/state/dotfiles/mesh";
pub(crate) use crate::ssh_config::MESH_DROPIN as DROPIN;
pub(crate) const CORE: &str = "/usr/local/libexec/dotfiles/easytier-core";
const DROPIN_HEADER: &str = "# Managed by dotfiles network mesh";
const CLI: &str = ".local/opt/dotfiles/easytier/current/easytier-cli";
const MAX_MANIFEST: u64 = 1024 * 1024;

#[derive(Debug, Subcommand)]
pub enum MeshAction {
    /// Show EasyTier mesh status, relays, and peer routes (read-only)
    Status {
        #[arg(long)]
        json: bool,
    },
    /// Generate a private starter manifest and public relay example offline
    Init,
    /// Start EasyTier mesh (mesh0) and enable mesh SSH aliases
    On,
    /// Stop EasyTier mesh and restore normal SSH routing
    Off,
    /// Toggle saved EasyTier mesh auto-start intent (on/off)
    Toggle,
    /// Restart the EasyTier mesh service without changing saved intent
    Restart,
    /// Show recent EasyTier mesh systemd logs
    Logs {
        #[arg(short = 'n', long, default_value_t = 30)]
        lines: usize,
    },
    #[command(hide = true)]
    RefreshSsh,
}

fn uid() -> u32 {
    // SAFETY: getuid has no preconditions.
    unsafe { libc::getuid() }
}

pub(crate) fn unit_name() -> Option<String> {
    // Reentrant getpwuid(getuid()): doctor also runs NSS lookups on other threads.
    let (name, _) = crate::infra::passwd_entry(uid())?;
    let user = String::from_utf8(name).ok()?;
    safe_token(&user).then(|| format!("dotfiles-mesh@{user}.service"))
}

fn safe_token(s: &str) -> bool {
    !s.is_empty()
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
}

fn valid_name(s: &str) -> bool {
    safe_token(s) && !s.starts_with('-') && !s.contains('.')
}

fn valid_relay(uri: &str) -> bool {
    let Some((host, port)) = uri
        .strip_prefix("tcp://")
        .or_else(|| uri.strip_prefix("udp://"))
        .and_then(|hp| hp.rsplit_once(':'))
    else {
        return false;
    };
    if port.starts_with('0')
        || !port.bytes().all(|b| b.is_ascii_digit())
        || port.parse::<u16>().is_err()
    {
        return false;
    }
    if let Some(addr) = host.strip_prefix('[').and_then(|h| h.strip_suffix(']')) {
        return !addr.contains('.') && addr.parse::<Ipv6Addr>().is_ok();
    }
    if host.bytes().all(|b| b.is_ascii_digit() || b == b'.') {
        return host.parse::<Ipv4Addr>().is_ok();
    }
    host.len() <= 253
        && host.split('.').all(|label| {
            (1..=63).contains(&label.len())
                && !label.starts_with('-')
                && !label.ends_with('-')
                && label
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'-')
        })
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Manifest {
    schema_version: u32,
    relay_peers: Vec<String>,
    identity: Identity,
    nodes: BTreeMap<String, Node>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Identity {
    network_name: String,
    network_secret: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Node {
    ipv4: String,
    ssh_port: Option<u16>,
    #[serde(default)]
    proxies: BTreeMap<String, Proxy>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Proxy {
    cidr: String,
    mapped: String,
}

fn cidr(raw: &str) -> Option<(Ipv4Addr, u8)> {
    let (addr, bits) = raw.split_once('/')?;
    let prefix = bits.parse::<u8>().ok()?;
    if prefix > 32 || bits != prefix.to_string() {
        return None;
    }
    Some((addr.parse().ok()?, prefix))
}

fn proxy_ip(raw: &str) -> Result<Ipv4Addr> {
    let Some((addr, 32)) = cidr(raw) else {
        bail!("mesh proxy requires an IPv4 /32")
    };
    Ok(addr)
}

fn parse_manifest(text: &str, local: &str) -> Result<Manifest> {
    ensure!(
        !text.starts_with('\u{feff}'),
        "unexpected BOM in mesh manifest"
    );
    // Never propagate TOML diagnostics: they can include the original source.
    let m: Manifest =
        basic_toml::from_str(text).map_err(|_| anyhow::anyhow!("invalid mesh manifest format"))?;
    ensure!(
        m.schema_version == 1 && m.nodes.contains_key(local),
        "expected mesh schema 1 and a node for the deployed host"
    );
    ensure!(
        !m.relay_peers.is_empty() && m.relay_peers.iter().all(|p| valid_relay(p)),
        "invalid mesh relay peers"
    );
    for (key, min) in [
        (&m.identity.network_name, 32),
        (&m.identity.network_secret, 64),
    ] {
        ensure!(
            key.len() >= min && key.bytes().all(|b| b.is_ascii_hexdigit()),
            "invalid mesh identity"
        );
    }

    // OpenSSH matches Host patterns case-insensitively. Reserve all generated aliases, too.
    let mut aliases = BTreeSet::new();
    let mut reserve = |name: &str| -> Result<()> {
        let name = name.to_ascii_lowercase();
        ensure!(
            valid_name(&name)
                && !name.ends_with("-campus")
                && ["", "-mesh", "-bulk"]
                    .iter()
                    .all(|suffix| aliases.insert(format!("{name}{suffix}"))),
            "invalid, reserved or duplicate mesh alias"
        );
        Ok(())
    };
    let mut nodes = BTreeSet::new();
    let mut networks = BTreeSet::new();
    let mut physical = BTreeSet::new();
    let mut mapped = BTreeSet::new();
    for (name, node) in &m.nodes {
        reserve(name)?;
        let (ip, prefix) = cidr(&node.ipv4).context("invalid mesh node CIDR")?;
        ensure!(
            (16..=30).contains(&prefix) && nodes.insert(ip) && node.ssh_port != Some(0),
            "invalid or duplicate mesh node address or port"
        );
        let mask = u32::MAX << (32 - prefix);
        networks.insert((u32::from(ip) & mask, mask));
        for (alias, proxy) in &node.proxies {
            reserve(alias)?;
            physical.insert(proxy_ip(&proxy.cidr)?);
            ensure!(
                mapped.insert(proxy_ip(&proxy.mapped)?),
                "duplicate mesh proxy mapping"
            );
        }
    }
    ensure!(
        physical.is_disjoint(&mapped)
            && physical.union(&mapped).all(|ip| {
                !networks
                    .iter()
                    .any(|(net, mask)| u32::from(*ip) & mask == *net)
            }),
        "mesh proxy routes overlap"
    );
    Ok(m)
}

// Pin every directory while walking to the next component. O_NOFOLLOW on
// just the last component would still accept a substituted parent directory.
fn child(dir: &File, name: &str) -> PathBuf {
    PathBuf::from(format!("/proc/self/fd/{}", dir.as_raw_fd())).join(name)
}

fn secure_dir(base: &Path, relative: &Path, create: bool) -> Result<File> {
    let open = |p: &Path| {
        OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_PATH)
            .open(p)
    };
    let verify = |dir: &File, path: &Path| -> Result<()> {
        let meta = dir.metadata()?;
        ensure!(
            meta.uid() == 0 || meta.uid() == uid(),
            "unsafe mesh directory owner: {}",
            path.display()
        );
        ensure!(
            meta.mode() & 0o022 == 0,
            "unsafe mesh directory permissions; run `chmod go-w {}`",
            path.display()
        );
        Ok(())
    };
    let mut dir = open(base)?;
    let mut current = base.to_path_buf();
    verify(&dir, &current)?;
    for part in relative.components() {
        let Component::Normal(name) = part else {
            bail!("invalid mesh path")
        };
        let path = child(&dir, name.to_str().context("invalid mesh directory")?);
        if create {
            match fs::DirBuilder::new().mode(0o700).create(&path) {
                Err(e) if e.kind() != ErrorKind::AlreadyExists => return Err(e.into()),
                _ => {}
            }
        }
        dir = open(&path)?;
        current.push(name);
        verify(&dir, &current)?;
    }
    Ok(dir)
}

fn open_manifest(base: &Path, relative: &Path) -> Result<File> {
    let dir = secure_dir(base, relative, false)?;
    let f = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(child(&dir, "manifest.toml"))?;
    let meta = f.metadata()?;
    ensure!(
        meta.is_file() && meta.uid() == uid() && meta.mode() & 0o7777 == 0o600,
        "mesh manifest must be a regular file owned by you with mode 0600"
    );
    Ok(f)
}

fn manifest_file(home: &Path) -> Result<File> {
    open_manifest(
        Path::new("/"),
        home.strip_prefix("/")?.join(PERSONAL).as_path(),
    )
}

fn load_manifest(home: &Path, host: &str) -> Result<Manifest> {
    let mut text = String::new();
    manifest_file(home)
        .context("cannot open personal mesh manifest")?
        .take(MAX_MANIFEST + 1)
        .read_to_string(&mut text)?;
    ensure!(text.len() as u64 <= MAX_MANIFEST, "mesh manifest too large");
    parse_manifest(&text, host)
}

pub(crate) fn relay_config_present(home: &Path) -> Result<bool> {
    let check = || -> Result<()> {
        // Walk from / allowing root-owned sticky parents (e.g. /tmp in tests) above $HOME.
        let mut dir = OpenOptions::new().read(true)
            .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_PATH).open("/")?;
        let mut rel = PathBuf::new();
        let home_depth = home.strip_prefix("/")?.components().count();
        for (i, part) in home.strip_prefix("/")?.join(".config/dotfiles/mesh-relay").components().enumerate() {
            let Component::Normal(name) = part else { bail!("invalid mesh-relay path") };
            rel.push(name);
            dir = OpenOptions::new().read(true)
                .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_PATH)
                .open(child(&dir, name.to_str().context("invalid mesh-relay path")?))?;
            let meta = dir.metadata()?;
            let sticky_root = i + 1 < home_depth && meta.uid() == 0 && meta.mode() & 0o1000 != 0;
            ensure!(meta.uid() == 0 || meta.uid() == uid(), "unsafe mesh-relay directory owner");
            ensure!(meta.mode() & 0o022 == 0 || sticky_root, "unsafe mesh-relay directory permissions");
        }
        let meta = dir.metadata()?;
        ensure!(meta.uid() == uid() && meta.mode() & 0o7777 == 0o700,
            "mesh-relay directory must be owned by you with mode 0700");
        let file = OpenOptions::new().read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(child(&dir, "relay.toml"))?;
        let meta = file.metadata()?;
        ensure!(meta.is_file() && meta.uid() == uid() && meta.mode() & 0o7777 == 0o600,
            "relay.toml must be a regular file owned by you with mode 0600");
        Ok(())
    };
    match check() {
        Ok(()) => Ok(true),
        Err(e) if e.downcast_ref::<std::io::Error>().is_some_and(|e| e.kind() == ErrorKind::NotFound) => Ok(false),
        Err(e) => Err(e.context("unsafe ~/.config/dotfiles/mesh-relay/relay.toml (require safe ancestors, no symlinks, 0700 directory and 0600 file)")),
    }
}

pub fn check_mesh_secret_permissions(home: &Path, in_jail: bool) -> Vec<String> {
    let dir = home.join(PERSONAL);
    let path = dir.join("manifest.toml");
    let mut issues = Vec::new();
    if in_jail
        && [dir.as_path(), path.as_path()]
            .iter()
            .any(|p| fs::symlink_metadata(p).is_ok_and(|m| m.file_type().is_char_device()))
    {
        return issues;
    }
    if let Ok(meta) = fs::symlink_metadata(&dir)
        && (!meta.is_dir() || meta.uid() != uid() || meta.mode() & 0o077 != 0)
    {
        issues.push(format!("~/{PERSONAL} must be a private directory (0700)"));
    }
    match fs::symlink_metadata(path) {
        Err(e) if e.kind() == ErrorKind::NotFound => {}
        Ok(meta)
            if meta.is_file()
                && meta.uid() == uid()
                && meta.mode() & 0o7777 == 0o600
                && secure_dir(home, Path::new(PERSONAL), false).is_ok() => {}
        _ => issues.push(format!(
            "~/{PERSONAL}/manifest.toml requires mode 0600, safe ancestors and no symlinks"
        )),
    }
    if !in_jail
        && !matches!(fs::symlink_metadata(home.join(".config/dotfiles/mesh-relay")), Err(e) if e.kind() == ErrorKind::NotFound)
        && let Err(e) = relay_config_present(home)
    {
        issues.push(format!("{e:#}"));
    }
    issues
}

fn random_hex(bytes: usize) -> Result<String> {
    let mut buf = vec![0; bytes];
    File::open("/dev/urandom")?.read_exact(&mut buf)?;
    Ok(buf.iter().map(|b| format!("{b:02x}")).collect())
}

fn create_private(path: &Path, contents: &str) -> Result<()> {
    let mut file = OpenOptions::new()
        .create_new(true)
        .write(true)
        .mode(0o600)
        .open(path)?;
    if let Err(err) = file
        .write_all(contents.as_bytes())
        .and_then(|_| file.sync_all())
    {
        let _ = fs::remove_file(path);
        return Err(err.into());
    }
    Ok(())
}

fn replace_private(dir: &File, name: &str, contents: &str) -> Result<()> {
    let path = child(dir, name);
    match fs::symlink_metadata(&path) {
        Ok(meta) => ensure!(
            meta.is_file() && meta.uid() == uid(),
            "refusing to replace unsafe {name}"
        ),
        Err(err) if err.kind() == ErrorKind::NotFound => {}
        Err(err) => return Err(err.into()),
    }
    let tmp = child(dir, &format!(".{name}.{}", random_hex(8)?));
    create_private(&tmp, contents)?;
    if let Err(err) = fs::rename(&tmp, path) {
        let _ = fs::remove_file(tmp);
        return Err(err.into());
    }
    Ok(())
}

fn init(home: &Path) -> Result<()> {
    if let Some(host) = deployed_target(home)? {
        ensure!(
            host.trust == Trust::Personal,
            "mesh init requires a personal target"
        );
    }
    if let Some(data) = read_reconcile(home)? {
        ensure!(
            data["kind"] == "host" && data["trust"] == "personal",
            "mesh init requires a personal host in reconcile.json"
        );
    }
    let dir = secure_dir(home, Path::new(PERSONAL), true)?;
    let meta = dir.metadata()?;
    ensure!(
        meta.uid() == uid() && meta.mode() & 0o7777 == 0o700,
        "personal mesh directory must have mode 0700"
    );
    let manifest = child(&dir, "manifest.toml");
    let relay = child(&dir, "relay.toml.example");
    for file in [&manifest, &relay] {
        ensure!(
            matches!(fs::symlink_metadata(file), Err(e) if e.kind() == ErrorKind::NotFound),
            "refusing to overwrite manifest.toml or relay.toml.example"
        );
    }
    let name = random_hex(16)?;
    let client = format!(
        r#"schema_version = 1
# Add a TCP relay peer only if UDP is blocked.
relay_peers = ["udp://relay.invalid:12345"]

[identity]
network_name = "{name}"
network_secret = "{}"

[nodes.anchor]
ipv4 = "100.64.10.2/24"

[nodes.portable]
ipv4 = "100.64.10.3/24"
"#,
        random_hex(32)?
    );
    let example = format!(
        r#"instance_name = "edge-relay"
hostname = "relay"
dhcp = false
listeners = ["tcp://0.0.0.0:12345", "udp://0.0.0.0:12345"]

[network_identity]
network_name = "relay-local-{}"
network_secret = "{}"

[flags]
no_tun = true
private_mode = false
relay_all_peer_rpc = false
enable_relay_foreign_network_kcp = true
relay_network_whitelist = "{name}"
"#,
        random_hex(16)?,
        random_hex(32)?
    );
    create_private(&manifest, &client)?;
    if let Err(err) = create_private(&relay, &example) {
        let _ = fs::remove_file(manifest);
        return Err(err);
    }
    println!(
        "Edit node names, relay endpoint and ports in ~/{PERSONAL}/manifest.toml.\nOnly relay.toml.example belongs on the relay; bind RPC to loopback with -r and --rpc-portal-whitelist.\ndotfiles overlay add --tier personal ~/{PERSONAL}/manifest.toml"
    );
    Ok(())
}

fn ssh_user_with(
    alias: &str,
    lookup: impl Fn(&str) -> Option<crate::ssh_config::SshHostConfig>,
) -> Option<String> {
    // The existing mesh drop-in can shadow a changed User on the default alias.
    // An unconfigured -campus alias echoes its own name and the local login.
    let campus = format!("{alias}-campus");
    for candidate in [campus.as_str(), alias] {
        let Some(config) = lookup(candidate) else {
            continue;
        };
        if candidate == campus
            && (config.hostname.is_empty() || config.hostname.eq_ignore_ascii_case(candidate))
        {
            continue;
        }
        if let Some(user) = config.user.filter(|s| safe_token(s)) {
            return Some(user);
        }
    }
    None
}

fn compile_ssh(m: &Manifest, local: &str, user: impl Fn(&str) -> Option<String>) -> Result<String> {
    let mut out = format!("{DROPIN_HEADER}\n");
    let mut emit = |alias: &str, ip: Ipv4Addr, port: u16| {
        let login = user(alias).filter(|s| safe_token(s));
        for suffix in ["", "-mesh", "-bulk"] {
            out.push_str(&format!(
                "\nHost {alias}{suffix}\n    HostName {ip}\n    Port {port}\n"
            ));
            // Let later Host blocks supply the bare alias's current login.
            if !suffix.is_empty()
                && let Some(login) = &login
            {
                out.push_str(&format!("    User {login}\n"));
            }
            out.push_str(&format!("    HostKeyAlias {alias}\n    ProxyJump none\n    ProxyCommand none\n    ConnectTimeout 4\n"));
            if suffix == "-bulk" {
                out.push_str("    ControlMaster no\n    ControlPath none\n");
            } else {
                out.push_str("    ControlPath ~/.ssh/cm-mesh-%C\n");
            }
        }
    };
    for (name, node) in &m.nodes {
        if name == local {
            continue;
        }
        emit(
            name,
            cidr(&node.ipv4).context("invalid node address")?.0,
            node.ssh_port.unwrap_or(22),
        );
        for (alias, proxy) in &node.proxies {
            emit(alias, proxy_ip(&proxy.mapped)?, 22);
        }
    }
    Ok(out)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum MeshIntent {
    Auto,
    On,
    Off,
}

impl MeshIntent {
    fn from_home(home: &Path) -> Result<Self> {
        match secure_dir(home, Path::new(STATE), false) {
            Ok(dir) => Self::read(&dir),
            Err(e)
                if e.downcast_ref::<std::io::Error>()
                    .is_some_and(|io| io.kind() == ErrorKind::NotFound) =>
            {
                Ok(Self::Auto)
            }
            Err(e) => Err(e),
        }
    }

    fn read(state: &File) -> Result<Self> {
        let f = match OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(child(state, "enabled"))
        {
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(Self::Auto),
            r => r?,
        };
        let meta = f.metadata()?;
        ensure!(
            meta.is_file()
                && meta.uid() == uid()
                && meta.mode() & 0o7777 == 0o600
                && meta.len() <= 64,
            "unsafe mesh intent file (expected mode 0600)"
        );
        let mut text = String::new();
        f.take(65).read_to_string(&mut text)?;
        ensure!(text.len() <= 64, "oversized mesh intent");
        match text.trim().to_ascii_lowercase().as_str() {
            "on" | "1" | "true" => Ok(Self::On),
            "off" | "0" | "false" => Ok(Self::Off),
            "auto" => Ok(Self::Auto),
            _ => bail!("invalid mesh intent"),
        }
    }

    fn toggle(self) -> MeshAction {
        if self == Self::Off {
            MeshAction::On
        } else {
            MeshAction::Off
        }
    }
}

fn service_action(unit: &str, action: &str) -> Result<()> {
    let result = Command::new("systemctl").args([action, unit]).status();
    ensure!(
        result.is_ok_and(|s| s.success()),
        "systemctl {action} failed; check polkit authorization or run `sudo systemctl {action} {unit}`"
    );
    Ok(())
}

fn managed_dropin(path: &Path) -> Result<bool> {
    let meta = match path.symlink_metadata() {
        Err(err) if err.kind() == ErrorKind::NotFound => return Ok(false),
        result => result?,
    };
    const REFUSE: &str = "refusing to modify unmanaged 10-dotfiles-mesh.conf";
    ensure!(meta.is_file() && meta.uid() == uid(), REFUSE);
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)?;
    let opened = file.metadata()?;
    ensure!(
        (opened.dev(), opened.ino()) == (meta.dev(), meta.ino()),
        REFUSE
    );
    let mut header = Vec::new();
    file.take(DROPIN_HEADER.len() as u64 + 1)
        .read_to_end(&mut header)?;
    ensure!(
        header.strip_suffix(b"\n").unwrap_or(&header) == DROPIN_HEADER.as_bytes(),
        REFUSE
    );
    Ok(true)
}

fn remove_ssh(home: &Path) -> Result<()> {
    let path = home.join(DROPIN);
    if !path.is_symlink() && !path.try_exists()? {
        return Ok(());
    }
    let dir = secure_dir(home, Path::new(".ssh/config.d"), false)?;
    let path = child(&dir, "10-dotfiles-mesh.conf");
    if managed_dropin(&path)? {
        fs::remove_file(path)?;
    }
    Ok(())
}

fn deployed_target(home: &Path) -> Result<Option<crate::model::ResolvedTarget>> {
    let path = home.join(".config/dotfiles/context.json");
    match path.symlink_metadata() {
        Err(err) if err.kind() == ErrorKind::NotFound => return Ok(None),
        result => {
            result.context("cannot inspect context.json")?;
        }
    }
    let data =
        crate::infra::read_context_data(&path).context("invalid or unreadable context.json")?;
    Ok(Some(data.active_target()?))
}

enum HostSelection {
    Selected(String),
    Unselected,
    Unknown(String),
}

fn selected_host(home: &Path) -> HostSelection {
    match deployed_target(home) {
        Ok(Some(host))
            if !host.is_profile
                && host.trust == Trust::Personal
                && host.manage_system
                && host.mesh() =>
        {
            HostSelection::Selected(host.name)
        }
        Ok(Some(_)) => HostSelection::Unselected,
        Ok(None) => HostSelection::Unknown("missing context.json".into()),
        Err(err) => HostSelection::Unknown(err.to_string()),
    }
}

fn read_reconcile(home: &Path) -> Result<Option<serde_json::Value>> {
    crate::infra::read_config_file(&home.join(".config/dotfiles/reconcile.json"), 0o022)?
        .map(|raw| serde_json::from_slice(&raw).context("invalid reconcile.json"))
        .transpose()
}

fn verify_reconcile(home: &Path, host: &str) -> Result<()> {
    let data = read_reconcile(home)?.context("missing reconcile.json; run `dotfiles sync`")?;
    ensure!(
        data["schema_version"] == 3
            && data["kind"] == "host"
            && data["target"] == host
            && data["host"] == host
            && data["trust"] == "personal"
            && data["manage_system"] == true
            && data["mesh"] == true
            && data["bundles"]
                .as_array()
                .is_some_and(|list| list.iter().any(|b| b == "mesh")
                    && list
                        .iter()
                        .all(|b| b.as_str().is_some_and(|s| !s.trim().is_empty()))),
        "reconcile.json disagrees with deployed mesh selection; run `dotfiles sync`"
    );
    Ok(())
}

// Type=simple may report active as soon as the launcher forks. Require two
// consecutive ready samples, not a remote peer or a successful start job alone.
fn wait_ready(mut sample: impl FnMut(Duration) -> Option<(String, bool)>) -> bool {
    let deadline = Instant::now() + Duration::from_millis(1500);
    let mut previous = false;
    while let Some(remaining) = deadline.checked_duration_since(Instant::now()) {
        let Some((state, up)) = sample(remaining) else {
            return false;
        };
        if matches!(state.as_str(), "failed" | "inactive") {
            return false;
        }
        let ready = state == "active" && up;
        if previous && ready {
            return true;
        }
        previous = ready;
        std::thread::sleep(
            Duration::from_millis(100).min(deadline.saturating_duration_since(Instant::now())),
        );
    }
    false
}

fn mesh_ready(unit: &str) -> bool {
    wait_ready(|budget| {
        let (rc, state, _) = capture(Command::new("systemctl").args(["is-active", unit]), budget)?;
        Some((state, rc == 0 && crate::platform::read_iface_up("mesh0")))
    })
}

fn control(home: &Path, action: MeshAction) -> Result<()> {
    control_with(
        home,
        action,
        load_manifest,
        |unit| crate::platform::unit_is_active(unit, false).1,
        service_action,
        mesh_ready,
        |alias| ssh_user_with(alias, |candidate| crate::ssh_config::resolve(home, candidate)),
    )
}

fn control_with(
    home: &Path,
    action: MeshAction,
    load: impl Fn(&Path, &str) -> Result<Manifest>,
    service_state: impl Fn(&str) -> String,
    change: impl Fn(&str, &str) -> Result<()>,
    ready: impl Fn(&str) -> bool,
    user: impl Fn(&str) -> Option<String>,
) -> Result<()> {
    // Avoid creating state on unauthorized hosts. Read the manifest only under lock.
    if matches!(action, MeshAction::On) {
        ensure!(
            matches!(selected_host(home), HostSelection::Selected(_)),
            "mesh requires a deployed personal host with manageSystem and the mesh bundle"
        );
    }
    let state = secure_dir(home, Path::new(STATE), true)?;
    let lock = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(child(&state, "lifecycle.lock"))?;
    let meta = lock.metadata()?;
    ensure!(
        meta.is_file() && meta.uid() == uid(),
        "unsafe mesh lifecycle lock"
    );
    lock.lock()?;
    let action = match action {
        MeshAction::Toggle => MeshIntent::read(&state)?.toggle(),
        other => other,
    };
    if matches!(action, MeshAction::Off) {
        remove_ssh(home)?;
        replace_private(&state, "enabled", "off\n")?;
        let unit = unit_name().context("cannot identify mesh service user")?;
        return match service_state(&unit).as_str() {
            "inactive" | "deactivating" => Ok(()),
            "active" | "activating" | "failed" | "reloading" | "refreshing" => {
                change(&unit, "stop")
            }
            _ => bail!("cannot determine {unit} state; verify with systemctl status {unit}"),
        };
    }
    let refresh = matches!(action, MeshAction::RefreshSsh);
    let selection = selected_host(home);
    if refresh
        && (matches!(selection, HostSelection::Unselected)
            || MeshIntent::read(&state)? == MeshIntent::Off)
    {
        return remove_ssh(home);
    }
    if matches!(action, MeshAction::Restart) && MeshIntent::read(&state)? == MeshIntent::Off {
        bail!("mesh is off; run `dotfiles network mesh on`");
    }
    let local = match selection {
        HostSelection::Selected(host) => host,
        HostSelection::Unselected => {
            bail!("mesh requires a deployed personal host with manageSystem and the mesh bundle")
        }
        HostSelection::Unknown(reason) => bail!("cannot determine mesh selection: {reason}"),
    };
    let unit = unit_name().context("cannot identify mesh service user")?;
    let existing = managed_dropin(&home.join(DROPIN))?;
    if refresh && !existing && (service_state(&unit) != "active" || !ready(&unit)) {
        return Ok(());
    }
    verify_reconcile(home, &local)?;
    let m = load(home, &local)?;
    if !refresh {
        let verb = if matches!(action, MeshAction::On) {
            replace_private(&state, "enabled", "on\n")?;
            "start"
        } else {
            "restart"
        };
        change(&unit, verb)?;
        ensure!(
            ready(&unit),
            "{unit} or mesh0 not ready; check `dotfiles network mesh logs`"
        );
    }
    let config = compile_ssh(&m, &local, user)?;
    let ssh = secure_dir(home, Path::new(".ssh/config.d"), true)?;
    managed_dropin(&child(&ssh, "10-dotfiles-mesh.conf"))?;
    replace_private(&ssh, "10-dotfiles-mesh.conf", &config)
}

// Project only known, validated fields into status. Never serialize a raw CLI
// response, stderr, manifest, or config, even when a probe fails.
#[derive(Debug, Clone, Default, Serialize)]
pub struct MeshStatusReport {
    pub intent: Option<MeshIntent>,
    pub state: String,
    pub interface: bool,
    pub ssh: bool,
    // Detect both atomic replacement and in-place edits without reading SSH config.
    #[serde(skip)]
    pub(crate) ssh_revision: Option<(u64, i64, i64)>,
    pub rpc_partial: bool,
    pub local: Option<MeshLocalInfo>,
    pub peers: Vec<MeshPeerInfo>,
    pub relays: Vec<MeshRelayInfo>,
}

#[derive(Debug, Clone, Serialize)]
pub struct MeshLocalInfo {
    pub hostname: String,
    pub ipv4: Ipv4Addr,
    pub version: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct MeshPeerInfo {
    pub hostname: String,
    pub ipv4: Ipv4Addr,
    pub route: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub relay: Option<String>,
    pub rtt_ms: Option<f64>,
    pub proxy_cidrs: Vec<String>,
}

impl MeshPeerInfo {
    pub fn route_label(&self, display: impl FnOnce(&str) -> String) -> String {
        if self.route == "mesh-relay" && let Some(relay) = &self.relay {
            format!("mesh-relay (via {})", display(relay))
        } else {
            self.route.to_owned()
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct MeshRelayInfo {
    pub name: String,
    pub rtt_ms: Option<f64>,
}

fn label(s: &str) -> String {
    if safe_token(s)
        && !s
            .as_bytes()
            .windows(64)
            .any(|w| w.iter().all(u8::is_ascii_hexdigit))
    {
        s.to_owned()
    } else {
        String::new()
    }
}

fn rpc_ip(row: &serde_json::Value) -> Option<Ipv4Addr> {
    let s = row["ipv4"].as_str()?;
    s.parse().ok().or_else(|| cidr(s).map(|v| v.0))
}

pub fn is_mesh_proxy_ip(ip: Ipv4Addr) -> bool {
    matches!(ip.octets(), [100, 64, 11, _])
}

pub fn is_mesh_ip(ip: Ipv4Addr) -> bool {
    matches!(ip.octets(), [100, 64, 10, _]) || is_mesh_proxy_ip(ip)
}

impl MeshStatusReport {
    pub fn active(&self) -> bool {
        self.state == "active" && self.interface
    }

    pub fn degraded(&self) -> bool {
        matches!(self.state.as_str(), "activating" | "failed")
            || (self.state == "active" && (!self.interface || !self.ssh || self.rpc_partial))
    }

    pub fn proxy_anchor(&self, ip: Ipv4Addr) -> Option<&MeshPeerInfo> {
        self.peers
            .iter()
            .find(|p| p.proxy_cidrs.iter().any(|raw| cidr(raw) == Some((ip, 32))))
    }

    pub fn intent_label(&self) -> &'static str {
        match self.intent {
            Some(MeshIntent::Auto) => "auto",
            Some(MeshIntent::On) => "on",
            Some(MeshIntent::Off) => "off",
            None => "unknown",
        }
    }

    fn parse_rpc(
        &mut self,
        peers: &[serde_json::Value],
        routes: &[serde_json::Value],
        routes_ok: bool,
    ) {
        use serde_json::Value;
        self.rpc_partial = !routes_ok || peers.is_empty();
        let routes: BTreeMap<_, _> = routes
            .iter()
            .filter_map(|row| Some((rpc_ip(row)?, row)))
            .collect();
        for row in peers {
            let name = row["hostname"].as_str().unwrap_or_default();
            let cost = row["cost"].as_str().unwrap_or_default();
            let ip = rpc_ip(row);
            let mut rtt_ms = row["lat_ms"]
                .as_f64()
                .or_else(|| row["lat_ms"].as_str()?.parse().ok())
                .filter(|n| n.is_finite() && *n >= 0.);
            if cost == "Local" {
                self.local = ip.map(|ipv4| MeshLocalInfo {
                    ipv4,
                    hostname: label(name),
                    version: label(row["version"].as_str().unwrap_or_default()),
                });
            } else if row["ipv4"] == "" || name.starts_with("PublicServer_") {
                self.relays.push(MeshRelayInfo {
                    name: label(name.strip_prefix("PublicServer_").unwrap_or(name)),
                    rtt_ms,
                });
            } else if let Some(ipv4) = ip {
                let route = routes.get(&ipv4).copied().unwrap_or(&Value::Null);
                let mut relay = None;
                let kind = if cost == "p2p" {
                    "mesh-direct"
                } else if cost.starts_with("relay") {
                    // v2.7.2 adds a synthetic metric to foreign relay paths.
                    if !routes_ok || route.is_null() {
                        self.rpc_partial = true;
                        rtt_ms = None;
                    } else if let Some(hop) = ["next_hop_hostname_lat_first", "next_hop_hostname"]
                        .into_iter()
                        .find_map(|key| route[key].as_str().filter(|s| !matches!(*s, "" | "-")))
                    {
                        let public = hop.strip_prefix("PublicServer_");
                        if public.is_some() && let Some(ms) = &mut rtt_ms && *ms >= 500. {
                            *ms -= 500.;
                        }
                        if !matches!(hop, "Local" | "DIRECT") {
                            let name = label(public.unwrap_or(hop));
                            relay = (!name.is_empty()).then_some(name);
                        }
                    }
                    "mesh-relay"
                } else {
                    "mesh"
                };
                let proxy_cidrs = route["proxy_cidrs"]
                    .as_str()
                    .unwrap_or_default()
                    .split(|c: char| c == ',' || c.is_whitespace())
                    .filter_map(|token| {
                        // v2.7.2 omits the prefix on single-host proxy routes.
                        if matches!(cidr(token), Some((_, 32))) {
                            Some(token.to_owned())
                        } else {
                            token.parse::<Ipv4Addr>().ok().map(|ip| format!("{ip}/32"))
                        }
                    })
                    .collect();
                self.peers.push(MeshPeerInfo {
                    ipv4,
                    hostname: label(name),
                    route: kind,
                    relay,
                    rtt_ms,
                    proxy_cidrs,
                });
            }
        }
    }
}

pub fn collect_mesh(selected: bool) -> Option<MeshStatusReport> {
    selected.then(|| probe(&home_dir()))
}

pub fn collect_mesh_bootstrap(selected: bool) -> Option<MeshStatusReport> {
    selected.then(|| bootstrap(&home_dir()))
}

fn bootstrap(home: &Path) -> MeshStatusReport {
    let ssh = home.join(DROPIN).metadata().ok().filter(|m| m.is_file());
    MeshStatusReport {
        intent: MeshIntent::from_home(home).ok(),
        state: "checking".into(),
        interface: crate::platform::read_iface_up("mesh0"),
        ssh: ssh.is_some(),
        ssh_revision: ssh.map(|m| (m.ino(), m.ctime(), m.ctime_nsec())),
        ..Default::default()
    }
}

// Recognize direct includes of the managed file or its config.d glob.
// Do not follow arbitrary includes or execute Match commands during bootstrap.
fn includes_mesh_dropin(home: &Path, config: &str) -> bool {
    let ssh = home.join(".ssh");
    let target = home.join(DROPIN);
    let Some(name) = target.file_name().and_then(|s| s.to_str()) else {
        return false;
    };
    let mut global = true;
    for line in config.lines() {
        let line = line.split('#').next().unwrap_or_default().trim();
        let Some((key, args)) = line.split_once([' ', '\t', '=']) else {
            continue;
        };
        let args = args.trim_start_matches([' ', '\t', '=']);
        if key.eq_ignore_ascii_case("host") {
            global = args == "*";
        } else if key.eq_ignore_ascii_case("match") {
            global = args.eq_ignore_ascii_case("all");
        } else if global && key.eq_ignore_ascii_case("include") {
            for arg in args.split_whitespace() {
                let arg = arg.trim_matches(['"', '\'']);
                let pattern = match arg.strip_prefix("~/") {
                    Some(rel) => home.join(rel),
                    None => ssh.join(arg),
                };
                if pattern.parent() != target.parent() {
                    continue;
                }
                if let Some(glob) = pattern.file_name().and_then(|s| s.to_str())
                    && (glob == name
                        || glob.split_once('*').is_some_and(|(prefix, suffix)| {
                            name.strip_prefix(prefix)
                                .is_some_and(|rest| rest.ends_with(suffix))
                        }))
                {
                    return true;
                }
            }
        }
    }
    false
}

// First paint cannot run ssh -G. Read only generated alias/address pairs,
// never the manifest or arbitrary SSH includes.
pub(crate) fn bootstrap_aliases(home: &Path) -> BTreeMap<String, (Ipv4Addr, u16)> {
    if !home.join(DROPIN).is_file() {
        return BTreeMap::new();
    }
    let Ok(Some(config)) = crate::infra::read_config_file(&home.join(".ssh/config"), 0o022) else {
        return BTreeMap::new();
    };
    let Ok(config) = std::str::from_utf8(&config) else {
        return BTreeMap::new();
    };
    if !includes_mesh_dropin(home, config) {
        return BTreeMap::new();
    }
    let Ok(Some(raw)) = crate::infra::read_config_file(&home.join(DROPIN), 0o022) else {
        return BTreeMap::new();
    };
    let Ok(text) = std::str::from_utf8(&raw) else {
        return BTreeMap::new();
    };
    let mut lines = text.lines();
    if lines.next() != Some(DROPIN_HEADER) {
        return BTreeMap::new();
    }
    let mut aliases = BTreeMap::new();
    while let Some(line) = lines.next() {
        if let Some(alias) = line.strip_prefix("Host ")
            && let Some(addr) = lines.next()
            && let Some(ip) = addr
                .trim()
                .strip_prefix("HostName ")
                .and_then(|s| s.parse().ok())
            && let Some(line) = lines.next()
            && let Some(port) = line
                .trim()
                .strip_prefix("Port ")
                .and_then(|s| s.parse().ok())
        {
            aliases.insert(alias.to_ascii_lowercase(), (ip, port));
        }
    }
    aliases
}

fn probe(home: &Path) -> MeshStatusReport {
    let deadline = Instant::now() + Duration::from_millis(190);
    let mut status = bootstrap(home);
    status.state = "unavailable".into();
    if in_agent_jail() {
        return status;
    }
    let Some(unit) = unit_name() else {
        return status;
    };
    let remaining = || deadline.saturating_duration_since(Instant::now());
    let Some((rc, out, _)) = capture(
        Command::new("systemctl").args(["is-active", &unit]),
        remaining().min(Duration::from_millis(80)),
    ) else {
        return status;
    };
    status.state = match out.as_str() {
        "active" if rc == 0 => "active",
        "activating" => "activating",
        "deactivating" => "deactivating",
        "inactive" => "inactive",
        "failed" => "failed",
        _ => "unavailable",
    }
    .into();
    status.rpc_partial = status.state == "active";
    let cli = home.join(CLI);
    if status.state == "active" && cli.is_file() {
        let query = |what: &str| {
            let budget = remaining();
            if budget.is_zero() {
                return None;
            }
            match capture(
                Command::new(&cli).args(["-p", "127.0.0.1:23004", "-o", "json", what]),
                budget,
            ) {
                Some((0, text, _)) => serde_json::from_str::<Vec<serde_json::Value>>(&text).ok(),
                _ => None,
            }
        };
        let (peers, routes) = std::thread::scope(|scope| {
            let peers = scope.spawn(|| query("peer"));
            let routes = query("route");
            (peers.join().unwrap_or_default(), routes)
        });
        status.parse_rpc(
            peers.as_deref().unwrap_or_default(),
            routes.as_deref().unwrap_or_default(),
            routes.is_some(),
        );
    }
    status
}

pub fn evaluate_mesh_doctor(home: &Path, report: Option<&MeshStatusReport>) -> MeshDoctorCheck {
    let report = match report {
        Some(report) if report.state != "checking" => report,
        _ => &probe(home),
    };
    let mut issues = Vec::new();
    if !in_agent_jail() {
        match report.intent {
            None => issues.push("invalid or unreadable mesh intent".into()),
            Some(MeshIntent::Off) => {
                if report.ssh || matches!(report.state.as_str(), "active" | "activating" | "failed")
                {
                    issues.push(
                        "mesh is disabled but still configured; run `dotfiles network mesh off`"
                            .into(),
                    );
                }
            }
            Some(_) => {
                if !home.join(PERSONAL).join("manifest.toml").is_file() {
                    issues.push("mesh manifest missing; deploy the personal overlay or run `dotfiles network mesh init`".into());
                } else if !Path::new(CORE).is_file() {
                    issues.push("mesh core missing; run `dotfiles sync`".into());
                } else if report.state != "active" || !report.interface || !report.ssh {
                    issues.push("mesh service, interface or SSH aliases not ready; run `dotfiles network mesh on`".into());
                }
            }
        }
    }
    MeshDoctorCheck {
        status: if issues.is_empty() { "ok" } else { "warn" }.into(),
        intent: report.intent_label().into(),
        state: report.state.clone(),
        interface: report.interface,
        ssh: report.ssh,
        peers: report.peers.len(),
        issues,
    }
}

pub fn cmd_mesh(action: Option<MeshAction>) -> Result<i32> {
    let home = home_dir();
    let action = action.unwrap_or(MeshAction::Status { json: false });
    if !matches!(action, MeshAction::Status { .. }) {
        ensure!(
            !in_agent_jail(),
            "mesh logs/changes require an unjailed session"
        );
    }
    match action {
        MeshAction::Status { json } => {
            let report = probe(&home);
            if json {
                println!("{}", serde_json::to_string_pretty(&report)?);
            } else {
                println!(
                    "EasyTier mesh: {}  auto-start: {}  mesh0: {}  SSH aliases: {}",
                    report.state,
                    report.intent_label(),
                    if report.interface { "up" } else { "down" },
                    if report.ssh { "active" } else { "fallback" }
                );
                if let Some(local) = report.local {
                    println!("local: {} {} {}", local.hostname, local.ipv4, local.version);
                }
                let rtt =
                    |ms: Option<f64>| ms.map_or_else(|| "-".to_owned(), |ms| format!("{ms:.1} ms"));
                for relay in report.relays {
                    println!("relay: {} {}", relay.name, rtt(relay.rtt_ms));
                }
                for peer in report.peers {
                    println!(
                        "{}: {} {} {} {}",
                        peer.route_label(str::to_owned),
                        peer.hostname,
                        peer.ipv4,
                        rtt(peer.rtt_ms),
                        peer.proxy_cidrs.join(", ")
                    );
                }
            }
        }
        MeshAction::Logs { lines } => {
            let unit = unit_name().context("cannot identify mesh service user")?;
            return Ok(Command::new("journalctl")
                .args(["-u", &unit, "-n", &lines.to_string(), "--no-pager"])
                .status()?
                .code()
                .unwrap_or(1));
        }
        MeshAction::Init => init(&home)?,
        action => control(&home, action)?,
    }
    Ok(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::os::unix::fs::{PermissionsExt, symlink};

    struct Home(PathBuf);
    impl Home {
        fn new() -> Self {
            let home = std::env::temp_dir().join(format!("mesh-{}", random_hex(8).unwrap()));
            fs::DirBuilder::new().mode(0o700).create(&home).unwrap();
            Self(home)
        }
    }
    impl Drop for Home {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn fixture() -> String {
        format!(
            r#"schema_version = 1
relay_peers = ["tcp://relay.invalid:65535", "udp://[2001:db8::1]:1"]
[identity]
network_name = "{}"
network_secret = "{}"
[nodes.first]
ipv4 = "192.0.2.1/24"
[nodes.first.proxies]
own = {{ cidr = "198.51.100.1/32", mapped = "203.0.113.1/32" }}
[nodes.second]
ipv4 = "192.0.2.2/24"
ssh_port = 2222
[nodes.second.proxies]
remote = {{ cidr = "198.51.100.2/32", mapped = "203.0.113.2/32" }}
"#,
            random_hex(16).unwrap(),
            random_hex(32).unwrap()
        )
    }

    #[test]
    fn manifest_validates_entire_fleet_and_ssh_namespace() {
        let text = fixture();
        let m = parse_manifest(&text, "first").unwrap();
        assert!(parse_manifest(&text, "missing").is_err());
        assert!(parse_manifest(&format!("\u{feff}{text}"), "first").is_err());
        for (from, to) in [
            ("schema_version = 1", "schema_version = 2"),
            ("network_name =", "other ="),
            (&m.identity.network_name, "abcd"),
            (&m.identity.network_secret, "invalid"),
            ("2222", "0"),
            ("2222", "65536"),
            ("ssh_port", "unknown"),
            ("cidr =", "other ="),
            ("192.0.2.2/24", "192.0.2.1/30"),
            ("/24", "/31"),
            ("/24", "/15"),
            ("/32", "/24"),
            ("203.0.113.2", "203.0.113.1"),
            ("203.0.113.1", "198.51.100.2"),
            ("198.51.100.1", "203.0.113.2"),
            ("203.0.113.2", "192.0.2.9"),
            ("198.51.100.1", "192.0.2.99"),
            ("remote", "first"),
            ("remote", "own"),
            ("remote", "OWN"),
            ("remote", "first-bulk"),
            ("remote", "second-campus"),
            ("remote", "\"bad *\""),
            ("tcp://", "http://"),
            ("65535", "65536"),
            ("65535", "0"),
            ("relay.invalid", "999.0.0.1"),
            ("relay.invalid", "-bad.invalid"),
            ("[2001:db8::1]", "[abcd:::1]"),
        ] {
            let bad = text.replace(from, to);
            let Err(e) = parse_manifest(&bad, "first") else {
                panic!("accepted invalid manifest replacement: {to}")
            };
            assert!(!format!("{e:#}").contains(&m.identity.network_secret));
        }
        assert!(
            parse_manifest(
                &text.replace(text.lines().nth(1).unwrap(), "relay_peers = []"),
                "first"
            )
            .is_err()
        );
    }

    #[test]
    fn ssh_user_prefers_explicit_campus_alias_over_shadowed_default() {
        let config = |user: &str, hostname: &str| crate::ssh_config::SshHostConfig {
            user: Some(user.into()),
            hostname: hostname.into(),
            ..Default::default()
        };
        let user = ssh_user_with("peer", |alias| {
            assert_eq!(alias, "peer-campus");
            Some(config("current", "192.0.2.1"))
        });
        assert_eq!(user.as_deref(), Some("current"));
        for campus in [
            None,
            Some(config("local", "peer-campus")),
            Some(config("local", "")),
        ] {
            let user = ssh_user_with("peer", |alias| match alias {
                "peer-campus" => campus.clone(),
                "peer" => Some(config("fallback", "peer")),
                _ => panic!("unexpected SSH alias"),
            });
            assert_eq!(user.as_deref(), Some("fallback"));
        }
    }

    #[test]
    fn ssh_compiler_is_remote_only_and_never_emits_vpn_triggers() {
        let m = parse_manifest(&fixture(), "first").unwrap();
        let out = compile_ssh(&m, "first", |alias| {
            assert!(matches!(alias, "second" | "remote"));
            Some("login".into())
        })
        .unwrap();
        let home = Home::new();
        let dropin = home.0.join(DROPIN);
        fs::create_dir_all(dropin.parent().unwrap()).unwrap();
        create_private(&dropin, &out.replace("Host second", "Host SeCoNd")).unwrap();
        assert!(bootstrap_aliases(&home.0).is_empty());
        let config = home.0.join(".ssh/config");
        create_private(
            &config,
            "# Include config.d/*.conf\nInclude config.d/other.conf\n",
        )
        .unwrap();
        assert!(bootstrap_aliases(&home.0).is_empty());
        fs::write(&config, "Host unrelated\n  Include config.d/*\n").unwrap();
        assert!(bootstrap_aliases(&home.0).is_empty());
        fs::write(&config, "Host *\niNcLuDe ~/.ssh/config.d/*.conf # local\n").unwrap();
        let aliases = bootstrap_aliases(&home.0);
        assert_eq!(aliases["second"], ("192.0.2.2".parse().unwrap(), 2222));
        assert_eq!(aliases["remote"], ("203.0.113.2".parse().unwrap(), 22));
        assert!(bootstrap(&home.0).ssh);
        assert!(collect_mesh_bootstrap(false).is_none());
        assert!(collect_mesh(false).is_none());
        for (name, ip) in [("second", "192.0.2.2"), ("remote", "203.0.113.2")] {
            assert!(out.contains(&format!("Host {name}\n    HostName {ip}\n")));
            assert!(out.contains(&format!("Host {name}-mesh\n    HostName {ip}\n")));
            assert!(out.contains(&format!("Host {name}-bulk\n    HostName {ip}\n")));
            assert_eq!(out.matches(&format!("HostKeyAlias {name}\n")).count(), 3);
        }
        for (option, count) in [
            ("Port 2222", 3),
            ("Port 22\n", 3),
            ("User login", 4),
            ("ProxyJump none", 6),
            ("ProxyCommand none", 6),
            ("ConnectTimeout 4", 6),
            ("ControlPath ~/.ssh/cm-mesh-%C", 4),
            ("ControlMaster no\n    ControlPath none", 2),
        ] {
            assert_eq!(out.matches(option).count(), count);
        }
        for forbidden in [
            "own",
            "first",
            "198.51.",
            "Match",
            "exec",
            "-campus",
            &m.identity.network_secret,
        ] {
            assert!(!out.contains(forbidden));
        }
        assert!(
            !compile_ssh(&m, "second", |_| Some("bad\nMatch exec".into()))
                .unwrap()
                .contains("User ")
        );
    }

    #[test]
    fn openssh_matrix_blocks_late_ports_and_proxies_but_inherits_bare_user() {
        if crate::infra::which("ssh").is_none() {
            return;
        }
        let home = Home::new();
        fs::create_dir(home.0.join(".ssh")).unwrap();
        let path = home.0.join(".ssh/config");
        let m = parse_manifest(&fixture(), "first").unwrap();
        let config = compile_ssh(&m, "first", |_| Some("pinned".into())).unwrap();
        fs::write(&path, format!("{config}\nHost remote\n    User updated\n    Port 2222\nHost *\n    ProxyCommand false\n    ControlMaster auto\n    ControlPath /tmp/later-%C\n")).unwrap();
        for alias in ["remote", "remote-mesh", "remote-bulk"] {
            let out = crate::ssh_config::dump(&home.0, alias).expect("ssh -G");
            let fields: BTreeMap<_, _> = out
                .lines()
                .filter_map(|line| line.split_once(' '))
                .collect();
            assert_eq!(fields["hostname"], "203.0.113.2");
            assert_eq!(fields["port"], "22");
            assert_eq!(fields["hostkeyalias"], "remote");
            assert_eq!(
                fields["user"],
                if alias == "remote" {
                    "updated"
                } else {
                    "pinned"
                }
            );
            for field in ["proxyjump", "proxycommand"] {
                assert!(fields.get(field).is_none_or(|v| *v == "none"));
            }
            if alias == "remote-bulk" {
                assert!(matches!(fields["controlmaster"], "false" | "no"));
                assert!(fields.get("controlpath").is_none_or(|v| *v == "none"));
            } else {
                assert!(fields["controlpath"].contains("/.ssh/cm-mesh-"));
            }
        }
    }

    #[test]
    fn init_refuses_deployed_non_personal_or_invalid_context() {
        let home = Home::new();
        let context = home.0.join(".config/dotfiles/context.json");
        fs::create_dir_all(context.parent().unwrap()).unwrap();
        for trust in ["public", "shared"] {
            fs::write(
                &context,
                json!({"schema_version":2,"source_dir":"source","working_tree":"home",
                "host":"first","hosts":{"first":{"trust":trust,"bundles":[]}}})
                .to_string(),
            )
            .unwrap();
            fs::set_permissions(&context, fs::Permissions::from_mode(0o600)).unwrap();
            assert!(matches!(selected_host(&home.0), HostSelection::Unselected));
            assert!(init(&home.0).is_err());
        }
        fs::write(context, "invalid").unwrap();
        assert!(init(&home.0).is_err());
        assert!(!home.0.join(PERSONAL).exists());
    }

    #[test]
    fn init_checks_reconcile_even_without_context() {
        let home = Home::new();
        let path = home.0.join(".config/dotfiles/reconcile.json");
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        for (kind, trust) in [
            ("host", "shared"),
            ("host", "public"),
            ("profile", "personal"),
        ] {
            create_private(&path, &json!({"kind":kind, "trust":trust}).to_string()).unwrap();
            assert!(init(&home.0).is_err());
            assert!(!home.0.join(PERSONAL).exists());
            fs::remove_file(&path).unwrap();
        }
        create_private(
            &path,
            &json!({"kind":"host", "trust":"personal"}).to_string(),
        )
        .unwrap();
        init(&home.0).unwrap();
    }

    #[test]
    fn offline_init_never_reuses_or_overwrites_secrets() {
        let home = Home::new();
        init(&home.0).unwrap();
        let dir = home.0.join(PERSONAL);
        let path = dir.join("manifest.toml");
        let relay = dir.join("relay.toml.example");
        assert_eq!(dir.metadata().unwrap().mode() & 0o777, 0o700);
        for file in [&path, &relay] {
            assert_eq!(file.metadata().unwrap().mode() & 0o777, 0o600);
        }
        let text = fs::read_to_string(&path).unwrap();
        let m = parse_manifest(&text, "anchor").unwrap();
        let example = fs::read_to_string(&relay).unwrap();
        assert_eq!(m.relay_peers, ["udp://relay.invalid:12345"]);
        assert!(example.contains("tcp://") && example.contains("udp://"));
        assert!(example.contains("enable_relay_foreign_network_kcp = true"));
        assert_eq!(m.identity.network_name.len(), 32);
        assert_eq!(m.identity.network_secret.len(), 64);
        assert_eq!(example.matches(&m.identity.network_name).count(), 1);
        assert!(example.contains(&format!(
            "relay_network_whitelist = \"{}\"",
            m.identity.network_name
        )));
        assert!(!example.contains(&m.identity.network_secret));
        assert!(init(&home.0).is_err());
        fs::remove_file(&path).unwrap();
        assert!(init(&home.0).is_err() && !path.exists());
        assert!(example == fs::read_to_string(&relay).unwrap());
        fs::rename(&relay, &path).unwrap();
        assert!(init(&home.0).is_err() && !relay.exists());
    }

    #[test]
    fn manifest_open_rejects_loose_permissions_and_symlinks() {
        let home = Home::new();
        let root = &home.0;
        init(root).unwrap();
        let dir = root.join(PERSONAL);
        let file = dir.join("manifest.toml");
        let open = || open_manifest(root, Path::new(PERSONAL));
        assert!(open().is_ok());
        assert!(check_mesh_secret_permissions(root, false).is_empty());
        for (p, mode, restore) in [(&dir, 0o770, 0o700), (&file, 0o640, 0o600)] {
            fs::set_permissions(p, fs::Permissions::from_mode(mode)).unwrap();
            let err = open().unwrap_err();
            if p == &dir {
                assert!(
                    err.to_string()
                        .contains(&format!("chmod go-w {}", dir.display()))
                );
            }
            assert!(!check_mesh_secret_permissions(root, false).is_empty());
            fs::set_permissions(p, fs::Permissions::from_mode(restore)).unwrap();
        }
        for p in [&file, &dir] {
            let saved = p.with_extension("saved");
            fs::rename(p, &saved).unwrap();
            symlink(&saved, p).unwrap();
            assert!(open().is_err());
            assert!(!check_mesh_secret_permissions(root, false).is_empty());
            fs::remove_file(p).unwrap();
            fs::rename(saved, p).unwrap();
        }
    }

    #[test]
    fn intent_tokens_and_symlink_refusal() {
        let home = Home::new();
        let state = secure_dir(&home.0, Path::new(STATE), true).unwrap();
        let read = || MeshIntent::read(&state).unwrap();
        assert!(matches!(read().toggle(), MeshAction::Off));
        for (token, expected) in [
            ("on", MeshIntent::On),
            ("TRUE", MeshIntent::On),
            (" 1\n", MeshIntent::On),
            ("off", MeshIntent::Off),
            ("False\n", MeshIntent::Off),
            ("0", MeshIntent::Off),
        ] {
            replace_private(&state, "enabled", token).unwrap();
            assert_eq!(read(), expected);
            assert_eq!(
                matches!(read().toggle(), MeshAction::On),
                expected == MeshIntent::Off
            );
        }
        let path = home.0.join(STATE).join("enabled");
        for mode in [0o644, 0o666] {
            fs::set_permissions(&path, fs::Permissions::from_mode(mode)).unwrap();
            assert!(MeshIntent::read(&state).is_err());
        }
        fs::remove_file(&path).unwrap();
        symlink(home.0.join("other"), &path).unwrap();
        assert!(replace_private(&state, "enabled", "on\n").is_err());
        assert!(MeshIntent::read(&state).is_err());
        assert!(!home.0.join("other").exists());
    }

    #[test]
    fn readiness_requires_stable_service_and_interface() {
        for state in ["failed", "inactive"] {
            let mut samples = [("active", true), (state, true)].into_iter();
            assert!(!wait_ready(|_| samples
                .next()
                .map(|(s, up)| (s.into(), up))));
        }
        let mut samples = [false, true, true].into_iter();
        assert!(wait_ready(|_| samples
            .next()
            .map(|up| ("active".into(), up))));
        assert_eq!(samples.len(), 0);
    }

    #[test]
    fn lifecycle_projects_ssh_only_after_success_and_removes_before_stop() {
        use std::cell::{Cell, RefCell};
        let home = Home::new();
        let home = &home.0;
        let context = home.join(".config/dotfiles/context.json");
        fs::create_dir_all(context.parent().unwrap()).unwrap();
        let text = fixture();
        let ssh = home.join(DROPIN);
        let intent = home.join(STATE).join("enabled");
        let changes = RefCell::new(Vec::new());
        let active = Cell::new("inactive");
        let interface_up = Cell::new(true);
        let probes = Cell::new(0);
        let denied = Cell::new(false);
        let run = |action| {
            control_with(
                home,
                action,
                |home, host| {
                    let other = File::open(home.join(STATE).join("lifecycle.lock")).unwrap();
                    assert!(other.try_lock().is_err());
                    parse_manifest(&text, host)
                },
                |_| {
                    probes.set(probes.get() + 1);
                    active.get().to_owned()
                },
                |unit, verb| {
                    assert_eq!(unit, unit_name().unwrap());
                    changes.borrow_mut().push(verb.to_owned());
                    if verb == "stop" {
                        assert!(!ssh.exists());
                        assert_eq!(fs::read_to_string(&intent).unwrap(), "off\n");
                    } else if verb == "start" {
                        assert_eq!(fs::read_to_string(&intent).unwrap(), "on\n");
                    }
                    ensure!(!denied.get(), "polkit");
                    Ok(())
                },
                |_| {
                    probes.set(probes.get() + 1);
                    active.get() == "active" && interface_up.get()
                },
                |_| None,
            )
        };
        assert!(run(MeshAction::On).is_err());
        assert!(!home.join(STATE).exists());
        create_private(&context,&json!({
            "schema_version":2,"source_dir":"source","working_tree":"home",
            "host":"first","hosts":{"first":{"trust":"personal","manageSystem":true,"bundles":["mesh"]}}
        }).to_string()).unwrap();
        for action in [MeshAction::On, MeshAction::Restart] {
            let err = run(action).unwrap_err();
            assert!(err.to_string().contains("missing reconcile.json"));
            assert!(changes.borrow().is_empty() && !intent.exists());
            assert_eq!(probes.get(), 0);
        }
        run(MeshAction::RefreshSsh).unwrap();
        assert!(!ssh.exists() && !intent.exists());
        let reconcile = context.with_file_name("reconcile.json");
        let good = json!({"schema_version":3, "kind":"host","host":"first","target":"first",
            "trust":"personal","manage_system":true,"mesh":true,"bundles":["mesh"]});
        create_private(&reconcile, &good.to_string()).unwrap();
        active.set("active");
        for (key, value) in [
            ("host", json!("second")),
            ("trust", json!("shared")),
            ("mesh", json!(false)),
            ("bundles", json!([])),
            ("manage_system", json!(false)),
            ("schema_version", json!(2)),
        ] {
            let mut stale = good.clone();
            stale[key] = value;
            fs::write(&reconcile, stale.to_string()).unwrap();
            assert!(run(MeshAction::On).is_err());
            assert!(run(MeshAction::Restart).is_err());
            assert!(run(MeshAction::RefreshSsh).is_err());
            assert!(changes.borrow().is_empty() && !intent.exists() && !ssh.exists());
        }
        fs::write(&reconcile, good.to_string()).unwrap();
        interface_up.set(false);
        run(MeshAction::RefreshSsh).unwrap();
        assert!(!ssh.exists() && !intent.exists());
        interface_up.set(true);
        active.set("inactive");
        denied.set(true);
        assert!(run(MeshAction::On).is_err());
        assert!(!ssh.exists());
        denied.set(false);
        assert!(run(MeshAction::On).is_err());
        assert!(!ssh.exists());
        fs::remove_file(&intent).unwrap(); // Auto: the instance came up independently.
        active.set("active");
        run(MeshAction::RefreshSsh).unwrap();
        assert!(ssh.is_file() && !intent.exists());
        fs::write(&ssh, "handwritten").unwrap();
        assert!(run(MeshAction::RefreshSsh).is_err());
        assert!(run(MeshAction::Off).is_err());
        assert_eq!(fs::read_to_string(&ssh).unwrap(), "handwritten");
        fs::remove_file(&ssh).unwrap();
        run(MeshAction::On).unwrap();
        assert_eq!(ssh.metadata().unwrap().mode() & 0o777, 0o600);
        assert_eq!(intent.metadata().unwrap().mode() & 0o777, 0o600);
        active.set("inactive");
        fs::write(&ssh, DROPIN_HEADER).unwrap();
        let mut drift = good.clone();
        drift["trust"] = json!("shared");
        fs::write(&reconcile, drift.to_string()).unwrap();
        assert!(run(MeshAction::RefreshSsh).is_err());
        assert_eq!(fs::read_to_string(&ssh).unwrap(), DROPIN_HEADER);
        fs::write(&reconcile, good.to_string()).unwrap();
        run(MeshAction::RefreshSsh).unwrap();
        active.set("active");
        assert!(fs::read_to_string(&ssh).unwrap().contains("second-mesh"));
        run(MeshAction::Restart).unwrap();
        active.set("failed");
        run(MeshAction::Toggle).unwrap();
        assert!(run(MeshAction::Restart).is_err());
        assert_eq!(MeshIntent::from_home(home).unwrap(), MeshIntent::Off);
        fs::write(&ssh, DROPIN_HEADER).unwrap();
        run(MeshAction::RefreshSsh).unwrap();
        assert!(!ssh.exists());
        active.set("active");
        run(MeshAction::Toggle).unwrap();
        fs::remove_file(&context).unwrap();
        assert!(run(MeshAction::RefreshSsh).is_err() && ssh.exists());
        create_private(&context, "invalid").unwrap();
        assert!(run(MeshAction::RefreshSsh).is_err() && ssh.exists());
        fs::write(
            &context,
            json!({"schema_version":2,"source_dir":"source","working_tree":"home",
            "host":"first","hosts":{"first":{"trust":"personal","bundles":[]}}})
            .to_string(),
        )
        .unwrap();
        run(MeshAction::RefreshSsh).unwrap();
        assert!(!ssh.exists());
        active.set("inactive");
        run(MeshAction::Off).unwrap();
        assert_eq!(
            *changes.borrow(),
            ["start", "start", "start", "restart", "stop", "start"]
        );
    }

    #[test]
    fn next_hop_prefers_latency_route_and_filters_rpc_sentinels() {
        let peer = json!({"hostname":"anchor","ipv4":"192.0.2.1","lat_ms":512,"cost":"relay(2)"});
        for (first, fallback, expected, ms) in [
            ("PublicServer_edge-a", "relay-b", Some("edge-a"), 12.),
            ("", "relay-b", Some("relay-b"), 512.),
            ("-", "PublicServer_edge-a", Some("edge-a"), 12.),
            ("direct", "-", Some("direct"), 512.),
            ("Local", "relay-b", None, 512.),
            ("DIRECT", "relay-b", None, 512.),
            ("-", "", None, 512.),
            ("bad label", "-", None, 512.),
        ] {
            let route = json!({"ipv4":"192.0.2.1","next_hop_hostname_lat_first":first,"next_hop_hostname":fallback});
            let mut report = MeshStatusReport::default();
            report.parse_rpc(std::slice::from_ref(&peer), &[route], true);
            let p = &report.peers[0];
            assert_eq!(p.relay.as_deref(), expected);
            assert_eq!(p.rtt_ms, Some(ms));
            assert_eq!(p.route_label(str::to_owned), expected.map_or_else(|| "mesh-relay".into(), |r| format!("mesh-relay (via {r})")));
            assert_eq!(serde_json::to_value(p).unwrap().get("relay").is_some(), expected.is_some());
        }
    }

    #[test]
    fn status_json_projects_v272_routes_without_config_or_secret() {
        let secret = random_hex(32).unwrap();
        let peers = json!([
            {"hostname":"first","ipv4":"192.0.2.1","version":"v2.7.2","cost":"Local","network_secret":secret},
            {"hostname":"PublicServer_edge","ipv4":"","lat_ms":"9.5","cost":"p2p"},
            {"hostname":"direct","ipv4":"192.0.2.2","lat_ms":"510.5","cost":"p2p"},
            {"hostname":"remote","ipv4":"192.0.2.3","lat_ms":"512.75","cost":"relay(2)"},
            {"hostname":"other","ipv4":"192.0.2.4","lat_ms":520,"cost":"relay"},
            {"hostname":secret,"ipv4":"192.0.2.5","lat_ms":"30","cost":"relay"}
        ]);
        let routes = json!([
            {"ipv4":"192.0.2.2/24","next_hop_hostname":"PublicServer_edge","proxy_cidrs":"0.0.0.0/0 100.64.0.0/24 192.0.2.0/24 invalid\t203.0.113.3"},
            {"ipv4":"192.0.2.3/24","next_hop_hostname":"PublicServer_edge","proxy_cidrs":"203.0.113.1, 203.0.113.2/32","config":{"network_secret":secret}},
            {"ipv4":"192.0.2.4","next_hop_hostname":"direct","proxy_cidrs":secret},
            {"ipv4":"192.0.2.5","next_hop_hostname":"PublicServer_edge"}
        ]);
        let mut status = MeshStatusReport::default();
        let peers = peers.as_array().unwrap();
        for routes_ok in [false, true] {
            let mut degraded = MeshStatusReport::default();
            degraded.parse_rpc(peers, &[], routes_ok);
            assert_eq!(degraded.peers[0].rtt_ms, Some(510.5));
            assert!(degraded.rpc_partial);
            assert!(degraded.peers[1].rtt_ms.is_none());
        }
        status.parse_rpc(peers, routes.as_array().unwrap(), true);
        assert!(!status.rpc_partial);
        let out = serde_json::to_string_pretty(&status).unwrap();
        assert!(
            !out.contains(&secret) && !out.contains("network_secret") && !out.contains("config")
        );
        assert!(status.proxy_anchor("100.64.0.2".parse().unwrap()).is_none());
        let local = status.local.unwrap();
        assert_eq!(local.hostname, "first");
        assert_eq!(local.version, "v2.7.2");
        assert_eq!(status.relays[0].name, "edge");
        assert_eq!(status.relays[0].rtt_ms, Some(9.5));
        assert_eq!(status.peers[0].route, "mesh-direct");
        assert_eq!(status.peers[0].proxy_cidrs, ["203.0.113.3/32"]);
        assert!(status.peers[2].proxy_cidrs.is_empty());
        assert_eq!(status.peers[1].route, "mesh-relay");
        assert_eq!(
            status.peers[1].proxy_cidrs,
            ["203.0.113.1/32", "203.0.113.2/32"]
        );
        assert_eq!(
            status
                .peers
                .iter()
                .map(|p| p.rtt_ms.unwrap())
                .collect::<Vec<_>>(),
            [510.5, 12.75, 520., 30.]
        );
    }
}
