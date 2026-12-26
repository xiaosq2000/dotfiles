use crate::model::{PolicyAgentJail, PolicyFile, PolicyJail, PolicySecrets};
use anyhow::{Result, bail};
use serde::Deserialize;
use serde_json::Value;
use std::collections::BTreeMap;
use std::fs;
use std::os::unix::fs::{FileTypeExt, MetadataExt};
use std::path::{Path, PathBuf};

fn strings(items: &[&str]) -> Vec<String> {
    items.iter().map(|s| (*s).to_owned()).collect()
}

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
            safe_chezmoi_files: strings(&["chezmoi.toml", "chezmoistate.boltdb"]),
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
                ".config/rbw",
                ".cache/rbw",
                ".local/share/rbw",
                ".config/sops",
                ".local/share/uv/credentials",
            ]),
            masked_files: strings(&[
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
            ]),
        },
        jail: PolicyJail {
            hide_system_dirs: strings(&["/etc/ssh/ssh_config.d"]),
            hide_home_dirs: strings(&[".cache/zsh", ".cache/pre-commit", ".cache/nvim"]),
            blocked_tcp_ports: vec![23001],
            gh_agent_dir: ".config/gh-agent".into(),
            home_ro_dirs: strings(&[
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
                ".config/chezmoi/chezmoi.toml",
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

pub fn load_policy(policy_path: Option<&Path>, env: &BTreeMap<String, String>) -> PolicyFile {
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
    fs::read(path)
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .and_then(merge_policy)
        .unwrap_or_else(default_policy)
}

fn union(mut defaults: Vec<String>, extra: Vec<String>) -> Vec<String> {
    for item in extra {
        if !defaults.contains(&item) {
            defaults.push(item);
        }
    }
    defaults
}

fn merge_policy(mut raw: Value) -> Option<PolicyFile> {
    raw.get("secrets")?.as_object()?;
    let fields = raw.get_mut("jail")?.as_object_mut()?;
    // One bad entry must not drop valid port restrictions.
    let mut defaults = default_policy();
    if let Some(Value::Array(ports)) = fields.remove("blocked_tcp_ports") {
        defaults.jail.blocked_tcp_ports.extend(
            ports
                .iter()
                .filter_map(Value::as_u64)
                .filter_map(|n| u16::try_from(n).ok())
                .filter(|&n| n != 0),
        );
    }
    let PolicyFile {
        mut secrets,
        mut jail,
    } = PolicyFile::deserialize(&raw).ok()?;
    secrets.masked_dirs = union(defaults.secrets.masked_dirs, secrets.masked_dirs);
    secrets.masked_files = union(defaults.secrets.masked_files, secrets.masked_files);
    if raw["secrets"].get("age_identity").is_none() {
        secrets.age_identity = defaults.secrets.age_identity;
    }
    if raw["secrets"].get("safe_chezmoi_files").is_none() {
        secrets.safe_chezmoi_files = defaults.secrets.safe_chezmoi_files;
    }
    if secrets.ssh_public_names.is_empty() {
        secrets.ssh_public_names = defaults.secrets.ssh_public_names;
    }
    if secrets.ssh_public_dirs.is_empty() {
        secrets.ssh_public_dirs = defaults.secrets.ssh_public_dirs;
    }
    jail.blocked_tcp_ports = defaults.jail.blocked_tcp_ports;
    jail.blocked_tcp_ports.sort_unstable();
    jail.blocked_tcp_ports.dedup();
    if jail.gh_agent_dir.is_empty() {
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
    Some(PolicyFile { secrets, jail })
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

pub(super) fn protected_state_roots(home: &Path, env: &BTreeMap<String, String>) -> Vec<PathBuf> {
    let state = super::overrides::overrides_path(home, env);
    let mut roots = Vec::new();
    add_root(&mut roots, state.parent().unwrap().to_owned());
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
    roots.extend(protected_state_roots(home, env));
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
        let Source { mut policy } =
            basic_toml::from_str(&fs::read_to_string(path).unwrap()).unwrap();
        // The source puts these standalone Python defaults in an optional overlay.
        // Keep the exact fallback (including order) even on a thin installation.
        assert!(policy.jail.blocked_tcp_ports.is_empty());
        policy.jail.blocked_tcp_ports.push(23001);
        policy.secrets.masked_dirs.splice(
            1..1,
            strings(&[
                ".local/share/dotfiles/vpn",
                ".local/share/dotfiles/wg",
                ".local/share/dotfiles/alma",
                ".config/dotfiles/alma",
            ]),
        );
        policy
            .jail
            .home_ro_dirs
            .insert(6, ".local/share/sbc".into());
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
    fn partial_policy_keeps_denials_but_respects_empty_lists() {
        for invalid in [
            json!([]),
            json!({"jail": {}}),
            json!({"jail": null, "secrets": {}}),
        ] {
            assert!(merge_policy(invalid).is_none());
        }
        let policy = merge_policy(json!({
            "secrets": {"masked_dirs": ["custom", ".secrets"], "masked_files": [], "ssh_public_dirs": []},
            "jail": {"home_ro_dirs": [], "common_rw_dirs": [], "gh_agent_dir": "",
                "blocked_tcp_ports": [false, 0, -2, 22, 65535, 65536, 2.3, "123", 22]}
        })).unwrap();
        let mut expected = default_policy();
        expected.secrets.masked_dirs.push("custom".into());
        assert_eq!(policy.secrets, expected.secrets);
        assert_eq!(policy.jail.blocked_tcp_ports, [22, 23001, 65535]);
        assert!(policy.jail.home_ro_dirs.is_empty() && policy.jail.common_rw_dirs.is_empty());
        assert_eq!(policy.jail.home_ro_files, expected.jail.home_ro_files);
        assert_eq!(policy.jail.hide_home_dirs, expected.jail.hide_home_dirs);
        assert_eq!(policy.jail.gh_agent_dir, expected.jail.gh_agent_dir);
    }
}
