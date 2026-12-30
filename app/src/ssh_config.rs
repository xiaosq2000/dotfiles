//! Passive OpenSSH configuration, independent of route and alias policy.
use crate::process::capture;
use std::collections::BTreeMap;
use std::fs;
use std::io::{self, ErrorKind};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Mutex;
use std::time::{Duration, Instant};

pub(crate) const MESH_DROPIN: &str = ".ssh/config.d/10-dotfiles-mesh.conf";
const WG_DROPIN: &str = ".ssh/config.d/10-dotfiles-wg.conf";
const CONFIG: &str = ".ssh/config";

#[derive(Debug, Clone, Default)]
pub(crate) struct SshHostConfig {
    pub hostname: String,
    pub port: u16,
    pub user: Option<String>,
    pub proxy_jump: Option<String>,
    pub control_path: Option<String>,
}

fn parse(home: &Path, output: &str) -> Option<SshHostConfig> {
    let mut cfg = SshHostConfig {
        port: 22,
        ..Default::default()
    };
    for line in output.lines() {
        let Some((key, value)) = line.split_once(' ') else {
            continue;
        };
        let value = value.trim();
        if value.is_empty() {
            continue;
        }
        match key {
            "hostname" => cfg.hostname = value.into(),
            "port" => cfg.port = value.parse().ok()?,
            "user" => cfg.user = Some(value.into()),
            "proxyjump" if value != "none" => cfg.proxy_jump = Some(value.into()),
            "controlpath" if value != "none" => {
                cfg.control_path = Some(match value.strip_prefix("~/") {
                    Some(rest) => home.join(rest).to_string_lossy().into_owned(),
                    None => value.into(),
                });
            }
            _ => {}
        }
    }
    (!cfg.hostname.is_empty()).then_some(cfg)
}

fn valid_alias(alias: &str) -> bool {
    !alias.is_empty() && !alias.starts_with('-') && !alias.chars().any(char::is_control)
}

// The OpenSSH integration test also checks fields outside SshHostConfig.
pub(crate) fn dump(home: &Path, alias: &str) -> Option<String> {
    if !valid_alias(alias) {
        return None;
    }
    let (rc, out, _) = capture(
        Command::new("ssh")
            .arg("-F")
            .arg(home.join(CONFIG))
            .args(["-G", alias])
            .env("DOTFILES_PASSIVE_PROBE", "1")
            .env("DOTFILES_VPN_AUTO", "0"),
        Duration::from_secs(1),
    )?;
    (rc == 0).then_some(out)
}

#[derive(PartialEq, Eq)]
struct Stamp {
    dev: u64,
    ino: u64,
    modified: (i64, i64),
    changed: (i64, i64),
    size: u64,
}

fn stamp(path: PathBuf, expect_dir: bool) -> io::Result<Option<Stamp>> {
    let m = match fs::metadata(path) {
        Ok(m) if (expect_dir && m.is_dir()) || (!expect_dir && m.is_file()) => m,
        Ok(_) => return Err(io::Error::other("unexpected SSH config entry type")),
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e),
    };
    Ok(Some(Stamp {
        dev: m.dev(),
        ino: m.ino(),
        modified: (m.mtime(), m.mtime_nsec()),
        changed: (m.ctime(), m.ctime_nsec()),
        size: m.size(),
    }))
}

type Revision = [Option<Stamp>; 4];

fn revision(home: &Path) -> Option<Revision> {
    Some([
        stamp(home.join(CONFIG), false).ok()?,
        stamp(home.join(".ssh/config.d"), true).ok()?,
        stamp(home.join(MESH_DROPIN), false).ok()?,
        stamp(home.join(WG_DROPIN), false).ok()?,
    ])
}

struct Entry {
    revision: Revision,
    at: Instant,
    config: SshHostConfig,
}

pub(crate) fn resolve(home: &Path, alias: &str) -> Option<SshHostConfig> {
    resolve_with(home, alias, || dump(home, alias))
}

fn resolve_with(
    home: &Path,
    alias: &str,
    probe: impl FnOnce() -> Option<String>,
) -> Option<SshHostConfig> {
    static CACHE: Mutex<BTreeMap<(PathBuf, String), Entry>> = Mutex::new(BTreeMap::new());
    let key = (home.to_owned(), alias.to_owned());
    let before = revision(home)?;
    // Bound freshness for unmanaged Includes and Match exec as well as checking
    // the managed files on every lookup. Never serialize concurrent ssh probes.
    if let Some(entry) = CACHE.lock().ok()?.get(&key)
        && entry.revision == before
        && entry.at.elapsed() < Duration::from_secs(5)
    {
        return Some(entry.config.clone());
    }
    let config = parse(home, &probe()?)?;
    if revision(home)? != before {
        return None; // A swap raced ssh -G. Do not publish a mixed revision.
    }
    CACHE.lock().ok()?.insert(
        key,
        Entry {
            revision: before,
            at: Instant::now(),
            config: config.clone(),
        },
    );
    Some(config)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::DirBuilderExt;

    #[test]
    fn rejects_unsafe_aliases() {
        for alias in [
            "",
            "-V",
            "-oProxyCommand=false",
            "host\nname",
            "x\0",
            "a\u{7f}",
        ] {
            assert!(!valid_alias(alias));
        }
    }

    #[test]
    fn parses_ssh_g() {
        let cfg = parse(
            Path::new("/fixture"),
            "hostname peer\nport 2222\nuser remote\nproxyjump jump\ncontrolpath ~/.ssh/cm\n",
        )
        .unwrap();
        assert_eq!(cfg.hostname, "peer");
        assert_eq!(cfg.port, 2222);
        assert_eq!(cfg.user.as_deref(), Some("remote"));
        assert_eq!(cfg.proxy_jump.as_deref(), Some("jump"));
        assert_eq!(cfg.control_path.as_deref(), Some("/fixture/.ssh/cm"));
        let cfg = parse(
            Path::new("/"),
            "hostname peer\nproxyjump none\ncontrolpath none\n",
        )
        .unwrap();
        assert_eq!(cfg.port, 22);
        assert!(cfg.proxy_jump.is_none() && cfg.control_path.is_none());
    }

    #[test]
    fn cache_hits_and_invalidates_on_atomic_swaps_and_removal() {
        let home = std::env::temp_dir().join(format!("ssh-config-{}", std::process::id()));
        fs::DirBuilder::new().mode(0o700).create(&home).unwrap();
        fs::create_dir_all(home.join(".ssh/config.d")).unwrap();
        fs::write(home.join(CONFIG), "base").unwrap();
        let lookup = |expected: &str| {
            let cfg = resolve_with(&home, "peer", || Some(format!("hostname {expected}"))).unwrap();
            assert_eq!(cfg.hostname, expected);
            assert_eq!(
                resolve_with(&home, "peer", || panic!("cache miss"))
                    .unwrap()
                    .hostname,
                expected
            );
        };
        lookup("base");
        assert!(
            resolve_with(&home, "other", || {
                fs::write(home.join(MESH_DROPIN), "raced").unwrap();
                Some("hostname stale".into())
            })
            .is_none()
        );
        fs::remove_file(home.join(MESH_DROPIN)).unwrap();
        assert!(
            resolve_with(&home, "aba", || {
                std::thread::sleep(Duration::from_millis(15));
                fs::write(home.join(MESH_DROPIN), "transient").unwrap();
                fs::remove_file(home.join(MESH_DROPIN)).unwrap();
                Some("hostname stale-aba".into())
            })
            .is_none()
        );
        for path in [MESH_DROPIN, WG_DROPIN, CONFIG] {
            for value in ["old", "new"] {
                let tmp = home.join("next");
                fs::write(&tmp, value).unwrap();
                fs::rename(tmp, home.join(path)).unwrap();
                lookup(value);
            }
            fs::remove_file(home.join(path)).unwrap();
            if path != CONFIG {
                lookup("base");
            }
        }
        assert!(resolve_with(&home, "peer", || None).is_none());
        fs::remove_dir_all(home).unwrap();
    }
}
