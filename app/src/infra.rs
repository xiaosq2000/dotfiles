//! Shared paths, tool lookup and chezmoi data access. No domain probes.
use crate::model::{ChezmoiData, MachineSpec, VpnProfileSpec, WireguardDefaults};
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

fn is_sole_member_private_group(uid: u32, gid: u32) -> bool {
    // SAFETY: The result and scratch space are live for the lookup. Copy the
    // NUL-terminated name before the scratch buffer is released.
    let user = nss_lookup(|buf| unsafe {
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
    });
    let Some((name, primary_gid)) = user else {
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

pub fn load_chezmoi_data() -> Result<ChezmoiData, String> {
    load_data_with(&[])
}

pub fn load_data_with(flags: &[&str]) -> Result<ChezmoiData, String> {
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
    machine: String,
    machines: BTreeMap<String, MachineSpec>,
    vpns: BTreeMap<String, VpnProfileSpec>,
    wireguard: WireguardDefaults,
}

fn read_fleet(path: &Path, machine: &str) -> Option<Fleet> {
    let bytes = read_config_file(path, 0o077).ok()??;
    let fleet: Fleet = serde_json::from_slice(&bytes).ok()?;
    (fleet.schema_version == 1 && fleet.machine == machine && fleet.machines.contains_key(machine))
        .then_some(fleet)
}

#[derive(serde::Deserialize)]
struct Context {
    schema_version: u32,
    source_dir: String,
    working_tree: String,
    #[serde(flatten)]
    data: ChezmoiData,
}

fn read_context(path: &Path) -> Option<Context> {
    let ctx: Context = serde_json::from_slice(&fs::read(path).ok()?).ok()?;
    (ctx.schema_version == 1
        && !ctx.source_dir.is_empty()
        && !ctx.working_tree.is_empty()
        && ctx.data.machines.contains_key(&ctx.data.machine))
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

// Only readers of the deployed configuration use the cache. Doctor, sync and
// source editing commands must see undeployed changes via chezmoi data.
pub fn deployed_context(home: &Path) -> (Option<String>, ChezmoiData) {
    let dir = xdg_config_home(home).join("dotfiles");
    let in_jail = env::var("DOTFILES_AGENT_JAIL").as_deref() == Ok("1");
    let (source, mut data) = if let Some(mut ctx) = read_context(&dir.join("context.json")) {
        if !in_jail && let Some(fleet) = read_fleet(&dir.join("fleet.json"), &ctx.data.machine) {
            ctx.data.machines = fleet.machines;
            ctx.data.vpns = fleet.vpns;
            ctx.data.wireguard = fleet.wireguard;
        }
        (Some(ctx.source_dir), ctx.data)
    } else if in_jail {
        (None, ChezmoiData::default())
    } else {
        let source = xdg_data_home(home).join("chezmoi");
        (
            source.is_dir().then(|| source.display().to_string()),
            load_chezmoi_data().unwrap_or_default(),
        )
    };
    project_themes(home, &mut data);
    (source, data)
}

/// Return the active machine name from `data`, honoring a non-empty `DOTFILES_MACHINE` override.
pub fn active_machine_name(data: &ChezmoiData) -> String {
    active_machine_name_with_override(data, env::var("DOTFILES_MACHINE").ok().as_deref())
}

/// Pure helper for resolving the active machine name without mutating process env.
pub fn active_machine_name_with_override(
    data: &ChezmoiData,
    machine_override: Option<&str>,
) -> String {
    machine_override
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(data.machine.as_str())
        .to_string()
}

/// Honor the explicit host override used by service commands and provisioning.
pub fn current_machine() -> (String, Option<MachineSpec>) {
    let (_, mut data) = deployed_context(&home_dir());
    let machine = active_machine_name(&data);
    let spec = data.machines.remove(&machine);
    (machine, spec)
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
            "schema_version": 1, "machine":"dev", "theme":"light",
            "source_dir":"/src", "working_tree":"/tree",
            "machines":{"dev":{"bundles":["core"]}}
        });
        fs::write(&path, value.to_string()).unwrap();
        let ctx = read_context(&path).unwrap();
        assert_eq!(ctx.data.machines["dev"].bundles, ["core"]);
        assert_eq!(ctx.data.theme, "light");
        value["schema_version"] = 2.into();
        fs::write(&path, value.to_string()).unwrap();
        assert!(read_context(&path).is_none());
        fs::remove_file(path).unwrap();
    }
}
