//! Local defaults shared by the launcher, CLI, doctor and TUI.
use super::{plan, policy};
use crate::model::{JailOverrides, JailOverridesSummary, JailPathOverride, PolicyFile};
use anyhow::{Context, Result, bail, ensure};
use std::collections::BTreeMap;
use std::fs::{self, Metadata, OpenOptions};
use std::io::{ErrorKind, Read, Write};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};

const STATE_FILE: &str = "dotfiles/jail/overrides.json";
pub const LOCKED: &str = "$HOME allowlist · secret masks · .git/{hooks,config} RO · TCP 23001, 23004";

pub fn overrides_path(home: &Path, env: &BTreeMap<String, String>) -> PathBuf {
    env.get("XDG_STATE_HOME")
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| home.join(".local/state"))
        .join(STATE_FILE)
}

pub fn default_overrides_path(home: &Path) -> PathBuf {
    crate::infra::xdg_state_home(home).join(STATE_FILE)
}

#[derive(Debug, PartialEq, Eq)]
pub enum OverrideLoadState {
    Absent,
    Valid(JailOverrides),
    Invalid(String),
}

fn owned(meta: &Metadata) -> bool {
    // SAFETY: getuid takes no arguments and has no preconditions.
    meta.uid() == unsafe { libc::getuid() }
}

fn lstat(path: &Path) -> Result<Option<Metadata>> {
    match path.symlink_metadata() {
        Ok(meta) => Ok(Some(meta)),
        Err(err) if err.kind() == ErrorKind::NotFound => Ok(None),
        Err(err) => Err(err).with_context(|| format!("cannot inspect {}", path.display())),
    }
}

fn check_parent(path: &Path) -> Result<()> {
    let jail = path.parent().unwrap();
    for (dir, mask) in [(jail.parent().unwrap(), 0o002), (jail, 0o077)] {
        if let Some(meta) = lstat(dir)? {
            ensure!(
                meta.is_dir() && owned(&meta) && meta.mode() & mask == 0,
                "unsafe jail state directory: {}",
                dir.display()
            );
        }
    }
    Ok(())
}

fn validate(ov: &JailOverrides) -> Result<()> {
    ensure!(
        ov.schema_version == 1,
        "unsupported jail overrides schema_version"
    );
    for entry in ov.extra_ro.iter().chain(&ov.extra_rw) {
        ensure!(
            Path::new(&entry.path).is_absolute() && !entry.path.contains('\0'),
            "expected an absolute jail path without NUL bytes"
        );
    }
    Ok(())
}

fn read_state(path: &Path) -> Result<Option<JailOverrides>> {
    check_parent(path)?;
    let Some(before) = lstat(path)? else {
        return Ok(None);
    };
    ensure!(before.is_file(), "expected a regular file");
    let mut file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)?;
    let meta = file.metadata()?;
    ensure!(
        (meta.dev(), meta.ino()) == (before.dev(), before.ino())
            && meta.is_file()
            && owned(&meta)
            && meta.mode() & 0o077 == 0,
        "expected an owned private file (0600)"
    );
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes)?;
    // Typed decoding rejects duplicate fields. Check the original shape too:
    // serde structs otherwise accept positional sequences as well as maps.
    let ov: JailOverrides = serde_json::from_slice(&bytes)?;
    let raw: serde_json::Value = serde_json::from_slice(&bytes)?;
    ensure!(
        raw.is_object()
            && ["extra_ro", "extra_rw"].iter().all(|key| {
                raw[key]
                    .as_array()
                    .is_none_or(|items| items.iter().all(serde_json::Value::is_object))
            }),
        "jail overrides and path entries must be JSON objects"
    );
    validate(&ov)?;
    Ok(Some(ov))
}

fn load_path(path: &Path) -> OverrideLoadState {
    match read_state(path) {
        Ok(None) => OverrideLoadState::Absent,
        Ok(Some(ov)) => OverrideLoadState::Valid(ov),
        Err(err) => OverrideLoadState::Invalid(format!(
            "invalid jail overrides at {}: {err:#}; check permissions or run `dotfiles agent jail reset`",
            path.display()
        )),
    }
}

pub fn load(home: &Path, env: &BTreeMap<String, String>) -> OverrideLoadState {
    load_path(&overrides_path(home, env))
}

pub fn load_default(home: &Path) -> OverrideLoadState {
    load_path(&default_overrides_path(home))
}

impl OverrideLoadState {
    pub fn into_defaults(self) -> Result<JailOverrides> {
        match self {
            Self::Absent => Ok(JailOverrides::default()),
            Self::Valid(ov) => Ok(ov),
            Self::Invalid(msg) => bail!("{msg}"),
        }
    }
}

pub fn load_for_mutation(home: &Path) -> Result<JailOverrides> {
    load_default(home).into_defaults()
}

pub fn save(home: &Path, ov: &JailOverrides) -> Result<()> {
    policy::inspect_policy(&crate::infra::xdg_config_home(home).join("dotfiles/policy.json"))?;
    validate(ov)?;
    let path = default_overrides_path(home);
    let dir = path.parent().unwrap();
    fs::DirBuilder::new().recursive(true).mode(0o700).create(dir.parent().unwrap())?;
    check_parent(&path)?;
    if lstat(dir)?.is_none() {
        fs::DirBuilder::new().mode(0o700).create(dir)?;
    }
    // Recheck both directories and the existing target before replacing it.
    load_path(&path).into_defaults()?;
    let tmp = dir.join(format!(".overrides.{}.tmp", std::process::id()));
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&tmp)?;
    let result = (|| {
        serde_json::to_writer_pretty(&mut file, ov)?;
        file.write_all(b"\n")?;
        file.sync_all()?;
        fs::rename(&tmp, &path)?;
        Ok(())
    })();
    if result.is_err() {
        let _ = fs::remove_file(tmp);
    }
    result
}

pub fn reset(home: &Path) -> Result<bool> {
    policy::inspect_policy(&crate::infra::xdg_config_home(home).join("dotfiles/policy.json"))?;
    let path = default_overrides_path(home);
    check_parent(&path)?;
    let Some(meta) = lstat(&path)? else {
        return Ok(false);
    };
    ensure!(
        owned(&meta) && (meta.is_file() || meta.is_symlink()),
        "refusing to remove unsafe jail overrides: {}",
        path.display()
    );
    fs::remove_file(path)?;
    Ok(true)
}

pub fn active_relaxations(ov: &JailOverrides) -> Vec<String> {
    let mut tags = Vec::new();
    for (enabled, tag) in [
        (ov.allow_ssh, "+ssh"),
        (ov.allow_herdr, "+herdr"),
        (ov.allow_x11, "+x11"),
        (ov.mask_gh, "gh-masked"),
    ] {
        if enabled {
            tags.push(tag.to_string());
        }
    }
    for (kind, entries) in [("ro", &ov.extra_ro), ("rw", &ov.extra_rw)] {
        let count = entries.iter().filter(|e| e.enabled).count();
        if count > 0 {
            tags.push(format!("+{kind}({count})"));
        }
    }
    tags
}

pub fn summarize(home: &Path) -> JailOverridesSummary {
    let (overrides, error) = match load_default(home).into_defaults() {
        Ok(ov) => (ov, None),
        Err(err) => (JailOverrides::default(), Some(err.to_string())),
    };
    let active_relaxations = active_relaxations(&overrides);
    let status = if error.is_some() {
        "error"
    } else if active_relaxations.is_empty() {
        "strict"
    } else {
        "relaxed"
    };
    JailOverridesSummary {
        path: default_overrides_path(home).display().to_string(),
        status: status.into(),
        error,
        overrides,
        active_relaxations,
    }
}

pub fn validate_extra_path(
    raw: &str,
    writable: bool,
    home: &Path,
    policy: &PolicyFile,
    env: &BTreeMap<String, String>,
) -> Result<String> {
    let home = home.canonicalize().context("cannot resolve $HOME")?;
    let path = plan::expand_home(Path::new(raw.trim()), &home);
    ensure!(path.is_absolute(), "expected an absolute directory path");
    let path = path
        .canonicalize()
        .with_context(|| format!("cannot resolve {}", path.display()))?;
    ensure!(path.is_dir(), "expected a directory: {}", path.display());
    let runtime = policy::detect_runtime_dir(env);
    if writable {
        let roots = policy::protected_nonwritable_roots(&home, policy, runtime.as_deref(), env);
        policy::validate_rw_target(&path, "--rw", &home, &roots)?;
    } else {
        let roots = policy::protected_secret_roots(&home, policy, runtime.as_deref());
        policy::validate_ro_target(&path, "--ro", &home, &roots)?;
    }
    path.into_os_string()
        .into_string()
        .map_err(|_| anyhow::anyhow!("expected a UTF-8 directory path"))
}

pub fn validate_local_path(home: &Path, raw: &str, writable: bool) -> Result<String> {
    let env = super::environment();
    validate_extra_path(raw, writable, home, &policy::load_policy(None, &env)?, &env)
}

fn entries(ov: &mut JailOverrides, writable: bool) -> &mut Vec<JailPathOverride> {
    if writable {
        &mut ov.extra_rw
    } else {
        &mut ov.extra_ro
    }
}

pub fn add_path(ov: &mut JailOverrides, writable: bool, path: String, enabled: bool) -> bool {
    let list = entries(ov, writable);
    if let Some(entry) = list.iter_mut().find(|e| e.path == path) {
        return std::mem::replace(&mut entry.enabled, enabled) != enabled;
    }
    list.push(JailPathOverride { path, enabled });
    true
}

pub fn toggle_path(ov: &mut JailOverrides, writable: bool, path: &str) -> bool {
    let Some(entry) = entries(ov, writable).iter_mut().find(|e| e.path == path) else {
        return false;
    };
    entry.enabled = !entry.enabled;
    true
}

pub fn remove_path(ov: &mut JailOverrides, writable: bool, path: &str) -> bool {
    let list = entries(ov, writable);
    let before = list.len();
    list.retain(|e| e.path != path);
    list.len() != before
}

// Run writers in a separate process: never mutate shared process environment
// or touch a developer's real XDG state, even when HOME is already temporary.
#[cfg(test)]
pub(crate) fn test_home() -> Option<PathBuf> {
    let thread = std::thread::current();
    let name = thread.name().unwrap();
    if std::env::var("DOTFILES_JAIL_TEST").as_deref() == Ok(name) {
        let home = crate::infra::home_dir();
        assert!(
            home.file_name()
                .unwrap()
                .to_string_lossy()
                .starts_with("dotfiles-jail-test-")
        );
        assert_eq!(
            default_overrides_path(&home),
            home.join(".local/state").join(STATE_FILE)
        );
        return Some(home);
    }
    let home =
        std::env::temp_dir().join(format!("dotfiles-jail-test-{}-{name}", std::process::id()));
    fs::create_dir(&home).unwrap();
    let status = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", name, "--nocapture"])
        .env("HOME", &home)
        .env("DOTFILES_JAIL_TEST", name)
        .env_remove("XDG_STATE_HOME")
        .env_remove("XDG_CONFIG_HOME")
        .status()
        .unwrap();
    fs::remove_dir_all(home).unwrap();
    assert!(status.success());
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use OverrideLoadState::*;
    use std::os::unix::fs::{PermissionsExt, symlink};

    #[test]
    fn private_state_and_recovery() -> Result<()> {
        let Some(home) = test_home() else {
            return Ok(());
        };
        let file = default_overrides_path(&home);
        let dir = file.parent().unwrap();
        let parent = dir.parent().unwrap();
        assert_eq!(load_default(&home), Absent);
        assert!(!reset(&home)?);
        let mut ov = JailOverrides {
            allow_ssh: true,
            ..Default::default()
        };
        assert!(add_path(&mut ov, false, "/offline".into(), false));
        assert!(add_path(&mut ov, false, "/offline".into(), true));
        assert_eq!(active_relaxations(&ov), ["+ssh", "+ro(1)"]);
        save(&home, &ov)?;
        assert_eq!(dir.metadata()?.mode() & 0o777, 0o700);
        assert_eq!(file.metadata()?.mode() & 0o777, 0o600);
        fs::set_permissions(parent, fs::Permissions::from_mode(0o775))?;
        assert_eq!(load(&home, &BTreeMap::new()), Valid(ov.clone()));
        for (path, bad, good) in [
            (parent, 0o777, 0o775),
            (dir, 0o750, 0o700),
            (&file, 0o644, 0o600),
        ] {
            fs::set_permissions(path, fs::Permissions::from_mode(bad))?;
            assert!(matches!(load_default(&home), Invalid(_)));
            assert!(save(&home, &ov).is_err());
            fs::set_permissions(path, fs::Permissions::from_mode(good))?;
        }
        assert!(reset(&home)?);
        let target = home.join("target");
        fs::write(&target, "{}")?;
        symlink(&target, &file)?;
        assert!(matches!(load_default(&home), Invalid(_)));
        assert!(reset(&home)? && target.is_file());
        fs::create_dir(&file)?;
        assert!(reset(&home).is_err());
        fs::rename(dir, home.join("other"))?;
        symlink(home.join("other"), dir)?;
        assert!(matches!(load_default(&home), Invalid(_)));
        assert!(save(&home, &ov).is_err() && reset(&home).is_err());
        Ok(())
    }

    #[test]
    fn malformed_state_is_never_overwritten() -> Result<()> {
        let Some(home) = test_home() else {
            return Ok(());
        };
        save(&home, &JailOverrides::default())?;
        for raw in [
            "{",
            "{}",
            r#"{"schema_version":2}"#,
            r#"{"schema_version":1,"unknown":0}"#,
            r#"{"schema_version":1,"allow_ssh":true,"allow_ssh":false}"#,
            "[1,false,false,false,false,[],[]]",
            r#"{"schema_version":1,"extra_ro":[["/path",true]]}"#,
            r#"{"schema_version":1,"extra_rw":[{"path":"relative","enabled":false}]}"#,
            r#"{"schema_version":1,"extra_rw":[{"path":"/a\u0000b","enabled":true}]}"#,
        ] {
            fs::write(default_overrides_path(&home), raw)?;
            assert_eq!(summarize(&home).status, "error", "{raw}");
            assert!(
                load_for_mutation(&home)
                    .unwrap_err()
                    .to_string()
                    .contains("agent jail reset")
            );
            assert!(save(&home, &JailOverrides::default()).is_err());
        }
        assert!(reset(&home)?);
        Ok(())
    }

    #[test]
    fn extra_directories_use_launcher_policy() -> Result<()> {
        let Some(home) = test_home() else {
            return Ok(());
        };
        let policy = policy::default_policy();
        let env = BTreeMap::from([
            (
                "XDG_RUNTIME_DIR".into(),
                home.join("runtime").display().to_string(),
            ),
            (
                "XDG_STATE_HOME".into(),
                home.join("state").display().to_string(),
            ),
        ]);
        let check = |raw, rw| validate_extra_path(raw, rw, &home, &policy, &env);
        for dir in [
            "work",
            ".ssh",
            ".secrets",
            ".config/gh",
            "runtime",
            ".config/git",
            "state/dotfiles/jail",
        ] {
            fs::create_dir_all(home.join(dir))?;
        }
        fs::write(home.join(".ssh/key"), "")?;
        symlink(".secrets", home.join("link"))?;
        for rw in [false, true] {
            assert_eq!(check(" ~/work ", rw)?, home.join("work").to_str().unwrap());
            for path in [
                "work",
                "~",
                "~/..",
                "~/.ssh",
                "~/.ssh/key",
                "~/.secrets",
                "~/link",
                "~/.config/gh",
                "~/runtime",
            ] {
                assert!(check(path, rw).is_err(), "{path}");
            }
        }
        assert!(check("~/.config/git", false).is_ok());
        assert!(check("~/.config/git", true).is_err());
        assert!(check("~/state/dotfiles/jail", true).is_err());
        Ok(())
    }
}
