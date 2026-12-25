//! Persistent per-user defaults shared by agent diagnostics, the CLI and the TUI.
use crate::infra::xdg_state_home;
use crate::model::{JailOverrides, JailOverridesSummary, JailPathOverride, PolicyFile};
use anyhow::{Context, Result, ensure};
use std::env;
use std::fs::{self, DirBuilder, Metadata, OpenOptions};
use std::io::{self, Read, Write};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};

pub const SCHEMA_VERSION: u32 = 1;

pub fn overrides_path(home: &Path) -> PathBuf {
    xdg_state_home(home).join("dotfiles/jail/overrides.json")
}

#[derive(Debug, PartialEq, Eq)]
pub enum OverrideLoadState {
    Absent,
    Valid(JailOverrides),
    Invalid(String),
}

fn uid() -> u32 {
    // SAFETY: getuid has no preconditions.
    unsafe { libc::getuid() }
}

fn metadata(path: &Path) -> io::Result<Option<Metadata>> {
    match path.symlink_metadata() {
        Ok(meta) => Ok(Some(meta)),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

fn check_parent(path: &Path) -> Result<()> {
    let parent = path.parent().unwrap();
    let shared = parent.parent().unwrap();
    // Shared state may use a user-private group (umask 0002). Only jail/
    // carries overrides and must disallow all group and other access.
    let Some(meta) = metadata(shared)? else {
        return Ok(());
    };
    ensure!(
        meta.is_dir() && meta.uid() == uid() && meta.mode() & 0o002 == 0,
        "{} must be an owned, non-symlink directory without world write access (chmod o-w)",
        shared.display()
    );
    if let Some(meta) = metadata(parent)? {
        ensure!(
            meta.is_dir() && meta.uid() == uid() && meta.mode() & 0o077 == 0,
            "{} must be an owned, non-symlink private directory (chmod 0700)",
            parent.display()
        );
    }
    Ok(())
}

fn check_file(meta: &Metadata) -> Result<()> {
    ensure!(
        meta.is_file() && meta.uid() == uid(),
        "expected an owned regular file, not a symlink"
    );
    ensure!(
        meta.mode() & 0o077 == 0,
        "unsafe file permissions; chmod 0600"
    );
    Ok(())
}

// Validate the stored shape even for disabled entries. A mount may be offline;
// existence and policy checks belong at selection time and in the launcher.
fn validate(overrides: &JailOverrides) -> Result<()> {
    ensure!(
        overrides.schema_version == SCHEMA_VERSION,
        "unsupported schema_version {}",
        overrides.schema_version
    );
    for entry in overrides.extra_ro.iter().chain(&overrides.extra_rw) {
        ensure!(
            Path::new(&entry.path).is_absolute() && !entry.path.contains('\0'),
            "extra mount paths must be absolute and contain no NUL"
        );
    }
    Ok(())
}

fn read_overrides(path: &Path) -> Result<Option<JailOverrides>> {
    check_parent(path)?;
    let Some(before) = metadata(path)? else {
        return Ok(None);
    };
    check_file(&before)?;
    let mut file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)?;
    let opened = file.metadata()?;
    check_file(&opened)?;
    ensure!(
        (before.dev(), before.ino()) == (opened.dev(), opened.ino()),
        "file changed while opening"
    );
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes)?;
    // Deserialize directly to reject duplicate keys. Serde also accepts positional
    // arrays for structs, but the runtime requires JSON objects at both levels.
    let overrides: JailOverrides = serde_json::from_slice(&bytes)?;
    let json: serde_json::Value = serde_json::from_slice(&bytes)?;
    ensure!(json.is_object(), "expected a JSON object");
    for key in ["extra_ro", "extra_rw"] {
        if let Some(entries) = json[key].as_array() {
            ensure!(
                entries.iter().all(serde_json::Value::is_object),
                "{key} entries must be JSON objects"
            );
        }
    }
    validate(&overrides)?;
    Ok(Some(overrides))
}

pub fn load(home: &Path) -> OverrideLoadState {
    match read_overrides(&overrides_path(home)) {
        Ok(None) => OverrideLoadState::Absent,
        Ok(Some(overrides)) => OverrideLoadState::Valid(overrides),
        Err(e) => OverrideLoadState::Invalid(format!(
            "{e:#}; fix the state or run 'dotfiles agent jail reset'"
        )),
    }
}

pub fn load_for_mutation(home: &Path) -> Result<JailOverrides> {
    match load(home) {
        OverrideLoadState::Absent => Ok(JailOverrides::default()),
        OverrideLoadState::Valid(overrides) => Ok(overrides),
        OverrideLoadState::Invalid(err) => Err(anyhow::anyhow!(err)),
    }
}

pub fn save(home: &Path, overrides: &JailOverrides) -> Result<()> {
    validate(overrides)?;
    let path = overrides_path(home);
    let parent = path.parent().unwrap();
    fs::create_dir_all(parent.parent().unwrap())?;
    // Validate the shared directory before creating anything beneath it.
    check_parent(&path)?;
    if let Err(e) = DirBuilder::new().mode(0o700).create(parent)
        && e.kind() != io::ErrorKind::AlreadyExists
    {
        return Err(e.into());
    }
    check_parent(&path)?;
    if let Some(meta) = metadata(&path)? {
        check_file(&meta)?;
    }

    let tmp = parent.join(format!(".overrides.{}.tmp", std::process::id()));
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&tmp)
        .with_context(|| format!("creating {}", tmp.display()))?;
    let result = (|| -> Result<()> {
        serde_json::to_writer_pretty(&mut file, overrides)?;
        file.write_all(b"\n")?;
        file.sync_all()?;
        fs::rename(&tmp, &path)?;
        Ok(())
    })();
    if result.is_err() {
        let _ = fs::remove_file(tmp);
    }
    result.with_context(|| format!("saving {}", path.display()))
}

pub fn reset(home: &Path) -> Result<bool> {
    let path = overrides_path(home);
    check_parent(&path)?;
    let Some(meta) = metadata(&path)? else {
        return Ok(false);
    };
    ensure!(
        (meta.is_file() || meta.is_symlink()) && meta.uid() == uid(),
        "refusing to remove {}: expected an owned file or symlink",
        path.display()
    );
    fs::remove_file(path)?;
    Ok(true)
}

pub fn active_relaxations(overrides: &JailOverrides) -> Vec<String> {
    let mut active = Vec::new();
    for (enabled, badge) in [
        (overrides.allow_ssh, "+ssh"),
        (overrides.allow_herdr, "+herdr"),
        (overrides.allow_x11, "+x11"),
        (overrides.mask_gh, "gh-masked"),
    ] {
        if enabled {
            active.push(badge.to_owned());
        }
    }
    for (mode, entries) in [("ro", &overrides.extra_ro), ("rw", &overrides.extra_rw)] {
        let n = entries.iter().filter(|entry| entry.enabled).count();
        if n > 0 {
            active.push(format!("+{mode}({n})"));
        }
    }
    active
}

pub fn summarize(home: &Path) -> JailOverridesSummary {
    let (overrides, error) = match load(home) {
        OverrideLoadState::Absent => (JailOverrides::default(), None),
        OverrideLoadState::Valid(overrides) => (overrides, None),
        OverrideLoadState::Invalid(err) => (JailOverrides::default(), Some(err)),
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
        path: overrides_path(home).display().to_string(),
        status: status.to_owned(),
        error,
        overrides,
        active_relaxations,
    }
}

// Keep the built-in minimum protections in sync with agent-jail's DEFAULT_POLICY.
// Deployed policy can extend these lists, never remove their protections.
const SECRET_ROOTS: &[&str] = &[
    ".secrets",
    ".local/share/dotfiles/vpn",
    ".local/share/dotfiles/wg",
    ".local/share/dotfiles/alma",
    ".config/dotfiles/alma",
    ".config/rbw",
    ".cache/rbw",
    ".local/share/rbw",
    ".local/share/uv/credentials",
    ".config/chezmoi/key.txt",
    ".aws/credentials",
    ".netrc",
    ".git-credentials",
    ".cargo/credentials",
    ".cargo/credentials.toml",
    ".huggingface/token",
    ".cache/huggingface/token",
    ".cache/huggingface/stored_tokens",
    ".claude/.credentials.json",
    ".codex/auth.json",
    ".pi/agent/auth.json",
    ".config/gh",
    ".ssh",
];

const NONWRITABLE_ROOTS: &[&str] = &[
    ".pixi",
    ".local/share/mise",
    ".local/opt/dotfiles",
    ".local/bin",
    ".local/libexec/dotfiles",
    ".local/texlive",
    ".local/share/sbc",
    ".local/share/sheldon",
    ".local/share/pnpm",
    ".local/share/uv/python",
    ".local/share/uv/tools",
    ".local/share/nvim",
    ".cargo/bin",
    ".rustup",
    ".config/btop",
    ".config/dotfiles",
    ".config/fzf",
    ".config/git",
    ".config/lazygit",
    ".config/mise",
    ".config/nvim",
    ".config/pixi",
    ".config/tex-fmt",
    ".config/tmux",
    ".config/sheldon",
    ".config/starship",
    ".config/yazi",
    ".sh_utils",
    ".agents",
    ".terminfo",
    ".bashrc",
    ".zshenv",
    ".zshrc",
    ".profile",
    ".gitconfig",
    ".latexmkrc",
    ".dircolors",
    ".config/starship.toml",
    ".config/chezmoi/chezmoi.toml",
    ".cache/zsh",
    ".cache/pre-commit",
    ".cache/nvim",
    ".config/gh-agent",
    ".local/state/dotfiles/jail",
];

pub fn expand_home(raw: &str, home: &Path) -> PathBuf {
    match raw.strip_prefix("~/") {
        Some(rest) => home.join(rest.trim_start_matches('/')),
        None if raw == "~" => home.to_owned(),
        None => PathBuf::from(raw),
    }
}

fn check_overlap(target: &Path, root: &Path) -> Result<(), String> {
    let overlaps = |p: &Path| target.starts_with(p) || p.starts_with(target);
    // Also resolve symlinked parents of protected files not created yet.
    let mut existing = root;
    let resolved = loop {
        match existing.canonicalize() {
            Ok(path) => break path.join(root.strip_prefix(existing).unwrap()),
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                let Some(parent) = existing.parent() else {
                    return Err(format!("cannot resolve protected path {}", root.display()));
                };
                existing = parent;
            }
            Err(e) => {
                return Err(format!(
                    "cannot resolve protected path {}: {e}",
                    root.display()
                ));
            }
        }
    };
    if overlaps(root) || overlaps(&resolved) {
        return Err(format!(
            "directory overlaps protected path {}",
            root.display()
        ));
    }
    Ok(())
}

pub fn validate_extra_path(
    raw: &str,
    writable: bool,
    home: &Path,
    policy: Option<&PolicyFile>,
) -> Result<String, String> {
    let path = expand_home(raw.trim(), home);
    if !path.is_absolute() {
        return Err("enter an absolute directory path or ~/path".into());
    }
    let target = path
        .canonicalize()
        .map_err(|e| format!("cannot resolve {}: {e}", path.display()))?;
    if !target.is_dir() {
        return Err(format!("{} is not a directory", target.display()));
    }
    let home = home
        .canonicalize()
        .map_err(|e| format!("cannot resolve $HOME: {e}"))?;
    if home.starts_with(&target) {
        return Err("refusing $HOME or an ancestor of $HOME".into());
    }
    let protect = |rel: &str| check_overlap(&target, &home.join(rel));
    for root in SECRET_ROOTS {
        protect(root)?;
    }
    if writable {
        check_overlap(&target, overrides_path(&home).parent().unwrap())?;
        for root in NONWRITABLE_ROOTS {
            protect(root)?;
        }
    }
    if let Some(policy) = policy {
        let secrets = &policy.secrets;
        for root in secrets.masked_dirs.iter().chain(&secrets.masked_files) {
            protect(root)?;
        }
        if writable {
            let jail = &policy.jail;
            for root in jail
                .home_ro_dirs
                .iter()
                .chain(&jail.home_ro_files)
                .chain(&jail.hide_home_dirs)
            {
                protect(root)?;
            }
            if !jail.gh_agent_dir.is_empty() {
                protect(&jail.gh_agent_dir)?;
            }
        }
    }
    for runtime in [
        env::var_os("XDG_RUNTIME_DIR").map(PathBuf::from),
        Some(PathBuf::from(format!("/run/user/{}", uid()))),
    ]
    .into_iter()
    .flatten()
    .filter(|dir| dir.is_dir())
    {
        check_overlap(&target, &runtime)?;
    }
    target
        .into_os_string()
        .into_string()
        .map_err(|_| "directory path is not UTF-8".into())
}

#[cfg_attr(not(test), allow(dead_code))] // Used by the TUI path editor.
pub fn complete_directory_input(raw: &str, home: &Path) -> (String, Vec<String>) {
    let input = if raw == "~" { "~/" } else { raw };
    let (base, prefix) = input.split_at(input.rfind('/').map_or(0, |i| i + 1));
    let parent = if base.is_empty() {
        PathBuf::from(".")
    } else {
        expand_home(base, home)
    };
    let Ok(entries) = fs::read_dir(parent) else {
        return (input.to_owned(), Vec::new());
    };
    let mut candidates: Vec<_> = entries
        .flatten()
        .filter_map(|entry| {
            let name = entry.file_name().into_string().ok()?;
            (name.starts_with(prefix)
                && (!name.starts_with('.') || prefix.starts_with('.'))
                && entry.path().is_dir())
            .then(|| format!("{base}{name}"))
        })
        .collect();
    candidates.sort();
    let completed = match candidates.as_slice() {
        [] => input.to_owned(),
        [only] => format!("{only}/"),
        [first, .., last] => first
            .chars()
            .zip(last.chars())
            .take_while(|(a, b)| a == b)
            .map(|(a, _)| a)
            .collect(),
    };
    (completed, candidates)
}

fn paths(overrides: &mut JailOverrides, writable: bool) -> &mut Vec<JailPathOverride> {
    if writable {
        &mut overrides.extra_rw
    } else {
        &mut overrides.extra_ro
    }
}

pub fn add_path(
    overrides: &mut JailOverrides,
    writable: bool,
    canonical_path: String,
    enabled: bool,
) -> bool {
    let entries = paths(overrides, writable);
    if let Some(entry) = entries
        .iter_mut()
        .find(|entry| entry.path == canonical_path)
    {
        entry.enabled = enabled;
        return false;
    }
    entries.push(JailPathOverride {
        path: canonical_path,
        enabled,
    });
    true
}

pub fn toggle_path(overrides: &mut JailOverrides, writable: bool, path: &str) -> bool {
    let Some(entry) = paths(overrides, writable)
        .iter_mut()
        .find(|entry| entry.path == path)
    else {
        return false;
    };
    entry.enabled = !entry.enabled;
    true
}

pub fn remove_path(overrides: &mut JailOverrides, writable: bool, path: &str) -> bool {
    let entries = paths(overrides, writable);
    let len = entries.len();
    entries.retain(|entry| entry.path != path);
    entries.len() != len
}

// Never point a mutation test at a developer's XDG_STATE_HOME or change the
// process environment under other tests running in parallel.
#[cfg(test)]
pub(crate) fn with_test_home(test: impl FnOnce(&Path)) {
    let thread = std::thread::current();
    let name = thread.name().unwrap();
    if env::var_os("XDG_STATE_HOME").is_some() {
        let status = std::process::Command::new(env::current_exe().unwrap())
            .args(["--exact", name])
            .env_remove("XDG_STATE_HOME")
            .status()
            .unwrap();
        assert!(status.success());
        return;
    }
    let home = env::temp_dir().join(format!("dotfiles-{}-{name}", std::process::id()));
    DirBuilder::new().mode(0o700).create(&home).unwrap();
    test(&home);
    fs::remove_dir_all(home).unwrap();
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::{PermissionsExt, symlink};

    fn chmod(path: &Path, mode: u32) {
        fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
    }

    fn assert_invalid(home: &Path) {
        assert!(matches!(load(home), OverrideLoadState::Invalid(_)));
        assert!(load_for_mutation(home).is_err());
        let summary = summarize(home);
        assert_eq!(summary.status, "error");
        assert!(summary.error.unwrap().contains("dotfiles agent jail reset"));
        assert_eq!(summary.overrides, JailOverrides::default());
        assert!(summary.active_relaxations.is_empty());
    }

    #[test]
    fn round_trip_private_state_and_reset() {
        with_test_home(|home| {
            let path = overrides_path(home);
            assert_eq!(load(home), OverrideLoadState::Absent);
            assert_eq!(summarize(home).status, "strict");
            assert!(!reset(home).unwrap());
            assert!(!path.exists());

            let mut ov = load_for_mutation(home).unwrap();
            assert_eq!(ov.schema_version, 1);
            add_path(&mut ov, false, "/offline".into(), false);
            save(home, &ov).unwrap();
            assert_eq!(
                path.parent().unwrap().metadata().unwrap().mode() & 0o777,
                0o700
            );
            assert_eq!(summarize(home).status, "strict");
            let old = fs::File::open(&path).unwrap();
            ov.allow_ssh = true;
            save(home, &ov).unwrap();
            assert_ne!(
                old.metadata().unwrap().ino(),
                path.metadata().unwrap().ino()
            );
            assert_eq!(path.metadata().unwrap().mode() & 0o777, 0o600);
            assert_eq!(load(home), OverrideLoadState::Valid(ov.clone()));
            let summary = summarize(home);
            assert_eq!(summary.status, "relaxed");
            assert_eq!(summary.active_relaxations, ["+ssh"]);
            assert_eq!(summary.overrides, ov);
            assert!(summary.error.is_none());
            ov.schema_version += 1;
            assert!(save(home, &ov).is_err());
            assert!(reset(home).unwrap());
            assert_eq!(load(home), OverrideLoadState::Absent);
        });
    }

    #[test]
    fn malformed_or_unsupported_state_is_not_silently_replaced() {
        with_test_home(|home| {
            let path = overrides_path(home);
            save(home, &JailOverrides::default()).unwrap();
            for invalid in [
                "{",
                "{}",
                r#"{"schema_version":2}"#,
                r#"[1,true,false,false,false,[],[]]"#,
                r#"{"schema_version":1,"extra_ro":[["/p",true]]}"#,
                r#"{"schema_version":1,"allow_ssh":true,"allow_ssh":false}"#,
                r#"{"schema_version":1,"unknown":true}"#,
                r#"{"schema_version":1,"allow_x11":1}"#,
                r#"{"schema_version":1,"extra_ro":[{"path":"/p","enabled":true,"typo":0}]}"#,
                r#"{"schema_version":1,"extra_rw":[{"path":"/p"}]}"#,
                r#"{"schema_version":1,"extra_rw":[{"path":"relative","enabled":false}]}"#,
                r#"{"schema_version":1,"extra_ro":[{"path":"","enabled":true}]}"#,
                r#"{"schema_version":1,"extra_ro":[{"path":"/\u0000","enabled":true}]}"#,
            ] {
                fs::write(&path, invalid).unwrap();
                assert_invalid(home);
            }
            fs::write(&path, r#"{"schema_version":1}"#).unwrap();
            assert_eq!(load_for_mutation(home).unwrap(), JailOverrides::default());
        });
    }

    #[test]
    fn shared_state_allows_private_groups_but_jail_must_be_private() {
        with_test_home(|home| {
            let shared = home.join(".local/state/dotfiles");
            let private = shared.join("jail");
            assert_eq!(overrides_path(home), private.join("overrides.json"));
            fs::create_dir_all(&shared).unwrap();
            chmod(&shared, 0o777);
            let defaults = JailOverrides::default();
            assert_invalid(home);
            assert!(save(home, &defaults).is_err());
            assert!(reset(home).is_err());
            assert!(!private.exists());

            chmod(&shared, 0o775);
            assert_eq!(load(home), OverrideLoadState::Absent);
            save(home, &defaults).unwrap();
            assert_eq!(shared.metadata().unwrap().mode() & 0o777, 0o775);
            assert_eq!(private.metadata().unwrap().mode() & 0o777, 0o700);
            assert_eq!(load(home), OverrideLoadState::Valid(defaults.clone()));
            for mode in [0o770, 0o750, 0o701] {
                chmod(&private, mode);
                assert_invalid(home);
                assert!(save(home, &defaults).is_err());
                assert!(reset(home).is_err());
            }
            chmod(&private, 0o700);
            assert!(reset(home).unwrap());
            assert_eq!(load(home), OverrideLoadState::Absent);

            fs::remove_dir(&private).unwrap();
            fs::remove_dir(&shared).unwrap();
            symlink(home, &shared).unwrap();
            assert_invalid(home);
            assert!(save(home, &defaults).is_err());
            assert!(reset(home).is_err());
            assert!(!home.join("jail").exists());
        });
    }

    #[test]
    fn unsafe_file_and_parent_are_rejected_even_when_absent_or_dangling() {
        with_test_home(|home| {
            let path = overrides_path(home);
            let parent = path.parent().unwrap();
            let defaults = JailOverrides::default();
            save(home, &defaults).unwrap();
            chmod(&path, 0o640);
            assert_invalid(home);
            assert!(reset(home).unwrap());

            let other = home.join("other");
            fs::write(&other, "untouched").unwrap();
            symlink(&other, &path).unwrap();
            assert_invalid(home);
            assert!(save(home, &defaults).is_err());
            assert!(reset(home).unwrap());
            assert_eq!(fs::read_to_string(&other).unwrap(), "untouched");
            symlink(home.join("missing"), &path).unwrap();
            assert_invalid(home);
            assert!(reset(home).unwrap());

            fs::create_dir(&path).unwrap();
            assert_invalid(home);
            assert!(reset(home).is_err());
            fs::remove_dir(&path).unwrap();
            chmod(parent, 0o770);
            assert_invalid(home);
            assert!(save(home, &defaults).is_err());
            fs::remove_dir(parent).unwrap();
            symlink(home, parent).unwrap();
            assert_invalid(home);
            assert!(save(home, &defaults).is_err());
            assert!(reset(home).is_err());
        });
    }

    #[test]
    fn validation_protects_default_policy_and_deployed_extensions() {
        with_test_home(|home| {
            let policy: PolicyFile = serde_json::from_str(
                r#"{
                "secrets":{"masked_dirs":["private"],"masked_files":["tokens/key"]},
                "jail":{"home_ro_dirs":["tools"],"home_ro_files":["rc/config"],
                        "hide_home_dirs":["hidden"],"gh_agent_dir":"scoped"}
            }"#,
            )
            .unwrap();
            let validate = |raw: &str, rw| validate_extra_path(raw, rw, home, Some(&policy));
            for rel in [
                ".ssh/sub",
                ".config/gh",
                ".secrets",
                ".aws",
                ".codex",
                ".local/share",
                "private",
                "tokens",
                "project",
            ] {
                fs::create_dir_all(home.join(rel)).unwrap();
            }
            symlink(home.join(".ssh"), home.join("alias")).unwrap();
            fs::write(home.join("file"), "").unwrap();
            for raw in [
                "",
                "relative",
                "~",
                "~/..",
                "/",
                "~/file",
                "~/missing",
                "~/.ssh/sub",
                "~/.config/gh",
                "~/.secrets",
                "~/.aws",
                "~/.codex",
                "~/.local/share",
                "~/alias",
                "~/private",
                "~/tokens",
            ] {
                for rw in [true, false] {
                    assert!(validate(raw, rw).is_err(), "{raw}");
                }
            }
            for rel in [
                ".config/nvim",
                ".config/gh-agent",
                ".cache/zsh",
                ".agents",
                ".local/state/dotfiles",
                ".local/state/dotfiles/jail",
                ".local/state/dotfiles/jail/sub",
                "tools",
                "rc",
                "hidden",
                "scoped",
            ] {
                fs::create_dir_all(home.join(rel)).unwrap();
                let raw = format!("~/{rel}");
                assert!(validate(&raw, false).is_ok(), "{raw}");
                assert!(validate(&raw, true).is_err(), "{raw}");
            }
            symlink(home.join("project"), home.join("link")).unwrap();
            assert_eq!(
                validate(" ~/link ", true).unwrap(),
                home.join("project")
                    .canonicalize()
                    .unwrap()
                    .to_str()
                    .unwrap()
            );
            symlink(home.join("project"), home.join(".cargo")).unwrap();
            assert!(validate_extra_path("~/project", false, home, None).is_err());
        });
    }

    #[test]
    fn completion_preserves_display_prefix_and_ignores_files() {
        with_test_home(|home| {
            for dir in ["alpha", "alpine", ".also", "βeta"] {
                fs::create_dir(home.join(dir)).unwrap();
            }
            fs::write(home.join("alphabet"), "").unwrap();
            let complete = |raw| complete_directory_input(raw, home);
            assert_eq!(
                complete("~/a"),
                ("~/alp".into(), vec!["~/alpha".into(), "~/alpine".into()])
            );
            assert_eq!(complete("~/alph").0, "~/alpha/");
            assert_eq!(complete("~/.").0, "~/.also/");
            assert_eq!(complete("~/").1, ["~/alpha", "~/alpine", "~/βeta"]);
            assert_eq!(complete("~/missing"), ("~/missing".into(), vec![]));
            assert_eq!(
                complete(&format!("{}/β", home.display())).0,
                format!("{}/βeta/", home.display())
            );
        });
    }

    #[test]
    fn mutations_are_scoped_by_mode_and_badges_count_enabled_paths() {
        let mut ov = JailOverrides {
            allow_ssh: true,
            allow_herdr: true,
            allow_x11: true,
            mask_gh: true,
            ..Default::default()
        };
        assert!(add_path(&mut ov, false, "/a".into(), false));
        assert!(!add_path(&mut ov, false, "/a".into(), true));
        assert!(add_path(&mut ov, false, "/b".into(), true));
        assert!(add_path(&mut ov, true, "/c".into(), false));
        assert!(!toggle_path(&mut ov, false, "/c"));
        assert!(toggle_path(&mut ov, true, "/c"));
        assert_eq!(
            active_relaxations(&ov),
            ["+ssh", "+herdr", "+x11", "gh-masked", "+ro(2)", "+rw(1)"]
        );
        assert!(toggle_path(&mut ov, false, "/a"));
        assert!(!remove_path(&mut ov, true, "/b"));
        assert!(remove_path(&mut ov, false, "/b"));
        assert_eq!(ov.extra_ro.len(), 1);
        assert!(!ov.extra_ro[0].enabled);
    }
}
