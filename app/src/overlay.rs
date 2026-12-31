//! Attachment state and interactive access to the private chezmoi sources.
use crate::cli::OverlayAction;
use crate::infra::{
    ValidatedRuntime, home_dir, load_chezmoi_data, read_config_file, read_context_data, xdg_config_home, xdg_data_home,
    xdg_state_home,
};
use crate::model::{ChezmoiData, SecretsConfig, Trust};
use anyhow::{Context, Result, bail, ensure};
use serde_json::json;
use std::fs::{self, Permissions};
use std::io::{self, ErrorKind};
use std::os::unix::fs::{DirBuilderExt, FileTypeExt, MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub enum Tier {
    Shared,
    Personal,
}

impl Tier {
    pub fn name(self) -> &'static str {
        match self {
            Self::Shared => "shared",
            Self::Personal => "personal",
        }
    }
    pub fn for_doc(path: &str) -> Self {
        if path.starts_with(".local/share/dotfiles/personal/") { Self::Personal } else { Self::Shared }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum State {
    Unattached,
    Available,
    Offline,
}

pub fn repo() -> PathBuf {
    xdg_data_home(&home_dir()).join("dotfiles-private")
}
fn directory() -> PathBuf {
    xdg_state_home(&home_dir()).join("dotfiles/overlay")
}

fn readable(root: &Path) -> io::Result<bool> {
    if !root.symlink_metadata()?.is_dir() {
        return Ok(false);
    }
    root.join(".").metadata()?;
    let mut found = false;
    for entry in root.read_dir()? {
        let entry = entry?;
        match entry.file_name().to_str() {
            Some("data") => {
                if !entry.file_type()?.is_dir() {
                    return Ok(false);
                }
                entry.path().join(".").metadata()?;
                for item in entry.path().read_dir()? {
                    item?;
                }
                found = true;
            }
            Some(".git" | "personal" | "shared" | "system") => found = true,
            _ => {}
        }
    }
    Ok(found)
}

pub(crate) fn probe(dir: &Path, root: &Path) -> Result<State> {
    ensure!(!dir.is_symlink(), "unsafe overlay directory");
    let attached = if let Some(bytes) = read_config_file(&dir.join("state.json"), 0o7177)? {
        #[derive(serde::Deserialize)]
        struct Record {
            schema_version: u32,
            attached: bool,
        }
        let record: Record = serde_json::from_slice(&bytes)?;
        ensure!(record.schema_version == 1, "unsupported overlay schema");
        record.attached
    } else {
        false
    };
    Ok(match root.symlink_metadata() {
        Err(e) if e.kind() == ErrorKind::NotFound && !attached => State::Unattached,
        Ok(_) if readable(root).unwrap_or(false) => State::Available,
        _ => State::Offline,
    })
}

fn masked(config: &Path) -> bool {
    std::env::var("DOTFILES_AGENT_JAIL").as_deref() == Ok("1")
        || config.metadata().is_ok_and(|m| m.file_type().is_char_device())
}

fn deployed_attachment() -> Result<bool> {
    let base = xdg_config_home(&home_dir());
    if let Some(bytes) = read_config_file(&base.join("dotfiles/context.json"), 0)?
        && serde_json::from_slice::<serde_json::Value>(&bytes)?["overlay"]["attached"] == true
    {
        return Ok(true);
    }
    let config = base.join("chezmoi/chezmoi.toml");
    if !masked(&config) && let Some(bytes) = read_config_file(&config, 0)? {
        let value: serde_json::Value = basic_toml::from_str(std::str::from_utf8(&bytes)?)?;
        return Ok(value["data"]["overlay"]["attached"] == true);
    }
    Ok(false)
}

pub fn state() -> Result<State> {
    let dir = directory();
    let state = probe(&dir, &repo()).context("invalid overlay state.json")?;
    if std::env::var("DOTFILES_OVERLAY_OFFLINE").as_deref() == Ok("1")
        || (state == State::Unattached && !dir.join("state.json").try_exists()? && deployed_attachment()?)
    {
        return Ok(State::Offline);
    }
    Ok(state)
}

fn secure_dir(dir: &Path) -> Result<()> {
    fs::DirBuilder::new().recursive(true).mode(0o700).create(dir)?;
    let meta = dir.symlink_metadata()?;
    ensure!(meta.is_dir(), "unsafe overlay path");
    if meta.mode() & 0o7777 != 0o700 {
        fs::set_permissions(dir, Permissions::from_mode(0o700))?;
    }
    Ok(())
}

pub fn record() -> Result<()> {
    ensure!(state()? == State::Available, "private overlay unavailable");
    secure_dir(&repo())?;
    secure_dir(&directory())?;
    let path = directory().join("state.json");
    let body = br#"{"schema_version":1,"attached":true}"#;
    if read_config_file(&path, 0o7177)?.as_deref() != Some(body)
        || path.symlink_metadata()?.mode() & 0o777 != 0o600
    {
        crate::upgrade::state::atomic(&path, body)?;
    }
    Ok(())
}

pub fn pull_pending(dry: bool) -> bool {
    if !repo().join(".git").try_exists().unwrap_or(true) {
        return false;
    }
    let git = || {
        let mut cmd = Command::new("git");
        cmd.arg("-C").arg(repo()).env("GIT_TERMINAL_PROMPT", "0").env("GIT_OPTIONAL_LOCKS", "0");
        cmd
    };
    !git().args(["status", "--porcelain"]).output().is_ok_and(|r| r.status.success() && r.stdout.is_empty())
        || (!dry && !git().args(["pull", "--ff-only"]).status().is_ok_and(|s| s.success()))
}

pub fn age_ciphertext(bytes: &[u8]) -> bool {
    bytes.starts_with(b"-----BEGIN AGE ENCRYPTED FILE-----") || bytes.starts_with(b"age-encryption.org/v1")
}

pub fn key_present(path: &Path) -> bool {
    path.symlink_metadata().is_ok_and(|m| m.is_file() && m.len() > 0 && matches!(m.mode() & 0o7777, 0o400 | 0o600))
}

fn status(as_json: bool) -> Result<i32> {
    let home = home_dir();
    let mut machine = String::new();
    let mut trust = Trust::Public;
    let mut keys = SecretsConfig::default();
    let result = (|| -> Result<State> {
        let state = state()?;
        let config = xdg_config_home(&home);
        let path = config.join("chezmoi/chezmoi.toml");
        let live = if masked(&path) {
            read_context_data(&config.join("dotfiles/context.json"))
        } else if path.try_exists()? {
            Some(crate::infra::load_data_with(&["--no-tty", "--refresh-externals=never", "--skip-secrets"])
                .map_err(anyhow::Error::msg)?)
        } else {
            None
        };
        if let Some(data) = live {
            let target = data.active_target()?;
            machine = target.name;
            trust = target.trust;
            keys = data.secrets;
        } else if let Some(bytes) = read_config_file(&config.join("dotfiles/reconcile.json"), 0o022)? {
            #[derive(serde::Deserialize)]
            struct Deployed {
                schema_version: u32,
                target: String,
                #[serde(default)]
                trust: Trust,
                #[serde(default)]
                secrets: SecretsConfig,
            }
            let data: Deployed = serde_json::from_slice(&bytes)?;
            ensure!(data.schema_version == 3, "unsupported reconcile schema");
            machine = data.target;
            trust = data.trust;
            keys = data.secrets;
        }
        keys.validate()?;
        Ok(state)
    })();
    let (label, reason) = match &result {
        Ok(State::Available) => ("available", ""),
        Ok(State::Offline) => ("offline", "private overlay unavailable"),
        Ok(State::Unattached) => ("unattached", ""),
        Err(_) => ("error", "invalid overlay state or deployed configuration"),
    };
    let tier = |name: &str, selected, key: Option<&crate::model::AgeKeyConfig>| {
        json!({
            "selected": selected, "source_present": repo().join(name).is_dir(),
            "key_present": key_present(&home.join(key.map_or(".config/chezmoi/personal.key", |k| k.identity()))),
            "recipient_configured": key.is_some_and(|k| !k.age_recipient.is_empty())
        })
    };
    if as_json {
        println!(
            "{}",
            json!({"schema_version":1, "path":repo(), "state":label, "reason":reason,
            "machine":machine, "trust":trust, "system_present":repo().join("system").is_dir(),
            "tiers":{"shared":tier("shared",trust >= Trust::Shared,Some(&keys.shared)),
                     "personal":tier("personal",trust == Trust::Personal,keys.personal.as_ref())}})
        );
    } else {
        println!("Overlay: {label} · {} {reason}", repo().display());
    }
    Ok(i32::from(result.is_err()))
}

fn guard() -> Result<()> {
    ensure!(std::env::var("DOTFILES_AGENT_JAIL").as_deref() != Ok("1"), "overlay writes blocked in agent jail");
    Ok(())
}

pub fn writable(tier: Tier) -> Result<Option<ChezmoiData>> {
    guard()?;
    match state()? {
        State::Unattached => return Ok(None),
        State::Offline => bail!("private overlay unavailable; refusing public fallback"),
        State::Available => {}
    }
    let data = load_chezmoi_data().map_err(anyhow::Error::msg)?;
    data.secrets.validate()?;
    let trust = data.active_target()?.trust;
    ensure!(
        trust == Trust::Personal || (tier == Tier::Shared && trust == Trust::Shared),
        "unauthorized {} tier",
        tier.name()
    );
    Ok(Some(data))
}

pub fn edit_path(public: &Path, rel: &str) -> Result<PathBuf> {
    let data = writable(Tier::Shared)?;
    edit_path_in(public, rel, &repo(), data.as_ref())
}

fn resolve(root: &Path, rel: &str) -> Result<PathBuf> {
    crate::hardware_providers::resolve_edit_path(root, rel).map_err(anyhow::Error::msg)
}

fn edit_path_in(
    public: &Path,
    rel: &str,
    root: &Path,
    data: Option<&ChezmoiData>,
) -> Result<PathBuf> {
    if let Some(data) = data {
        if rel == ".chezmoidata/network.toml" {
            secure_dir(&root.join("data"))?;
            return resolve(root, "data/network.toml");
        }
        if let Some((bundle, rest)) = rel.strip_prefix("system/").and_then(|s| s.split_once('/')) {
            return system_edit_path(public, root, data, bundle, rest);
        }
    }
    resolve(public, rel)
}

// Unlike ordinary edit paths, system sources must not traverse even contained symlinks.
fn system_file(root: &Path, rel: &str) -> Result<bool> {
    ensure!(crate::hardware_providers::valid_edit_path(rel), "invalid system edit path");
    let target = root.join(rel);
    let mut candidate = root.to_owned();
    for component in Path::new(rel).components() {
        candidate.push(component);
        let meta = match fs::symlink_metadata(&candidate) {
            Ok(meta) => meta,
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(false),
            Err(e) => return Err(e.into()),
        };
        ensure!(!meta.is_symlink(), "symlink in system edit path: {rel}");
        if candidate == target {
            ensure!(meta.is_file(), "not a regular system file: {rel}");
            return Ok(true);
        }
    }
    Ok(false)
}

fn system_edit_path(
    public: &Path,
    root: &Path,
    data: &ChezmoiData,
    bundle: &str,
    rest: &str,
) -> Result<PathBuf> {
    let spec = data.active_target()?;
    let system = root.join("system");
    ensure!(
        !system.is_symlink()
            && !system.join("bundles").is_symlink()
            && !system.join("hosts").is_symlink(),
        "symlinked private system directory"
    );
    let host_rel = format!("system/hosts/{}/{rest}", spec.name);
    if !spec.is_profile && system_file(root, &host_rel)? {
        return resolve(root, &host_rel);
    }
    for selected in spec.bundles.iter().rev() {
        let candidate = format!("system/bundles/{selected}/{rest}");
        if system_file(root, &candidate)? {
            return resolve(root, &candidate);
        }
    }
    if spec.bundles.iter().any(|b| b == bundle) {
        let rel = format!("system/{bundle}/{rest}");
        if system_file(public, &rel)? {
            return resolve(public, &rel);
        }
    }
    resolve(root, &host_rel)
}

fn refresh_config() -> Result<()> {
    let home = home_dir();
    if xdg_config_home(&home).join("chezmoi/chezmoi.toml").try_exists()? {
        crate::infra::ensure_migrated_chezmoi_config(&home)?;
        ensure!(
            Command::new("chezmoi").args(["--no-tty", "init", "--promptDefaults"]).status()?.success(),
            "chezmoi init failed"
        );
    }
    Ok(())
}

pub struct Prepared {
    new_shared: bool,
    flags: Vec<String>,
    managed: Vec<PathBuf>,
}
impl Prepared {
    pub fn new(tier: Tier, data: &ChezmoiData, targets: &[String]) -> Result<Self> {
        let spec = data.active_target()?;
        let (rc, source, _) = crate::process::run_capture("chezmoi", &["source-path"]);
        ensure!(rc == 0 && !source.is_empty(), "unknown public source");
        let cfg = json!({
            "schema_version": 3,
            "target": spec.name,
            "kind": spec.kind(),
            "host": if spec.is_profile { "" } else { spec.name.as_str() },
            "profile": spec.profile.as_deref().unwrap_or(""),
            "source_dir": source,
            "trust": spec.trust,
            "secrets": data.secrets,
            "bundles": spec.bundles,
            "manage_system": spec.manage_system,
            "wg": spec.wg,
            "mesh": spec.mesh(),
            "alma": spec.alma(),
            "tunnels": data.network.tunnels_for(&data.host),
            "vpns": data.vpns_for(&data.host)
        });
        let new_shared = tier == Tier::Shared && !targets.is_empty() && !repo().join("shared").try_exists()?;
        let mut child = Command::new(ValidatedRuntime::resolve()?.helper("dotfiles-reconcile"))
            .args(["--prepare-overlay", tier.name()])
            .args(targets)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()?;
        serde_json::to_writer(child.stdin.take().unwrap(), &cfg)?;
        let out = child.wait_with_output()?;
        ensure!(out.status.success(), "overlay preflight failed");
        let (flags, managed) = serde_json::from_slice(&out.stdout)?;
        Ok(Self { new_shared, flags, managed })
    }

    fn command(&self) -> Command {
        let mut cmd = Command::new("chezmoi");
        cmd.args(&self.flags);
        cmd
    }

    pub fn source(&self, path: &Path) -> Result<PathBuf> {
        let out = self.command().args(["source-path", "--"]).arg(path).output()?;
        ensure!(out.status.success(), "cannot locate overlay ciphertext");
        Ok(PathBuf::from(String::from_utf8(out.stdout)?.trim()))
    }

    pub fn add(&mut self, path: &Path, plain: bool) -> Result<()> {
        let mut cmd = self.command();
        if self.managed.contains(&path.canonicalize()?) {
            if !plain {
                let source = self.source(path)?;
                ensure!(
                    source.extension().is_some_and(|x| x == "age") && age_ciphertext(&fs::read(source)?),
                    "refusing plaintext re-add without --plain"
                );
            }
            cmd.arg("re-add");
        } else {
            cmd.arg("add");
            if !plain {
                cmd.arg("--encrypt");
            }
        }
        ensure!(cmd.arg("--").arg(path).status()?.success(), "overlay add failed");
        if self.new_shared {
            refresh_config()?;
            self.new_shared = false;
        }
        Ok(())
    }
}

fn overrides(arg: &str) -> bool {
    let flag = arg.split('=').next().unwrap_or_default();
    if flag.starts_with("--") {
        return matches!(
            flag,
            "--source" | "--destination" | "--config" | "--config-path" | "--config-format"
                | "--persistent-state" | "--working-tree" | "--force" | "--interactive"
                | "--less-interactive" | "--error-on-conflict" | "--use-builtin-age"
                | "--override-data" | "--override-data-file" | "--age-recipient" | "--age-recipient-file"
        );
    }
    if let Some(cluster) = flag.strip_prefix('-') {
        for c in cluster.chars() {
            match c {
                'S' | 'D' | 'W' | 'c' | 'C' | 'd' | 'f' => return true,
                'i' | 'x' | 'o' | 'p' => break, // The remainder is an option value.
                _ => {}
            }
        }
    }
    false
}

pub fn run(action: OverlayAction) -> Result<i32> {
    use OverlayAction::*;
    if let Status { json } = action {
        return status(json);
    }
    guard()?;
    let prepare = |tier, targets: &[String], encrypt: bool| {
        let data = writable(tier)?.context("overlay not attached")?;
        let key = match tier {
            Tier::Shared => Some(&data.secrets.shared),
            Tier::Personal => data.secrets.personal.as_ref(),
        };
        ensure!(!encrypt || key.is_some_and(|k| !k.age_recipient.is_empty()), "missing age recipient");
        Prepared::new(tier, &data, targets)
    };
    match action {
        Status { .. } => unreachable!(),
        Attach { source } => {
            let _lock = crate::upgrade::state::try_lock()?
                .context("another dotfiles sync, upgrade, theme, or overlay operation is running; retry shortly")?;
            state()?;
            let root = repo();
            if root.is_symlink() || root.try_exists()? {
                ensure!(
                    root.canonicalize().is_ok_and(|p| Some(p) == fs::canonicalize(source).ok()),
                    "refusing to overwrite private checkout"
                );
            } else {
                ensure!(
                    Command::new("git").args(["clone", "--", &source]).arg(root).status()?.success(),
                    "private clone failed"
                );
            }
            record()?;
            refresh_config()?;
        }
        Edit { tier, apply, targets } => {
            let _lock = crate::upgrade::state::try_lock()?
                .context("another dotfiles sync, upgrade, theme, or overlay operation is running; retry shortly")?;
            let mut cmd = prepare(tier, &[], false)?.command();
            cmd.arg("edit");
            if apply {
                cmd.arg("--apply");
            }
            ensure!(cmd.arg("--").args(targets).status()?.success(), "overlay edit failed");
        }
        Add { tier, plain, targets } => {
            let _lock = crate::upgrade::state::try_lock()?
                .context("another dotfiles sync, upgrade, theme, or overlay operation is running; retry shortly")?;
            let mut prepared = prepare(tier, &targets, !plain)?;
            for path in targets {
                prepared.add(Path::new(&path), plain)?;
            }
        }
        Chezmoi { tier, args } => {
            let command = args[0].as_str();
            ensure!(
                matches!(command, "status" | "diff" | "cat" | "managed" | "unmanaged" | "ignored"
                    | "source-path" | "target-path" | "verify" | "dump" | "doctor" | "forget"),
                "unsupported overlay command; use dotfiles overlay add/edit or dotfiles sync"
            );
            ensure!(!args.iter().take_while(|s| *s != "--").any(|s| overrides(s)), "cannot override overlay safety flags");
            let _lock = if command == "forget" {
                Some(
                    crate::upgrade::state::try_lock()?.context(
                        "another dotfiles sync, upgrade, theme, or overlay operation is running; retry shortly",
                    )?,
                )
            } else {
                None
            };
            let mut cmd = prepare(tier, &[], false)?.command();
            cmd.arg(command);
            if matches!(command, "managed" | "verify") {
                cmd.arg("--exclude=externals,scripts");
            }
            return Ok(cmd.args(&args[1..]).status()?.code().unwrap_or(1));
        }
    }
    Ok(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn public_vpn_edits_reject_escape() {
        let base = std::env::temp_dir().join(format!("dotfiles-vpn-edit-{}", std::process::id()));
        let public = base.join("public");
        fs::create_dir_all(public.join(".chezmoidata")).unwrap();
        let rel = ".chezmoidata/network.toml";
        fs::write(base.join("outside"), "").unwrap();
        std::os::unix::fs::symlink(base.join("outside"), public.join(rel)).unwrap();
        assert!(edit_path_in(&public, rel, &base, None).is_err());
        fs::remove_dir_all(base).unwrap();
    }

    #[test]
    fn system_edits_follow_stack_precedence() {
        use std::os::unix::fs::symlink;

        let base = std::env::temp_dir().join(format!("dotfiles-edit-{}", std::process::id()));
        let root = base.join("private");
        let public = base.join("public");
        let data: ChezmoiData = serde_json::from_value(json!({
            "host": "host-a",
            "hosts": {"host-a": {"bundles": ["core", "peripherals"]}}
        })).unwrap();
        let rest = "etc/keyd/default.conf";
        let rel = format!("system/core/{rest}");
        let edit = || edit_path_in(&public, &rel, &root, Some(&data));
        let host_path = root.join("system/hosts/host-a").join(rest);
        let unselected = root.join("system/bundles/desktop").join(rest);
        fs::create_dir_all(unselected.parent().unwrap()).unwrap();
        fs::write(&unselected, "").unwrap();
        fs::create_dir_all(public.join(&rel).parent().unwrap()).unwrap();
        let other = format!("system/desktop/{rest}");
        fs::create_dir_all(public.join(&other).parent().unwrap()).unwrap();
        fs::write(public.join(&other), "").unwrap();
        assert_eq!(edit_path_in(&public, &other, &root, Some(&data)).unwrap(), host_path);
        assert_eq!(edit().unwrap(), host_path);
        fs::write(public.join(&rel), "").unwrap();
        assert_eq!(edit().unwrap(), public.join(&rel));

        for layer in ["bundles/core", "bundles/peripherals", "hosts/host-a"] {
            let target = root.join("system").join(layer).join(rest);
            fs::create_dir_all(target.parent().unwrap()).unwrap();
            fs::write(&target, "").unwrap();
            assert_eq!(edit().unwrap(), target);
        }
        fs::remove_file(&host_path).unwrap();
        symlink(&unselected, &host_path).unwrap();
        assert!(edit().is_err());
        fs::remove_file(&host_path).unwrap();
        for layer in ["hosts", "bundles"] {
            let path = root.join("system").join(layer);
            let saved = root.join(layer);
            fs::rename(&path, &saved).unwrap();
            symlink(&saved, &path).unwrap();
            assert!(edit().is_err());
            fs::remove_file(&path).unwrap();
            fs::rename(&saved, &path).unwrap();
        }
        fs::remove_dir_all(base).unwrap();
    }

    #[test]
    fn only_absent_state_and_repo_are_unattached() {
        let base = std::env::temp_dir().join(format!("dotfiles-overlay-test-{}", std::process::id()));
        fs::create_dir(&base).unwrap();
        let dir = base.join("overlay");
        let root = base.join("repo");
        let state = dir.join("state.json");
        assert_eq!(probe(&dir, &root).unwrap(), State::Unattached);
        fs::create_dir(&dir).unwrap();
        for body in ["bad", r#"{"schema_version":2,"attached":false}"#, r#"{"schema_version":1,"attached":1}"#] {
            crate::upgrade::state::atomic(&state, body.as_bytes()).unwrap();
            assert!(probe(&dir, &root).is_err());
        }
        crate::upgrade::state::atomic(&state, br#"{"schema_version":1,"attached":true}"#).unwrap();
        assert_eq!(probe(&dir, &root).unwrap(), State::Offline);
        fs::create_dir(&root).unwrap();
        assert_eq!(probe(&dir, &root).unwrap(), State::Offline);
        fs::create_dir(root.join("data")).unwrap();
        assert_eq!(probe(&dir, &root).unwrap(), State::Available);
        fs::remove_file(&state).unwrap();
        std::os::unix::fs::symlink("missing", state).unwrap();
        assert!(probe(&dir, &root).is_err());
        fs::remove_dir_all(base).unwrap();
    }
}
