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
pub(crate) const DROPIN: &str = ".ssh/config.d/10-dotfiles-mesh.conf";
pub(crate) const CORE: &str = "/usr/local/libexec/dotfiles/easytier-core";
const CLI: &str = ".local/opt/dotfiles/easytier/current/easytier-cli";
const MAX_MANIFEST: u64 = 1024 * 1024;

#[derive(Debug, Subcommand)]
pub enum MeshAction {
    /// Inspect local service and routes without making a connection
    Status {
        #[arg(long)]
        json: bool,
    },
    /// Generate a private starter manifest and a public relay example offline
    Init,
    /// Start the system instance and install mesh SSH aliases
    On,
    /// Restore normal SSH routing and stop the mesh
    Off,
    /// Flip persisted intent, regardless of interface state
    Toggle,
    /// Restart the mesh without changing intent
    Restart,
    /// Show recent system unit logs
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
    let verify = |dir: &File| -> Result<()> {
        let meta = dir.metadata()?;
        ensure!(
            (meta.uid() == 0 || meta.uid() == uid()) && meta.mode() & 0o022 == 0,
            "unsafe mesh directory ownership or permissions"
        );
        Ok(())
    };
    let mut dir = open(base)?;
    verify(&dir)?;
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
        verify(&dir)?;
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
relay_peers = ["tcp://relay.invalid:12345", "udp://relay.invalid:12345"]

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

fn passive_ssh_config(alias: &str) -> Option<String> {
    let (0, out, _) = capture(
        Command::new("ssh")
            .args(["-G", alias])
            .env("DOTFILES_PASSIVE_PROBE", "1")
            .env("DOTFILES_VPN_AUTO", "0"),
        Duration::from_secs(1),
    )?
    else {
        return None;
    };
    Some(out)
}

fn ssh_user_with(alias: &str, lookup: impl Fn(&str) -> Option<String>) -> Option<String> {
    // The existing mesh drop-in can shadow a changed User on the default alias.
    // An unconfigured -campus alias echoes its own name and the local login.
    let campus = format!("{alias}-campus");
    for candidate in [campus.as_str(), alias] {
        let Some(config) = lookup(candidate) else {
            continue;
        };
        let field = |key: &str| {
            config
                .lines()
                .find_map(|line| line.strip_prefix(key))
                .map(str::trim)
        };
        if candidate == campus
            && field("hostname ").is_none_or(|h| h.is_empty() || h.eq_ignore_ascii_case(candidate))
        {
            continue;
        }
        if let Some(user) = field("user ").filter(|s| safe_token(s)) {
            return Some(user.to_owned());
        }
    }
    None
}

fn ssh_user(alias: &str) -> Option<String> {
    ssh_user_with(alias, passive_ssh_config)
}

fn compile_ssh(m: &Manifest, local: &str, user: impl Fn(&str) -> Option<String>) -> Result<String> {
    let mut out = String::from("# Managed by dotfiles network mesh\n");
    let mut emit = |alias: &str, ip: Ipv4Addr, port: u16| {
        let mut options = format!("    HostName {ip}\n");
        if port != 22 {
            options.push_str(&format!("    Port {port}\n"));
        }
        if let Some(login) = user(alias).filter(|s| safe_token(s)) {
            options.push_str(&format!("    User {login}\n"));
        }
        options.push_str(&format!(
            "    HostKeyAlias {alias}\n    ProxyJump none\n    ConnectTimeout 4\n"
        ));
        out.push_str(&format!("\nHost {alias} {alias}-mesh\n{options}    ControlPath ~/.ssh/cm-mesh-%C\n\nHost {alias}-bulk\n{options}    ControlMaster no\n    ControlPath none\n"));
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
enum MeshIntent {
    Auto,
    On,
    Off,
}

impl MeshIntent {
    fn read(home: &Path) -> Result<Self> {
        let f = match OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(home.join(STATE).join("enabled"))
        {
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(Self::Auto),
            r => r?,
        };
        let meta = f.metadata()?;
        ensure!(
            meta.is_file() && meta.uid() == uid() && meta.len() <= 64,
            "unsafe mesh intent file"
        );
        let mut text = String::new();
        f.take(65).read_to_string(&mut text)?;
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

fn remove_ssh(home: &Path) -> Result<()> {
    let path = home.join(DROPIN);
    if !path.is_symlink() && !path.try_exists()? {
        return Ok(());
    }
    let dir = secure_dir(home, Path::new(".ssh/config.d"), false)?;
    fs::remove_file(child(&dir, "10-dotfiles-mesh.conf"))?;
    Ok(())
}

fn selected_host(home: &Path) -> Option<String> {
    // Like the launcher, never consult a host override or an undeployed source.
    let data = crate::infra::read_context_data(&home.join(".config/dotfiles/context.json"))?;
    let host = data.active_target().ok()?;
    (!host.is_profile && host.trust == Trust::Personal && host.manage_system && host.mesh())
        .then_some(host.name)
}

fn control(home: &Path, action: MeshAction) -> Result<()> {
    control_with(
        home,
        action,
        load_manifest,
        |unit| crate::platform::unit_is_active(unit, false).1,
        service_action,
        ssh_user,
    )
}

fn control_with(
    home: &Path,
    action: MeshAction,
    load: impl Fn(&Path, &str) -> Result<Manifest>,
    service_state: impl Fn(&str) -> String,
    change: impl Fn(&str, &str) -> Result<()>,
    user: impl Fn(&str) -> Option<String>,
) -> Result<()> {
    // Reject an explicit on before creating state on unselected hosts.
    // Toggle must first read intent under the lock.
    let preflight = if matches!(action, MeshAction::On) {
        let host = selected_host(home).context(
            "mesh requires a deployed personal host with manageSystem and the mesh bundle",
        )?;
        Some((load(home, &host)?, host))
    } else {
        None
    };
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
        MeshAction::Toggle => MeshIntent::read(home)?.toggle(),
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
    let local = selected_host(home);
    let refresh = matches!(action, MeshAction::RefreshSsh);
    if refresh && (local.is_none() || MeshIntent::read(home)? == MeshIntent::Off) {
        return remove_ssh(home);
    }
    if matches!(action, MeshAction::Restart) && MeshIntent::read(home)? == MeshIntent::Off {
        bail!("mesh is off; run `dotfiles network mesh on`");
    }
    let local = local
        .context("mesh requires a deployed personal host with manageSystem and the mesh bundle")?;
    let m = match preflight {
        Some((manifest, host)) if host == local => manifest,
        _ => load(home, &local)?,
    };
    let unit = unit_name().context("cannot identify mesh service user")?;
    match action {
        MeshAction::On => {
            replace_private(&state, "enabled", "on\n")?;
            change(&unit, "start")?;
        }
        MeshAction::Restart => change(&unit, "restart")?,
        MeshAction::RefreshSsh => {
            if !home.join(DROPIN).is_file() && service_state(&unit) != "active" {
                return Ok(());
            }
        }
        _ => unreachable!("not a mesh activation or refresh"),
    }
    // A skipped ConditionFileIsExecutable can return success without a
    // running service. Do not suppress the campus fallback in that case.
    if !refresh {
        ensure!(
            service_state(&unit) == "active",
            "{unit} did not become active; check `dotfiles network mesh logs`"
        );
    }
    let config = compile_ssh(&m, &local, user)?;
    let ssh = secure_dir(home, Path::new(".ssh/config.d"), true)?;
    replace_private(&ssh, "10-dotfiles-mesh.conf", &config)
}

// Project only known, validated fields into status. Never serialize a raw CLI
// response, stderr, manifest, or config, even when a probe fails.
#[derive(Default, Serialize)]
struct Status {
    intent: Option<MeshIntent>,
    state: &'static str,
    interface: bool,
    ssh: bool,
    local: Option<Local>,
    peers: Vec<Peer>,
    relays: Vec<Relay>,
}

#[derive(Serialize)]
struct Local {
    hostname: String,
    ipv4: Ipv4Addr,
    version: String,
}

#[derive(Serialize)]
struct Peer {
    hostname: String,
    ipv4: Ipv4Addr,
    route: &'static str,
    rtt_ms: Option<f64>,
    proxy_cidrs: Vec<String>,
}

#[derive(Serialize)]
struct Relay {
    name: String,
    rtt_ms: Option<f64>,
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

impl Status {
    fn intent_label(&self) -> &'static str {
        match self.intent {
            Some(MeshIntent::Auto) => "auto",
            Some(MeshIntent::On) => "on",
            Some(MeshIntent::Off) => "off",
            None => "unknown",
        }
    }

    fn parse_rpc(&mut self, peers: &str, routes: &str) {
        use serde_json::Value;
        let rows = |s: &str| serde_json::from_str::<Vec<Value>>(s).unwrap_or_default();
        let routes: BTreeMap<_, _> = rows(routes)
            .into_iter()
            .filter_map(|row| Some((rpc_ip(&row)?, row)))
            .collect();
        for row in rows(peers) {
            let name = row["hostname"].as_str().unwrap_or_default();
            let cost = row["cost"].as_str().unwrap_or_default();
            let ip = rpc_ip(&row);
            let mut rtt_ms = row["lat_ms"]
                .as_f64()
                .or_else(|| row["lat_ms"].as_str()?.parse().ok())
                .filter(|n| n.is_finite() && *n >= 0.);
            if cost == "Local" {
                self.local = ip.map(|ipv4| Local {
                    ipv4,
                    hostname: label(name),
                    version: label(row["version"].as_str().unwrap_or_default()),
                });
            } else if row["ipv4"] == "" || name.starts_with("PublicServer_") {
                self.relays.push(Relay {
                    name: label(name.strip_prefix("PublicServer_").unwrap_or(name)),
                    rtt_ms,
                });
            } else if let Some(ipv4) = ip {
                let route = routes.get(&ipv4).unwrap_or(&Value::Null);
                let kind = if cost == "p2p" {
                    "mesh-direct"
                } else if cost.starts_with("relay") {
                    // v2.7.2 adds a synthetic metric to foreign relay paths.
                    if route["next_hop_hostname"]
                        .as_str()
                        .is_some_and(|h| h.starts_with("PublicServer_"))
                        && let Some(ms) = &mut rtt_ms
                        && *ms >= 500.
                    {
                        *ms -= 500.;
                    }
                    "mesh-relay"
                } else {
                    "unknown"
                };
                let proxy_cidrs = route["proxy_cidrs"]
                    .as_str()
                    .unwrap_or_default()
                    .split(|c: char| c == ',' || c.is_whitespace())
                    .filter_map(|token| {
                        // v2.7.2 omits the prefix on single-host proxy routes.
                        if cidr(token).is_some() {
                            Some(token.to_owned())
                        } else {
                            token.parse::<Ipv4Addr>().ok().map(|ip| format!("{ip}/32"))
                        }
                    })
                    .collect();
                self.peers.push(Peer {
                    ipv4,
                    hostname: label(name),
                    route: kind,
                    rtt_ms,
                    proxy_cidrs,
                });
            }
        }
    }
}

fn probe(home: &Path) -> Status {
    let deadline = Instant::now() + Duration::from_millis(190);
    let mut status = Status {
        intent: MeshIntent::read(home).ok(),
        state: "unavailable",
        interface: crate::platform::read_iface_up("mesh0"),
        ssh: home.join(DROPIN).is_file(),
        ..Default::default()
    };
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
    };
    let cli = home.join(CLI);
    if status.state == "active" && cli.is_file() {
        let query = |what: &str| {
            let budget = remaining();
            if budget.is_zero() {
                return String::new();
            }
            match capture(
                Command::new(&cli).args(["-p", "127.0.0.1:23004", "-o", "json", what]),
                budget,
            ) {
                Some((0, text, _)) => text,
                _ => String::new(),
            }
        };
        let (peers, routes) = std::thread::scope(|scope| {
            let peers = scope.spawn(|| query("peer"));
            let routes = query("route");
            (peers.join().unwrap_or_default(), routes)
        });
        status.parse_rpc(&peers, &routes);
    }
    status
}

pub fn evaluate_mesh_doctor(home: &Path, selected: bool) -> Option<MeshDoctorCheck> {
    if !selected {
        return None;
    }
    let report = probe(home);
    let mut issues = Vec::new();
    if !in_agent_jail() {
        match report.intent {
            None => issues.push("invalid or unreadable mesh intent".into()),
            Some(MeshIntent::Off) => {
                if report.ssh || matches!(report.state, "active" | "activating" | "failed") {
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
    Some(MeshDoctorCheck {
        status: if issues.is_empty() { "ok" } else { "warn" }.into(),
        intent: report.intent_label().into(),
        state: report.state.into(),
        interface: report.interface,
        ssh: report.ssh,
        peers: report.peers.len(),
        issues,
    })
}

pub fn cmd_mesh(action: Option<MeshAction>) -> Result<i32> {
    let home = home_dir();
    match action.unwrap_or(MeshAction::Status { json: false }) {
        MeshAction::Status { json } => {
            let report = probe(&home);
            if json {
                println!("{}", serde_json::to_string_pretty(&report)?);
            } else {
                println!(
                    "mesh: {}  intent: {}  mesh0: {}  SSH: {}",
                    report.state,
                    report.intent_label(),
                    report.interface,
                    report.ssh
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
                        peer.route,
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
        action => {
            ensure!(!in_agent_jail(), "mesh changes require an unjailed session");
            if matches!(action, MeshAction::Init) {
                init(&home)?;
            } else {
                control(&home, action)?;
            }
        }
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
        let user = ssh_user_with("peer", |alias| {
            assert_eq!(alias, "peer-campus");
            Some("user current\nhostname 192.0.2.1\n".into())
        });
        assert_eq!(user.as_deref(), Some("current"));
        for campus in [
            None,
            Some("user local\nhostname peer-campus\n"),
            Some("user local\n"),
        ] {
            let user = ssh_user_with("peer", |alias| match alias {
                "peer-campus" => campus.map(str::to_owned),
                "peer" => Some("user fallback\n".into()),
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
        for (name, ip) in [("second", "192.0.2.2"), ("remote", "203.0.113.2")] {
            assert!(out.contains(&format!("Host {name} {name}-mesh\n    HostName {ip}\n")));
            assert!(out.contains(&format!("Host {name}-bulk\n    HostName {ip}\n")));
            assert_eq!(out.matches(&format!("HostKeyAlias {name}\n")).count(), 2);
        }
        for (option, count) in [
            ("Port 2222", 2),
            ("User login", 4),
            ("ProxyJump none", 4),
            ("ConnectTimeout 4", 4),
            ("ControlPath ~/.ssh/cm-mesh-%C", 2),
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
            assert!(open().is_err());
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
        let read = || MeshIntent::read(&home.0).unwrap();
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
        fs::remove_file(&path).unwrap();
        symlink(home.0.join("other"), &path).unwrap();
        assert!(replace_private(&state, "enabled", "on\n").is_err());
        assert!(MeshIntent::read(&home.0).is_err());
        assert!(!home.0.join("other").exists());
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
        let denied = Cell::new(false);
        let run = |action| {
            control_with(
                home,
                action,
                |_, host| parse_manifest(&text, host),
                |_| active.get().to_owned(),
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
                |_| None,
            )
        };
        assert!(run(MeshAction::On).is_err());
        assert!(!home.join(STATE).exists());
        create_private(&context,&json!({
            "schema_version":2,"source_dir":"source","working_tree":"home",
            "host":"first","hosts":{"first":{"trust":"personal","manageSystem":true,"bundles":["mesh"]}}
        }).to_string()).unwrap();
        run(MeshAction::RefreshSsh).unwrap();
        assert!(!ssh.exists() && !intent.exists());
        denied.set(true);
        assert!(run(MeshAction::On).is_err());
        assert!(!ssh.exists());
        denied.set(false);
        assert!(run(MeshAction::On).is_err());
        assert!(!ssh.exists());
        active.set("active");
        run(MeshAction::On).unwrap();
        assert_eq!(ssh.metadata().unwrap().mode() & 0o777, 0o600);
        assert_eq!(intent.metadata().unwrap().mode() & 0o777, 0o600);
        active.set("inactive");
        fs::write(&ssh, "previous").unwrap();
        run(MeshAction::RefreshSsh).unwrap();
        active.set("active");
        assert!(fs::read_to_string(&ssh).unwrap().contains("second-mesh"));
        run(MeshAction::Restart).unwrap();
        active.set("failed");
        run(MeshAction::Toggle).unwrap();
        assert!(run(MeshAction::Restart).is_err());
        assert_eq!(MeshIntent::read(home).unwrap(), MeshIntent::Off);
        fs::write(&ssh, "previous").unwrap();
        run(MeshAction::RefreshSsh).unwrap();
        assert!(!ssh.exists());
        active.set("active");
        run(MeshAction::Toggle).unwrap();
        fs::remove_file(context).unwrap();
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
            {"ipv4":"192.0.2.2/24","next_hop_hostname":"PublicServer_edge","proxy_cidrs":"192.0.2.0/24 invalid\t203.0.113.3"},
            {"ipv4":"192.0.2.3/24","next_hop_hostname":"PublicServer_edge","proxy_cidrs":"203.0.113.1, 203.0.113.2/32","config":{"network_secret":secret}},
            {"ipv4":"192.0.2.4","next_hop_hostname":"direct","proxy_cidrs":secret},
            {"ipv4":"192.0.2.5","next_hop_hostname":"PublicServer_edge"}
        ]);
        let mut status = Status::default();
        status.parse_rpc(&peers.to_string(), &routes.to_string());
        let out = serde_json::to_string_pretty(&status).unwrap();
        assert!(
            !out.contains(&secret) && !out.contains("network_secret") && !out.contains("config")
        );
        let local = status.local.unwrap();
        assert_eq!(local.hostname, "first");
        assert_eq!(local.version, "v2.7.2");
        assert_eq!(status.relays[0].name, "edge");
        assert_eq!(status.relays[0].rtt_ms, Some(9.5));
        assert_eq!(status.peers[0].route, "mesh-direct");
        assert_eq!(
            status.peers[0].proxy_cidrs,
            ["192.0.2.0/24", "203.0.113.3/32"]
        );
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
