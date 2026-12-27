//! Attachment state and interactive access to the private chezmoi sources.
use crate::cli::OverlayAction;
use crate::infra::{
    ValidatedRuntime, home_dir, load_chezmoi_data, read_config_file, read_context_data, xdg_config_home, xdg_data_home,
    xdg_state_home,
};
use crate::model::{ChezmoiData, MachineSpec, SecretsConfig, Trust};
use anyhow::{Context, Result, bail, ensure};
use serde_json::json;
use std::fs::{self, Permissions};
use std::io::{self, ErrorKind};
use std::os::unix::fs::{FileTypeExt, MetadataExt, PermissionsExt};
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
    fs::create_dir_all(dir)?;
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
            machine = data.machine;
            keys = data.secrets;
            trust = data.machines.get(&machine).context("unknown machine")?.effective_trust()?;
        } else if let Some(bytes) = read_config_file(&config.join("dotfiles/reconcile.json"), 0o022)? {
            #[derive(serde::Deserialize)]
            struct Deployed {
                machine: String,
                #[serde(default)]
                secrets: SecretsConfig,
            }
            let data: Deployed = serde_json::from_slice(&bytes)?;
            machine = data.machine;
            keys = data.secrets;
            trust = serde_json::from_slice::<MachineSpec>(&bytes)?.effective_trust()?;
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
    let trust = data.machines.get(&data.machine).context("unknown machine")?.effective_trust()?;
    ensure!(
        trust == Trust::Personal || (tier == Tier::Shared && trust == Trust::Shared),
        "unauthorized {} tier",
        tier.name()
    );
    Ok(Some(data))
}

pub fn edit_path(public: &Path, rel: &str) -> Result<PathBuf> {
    let resolve = |root: &Path, path: &str| {
        crate::hardware_providers::resolve_edit_path(root, path).map_err(anyhow::Error::msg)
    };
    if let Some(data) = writable(Tier::Shared)? {
        let root = repo();
        if rel == ".chezmoidata/vpns.toml" {
            secure_dir(&root.join("data"))?;
            return resolve(&root, "data/vpns.toml");
        }
        if let ["system", bundle, rest] = rel.splitn(3, '/').collect::<Vec<_>>()[..] {
            for path in
                [format!("system/machines/{}/{rest}", data.machine), format!("system/bundles/{bundle}/{rest}")]
            {
                let candidate = resolve(&root, &path)?;
                if candidate.try_exists()? {
                    return Ok(candidate);
                }
            }
        }
    }
    if rel == ".chezmoidata/vpns.toml" {
        return Ok(public.join(rel));
    }
    resolve(public, rel)
}

fn refresh_config() -> Result<()> {
    if xdg_config_home(&home_dir()).join("chezmoi/chezmoi.toml").try_exists()? {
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
        let spec = &data.machines[&data.machine];
        let (rc, source, _) = crate::process::run_capture("chezmoi", &["source-path"]);
        ensure!(rc == 0 && !source.is_empty(), "unknown public source");
        let cfg = json!({"schema_version": 2, "machine": data.machine, "source_dir": source, "trust": spec.effective_trust()?,
            "secrets": data.secrets, "bundles": spec.bundles, "sudo": spec.sudo, "manage_system": spec.manage_system,
            "wg":spec.wg, "alma":spec.alma, "tunnels":spec.tunnels, "vpns":spec.vpns});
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
            let mut cmd = prepare(tier, &[], false)?.command();
            cmd.arg("edit");
            if apply {
                cmd.arg("--apply");
            }
            ensure!(cmd.arg("--").args(targets).status()?.success(), "overlay edit failed");
        }
        Add { tier, plain, targets } => {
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
