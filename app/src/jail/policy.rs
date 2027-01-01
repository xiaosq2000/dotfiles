use crate::model::{PolicyAgentJail, PolicyFile, PolicyJail, PolicySecrets};
use anyhow::{Context, Result, bail, ensure};
use serde::Deserialize;
use serde_json::Value;
use std::collections::BTreeMap;
#[cfg(test)]
use std::fs;
use std::os::unix::fs::{FileTypeExt, MetadataExt};
use std::path::{Path, PathBuf};

fn strings(items: &[&str]) -> Vec<String> {
    items.iter().map(|s| (*s).to_owned()).collect()
}

pub(super) const DEFAULT_BLOCKED_TCP_PORTS: &[u16] = &[crate::alma::ALMA_DEFAULT_PORT, 23004];

/// Fallback for standalone installations. The denylist is also a floor for deployed policies.
pub fn default_policy() -> PolicyFile {
    let agent = |dir: &str, auth: &[&str]| PolicyAgentJail {
        rw_dirs: vec![dir.to_owned()],
        own_auth_files: strings(auth),
        ..Default::default()
    };
    PolicyFile {
        secrets: PolicySecrets {
            age_identity: ".config/chezmoi/key.txt".into(),
            ssh_public_names: strings(&[
                "config",
                "known_hosts",
                "known_hosts.old",
                "authorized_keys",
                "authorized_keys2",
            ]),
            ssh_public_dirs: strings(&["config.d"]),
            masked_dirs: strings(&[
                ".secrets",
                ".local/share/dotfiles/vpn",
                ".local/share/dotfiles/wg",
                ".local/share/dotfiles/alma",
                ".config/dotfiles/alma",
                ".config/dotfiles/mesh",
                ".config/dotfiles/mesh-relay",
                ".local/share/dotfiles/mesh",
                ".config/dotfiles/wireguard",
                ".local/share/dotfiles/personal",
                ".local/share/dotfiles-private",
                ".local/state/dotfiles/overlay",
                ".config/rbw",
                ".cache/rbw",
                ".local/share/rbw",
                ".config/sops",
                ".local/share/uv/credentials",
            ]),
            masked_files: strings(&[
                ".config/chezmoi/key.txt",
                ".config/chezmoi/chezmoi.toml",
                ".config/chezmoi/personal.key",
                ".config/dotfiles/fleet.json",
                ".config/dotfiles/local.toml",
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
            ]),
        },
        jail: PolicyJail {
            hide_system_dirs: strings(&["/etc/ssh/ssh_config.d", "/run/dbus"]),
            hide_home_dirs: strings(&[".cache/zsh", ".cache/pre-commit", ".cache/nvim"]),
            blocked_tcp_ports: DEFAULT_BLOCKED_TCP_PORTS.to_vec(),
            gh_agent_dir: ".config/gh-agent".into(),
            home_ro_dirs: strings(&[
                ".pixi",
                ".local/share/mise",
                ".local/opt/dotfiles",
                ".local/bin",
                ".local/libexec/dotfiles",
                ".local/texlive",

                ".local/share/sheldon",
                ".local/share/pnpm",
                ".local/share/uv/python",
                ".local/share/uv/tools",
                ".local/share/nvim",
                ".cargo/bin",
                ".rustup",
                ".config/btop",
                ".config/dotfiles/themes",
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
            ]),
            home_ro_files: strings(&[
                ".bashrc",
                ".zshenv",
                ".zshrc",
                ".profile",
                ".gitconfig",
                ".latexmkrc",
                ".dircolors",
                ".config/starship.toml",
                ".config/dotfiles/env.sh",
                ".config/dotfiles/context.json",
                ".config/dotfiles/policy.json",
            ]),
            common_rw_dirs: strings(&[
                ".cache",
                ".local/share/pnpm/store",
                ".cargo/registry",
                ".cargo/git",
                ".npm",
            ]),
            machine_rw_dirs: vec![],
            agents: BTreeMap::from([
                (
                    "claude".into(),
                    agent(".claude", &[".claude/.credentials.json"]),
                ),
                ("codex".into(), agent(".codex", &[".codex/auth.json"])),
                ("agy".into(), agent(".gemini", &[])),
                ("pi".into(), agent(".pi", &[".pi/agent/auth.json"])),
            ]),
        },
    }
}

pub fn load_policy(
    policy_path: Option<&Path>,
    env: &BTreeMap<String, String>,
) -> Result<PolicyFile> {
    let path = policy_path.map(Path::to_owned).unwrap_or_else(|| {
        env.get("XDG_CONFIG_HOME")
            .filter(|p| !p.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| {
                env.get("HOME")
                    .filter(|p| !p.is_empty())
                    .map_or_else(crate::infra::home_dir, PathBuf::from)
                    .join(".config")
            })
            .join("dotfiles/policy.json")
    });
    match inspect_policy(&path)? {
        Some(policy) => Ok(policy),
        None if policy_path.is_none() => Ok(default_policy()),
        None => bail!("missing policy file: {}", path.display()),
    }
}

pub fn inspect_policy(path: &Path) -> Result<Option<PolicyFile>> {
    crate::infra::read_config_file(path, 0o022)
        .and_then(|bytes| bytes.as_deref().map(merge_policy).transpose())
        .with_context(|| format!("invalid policy.json at {}", path.display()))
}

fn union(mut defaults: Vec<String>, extra: Vec<String>) -> Vec<String> {
    for item in extra {
        if !defaults.contains(&item) {
            defaults.push(item);
        }
    }
    defaults
}

fn validate_path(raw: &str, absolute: bool) -> Result<()> {
    let path = Path::new(raw);
    ensure!(
        path.is_absolute() == absolute
            && path.file_name().is_some()
            && !raw.contains('\0')
            && !raw.split('/').any(|part| part == ".."),
        "invalid policy path: {raw:?}"
    );
    Ok(())
}

const HOST_EXEC_PATHS: [&str; 7] = [
    ".config/dotfiles/hooks",
    ".config/dotfiles/shell.d",
    ".config/systemd",
    ".config/autostart",
    ".config/environment.d",
    ".zshrc.local",
    ".bashrc.local",
];

fn merge_policy(bytes: &[u8]) -> Result<PolicyFile> {
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct DeployedPolicy {
        secrets: PolicySecrets,
        jail: PolicyJail,
        #[serde(default)]
        repo: BTreeMap<String, Vec<String>>,
    }
    let DeployedPolicy {
        mut secrets,
        mut jail,
        repo,
    } = serde_json::from_slice(bytes)?;
    // Serde structs also accept positional sequences. Require named fields.
    let raw: Value = serde_json::from_slice(bytes)?;
    ensure!(
        raw["secrets"].is_object()
            && raw["jail"].is_object()
            && raw["jail"]["agents"]
                .as_object()
                .is_none_or(|agents| agents.values().all(Value::is_object)),
        "expected policy objects"
    );
    for (key, paths) in repo {
        ensure!(
            matches!(
                key.as_str(),
                "protected_source_dirs" | "home_path_exceptions" | "unexposed_config_dirs"
            ),
            "unknown policy.repo field {key}"
        );
        for path in paths {
            validate_path(&path, false)?;
        }
    }
    let defaults = default_policy();
    ensure!(!jail.blocked_tcp_ports.contains(&0), "invalid TCP port 0");
    jail.blocked_tcp_ports
        .extend(defaults.jail.blocked_tcp_ports);
    jail.hide_system_dirs = union(defaults.jail.hide_system_dirs, jail.hide_system_dirs);
    secrets.masked_dirs = union(defaults.secrets.masked_dirs, secrets.masked_dirs);
    secrets.masked_files = union(defaults.secrets.masked_files, secrets.masked_files);
    if raw["secrets"].get("age_identity").is_none() {
        secrets.age_identity = defaults.secrets.age_identity;
    }
    if secrets.ssh_public_names.is_empty() {
        secrets.ssh_public_names = defaults.secrets.ssh_public_names;
    }
    if secrets.ssh_public_dirs.is_empty() {
        secrets.ssh_public_dirs = defaults.secrets.ssh_public_dirs;
    }
    jail.blocked_tcp_ports.sort_unstable();
    jail.blocked_tcp_ports.dedup();
    if raw["jail"].get("gh_agent_dir").is_none() {
        jail.gh_agent_dir = defaults.jail.gh_agent_dir;
    }
    // Unlike the denylist, an explicitly empty allowlist must stay empty.
    let fields = &raw["jail"];
    if fields.get("home_ro_dirs").is_none() {
        jail.home_ro_dirs = defaults.jail.home_ro_dirs;
    }
    if fields.get("home_ro_files").is_none() {
        jail.home_ro_files = defaults.jail.home_ro_files;
    }
    if fields.get("hide_home_dirs").is_none() {
        jail.hide_home_dirs = defaults.jail.hide_home_dirs;
    }
    if fields.get("common_rw_dirs").is_none() {
        jail.common_rw_dirs = defaults.jail.common_rw_dirs;
    }
    for path in jail.hide_system_dirs.iter().chain(&jail.machine_rw_dirs) {
        validate_path(path, true)?;
    }
    for path in [&secrets.age_identity, &jail.gh_agent_dir]
        .into_iter()
        .chain(&secrets.ssh_public_names)
        .chain(&secrets.ssh_public_dirs)
        .chain(&secrets.masked_dirs)
        .chain(&secrets.masked_files)
        .chain(&jail.hide_home_dirs)
        .chain(&jail.home_ro_dirs)
        .chain(&jail.home_ro_files)
        .chain(&jail.common_rw_dirs)
    {
        validate_path(path, false)?;
    }
    for (name, agent) in &jail.agents {
        for path in agent
            .rw_dirs
            .iter()
            .chain(&agent.rw_files)
            .chain(&agent.own_auth_files)
        {
            validate_path(path, false)?;
        }
        ensure!(
            agent.own_auth_files.iter().all(|file| defaults
                .jail
                .agents
                .get(name)
                .is_some_and(|a| a.own_auth_files.contains(file))),
            "invalid own_auth_files for {name}"
        );
    }
    let host_exec = HOST_EXEC_PATHS.map(PathBuf::from);
    for path in jail.common_rw_dirs.iter().chain(
        jail.agents
            .values()
            .flat_map(|agent| agent.rw_dirs.iter().chain(&agent.rw_files)),
    ) {
        ensure!(
            overlap(Path::new(path), &host_exec).is_none(),
            "writable policy overlaps host execution path: {path}"
        );
    }
    for file in &jail.home_ro_files {
        let path = Path::new(file);
        ensure!(
            !secrets
                .masked_dirs
                .iter()
                .chain(&secrets.masked_files)
                .map(Path::new)
                .chain([Path::new(".ssh"), Path::new(".config/gh")])
                .any(|root| path.starts_with(root) || root.starts_with(path)),
            "home_ro_files overlaps protected path: {file}"
        );
    }
    Ok(PolicyFile { secrets, jail })
}

pub fn detect_runtime_dir(env: &BTreeMap<String, String>) -> Option<PathBuf> {
    // SAFETY: getuid has no arguments or preconditions.
    let uid = unsafe { libc::getuid() };
    let dir = env
        .get("XDG_RUNTIME_DIR")
        .map(PathBuf::from)
        .filter(|p| p.is_dir())
        .unwrap_or_else(|| PathBuf::from(format!("/run/user/{uid}")));
    dir.canonicalize().ok().filter(|p| p.is_dir())
}

pub fn validate_unix_socket(raw_path: &Path, must_be_within: Option<&Path>) -> Option<PathBuf> {
    let path = raw_path.canonicalize().ok()?;
    let metadata = path.symlink_metadata().ok()?;
    // SAFETY: getuid has no arguments or preconditions.
    let uid = unsafe { libc::getuid() };
    (metadata.file_type().is_socket()
        && metadata.uid() == uid
        && must_be_within.is_none_or(|root| path.starts_with(root)))
    .then_some(path)
}

/// Resolve existing paths strictly. For a missing leaf (including a dangling
/// secret symlink), protect its destination and all existing parents too.
pub(super) fn resolve(path: &Path) -> std::io::Result<PathBuf> {
    fn walk(path: &Path, remaining: u8) -> std::io::Result<PathBuf> {
        let mut out = PathBuf::new();
        for part in path.components() {
            match part {
                std::path::Component::CurDir => continue,
                std::path::Component::ParentDir => {
                    out.pop();
                    continue;
                }
                _ => out.push(part),
            }
            if out.is_symlink() {
                let target = out.read_link()?;
                out.pop();
                let depth = remaining
                    .checked_sub(1)
                    .ok_or_else(|| std::io::Error::from_raw_os_error(libc::ELOOP))?;
                out = walk(&out.join(target), depth)?;
            }
        }
        Ok(out)
    }
    match path.canonicalize() {
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            walk(&std::path::absolute(path)?, 40)
        }
        result => result,
    }
}

fn add_root(roots: &mut Vec<PathBuf>, path: PathBuf) {
    let resolved = resolve(&path).ok();
    for root in std::iter::once(path).chain(resolved) {
        if !roots.contains(&root) {
            roots.push(root);
        }
    }
}

/// Use the effective policy returned by load_policy, including its mandatory masks.
pub fn protected_secret_roots(
    home: &Path,
    policy: &PolicyFile,
    runtime_dir: Option<&Path>,
) -> Vec<PathBuf> {
    let mut roots = vec![];
    for rel in policy
        .secrets
        .masked_dirs
        .iter()
        .chain(&policy.secrets.masked_files)
    {
        add_root(&mut roots, home.join(rel));
    }
    for rel in [".config/gh", ".ssh"] {
        add_root(&mut roots, home.join(rel));
    }
    if let Some(dir) = runtime_dir {
        add_root(&mut roots, dir.to_owned());
    }
    roots
}

pub(super) fn protected_write_roots(home: &Path, env: &BTreeMap<String, String>) -> Vec<PathBuf> {
    let state = super::overrides::overrides_path(home, env);
    let mut roots = Vec::new();
    add_root(&mut roots, state.parent().unwrap().to_owned());
    for rel in HOST_EXEC_PATHS {
        add_root(&mut roots, home.join(rel));
    }
    if let Some(cfg) = env.get("XDG_CONFIG_HOME").filter(|s| !s.is_empty()) {
        for rel in ["dotfiles/hooks", "dotfiles/shell.d"] {
            add_root(&mut roots, Path::new(cfg).join(rel));
        }
    }
    roots
}

pub fn protected_nonwritable_roots(
    home: &Path,
    policy: &PolicyFile,
    runtime_dir: Option<&Path>,
    env: &BTreeMap<String, String>,
) -> Vec<PathBuf> {
    let mut roots = protected_secret_roots(home, policy, runtime_dir);
    let jail = &policy.jail;
    for rel in jail
        .home_ro_dirs
        .iter()
        .chain(&jail.home_ro_files)
        .chain(&jail.hide_home_dirs)
    {
        add_root(&mut roots, home.join(rel));
    }
    add_root(&mut roots, home.join(&jail.gh_agent_dir));
    roots.extend(protected_write_roots(home, env));
    roots
}

fn overlap<'a>(path: &Path, roots: &'a [PathBuf]) -> Option<&'a PathBuf> {
    roots
        .iter()
        .find(|root| path.starts_with(root) || root.starts_with(path))
}

pub fn overlaps_protected(path: &Path, home: &Path, protected_roots: &[PathBuf]) -> bool {
    home.starts_with(path) || overlap(path, protected_roots).is_some()
}

pub fn validate_rw_target(
    target: &Path,
    label: &str,
    home: &Path,
    protected_roots: &[PathBuf],
) -> Result<()> {
    validate_target(target, label, home, protected_roots, "writable")
}

pub fn validate_ro_target(
    target: &Path,
    label: &str,
    home: &Path,
    secret_roots: &[PathBuf],
) -> Result<()> {
    validate_target(target, label, home, secret_roots, "read-only")
}

fn validate_target(
    target: &Path,
    label: &str,
    home: &Path,
    protected_roots: &[PathBuf],
    access: &str,
) -> Result<()> {
    if home.starts_with(target) {
        bail!(
            "refusing to mount {label} ({}) as {access} because it is $HOME or an ancestor of $HOME; cd into a project directory, pass --workspace <dir>, or use unjail",
            target.display()
        );
    }
    if let Some(root) = overlap(target, protected_roots) {
        bail!(
            "refusing to mount {label} ({}) as {access} because it overlaps protected path {}",
            target.display(),
            root.display()
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn default_matches_source_policy() {
        #[derive(Deserialize)]
        struct Source {
            policy: PolicyFile,
        }
        let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../.chezmoidata/policy.toml");
        let Source { policy } =
            basic_toml::from_str(&fs::read_to_string(path).unwrap()).unwrap();
        assert_eq!(default_policy(), policy);
    }

    #[test]
    fn missing_secret_under_symlink_protects_real_parent() -> Result<()> {
        let home = std::env::temp_dir()
            .canonicalize()?
            .join(format!("dotfiles-jail-policy-{}", std::process::id()));
        fs::create_dir(&home)?;
        let dest = home.join("vault");
        fs::create_dir(&dest)?;
        fs::create_dir(home.join(".config"))?;
        std::os::unix::fs::symlink("../vault", home.join(".config/chezmoi"))?;

        // Force the missing-leaf walk, comparing raw paths so Path equality
        // cannot silently normalize away a stray dot component.
        let key = dest.join("key.txt");
        for path in [
            ".config/./chezmoi/./key.txt",
            ".config/chezmoi/missing/./../key.txt",
        ] {
            assert_eq!(resolve(&home.join(path))?.as_os_str(), key.as_os_str());
        }
        let policy = default_policy();
        let roots = protected_nonwritable_roots(&home, &policy, None, &BTreeMap::new());
        assert!(roots.contains(&key));
        let err = validate_rw_target(&dest, "--rw", &home, &roots).unwrap_err();
        assert!(err.to_string().contains("overlaps protected path"));
        fs::remove_dir_all(home)?;
        Ok(())
    }

    #[test]
    fn invalid_policy_fields_are_rejected() {
        for invalid in [
            json!([]),
            json!({"jail": {}}),
            json!({"jail": null, "secrets": {}}),
            json!({"secrets": {}, "jail": {}, "extra": {}}),
            json!({"secrets": {}, "jail": {"agents": {"pi": {"extra": []}}}}),
            json!({"secrets": {}, "jail": {"blocked_tcp_ports": [22, 0]}}),
            json!({"secrets": {"masked_dirs": ["../escape"]}, "jail": {}}),
            json!({"secrets": {}, "jail": {"home_ro_files": [".config/dotfiles/fleet.json"]}}),
        ] {
            assert!(merge_policy(&serde_json::to_vec(&invalid).unwrap()).is_err());
        }
    }

    #[test]
    fn hidden_system_dirs_are_mandatory() {
        for hidden in [json!([]), json!(["/etc/ssh/ssh_config.d"]), json!(["/run/dbus", "/extra"])] {
            let raw = json!({"secrets": {}, "jail": {"hide_system_dirs": hidden}});
            let policy = merge_policy(raw.to_string().as_bytes()).unwrap();
            let dirs = policy.jail.hide_system_dirs;
            assert!(dirs.contains(&"/etc/ssh/ssh_config.d".into()));
            assert_eq!(dirs.iter().filter(|p| *p == "/run/dbus").count(), 1);
            assert_eq!(dirs.contains(&"/extra".into()), hidden.as_array().unwrap().len() == 2);
        }
    }

    #[test]
    fn partial_policy_keeps_denials_but_respects_empty_lists() {
        let policy = merge_policy(json!({
            "secrets": {"masked_dirs": ["custom", ".secrets"], "masked_files": [], "ssh_public_dirs": []},
            "jail": {"home_ro_dirs": [], "common_rw_dirs": [],
                "blocked_tcp_ports": [22, 65535, 22]}
        }).to_string().as_bytes()).unwrap();
        let mut expected = default_policy();
        expected.secrets.masked_dirs.push("custom".into());
        assert_eq!(policy.secrets, expected.secrets);
        assert_eq!(policy.jail.blocked_tcp_ports, [22, 23001, 23004, 65535]);
        assert_eq!(policy.jail.hide_system_dirs, expected.jail.hide_system_dirs);
        assert!(policy.secrets.masked_dirs.contains(&".config/dotfiles/mesh".into()));
        assert!(policy.secrets.masked_dirs.contains(&".config/dotfiles/mesh-relay".into()));
        assert!(policy.jail.home_ro_dirs.is_empty() && policy.jail.common_rw_dirs.is_empty());
        assert_eq!(policy.jail.home_ro_files, expected.jail.home_ro_files);
        assert_eq!(policy.jail.hide_home_dirs, expected.jail.hide_home_dirs);
        assert_eq!(policy.jail.gh_agent_dir, expected.jail.gh_agent_dir);
    }
}
