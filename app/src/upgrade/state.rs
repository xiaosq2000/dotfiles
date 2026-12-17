//! Node-local lock, durable pending record, and disposable read-only probe cache.
use super::{Catalog, Layer, Options, Probe, Selection, nvim, runner, sheldon};
use crate::infra::{home_dir, sha256_hex, xdg_config_home, xdg_data_home, xdg_state_home};
use anyhow::{Context, Result, ensure};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::fs::{File, OpenOptions};
use std::io::Write;
use std::os::fd::AsRawFd;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};
use std::{fs, io};

pub fn dir() -> PathBuf {
    xdg_state_home(&home_dir()).join("dotfiles")
}
fn cache_dir() -> PathBuf {
    runner::setting("XDG_CACHE_HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| home_dir().join(".cache"))
        .join("dotfiles")
}
fn marker() -> PathBuf {
    dir().join("upgrade-pending.json")
}

pub fn lock() -> Result<File> {
    // SAFETY: getuid has no preconditions.
    let uid = unsafe { libc::getuid() };
    let root = PathBuf::from(format!("/tmp/dotfiles-{uid}"));
    if let Err(e) = fs::DirBuilder::new().mode(0o700).create(&root)
        && e.kind() != io::ErrorKind::AlreadyExists
    {
        return Err(e.into());
    }
    let meta = fs::symlink_metadata(&root)?;
    ensure!(
        meta.is_dir() && meta.uid() == uid,
        "unsafe upgrade lock directory"
    );
    fs::set_permissions(&root, fs::Permissions::from_mode(0o700))?;
    let file = OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .read(true)
        .custom_flags(libc::O_NOFOLLOW)
        .mode(0o600)
        .open(root.join("upgrade.lock"))?;
    ensure!(file.metadata()?.is_file(), "not a regular lock file");
    // SAFETY: the descriptor stays open for this entire call and until the guard is dropped.
    // lockf interoperates with fcntl.lockf in an in-flight upgrade from the previous release.
    if unsafe { libc::lockf(file.as_raw_fd(), libc::F_LOCK, 0) } != 0 {
        return Err(io::Error::last_os_error().into());
    }
    Ok(file)
}

fn safe(path: &Path) -> Result<()> {
    ensure!(
        !path.is_symlink() && !path.parent().is_some_and(Path::is_symlink),
        "unsafe recovery or cache path: {}",
        path.display()
    );
    Ok(())
}

fn atomic(path: &Path, data: &[u8]) -> Result<()> {
    safe(path)?;
    let parent = path.parent().context("missing parent directory")?;
    fs::create_dir_all(parent)?;
    let temp = parent.join(format!(".upgrade-{}-{}.tmp", std::process::id(), now_ns()));
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&temp)?;
    let result = (|| -> io::Result<()> {
        file.write_all(data)?;
        file.sync_all()?;
        fs::rename(&temp, path)?;
        File::open(parent)?.sync_all()
    })();
    if result.is_err() {
        let _ = fs::remove_file(temp);
    }
    Ok(result?)
}

#[derive(Deserialize, Serialize)]
struct Record {
    schema_version: u32,
    #[serde(default)]
    updated_at: String,
    layers: BTreeSet<Layer>,
}
pub fn pending() -> Result<BTreeSet<Layer>> {
    let path = marker();
    safe(&path)?;
    let file = match OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
    {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(BTreeSet::new()),
        result => result?,
    };
    ensure!(file.metadata()?.is_file(), "unsafe recovery record");
    let record: Record = serde_json::from_reader(file).context("invalid recovery record")?;
    ensure!(
        record.schema_version == 1
            && !record.layers.is_empty()
            && record
                .layers
                .iter()
                .all(|l| matches!(l, Layer::Mise | Layer::Fetch)),
        "invalid recovery record"
    );
    Ok(record.layers)
}

pub fn save(layers: &BTreeSet<Layer>) -> Result<()> {
    let path = marker();
    safe(&path)?;
    if layers.is_empty() {
        match fs::remove_file(path) {
            Ok(()) => File::open(dir())?.sync_all()?,
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(e.into()),
        }
        return Ok(());
    }
    let record = Record {
        schema_version: 1,
        layers: layers.clone(),
        updated_at: DateTime::<Utc>::from(SystemTime::now())
            .format("%Y-%m-%dT%H:%M:%SZ")
            .to_string(),
    };
    atomic(&path, &serde_json::to_vec(&record)?)
}

fn now_ns() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos()
}

fn fingerprint() -> Vec<u128> {
    let home = home_dir();
    let config = xdg_config_home(&home);
    let mut stamp = vec![
        fs::read_to_string(cache_dir().join("upgrade-probe.epoch"))
            .ok()
            .and_then(|s| s.trim().parse().ok())
            .unwrap_or(0),
    ];
    for path in [
        Catalog::path(),
        config.join("mise/config.toml"),
        runner::pixi_home().join("manifests/pixi-global.toml"),
        config.join("dotfiles/downloads.json"),
        dir().join("downloads.lock.json"),
        config.join("nvim/lua/config/pack_specs.lua"),
        xdg_state_home(&home).join("nvim/nvim-pack-lock.json"),
        config.join("sheldon/plugins.toml"),
        xdg_data_home(&home).join("sheldon/plugins.lock"),
    ] {
        stamp.push(
            path.metadata()
                .and_then(|m| m.modified())
                .ok()
                .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                .map_or(0, |d| d.as_nanos()),
        );
    }
    stamp
}

pub fn invalidate() {
    let cache = cache_dir();
    if cache.is_symlink() {
        return;
    }
    let _ = atomic(
        &cache.join("upgrade-probe.epoch"),
        now_ns().to_string().as_bytes(),
    );
    let _ = fs::remove_file(cache.join("upgrade-probe.json"));
}

#[derive(Serialize, Deserialize)]
struct Cache {
    signature: String,
    created: f64,
    probes: BTreeMap<String, Probe>,
}

pub struct Key {
    fingerprint: Vec<u128>,
    signature: String,
    ttl: f64,
}
impl Key {
    pub fn new(
        catalog: &Catalog,
        dirs: &sheldon::Dirs,
        nvim_dirs: &nvim::Dirs,
        selection: &Selection,
        options: Options,
    ) -> Result<Self> {
        let fingerprint = fingerprint();
        let signature = sha256_hex(&serde_json::to_vec(&(
            catalog,
            dirs,
            nvim_dirs,
            selection,
            options.now,
            options.check_rolling,
            &fingerprint,
        ))?);
        let ttl = runner::setting("DOTFILES_UPGRADE_CACHE_TTL")
            .and_then(|v| v.parse::<i64>().ok())
            .unwrap_or(300) as f64;
        Ok(Self {
            fingerprint,
            signature,
            ttl,
        })
    }
    pub fn read(&self) -> Option<(BTreeMap<String, Probe>, f64)> {
        if self.ttl <= 0. {
            return None;
        }
        let path = cache_dir().join("upgrade-probe.json");
        safe(&path).ok()?;
        if !path.is_file() {
            return None;
        }
        let cache: Cache = serde_json::from_slice(&fs::read(path).ok()?).ok()?;
        let age = now_ns() as f64 / 1e9 - cache.created;
        (cache.signature == self.signature
            && (0.0..=self.ttl).contains(&age)
            && self.fingerprint == fingerprint())
        .then_some((cache.probes, age))
    }
    pub fn write(&self, probes: &BTreeMap<String, Probe>) {
        if self.ttl <= 0.
            || probes.values().any(|p| p.status != "ok" || p.failed > 0)
            || fingerprint() != self.fingerprint
        {
            return;
        }
        let payload = serde_json::json!({"signature":self.signature,"created":now_ns() as f64/1e9,"probes":probes});
        let _ = atomic(
            &cache_dir().join("upgrade-probe.json"),
            payload.to_string().as_bytes(),
        );
    }
}
