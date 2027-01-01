use crate::overlay::{self, State};
use crate::mesh::CORE as MESH_CORE;
use crate::model::{Trust,
    AgentEntry, AgentsCheck, ChezmoiCheck, ChezmoiData, DEFAULT_SYSTEM_MANIFEST_PATH,
    DoctorChecks, DoctorReport, FetchItemStatus, FullSnapshot, LooseKey, MeshRelayDoctorCheck, PolicyFile,
    ReconcileCheck, ReconcileDomainSummary, SecretsCheck, SetupState, ShellGitCheck, SystemCheck,
    SystemPolicy, ToolchainCheck, domain_display_name, ordered_domain_entries,
    project_domain_state, unique_domain_issues,
};
use std::collections::{BTreeMap, BTreeSet};
use std::env;
use std::fs;
use crate::process::run_probe;
use crate::provider_exec::NetworkCostOutcome;
use std::os::unix::fs::{FileTypeExt, MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::thread;

use crate::infra::{deployed_context, find_tool, home_dir, is_executable, load_chezmoi_data,
    sha256_hex, which, xdg_config_home, xdg_data_home, xdg_state_home};

pub fn find_nested_chezmoidata(source_root: &Path) -> Vec<String> {
    fn walk(root: &Path, dir: &Path, depth: usize, out: &mut Vec<String>) {
        let Ok(entries) = fs::read_dir(dir) else {
            return;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let Ok(ft) = entry.file_type() else {
                continue;
            };
            if !ft.is_dir() {
                continue;
            }
            let name = entry.file_name();
            let name = name.to_string_lossy();
            if matches!(name.as_ref(), ".git" | "target" | ".ruff_cache") {
                continue;
            }
            if depth >= 1 && name == ".chezmoidata" {
                if let Ok(rel) = path.strip_prefix(root) {
                    out.push(rel.to_string_lossy().into_owned());
                }
                continue;
            }
            walk(root, &path, depth + 1, out);
        }
    }

    let mut found = Vec::new();
    walk(source_root, source_root, 0, &mut found);
    found.sort();
    found
}

fn check_secrets(home: &Path, data: Option<&ChezmoiData>) -> (SecretsCheck, Option<PolicyFile>) {
    let in_jail = env::var("DOTFILES_AGENT_JAIL").as_deref() == Ok("1");
    let age_rel = data
        .map(|d| d.secrets.shared.identity())
        .filter(|s| !s.is_empty())
        .unwrap_or(".config/chezmoi/key.txt");
    let age_path = home.join(age_rel);

    // Only stat metadata (existence and mode); never open or read private keys.
    let mut age_exists = false;
    let mut age_mode = None;
    if let Ok(meta) = fs::symlink_metadata(&age_path) {
        age_exists = true;
        if in_jail && meta.file_type().is_char_device() {
            age_mode = Some("masked".to_string());
        } else {
            let mode = meta.mode() & 0o7777;
            age_mode = Some(format!("0o{mode:o}"));
        }
    }

    let ssh_dir = home.join(".ssh");
    let public_names: BTreeSet<&str> = [
        "config",
        "known_hosts",
        "known_hosts.old",
        "authorized_keys",
        "authorized_keys2",
    ]
    .into_iter()
    .collect();
    let mut loose_keys = Vec::new();
    if let Ok(entries) = fs::read_dir(&ssh_dir) {
        let mut names: Vec<_> = entries.flatten().collect();
        names.sort_by_key(|e| e.file_name());
        for entry in names {
            let name = entry.file_name().to_string_lossy().into_owned();
            if public_names.contains(name.as_str()) || name.ends_with(".pub") {
                continue;
            }
            if let Ok(meta) = fs::metadata(entry.path()) {
                if meta.is_dir() {
                    continue;
                }
                if in_jail && meta.file_type().is_char_device() {
                    continue;
                }
                let mode = meta.mode() & 0o7777;
                if mode & 0o077 != 0 {
                    loose_keys.push(LooseKey {
                        name,
                        mode: format!("0o{mode:o}"),
                    });
                }
            }
        }
    }

    let policy_path = xdg_config_home(home).join("dotfiles/policy.json");
    let mut issues = Vec::new();
    let policy = crate::jail::policy::inspect_policy(&policy_path);
    let bad_policy = policy.is_err();
    let policy = match policy {
        Ok(Some(policy)) => Some(policy),
        Ok(None) => {
            issues.push("policy.json not deployed; using built-in defaults".to_string());
            None
        }
        Err(err) => {
            issues.push(format!("{err:#}"));
            None
        }
    };
    let wg_perm_issues = crate::wg::check_wg_secret_permissions(home, in_jail);
    let mesh_perm_issues = crate::mesh::check_mesh_secret_permissions(home, in_jail);
    let bad_network_mode = !wg_perm_issues.is_empty() || !mesh_perm_issues.is_empty();
    let before = issues.len();
    if let Err(err) = overlay::state() {
        issues.push(format!("{err:#}"));
    }
    if let Some(data) = data && let Err(err) = data.secrets.validate() {
        issues.push(err.to_string());
    }
    let trust = data.and_then(|d| {
        if d.active_target_name().is_empty() {
            return None;
        }
        d.active_target()
            .map(|t| t.trust)
            .map_err(|err| issues.push(err.to_string()))
            .ok()
    });
    let personal = data.and_then(|d| d.secrets.personal.as_ref()).map_or(".config/chezmoi/personal.key", |k| k.identity());
    for (path, required) in BTreeSet::from([
        (age_rel, Trust::Shared), (".config/chezmoi/key.txt", Trust::Shared),
        (personal, Trust::Personal), (".config/chezmoi/personal.key", Trust::Personal),
    ]) {
        if let Ok(meta) = home.join(path).symlink_metadata()
            && !(in_jail && meta.file_type().is_char_device())
            && (trust.is_some_and(|t| t < required) || !meta.is_file() || !matches!(meta.mode() & 0o7777, 0o400 | 0o600))
        {
            issues.push(format!("unsafe permissions or unauthorized age identity: {path}"));
        }
    }
    if let Ok(meta) = home.join(".local/share/dotfiles/personal/mesh/manifest.toml").symlink_metadata()
        && !(in_jail && meta.file_type().is_char_device())
    {
        let deployed = crate::infra::read_context_data(&home.join(".config/dotfiles/context.json"))
            .and_then(|d| d.active_target().ok()).map(|t| t.trust);
        if trust.is_some_and(|t| t < Trust::Personal) || deployed.is_some_and(|t| t < Trust::Personal) {
            issues.push("unauthorized personal mesh manifest on a non-personal target".to_string());
        }
    }
    let bad_secrets = issues.len() != before;
    issues.extend(wg_perm_issues);
    issues.extend(mesh_perm_issues);
    if !loose_keys.is_empty() {
        issues.push(format!(
            "{} ssh private key(s) readable by group/other",
            loose_keys.len()
        ));
    }
    if age_exists && which("chezmoi").is_some() {
        let (rc, cfg_json, _) = run_probe("chezmoi", &["dump-config", "--format", "json"]);
        if rc == 0
            && let Ok(val) = serde_json::from_str::<serde_json::Value>(&cfg_json)
            && val.get("useBuiltinAge").and_then(|v| v.as_bool()) == Some(false)
        {
            issues.push(
                "chezmoi.toml has useBuiltinAge=false (run `chezmoi init` to avoid external age shim deadlock)"
                    .to_string(),
            );
        }
    }

    let status = if !loose_keys.is_empty() || bad_secrets || bad_network_mode || bad_policy {
        "error"
    } else if !issues.is_empty() {
        "warn"
    } else {
        "ok"
    }
    .to_string();

    (
        SecretsCheck {
            status,
            age_identity_present: age_exists,
            age_identity_mode: age_mode,
            loose_ssh_keys: loose_keys,
            policy_json_valid: policy.is_some(),
            issues,
        },
        policy,
    )
}

fn check_toolchain(home: &Path, data: Option<&ChezmoiData>) -> ToolchainCheck {
    let pixi_bin = which("pixi")
        .map(|p| p.to_string_lossy().into_owned())
        .or_else(|| {
            let p = home.join(".pixi/bin/pixi");
            p.is_file().then(|| p.to_string_lossy().into_owned())
        });
    let mise_bin = which("mise")
        .map(|p| p.to_string_lossy().into_owned())
        .or_else(|| {
            let p = home.join(".pixi/bin/mise");
            p.is_file().then(|| p.to_string_lossy().into_owned())
        });

    let selection = data.map(|d| d.effective_selection(d.active_target_name())).unwrap_or_default();
    let needs_pixi = !selection.packages.is_empty();
    let selected_mise: Vec<_> = selection.mise.into_iter().collect();

    let shims_dir = home.join(".local/share/mise/shims");
    let missing_mise: Vec<String> = selected_mise
        .iter()
        .filter(|t| {
            let bin_name = data
                .and_then(|d| d.mise.get(t.as_str()))
                .and_then(|s| s.bin.as_deref())
                .unwrap_or(t.as_str());
            !shims_dir.join(bin_name).exists()
        })
        .cloned()
        .collect();

    let state_dir = xdg_state_home(home).join("dotfiles");
    let pending: Vec<String> = ["upgrade-pending.json"]
        .into_iter()
        .filter(|name| state_dir.join(name).exists())
        .map(ToString::to_string)
        .collect();

    let shadow_path = home.join(".local/opt/dotfiles/bin/dotfiles");
    let shadow_dotfiles_bin = if shadow_path.exists() {
        Some(shadow_path.to_string_lossy().into_owned())
    } else {
        None
    };

    let mut issues = Vec::new();
    if needs_pixi && pixi_bin.is_none() {
        issues.push("pixi missing".to_string());
    }
    if !selected_mise.is_empty() && mise_bin.is_none() {
        issues.push("mise missing".to_string());
    }
    if !missing_mise.is_empty() {
        issues.push(format!("missing mise shims: {}", missing_mise.join(", ")));
    }
    if !pending.is_empty() {
        issues.push("Pending: upgrade recovery — run `dotfiles upgrade --recover`".to_string());
    }
    if shadow_dotfiles_bin.is_some() {
        issues.push(
            "local override ~/.local/opt/dotfiles/bin/dotfiles shadows mise shim; remove it (`rm -f ~/.local/opt/dotfiles/bin/dotfiles`)"
                .to_string(),
        );
    }

    let status =
        if (!selected_mise.is_empty() && mise_bin.is_none()) || (needs_pixi && pixi_bin.is_none()) {
            "error"
        } else if !issues.is_empty() {
            "warn"
        } else {
            "ok"
        }
        .to_string();

    ToolchainCheck {
        status,
        pixi: pixi_bin,
        mise: mise_bin,
        selected_mise_tools: selected_mise,
        missing_mise_shims: missing_mise,
        pending_markers: pending,
        shadow_dotfiles_bin,
        issues,
    }
}

pub fn check_git_credential_helper_issue(url: &str, helper: &str) -> Option<String> {
    let trimmed = helper.trim();
    if trimmed.is_empty() {
        return None;
    }
    if trimmed.contains("/.local/share/mise/installs/") || trimmed.contains("/.pixi/envs/") {
        return Some(format!(
            "versioned/ephemeral git credential helper for {url} (run `git config --global --unset-all credential.{url}.helper` to inherit ~/.config/git/config)"
        ));
    }
    if let Some(cmd) = trimmed.strip_prefix('!') {
        let first = cmd.split_whitespace().next().unwrap_or("");
        let bin = first.trim_matches(|c| c == '"' || c == '\'');
        if bin.starts_with('/') && !Path::new(bin).is_file() {
            return Some(format!(
                "missing git credential helper binary for {url}: {bin}"
            ));
        }
    }
    None
}

fn check_shell_and_git(home: &Path) -> ShellGitCheck {
    let xdg_cfg = xdg_config_home(home);
    let env_sh = xdg_cfg.join("dotfiles/env.sh").is_file();
    let git_cfg = xdg_cfg.join("git/config").is_file();

    let mut issues = Vec::new();
    let (diff_algo, diff_ext) = if which("git").is_some() {
        let (_, a, _) = run_probe("git", &["config", "--get", "diff.algorithm"]);
        let (_, e, _) = run_probe("git", &["config", "--get", "diff.external"]);
        for url in ["https://github.com", "https://gist.github.com"] {
            let key = format!("credential.{url}.helper");
            let (rc, helpers, _) = run_probe("git", &["config", "--get-all", &key]);
            if rc == 0 {
                for line in helpers.lines() {
                    if let Some(msg) = check_git_credential_helper_issue(url, line)
                        && !issues.contains(&msg)
                    {
                        issues.push(msg);
                    }
                }
            }
        }
        let (lfs_rc, lfs_req, _) = run_probe("git", &["config", "--get", "filter.lfs.required"]);
        if lfs_rc == 0 && lfs_req.eq_ignore_ascii_case("true") {
            issues.push(
                "git filter.lfs.required=true couples all repos to the git-lfs shim (run `git config --global filter.lfs.required false`)"
                    .to_string(),
            );
        }
        (
            (!a.is_empty()).then_some(a),
            (!e.is_empty()).then_some(e),
        )
    } else {
        (None, None)
    };

    let network_route = match crate::provider_exec::network_cost(home) {
        NetworkCostOutcome::Absent => None,
        NetworkCostOutcome::Ok(cost) => Some(cost.label),
        NetworkCostOutcome::Invalid(reason) => {
            issues.push(format!("network-cost hook ignored: {reason}"));
            None
        }
    };

    if !env_sh {
        issues.push("~/.config/dotfiles/env.sh missing".to_string());
    }
    if !git_cfg {
        issues.push("~/.config/git/config missing".to_string());
    }

    ShellGitCheck {
        status: if issues.is_empty() { "ok" } else { "warn" }.to_string(),
        env_sh,
        git_xdg_config: git_cfg,
        git_diff_algorithm: diff_algo,
        git_diff_external: diff_ext,
        zoxide: find_tool(home, "zoxide"),
        network_route,
        issues,
    }
}

fn file_contains(path: &Path, needle: &str) -> bool {
    fs::read_to_string(path)
        .map(|s| s.contains(needle))
        .unwrap_or(false)
}

struct GhAgentAudit {
    configured: bool,
    issues: Vec<String>,
}

fn audit_gh_agent(hosts_path: &Path) -> GhAgentAudit {
    let Ok(content) = fs::read_to_string(hosts_path) else {
        return GhAgentAudit {
            configured: false,
            issues: vec![
                "gh-agent: unset (~/.config/gh-agent/hosts.yml missing) — run `umask 077 && mkdir -p ~/.config/gh-agent && GH_CONFIG_DIR=~/.config/gh-agent gh auth login --insecure-storage -p https`"
                    .to_string(),
            ],
        };
    };
    let mut token: Option<String> = None;
    for raw in content.lines() {
        let trimmed = raw.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        if let Some(rest) = trimmed.strip_prefix("oauth_token:") {
            let value = rest.split('#').next().unwrap_or("").trim();
            let unquoted = value.trim_matches(|c| c == '"' || c == '\'').trim();
            if !unquoted.is_empty() {
                token = Some(unquoted.to_string());
                break;
            }
        }
    }
    let Some(tok) = token else {
        return GhAgentAudit {
            configured: false,
            issues: vec![
                "gh-agent: no plaintext token in ~/.config/gh-agent/hosts.yml (keyring is hidden inside agent-jail) — run `GH_CONFIG_DIR=~/.config/gh-agent gh auth login --insecure-storage -p https`"
                    .to_string(),
            ],
        };
    };
    let mut issues = Vec::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if let Ok(meta) = fs::metadata(hosts_path) {
            let mode = meta.permissions().mode() & 0o777;
            if mode & 0o077 != 0 {
                issues.push(format!(
                    "gh-agent: ~/.config/gh-agent/hosts.yml has mode {mode:04o} (expected 0600) — run `chmod 600 ~/.config/gh-agent/hosts.yml`"
                ));
            }
        }
    }
    if tok.starts_with("gho_") {
        issues.push(
            "gh-agent: ~/.config/gh-agent/hosts.yml stores a broad personal OAuth token (`gho_`) — replace with a scoped Fine-Grained PAT (`github_pat_`)"
                .to_string(),
        );
    }
    GhAgentAudit {
        configured: true,
        issues,
    }
}

fn check_pi_shadow_bins(home: &Path) -> Vec<String> {
    let mut shadowed = Vec::new();
    let mise_pi = home.join(".local/share/mise/shims/pi");
    if !mise_pi.exists() {
        return shadowed;
    }
    let mut active_targets = Vec::new();
    if let Ok(canon) = fs::canonicalize(&mise_pi) {
        active_targets.push(canon);
    }
    let latest_pi = home.join(".local/share/mise/installs/github-earendil-works-pi/latest/pi");
    if let Ok(canon) = fs::canonicalize(&latest_pi) {
        active_targets.push(canon);
    }
    for (rel, label) in [
        (".pi/agent/bin/pi", "~/.pi/agent/bin/pi"),
        (".local/bin/pi", "~/.local/bin/pi"),
    ] {
        let cand = home.join(rel);
        if is_executable(&cand) {
            let matches_active = fs::canonicalize(&cand)
                .ok()
                .is_some_and(|p| active_targets.contains(&p));
            if !matches_active {
                shadowed.push(label.to_string());
            }
        }
    }
    shadowed
}

fn has_selected_coding_agents(bundles: &[String], data: Option<&ChezmoiData>) -> bool {
    const AGENT_IDS: &[&str] = &["agy", "codex", "claude-code", "claude", "pi"];
    let has_agents = || bundles.iter().any(|b| b == "agents");
    let Some(d) = data else {
        return has_agents();
    };
    let selected = d.effective_selection(d.active_target_name());
    (d.bundles.is_empty() && has_agents())
        || AGENT_IDS
            .iter()
            .any(|&id| selected.mise.contains(id) || selected.downloads.contains(id))
}

fn jail_issue(issue: &str) -> bool {
    issue.starts_with("agent-jail overrides:") || issue.starts_with("agent-jail extra ")
}

pub(crate) fn update_jail_findings(agents: &mut AgentsCheck) {
    agents.issues.retain(|issue| !jail_issue(issue));
    let summary = &agents.jail_overrides;
    if let Some(error) = &summary.error {
        agents.issues.push(format!("agent-jail overrides: {error}"));
    }
    let ov = &summary.overrides;
    for (kind, entries) in [("ro", &ov.extra_ro), ("rw", &ov.extra_rw)] {
        for entry in entries {
            if entry.enabled && !Path::new(&entry.path).is_dir() {
                agents.issues.push(format!(
                    "agent-jail extra {kind} path missing: {}",
                    entry.path
                ));
            }
        }
    }
    agents.status = if agents.issues.is_empty() {
        "ok"
    } else {
        "warn"
    }
    .into();
}

fn check_agents(home: &Path, bundles: &[String], data: Option<&ChezmoiData>) -> AgentsCheck {
    let has_bundle = has_selected_coding_agents(bundles, data);
    let agent_notify = is_executable(&home.join(".agents/hooks/agent-notify.py"));
    let gh_audit = audit_gh_agent(&home.join(".config/gh-agent/hosts.yml"));
    let gh_agent_configured = gh_audit.configured;

    let active_jail = if env::var("DOTFILES_AGENT_JAIL").as_deref() == Ok("1") {
        Some(
            env::var("DOTFILES_AGENT_JAIL_BACKEND")
                .ok()
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| "unknown".to_string()),
        )
    } else {
        None
    };

    let mut jail_backends = Vec::new();
    let backend_ready = || {
        crate::jail::policy::inspect_policy(&xdg_config_home(home).join("dotfiles/policy.json"))
            .is_ok_and(|policy| {
                let policy = policy.unwrap_or_else(crate::jail::policy::default_policy);
                crate::jail::sandbox_backend_ready(!policy.jail.blocked_tcp_ports.is_empty())
            })
    };
    if active_jail.as_deref() == Some("bwrap") || backend_ready() {
        jail_backends.push("bwrap".to_string());
    }

    let mut agents = BTreeMap::new();
    agents.insert(
        "claude".to_string(),
        AgentEntry {
            binary: find_tool(home, "claude"),
            instructions: home.join(".claude/CLAUDE.md").exists(),
            notify_configured: Some(file_contains(
                &home.join(".claude/settings.json"),
                "agent-notify.py",
            )),
        },
    );
    agents.insert(
        "codex".to_string(),
        AgentEntry {
            binary: find_tool(home, "codex"),
            instructions: home.join(".codex/AGENTS.md").exists(),
            notify_configured: Some(file_contains(
                &home.join(".codex/hooks.json"),
                "agent-notify.py",
            )),
        },
    );
    agents.insert(
        "agy".to_string(),
        AgentEntry {
            binary: find_tool(home, "agy"),
            instructions: home.join(".gemini/AGENTS.md").exists(),
            notify_configured: Some(file_contains(
                &home.join(".gemini/config/hooks.json"),
                "agent-notify.py",
            )),
        },
    );
    agents.insert(
        "pi".to_string(),
        AgentEntry {
            binary: find_tool(home, "pi"),
            instructions: home.join(".pi/agent/AGENTS.md").exists(),
            notify_configured: Some(home.join(".pi/agent/extensions/dotfiles-notify.ts").is_file()),
        },
    );

    let mut issues = Vec::new();
    if has_bundle {
        if !agent_notify {
            issues.push("agent-notify.py missing or not executable".to_string());
        }
        if jail_backends.is_empty() {
            issues.push("no active agent-jail backend (bwrap)".to_string());
        }
        for (name, info) in &agents {
            if info.binary.is_some() && !info.instructions {
                issues.push(format!("{name}: missing AGENTS/CLAUDE instructions link"));
            }
            if info.binary.is_some() && info.notify_configured != Some(true) {
                issues.push(format!("{name}: notification hook/extension missing"));
            }
        }
        let pi_shadowed = check_pi_shadow_bins(home);
        if !pi_shadowed.is_empty() {
            issues.push(format!(
                "pi: stale binary shadows mise ({}) — move aside to avoid child PATH mismatch",
                pi_shadowed.join(", ")
            ));
        }
    }
    // Always report security warnings on existing gh-agent credentials, even when
    // coding agents are not selected; only require missing credentials when selected.
    if has_bundle || gh_audit.configured {
        issues.extend(gh_audit.issues);
    }

    let mut checks = AgentsCheck {
        jail_overrides: crate::jail::overrides::summarize(home),
        status: String::new(),
        agent_tools_selected: has_bundle,
        agent_notify,
        gh_agent_configured,
        agent_jail_backends: jail_backends,
        active_jail,
        agents,
        issues,
    };
    update_jail_findings(&mut checks);
    checks
}

fn load_fetch_items(home: &Path, data: Option<&ChezmoiData>) -> Vec<FetchItemStatus> {
    let selected_ids = data
        .map(|d| d.effective_selection(d.active_target_name()).downloads)
        .unwrap_or_default();
    let opt_root = home.join(".local/opt/dotfiles");
    let font_root = home.join(".local/share/fonts/dotfiles");
    let mut items = Vec::new();
    if let Some(d) = data {
        for (id, spec) in &d.downloads {
            let is_font = spec.fonts.is_some();
            let kind = if is_font { "font" } else { "app" }.to_string();
            let source = if let Some(gh) = &spec.github {
                if let Some(tag) = &spec.tag {
                    format!("github:{gh}@{tag}")
                } else {
                    format!("github:{gh}")
                }
            } else {
                "url".to_string()
            };
            let installed_version = if is_font {
                let fdir = font_root.join(id);
                let marker = opt_root.join(id).join("current");
                if let Ok(target) = fs::read_link(&marker) {
                    target
                        .file_name()
                        .map(|n| n.to_string_lossy().into_owned())
                } else if fdir.is_dir() {
                    Some("installed".to_string())
                } else {
                    None
                }
            } else {
                let current = opt_root.join(id).join("current");
                fs::read_link(&current)
                    .ok()
                    .and_then(|t| t.file_name().map(|n| n.to_string_lossy().into_owned()))
            };
            items.push(FetchItemStatus {
                id: id.clone(),
                kind,
                source,
                installed_version,
                selected: selected_ids.contains(id),
            });
        }
    }
    items.sort_by(|a, b| b.selected.cmp(&a.selected).then_with(|| a.id.cmp(&b.id)));
    items
}

pub fn is_prune_path_allowed(path: &str, allowed_prefixes: &[String]) -> bool {
    if !path.starts_with('/')
        || path == ".."
        || path.contains("/../")
        || path.ends_with("/..")
    {
        return false;
    }
    allowed_prefixes.iter().any(|prefix| {
        if prefix.ends_with('/') {
            path.starts_with(prefix) && path.len() > prefix.len()
        } else {
            path == prefix
        }
    })
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ParsedManifest {
    pub private: bool,
    pub entries: Vec<String>,
    pub logind_sha256: Option<String>,
    pub initramfs_sha256: Option<String>,
}

pub fn parse_manifest(contents: &str) -> ParsedManifest {
    let mut out = ParsedManifest::default();
    for raw in contents.lines() {
        let line = raw.trim();
        if let Some(rest) = line.strip_prefix("# system-roots:") {
            out.private |= rest.split(',').any(|s| s.trim() == "private");
        } else if let Some(rest) = line.strip_prefix("# logind-sha256:") {
            let val = rest.trim();
            out.logind_sha256 = (!val.is_empty()).then(|| val.to_string());
        } else if let Some(rest) = line.strip_prefix("# initramfs-sha256:") {
            let val = rest.trim();
            out.initramfs_sha256 = (!val.is_empty()).then(|| val.to_string());
        } else if !line.is_empty() && !line.starts_with('#') {
            out.entries.push(line.to_string());
        }
    }
    out
}

#[cfg(test)]
pub fn parse_manifest_entries(contents: &str) -> Vec<String> {
    parse_manifest(contents).entries
}

fn is_logind_dropin_path(path: &str) -> bool {
    path.starts_with("/etc/systemd/logind.conf.d/")
}

pub fn compute_manifest_sha256(entries: &[(&str, &[u8])]) -> Option<String> {
    if entries.is_empty() {
        return None;
    }
    let mut parts: Vec<(&str, String)> = entries
        .iter()
        .map(|(dst, bytes)| (*dst, format!("{dst}={}", sha256_hex(bytes))))
        .collect();
    parts.sort_by(|a, b| a.0.cmp(b.0));
    let joined: Vec<String> = parts.into_iter().map(|(_, s)| s).collect();
    Some(sha256_hex(joined.join(",").as_bytes()))
}

fn compute_filtered_manifest_sha256(
    merged: &BTreeMap<String, (PathBuf, u32)>,
    predicate: fn(&str) -> bool,
) -> Result<Option<String>, String> {
    let mut blobs: Vec<(&str, Vec<u8>)> = Vec::new();
    for (dst, (src, _)) in merged {
        if predicate(dst) {
            let bytes = fs::read(src).map_err(|err| {
                format!(
                    "failed to read system source file {} (for {dst}): {err}",
                    src.display()
                )
            })?;
            blobs.push((dst.as_str(), bytes));
        }
    }
    let refs: Vec<(&str, &[u8])> = blobs
        .iter()
        .map(|(dst, bytes)| (*dst, bytes.as_slice()))
        .collect();
    Ok(compute_manifest_sha256(&refs))
}

#[cfg(test)]
pub fn compute_logind_manifest_sha256(entries: &[(&str, &[u8])]) -> Option<String> {
    let filtered: Vec<(&str, &[u8])> = entries
        .iter()
        .copied()
        .filter(|(dst, _)| is_logind_dropin_path(dst))
        .collect();
    compute_manifest_sha256(&filtered)
}

pub fn compute_logind_sha256(
    merged: &BTreeMap<String, (PathBuf, u32)>,
) -> Result<Option<String>, String> {
    compute_filtered_manifest_sha256(merged, is_logind_dropin_path)
}

pub fn compute_initramfs_sha256(
    merged: &BTreeMap<String, (PathBuf, u32)>,
) -> Result<Option<String>, String> {
    compute_filtered_manifest_sha256(merged, path_triggers_initramfs)
}

pub fn format_expected_manifest_with_digests(
    desired_paths: &[String],
    logind_sha256: Option<&str>,
    initramfs_sha256: Option<&str>,
    private: bool,
) -> String {
    let mut lines = Vec::with_capacity(desired_paths.len() + 3);
    lines.push("# Managed by dotfiles (chezmoi system/)".to_string());
    lines.push(format!("# system-roots: public{}", if private { ",private" } else { "" }));
    if let Some(hex) = logind_sha256.filter(|s| !s.is_empty()) {
        lines.push(format!("# logind-sha256: {hex}"));
    }
    if let Some(hex) = initramfs_sha256.filter(|s| !s.is_empty()) {
        lines.push(format!("# initramfs-sha256: {hex}"));
    }
    lines.extend(desired_paths.iter().cloned());
    format!("{}\n", lines.join("\n"))
}

#[cfg(test)]
pub fn format_expected_manifest_with_logind(
    desired_paths: &[String],
    logind_sha256: Option<&str>,
) -> String {
    format_expected_manifest_with_digests(desired_paths, logind_sha256, None, false)
}

#[cfg(test)]
pub fn format_expected_manifest(desired_paths: &[String]) -> String {
    format_expected_manifest_with_logind(desired_paths, None)
}

pub fn path_triggers_initramfs(path: &str) -> bool {
    path.starts_with("/etc/udev/rules.d/")
        || path.starts_with("/etc/modprobe.d/")
        || path.starts_with("/etc/initramfs-tools/")
        || path.starts_with("/etc/dracut.conf.d/")
}

pub fn plan_prune_paths<F>(
    desired: &BTreeSet<String>,
    manifest_entries: &[String],
    policy: &SystemPolicy,
    mut exists_non_dir: F,
) -> Vec<String>
where
    F: FnMut(&str) -> bool,
{
    let mut candidates = BTreeSet::new();
    for old in manifest_entries {
        if !desired.contains(old) {
            candidates.insert(old.clone());
        }
    }
    for spec in &policy.superseded_files {
        if spec.path.is_empty() || desired.contains(&spec.path) {
            continue;
        }
        let scope_matches = spec
            .replaced_by
            .as_deref()
            .is_none_or(|rep| rep.is_empty() || desired.contains(rep));
        if scope_matches {
            candidates.insert(spec.path.clone());
        }
    }
    candidates
        .into_iter()
        .filter(|cand| {
            is_prune_path_allowed(cand, &policy.allowed_prune_prefixes) && exists_non_dir(cand)
        })
        .collect()
}

fn walk_system_root(root: &Path, cur: &Path, out: &mut BTreeMap<String, (PathBuf, u32)>) -> std::io::Result<()> {
    for entry in cur.read_dir()? {
        let entry = entry?;
        let path = entry.path();
        let meta = entry.metadata()?;
        if meta.file_type().is_symlink() {
            continue;
        }
        if meta.is_dir() {
            if entry.file_name() == "__pycache__" {
                continue;
            }
            walk_system_root(root, &path, out)?;
        } else if meta.is_file() {
            let Ok(rel) = path.strip_prefix(root) else {
                continue;
            };
            let rel_str = rel.to_string_lossy();
            if rel_str.ends_with(".pyc") || rel_str.ends_with(".pyo") {
                continue;
            }
            let dst = format!("/{rel_str}");
            let mode = if (meta.permissions().mode() & 0o100) != 0 {
                0o755
            } else {
                0o644
            };
            fs::read(&path)?;
            out.insert(dst, (path, mode));
        }
    }
    Ok(())
}

fn system_sources(chezmoi: &ChezmoiCheck, private: Option<&Path>) -> std::io::Result<BTreeMap<String, (PathBuf, u32)>> {
    use std::io::Error;
    let target = chezmoi.machine.as_ref().ok_or_else(|| Error::other("missing target"))?;
    let is_host = chezmoi.kind.as_deref() == Some("host");
    let public = Path::new(chezmoi.source_path.as_ref().ok_or_else(|| Error::other("missing source"))?).join("system");
    let mut roots: Vec<_> = chezmoi.bundles.iter().map(|b| public.join(b)).collect();
    for base in std::iter::once(public.as_path()).chain(private) {
        if !base.symlink_metadata()?.is_dir() { return Err(Error::other("invalid system directory")); }
        for entry in base.read_dir()? { entry?; }
    }
    if let Some(root) = private {
        if root.join("bundles").is_symlink() || root.join("hosts").is_symlink() {
            return Err(Error::other("symlinked private system directory"));
        }
        roots.extend(chezmoi.bundles.iter().map(|b| root.join("bundles").join(b)));
        if is_host {
            roots.push(root.join("hosts").join(target));
        }
    }
    let mut merged = BTreeMap::new();
    for root in roots {
        match root.symlink_metadata() {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Ok(m) if m.is_dir() => walk_system_root(&root, &root, &mut merged)?,
            _ => return Err(Error::other("unavailable system source")),
        }
    }
    Ok(merged)
}

fn find_zotero_cli_packaged_skill(home: &Path, xdg_data: &Path) -> Option<PathBuf> {
    let install_roots = [
        xdg_data.join("mise/installs"),
        home.join(".local/share/mise/installs"),
    ];
    for root in &install_roots {
        for tool_rel in [
            "pypi-zotero-mcp-server/latest",
            "pipx-zotero-mcp-server/latest",
        ] {
            let tool_dir = root.join(tool_rel);
            for lib_rel in ["zotero-mcp-server/lib", "lib", "venv/lib"] {
                let lib_dir = tool_dir.join(lib_rel);
                let Ok(entries) = fs::read_dir(&lib_dir) else {
                    continue;
                };
                let mut py_dirs: Vec<PathBuf> = entries
                    .flatten()
                    .map(|e| e.path())
                    .filter(|p| {
                        p.file_name()
                            .and_then(|n| n.to_str())
                            .is_some_and(|n| n.starts_with("python"))
                    })
                    .collect();
                py_dirs.sort();
                for py_dir in py_dirs {
                    let cand = py_dir.join("site-packages/zotero_mcp/skills/zotero-cli/SKILL.md");
                    if cand.is_file() {
                        return Some(cand);
                    }
                }
            }
        }
    }
    None
}

fn check_opt_unit_running_stale(home: &Path, unit: &str, pkg: &str) -> Option<String> {
    let pkg_root = home.join(".local/opt/dotfiles").join(pkg);
    let cur_path = pkg_root.join("current");
    if !cur_path.exists() {
        return None;
    }
    let processes = crate::platform::active_user_processes(unit)?;
    let pkg_root_real = fs::canonicalize(&pkg_root).ok()?;
    let cur_real = fs::canonicalize(&cur_path).ok()?;
    let root_prefix = format!(
        "{}/",
        pkg_root_real.to_string_lossy().trim_end_matches('/')
    );
    let want_prefix = format!("{}/", cur_real.to_string_lossy().trim_end_matches('/'));
    let cur_link_prefix = format!("{}/", cur_path.to_string_lossy().trim_end_matches('/'));

    for (pid, exe, cmdline) in processes {
        if let Some(exe) = exe {
            let target = exe.to_string_lossy();
            let clean = target.strip_suffix(" (deleted)").unwrap_or(&target);
            if clean.starts_with(&root_prefix)
                && (target.ends_with(" (deleted)") || !clean.starts_with(&want_prefix))
            {
                return Some(format!(
                    "{unit} pid {pid} running stale binary {target} (expected under {}; run `dotfiles sync`)",
                    cur_real.display()
                ));
            }
        }
        if let Some(raw) = cmdline {
            for part in raw.split(|&b| b == 0) {
                if part.is_empty() {
                    continue;
                }
                let tok = String::from_utf8_lossy(part);
                if tok.starts_with(&root_prefix)
                    && !tok.starts_with(&want_prefix)
                    && !tok.starts_with(&cur_link_prefix)
                {
                    return Some(format!(
                        "{unit} pid {pid} running stale payload {tok} (expected under {}; run `dotfiles sync`)",
                        cur_real.display()
                    ));
                }
            }
        }
    }
    None
}

fn check_mesh_relay(home: &Path, in_jail: bool, probe: impl FnOnce() -> (String, Option<String>)) -> MeshRelayDoctorCheck {
    let binary = is_executable(&home.join(".local/opt/dotfiles/easytier/current/easytier-core"));
    let mut issues = Vec::new();
    if !binary {
        issues.push("missing executable easytier-core; run `dotfiles sync`".into());
    }
    let (config, state) = if in_jail {
        (false, "masked".into())
    } else {
        let config = match crate::mesh::relay_config_present(home) {
            Ok(true) => true,
            Ok(false) => {
                issues.push("missing ~/.config/dotfiles/mesh-relay/relay.toml".into());
                false
            }
            Err(e) => {
                issues.push(format!("{e:#}"));
                false
            }
        };
        let (state, stale) = probe();
        if state != "active" {
            issues.push("dotfiles-mesh-relay.service is not active; run `dotfiles sync`".into());
        }
        issues.extend(stale);
        (config, state)
    };
    MeshRelayDoctorCheck {
        status: if issues.is_empty() { "ok" } else { "warn" }.into(),
        state, binary, config, issues,
    }
}

#[derive(serde::Deserialize)]
struct RawReconcileState {
    #[serde(default)]
    domains: BTreeMap<String, ReconcileDomainSummary>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReconcileLedger {
    Missing,
    Loaded(BTreeMap<String, ReconcileDomainSummary>),
    Corrupt(String),
}

pub fn load_reconcile_ledger(state_dir: &Path) -> ReconcileLedger {
    let path = state_dir.join("reconcile-state.json");
    match fs::symlink_metadata(&path) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return ReconcileLedger::Missing,
        Err(e) => return ReconcileLedger::Corrupt(format!("cannot stat {}: {e}", path.display())),
        Ok(meta) if meta.file_type().is_symlink() => {
            return ReconcileLedger::Corrupt(format!("refusing symlink at {}", path.display()));
        }
        Ok(meta) if !meta.is_file() => {
            return ReconcileLedger::Corrupt(format!("not a regular file: {}", path.display()));
        }
        Ok(_) => {}
    }
    let raw = match fs::read_to_string(&path) {
        Ok(s) => s,
        Err(e) => return ReconcileLedger::Corrupt(format!("cannot read {}: {e}", path.display())),
    };
    let val: serde_json::Value = match serde_json::from_str(&raw) {
        Ok(v) => v,
        Err(e) => {
            return ReconcileLedger::Corrupt(format!("invalid JSON in {}: {e}", path.display()));
        }
    };
    let Some(obj) = val.as_object() else {
        return ReconcileLedger::Corrupt(format!("expected JSON object in {}", path.display()));
    };
    let Some(domains_val) = obj.get("domains") else {
        return ReconcileLedger::Corrupt(format!("missing 'domains' object in {}", path.display()));
    };
    if !domains_val.is_object() {
        return ReconcileLedger::Corrupt(format!(
            "expected 'domains' object in {}",
            path.display()
        ));
    }
    match serde_json::from_value::<RawReconcileState>(val) {
        Ok(parsed) => ReconcileLedger::Loaded(parsed.domains),
        Err(e) => ReconcileLedger::Corrupt(format!("malformed state in {}: {e}", path.display())),
    }
}

pub fn check_reconcile(
    home: &Path,
    bundles: &[String],
    data: Option<&ChezmoiData>,
) -> ReconcileCheck {
    check_reconcile_with_xdg(home, &xdg_state_home(home), &xdg_data_home(home), bundles, data)
}

fn mesh_stale_issue(
    (pid, exe, started): (u32, Option<PathBuf>, Option<i64>),
    core_ctime: Option<i64>,
) -> Option<String> {
    // CAP_NET_ADMIN can deny readlink even to the daemon's own uid. Allow
    // one second of rounding when comparing boot-relative ticks with ctime.
    let stale = match exe {
        Some(path) => {
            path.as_os_str().as_encoded_bytes().ends_with(b" (deleted)")
                || path != Path::new(MESH_CORE)
        }
        None => core_ctime? > started?.saturating_add(1),
    };
    stale.then(|| {
        format!("mesh process {pid} is running a stale binary; run `dotfiles network mesh restart`")
    })
}

fn check_mesh_running_stale() -> Option<String> {
    let unit = crate::mesh::unit_name()?;
    let process = crate::platform::active_system_main_process(&unit)?;
    mesh_stale_issue(
        process,
        fs::metadata(MESH_CORE).ok().map(|meta| meta.ctime()),
    )
}

pub fn check_reconcile_with_xdg(
    home: &Path,
    xdg_state: &Path,
    xdg_data: &Path,
    bundles: &[String],
    data: Option<&ChezmoiData>,
) -> ReconcileCheck {
    let state_dir = xdg_state.join("dotfiles");

    let mut state_present = false;
    let mut domains: BTreeMap<String, ReconcileDomainSummary> = BTreeMap::new();
    let mut deferred_domains = Vec::new();
    let mut error_domains = Vec::new();
    let mut issues = Vec::new();

    match load_reconcile_ledger(&state_dir) {
        ReconcileLedger::Missing => {}
        ReconcileLedger::Corrupt(_) => {
            issues.push("setup state ledger unreadable (run `dotfiles sync`)".to_string());
        }
        ReconcileLedger::Loaded(loaded) => {
            state_present = true;
            domains = loaded;
            for (name, dom) in &domains {
                let (bucket, fallback) = match dom.status.as_str() {
                    "deferred" => (&mut deferred_domains, "pending"),
                    "error" => (&mut error_domains, "failed"),
                    _ => continue,
                };
                bucket.push(name.clone());
                let hint_suffix = dom
                    .retry_hint
                    .as_deref()
                    .filter(|h| !h.is_empty())
                    .map(|h| format!(" ({h})"))
                    .unwrap_or_default();
                let detail = if dom.summary.is_empty() {
                    fallback
                } else {
                    dom.summary.as_str()
                };
                let display_name = domain_display_name(name);
                issues.push(format!("{display_name}: {detail}{hint_suffix}"));
            }
        }
    }

    let has_desktop = bundles.iter().any(|b| b == "desktop");
    let has_agents = has_selected_coding_agents(bundles, data);
    let has_zotero_mcp = data.map_or(has_desktop, |d| {
        if d.bundles.is_empty() {
            has_desktop
        } else {
            d.effective_selection(d.active_target_name())
                .mise
                .contains("zotero-mcp-server")
        }
    });

    // Physical audit 1: packaged zotero-cli SKILL.md byte parity.
    let mut zotero_skill_stale = false;
    if has_zotero_mcp
        && has_agents
        && let Some(pkg_skill) = find_zotero_cli_packaged_skill(home, xdg_data)
    {
        let installed_skill = home.join(".agents/skills/zotero-cli/SKILL.md");
        let same = match (fs::read(&pkg_skill), fs::read(&installed_skill)) {
            (Ok(a), Ok(b)) => a == b,
            _ => false,
        };
        if !same {
            zotero_skill_stale = true;
            issues.push(
                "~/.agents/skills/zotero-cli/SKILL.md is out of sync with zotero-mcp-server (run `dotfiles sync`)"
                    .to_string(),
            );
        }
    }

    // Physical audit 2: live alma-server.service cgroup /proc/<pid>/exe vs current release.
    let mut alma_running_stale = false;
    let alma_enabled_host = data.is_some_and(|d| {
        d.active_target().is_ok_and(|m| m.alma())
    });
    if alma_enabled_host && let Some(msg) = check_opt_unit_running_stale(home, "alma-server.service", "alma-server") {
        alma_running_stale = true;
        issues.push(msg);
    }

    let mut mesh_running_stale = false;
    if bundles.iter().any(|bundle| bundle == "mesh") && !crate::infra::in_agent_jail()
        && let Some(msg) = check_mesh_running_stale()
    {
        mesh_running_stale = true;
        issues.push(msg);
    }

    // Physical audit 3: generalized ~/.local/opt/dotfiles/bin/* shadowing selected mise tools.
    let mut selected_mise_bins = BTreeSet::new();
    if let Some(d) = data {
        for id in d.effective_selection(d.active_target_name()).mise {
            let bin_name = d.mise.get(&id).and_then(|s| s.bin.as_deref()).unwrap_or(&id);
            selected_mise_bins.insert(bin_name.to_string());
        }
    }
    let mut shadowed_mise_bins = Vec::new();
    let fetch_bin_dir = home.join(".local/opt/dotfiles/bin");
    if let Ok(entries) = fs::read_dir(&fetch_bin_dir) {
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            if selected_mise_bins.contains(&name) && is_executable(&entry.path()) {
                shadowed_mise_bins.push(name);
            }
        }
    }
    shadowed_mise_bins.sort();
    for bin in &shadowed_mise_bins {
        if bin != "dotfiles" {
            issues.push(format!(
                "~/.local/opt/dotfiles/bin/{bin} shadows mise tool '{bin}' (run `dotfiles sync` or remove it)"
            ));
        }
    }

    let status = if !error_domains.is_empty() {
        "error"
    } else if !issues.is_empty() {
        "warn"
    } else {
        "ok"
    }
    .to_string();

    ReconcileCheck {
        status,
        state_present,
        deferred_domains,
        error_domains,
        alma_running_stale,
        mesh_running_stale,
        zotero_skill_stale,
        shadowed_mise_bins,
        domains,
        issues,
    }
}

fn resolve_system_target(root_prefix: Option<&Path>, dst: &str) -> PathBuf {
    match root_prefix {
        Some(prefix) => prefix.join(dst.trim_start_matches('/')),
        None => PathBuf::from(dst),
    }
}

const MESH_TEMPLATE: &str = "/etc/systemd/system/dotfiles-mesh@.service";

fn managed_file(path: &Path, mode: u32, root_prefix: Option<&Path>) -> Option<fs::Metadata> {
    path.symlink_metadata().ok().filter(|m| {
        m.is_file() && m.mode() & 0o7777 == mode && (root_prefix.is_some() || (m.uid() == 0 && m.gid() == 0))
    })
}

fn check_system(chezmoi: &ChezmoiCheck, data: Option<&ChezmoiData>) -> SystemCheck {
    check_system_with_root(chezmoi, data, None, false)
}

fn check_system_with_root(
    chezmoi: &ChezmoiCheck,
    data: Option<&ChezmoiData>,
    root_prefix: Option<&Path>,
    offline: bool,
) -> SystemCheck {
    check_system_with_probe(chezmoi, data, root_prefix, offline, run_probe)
}

fn check_system_with_probe(
    chezmoi: &ChezmoiCheck,
    data: Option<&ChezmoiData>,
    root_prefix: Option<&Path>,
    offline: bool,
    probe: impl Fn(&str, &[&str]) -> (i32, String, String),
) -> SystemCheck {
    let default_policy = SystemPolicy::default();
    let policy = data.map(|d| &d.system_policy).unwrap_or(&default_policy);
    let manifest_path = if policy.manifest_path.is_empty() {
        DEFAULT_SYSTEM_MANIFEST_PATH.to_string()
    } else {
        policy.manifest_path.clone()
    };

    let skip = |status: &str, reason: &str| SystemCheck {
        status: status.into(), skipped: true, skip_reason: Some(reason.into()),
        manifest_path: manifest_path.clone(), ..Default::default()
    };
    if !chezmoi.manage_system {
        return skip("ok", "personal ~ only (manageSystem=false)");
    }
    let current = match fs::read_to_string(&manifest_path) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(_) => return skip("warn", "system manifest unreadable"),
    };
    let parsed_manifest = parse_manifest(&current);
    let repo = root_prefix.map_or_else(overlay::repo, |root| root.join("private"));
    let state = match root_prefix.map_or_else(overlay::state, |root| overlay::probe(&root.join("overlay"), &repo)) {
        Ok(s) => s,
        Err(_) => return skip("error", "invalid overlay state"),
    };
    let private = state != State::Unattached || parsed_manifest.private || data.is_some_and(|d| d.overlay.attached);
    let frozen = || skip("warn", "frozen (private overlay system/ unavailable)");
    if offline || state == State::Offline || (private && state == State::Unattached) {
        return frozen();
    }
    let root = repo.join("system");
    if private && root.join("machines").symlink_metadata().is_ok() {
        return skip(
            "error",
            "legacy private system/machines/ detected; rename to system/hosts/",
        );
    }
    let mut merged = match system_sources(chezmoi, private.then_some(root.as_path())) {
        Ok(files) => files,
        Err(_) if private => return frozen(),
        Err(_) => return skip("error", "system source unavailable"),
    };

    let mut mesh_pending = false;
    let mut pending_enables = Vec::new();
    if chezmoi.bundles.iter().any(|b| b == "mesh") {
        if merged.contains_key(MESH_TEMPLATE) {
            if let Some(unit) = crate::mesh::unit_name() {
                let (rc, state, _) = probe("systemctl", &["is-enabled", &unit]);
                if rc != 0 || state.trim() != "enabled" {
                    pending_enables.push(unit);
                }
            } else {
                pending_enables.push("dotfiles-mesh@<user>.service".to_string());
            }
        }
        let home = root_prefix.map_or_else(home_dir, |root| root.join("home"));
        let core = home.join(".local/opt/dotfiles/easytier/current/easytier-core");
        match core.symlink_metadata() {
            Ok(m) if m.is_file() && m.mode() & 0o111 != 0 => {
                merged.insert(MESH_CORE.into(), (core, 0o755));
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => mesh_pending = true,
            _ => return skip("error", "invalid EasyTier executable"),
        }
    }
    let mut desired_set: BTreeSet<String> = merged.keys().cloned().collect();
    if mesh_pending && parsed_manifest.entries.iter().any(|p| p == MESH_CORE) {
        desired_set.insert(MESH_CORE.into());
    }
    let desired_paths: Vec<String> = desired_set.iter().cloned().collect();
    let mut source_read_errors = Vec::new();
    let expected_logind = match compute_logind_sha256(&merged) {
        Ok(digest) => Some(digest),
        Err(err) => {
            source_read_errors.push(err);
            None
        }
    };
    let expected_initramfs = match compute_initramfs_sha256(&merged) {
        Ok(digest) => Some(digest),
        Err(err) => {
            source_read_errors.push(err);
            None
        }
    };
    let expected_manifest = match (&expected_logind, &expected_initramfs) {
        (Some(logind), Some(initramfs)) => Some(format_expected_manifest_with_digests(
            &desired_paths,
            logind.as_deref(),
            initramfs.as_deref(),
            private,
        )),
        _ => None,
    };

    if private && !source_read_errors.is_empty() { return frozen(); }
    let manifest_needs_update = expected_manifest.as_ref().is_some_and(|exp| exp != &current)
        || !fs::metadata(&manifest_path).is_ok_and(|m| m.mode() & 0o777 == 0o644);
    let manifest_entries = parsed_manifest.entries;
    let cur_initramfs_sha = parsed_manifest.initramfs_sha256;

    let mut drifted_files = Vec::new();
    for (dst, (src, expected_mode)) in &merged {
        let dst_path = resolve_system_target(root_prefix, dst);
        if managed_file(&dst_path, *expected_mode, root_prefix).is_none() {
            drifted_files.push(dst.clone());
            continue;
        }
        let matches = match (fs::read(&dst_path), fs::read(src)) {
            (_, Err(_)) if private => return frozen(),
            (Ok(dst_bytes), Ok(src_bytes)) => dst_bytes == src_bytes,
            _ => false,
        };
        if !matches {
            drifted_files.push(dst.clone());
        }
    }
    if merged.contains_key("/usr/share/dotfiles/openconnect-keepalive.c")
        && !drifted_files
            .iter()
            .any(|p| p == "/usr/share/dotfiles/openconnect-keepalive.c")
    {
        let so_path =
            resolve_system_target(root_prefix, "/usr/lib/dotfiles/libopenconnect-keepalive.so");
        let src_path =
            resolve_system_target(root_prefix, "/usr/share/dotfiles/openconnect-keepalive.c");
        let so_stale = match (managed_file(&so_path, 0o644, root_prefix), src_path.symlink_metadata()) {
            (Some(so_m), Ok(src_m)) => match (so_m.modified(), src_m.modified()) {
                (Ok(so_t), Ok(src_t)) => so_t < src_t,
                _ => false,
            },
            _ => true,
        };
        if so_stale {
            drifted_files.push("/usr/lib/dotfiles/libopenconnect-keepalive.so".to_string());
        }
    }

    let selected_system_packages: Vec<_> = data
        .map(|d| d.effective_selection(d.active_target_name()).system_packages.into_iter().collect())
        .unwrap_or_default();

    let mut missing_packages = Vec::new();
    if let Some(d) = data {
        for pkg in &selected_system_packages {
            if let Some(spec) = d.system_packages.get(pkg) {
                let present = spec
                    .probe
                    .iter()
                    .any(|p| resolve_system_target(root_prefix, p).exists());
                if !present {
                    missing_packages.push(pkg.clone());
                }
            }
        }
    }

    let prune_files = plan_prune_paths(&desired_set, &manifest_entries, policy, |p| {
        let target = resolve_system_target(root_prefix, p);
        fs::symlink_metadata(&target).is_ok_and(|m| !m.is_dir())
    });
    let stale_sbin_files: Vec<String> = prune_files
        .iter()
        .filter(|p| p.starts_with("/usr/local/sbin/"))
        .cloned()
        .collect();
    let stale_system_files: Vec<String> = prune_files
        .iter()
        .filter(|p| !p.starts_with("/usr/local/sbin/"))
        .cloned()
        .collect();

    let initramfs_file_change = drifted_files
        .iter()
        .chain(prune_files.iter())
        .any(|p| path_triggers_initramfs(p));
    let initramfs_digest_mismatch = expected_initramfs
        .as_ref()
        .is_some_and(|exp| cur_initramfs_sha.as_deref() != exp.as_deref());
    let needs_initramfs = initramfs_file_change || initramfs_digest_mismatch;

    let mut issues = source_read_errors.clone();
    for unit in &pending_enables {
        issues.push(format!("persistent enablement pending for {unit} (run `dotfiles sync`)"));
    }
    if mesh_pending {
        issues.push("EasyTier binary pending (run `dotfiles sync` after fetch completes)".into());
    }
    if !drifted_files.is_empty() {
        issues.push(format!(
            "{} system/ file(s) differ from / (run `dotfiles sync`): {}",
            drifted_files.len(),
            drifted_files.join(", ")
        ));
    }
    if !missing_packages.is_empty() {
        issues.push(format!(
            "missing system_packages (run `dotfiles sync`): {}",
            missing_packages.join(", ")
        ));
    }
    if !stale_sbin_files.is_empty() {
        issues.push(format!(
            "superseded /usr/local/sbin file(s) remain (run `dotfiles sync` to remove): {}",
            stale_sbin_files.join(", ")
        ));
    }
    if !stale_system_files.is_empty() {
        issues.push(format!(
            "obsolete system file(s) remain under / (run `dotfiles sync` to remove): {}",
            stale_system_files.join(", ")
        ));
    }
    if manifest_needs_update {
        issues.push(format!(
            "managed system manifest needs update: {manifest_path} (run `dotfiles sync`)"
        ));
    }
    if needs_initramfs && !initramfs_file_change {
        issues.push("initramfs rebuild pending (run `dotfiles sync`)".to_string());
    }

    let status = if !source_read_errors.is_empty() {
        "error"
    } else if issues.is_empty() {
        "ok"
    } else {
        "warn"
    }
    .to_string();
    SystemCheck {
        status,
        skipped: false,
        skip_reason: None,
        managed_files: desired_paths.len(),
        drifted_files,
        pending_enables,
        selected_system_packages,
        missing_packages,
        stale_sbin_files,
        stale_system_files,
        prune_files,
        manifest_path,
        manifest_needs_update,
        needs_initramfs,
        issues,
    }
}

pub fn inspect_system_plan(data: &ChezmoiData, flags: &[&str], offline: bool) -> Result<SystemCheck, String> {
    let target = data.active_target().map_err(|e| e.to_string())?;
    let (src_rc, src_out, _) = run_probe("chezmoi", &[flags, &["source-path"]].concat());
    if src_rc != 0 || src_out.is_empty() { return Err("cannot resolve public source".into()); }
    let chezmoi = ChezmoiCheck {
        status: "ok".to_string(),
        detail: None,
        machine: Some(target.name.clone()),
        kind: Some(target.kind().to_string()),
        description: None,
        theme: None,
        bundles: target.bundles,
        manage_system: target.manage_system,
        source_path: Some(src_out),
        drifted_count: 0,
        drifted: Vec::new(),
        nested_chezmoidata: Vec::new(),
    };
    Ok(check_system_with_root(&chezmoi, Some(data), None, offline))
}

fn load_fast_chezmoi_bootstrap(home: &Path) -> (ChezmoiCheck, Option<ChezmoiData>) {
    let (source_path, data) = deployed_context(home);
    let target = data.active_target().ok();
    let target_name = target
        .as_ref()
        .map(|t| t.name.clone())
        .unwrap_or_else(|| data.active_target_name().to_string());
    let theme = data.theme.clone();
    let bundles = target.as_ref().map(|m| m.bundles.clone()).unwrap_or_default();
    let description = target.as_ref().map(|m| m.description.clone()).unwrap_or_default();
    let manage_system = target.as_ref().is_some_and(|m| m.manage_system);
    let kind = target.as_ref().map(|m| m.kind().to_string());

    let has_any = !target_name.is_empty()
        || !theme.is_empty()
        || data.has_targets()
        || !data.bundles.is_empty();
    let check = ChezmoiCheck {
        status: "loading".to_string(),
        detail: None,
        machine: (!target_name.is_empty()).then_some(target_name),
        kind,
        description: (!description.is_empty()).then_some(description),
        theme: (!theme.is_empty()).then_some(theme),
        bundles,
        manage_system,
        source_path,
        drifted_count: 0,
        drifted: Vec::new(),
        nested_chezmoidata: Vec::new(),
    };

    (check, has_any.then_some(data))
}

/// First paint uses rendered context; older installations fall back to chezmoi data.
pub fn build_bootstrap_snapshot() -> FullSnapshot {
    let home = home_dir();
    let (chezmoi, data) = load_fast_chezmoi_bootstrap(&home);
    let bundles = chezmoi.bundles.clone();
    let (secrets, policy) = check_secrets(&home, data.as_ref());
    let host = crate::host::collect_bootstrap_report_with_data(data.as_ref());
    let network = crate::network::collect_bootstrap_report(data.as_ref());
    let herdr = crate::herdr::collect_bootstrap_report(data.as_ref());

    let active_jail = if env::var("DOTFILES_AGENT_JAIL").as_deref() == Ok("1") {
        env::var("DOTFILES_AGENT_JAIL_BACKEND")
            .ok()
            .filter(|v| !v.is_empty())
            .or_else(|| Some("active".to_string()))
    } else {
        None
    };

    let toolchain = ToolchainCheck {
        status: "loading".to_string(),
        pixi: None,
        mise: None,
        selected_mise_tools: Vec::new(),
        missing_mise_shims: Vec::new(),
        pending_markers: Vec::new(),
        shadow_dotfiles_bin: None,
        issues: Vec::new(),
    };
    let shell_git = ShellGitCheck {
        status: "loading".to_string(),
        env_sh: false,
        git_xdg_config: false,
        git_diff_algorithm: None,
        git_diff_external: None,
        zoxide: None,
        network_route: None,
        issues: Vec::new(),
    };
    let agents = AgentsCheck {
        jail_overrides: crate::jail::overrides::summarize(&home),
        status: "loading".to_string(),
        agent_tools_selected: has_selected_coding_agents(&bundles, data.as_ref()),
        agent_notify: false,
        gh_agent_configured: false,
        agent_jail_backends: Vec::new(),
        active_jail,
        agents: BTreeMap::new(),
        issues: Vec::new(),
    };
    let system = SystemCheck {
        status: "loading".to_string(),
        skipped: !chezmoi.manage_system,
        skip_reason: None,
        managed_files: 0,
        drifted_files: Vec::new(),
        pending_enables: Vec::new(),
        selected_system_packages: Vec::new(),
        missing_packages: Vec::new(),
        stale_sbin_files: Vec::new(),
        stale_system_files: Vec::new(),
        prune_files: Vec::new(),
        manifest_path: DEFAULT_SYSTEM_MANIFEST_PATH.to_string(),
        manifest_needs_update: false,
        needs_initramfs: false,
        issues: Vec::new(),
    };

    let reconcile = ReconcileCheck {
        status: "loading".to_string(),
        ..Default::default()
    };

    let report = DoctorReport {
        status: "loading".to_string(),
        checks: DoctorChecks {
            chezmoi,
            reconcile,
            secrets,
            toolchain,
            shell_git,
            agents,
            system,
            wg: None,
            mesh: None,
            mesh_relay: None,
            herdr: None,
        },
    };

    FullSnapshot {
        data,
        policy,
        report,
        fetch_items: Vec::new(),
        host,
        network,
        herdr,
    }
}

pub fn build_snapshot() -> FullSnapshot {
    build_snapshot_inner(false)
}

pub fn build_doctor_snapshot() -> FullSnapshot {
    build_snapshot_inner(true)
}

fn finish_chezmoi_check(
    data_res: Result<ChezmoiData, String>,
    src_out_res: (i32, String, String),
    st_out_res: (i32, String, String),
) -> (ChezmoiCheck, Option<ChezmoiData>) {
    match data_res {
        Err(detail) => (
            ChezmoiCheck {
                status: "error".to_string(),
                detail: Some(detail),
                machine: None,
                kind: None,
                description: None,
                theme: None,
                bundles: Vec::new(),
                manage_system: false,
                source_path: None,
                drifted_count: 0,
                drifted: Vec::new(),
                nested_chezmoidata: Vec::new(),
            },
            None,
        ),
        Ok(data) => {
            let target_res = data.active_target();
            let target_err = target_res.as_ref().err().map(ToString::to_string);
            let target = target_res.ok();
            let target_name = target
                .as_ref()
                .map(|t| t.name.clone())
                .unwrap_or_else(|| data.active_target_name().to_string());
            let bundles = target.as_ref().map(|m| m.bundles.clone()).unwrap_or_default();
            let description = target.as_ref().map(|m| m.description.clone()).unwrap_or_default();
            let manage_system = target.as_ref().is_some_and(|m| m.manage_system);
            let kind = target.as_ref().map(|m| m.kind().to_string());

            let (src_rc, src_out, _) = src_out_res;
            let source_path = (src_rc == 0 && !src_out.is_empty()).then_some(src_out);
            let nested_chezmoidata = source_path
                .as_deref()
                .map(|p| find_nested_chezmoidata(Path::new(p)))
                .unwrap_or_default();
            let (st_rc, st_out, _) = st_out_res;
            let drifted: Vec<String> = if st_rc == 0 {
                st_out
                    .lines()
                    .map(str::trim)
                    .filter(|l| !l.is_empty())
                    .map(ToString::to_string)
                    .collect()
            } else {
                Vec::new()
            };
            let drifted_count = drifted.len();
            let (status, detail) = if let Some(err) = target_err {
                ("error".to_string(), Some(err))
            } else if !nested_chezmoidata.is_empty() {
                (
                    "error".to_string(),
                    Some(format!(
                        "nested .chezmoidata inside source tree ({}) — move worktrees beside repo",
                        nested_chezmoidata.join(", ")
                    )),
                )
            } else if drifted_count == 0 {
                ("ok".to_string(), None)
            } else {
                ("warn".to_string(), None)
            };

            let check = ChezmoiCheck {
                status,
                detail,
                machine: Some(if target_name.is_empty() {
                    "unknown".to_string()
                } else {
                    target_name
                }),
                kind,
                description: Some(description),
                theme: Some(if data.theme.is_empty() {
                    "unknown".to_string()
                } else {
                    data.theme.clone()
                }),
                bundles,
                manage_system,
                source_path,
                drifted_count,
                drifted: drifted.into_iter().take(20).collect(),
                nested_chezmoidata,
            };
            (check, Some(data))
        }
    }
}

fn build_snapshot_inner(for_doctor_cli: bool) -> FullSnapshot {
    let home = home_dir();

    // Inside agent-jail, never invoke live chezmoi commands; read sanitized deployed context.json.
    let (data_res, src_res, st_res, shell_git) = if crate::infra::in_agent_jail() {
        let (src, data) = deployed_context(&home);
        let data_res = if data.has_targets() {
            Ok(data)
        } else {
            Err("sanitized context.json unavailable inside agent-jail".to_string())
        };
        let src_res = match src {
            Some(p) => (0, p, String::new()),
            None => (1, String::new(), String::new()),
        };
        (data_res, src_res, (0, String::new(), String::new()), check_shell_and_git(&home))
    } else {
        // Phase 1: run independent chezmoi queries and shell/git probe concurrently.
        thread::scope(|scope| {
            let h_data = scope.spawn(load_chezmoi_data);
            let h_src = scope.spawn(|| {
                if which("chezmoi").is_some() {
                    run_probe("chezmoi", &["source-path"])
                } else {
                    (127, String::new(), String::new())
                }
            });
            let h_st = scope.spawn(|| {
                if which("chezmoi").is_some() {
                    run_probe("chezmoi", &["status", "--exclude", "externals"])
                } else {
                    (127, String::new(), String::new())
                }
            });
            let h_sg = scope.spawn(|| check_shell_and_git(&home));
            (
                h_data
                    .join()
                    .unwrap_or_else(|_| Err("chezmoi data thread panicked".to_string())),
                h_src.join().unwrap_or((127, String::new(), String::new())),
                h_st.join().unwrap_or((127, String::new(), String::new())),
                h_sg.join().unwrap_or_else(|_| check_shell_and_git(&home)),
            )
        })
    };

    let (mut chezmoi, mut data) = finish_chezmoi_check(data_res, src_res, st_res);
    if let Some(data) = &mut data {
        crate::infra::project_themes(&home, data);
        if !data.theme.is_empty() {
            chezmoi.theme = Some(data.theme.clone());
        }
    } else {
        chezmoi.theme = crate::theme::state::resolve_active_theme(&home, None);
    }
    let bundles = chezmoi.bundles.clone();
    let (machine_name, vpns, wg_enabled) = data
        .as_ref()
        .map(|d| {
            let (v, w) = d
                .active_target()
                .ok()
                .map(|m| (d.vpns_for(&m.name), m.wg))
                .unwrap_or_default();
            (d.active_target_name().to_string(), v, w)
        })
        .unwrap_or_default();

    // Phase 2: fan out all remaining checks across threads.
    // `dotfiles doctor` skips host controls, fetch catalog, and full SSH peer discovery.
    let (
        (secrets, policy),
        toolchain,
        fetch_items,
        reconcile,
        agents,
        system,
        host,
        network,
        wg,
        herdr_rep,
    ) = thread::scope(|scope| {
        let home_ref = &home;
        let bundles_ref = &bundles;
        let chezmoi_ref = &chezmoi;
        let data_ref = data.as_ref();
        let machine_ref = machine_name.as_str();
        let vpns_ref = &vpns;

        let h_sec_tc = scope.spawn(move || {
            let sec_pol = check_secrets(home_ref, data_ref);
            let tc = check_toolchain(home_ref, data_ref);
            let fetch = if for_doctor_cli {
                Vec::new()
            } else {
                load_fetch_items(home_ref, data_ref)
            };
            (sec_pol, tc, fetch)
        });
        let h_reconcile = scope.spawn(move || check_reconcile(home_ref, bundles_ref, data_ref));
        let h_agents = scope.spawn(move || check_agents(home_ref, bundles_ref, data_ref));
        let h_system = scope.spawn(move || check_system(chezmoi_ref, data_ref));
        let h_herdr = scope.spawn(move || crate::herdr::collect_report_from_data(data_ref, false));

        if for_doctor_cli {
            let h_wg = scope.spawn(move || {
                crate::wg::check_wg_doctor(machine_ref, wg_enabled, vpns_ref, true)
            });
            let host_data = crate::host::deployed_local_host_data(home_ref);
            let (sec_pol, tc, fetch) = h_sec_tc.join().expect("secrets/toolchain thread");
            let rec = h_reconcile.join().expect("reconcile thread");
            let ag = h_agents.join().expect("agents thread");
            let sys = h_system.join().expect("system thread");
            let wg_check = h_wg.join().ok().flatten();
            let herdr_rep = h_herdr.join().unwrap_or_default();
            (
                sec_pol,
                tc,
                fetch,
                rec,
                ag,
                sys,
                crate::host::collect_bootstrap_report_with_data(host_data.as_ref()),
                crate::network::NetworkReport::default(),
                wg_check,
                herdr_rep,
            )
        } else {
            let h_host = scope.spawn(move || {
                let host_data = crate::host::deployed_local_host_data(home_ref);
                crate::host::collect_report_with_data(host_data.as_ref())
            });
            let h_net = scope.spawn(move || {
                crate::network::collect_report_from_data(data_ref, false)
            });
            let (sec_pol, tc, fetch) = h_sec_tc.join().expect("secrets/toolchain thread");
            let rec = h_reconcile.join().expect("reconcile thread");
            let ag = h_agents.join().expect("agents thread");
            let sys = h_system.join().expect("system thread");
            let host_rep = h_host.join().expect("host thread");
            let net_rep = h_net.join().expect("network thread");
            let wg_check = net_rep.wg.as_ref().map(crate::wg::evaluate_wg_doctor);
            let herdr_rep = h_herdr.join().unwrap_or_default();
            (
                sec_pol,
                tc,
                fetch,
                rec,
                ag,
                sys,
                host_rep,
                net_rep,
                wg_check,
                herdr_rep,
            )
        }
    });

    let mesh = bundles.iter().any(|b| b == "mesh")
        .then(|| crate::mesh::evaluate_mesh_doctor(&home, network.mesh.as_ref()));
    let herdr_check = crate::herdr::evaluate_herdr_doctor(&herdr_rep);

    let mesh_relay = bundles.iter().any(|b| b == "mesh-relay").then(|| {
        check_mesh_relay(&home, crate::infra::in_agent_jail(), || {
            let unit = "dotfiles-mesh-relay.service";
            let (active, state) = crate::platform::user_unit_state(unit);
            let stale = if active { check_opt_unit_running_stale(&home, unit, "easytier") } else { None };
            (state, stale)
        })
    });
    let checks = DoctorChecks {
        chezmoi, reconcile, secrets, toolchain, shell_git, agents, system, wg,
        mesh, mesh_relay, herdr: herdr_check,
    };
    let statuses = checks.statuses();
    let overall = if statuses.contains(&"error") {
        "error"
    } else if statuses.contains(&"warn") {
        "warn"
    } else {
        "ok"
    }
    .to_string();

    let report = DoctorReport {
        status: overall,
        checks,
    };

    FullSnapshot {
        data,
        policy,
        report,
        fetch_items,
        host,
        network,
        herdr: herdr_rep,
    }
}

impl DoctorChecks {
    fn statuses(&self) -> Vec<&str> {
        let mut statuses = vec![
            self.chezmoi.status.as_str(), self.reconcile.status.as_str(),
            self.secrets.status.as_str(), self.toolchain.status.as_str(),
            self.shell_git.status.as_str(), self.agents.status.as_str(), self.system.status.as_str(),
        ];
        statuses.extend(self.wg.iter().map(|c| c.status.as_str()));
        statuses.extend(self.mesh.iter().map(|c| c.status.as_str()));
        statuses.extend(self.mesh_relay.iter().map(|c| c.status.as_str()));
        statuses.extend(self.herdr.iter().map(|c| c.status.as_str()));
        statuses
    }
}

pub fn warning_footer_hint(checks: &DoctorChecks) -> String {
    if checks.statuses().contains(&"error") {
        return "inspect findings above".to_string();
    }
    let has_upgrade_pending = checks
        .toolchain
        .pending_markers
        .iter()
        .any(|m| m == "upgrade-pending.json");
    let toolchain_only_upgrade_pending = has_upgrade_pending
        && checks.toolchain.missing_mise_shims.is_empty()
        && checks.toolchain.shadow_dotfiles_bin.is_none();
    let toolchain_sync_fixable = checks.toolchain.status == "warn"
        && !toolchain_only_upgrade_pending
        && (checks.toolchain.shadow_dotfiles_bin.is_none()
            || !checks.toolchain.missing_mise_shims.is_empty());

    let agents_sync_fixable = checks.agents.status == "warn"
        && checks.agents.issues.iter().any(|i| {
            !jail_issue(i)
                && !i.starts_with("gh-agent:")
                && !i.starts_with("pi: stale binary shadows mise")
        });
    let physical_setup_drift = checks.reconcile.alma_running_stale
        || checks.reconcile.zotero_skill_stale
        || checks
            .reconcile
            .shadowed_mise_bins
            .iter()
            .any(|b| b != "dotfiles");

    let sync_fixable = [
        checks.chezmoi.status.as_str(),
        checks.shell_git.status.as_str(),
        checks.system.status.as_str(),
    ]
    .contains(&"warn")
        || toolchain_sync_fixable
        || agents_sync_fixable
        || physical_setup_drift
        || checks
            .secrets
            .issues
            .iter()
            .any(|i| i.contains("dotfiles sync"))
        || checks.mesh_relay.as_ref().is_some_and(|m| m.issues.iter().any(|i| i.contains("dotfiles sync")))
        || checks.mesh.as_ref().is_some_and(|m| m.issues.iter().any(|i| i.contains("dotfiles sync")))
        || checks
            .wg
            .as_ref()
            .is_some_and(|w| w.issues.iter().any(|i| i.contains("dotfiles sync")))
        || checks
            .herdr
            .as_ref()
            .is_some_and(|h| h.issues.iter().any(|i| i.contains("dotfiles sync")));

    if sync_fixable {
        return "run `dotfiles sync`".to_string();
    }
    if checks.reconcile.mesh_running_stale {
        return "run `dotfiles network mesh restart`".to_string();
    }
    if has_upgrade_pending && checks.reconcile.status != "warn" {
        return "run `dotfiles upgrade --recover`".to_string();
    }
    if checks.reconcile.status == "warn" {
        if checks.reconcile.deferred_domains.len() == 1
            && let Some(dom) = checks
                .reconcile
                .domains
                .get(&checks.reconcile.deferred_domains[0])
            && let Some(hint) = dom
                .retry_hint
                .as_deref()
                .map(str::trim)
                .filter(|h| !h.is_empty() && !h.to_ascii_lowercase().contains("reconcil"))
        {
            return hint.to_string();
        }
        return "run `dotfiles sync`".to_string();
    }
    if has_upgrade_pending {
        return "run `dotfiles upgrade --recover`".to_string();
    }
    "inspect findings above".to_string()
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SetupDetailLine {
    pub severity: &'static str,
    pub text: String,
}

pub struct DomainLinesSummary<'a> {
    pub lines: Vec<SetupDetailLine>,
    pub failed_count: usize,
    pub pending_count: usize,
    pub rendered_keys: Vec<&'a str>,
}

pub fn format_setup_domain_lines<'a>(
    domains: &'a BTreeMap<String, ReconcileDomainSummary>,
) -> DomainLinesSummary<'a> {
    let mut lines = Vec::new();
    let mut failed_count = 0usize;
    let mut pending_count = 0usize;
    let mut rendered_keys = Vec::new();

    for (name, dom) in ordered_domain_entries(domains) {
        let state = project_domain_state(dom);
        let label = domain_display_name(name);
        let hint = dom
            .retry_hint
            .as_deref()
            .map(str::trim)
            .filter(|h| !h.is_empty())
            .map(|h| format!(" — {h}"))
            .unwrap_or_default();
        match state {
            SetupState::Failed | SetupState::Pending => {
                rendered_keys.push(name);
                let (severity, prefix, fallback) = if state == SetupState::Failed {
                    failed_count += 1;
                    ("error", "Failed", "failed")
                } else {
                    pending_count += 1;
                    ("warn", "Pending", "awaiting prerequisite")
                };
                let detail = if dom.summary.is_empty() {
                    fallback
                } else {
                    dom.summary.as_str()
                };
                lines.push(SetupDetailLine {
                    severity,
                    text: format!("{prefix} · {label}: {detail}{hint}"),
                });
                let (dom_issues, more) = unique_domain_issues(dom, 5);
                for iss in dom_issues {
                    lines.push(SetupDetailLine {
                        severity,
                        text: format!("  {iss}"),
                    });
                }
                if more > 0 {
                    lines.push(SetupDetailLine {
                        severity: "dim",
                        text: format!("  ... ({more} more)"),
                    });
                }
            }
            SetupState::Unsupported => {
                let detail = if dom.summary.is_empty() {
                    dom.reason.as_deref().unwrap_or("not supported on this host")
                } else {
                    dom.summary.as_str()
                };
                lines.push(SetupDetailLine {
                    severity: "dim",
                    text: format!("Unsupported · {label}: {detail}"),
                });
            }
            SetupState::Ready | SetupState::NotSelected => {}
        }
    }

    DomainLinesSummary {
        lines,
        failed_count,
        pending_count,
        rendered_keys,
    }
}

fn collect_setup_detail_lines(rec: &ReconcileCheck) -> Vec<SetupDetailLine> {
    let summary = format_setup_domain_lines(&rec.domains);
    let mut out = summary.lines;
    let fallback_sev = match rec.status.as_str() {
        "error" => "error",
        "warn" => "warn",
        _ => "dim",
    };
    for issue in &rec.issues {
        if summary.rendered_keys.iter().any(|k| {
            issue.starts_with(&format!("{k}: "))
                || issue.starts_with(&format!("{}: ", domain_display_name(k)))
        }) {
            continue;
        }
        out.push(SetupDetailLine {
            severity: fallback_sev,
            text: issue.clone(),
        });
    }
    out
}

pub fn print_doctor_pretty(report: &DoctorReport) {
    let u = crate::ui::Ui::stdout();
    let sep = u.sep();
    let cz = &report.checks.chezmoi;

    u.print_header(
        "dotfiles doctor",
        cz.machine.as_deref(),
        cz.theme.as_deref(),
    );
    if cz.machine.is_some() {
        let mut meta = Vec::new();
        if !cz.bundles.is_empty() {
            meta.push(cz.bundles.join(" · "));
        }
        if let Some(desc) = cz.description.as_deref()
            && !desc.is_empty()
        {
            meta.push(desc.to_string());
        }
        if !meta.is_empty() {
            u.print_submeta(&meta.join("  —  "));
        }
    }
    println!();

    // chezmoi
    let cz_summary = if let Some(detail) = &cz.detail {
        u.red(detail)
    } else if cz.drifted_count == 0 {
        u.dim("clean")
    } else {
        u.yellow(&format!("{} drifted/pending target(s)", cz.drifted_count))
    };
    u.print_status_row(&cz.status, "chezmoi", &cz_summary);
    for item in cz.drifted.iter().take(5) {
        u.print_detail("warn", item);
    }
    if cz.drifted.len() > 5 {
        u.print_detail("dim", &format!("... ({} more)", cz.drifted.len() - 5));
    }

    // setup (runtime domain status & live audits)
    let rec = &report.checks.reconcile;
    let mut ready_count = 0usize;
    let mut pending_count = 0usize;
    let mut failed_count = 0usize;
    let mut unsupported_count = 0usize;
    for dom in rec.domains.values() {
        match project_domain_state(dom) {
            SetupState::Ready => ready_count += 1,
            SetupState::Pending => pending_count += 1,
            SetupState::Failed => failed_count += 1,
            SetupState::Unsupported => unsupported_count += 1,
            SetupState::NotSelected => {}
        }
    }
    let rec_summary = if rec.status == "ok" {
        if !rec.state_present {
            u.dim("not recorded yet")
        } else if !rec.domains.is_empty() {
            let mut parts = Vec::new();
            if ready_count > 0 {
                parts.push(format!("{ready_count} ready"));
            }
            if unsupported_count > 0 {
                parts.push(format!("{unsupported_count} unsupported"));
            }
            if parts.is_empty() {
                u.dim("clean")
            } else {
                u.dim(&parts.join(&sep))
            }
        } else {
            u.dim("clean")
        }
    } else {
        let mut parts = Vec::new();
        if failed_count > 0 {
            parts.push(u.red(&format!("{failed_count} failed")));
        } else if !rec.error_domains.is_empty() {
            parts.push(u.red(&format!("{} failed", rec.error_domains.len())));
        }
        if pending_count > 0 {
            parts.push(u.yellow(&format!("{pending_count} pending")));
        } else if !rec.deferred_domains.is_empty() {
            parts.push(u.yellow(&format!("{} pending", rec.deferred_domains.len())));
        }
        if ready_count > 0 {
            parts.push(u.dim(&format!("{ready_count} ready")));
        }
        if unsupported_count > 0 {
            parts.push(u.dim(&format!("{unsupported_count} unsupported")));
        }
        if rec.alma_running_stale {
            parts.push(u.yellow("alma stale"));
        }
        if rec.mesh_running_stale {
            parts.push(u.yellow("mesh stale"));
        }
        if rec.zotero_skill_stale {
            parts.push(u.yellow("zotero-cli skill stale"));
        }
        let non_df_shadows: Vec<&String> = rec
            .shadowed_mise_bins
            .iter()
            .filter(|b| b.as_str() != "dotfiles")
            .collect();
        if !non_df_shadows.is_empty() {
            parts.push(u.yellow(&format!("{} shadowed bin(s)", non_df_shadows.len())));
        }
        if parts.is_empty() {
            u.yellow(&format!("{} issue(s)", rec.issues.len()))
        } else {
            parts.join(&sep)
        }
    };
    u.print_status_row(&rec.status, "setup", &rec_summary);
    for detail in collect_setup_detail_lines(rec) {
        u.print_detail(detail.severity, &detail.text);
    }

    // secrets
    let sec = &report.checks.secrets;
    let age_part = if sec.age_identity_present {
        let mode = sec
            .age_identity_mode
            .as_deref()
            .map(crate::ui::clean_mode)
            .unwrap_or("-");
        format!("{} {}", u.dim("age"), mode)
    } else {
        format!("{} {}", u.dim("age"), u.dim("absent"))
    };
    let policy_part = if sec.policy_json_valid {
        format!("{} {}", u.dim("policy"), "valid")
    } else {
        format!("{} {}", u.dim("policy"), u.yellow("see below"))
    };
    u.print_status_row(
        &sec.status,
        "secrets",
        &format!("{age_part}{sep}{policy_part}"),
    );
    for issue in &sec.issues {
        u.print_detail(&sec.status, issue);
    }

    // toolchain
    let tc = &report.checks.toolchain;
    let mut tc_parts = vec![format!(
        "{} {}",
        tc.selected_mise_tools.len(),
        u.dim("mise tools")
    )];
    if !tc.missing_mise_shims.is_empty() {
        tc_parts.push(u.yellow(&format!("{} missing", tc.missing_mise_shims.len())));
    }
    if !tc.pending_markers.is_empty() {
        tc_parts.push(u.yellow("Pending · run dotfiles upgrade --recover"));
    }
    u.print_status_row(&tc.status, "toolchain", &tc_parts.join(&sep));
    for issue in &tc.issues {
        u.print_detail(&tc.status, issue);
    }

    // shell & git
    let sg = &report.checks.shell_git;
    let mut sg_parts = vec![format!(
        "{} {}",
        u.dim("diff"),
        sg.git_diff_algorithm.as_deref().unwrap_or("?")
    )];
    if let Some(route) = &sg.network_route {
        sg_parts.push(format!("{} {}", u.dim("route"), route));
    }
    u.print_status_row(&sg.status, "shell & git", &sg_parts.join(&sep));
    for issue in &sg.issues {
        u.print_detail(&sg.status, issue);
    }

    // agents
    let ag = &report.checks.agents;
    let installed: Vec<&str> = ["claude", "codex", "agy", "pi"]
        .into_iter()
        .filter(|name| ag.agents.get(*name).and_then(|a| a.binary.as_ref()).is_some())
        .collect();
    let inst_str = if installed.is_empty() {
        u.dim("none")
    } else {
        installed.join(", ")
    };
    let mut jail_str = if ag.agent_jail_backends.is_empty() {
        u.dim("none")
    } else {
        ag.agent_jail_backends.join(", ")
    };
    if let Some(active) = &ag.active_jail {
        jail_str.push_str(&format!(" {}", u.cyan(&format!("({active} active)"))));
    }
    let gh_str = if ag.gh_agent_configured {
        format!("{} {}", u.dim("gh-agent"), u.green("ok"))
    } else if ag.agent_tools_selected {
        format!("{} {}", u.dim("gh-agent"), u.yellow("unset"))
    } else {
        format!("{} {}", u.dim("gh-agent"), u.dim("unset"))
    };
    u.print_status_row(
        &ag.status,
        "agents",
        &format!("{inst_str}{sep}{gh_str}{sep}{} {jail_str}", u.dim("jail")),
    );
    if ag.jail_overrides.status != "strict" {
        u.print_detail(
            &ag.status,
            &format!("Jail defaults: {}", ag.jail_overrides.label()),
        );
    }
    for issue in &ag.issues {
        u.print_detail(&ag.status, issue);
    }

    // system
    let sys = &report.checks.system;
    let sys_summary = if sys.skipped {
        u.dim(&format!(
            "{} (skipped)",
            sys.skip_reason.as_deref().unwrap_or("unmanaged")
        ))
    } else {
        let files_part = if sys.drifted_files.is_empty() {
            format!("{} {}", sys.managed_files, u.dim("files"))
        } else {
            format!(
                "{} {} {}",
                sys.managed_files,
                u.dim("files"),
                u.yellow(&format!("({} drifted)", sys.drifted_files.len()))
            )
        };
        let pkgs_part = if sys.missing_packages.is_empty() {
            format!("{} {}", sys.selected_system_packages.len(), u.dim("pkgs"))
        } else {
            format!(
                "{} {} {}",
                sys.selected_system_packages.len(),
                u.dim("pkgs"),
                u.yellow(&format!("({} missing)", sys.missing_packages.len()))
            )
        };
        let mut parts = vec![files_part, pkgs_part];
        if !sys.pending_enables.is_empty() {
            parts.push(u.yellow(&format!("{} enable pending", sys.pending_enables.len())));
        }
        if !sys.prune_files.is_empty() {
            parts.push(u.yellow(&format!("{} obsolete", sys.prune_files.len())));
        }
        if sys.needs_initramfs {
            parts.push(u.yellow("initramfs pending"));
        }
        parts.join(&sep)
    };
    u.print_status_row(&sys.status, "system", &sys_summary);
    for issue in &sys.issues {
        u.print_detail(&sys.status, issue);
    }

    // wireguard
    if let Some(mesh) = &report.checks.mesh {
        let parts = [
            mesh.state.clone(), format!("intent {}", mesh.intent),
            format!("mesh0 {}", if mesh.interface { "present" } else { "absent" }),
            format!("SSH {}", if mesh.ssh { "mesh" } else { "fallback" }),
            format!("{} peers", mesh.peers),
        ];
        u.print_status_row(&mesh.status, "mesh", &parts.join(&sep));
        for issue in &mesh.issues {
            u.print_detail(&mesh.status, issue);
        }
    }
    if let Some(relay) = &report.checks.mesh_relay {
        u.print_status_row(&relay.status, "mesh-relay", &relay.state);
        for issue in &relay.issues {
            u.print_detail(&relay.status, issue);
        }
    }
    if let Some(wg) = &report.checks.wg {
        let mut wg_parts = vec![match wg.state.as_str() {
            "on" => u.green("on"),
            "standby" => u.cyan("standby"),
            "uninitialized" => u.dim("uninitialized"),
            "warn" => u.yellow("warn"),
            _ => u.dim(&wg.state),
        }];
        if let Some(role) = &wg.role {
            wg_parts.push(u.dim(role));
        }
        if let Some(route) = &wg.route {
            wg_parts.push(u.dim(route));
        }
        if let Some(ms) = wg.rtt_ms {
            wg_parts.push(u.green(&format!("{ms} ms")));
        }
        if let Some(linger) = &wg.linger {
            wg_parts.push(format!("{} {linger}", u.dim("linger")));
        }
        u.print_status_row(&wg.status, "wireguard", &wg_parts.join(&sep));
        for issue in &wg.issues {
            u.print_detail(&wg.status, issue);
        }
    }

    // herdr
    if let Some(hc) = &report.checks.herdr {
        let mut h_parts = Vec::new();
        h_parts.push(if hc.installed && hc.local_bin_symlink_ok {
            u.green("bin ok")
        } else if !hc.installed {
            u.yellow("missing")
        } else {
            u.yellow("symlink missing")
        });
        h_parts.push(if hc.plugin_ok {
            u.green("plugin ok")
        } else {
            u.yellow("plugin drift")
        });
        if hc.declared_count > 0 || hc.saved_count > 0 {
            let fed = if hc.missing_declared.is_empty() {
                format!("{}/{} enabled", hc.enabled_count, hc.saved_count)
            } else {
                format!(
                    "{} saved, {} missing",
                    hc.saved_count,
                    hc.missing_declared.len()
                )
            };
            h_parts.push(if hc.missing_declared.is_empty() {
                u.dim(&fed)
            } else {
                u.yellow(&fed)
            });
        } else if hc.available_count == 0 {
            h_parts.push(u.dim("no peers declared"));
        }
        if hc.available_count > 0 {
            h_parts.push(u.dim(&format!("{} available", hc.available_count)));
        }
        u.print_status_row(&hc.status, "herdr", &h_parts.join(&sep));
        for issue in &hc.issues {
            u.print_detail(&hc.status, issue);
        }
    }

    if report.status != "ok" {
        let statuses = report.checks.statuses();
        let errors = statuses.iter().filter(|&&s| s == "error").count();
        let warns = statuses.iter().filter(|&&s| s == "warn").count();
        let mut counts = Vec::new();
        if errors > 0 {
            counts.push(format!("{errors} error{}", if errors == 1 { "" } else { "s" }));
        }
        if warns > 0 {
            counts.push(format!("{warns} warning{}", if warns == 1 { "" } else { "s" }));
        }
        println!();
        let summary = counts.join(&sep);
        let hint = warning_footer_hint(&report.checks);
        if errors > 0 {
            println!(
                "  {} {}  {}",
                u.red(u.glyphs.err),
                u.bold_red(&summary),
                u.dim(&hint)
            );
        } else {
            println!(
                "  {} {}  {}",
                u.yellow(u.glyphs.warn),
                u.bold_yellow(&summary),
                u.dim(&hint)
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{find_nested_chezmoidata, load_fetch_items, warning_footer_hint};
    use crate::model::{
        AgentsCheck, ChezmoiCheck, ChezmoiData, DoctorChecks, ReconcileCheck,
        SecretsCheck, ShellGitCheck, SystemCheck, ToolchainCheck, Trust, WgDoctorCheck,
    };
    use std::collections::BTreeMap;
    use std::fs;

    fn clean_checks() -> DoctorChecks {
        DoctorChecks {
            chezmoi: ChezmoiCheck {
                status: "ok".to_string(),
                detail: None,
                machine: Some("host-b".to_string()),
                kind: Some("host".to_string()),
                description: None,
                theme: Some("rose-pine-moon".to_string()),
                bundles: vec![],
                manage_system: true,
                source_path: None,
                drifted_count: 0,
                drifted: vec![],
                nested_chezmoidata: vec![],
            },
            reconcile: ReconcileCheck {
                status: "ok".to_string(),
                ..Default::default()
            },
            secrets: SecretsCheck {
                status: "ok".to_string(),
                age_identity_present: true,
                age_identity_mode: Some("0o600".to_string()),
                loose_ssh_keys: vec![],
                policy_json_valid: true,
                issues: vec![],
            },
            toolchain: ToolchainCheck {
                status: "ok".to_string(),
                pixi: None,
                mise: None,
                selected_mise_tools: vec![],
                missing_mise_shims: vec![],
                pending_markers: vec![],
                shadow_dotfiles_bin: None,
                issues: vec![],
            },
            shell_git: ShellGitCheck {
                status: "ok".to_string(),
                env_sh: true,
                git_xdg_config: true,
                git_diff_algorithm: Some("histogram".to_string()),
                git_diff_external: None,
                zoxide: None,
                network_route: None,
                issues: vec![],
            },
            agents: AgentsCheck {
                jail_overrides: crate::model::JailOverridesSummary {
                    path: String::new(),
                    status: "strict".into(),
                    error: None,
                    overrides: Default::default(),
                    active_relaxations: vec![],
                },
                status: "ok".to_string(),
                agent_tools_selected: true,
                agent_notify: true,
                gh_agent_configured: false,
                agent_jail_backends: vec![],
                active_jail: None,
                agents: BTreeMap::new(),
                issues: vec![],
            },
            system: SystemCheck {
                status: "ok".to_string(),
                skipped: false,
                skip_reason: None,
                managed_files: 0,
                drifted_files: vec![],
                pending_enables: vec![],
                selected_system_packages: vec![],
                missing_packages: vec![],
                stale_sbin_files: vec![],
                stale_system_files: vec![],
                prune_files: vec![],
                manifest_path: String::new(),
                manifest_needs_update: false,
                needs_initramfs: false,
                issues: vec![],
            },
            wg: None,
            mesh: None,
            mesh_relay: None,
            herdr: None,
        }
    }

    #[test]
    fn mesh_relay_doctor_checks_payload_permissions_and_live_state_outside_jail() {
        use std::os::unix::fs::{PermissionsExt, symlink};
        let home = std::env::temp_dir().join(format!("dotfiles-relay-check-{}", std::process::id()));
        let bin = home.join(".local/opt/dotfiles/easytier/current/easytier-core");
        let dir = home.join(".config/dotfiles/mesh-relay");
        let config = dir.join("relay.toml");
        fs::create_dir_all(bin.parent().unwrap()).unwrap();
        fs::create_dir_all(&dir).unwrap();
        for path in [&home, &home.join(".config"), &home.join(".config/dotfiles"), &dir] {
            fs::set_permissions(path, fs::Permissions::from_mode(0o700)).unwrap();
        }
        let check = || super::check_mesh_relay(&home, false, || ("active".into(), None));
        let mut checks = clean_checks();
        checks.mesh_relay = Some(check());
        assert!(checks.statuses().contains(&"warn"));
        assert!(warning_footer_hint(&checks).contains("dotfiles sync"));
        fs::write(&bin, "").unwrap();
        fs::set_permissions(&bin, fs::Permissions::from_mode(0o700)).unwrap();
        fs::write(&config, "").unwrap();
        fs::set_permissions(&config, fs::Permissions::from_mode(0o600)).unwrap();
        assert_eq!(check().status, "ok");
        assert_eq!(super::check_mesh_relay(&home, false, || ("inactive".into(), None)).status, "warn");
        assert_eq!(super::check_mesh_relay(&home, false, || ("active".into(), Some("stale".into()))).status, "warn");
        for (path, mode, restore) in [(&config, 0o644, 0o600), (&dir, 0o755, 0o700), (&home, 0o775, 0o700)] {
            fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
            assert!(!check().config);
            assert!(!crate::mesh::check_mesh_secret_permissions(&home, false).is_empty());
            fs::set_permissions(path, fs::Permissions::from_mode(restore)).unwrap();
        }
        fs::remove_file(&config).unwrap();
        symlink(&bin, config).unwrap();
        assert_eq!(check().status, "warn");
        assert!(crate::mesh::check_mesh_secret_permissions(&home, true).is_empty());
        let jailed = super::check_mesh_relay(&home, true, || panic!("systemd probe in jail"));
        assert_eq!(jailed.state, "masked");
        assert_eq!(jailed.status, "ok");
        fs::remove_dir_all(home).unwrap();
    }

    #[test]
    fn personal_mesh_manifest_requires_personal_trust() {
        use std::os::unix::fs::PermissionsExt;
        let home =
            std::env::temp_dir().join(format!("dotfiles-secret-check-{}", std::process::id()));
        let path = home.join(".local/share/dotfiles/personal/mesh/manifest.toml");
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::set_permissions(path.parent().unwrap(), fs::Permissions::from_mode(0o700)).unwrap();
        fs::write(&path, "").unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
        for trust in ["public", "shared", "personal"] {
            let data: ChezmoiData = serde_json::from_value(serde_json::json!({
                "host":"first","hosts":{"first":{"trust":trust,"bundles":[]}}
            }))
            .unwrap();
            let (check, _) = super::check_secrets(&home, Some(&data));
            assert_eq!(
                check
                    .issues
                    .iter()
                    .any(|s| s.contains("unauthorized personal mesh")),
                trust != "personal"
            );
            if trust != "personal" {
                assert_eq!(check.status, "error");
            }
        }
        fs::remove_dir_all(home).unwrap();
    }

    #[test]
    fn mesh_system_main_pid_staleness_needs_explicit_restart() {
        let core = super::MESH_CORE;
        assert!(super::mesh_stale_issue((42, None, None), Some(500)).is_none());
        assert!(super::mesh_stale_issue((42, None, Some(100)), None).is_none());
        assert!(super::mesh_stale_issue((42, None, Some(100)), Some(99)).is_none());
        assert!(super::mesh_stale_issue((42, None, Some(100)), Some(101)).is_none());
        assert!(super::mesh_stale_issue((42, None, Some(100)), Some(102)).is_some());
        assert!(super::mesh_stale_issue((42, Some(core.into()), Some(100)), Some(500)).is_none());
        for exe in [
            format!("{core} (deleted)"),
            "/opt/example/old-core".to_string(),
        ] {
            let issue = super::mesh_stale_issue((42, Some(exe.into()), None), None).unwrap();
            assert!(issue.contains("dotfiles network mesh restart"));
        }
        let mut checks = clean_checks();
        assert!(serde_json::to_value(&checks).unwrap().get("mesh").is_none());
        checks.reconcile.mesh_running_stale = true;
        checks.reconcile.status = "warn".into();
        assert_eq!(
            warning_footer_hint(&checks),
            "run `dotfiles network mesh restart`"
        );
    }

    #[test]
    fn warning_footer_hint_distinguishes_runtime_wg_warnings_from_sync_drift() {
        let mut runtime_only = clean_checks();
        runtime_only.wg = Some(WgDoctorCheck {
            status: "warn".to_string(),
            state: "warn".to_string(),
            role: Some("initiator".to_string()),
            route: Some("vpn0".to_string()),
            hub_reachable: Some(false),
            linger: None,
            rtt_ms: None,
            issues: vec![
                "hub campus endpoint unreachable over vpn0 (tunnel may be stalled — run `dotfiles network vpn on`, or `dotfiles network vpn off` if off-campus)"
                    .to_string(),
            ],
        });
        assert_eq!(warning_footer_hint(&runtime_only), "inspect findings above");

        let mut wg_missing_unit = clean_checks();
        wg_missing_unit.wg = Some(WgDoctorCheck {
            status: "warn".to_string(),
            state: "warn".to_string(),
            role: Some("initiator".to_string()),
            route: None,
            hub_reachable: None,
            linger: None,
            rtt_ms: None,
            issues: vec!["~/.config/systemd/user/wg.service missing (run `dotfiles sync`)".to_string()],
        });
        assert_eq!(
            warning_footer_hint(&wg_missing_unit),
            "run `dotfiles sync`"
        );

        let mut chezmoi_drift = clean_checks();
        chezmoi_drift.chezmoi.status = "warn".to_string();
        assert_eq!(
            warning_footer_hint(&chezmoi_drift),
            "run `dotfiles sync`"
        );

        let mut herdr_missing_peer = clean_checks();
        herdr_missing_peer.herdr = Some(crate::model::HerdrDoctorCheck {
            status: "warn".to_string(),
            installed: true,
            local_bin_symlink_ok: true,
            plugin_ok: true,
            declared_count: 1,
            available_count: 0,
            saved_count: 0,
            enabled_count: 0,
            missing_declared: vec!["mesh-hub".to_string()],
            issues: vec!["missing declared Herdr machine(s): mesh-hub (run `dotfiles network herdr sync`)".to_string()],
        });
        assert_eq!(
            warning_footer_hint(&herdr_missing_peer),
            "inspect findings above"
        );

        let mut herdr_missing_symlink = clean_checks();
        herdr_missing_symlink.herdr = Some(crate::model::HerdrDoctorCheck {
            status: "warn".to_string(),
            installed: true,
            local_bin_symlink_ok: false,
            plugin_ok: true,
            declared_count: 0,
            available_count: 0,
            saved_count: 0,
            enabled_count: 0,
            missing_declared: vec![],
            issues: vec!["~/.local/bin/herdr symlink missing or broken (run `dotfiles sync`)".to_string()],
        });
        assert_eq!(
            warning_footer_hint(&herdr_missing_symlink),
            "run `dotfiles sync`"
        );

        let mut gh_agent_only = clean_checks();
        gh_agent_only.agents.status = "warn".to_string();
        gh_agent_only.agents.issues = vec![
            "gh-agent: unset (~/.config/gh-agent/hosts.yml missing) — run `umask 077 ...`"
                .to_string(),
        ];
        assert_eq!(warning_footer_hint(&gh_agent_only), "inspect findings above");

        let mut agents_missing_hook = clean_checks();
        agents_missing_hook.agents.status = "warn".to_string();
        agents_missing_hook.agents.issues =
            vec!["pi: notification hook/extension missing".to_string()];
        assert_eq!(
            warning_footer_hint(&agents_missing_hook),
            "run `dotfiles sync`"
        );

        // Pending upgrade marker alone points straight to `dotfiles upgrade --recover`.
        let mut upgrade_pending_only = clean_checks();
        upgrade_pending_only.toolchain.status = "warn".to_string();
        upgrade_pending_only.toolchain.pending_markers = vec!["upgrade-pending.json".to_string()];
        assert_eq!(
            warning_footer_hint(&upgrade_pending_only),
            "run `dotfiles upgrade --recover`"
        );

        // Single deferred domain with concrete retry_hint surfaces that hint directly.
        let mut single_deferred = clean_checks();
        single_deferred.reconcile.status = "warn".to_string();
        single_deferred.reconcile.deferred_domains = vec!["secrets".to_string()];
        single_deferred.reconcile.domains.insert(
            "secrets".to_string(),
            crate::model::ReconcileDomainSummary {
                status: "deferred".to_string(),
                summary: "Bitwarden vault locked".to_string(),
                reason: Some("vault_locked".to_string()),
                retry_hint: Some("rbw unlock && dotfiles sync".to_string()),
                issues: vec![],
            },
        );
        let hint = warning_footer_hint(&single_deferred);
        assert_eq!(hint, "rbw unlock && dotfiles sync");
        assert!(!hint.to_ascii_lowercase().contains("reconcil"));

        // Generic setup warning never emits internal `reconcile` jargon.
        let mut generic_setup_warn = clean_checks();
        generic_setup_warn.reconcile.status = "warn".to_string();
        let generic_hint = warning_footer_hint(&generic_setup_warn);
        assert_eq!(generic_hint, "run `dotfiles sync`");
        assert!(!generic_hint.to_ascii_lowercase().contains("reconcil"));
    }

    #[test]
    fn project_domain_state_covers_all_five_states_and_display_names() {
        use crate::model::{
            ReconcileDomainSummary, SetupState, domain_display_name, project_domain_state,
        };

        let mk = |status: &str, reason: Option<&str>| ReconcileDomainSummary {
            status: status.to_string(),
            summary: String::new(),
            reason: reason.map(str::to_string),
            retry_hint: None,
            issues: vec![],
        };

        assert_eq!(project_domain_state(&mk("ok", None)), SetupState::Ready);
        assert_eq!(project_domain_state(&mk("ok", Some("not_selected"))), SetupState::NotSelected);
        assert_eq!(project_domain_state(&mk("deferred", Some("vault_locked"))), SetupState::Pending);
        assert_eq!(project_domain_state(&mk("skipped", Some("not_selected"))), SetupState::NotSelected);
        assert_eq!(project_domain_state(&mk("skipped", Some("rootless"))), SetupState::Unsupported);
        assert_eq!(project_domain_state(&mk("skipped", None)), SetupState::Unsupported);
        assert_eq!(project_domain_state(&mk("error", Some("failed"))), SetupState::Failed);
        assert_eq!(project_domain_state(&mk("unknown", None)), SetupState::Pending);

        assert_eq!(SetupState::Ready.label(), "Ready");
        assert_eq!(SetupState::Pending.label(), "Pending");
        assert_eq!(SetupState::NotSelected.label(), "Not selected");
        assert_eq!(SetupState::Unsupported.label(), "Unsupported");
        assert_eq!(SetupState::Failed.label(), "Failed");

        assert_eq!(domain_display_name("secrets"), "Secrets");
        assert_eq!(domain_display_name("system"), "System (/)");
        assert_eq!(domain_display_name("toolchain"), "Tools");
        assert_eq!(domain_display_name("skills"), "Agent skills");
        assert_eq!(domain_display_name("integrations"), "App integrations");
        assert_eq!(domain_display_name("user-services"), "User services");
        assert_eq!(domain_display_name("companion:demo"), "Companion (demo)");
        assert_eq!(
            domain_display_name("companion:example-net"),
            "Companion (example-net)"
        );
    }

    #[test]
    fn build_bootstrap_snapshot_uses_loading_not_pending() {
        let snap = super::build_bootstrap_snapshot();
        assert_eq!(snap.report.status, "loading");
        assert_eq!(snap.report.checks.chezmoi.status, "loading");
        assert_eq!(snap.report.checks.reconcile.status, "loading");
        assert_eq!(snap.report.checks.toolchain.status, "loading");
        assert_eq!(snap.report.checks.shell_git.status, "loading");
        assert_eq!(snap.report.checks.agents.status, "loading");
        assert_eq!(snap.report.checks.system.status, "loading");
        assert_ne!(snap.report.checks.reconcile.status, "pending");
    }

    #[test]
    fn doctor_setup_details_surface_deduplicated_domain_issues_and_cap_overflow() {
        use crate::model::{ReconcileCheck, ReconcileDomainSummary};

        let mut rec = ReconcileCheck {
            status: "error".to_string(),
            state_present: true,
            error_domains: vec!["toolchain".to_string()],
            deferred_domains: vec!["integrations".to_string()],
            issues: vec![
                "toolchain: 1 toolchain error(s)".to_string(),
                "~/.local/opt/dotfiles/bin/agy shadows mise tool 'agy' (run `dotfiles sync` or remove it)"
                    .to_string(),
            ],
            ..Default::default()
        };
        rec.domains.insert(
            "toolchain".to_string(),
            ReconcileDomainSummary {
                status: "error".to_string(),
                summary: "1 toolchain error(s)".to_string(),
                reason: Some("toolchain_sync_failed".to_string()),
                retry_hint: Some("run `dotfiles sync`".to_string()),
                issues: vec![
                    "1 toolchain error(s)".to_string(),
                    "mise reshim failed: permission denied".to_string(),
                    "mise reshim failed: permission denied".to_string(),
                ],
            },
        );
        rec.domains.insert(
            "integrations".to_string(),
            ReconcileDomainSummary {
                status: "deferred".to_string(),
                summary: "zotero deferred".to_string(),
                reason: Some("zotero_locked".to_string()),
                retry_hint: Some("Close Zotero and run `dotfiles sync`".to_string()),
                issues: (1..=7).map(|i| format!("detail item {i}")).collect(),
            },
        );

        let lines = super::collect_setup_detail_lines(&rec);
        assert!(
            lines
                .iter()
                .any(|l| l.severity == "error" && l.text.contains("Failed · Tools: 1 toolchain error(s)")),
            "{lines:?}"
        );
        assert_eq!(
            lines
                .iter()
                .filter(|l| l.text.contains("mise reshim failed: permission denied"))
                .count(),
            1,
            "failed domain issue must be shown once: {lines:?}"
        );
        assert_eq!(
            lines
                .iter()
                .filter(|l| l.text.contains("1 toolchain error(s)"))
                .count(),
            1,
            "summary-identical issue must be deduplicated: {lines:?}"
        );
        assert!(
            lines
                .iter()
                .any(|l| l.severity == "warn" && l.text.contains("detail item 5"))
                && lines
                    .iter()
                    .any(|l| l.severity == "dim" && l.text.contains("... (2 more)")),
            "long domain issues should cap at 5 with overflow line: {lines:?}"
        );
        assert!(
            lines
                .iter()
                .any(|l| l.text.contains("shadows mise tool 'agy'")),
            "physical audit issue must remain visible: {lines:?}"
        );
    }

    #[test]
    fn audit_gh_agent_checks_presence_permissions_and_token_prefix() {
        use std::os::unix::fs::PermissionsExt;

        let base = std::env::temp_dir().join(format!("dotfiles-gh-agent-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(&base).unwrap();
        let hosts = base.join("hosts.yml");

        // 1. Missing file -> unconfigured + setup command.
        let missing = super::audit_gh_agent(&hosts);
        assert!(!missing.configured);
        assert!(missing
            .issues
            .iter()
            .any(|i| i.contains("gh auth login --insecure-storage")));

        // 2. Keyring-only file without oauth_token -> unconfigured + reminder.
        fs::write(&hosts, "github.com:\n  user: agent-bot\n").unwrap();
        fs::set_permissions(&hosts, fs::Permissions::from_mode(0o600)).unwrap();
        let keyring_only = super::audit_gh_agent(&hosts);
        assert!(!keyring_only.configured);
        assert!(keyring_only
            .issues
            .iter()
            .any(|i| i.contains("no plaintext token")));

        // 3. Valid Fine-Grained PAT with 0600 -> clean.
        let pat_val = format!("{}_synthetic_local_placeholder", "github_pat");
        fs::write(
            &hosts,
            format!("github.com:\n  user: agent-bot\n  oauth_token: {pat_val}\n"),
        )
        .unwrap();
        fs::set_permissions(&hosts, fs::Permissions::from_mode(0o600)).unwrap();
        let clean = super::audit_gh_agent(&hosts);
        assert!(clean.configured);
        assert!(clean.issues.is_empty(), "{:?}", clean.issues);

        // 4. Loose permissions (0644) -> chmod 600 warning.
        fs::set_permissions(&hosts, fs::Permissions::from_mode(0o644)).unwrap();
        let loose = super::audit_gh_agent(&hosts);
        assert!(loose.configured);
        assert!(loose.issues.iter().any(|i| i.contains("mode 0644")));

        // 5. Broad personal OAuth token (gho_) -> Fine-Grained PAT warning.
        let oauth_val = format!("{}_synthetic_local_placeholder", "gho");
        fs::write(
            &hosts,
            format!("github.com:\n  user: agent-bot\n  oauth_token: {oauth_val}\n"),
        )
        .unwrap();
        fs::set_permissions(&hosts, fs::Permissions::from_mode(0o600)).unwrap();
        let broad = super::audit_gh_agent(&hosts);
        assert!(broad.configured);
        assert!(broad
            .issues
            .iter()
            .any(|i| i.contains("broad personal OAuth token")));

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn nested_chezmoidata_detects_nested_worktree_and_ignores_root_and_git() {
        let base = std::env::temp_dir().join(format!(
            "dotfiles-nested-chezmoidata-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(base.join(".chezmoidata")).unwrap();
        fs::create_dir_all(base.join(".git/worktrees/.chezmoidata")).unwrap();
        fs::create_dir_all(base.join(".worktrees/old/.chezmoidata")).unwrap();

        let found = find_nested_chezmoidata(&base);
        let _ = fs::remove_dir_all(&base);
        assert_eq!(found, vec![".worktrees/old/.chezmoidata".to_string()]);
    }

    #[test]
    fn load_fetch_items_selects_alma_server_on_alma_enabled_hosts() {
        let mut data = ChezmoiData {
            host: "host-a".to_string(),
            ..ChezmoiData::default()
        };
        data.bundles.insert(
            "alma".to_string(),
            crate::model::BundleSpec {
                downloads: vec!["alma-server".to_string()],
                ..Default::default()
            },
        );
        data.hosts.insert(
            "host-a".to_string(),
            crate::model::HostSpec {
                bundles: Some(vec!["alma".to_string()]),
                trust: Some(Trust::Personal),
                manage_system: Some(true),
                ..Default::default()
            },
        );
        data.hosts.insert(
            "edge-node".to_string(),
            crate::model::HostSpec {
                bundles: Some(vec![]),
                ..Default::default()
            },
        );
        data.downloads.insert(
            "alma-server".to_string(),
            crate::model::DownloadSpec {
                github: Some("yetone/alma-releases".to_string()),
                ..crate::model::DownloadSpec::default()
            },
        );
        let tmp = std::env::temp_dir();
        let ws_items = load_fetch_items(&tmp, Some(&data));
        let alma_ws = ws_items
            .iter()
            .find(|i| i.id == "alma-server")
            .expect("alma-server fetch item");
        assert!(alma_ws.selected);

        data.host = "edge-node".to_string();
        let edge_node_items = load_fetch_items(&tmp, Some(&data));
        let alma_edge_node = edge_node_items
            .iter()
            .find(|i| i.id == "alma-server")
            .expect("alma-server fetch item");
        assert!(!alma_edge_node.selected);
    }

    #[test]
    fn sha256_and_logind_manifest_match_chezmoi_template_format() {
        assert_eq!(
            super::sha256_hex(b""),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        assert_eq!(
            super::sha256_hex(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );

        let lid_bytes = b"[Login]\nHandleLidSwitch=ignore\n";
        let digest = super::compute_logind_manifest_sha256(&[(
            "/etc/systemd/logind.conf.d/10-dotfiles-lid.conf",
            lid_bytes.as_slice(),
        )])
        .expect("logind digest");
        let expected_digest = super::sha256_hex(
            format!(
                "/etc/systemd/logind.conf.d/10-dotfiles-lid.conf={}",
                super::sha256_hex(lid_bytes)
            )
            .as_bytes(),
        );
        assert_eq!(digest, expected_digest);

        let manifest = super::format_expected_manifest_with_logind(
            &["/etc/systemd/logind.conf.d/10-dotfiles-lid.conf".to_string()],
            Some(&digest),
        );
        assert!(manifest.contains(&format!("# logind-sha256: {digest}\n")));
        assert_eq!(
            super::parse_manifest_entries(&manifest),
            vec!["/etc/systemd/logind.conf.d/10-dotfiles-lid.conf".to_string()]
        );
        assert!(!super::format_expected_manifest(&["/etc/foo".to_string()]).contains("logind-sha256"));
    }

    #[test]
    fn format_expected_manifest_with_digests_and_initramfs_sha_match_contract() {
        assert!(super::path_triggers_initramfs("/etc/udev/rules.d/99-test.rules"));
        assert!(super::path_triggers_initramfs("/etc/modprobe.d/nvidia-pm.conf"));
        assert!(super::path_triggers_initramfs("/etc/initramfs-tools/conf.d/resume"));
        assert!(super::path_triggers_initramfs("/etc/dracut.conf.d/custom.conf"));
        assert!(!super::path_triggers_initramfs("/etc/systemd/logind.conf.d/10-lid.conf"));

        let desired = vec![
            "/etc/initramfs-tools/conf.d/resume".to_string(),
            "/etc/modprobe.d/nvidia-pm.conf".to_string(),
            "/etc/systemd/logind.conf.d/10-lid.conf".to_string(),
        ];
        let with_both = super::format_expected_manifest_with_digests(
            &desired,
            Some("aaa111"),
            Some("bbb222"), true,
        );
        assert_eq!(
            with_both,
            concat!(
                "# Managed by dotfiles (chezmoi system/)\n",
                "# system-roots: public,private\n",
                "# logind-sha256: aaa111\n",
                "# initramfs-sha256: bbb222\n",
                "/etc/initramfs-tools/conf.d/resume\n",
                "/etc/modprobe.d/nvidia-pm.conf\n",
                "/etc/systemd/logind.conf.d/10-lid.conf\n",
            )
        );
        let parsed = super::parse_manifest(&with_both);
        assert_eq!(parsed.logind_sha256.as_deref(), Some("aaa111"));
        assert_eq!(parsed.initramfs_sha256.as_deref(), Some("bbb222"));
        assert_eq!(parsed.entries, desired);

        // Empty digest strings must be omitted identically to None.
        let empty_digests = super::format_expected_manifest_with_digests(
            &["/etc/foo".to_string()],
            Some(""),
            Some(""), false,
        );
        assert_eq!(
            empty_digests,
            "# Managed by dotfiles (chezmoi system/)\n# system-roots: public\n/etc/foo\n"
        );

        let initramfs_only = super::format_expected_manifest_with_digests(
            &["/etc/modprobe.d/nvidia-pm.conf".to_string()],
            None,
            Some("ccc333"), false,
        );
        assert_eq!(
            initramfs_only,
            concat!(
                "# Managed by dotfiles (chezmoi system/)\n",
                "# system-roots: public\n",
                "# initramfs-sha256: ccc333\n",
                "/etc/modprobe.d/nvidia-pm.conf\n",
            )
        );

        // Verify compute_initramfs_sha256 sorts by dst and joins with "," before hashing.
        let base = std::env::temp_dir().join(format!(
            "dotfiles-initramfs-sha-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(&base).unwrap();
        let f_modprobe = base.join("nvidia.conf");
        let f_initramfs = base.join("resume");
        let f_other = base.join("sysctl.conf");
        fs::write(&f_modprobe, b"options nvidia NVreg=1\n").unwrap();
        fs::write(&f_initramfs, b"RESUME=none\n").unwrap();
        fs::write(&f_other, b"vm.swappiness=10\n").unwrap();

        let mut merged = BTreeMap::new();
        merged.insert("/etc/modprobe.d/nvidia.conf".to_string(), (f_modprobe, 0o644));
        merged.insert(
            "/etc/initramfs-tools/conf.d/resume".to_string(),
            (f_initramfs, 0o644),
        );
        merged.insert("/etc/sysctl.d/99-swap.conf".to_string(), (f_other, 0o644));

        let expected = super::sha256_hex(
            format!(
                "/etc/initramfs-tools/conf.d/resume={},/etc/modprobe.d/nvidia.conf={}",
                super::sha256_hex(b"RESUME=none\n"),
                super::sha256_hex(b"options nvidia NVreg=1\n"),
            )
            .as_bytes(),
        );
        assert_eq!(
            super::compute_initramfs_sha256(&merged)
                .expect("compute initramfs digest")
                .as_deref(),
            Some(expected.as_str())
        );
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn compute_manifest_digests_propagate_source_read_errors() {
        let base = std::env::temp_dir().join(format!(
            "dotfiles-digest-read-err-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(&base).unwrap();

        let good_initramfs = base.join("good-initramfs.conf");
        let missing_initramfs = base.join("missing-initramfs.conf");
        fs::write(&good_initramfs, b"options nvidia NVreg=1\n").unwrap();

        let mut merged_initramfs = BTreeMap::new();
        merged_initramfs.insert(
            "/etc/modprobe.d/01-good.conf".to_string(),
            (good_initramfs, 0o644),
        );
        merged_initramfs.insert(
            "/etc/modprobe.d/02-missing.conf".to_string(),
            (missing_initramfs, 0o644),
        );
        let initramfs_err = super::compute_initramfs_sha256(&merged_initramfs)
            .expect_err("missing initramfs source file must return Err, not partial hash");
        assert!(initramfs_err.contains("/etc/modprobe.d/02-missing.conf"), "{initramfs_err}");

        let good_logind = base.join("good-logind.conf");
        let missing_logind = base.join("missing-logind.conf");
        fs::write(&good_logind, b"[Login]\nHandleLidSwitch=ignore\n").unwrap();

        let mut merged_logind = BTreeMap::new();
        merged_logind.insert(
            "/etc/systemd/logind.conf.d/10-good.conf".to_string(),
            (good_logind, 0o644),
        );
        merged_logind.insert(
            "/etc/systemd/logind.conf.d/20-missing.conf".to_string(),
            (missing_logind, 0o644),
        );
        let logind_err = super::compute_logind_sha256(&merged_logind)
            .expect_err("missing logind source file must return Err, not partial hash");
        assert!(
            logind_err.contains("/etc/systemd/logind.conf.d/20-missing.conf"),
            "{logind_err}"
        );

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn walk_system_root_skips_symlinks_for_manifest_parity() {
        use std::os::unix::fs::{PermissionsExt, symlink};

        let base = std::env::temp_dir().join(format!(
            "dotfiles-walk-symlinks-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&base);
        let src_root = base.join("src");
        let fake_root = base.join("root");
        let manifest_path = base.join("managed-system-files");
        let outside_file = base.join("outside.conf");
        let outside_dir = base.join("outside-dir");
        fs::create_dir_all(&outside_dir).unwrap();
        fs::write(&outside_file, "options secret=1\n").unwrap();
        fs::write(outside_dir.join("99-linked.conf"), "options linked=1\n").unwrap();

        let real_rel = "etc/modprobe.d/nvidia-pm.conf";
        let real_body = "options nvidia NVreg_DynamicPowerManagement=0x02\n";
        let real_src = src_root.join("system/host-b").join(real_rel);
        fs::create_dir_all(real_src.parent().unwrap()).unwrap();
        fs::write(&real_src, real_body).unwrap();
        fs::set_permissions(&real_src, fs::Permissions::from_mode(0o644)).unwrap();

        // Plant a valid file symlink, a dangling symlink, and a directory symlink inside system/.
        symlink(&outside_file, src_root.join("system/host-b/etc/modprobe.d/zz-link.conf")).unwrap();
        symlink(
            base.join("does-not-exist"),
            src_root.join("system/host-b/etc/modprobe.d/zz-dangling.conf"),
        )
        .unwrap();
        symlink(&outside_dir, src_root.join("system/host-b/etc/dracut.conf.d")).unwrap();

        // Walk must collect ONLY the real file, matching Python system.py skipping symlinks.
        let mut walked = BTreeMap::new();
        super::walk_system_root(
            &src_root.join("system/host-b"),
            &src_root.join("system/host-b"),
            &mut walked,
        ).unwrap();
        let keys: Vec<&String> = walked.keys().collect();
        assert_eq!(keys, vec!["/etc/modprobe.d/nvidia-pm.conf"]);

        // Deploy the real file + matching manifest and confirm check_system reports clean ok.
        let real_dst = fake_root.join(real_rel);
        fs::create_dir_all(real_dst.parent().unwrap()).unwrap();
        fs::write(&real_dst, real_body).unwrap();
        fs::set_permissions(&real_dst, fs::Permissions::from_mode(0o644)).unwrap();

        let expected_sha = super::compute_initramfs_sha256(&walked)
            .expect("compute digest")
            .expect("initramfs sha");
        let manifest = super::format_expected_manifest_with_digests(
            &["/etc/modprobe.d/nvidia-pm.conf".to_string()],
            None,
            Some(&expected_sha), false,
        );
        fs::write(&manifest_path, manifest).unwrap();
        fs::set_permissions(&manifest_path, fs::Permissions::from_mode(0o644)).unwrap();

        let mut data = ChezmoiData::default();
        data.system_policy.manifest_path = manifest_path.to_string_lossy().into_owned();
        let chezmoi = ChezmoiCheck {
            status: "ok".to_string(),
            detail: None,
            machine: Some("host-b".to_string()),
            kind: Some("host".to_string()),
            description: None,
            theme: None,
            bundles: vec!["core".to_string(), "host-b".to_string()],
            manage_system: true,
            source_path: Some(src_root.to_string_lossy().into_owned()),
            drifted_count: 0,
            drifted: vec![],
            nested_chezmoidata: vec![],
        };
        let res = super::check_system_with_root(&chezmoi, Some(&data), Some(&fake_root), false);
        assert_eq!(res.status, "ok", "{res:?}");
        assert_eq!(res.managed_files, 1);
        assert!(res.drifted_files.is_empty());
        assert!(!res.manifest_needs_update);
        assert!(!res.needs_initramfs);

        let private = fake_root.join("private/system");
        let plan = || super::check_system_with_root(&chezmoi, Some(&data), Some(&fake_root), false);
        for path in ["bundles/core", "bundles/host-b", "hosts/host-b"] {
            let file = private.join(path).join(real_rel);
            fs::create_dir_all(file.parent().unwrap()).unwrap();
            fs::write(&file, path).unwrap();
            let merged = super::system_sources(&chezmoi, Some(&private)).unwrap();
            assert_eq!(merged["/etc/modprobe.d/nvidia-pm.conf"].0, file);
        }
        let manifest = super::format_expected_manifest_with_digests(&["/etc/modprobe.d/nvidia-pm.conf".into()], None, None, true);
        fs::write(&manifest_path, manifest).unwrap();
        assert!(!plan().skipped);
        // P0-2: legacy private system/machines/ directory must fail closed with zero prune planning.
        fs::create_dir_all(private.join("machines/host-b/etc")).unwrap();
        let legacy_res = plan();
        assert!(legacy_res.skipped && legacy_res.status == "error" && legacy_res.prune_files.is_empty());
        assert!(
            legacy_res.skip_reason.as_deref().is_some_and(|r| r.contains("system/machines/")),
            "{legacy_res:?}"
        );
        fs::remove_dir_all(private.join("machines")).unwrap();
        let assert_frozen = || {
            let res = plan();
            assert!(res.skipped && !res.has_pending_changes() && res.prune_files.is_empty());
            assert_eq!(res.status, "warn");
            assert_eq!(res.skip_reason.as_deref(), Some("frozen (private overlay system/ unavailable)"));
        };
        fs::set_permissions(private.join("bundles/core").join(real_rel), fs::Permissions::from_mode(0o000)).unwrap();
        assert_frozen();
        fs::rename(&private, fake_root.join("offline")).unwrap();
        assert_frozen();
        fs::remove_dir(fake_root.join("private")).unwrap();
        assert_frozen();
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn mesh_core_follows_bundle_not_host_name() {
        use std::os::unix::fs::PermissionsExt;
        let base = std::env::temp_dir().join(format!("dotfiles-mesh-system-{}", std::process::id()));
        let src = base.join("src");
        fs::create_dir_all(src.join("system/mesh/etc")).unwrap();
        fs::write(src.join("system/mesh/etc/example"), "example").unwrap();
        let mut chezmoi = clean_checks().chezmoi;
        chezmoi.machine = Some("mesh".into());
        chezmoi.source_path = Some(src.display().to_string());
        assert!(super::system_sources(&chezmoi, None).unwrap().is_empty());
        chezmoi.bundles.push("mesh".into());
        let mut data = ChezmoiData::default();
        data.system_policy.manifest_path = base.join("manifest").display().to_string();
        let core = base.join("home/.local/opt/dotfiles/easytier/current/easytier-core");
        let installed = base.join(super::MESH_CORE.trim_start_matches('/'));
        for file in [&core, &installed] {
            fs::create_dir_all(file.parent().unwrap()).unwrap();
            fs::write(file, "binary").unwrap();
            fs::set_permissions(file, fs::Permissions::from_mode(0o755)).unwrap();
        }
        let check = || super::check_system_with_root(&chezmoi, Some(&data), Some(&base), false);
        assert_eq!(check().drifted_files, ["/etc/example"]);
        fs::write(&core, "upgrade").unwrap();
        assert_eq!(check().drifted_files, ["/etc/example", super::MESH_CORE]);
        fs::remove_file(core).unwrap();
        assert!(check().issues.iter().any(|i| i.contains("EasyTier binary pending")));
        fs::remove_dir_all(base).unwrap();
    }

    #[test]
    fn mesh_enable_drift_alone_requires_system_sync() {
        use std::os::unix::fs::{PermissionsExt, symlink};
        let base = std::env::temp_dir().join(format!("dotfiles-mesh-enable-{}", std::process::id()));
        let src = base.join("src");
        let rel = super::MESH_TEMPLATE.trim_start_matches('/');
        let unit = base.join(rel);
        let source = src.join("system/mesh").join(rel);
        for file in [&unit, &source] {
            fs::create_dir_all(file.parent().unwrap()).unwrap();
            fs::write(file, "[Install]").unwrap();
            fs::set_permissions(file, fs::Permissions::from_mode(0o644)).unwrap();
        }
        let mut chezmoi = clean_checks().chezmoi;
        chezmoi.bundles.push("mesh".into());
        chezmoi.source_path = Some(src.display().to_string());
        let mut data = ChezmoiData::default();
        let manifest = base.join("manifest");
        data.system_policy.manifest_path = manifest.display().to_string();
        for executable in [
            base.join("home/.local/opt/dotfiles/easytier/current/easytier-core"),
            base.join(super::MESH_CORE.trim_start_matches('/')),
        ] {
            fs::create_dir_all(executable.parent().unwrap()).unwrap();
            fs::write(&executable, "binary").unwrap();
            fs::set_permissions(executable, fs::Permissions::from_mode(0o755)).unwrap();
        }
        let paths = [super::MESH_TEMPLATE.to_string(), super::MESH_CORE.to_string()];
        fs::write(&manifest, super::format_expected_manifest_with_digests(&paths, None, None, false)).unwrap();
        fs::set_permissions(&manifest, fs::Permissions::from_mode(0o644)).unwrap();
        let unit_name = crate::mesh::unit_name().unwrap();
        let instance = unit_name.as_str();
        let check = |rc, state: &str| {
            super::check_system_with_probe(&chezmoi, Some(&data), Some(&base), false, |cmd, args| {
                assert_eq!(cmd, "systemctl");
                assert_eq!(args, ["is-enabled", instance]);
                (rc, state.into(), String::new())
            })
        };
        let clean = check(0, "enabled");
        assert_eq!(clean.status, "ok", "{clean:?}");
        assert!(!clean.has_pending_changes());
        for (rc, state) in [(0, "enabled-runtime"), (0, "static"), (1, "disabled"), (1, "enabled"), (0, "")] {
            let report = check(rc, state);
            assert!(report.drifted_files.is_empty() && !report.manifest_needs_update);
            assert_eq!(report.status, "warn");
            assert_eq!(report.pending_enables, [instance]);
            assert!(report.has_pending_changes());
        }
        fs::remove_file(&unit).unwrap();
        symlink(source, &unit).unwrap();
        assert_eq!(check(0, "enabled").drifted_files, [super::MESH_TEMPLATE]);
        fs::remove_dir_all(base).unwrap();
    }

    #[test]
    fn check_system_detects_missing_or_stale_keepalive_library() {
        use std::os::unix::fs::PermissionsExt;

        let base = std::env::temp_dir().join(format!("dotfiles-keepalive-{}", std::process::id()));
        let src = base.join("src");
        let root = base.join("root");
        let rel = "usr/share/dotfiles/openconnect-keepalive.c";
        let library = "/usr/lib/dotfiles/libopenconnect-keepalive.so";
        let so = root.join(&library[1..]);
        for file in [src.join("system/demo").join(rel), root.join(rel)] {
            fs::create_dir_all(file.parent().unwrap()).unwrap();
            fs::write(&file, "int demo(void) { return 1; }\n").unwrap();
            fs::set_permissions(&file, fs::Permissions::from_mode(0o644)).unwrap();
        }
        let mut data = ChezmoiData::default();
        data.system_policy.manifest_path = base.join("manifest").display().to_string();
        let mut chezmoi = clean_checks().chezmoi;
        chezmoi.machine = Some("demo".into());
        chezmoi.bundles = vec!["demo".into()];
        chezmoi.source_path = Some(src.display().to_string());
        let drift = || {
            super::check_system_with_root(&chezmoi, Some(&data), Some(&root), false).drifted_files
        };
        assert_eq!(drift(), [library]);
        fs::create_dir_all(so.parent().unwrap()).unwrap();
        let file = fs::File::create(so).unwrap();
        file.set_permissions(fs::Permissions::from_mode(0o644)).unwrap();
        assert!(drift().is_empty());
        file.set_modified(std::time::SystemTime::UNIX_EPOCH).unwrap();
        assert_eq!(drift(), [library]);
        fs::remove_dir_all(base).unwrap();
    }

    #[test]
    fn check_system_detects_pending_initramfs_when_files_match() {
        use std::os::unix::fs::PermissionsExt;

        let base = std::env::temp_dir().join(format!(
            "dotfiles-initramfs-pending-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&base);
        let src_root = base.join("src");
        let fake_root = base.join("root");
        let manifest_path = base.join("managed-system-files");

        let modprobe_rel = "etc/modprobe.d/nvidia-pm.conf";
        let initramfs_rel = "etc/initramfs-tools/conf.d/resume";
        for (rel, body) in [
            (modprobe_rel, "options nvidia NVreg_DynamicPowerManagement=0x02\n"),
            (initramfs_rel, "RESUME=none\n"),
        ] {
            let src_file = src_root.join("system/host-b").join(rel);
            fs::create_dir_all(src_file.parent().unwrap()).unwrap();
            fs::write(&src_file, body).unwrap();
            fs::set_permissions(&src_file, fs::Permissions::from_mode(0o644)).unwrap();

            let dst_file = fake_root.join(rel);
            fs::create_dir_all(dst_file.parent().unwrap()).unwrap();
            fs::write(&dst_file, body).unwrap();
            fs::set_permissions(&dst_file, fs::Permissions::from_mode(0o644)).unwrap();
        }

        let desired = vec![
            format!("/{initramfs_rel}"),
            format!("/{modprobe_rel}"),
        ];
        let mut merged = BTreeMap::new();
        merged.insert(
            format!("/{initramfs_rel}"),
            (src_root.join("system/host-b").join(initramfs_rel), 0o644),
        );
        merged.insert(
            format!("/{modprobe_rel}"),
            (src_root.join("system/host-b").join(modprobe_rel), 0o644),
        );
        let expected_sha = super::compute_initramfs_sha256(&merged)
            .expect("compute initramfs digest")
            .expect("initramfs digest");

        let mut data = ChezmoiData::default();
        data.system_policy.manifest_path = manifest_path.to_string_lossy().into_owned();
        let chezmoi = ChezmoiCheck {
            status: "ok".to_string(),
            detail: None,
            machine: Some("host-b".to_string()),
            kind: Some("host".to_string()),
            description: None,
            theme: None,
            bundles: vec!["core".to_string(), "host-b".to_string()],
            manage_system: true,
            source_path: Some(src_root.to_string_lossy().into_owned()),
            drifted_count: 0,
            drifted: vec![],
            nested_chezmoidata: vec![],
        };

        // 1. Exact matching manifest -> clean, no initramfs rebuild needed.
        let clean_manifest = super::format_expected_manifest_with_digests(
            &desired,
            None,
            Some(&expected_sha), false,
        );
        fs::write(&manifest_path, &clean_manifest).unwrap();
        fs::set_permissions(&manifest_path, fs::Permissions::from_mode(0o644)).unwrap();
        let ok_res = super::check_system_with_root(&chezmoi, Some(&data), Some(&fake_root), false);
        assert_eq!(ok_res.status, "ok", "{ok_res:?}");
        assert!(ok_res.drifted_files.is_empty());
        assert!(ok_res.prune_files.is_empty());
        assert!(!ok_res.manifest_needs_update);
        assert!(!ok_res.needs_initramfs);
        assert!(ok_res.issues.is_empty());

        // 2. Pending marker (`# initramfs-sha256: pending`) while files match -> pending initramfs reported.
        let pending_manifest =
            super::format_expected_manifest_with_digests(&desired, None, Some("pending"), false);
        fs::write(&manifest_path, &pending_manifest).unwrap();
        let pending_res = super::check_system_with_root(&chezmoi, Some(&data), Some(&fake_root), false);
        assert_eq!(pending_res.status, "warn", "{pending_res:?}");
        assert!(pending_res.drifted_files.is_empty());
        assert!(pending_res.prune_files.is_empty());
        assert!(pending_res.manifest_needs_update);
        assert!(pending_res.needs_initramfs);
        assert!(pending_res.has_pending_changes());
        assert!(
            pending_res
                .issues
                .iter()
                .any(|i| i.contains("initramfs rebuild pending")),
            "{:?}",
            pending_res.issues
        );

        // 3. Stale hash while files match -> pending initramfs reported.
        let stale_manifest =
            super::format_expected_manifest_with_digests(&desired, None, Some("deadbeef"), false);
        fs::write(&manifest_path, &stale_manifest).unwrap();
        let stale_res = super::check_system_with_root(&chezmoi, Some(&data), Some(&fake_root), false);
        assert_eq!(stale_res.status, "warn", "{stale_res:?}");
        assert!(stale_res.drifted_files.is_empty());
        assert!(stale_res.needs_initramfs);
        assert!(
            stale_res
                .issues
                .iter()
                .any(|i| i.contains("initramfs rebuild pending")),
            "{:?}",
            stale_res.issues
        );

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn companion_domain_renders_cleanly_in_doctor_setup_and_footer() {
        let base = std::env::temp_dir().join(format!(
            "dotfiles-doctor-companion-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&base);
        let xdg_state = base.join(".local/state");
        let xdg_data = base.join(".local/share");
        let state_file = xdg_state.join("dotfiles/reconcile-state.json");
        fs::create_dir_all(state_file.parent().unwrap()).unwrap();
        fs::write(
            &state_file,
            r#"{
              "schema_version": 1,
              "domains": {
                "toolchain": {"status": "ok", "summary": "up to date"},
                "companion:example-net": {
                  "status": "deferred",
                  "summary": "companion 'example-net' not installed",
                  "reason": "companion_not_installed",
                  "retry_hint": "Install companion 'example-net' and run `dotfiles sync`"
                }
              }
            }"#,
        )
        .unwrap();

        let rec = super::check_reconcile_with_xdg(&base, &xdg_state, &xdg_data, &[], None);
        assert_eq!(rec.status, "warn", "{rec:?}");
        assert_eq!(rec.deferred_domains, vec!["companion:example-net".to_string()]);

        let lines = super::collect_setup_detail_lines(&rec);
        assert_eq!(lines.len(), 1, "raw fallback issue must be deduplicated: {lines:?}");
        assert_eq!(lines[0].severity, "warn");
        assert_eq!(
            lines[0].text,
            "Pending · Companion (example-net): companion 'example-net' not installed — Install companion 'example-net' and run `dotfiles sync`"
        );
        assert!(!lines[0].text.to_ascii_lowercase().contains("reconcil"));

        let mut checks = clean_checks();
        checks.reconcile = rec;
        let hint = warning_footer_hint(&checks);
        assert_eq!(
            hint,
            "Install companion 'example-net' and run `dotfiles sync`"
        );
        assert!(!hint.to_ascii_lowercase().contains("reconcil"));

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn check_reconcile_detects_physical_staleness_and_ledger_state() {
        use crate::model::{BundleSpec, MiseToolSpec};
        use std::os::unix::fs::PermissionsExt;

        let base = std::env::temp_dir().join(format!("dotfiles-reconcile-audit-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(&base).unwrap();

        // Build minimal ChezmoiData selecting agents + desktop and mise tool `agy`.
        let mut data = ChezmoiData {
            host: "host-a".to_string(),
            ..Default::default()
        };
        data.bundles.insert(
            "agents".to_string(),
            BundleSpec {
                mise: vec!["agy".to_string()],
                ..Default::default()
            },
        );
        data.bundles.insert(
            "desktop".to_string(),
            BundleSpec {
                mise: vec!["zotero-mcp-server".to_string()],
                ..Default::default()
            },
        );
        data.mise.insert(
            "agy".to_string(),
            MiseToolSpec {
                tool: "aqua:google-antigravity/antigravity-cli".to_string(),
                version: "latest".to_string(),
                bin: Some("agy".to_string()),
                ..Default::default()
            },
        );
        let bundles = vec!["agents".to_string(), "desktop".to_string()];
        data.hosts.insert(data.host.clone(), crate::model::HostSpec {
            bundles: Some(bundles.clone()),
            ..Default::default()
        });
        let xdg_state = base.join(".local/state");
        let xdg_data = base.join(".local/share");

        // 1. Clean home -> ok.
        let clean = super::check_reconcile_with_xdg(&base, &xdg_state, &xdg_data, &bundles, Some(&data));
        assert_eq!(clean.status, "ok", "{clean:?}");
        assert!(!clean.zotero_skill_stale);
        assert!(clean.shadowed_mise_bins.is_empty());

        // 2. Stale zotero-cli SKILL.md + shadowed agy bin + deferred reconcile-state.json.
        let pkg_skill = base
            .join(".local/share/mise/installs/pypi-zotero-mcp-server/latest/zotero-mcp-server/lib/python3.13/site-packages/zotero_mcp/skills/zotero-cli/SKILL.md");
        fs::create_dir_all(pkg_skill.parent().unwrap()).unwrap();
        fs::write(&pkg_skill, "new skill v0.18.0\n").unwrap();
        let inst_skill = base.join(".agents/skills/zotero-cli/SKILL.md");
        fs::create_dir_all(inst_skill.parent().unwrap()).unwrap();
        fs::write(&inst_skill, "old skill v0.17.5\n").unwrap();

        let shadow_agy = base.join(".local/opt/dotfiles/bin/agy");
        fs::create_dir_all(shadow_agy.parent().unwrap()).unwrap();
        // Dangling symlink and non-executable file must NOT trigger shadow warnings.
        std::os::unix::fs::symlink(base.join("missing-target"), &shadow_agy).unwrap();
        let dangling_audit =
            super::check_reconcile_with_xdg(&base, &xdg_state, &xdg_data, &bundles, Some(&data));
        assert!(dangling_audit.shadowed_mise_bins.is_empty(), "{dangling_audit:?}");
        fs::remove_file(&shadow_agy).unwrap();

        fs::write(&shadow_agy, "#!/bin/sh\n").unwrap();
        fs::set_permissions(&shadow_agy, fs::Permissions::from_mode(0o644)).unwrap();
        let nonexec_audit =
            super::check_reconcile_with_xdg(&base, &xdg_state, &xdg_data, &bundles, Some(&data));
        assert!(nonexec_audit.shadowed_mise_bins.is_empty(), "{nonexec_audit:?}");

        // Executable file DOES shadow mise tool `agy`.
        fs::set_permissions(&shadow_agy, fs::Permissions::from_mode(0o755)).unwrap();

        let state_file = xdg_state.join("dotfiles/reconcile-state.json");
        fs::create_dir_all(state_file.parent().unwrap()).unwrap();
        fs::write(
            &state_file,
            r#"{"schema_version":1,"domains":{"integrations":{"status":"deferred","summary":"zotero deferred (profile_locked)","retry_hint":"Close Zotero"}}}"#,
        )
        .unwrap();

        let audit = super::check_reconcile_with_xdg(&base, &xdg_state, &xdg_data, &bundles, Some(&data));
        assert_eq!(audit.status, "warn", "{audit:?}");
        assert!(audit.zotero_skill_stale, "{audit:?}");
        assert_eq!(audit.shadowed_mise_bins, vec!["agy".to_string()]);
        assert_eq!(audit.deferred_domains, vec!["integrations".to_string()]);
        assert!(audit.issues.iter().any(|i| i.contains("zotero-cli/SKILL.md")));
        assert!(audit.issues.iter().any(|i| i.contains("shadows mise tool 'agy'")));

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn check_pi_shadow_bins_detects_stale_managed_install() {
        use std::os::unix::fs::PermissionsExt;

        let base = std::env::temp_dir().join(format!("dotfiles-pi-shadow-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(base.join(".local/share/mise/shims")).unwrap();
        fs::create_dir_all(base.join(".pi/agent/bin")).unwrap();
        fs::create_dir_all(base.join(".local/bin")).unwrap();

        // Without mise shim, no shadow warning.
        assert!(super::check_pi_shadow_bins(&base).is_empty());

        let mise_shim = base.join(".local/share/mise/shims/pi");
        fs::write(&mise_shim, "#!/bin/sh\n").unwrap();
        fs::set_permissions(&mise_shim, fs::Permissions::from_mode(0o755)).unwrap();
        assert!(super::check_pi_shadow_bins(&base).is_empty());

        // Executable ~/.pi/agent/bin/pi and symlink ~/.local/bin/pi -> it are both flagged.
        let managed = base.join(".pi/agent/bin/pi");
        fs::write(&managed, "#!/bin/sh\n").unwrap();
        fs::set_permissions(&managed, fs::Permissions::from_mode(0o755)).unwrap();
        std::os::unix::fs::symlink(&managed, base.join(".local/bin/pi")).unwrap();
        assert_eq!(
            super::check_pi_shadow_bins(&base),
            vec!["~/.pi/agent/bin/pi", "~/.local/bin/pi"]
        );

        // Moving managed binary aside and repointing ~/.local/bin/pi to an obsolete
        // mise install must STILL warn; repointing either candidate to the active shim
        // or latest install clears the warning.
        fs::remove_file(&managed).unwrap();
        fs::remove_file(base.join(".local/bin/pi")).unwrap();
        let old_mise = base.join(".local/share/mise/installs/github-earendil-works-pi/1.1.0/pi");
        fs::create_dir_all(old_mise.parent().unwrap()).unwrap();
        fs::write(&old_mise, "#!/bin/sh\n").unwrap();
        fs::set_permissions(&old_mise, fs::Permissions::from_mode(0o755)).unwrap();
        std::os::unix::fs::symlink(&old_mise, base.join(".local/bin/pi")).unwrap();
        assert_eq!(super::check_pi_shadow_bins(&base), vec!["~/.local/bin/pi"]);

        fs::remove_file(base.join(".local/bin/pi")).unwrap();
        std::os::unix::fs::symlink(&mise_shim, base.join(".local/bin/pi")).unwrap();
        std::os::unix::fs::symlink(&mise_shim, &managed).unwrap();
        assert!(super::check_pi_shadow_bins(&base).is_empty());

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn has_selected_coding_agents_checks_bundle_contents() {
        let mut clean = ChezmoiData {
            host: "demo".to_string(),
            ..Default::default()
        };
        clean.bundles.insert("core".to_string(), crate::model::BundleSpec::default());
        clean.bundles.insert(
            "dev".to_string(),
            crate::model::BundleSpec {
                mise: vec!["uv".to_string(), "ruff".to_string()],
                ..Default::default()
            },
        );
        let dev = vec!["core".to_string(), "dev".to_string()];
        let agents = vec!["core".to_string(), "agents".to_string()];
        clean.hosts.insert(clean.host.clone(), crate::model::HostSpec {
            bundles: Some(dev.clone()),
            ..Default::default()
        });
        assert!(!super::has_selected_coding_agents(&dev, Some(&clean)));

        clean.bundles.get_mut("dev").unwrap().mise.push("codex".to_string());
        assert!(super::has_selected_coding_agents(&dev, Some(&clean)));
        clean.local.exclude_mise.insert("codex".into());
        assert!(!super::has_selected_coding_agents(&dev, Some(&clean)));
        clean.local.extra_downloads.insert("claude".into());
        assert!(super::has_selected_coding_agents(&dev, Some(&clean)));

        // Without bundle metadata, fall back to `"agents"` bundle.
        assert!(super::has_selected_coding_agents(&agents, None));
        assert!(super::has_selected_coding_agents(&agents, Some(&ChezmoiData::default())));
        clean.bundles.clear();
        assert!(super::has_selected_coding_agents(&["core".into()], Some(&clean)));
        assert!(!super::has_selected_coding_agents(&["core".to_string()], None));

        // Unsafe existing ~/.config/gh-agent/hosts.yml must still warn when agents are unselected.
        use std::os::unix::fs::PermissionsExt;
        let base = std::env::temp_dir().join(format!("dotfiles-gh-unselected-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        let clean_only = {
            let mut d = ChezmoiData {
                host: "demo".to_string(),
                ..Default::default()
            };
            d.hosts.insert(d.host.clone(), crate::model::HostSpec {
                bundles: Some(dev.clone()),
                ..Default::default()
            });
            d.bundles.insert(
                "dev".to_string(),
                crate::model::BundleSpec {
                    mise: vec!["uv".to_string()],
                    ..Default::default()
                },
            );
            d
        };
        let ok_res = super::check_agents(&base, &dev, Some(&clean_only));
        assert!(!ok_res.agent_tools_selected && ok_res.status == "ok", "{ok_res:?}");

        let hosts = base.join(".config/gh-agent/hosts.yml");
        fs::create_dir_all(hosts.parent().unwrap()).unwrap();
        fs::write(&hosts, "github.com:\n  oauth_token: gho_broadtoken\n").unwrap();
        fs::set_permissions(&hosts, fs::Permissions::from_mode(0o644)).unwrap();
        let warn_res = super::check_agents(&base, &dev, Some(&clean_only));
        assert!(!warn_res.agent_tools_selected && warn_res.status == "warn", "{warn_res:?}");
        assert!(
            warn_res.issues.iter().any(|i| i.contains("gho_") || i.contains("0o644")),
            "{:?}",
            warn_res.issues
        );
        let _ = fs::remove_dir_all(&base);
    }
}
