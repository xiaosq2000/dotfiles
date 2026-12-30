//! Shared paths, tool lookup and chezmoi data access. No domain probes.
use crate::model::{ChezmoiData, HostSpec, ProfileSpec, ResolvedTarget, VpnProfileSpec, WireguardDefaults};
use crate::process::run_probe;
use anyhow::{Context as _, Result, ensure};
use std::collections::BTreeMap;
use std::ffi::CStr;
use std::io::Read;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::{env, fs};

#[path = "../runtime_files.rs"]
mod runtime_files;

fn private_group_matches(
    pw_name: &[u8],
    pw_gid: u32,
    gid: u32,
    gr_name: &[u8],
    members: &[&[u8]],
) -> bool {
    !pw_name.is_empty()
        && pw_gid == gid
        && gr_name == pw_name
        && members.iter().all(|&member| member == pw_name)
}

fn nss_lookup<T>(mut lookup: impl FnMut(&mut [u8]) -> Result<T, i32>) -> Option<T> {
    let mut buffer = vec![0; 1024];
    loop {
        match lookup(&mut buffer) {
            Ok(value) => return Some(value),
            Err(libc::ERANGE) if buffer.len() < 64 * 1024 => buffer.resize(buffer.len() * 2, 0),
            Err(_) => return None,
        }
    }
}

pub(crate) fn passwd_entry(uid: u32) -> Option<(Vec<u8>, u32)> {
    // SAFETY: The result and scratch space are live for the lookup. Copy the
    // NUL-terminated name before the scratch buffer is released.
    nss_lookup(|buf| unsafe {
        let mut pw = std::mem::MaybeUninit::uninit();
        let mut result = std::ptr::null_mut();
        let rc = libc::getpwuid_r(
            uid,
            pw.as_mut_ptr(),
            buf.as_mut_ptr().cast(),
            buf.len(),
            &mut result,
        );
        if rc != 0 || result.is_null() || (*result).pw_name.is_null() {
            return Err(rc);
        }
        Ok((
            CStr::from_ptr((*result).pw_name).to_bytes().to_vec(),
            (*result).pw_gid,
        ))
    })
}

fn is_sole_member_private_group(uid: u32, gid: u32) -> bool {
    let Some((name, primary_gid)) = passwd_entry(uid) else {
        return false;
    };
    // SAFETY: On success gr_mem is a NULL-terminated array of C strings.
    // All borrowed strings are consumed while the group buffer is live.
    nss_lookup(|buf| unsafe {
        let mut group = std::mem::MaybeUninit::uninit();
        let mut result = std::ptr::null_mut();
        let rc = libc::getgrgid_r(
            gid,
            group.as_mut_ptr(),
            buf.as_mut_ptr().cast(),
            buf.len(),
            &mut result,
        );
        if rc != 0 || result.is_null() || (*result).gr_name.is_null() || (*result).gr_mem.is_null()
        {
            return Err(rc);
        }
        let mut member = (*result).gr_mem;
        let mut members = Vec::new();
        while !(*member).is_null() {
            members.push(CStr::from_ptr(*member).to_bytes());
            member = member.add(1);
        }
        Ok(private_group_matches(
            &name,
            primary_gid,
            gid,
            CStr::from_ptr((*result).gr_name).to_bytes(),
            &members,
        ))
    })
    .unwrap_or(false)
}

fn safe_runtime_mode(mode: u32, directory: bool, private_group: impl FnOnce() -> bool) -> bool {
    mode & 0o002 == 0 && (mode & 0o020 == 0 || (directory && private_group()))
}

pub struct ValidatedRuntime {
    pub engine_bin: PathBuf,
    pub libexec_dir: PathBuf,
}

impl ValidatedRuntime {
    pub fn resolve() -> Result<Self> {
        Self::validate()
            .context("invalid dotfiles runtime; reinstall the complete matching release")
    }

    fn validate() -> Result<Self> {
        let engine_bin = fs::canonicalize(env::current_exe()?)?;
        let prefix = engine_bin.parent().context("missing engine prefix")?;
        #[cfg(test)]
        let prefix = if prefix.ends_with("deps") {
            prefix.parent().context("missing test profile")?
        } else if prefix.ends_with("out")
            && prefix
                .ancestors()
                .nth(3)
                .is_some_and(|p| p.ends_with("build"))
        {
            // Cargo's split build/<crate>/<hash>/out test binary layout.
            prefix.ancestors().nth(4).context("missing test profile")?
        } else {
            prefix
        };
        let libexec = prefix.join("libexec");
        let libexec_dir = libexec.join("dotfiles");
        // SAFETY: geteuid has no preconditions.
        let uid = unsafe { libc::geteuid() };
        let check = |path: &Path, directory: bool, executable: bool| -> Result<()> {
            let meta = path
                .symlink_metadata()
                .with_context(|| path.display().to_string())?;
            ensure!(
                (meta.uid() == 0 || meta.uid() == uid)
                    && safe_runtime_mode(meta.mode(), directory, || {
                        meta.uid() == uid
                            && uid != 0
                            && is_sole_member_private_group(uid, meta.gid())
                    })
                    && (if directory {
                        meta.is_dir()
                    } else {
                        meta.is_file()
                    })
                    && (!executable || meta.mode() & 0o111 != 0),
                "unsafe type, owner or permissions: {}",
                path.display()
            );
            Ok(())
        };
        for dir in [prefix, &libexec, &libexec_dir] {
            check(dir, true, false)?;
        }
        let reconcile_dir = libexec_dir.join("reconcile");
        check(&reconcile_dir, true, false)?;
        for name in runtime_files::RECONCILE_MODULES {
            check(&reconcile_dir.join(name), false, false)?;
        }
        let version = libexec_dir.join("RUNTIME_VERSION");
        check(&version, false, false)?;
        ensure!(
            fs::read_to_string(&version)?.trim() == env!("CARGO_PKG_VERSION"),
            "runtime version mismatch at {} (expected {})",
            version.display(),
            env!("CARGO_PKG_VERSION")
        );
        for name in runtime_files::ENTRYPOINTS {
            check(&libexec_dir.join(name), false, true)?;
        }
        Ok(Self {
            engine_bin,
            libexec_dir,
        })
    }

    pub fn helper(&self, name: &str) -> PathBuf {
        self.libexec_dir.join(name)
    }
}

pub fn home_dir() -> PathBuf {
    env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/"))
}

pub fn xdg_config_home(home: &Path) -> PathBuf {
    env::var_os("XDG_CONFIG_HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| home.join(".config"))
}

pub fn xdg_state_home(home: &Path) -> PathBuf {
    env::var_os("XDG_STATE_HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| home.join(".local/state"))
}

pub fn xdg_data_home(home: &Path) -> PathBuf {
    env::var_os("XDG_DATA_HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| home.join(".local/share"))
}

pub fn is_executable(path: &Path) -> bool {
    fs::metadata(path)
        .map(|m| m.is_file() && (m.permissions().mode() & 0o111 != 0))
        .unwrap_or(false)
}

pub fn which(name: &str) -> Option<PathBuf> {
    if name.contains('/') {
        let p = PathBuf::from(name);
        return is_executable(&p).then_some(p);
    }
    let path_var = env::var_os("PATH")?;
    for dir in env::split_paths(&path_var) {
        let candidate = dir.join(name);
        if is_executable(&candidate) {
            return Some(candidate);
        }
    }
    None
}

pub fn find_tool(home: &Path, name: &str) -> Option<String> {
    let managed = [
        home.join(".local/opt/dotfiles/bin"),
        home.join(".local/share/mise/shims"),
        home.join(".pixi/bin"),
        home.join(".local/share/pnpm/bin"),
        home.join(".local/bin"),
    ];
    for dir in &managed {
        let candidate = dir.join(name);
        if is_executable(&candidate) {
            return Some(candidate.to_string_lossy().into_owned());
        }
    }
    which(name).map(|p| p.to_string_lossy().into_owned())
}

pub fn in_agent_jail() -> bool {
    env::var("DOTFILES_AGENT_JAIL").as_deref() == Ok("1")
}

pub fn load_chezmoi_data() -> Result<ChezmoiData, String> {
    load_data_with(&[])
}

pub fn load_data_with(flags: &[&str]) -> Result<ChezmoiData, String> {
    if in_agent_jail() {
        return Err(
            "live chezmoi data is disabled inside agent-jail; use deployed context.json".to_string(),
        );
    }
    if which("chezmoi").is_none() {
        return Err("chezmoi not found on PATH".to_string());
    }
    let (rc, out, err) = run_probe("chezmoi", &[flags, &["data", "--format", "json"]].concat());
    if rc != 0 {
        return Err(format!(
            "chezmoi data failed: {}",
            if err.is_empty() { out } else { err }
        ));
    }
    serde_json::from_str::<ChezmoiData>(&out).map_err(|e| format!("invalid chezmoi data: {e}"))
}

/// Only a missing directory entry counts as absent, never a dangling symlink.
pub fn read_config_file(path: &Path, forbidden_mode: u32) -> Result<Option<Vec<u8>>> {
    const LIMIT: u64 = 1024 * 1024;
    let before = match path.symlink_metadata() {
        Ok(meta) => meta,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e.into()),
    };
    ensure!(before.is_file(), "expected a regular file");
    let file = fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)?;
    let meta = file.metadata()?;
    // SAFETY: getuid takes no arguments.
    let uid = unsafe { libc::getuid() };
    ensure!(
        meta.is_file()
            && (meta.dev(), meta.ino()) == (before.dev(), before.ino())
            && meta.uid() == uid
            && meta.mode() & 0o400 != 0
            && meta.mode() & forbidden_mode == 0,
        "unsafe file type, owner or permissions"
    );
    let mut bytes = Vec::new();
    file.take(LIMIT + 1).read_to_end(&mut bytes)?;
    ensure!(bytes.len() as u64 <= LIMIT, "file exceeds 1 MiB");
    Ok(Some(bytes))
}

#[derive(serde::Deserialize)]
struct Fleet {
    schema_version: u32,
    #[serde(default)]
    generation: String,
    #[serde(default)]
    host: String,
    #[serde(default)]
    profile: String,
    #[serde(default)]
    profiles: BTreeMap<String, ProfileSpec>,
    #[serde(default)]
    hosts: BTreeMap<String, HostSpec>,
    #[serde(default)]
    network: crate::model::NetworkSpec,
    #[serde(default)]
    vpns: BTreeMap<String, VpnProfileSpec>,
    #[serde(default)]
    wireguard: WireguardDefaults,
}

#[derive(serde::Serialize)]
struct ProfileGeneration<'a> {
    bundles: &'a [String],
    #[serde(rename = "manageSystem")]
    manage_system: bool,
}

#[derive(serde::Serialize)]
struct ContextGenerationPayload<'a> {
    bundles: &'a [String],
    host: &'a str,
    #[serde(rename = "manageSystem")]
    manage_system: bool,
    profile: &'a str,
    profiles: BTreeMap<&'a str, ProfileGeneration<'a>>,
    trust: crate::model::Trust,
}

/// Canonical SHA-256 projection of deployed security/target metadata, matching
/// `context.json.tmpl` and `private_fleet.json.tmpl`.
pub fn canonical_generation(data: &ChezmoiData) -> Option<String> {
    let target = data.active_target().ok()?;
    let profiles = data
        .profiles
        .iter()
        .map(|(k, p)| {
            (
                k.as_str(),
                ProfileGeneration {
                    bundles: &p.bundles,
                    manage_system: p.manage_system,
                },
            )
        })
        .collect();
    let payload = ContextGenerationPayload {
        bundles: &target.bundles,
        host: if target.is_profile {
            ""
        } else {
            target.name.as_str()
        },
        manage_system: target.manage_system,
        profile: if target.is_profile {
            target.name.as_str()
        } else {
            ""
        },
        profiles,
        trust: target.trust,
    };
    let raw = serde_json::to_vec(&payload).ok()?;
    // Match Go's `encoding/json.Marshal` (`toJson`) HTML-safe escaping of `<`, `>`, `&`.
    let mut bytes = Vec::with_capacity(raw.len());
    for &b in &raw {
        match b {
            b'<' => bytes.extend_from_slice(b"\\u003c"),
            b'>' => bytes.extend_from_slice(b"\\u003e"),
            b'&' => bytes.extend_from_slice(b"\\u0026"),
            _ => bytes.push(b),
        }
    }
    Some(sha256_hex(&bytes))
}

fn profiles_security_match(
    auth: &BTreeMap<String, ProfileSpec>,
    fleet: &BTreeMap<String, ProfileSpec>,
) -> bool {
    auth.len() == fleet.len()
        && auth.iter().all(|(k, a)| {
            fleet.get(k).is_some_and(|b| {
                a.bundles == b.bundles && a.manage_system == b.manage_system
            })
        })
}

fn active_host_security_match(auth: &HostSpec, fleet: &HostSpec) -> bool {
    auth.profile == fleet.profile
        && auth.trust == fleet.trust
        && auth.bundles == fleet.bundles
        && auth.extra_bundles == fleet.extra_bundles
        && auth.exclude_bundles == fleet.exclude_bundles
        && auth.manage_system == fleet.manage_system
}

fn read_fleet(path: &Path, ctx: &Context) -> Option<Fleet> {
    let bytes = read_config_file(path, 0o077).ok()??;
    let fleet: Fleet = serde_json::from_slice(&bytes).ok()?;
    if fleet.schema_version != 2 {
        return None;
    }
    let expected = canonical_generation(&ctx.data)?;
    if ctx.generation.is_empty() || ctx.generation != expected || fleet.generation != expected {
        return None;
    }
    if !profiles_security_match(&ctx.data.profiles, &fleet.profiles) {
        return None;
    }
    let active_host = ctx.data.host.as_str();
    let active_profile = ctx.data.profile.as_str();
    let matches_target = if !active_host.is_empty() {
        fleet.host == active_host
            && ctx
                .data
                .hosts
                .get(active_host)
                .zip(fleet.hosts.get(active_host))
                .is_some_and(|(auth, fl)| active_host_security_match(auth, fl))
    } else {
        fleet.host.is_empty()
            && fleet.profile == active_profile
            && fleet.profiles.contains_key(active_profile)
    };
    matches_target.then_some(fleet)
}

#[derive(serde::Deserialize)]
struct Context {
    schema_version: u32,
    #[serde(default)]
    generation: String,
    source_dir: String,
    working_tree: String,
    #[serde(flatten)]
    data: ChezmoiData,
}

fn read_context(path: &Path) -> Option<Context> {
    let bytes = read_config_file(path, 0o022).ok()??;
    let ctx: Context = serde_json::from_slice(&bytes).ok()?;
    let gen_ok = ctx.generation.is_empty()
        || canonical_generation(&ctx.data).is_some_and(|g| g == ctx.generation);
    (ctx.schema_version == 2
        && !ctx.source_dir.is_empty()
        && !ctx.working_tree.is_empty()
        && gen_ok
        && ctx.data.active_target().is_ok())
    .then_some(ctx)
}

pub fn read_context_data(path: &Path) -> Option<ChezmoiData> {
    read_context(path).map(|ctx| ctx.data)
}

// The source still supplies palette previews. Project only variants and targets
// that have actually been deployed, without mutating the context seed on disk.
pub fn project_themes(home: &Path, data: &mut ChezmoiData) {
    let Ok(Some(cat)) = crate::theme::catalog::load_catalog(home) else {
        return;
    };
    if let Some(active) = crate::theme::state::selection(home, &cat, Some(&data.theme)) {
        data.theme = active;
    }
    data.theme_targets = Some(cat.targets.into_keys().collect::<Vec<_>>().join(" · "));
    data.themes.retain(|slug, _| cat.themes.contains_key(slug));
    for (slug, variant) in cat.themes {
        let spec = data.themes.entry(slug).or_default();
        spec.description = variant.description;
        spec.appearance = variant.appearance;
        spec.scheme = variant.scheme;
    }
}

/// Strict deployed-only reader for local mutation authorization and local hardware execution.
/// Never falls back to live `chezmoi data` when `context.json` is missing, malformed, or unsafe.
pub fn deployed_context_strict(home: &Path) -> Option<(String, ChezmoiData)> {
    let dir = xdg_config_home(home).join("dotfiles");
    let in_jail = in_agent_jail();
    let mut ctx = read_context(&dir.join("context.json"))?;
    if !in_jail && let Some(fleet) = read_fleet(&dir.join("fleet.json"), &ctx) {
        // Retain authoritative profiles and active-host security fields from context.json.
        let active_host = ctx.data.host.clone();
        let mut merged_hosts = fleet.hosts;
        if !active_host.is_empty()
            && let Some(mut auth_host) = ctx.data.hosts.get(&active_host).cloned()
        {
            // Transitional WG authorization still requires an accepted private fleet.
            auth_host.wg = merged_hosts[&active_host].wg;
            merged_hosts.insert(active_host, auth_host);
        }
        ctx.data.hosts = merged_hosts;
        ctx.data.fleet_loaded = true;
        ctx.data.network = fleet.network;
        ctx.data.vpns = fleet.vpns;
        ctx.data.wireguard = fleet.wireguard;
    }
    project_themes(home, &mut ctx.data);
    Some((ctx.source_dir, ctx.data))
}

// Only readers of the deployed configuration use the cache. Doctor, sync and
// source editing commands must see undeployed changes via chezmoi data.
pub fn deployed_context(home: &Path) -> (Option<String>, ChezmoiData) {
    if let Some((source, data)) = deployed_context_strict(home) {
        return (Some(source), data);
    }
    if in_agent_jail() {
        return (None, ChezmoiData::default());
    }
    let source = xdg_data_home(home).join("chezmoi");
    let mut data = load_chezmoi_data().unwrap_or_default();
    project_themes(home, &mut data);
    (source.is_dir().then(|| source.display().to_string()), data)
}

/// Return the deployed local active target without consulting `DOTFILES_HOST` or live `chezmoi data`.
/// Use this for all local privilege/mutation authorization and physical host audits.
pub fn deployed_local_target() -> (String, Option<ResolvedTarget>) {
    let Some((_, data)) = deployed_context_strict(&home_dir()) else {
        return (String::new(), None);
    };
    let name = data.active_target_name().to_string();
    let spec = data.active_target().ok();
    (name, spec)
}

/// Return the active target name from `data`, honoring a non-empty `DOTFILES_HOST` override
/// for read-only inspection and peer provisioning previews.
pub fn active_machine_name(data: &ChezmoiData) -> String {
    active_machine_name_with_override(data, env::var("DOTFILES_HOST").ok().as_deref())
}

/// Pure helper for resolving the active target name without mutating process env.
pub fn active_machine_name_with_override(
    data: &ChezmoiData,
    target_override: Option<&str>,
) -> String {
    target_override
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| data.active_target_name())
        .to_string()
}

/// Honor the explicit `DOTFILES_HOST` override for read-only inspection and provisioning.
pub fn current_machine() -> (String, Option<ResolvedTarget>) {
    let (_, data) = deployed_context(&home_dir());
    let name = active_machine_name(&data);
    let spec = data.resolve_target(&name).ok();
    (name, spec)
}

/// Fail closed when an existing chezmoi.toml still contains only the legacy M6 `machine` key.
pub fn ensure_migrated_chezmoi_config(home: &Path) -> Result<()> {
    #[derive(serde::Deserialize, Default)]
    struct ConfigData {
        #[serde(default)]
        machine: String,
        #[serde(default)]
        host: String,
        #[serde(default)]
        profile: String,
    }
    #[derive(serde::Deserialize, Default)]
    struct ConfigFile {
        #[serde(default)]
        data: ConfigData,
    }

    let cfg_path = xdg_config_home(home).join("chezmoi/chezmoi.toml");
    let Some(bytes) = read_config_file(&cfg_path, 0o022)? else {
        return Ok(());
    };
    let text = String::from_utf8(bytes).context("invalid UTF-8 in chezmoi.toml")?;
    let parsed: ConfigFile = basic_toml::from_str(&text).context("invalid TOML in chezmoi.toml")?;
    let legacy = parsed.data.machine.trim();
    let has_new = !parsed.data.host.trim().is_empty() || !parsed.data.profile.trim().is_empty();
    ensure!(
        legacy.is_empty() || has_new,
        "legacy M6 config (machine={legacy:?}) requires M7 migration: run `chezmoi init --promptString host=<name>` (or `--promptString profile=<name>`) && chezmoi apply"
    );
    Ok(())
}

pub fn sha256_hex(data: &[u8]) -> String {
    const K: [u32; 64] = [
        0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4,
        0xab1c5ed5, 0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe,
        0x9bdc06a7, 0xc19bf174, 0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f,
        0x4a7484aa, 0x5cb0a9dc, 0x76f988da, 0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7,
        0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967, 0x27b70a85, 0x2e1b2138, 0x4d2c6dfc,
        0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85, 0xa2bfe8a1, 0xa81a664b,
        0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070, 0x19a4c116,
        0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
        0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7,
        0xc67178f2,
    ];
    let mut h: [u32; 8] = [
        0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab,
        0x5be0cd19,
    ];
    let bit_len = (data.len() as u64).wrapping_mul(8);
    let mut msg = Vec::with_capacity(data.len() + 72);
    msg.extend_from_slice(data);
    msg.push(0x80);
    while (msg.len() % 64) != 56 {
        msg.push(0);
    }
    msg.extend_from_slice(&bit_len.to_be_bytes());

    let mut w = [0u32; 64];
    for chunk in msg.as_chunks::<64>().0 {
        for (i, word) in chunk.as_chunks::<4>().0.iter().enumerate() {
            w[i] = u32::from_be_bytes(*word);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16]
                .wrapping_add(s0)
                .wrapping_add(w[i - 7])
                .wrapping_add(s1);
        }
        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut hh] = h;
        for i in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let t1 = hh
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(K[i])
                .wrapping_add(w[i]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let t2 = s0.wrapping_add(maj);

            hh = g;
            g = f;
            f = e;
            e = d.wrapping_add(t1);
            d = c;
            c = b;
            b = a;
            a = t1.wrapping_add(t2);
        }
        h[0] = h[0].wrapping_add(a);
        h[1] = h[1].wrapping_add(b);
        h[2] = h[2].wrapping_add(c);
        h[3] = h[3].wrapping_add(d);
        h[4] = h[4].wrapping_add(e);
        h[5] = h[5].wrapping_add(f);
        h[6] = h[6].wrapping_add(g);
        h[7] = h[7].wrapping_add(hh);
    }
    let mut out = String::with_capacity(64);
    for word in h {
        use std::fmt::Write as _;
        let _ = write!(&mut out, "{word:08x}");
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn private_group_membership_and_modes() {
        assert!(private_group_matches(b"user", 42, 42, b"user", &[]));
        assert!(private_group_matches(b"user", 42, 42, b"user", &[b"user"]));
        assert!(!private_group_matches(b"", 42, 42, b"", &[]));
        assert!(!private_group_matches(b"user", 42, 42, b"shared", &[]));
        assert!(!private_group_matches(b"user", 41, 42, b"user", &[]));
        assert!(!private_group_matches(
            b"user",
            42,
            42,
            b"user",
            &[b"user", b"otheruser"]
        ));
        assert!(safe_runtime_mode(0o775, true, || true));
        assert!(!safe_runtime_mode(0o775, true, || false));
        assert!(!safe_runtime_mode(0o777, true, || true));
        assert!(!safe_runtime_mode(0o664, false, || true));
    }

    #[test]
    fn bootstrap_reads_versioned_machine_context() {
        let path = env::temp_dir().join(format!("context-{}.json", std::process::id()));
        assert!(read_context(&path).is_none());
        let mut value = serde_json::json!({
            "schema_version": 2, "host": "dev", "profile": "", "theme": "light",
            "source_dir": "/src", "working_tree": "/tree",
            "hosts": {"dev": {"bundles": ["core"]}}
        });
        fs::write(&path, value.to_string()).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o664)).unwrap();
        assert!(read_context(&path).is_none(), "group-writable context.json must be rejected");
        fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
        let ctx = read_context(&path).unwrap();
        assert_eq!(ctx.data.active_target().unwrap().bundles, ["core"]);
        assert_eq!(ctx.data.theme, "light");
        value["schema_version"] = 1.into();
        fs::write(&path, value.to_string()).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
        assert!(read_context(&path).is_none());
        fs::remove_file(path).unwrap();
    }

    #[test]
    fn fleet_cannot_escalate_profile_bundles_or_accept_empty_generation() {
        let base = env::temp_dir().join(format!("fleet-auth-{}", std::process::id()));
        let cfg = base.join(".config/dotfiles");
        fs::create_dir_all(&cfg).unwrap();
        let ctx_data: ChezmoiData = serde_json::from_value(serde_json::json!({
            "host": "box",
            "profile": "",
            "profiles": {
                "server": {"description": "Server", "bundles": ["core"], "manageSystem": false}
            },
            "hosts": {
                "box": {"profile": "server", "trust": "shared"}
            },
            "bundles": {
                "core": {},
                "peripherals": {"hardware_providers": ["keymap"]}
            }
        }))
        .unwrap();
        let expected_gen = canonical_generation(&ctx_data).unwrap();
        let write_pair = |ctx_gen: &str, fleet_gen: &str, fleet_profiles: serde_json::Value| {
            let ctx_json = serde_json::json!({
                "schema_version": 2,
                "generation": ctx_gen,
                "source_dir": "/src",
                "working_tree": "/tree",
                "host": "box",
                "profile": "",
                "profiles": {
                    "server": {"description": "Server", "bundles": ["core"], "manageSystem": false}
                },
                "hosts": {
                    "box": {"profile": "server", "trust": "shared"}
                },
                "bundles": {
                    "core": {},
                    "peripherals": {"hardware_providers": ["keymap"]}
                }
            });
            let fleet_json = serde_json::json!({
                "schema_version": 2,
                "generation": fleet_gen,
                "host": "box",
                "profile": "",
                "profiles": fleet_profiles,
                "hosts": {
                    "box": {"profile": "server", "trust": "shared", "wg": true}
                },
                "vpns": {"campus": {"clients": ["box"], "provider": "ivanti-nc", "portal": "https://vpn.example.edu"}},
                "wireguard": {}
            });
            fs::write(cfg.join("context.json"), ctx_json.to_string()).unwrap();
            fs::set_permissions(cfg.join("context.json"), fs::Permissions::from_mode(0o644)).unwrap();
            fs::write(cfg.join("fleet.json"), fleet_json.to_string()).unwrap();
            fs::set_permissions(cfg.join("fleet.json"), fs::Permissions::from_mode(0o600)).unwrap();
        };

        // 1. Valid canonical generation + matching profiles merges vpns/wg cleanly.
        write_pair(
            &expected_gen,
            &expected_gen,
            serde_json::json!({"server": {"description": "Server", "bundles": ["core"], "manageSystem": false}}),
        );
        let ctx_ok = read_context(&cfg.join("context.json")).unwrap();
        let path = cfg.join("fleet.json");
        assert!(read_fleet(&path, &ctx_ok).is_some());

        // The generation digest excludes network relationships, so a pre-cut v2 fleet can match.
        let mut legacy: serde_json::Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        legacy["vpns"]["campus"].as_object_mut().unwrap().remove("clients");
        legacy["hosts"]["box"]["vpns"] = serde_json::json!(["campus"]);
        fs::write(&path, legacy.to_string()).unwrap();
        assert!(read_fleet(&path, &ctx_ok).is_none());

        // 2. Tampering fleet.profiles.server.bundles while preserving generation is rejected.
        write_pair(
            &expected_gen,
            &expected_gen,
            serde_json::json!({"server": {"description": "Server", "bundles": ["core", "peripherals"], "manageSystem": false}}),
        );
        let ctx_tamper = read_context(&cfg.join("context.json")).unwrap();
        assert!(
            read_fleet(&cfg.join("fleet.json"), &ctx_tamper).is_none(),
            "tampered fleet.profiles must be rejected"
        );

        // 3. Two missing/empty generations must NOT be accepted.
        write_pair(
            "",
            "",
            serde_json::json!({"server": {"description": "Server", "bundles": ["core"], "manageSystem": false}}),
        );
        let ctx_empty_gen = read_context(&cfg.join("context.json")).unwrap();
        assert!(
            read_fleet(&cfg.join("fleet.json"), &ctx_empty_gen).is_none(),
            "empty generation pair must be rejected"
        );

        // 4. Forged generation string in context.json itself is rejected.
        write_pair(
            &"0".repeat(64),
            &"0".repeat(64),
            serde_json::json!({"server": {"description": "Server", "bundles": ["core"], "manageSystem": false}}),
        );
        assert!(
            read_context(&cfg.join("context.json")).is_none(),
            "forged context generation must be rejected"
        );

        // 5. Go encoding/json HTML escaping (`&` -> `\u0026`) matches canonical_generation().
        let rd_data: ChezmoiData = serde_json::from_value(serde_json::json!({
            "host": "",
            "profile": "R&D",
            "profiles": {"R&D": {"description": "Research & Dev", "bundles": ["core"]}},
            "hosts": {},
            "bundles": {"core": {}}
        }))
        .unwrap();
        let go_escaped = br#"{"bundles":["core"],"host":"","manageSystem":false,"profile":"R\u0026D","profiles":{"R\u0026D":{"bundles":["core"],"manageSystem":false}},"trust":"public"}"#;
        assert_eq!(canonical_generation(&rd_data).as_deref(), Some(sha256_hex(go_escaped).as_str()));

        fs::remove_dir_all(base).unwrap();
    }
}
