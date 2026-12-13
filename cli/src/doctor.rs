use crate::model::{
    AgentEntry, AgentsCheck, ChezmoiCheck, ChezmoiData, DEFAULT_SYSTEM_MANIFEST_PATH,
    DoctorChecks, DoctorReport, FetchItemStatus, FullSnapshot, LooseKey, MachineSpec, PolicyFile,
    ReconcileCheck, ReconcileDomainSummary, SchemeSpec, SecretsCheck, ShellGitCheck, SystemCheck,
    SystemPolicy, ThemeSpec, ToolchainCheck, VpnProfileSpec,
};
use std::collections::{BTreeMap, BTreeSet};
use std::env;
use std::fs;
use std::io::Read;
use std::os::fd::AsRawFd;
use std::os::unix::fs::{FileTypeExt, MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

const MAX_CAPTURE_BYTES: usize = 512 * 1024;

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

fn is_executable(path: &Path) -> bool {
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

pub fn run_capture(prog: &str, args: &[&str]) -> (i32, String, String) {
    match Command::new(prog)
        .args(args)
        .stdin(Stdio::null())
        .output()
    {
        Ok(out) => (
            out.status.code().unwrap_or(1),
            String::from_utf8_lossy(&out.stdout).trim().to_string(),
            String::from_utf8_lossy(&out.stderr).trim().to_string(),
        ),
        Err(err) => (127, String::new(), err.to_string()),
    }
}

pub fn run_capture_timeout(
    prog: &str,
    args: &[&str],
    timeout: Duration,
) -> Option<(i32, String, String)> {
    run_capture_timeout_env(prog, args, &[], timeout)
}

fn set_nonblocking(fd: std::os::fd::RawFd) -> bool {
    // SAFETY: `fd` is a valid open pipe descriptor owned by this process.
    unsafe {
        let flags = libc::fcntl(fd, libc::F_GETFL);
        if flags < 0 {
            return false;
        }
        libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) >= 0
    }
}

fn drain_nonblocking<R: Read>(slot: &mut Option<R>, buf: &mut Vec<u8>) {
    let mut chunk = [0u8; 4096];
    let mut close = false;
    if let Some(reader) = slot.as_mut() {
        loop {
            if buf.len() >= MAX_CAPTURE_BYTES {
                close = true;
                break;
            }
            let max_read = (MAX_CAPTURE_BYTES - buf.len()).min(chunk.len());
            match reader.read(&mut chunk[..max_read]) {
                Ok(0) => {
                    close = true;
                    break;
                }
                Ok(n) => buf.extend_from_slice(&chunk[..n]),
                Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => break,
                Err(_) => {
                    close = true;
                    break;
                }
            }
        }
    }
    if close {
        *slot = None;
    }
}

pub fn run_capture_timeout_env(
    prog: &str,
    args: &[&str],
    envs: &[(&str, &str)],
    timeout: Duration,
) -> Option<(i32, String, String)> {
    let mut cmd = Command::new(prog);
    cmd.args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    for &(k, v) in envs {
        cmd.env(k, v);
    }
    let mut child = cmd.spawn().ok()?;
    let mut stdout_pipe = child.stdout.take();
    let mut stderr_pipe = child.stderr.take();
    let stdout_ok = stdout_pipe
        .as_ref()
        .is_some_and(|p| set_nonblocking(p.as_raw_fd()));
    let stderr_ok = stderr_pipe
        .as_ref()
        .is_some_and(|p| set_nonblocking(p.as_raw_fd()));
    if !stdout_ok || !stderr_ok {
        drop(stdout_pipe);
        drop(stderr_pipe);
        let _ = child.kill();
        let _ = child.wait();
        return None;
    }

    let mut out_bytes = Vec::new();
    let mut err_bytes = Vec::new();
    let deadline = Instant::now() + timeout;
    loop {
        drain_nonblocking(&mut stdout_pipe, &mut out_bytes);
        drain_nonblocking(&mut stderr_pipe, &mut err_bytes);

        match child.try_wait() {
            Ok(Some(status)) => {
                // One final non-blocking drain captures buffered child output; dropping
                // both pipes immediately guarantees zero leaked fds/threads even if a
                // detached grandchild inherited the pipe write ends.
                drain_nonblocking(&mut stdout_pipe, &mut out_bytes);
                drain_nonblocking(&mut stderr_pipe, &mut err_bytes);
                drop(stdout_pipe);
                drop(stderr_pipe);
                return Some((
                    status.code().unwrap_or(1),
                    String::from_utf8_lossy(&out_bytes).trim().to_string(),
                    String::from_utf8_lossy(&err_bytes).trim().to_string(),
                ));
            }
            Ok(None) => {
                let Some(rem) = deadline.checked_duration_since(Instant::now()) else {
                    drop(stdout_pipe);
                    drop(stderr_pipe);
                    let _ = child.kill();
                    let _ = child.wait();
                    return None;
                };
                if rem.is_zero() {
                    drop(stdout_pipe);
                    drop(stderr_pipe);
                    let _ = child.kill();
                    let _ = child.wait();
                    return None;
                }
                let mut fds = [
                    libc::pollfd {
                        fd: -1,
                        events: libc::POLLIN,
                        revents: 0,
                    };
                    2
                ];
                let mut nfds: libc::nfds_t = 0;
                if let Some(p) = stdout_pipe.as_ref() {
                    fds[nfds as usize].fd = p.as_raw_fd();
                    nfds += 1;
                }
                if let Some(p) = stderr_pipe.as_ref() {
                    fds[nfds as usize].fd = p.as_raw_fd();
                    nfds += 1;
                }
                if nfds > 0 {
                    let wait_ms = rem.as_millis().clamp(1, 15) as libc::c_int;
                    // SAFETY: `fds` holds `nfds` valid open pipe descriptors.
                    unsafe {
                        let _ = libc::poll(fds.as_mut_ptr(), nfds, wait_ms);
                    }
                } else {
                    thread::sleep(rem.min(Duration::from_millis(15)));
                }
            }
            Err(_) => {
                drop(stdout_pipe);
                drop(stderr_pipe);
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
        }
    }
}

pub fn load_chezmoi_data() -> Result<ChezmoiData, String> {
    if which("chezmoi").is_none() {
        return Err("chezmoi not found on PATH".to_string());
    }
    let (rc, out, err) = run_capture("chezmoi", &["data", "--format", "json"]);
    if rc != 0 {
        return Err(format!(
            "chezmoi data failed: {}",
            if err.is_empty() { out } else { err }
        ));
    }
    serde_json::from_str::<ChezmoiData>(&out).map_err(|e| format!("invalid chezmoi data: {e}"))
}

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
        .map(|d| d.secrets.age_identity.as_str())
        .filter(|s| !s.is_empty())
        .unwrap_or(".config/chezmoi/key.txt");
    let age_path = home.join(age_rel);

    // Only stat metadata (existence and mode); never open or read private keys.
    let mut age_exists = false;
    let mut age_masked = false;
    let mut age_mode = None;
    if let Ok(meta) = fs::metadata(&age_path) {
        age_exists = true;
        if in_jail && meta.file_type().is_char_device() {
            age_masked = true;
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
    let policy = fs::read_to_string(&policy_path)
        .ok()
        .and_then(|txt| serde_json::from_str::<PolicyFile>(&txt).ok());
    let policy_ok = policy.is_some();

    let mut issues = Vec::new();
    let wg_perm_issues = crate::wg::check_wg_secret_permissions(home, in_jail);
    let bad_wg_mode = !wg_perm_issues.is_empty();
    let bad_age_mode = age_exists
        && !age_masked
        && !matches!(age_mode.as_deref(), Some("0o600") | Some("0o400"));
    if bad_age_mode {
        issues.push(format!(
            "age identity permissions {} (expected 0o600)",
            age_mode.as_deref().unwrap_or("?")
        ));
    }
    issues.extend(wg_perm_issues);
    if !loose_keys.is_empty() {
        issues.push(format!(
            "{} ssh private key(s) readable by group/other",
            loose_keys.len()
        ));
    }
    if !policy_ok {
        issues.push("policy.json missing or invalid".to_string());
    } else if let Some(p) = &policy
        && data
            .and_then(|d| d.machines.get(&d.machine))
            .is_some_and(|m| m.wg)
        && !p
            .secrets
            .masked_dirs
            .iter()
            .any(|d| d == ".local/share/dotfiles/wg")
    {
        issues.push(
            "policy.json masked_dirs missing .local/share/dotfiles/wg (run `dotfiles sync`)"
                .to_string(),
        );
    }
    if age_exists && which("chezmoi").is_some() {
        let (rc, cfg_json, _) = run_capture("chezmoi", &["dump-config", "--format", "json"]);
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

    let status = if !loose_keys.is_empty() || bad_age_mode || bad_wg_mode {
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
            policy_json_valid: policy_ok,
            issues,
        },
        policy,
    )
}

fn check_toolchain(home: &Path, bundles: &[String], data: Option<&ChezmoiData>) -> ToolchainCheck {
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

    let mut selected_mise = Vec::new();
    if let Some(d) = data {
        for b in bundles {
            if let Some(spec) = d.bundles.get(b) {
                for tool_id in &spec.mise {
                    if !selected_mise.contains(tool_id) {
                        selected_mise.push(tool_id.clone());
                    }
                }
            }
        }
    }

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
    let pending: Vec<String> = ["mise-pending", "zotero-pending"]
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
    if !bundles.is_empty() && pixi_bin.is_none() {
        issues.push("pixi missing".to_string());
    }
    if !selected_mise.is_empty() && mise_bin.is_none() {
        issues.push("mise missing".to_string());
    }
    if !missing_mise.is_empty() {
        issues.push(format!("missing mise shims: {}", missing_mise.join(", ")));
    }
    if !pending.is_empty() {
        issues.push(format!("pending retries: {}", pending.join(", ")));
    }
    if shadow_dotfiles_bin.is_some() {
        issues.push(
            "local override ~/.local/opt/dotfiles/bin/dotfiles shadows mise shim; remove it (`rm -f ~/.local/opt/dotfiles/bin/dotfiles`)"
                .to_string(),
        );
    }

    let status =
        if (!selected_mise.is_empty() && mise_bin.is_none()) || (!bundles.is_empty() && pixi_bin.is_none()) {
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
        let (_, a, _) = run_capture("git", &["config", "--get", "diff.algorithm"]);
        let (_, e, _) = run_capture("git", &["config", "--get", "diff.external"]);
        for url in ["https://github.com", "https://gist.github.com"] {
            let key = format!("credential.{url}.helper");
            let (rc, helpers, _) = run_capture("git", &["config", "--get-all", &key]);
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
        let (lfs_rc, lfs_req, _) = run_capture("git", &["config", "--get", "filter.lfs.required"]);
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

    let sbc_bin = xdg_data_home(home).join("sbc/cli/sbc");
    let sbc_route = if sbc_bin.is_file() {
        let (rc, out, _) = run_capture(&sbc_bin.to_string_lossy(), &["route"]);
        (rc == 0)
            .then(|| out.lines().next().map(|l| l.trim().to_string()))
            .flatten()
            .filter(|s| !s.is_empty())
    } else {
        None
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
        sbc_route,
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

fn probe_jail_backend(jail_bin: &Path, probe_dir: &Path, backend: &str) -> bool {
    if !is_executable(jail_bin) {
        return false;
    }
    Command::new(jail_bin)
        .env_remove("DOTFILES_NO_JAIL")
        .args([
            "--force",
            "--workspace",
            &probe_dir.to_string_lossy(),
            "--backend",
            backend,
            "--",
            "/bin/true",
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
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

fn check_agents(home: &Path, bundles: &[String]) -> AgentsCheck {
    let has_bundle = bundles.iter().any(|b| b == "dev");
    let agent_notify = is_executable(&home.join(".agents/hooks/agent-notify.py"));
    let gh_audit = audit_gh_agent(&home.join(".config/gh-agent/hosts.yml"));
    let gh_agent_configured = gh_audit.configured;
    let jail_bin = home.join(".local/libexec/dotfiles/agent-jail");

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
    let probe_dir = env::temp_dir().join(format!("dotfiles-doctor-probe-{}", std::process::id()));
    let probe_ready = is_executable(&jail_bin) && fs::create_dir_all(&probe_dir).is_ok();
    if active_jail.as_deref() == Some("bwrap")
        || (probe_ready && probe_jail_backend(&jail_bin, &probe_dir, "bwrap"))
    {
        jail_backends.push("bwrap".to_string());
    }
    if probe_ready {
        if probe_jail_backend(&jail_bin, &probe_dir, "landlock") {
            jail_backends.push("landlock".to_string());
        }
        let _ = fs::remove_dir(&probe_dir);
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
            issues.push("no active agent-jail backend (bwrap/landlock)".to_string());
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
        issues.extend(gh_audit.issues);
    }

    AgentsCheck {
        status: if issues.is_empty() { "ok" } else { "warn" }.to_string(),
        agent_tools_selected: has_bundle,
        agent_notify,
        gh_agent_configured,
        agent_jail_backends: jail_backends,
        active_jail,
        agents,
        issues,
    }
}

fn load_fetch_items(home: &Path, bundles: &[String], data: Option<&ChezmoiData>) -> Vec<FetchItemStatus> {
    let mut selected_ids = BTreeSet::new();
    if let Some(d) = data {
        for b in bundles {
            if let Some(spec) = d.bundles.get(b) {
                for id in &spec.downloads {
                    selected_ids.insert(id.clone());
                }
            }
        }
        let active_machine = env::var("DOTFILES_MACHINE")
            .ok()
            .filter(|v| !v.trim().is_empty())
            .unwrap_or_else(|| d.machine.clone());
        if d.machines
            .get(active_machine.trim())
            .is_some_and(|m| m.alma)
        {
            selected_ids.insert("alma-server".to_string());
        }
    }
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

pub fn parse_manifest_entries(contents: &str) -> Vec<String> {
    contents
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty() && !line.starts_with('#'))
        .map(ToString::to_string)
        .collect()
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

pub fn compute_logind_manifest_sha256(entries: &[(&str, &[u8])]) -> Option<String> {
    let mut parts: Vec<(&str, String)> = entries
        .iter()
        .filter(|(dst, _)| dst.starts_with("/etc/systemd/logind.conf.d/"))
        .map(|(dst, bytes)| (*dst, format!("{dst}={}", sha256_hex(bytes))))
        .collect();
    if parts.is_empty() {
        return None;
    }
    parts.sort_by(|a, b| a.0.cmp(b.0));
    let joined: Vec<String> = parts.into_iter().map(|(_, s)| s).collect();
    Some(sha256_hex(joined.join(",").as_bytes()))
}

pub fn format_expected_manifest_with_logind(
    desired_paths: &[String],
    logind_sha256: Option<&str>,
) -> String {
    let mut lines = Vec::with_capacity(desired_paths.len() + 2);
    lines.push("# Managed by dotfiles (chezmoi system/)".to_string());
    if let Some(hex) = logind_sha256 {
        lines.push(format!("# logind-sha256: {hex}"));
    }
    lines.extend(desired_paths.iter().cloned());
    format!("{}\n", lines.join("\n"))
}

#[cfg(test)]
pub fn format_expected_manifest(desired_paths: &[String]) -> String {
    format_expected_manifest_with_logind(desired_paths, None)
}

pub fn path_triggers_initramfs(path: &str) -> bool {
    path.starts_with("/etc/udev/rules.d/")
        || path.starts_with("/etc/modprobe.d/")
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

fn walk_system_root(root: &Path, cur: &Path, out: &mut BTreeMap<String, (PathBuf, u32)>) {
    let Ok(entries) = fs::read_dir(cur) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let Ok(meta) = entry.metadata() else {
            continue;
        };
        if meta.is_dir() {
            if entry.file_name() == "__pycache__" {
                continue;
            }
            walk_system_root(root, &path, out);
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
            out.insert(dst, (path, mode));
        }
    }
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

fn parse_zotero_default_profile(home: &Path) -> Option<PathBuf> {
    let zotero_root = home.join(".zotero/zotero");
    let raw = fs::read_to_string(zotero_root.join("profiles.ini")).ok()?;
    let mut section = String::new();
    let mut profiles: BTreeMap<String, (Option<String>, bool, bool)> = BTreeMap::new();
    for line in raw.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') || trimmed.starts_with(';') {
            continue;
        }
        if let Some(hdr) = trimmed.strip_prefix('[').and_then(|s| s.strip_suffix(']')) {
            section = hdr.trim().to_string();
            if section.starts_with("Profile") {
                profiles.entry(section.clone()).or_insert((None, true, false));
            }
            continue;
        }
        if !section.starts_with("Profile") {
            continue;
        }
        let Some((k, v)) = trimmed.split_once('=') else {
            continue;
        };
        let entry = profiles.entry(section.clone()).or_insert((None, true, false));
        match k.trim() {
            "Path" => entry.0 = Some(v.trim().to_string()),
            "IsRelative" => entry.1 = v.trim() != "0",
            "Default" => entry.2 = v.trim() == "1",
            _ => {}
        }
    }
    let defaults: Vec<&(Option<String>, bool, bool)> =
        profiles.values().filter(|(_, _, is_def)| *is_def).collect();
    let chosen = if defaults.len() == 1 {
        defaults[0]
    } else if defaults.is_empty() && profiles.len() == 1 {
        profiles.values().next()?
    } else {
        return None;
    };
    let path_str = chosen.0.as_deref()?;
    let resolved = if chosen.1 {
        zotero_root.join(path_str)
    } else {
        PathBuf::from(path_str)
    };
    resolved.is_dir().then_some(resolved)
}

fn collect_cgroup_pids(dir: &Path, depth: usize, pids: &mut BTreeSet<u32>) {
    if depth > 8 {
        return;
    }
    let procs = dir.join("cgroup.procs");
    if let Ok(txt) = fs::read_to_string(&procs) {
        for line in txt.lines() {
            if let Ok(pid) = line.trim().parse::<u32>()
                && pid > 0
            {
                pids.insert(pid);
            }
        }
    }
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        if let Ok(ft) = entry.file_type()
            && ft.is_dir()
        {
            collect_cgroup_pids(&entry.path(), depth + 1, pids);
        }
    }
}

fn check_alma_running_stale(home: &Path) -> Option<String> {
    let alma_root = home.join(".local/opt/dotfiles/alma-server");
    let cur_path = alma_root.join("current");
    if !cur_path.exists() || which("systemctl").is_none() {
        return None;
    }
    let (act_rc, act_out, _) = run_capture_timeout(
        "systemctl",
        &["--user", "is-active", "alma-server.service"],
        Duration::from_secs(2),
    )?;
    if act_rc != 0 || act_out.trim() != "active" {
        return None;
    }

    let alma_root_real = fs::canonicalize(&alma_root).ok()?;
    let cur_real = fs::canonicalize(&cur_path).ok()?;
    let root_prefix = format!(
        "{}/",
        alma_root_real.to_string_lossy().trim_end_matches('/')
    );
    let want_prefix = format!("{}/", cur_real.to_string_lossy().trim_end_matches('/'));
    let cur_link_prefix = format!("{}/", cur_path.to_string_lossy().trim_end_matches('/'));

    let (show_rc, show_out, _) = run_capture_timeout(
        "systemctl",
        &[
            "--user",
            "show",
            "-p",
            "ControlGroup",
            "-p",
            "MainPID",
            "alma-server.service",
        ],
        Duration::from_secs(2),
    )?;
    if show_rc != 0 {
        return None;
    }

    let mut cg_rel = String::new();
    let mut main_pid: u32 = 0;
    for line in show_out.lines() {
        if let Some(v) = line.strip_prefix("ControlGroup=") {
            cg_rel = v.trim().trim_start_matches('/').to_string();
        } else if let Some(v) = line.strip_prefix("MainPID=") {
            main_pid = v.trim().parse().unwrap_or(0);
        }
    }

    let mut pids = BTreeSet::new();
    if !cg_rel.is_empty() {
        for base in ["/sys/fs/cgroup", "/sys/fs/cgroup/systemd"] {
            let cg_dir = Path::new(base).join(&cg_rel);
            if cg_dir.is_dir() {
                collect_cgroup_pids(&cg_dir, 0, &mut pids);
            }
        }
    }
    if pids.is_empty() && main_pid > 0 {
        pids.insert(main_pid);
    }

    for pid in pids {
        if let Ok(exe) = fs::read_link(format!("/proc/{pid}/exe")) {
            let target = exe.to_string_lossy();
            let clean = target.strip_suffix(" (deleted)").unwrap_or(&target);
            if clean.starts_with(&root_prefix)
                && (target.ends_with(" (deleted)") || !clean.starts_with(&want_prefix))
            {
                return Some(format!(
                    "alma-server.service pid {pid} running stale binary {target} (expected under {}; run `dotfiles reconcile --domain user-services`)",
                    cur_real.display()
                ));
            }
        }
        if let Ok(raw) = fs::read(format!("/proc/{pid}/cmdline")) {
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
                        "alma-server.service pid {pid} running stale payload {tok} (expected under {}; run `dotfiles reconcile --domain user-services`)",
                        cur_real.display()
                    ));
                }
            }
        }
    }
    None
}

#[derive(serde::Deserialize)]
struct RawReconcileState {
    #[serde(default)]
    domains: BTreeMap<String, ReconcileDomainSummary>,
}

pub fn check_reconcile(
    home: &Path,
    bundles: &[String],
    data: Option<&ChezmoiData>,
) -> ReconcileCheck {
    check_reconcile_with_xdg(home, &xdg_state_home(home), &xdg_data_home(home), bundles, data)
}

pub fn check_reconcile_with_xdg(
    home: &Path,
    xdg_state: &Path,
    xdg_data: &Path,
    bundles: &[String],
    data: Option<&ChezmoiData>,
) -> ReconcileCheck {
    let in_jail = env::var("DOTFILES_AGENT_JAIL").as_deref() == Ok("1");
    let state_dir = xdg_state.join("dotfiles");
    let state_path = state_dir.join("reconcile-state.json");

    let mut state_present = false;
    let mut domains: BTreeMap<String, ReconcileDomainSummary> = BTreeMap::new();
    let mut deferred_domains = Vec::new();
    let mut error_domains = Vec::new();
    let mut issues = Vec::new();

    if let Ok(raw) = fs::read_to_string(&state_path)
        && let Ok(parsed) = serde_json::from_str::<RawReconcileState>(&raw)
    {
        state_present = true;
        domains = parsed.domains;
        for (name, dom) in &domains {
            let hint_suffix = dom
                .retry_hint
                .as_deref()
                .filter(|h| !h.is_empty())
                .map(|h| format!(" ({h})"))
                .unwrap_or_default();
            if dom.status == "deferred" {
                deferred_domains.push(name.clone());
                let detail = if dom.summary.is_empty() {
                    "deferred"
                } else {
                    dom.summary.as_str()
                };
                issues.push(format!("{name}: {detail}{hint_suffix}"));
            } else if dom.status == "error" {
                error_domains.push(name.clone());
                let detail = if dom.summary.is_empty() {
                    "failed"
                } else {
                    dom.summary.as_str()
                };
                issues.push(format!("{name}: {detail}{hint_suffix}"));
            }
        }
    }

    let zotero_deferred = state_dir.join("zotero-deferred").is_file();
    if zotero_deferred && !deferred_domains.iter().any(|d| d == "integrations") {
        deferred_domains.push("integrations".to_string());
        issues.push(
            "zotero plugin sync deferred (close Zotero and relaunch, or run `dotfiles reconcile --domain integrations`)"
                .to_string(),
        );
    }

    let has_desktop = bundles.iter().any(|b| b == "desktop");
    let has_dev = bundles.iter().any(|b| b == "dev");

    // Physical audit 1: packaged zotero-cli SKILL.md byte parity.
    let mut zotero_skill_stale = false;
    if has_desktop
        && has_dev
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
                "~/.agents/skills/zotero-cli/SKILL.md is out of sync with zotero-mcp-server (run `dotfiles reconcile --domain skills`)"
                    .to_string(),
            );
        }
    }

    // Physical audit 2: Zotero .xpi extension parity.
    let mut zotero_plugins_stale = false;
    if has_desktop
        && !zotero_deferred
        && !in_jail
        && let Some(profile_dir) = parse_zotero_default_profile(home)
    {
        let plugins = [
            (
                "better-bibtex@iris-advies.com",
                "Better BibTeX",
                ".local/opt/dotfiles/better-bibtex/current/better-bibtex.xpi",
            ),
            (
                "extra-meta@dotfiles.local",
                "Extra Meta",
                ".local/opt/dotfiles/extra-meta/current/extra-meta.xpi",
            ),
            (
                "arxiv@allanchain.github.com",
                "arXiv Workflow",
                ".local/opt/dotfiles/arxiv-workflow/current/arxiv-workflow.xpi",
            ),
        ];
        for (plugin_id, label, rel_src) in plugins {
            let src = home.join(rel_src);
            if !src.is_file() {
                continue;
            }
            let dst = profile_dir.join("extensions").join(format!("{plugin_id}.xpi"));
            let same = match (fs::read(&src), fs::read(&dst)) {
                (Ok(a), Ok(b)) => a == b,
                _ => false,
            };
            if !same {
                zotero_plugins_stale = true;
                issues.push(format!(
                    "Zotero plugin {label} differs from downloaded .xpi (run `dotfiles reconcile --domain integrations`)"
                ));
            }
        }
    }

    // Physical audit 3: live alma-server.service cgroup /proc/<pid>/exe vs current release.
    let mut alma_running_stale = false;
    let alma_enabled_host = data.is_some_and(|d| {
        let active_machine = env::var("DOTFILES_MACHINE")
            .ok()
            .filter(|v| !v.trim().is_empty())
            .unwrap_or_else(|| d.machine.clone());
        d.machines
            .get(active_machine.trim())
            .is_some_and(|m| m.alma)
    });
    if alma_enabled_host && let Some(msg) = check_alma_running_stale(home) {
        alma_running_stale = true;
        issues.push(msg);
    }

    // Physical audit 4: generalized ~/.local/opt/dotfiles/bin/* shadowing selected mise tools.
    let mut selected_mise_bins = BTreeSet::new();
    if let Some(d) = data {
        for b in bundles {
            if let Some(spec) = d.bundles.get(b) {
                for tool_id in &spec.mise {
                    let bin_name = d
                        .mise
                        .get(tool_id.as_str())
                        .and_then(|s| s.bin.as_deref())
                        .unwrap_or(tool_id.as_str());
                    selected_mise_bins.insert(bin_name.to_string());
                }
            }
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
                "~/.local/opt/dotfiles/bin/{bin} shadows mise tool '{bin}' (run `dotfiles reconcile` or remove it)"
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
        zotero_skill_stale,
        zotero_plugins_stale,
        shadowed_mise_bins,
        domains,
        issues,
    }
}

fn check_system(chezmoi: &ChezmoiCheck, data: Option<&ChezmoiData>) -> SystemCheck {
    let default_policy = SystemPolicy::default();
    let policy = data.map(|d| &d.system_policy).unwrap_or(&default_policy);
    let manifest_path = if policy.manifest_path.is_empty() {
        DEFAULT_SYSTEM_MANIFEST_PATH.to_string()
    } else {
        policy.manifest_path.clone()
    };

    if !chezmoi.sudo || !chezmoi.manage_system {
        let reason = if !chezmoi.sudo {
            "rootless host"
        } else {
            "personal ~ only (manageSystem=false)"
        };
        return SystemCheck {
            status: "ok".to_string(),
            skipped: true,
            skip_reason: Some(reason.to_string()),
            managed_files: 0,
            drifted_files: Vec::new(),
            selected_system_packages: Vec::new(),
            missing_packages: Vec::new(),
            stale_sbin_files: Vec::new(),
            stale_system_files: Vec::new(),
            prune_files: Vec::new(),
            manifest_path,
            manifest_needs_update: false,
            needs_initramfs: false,
            issues: Vec::new(),
        };
    }

    let mut merged: BTreeMap<String, (PathBuf, u32)> = BTreeMap::new();
    if let (Some(src_root), Some(machine)) = (&chezmoi.source_path, &chezmoi.machine) {
        let sys_dir = Path::new(src_root).join("system");
        for b in &chezmoi.bundles {
            if b != machine {
                let root = sys_dir.join(b);
                if root.is_dir() {
                    walk_system_root(&root, &root, &mut merged);
                }
            }
        }
        let machine_root = sys_dir.join(machine);
        if machine_root.is_dir() {
            walk_system_root(&machine_root, &machine_root, &mut merged);
        }
    }

    let desired_paths: Vec<String> = merged.keys().cloned().collect();
    let desired_set: BTreeSet<String> = desired_paths.iter().cloned().collect();
    let logind_blobs: Vec<(String, Vec<u8>)> = merged
        .iter()
        .filter(|(dst, _)| dst.starts_with("/etc/systemd/logind.conf.d/"))
        .filter_map(|(dst, (src, _))| fs::read(src).ok().map(|bytes| (dst.clone(), bytes)))
        .collect();
    let logind_refs: Vec<(&str, &[u8])> = logind_blobs
        .iter()
        .map(|(dst, bytes)| (dst.as_str(), bytes.as_slice()))
        .collect();
    let logind_sha = compute_logind_manifest_sha256(&logind_refs);
    let expected_manifest =
        format_expected_manifest_with_logind(&desired_paths, logind_sha.as_deref());

    let (manifest_needs_update, manifest_entries) =
        match (fs::metadata(&manifest_path), fs::read_to_string(&manifest_path)) {
            (Ok(meta), Ok(cur)) if meta.is_file() => {
                let needs =
                    cur != expected_manifest || (meta.permissions().mode() & 0o777) != 0o644;
                (needs, parse_manifest_entries(&cur))
            }
            _ => (true, Vec::new()),
        };

    let mut drifted_files = Vec::new();
    for (dst, (src, expected_mode)) in &merged {
        let dst_path = Path::new(dst);
        let matches = match (fs::metadata(dst_path), fs::read(dst_path), fs::read(src)) {
            (Ok(meta), Ok(dst_bytes), Ok(src_bytes)) => {
                (meta.permissions().mode() & 0o777) == *expected_mode && dst_bytes == src_bytes
            }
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
        let so_path = Path::new("/usr/lib/dotfiles/libopenconnect-keepalive.so");
        let src_path = Path::new("/usr/share/dotfiles/openconnect-keepalive.c");
        let so_stale = match (fs::metadata(so_path), fs::metadata(src_path)) {
            (Ok(so_m), Ok(src_m)) => match (so_m.modified(), src_m.modified()) {
                (Ok(so_t), Ok(src_t)) => so_t < src_t,
                _ => false,
            },
            _ => true,
        };
        if so_stale {
            drifted_files.push("/usr/lib/dotfiles/libopenconnect-keepalive.so".to_string());
        }
    }

    let mut selected_set = BTreeSet::new();
    if let Some(d) = data {
        for b in &chezmoi.bundles {
            if let Some(spec) = d.bundles.get(b) {
                for pkg in &spec.system_packages {
                    selected_set.insert(pkg.clone());
                }
            }
        }
    }
    let selected_system_packages: Vec<String> = selected_set.into_iter().collect();

    let mut missing_packages = Vec::new();
    if let Some(d) = data {
        for pkg in &selected_system_packages {
            if let Some(spec) = d.system_packages.get(pkg) {
                let present = spec.probe.iter().any(|p| Path::new(p).exists());
                if !present {
                    missing_packages.push(pkg.clone());
                }
            }
        }
    }

    let prune_files = plan_prune_paths(&desired_set, &manifest_entries, policy, |p| {
        fs::symlink_metadata(p).is_ok_and(|m| !m.is_dir())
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

    let needs_initramfs = drifted_files
        .iter()
        .chain(prune_files.iter())
        .any(|p| path_triggers_initramfs(p));

    let mut issues = Vec::new();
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

    let status = if issues.is_empty() { "ok" } else { "warn" }.to_string();
    SystemCheck {
        status,
        skipped: false,
        skip_reason: None,
        managed_files: merged.len(),
        drifted_files,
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

pub fn inspect_system_plan() -> Result<(SystemCheck, Option<String>, Option<String>), String> {
    let data = load_chezmoi_data()?;
    let m_info = data.machines.get(&data.machine);
    let bundles = m_info.map(|m| m.bundles.clone()).unwrap_or_default();
    let sudo = m_info.map(|m| m.sudo).unwrap_or(false);
    let manage_system = m_info.map(|m| m.manage_system).unwrap_or(false);
    let (src_rc, src_out, _) = run_capture("chezmoi", &["source-path"]);
    let machine = (!data.machine.is_empty()).then(|| data.machine.clone());
    let theme = (!data.theme.is_empty()).then(|| data.theme.clone());
    let chezmoi = ChezmoiCheck {
        status: "ok".to_string(),
        detail: None,
        machine: machine.clone(),
        description: None,
        theme: theme.clone(),
        bundles,
        sudo,
        manage_system,
        source_path: (src_rc == 0 && !src_out.is_empty()).then_some(src_out),
        drifted_count: 0,
        drifted: Vec::new(),
        nested_chezmoidata: Vec::new(),
    };
    Ok((check_system(&chezmoi, Some(&data)), machine, theme))
}

fn strip_toml_inline_comment(raw: &str) -> &str {
    let mut in_double = false;
    let mut in_single = false;
    let mut escaped = false;
    for (idx, ch) in raw.char_indices() {
        if escaped {
            escaped = false;
            continue;
        }
        if in_double {
            if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                in_double = false;
            }
            continue;
        }
        if in_single {
            if ch == '\'' {
                in_single = false;
            }
            continue;
        }
        match ch {
            '"' => in_double = true,
            '\'' => in_single = true,
            '#' => return raw[..idx].trim(),
            _ => {}
        }
    }
    raw.trim()
}

fn parse_toml_string_val(raw: &str) -> Option<String> {
    let v = strip_toml_inline_comment(raw);
    if v.len() >= 2 && v.starts_with('"') && v.ends_with('"') {
        let inner = &v[1..v.len() - 1];
        let mut out = String::with_capacity(inner.len());
        let mut chars = inner.chars();
        while let Some(c) = chars.next() {
            if c == '\\' {
                match chars.next() {
                    Some('n') => out.push('\n'),
                    Some('t') => out.push('\t'),
                    Some('"') => out.push('"'),
                    Some('\\') => out.push('\\'),
                    Some(other) => {
                        out.push('\\');
                        out.push(other);
                    }
                    None => out.push('\\'),
                }
            } else {
                out.push(c);
            }
        }
        return Some(out);
    }
    if v.len() >= 2 && v.starts_with('\'') && v.ends_with('\'') {
        return Some(v[1..v.len() - 1].to_string());
    }
    None
}

fn parse_toml_bool_val(raw: &str) -> Option<bool> {
    match strip_toml_inline_comment(raw) {
        "true" => Some(true),
        "false" => Some(false),
        _ => None,
    }
}

fn parse_toml_string_array(raw: &str) -> Option<Vec<String>> {
    let v = strip_toml_inline_comment(raw);
    let inner = v.strip_prefix('[')?.strip_suffix(']')?.trim();
    if inner.is_empty() {
        return Some(Vec::new());
    }
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut in_double = false;
    let mut in_single = false;
    let mut escaped = false;
    for ch in inner.chars() {
        if escaped {
            cur.push(ch);
            escaped = false;
            continue;
        }
        if in_double {
            cur.push(ch);
            if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                in_double = false;
            }
            continue;
        }
        if in_single {
            cur.push(ch);
            if ch == '\'' {
                in_single = false;
            }
            continue;
        }
        match ch {
            '"' => {
                in_double = true;
                cur.push(ch);
            }
            '\'' => {
                in_single = true;
                cur.push(ch);
            }
            ',' => {
                if let Some(s) = parse_toml_string_val(cur.trim()) {
                    out.push(s);
                }
                cur.clear();
            }
            _ => cur.push(ch),
        }
    }
    if !cur.trim().is_empty()
        && let Some(s) = parse_toml_string_val(cur.trim())
    {
        out.push(s);
    }
    Some(out)
}

fn parse_chezmoi_config_data(text: &str) -> (String, String) {
    let mut section = String::new();
    let mut machine = String::new();
    let mut theme = String::new();
    for raw in text.lines() {
        let line = strip_toml_inline_comment(raw);
        if line.is_empty() {
            continue;
        }
        if let Some(sec) = line.strip_prefix('[').and_then(|s| s.strip_suffix(']')) {
            section = sec.trim().to_string();
            continue;
        }
        if section != "data" {
            continue;
        }
        let Some((k, v)) = line.split_once('=') else {
            continue;
        };
        match k.trim() {
            "machine" => {
                if let Some(s) = parse_toml_string_val(v) {
                    machine = s;
                }
            }
            "theme" => {
                if let Some(s) = parse_toml_string_val(v) {
                    theme = s;
                }
            }
            _ => {}
        }
    }
    (machine, theme)
}

fn parse_machines_toml(text: &str) -> BTreeMap<String, MachineSpec> {
    let mut machines: BTreeMap<String, MachineSpec> = BTreeMap::new();
    let mut cur_host: Option<String> = None;
    let mut in_pixi = false;
    for raw in text.lines() {
        let line = strip_toml_inline_comment(raw);
        if line.is_empty() {
            continue;
        }
        if let Some(sec) = line.strip_prefix('[').and_then(|s| s.strip_suffix(']')) {
            let sec = sec.trim();
            if let Some(rest) = sec.strip_prefix("machines.") {
                if let Some(host) = rest.strip_suffix(".pixi") {
                    cur_host = Some(host.to_string());
                    in_pixi = true;
                } else if !rest.contains('.') {
                    cur_host = Some(rest.to_string());
                    in_pixi = false;
                    machines.entry(rest.to_string()).or_default();
                } else {
                    cur_host = None;
                    in_pixi = false;
                }
            } else {
                cur_host = None;
                in_pixi = false;
            }
            continue;
        }
        let Some(host) = cur_host.as_ref() else {
            continue;
        };
        let Some((k, v)) = line.split_once('=') else {
            continue;
        };
        let spec = machines.entry(host.clone()).or_default();
        if in_pixi {
            match k.trim() {
                "cacheDir" => {
                    if let Some(s) = parse_toml_string_val(v) {
                        spec.pixi.cache_dir = s;
                    }
                }
                "detachedEnvironments" => {
                    if let Some(s) = parse_toml_string_val(v) {
                        spec.pixi.detached_environments = s;
                    }
                }
                "repodataDir" => {
                    if let Some(s) = parse_toml_string_val(v) {
                        spec.pixi.repodata_dir = s;
                    }
                }
                _ => {}
            }
            continue;
        }
        match k.trim() {
            "description" => {
                if let Some(s) = parse_toml_string_val(v) {
                    spec.description = s;
                }
            }
            "bundles" => {
                if let Some(arr) = parse_toml_string_array(v) {
                    spec.bundles = arr;
                }
            }
            "sudo" => {
                if let Some(b) = parse_toml_bool_val(v) {
                    spec.sudo = b;
                }
            }
            "manageSystem" => {
                if let Some(b) = parse_toml_bool_val(v) {
                    spec.manage_system = b;
                }
            }
            "tunnels" => {
                if let Some(arr) = parse_toml_string_array(v) {
                    spec.tunnels = arr;
                }
            }
            "vpns" => {
                if let Some(arr) = parse_toml_string_array(v) {
                    spec.vpns = arr;
                }
            }
            "wg" => {
                if let Some(b) = parse_toml_bool_val(v) {
                    spec.wg = b;
                }
            }
            "alma" => {
                if let Some(b) = parse_toml_bool_val(v) {
                    spec.alma = b;
                }
            }
            "herdrMachines" => {
                if let Some(arr) = parse_toml_string_array(v) {
                    spec.herdr_machines = arr;
                }
            }
            "virtual" => {
                if let Some(b) = parse_toml_bool_val(v) {
                    spec.is_virtual = b;
                }
            }
            "docs" => {
                if let Some(s) = parse_toml_string_val(v) {
                    spec.docs = s;
                }
            }
            _ => {}
        }
    }
    machines
}

fn parse_vpns_toml(text: &str) -> BTreeMap<String, VpnProfileSpec> {
    let mut vpns: BTreeMap<String, VpnProfileSpec> = BTreeMap::new();
    let mut cur_id: Option<String> = None;
    for raw in text.lines() {
        let line = strip_toml_inline_comment(raw);
        if line.is_empty() {
            continue;
        }
        if let Some(sec) = line.strip_prefix('[').and_then(|s| s.strip_suffix(']')) {
            let sec = sec.trim();
            if let Some(id) = sec.strip_prefix("vpns.")
                && !id.contains('.')
            {
                cur_id = Some(id.to_string());
                vpns.entry(id.to_string()).or_default();
            } else {
                cur_id = None;
            }
            continue;
        }
        let Some(id) = cur_id.as_ref() else {
            continue;
        };
        let Some((k, v)) = line.split_once('=') else {
            continue;
        };
        let Some(val) = parse_toml_string_val(v) else {
            continue;
        };
        let spec = vpns.entry(id.clone()).or_default();
        match k.trim() {
            "name" => spec.name = val,
            "provider" => spec.provider = val,
            "portal" => spec.portal = val,
            "campus_ssh_host" => spec.campus_ssh_host = val,
            "description" => spec.description = val,
            _ => {}
        }
    }
    vpns
}

fn parse_themes_toml(
    text: &str,
    schemes: &mut BTreeMap<String, SchemeSpec>,
    themes: &mut BTreeMap<String, ThemeSpec>,
) {
    enum Section {
        None,
        Scheme(String),
        Theme(String),
        Starship(String),
        Fzf(String),
    }
    let mut sec = Section::None;
    for raw in text.lines() {
        let line = strip_toml_inline_comment(raw);
        if line.is_empty() {
            continue;
        }
        if let Some(hdr) = line.strip_prefix('[').and_then(|s| s.strip_suffix(']')) {
            let hdr = hdr.trim();
            if let Some(name) = hdr.strip_prefix("schemes.")
                && !name.contains('.')
            {
                schemes.entry(name.to_string()).or_default();
                sec = Section::Scheme(name.to_string());
            } else if let Some(rest) = hdr.strip_prefix("themes.") {
                if let Some(slug) = rest.strip_suffix(".starship") {
                    themes.entry(slug.to_string()).or_default();
                    sec = Section::Starship(slug.to_string());
                } else if let Some(slug) = rest.strip_suffix(".fzf") {
                    themes.entry(slug.to_string()).or_default();
                    sec = Section::Fzf(slug.to_string());
                } else if !rest.contains('.') {
                    themes.entry(rest.to_string()).or_default();
                    sec = Section::Theme(rest.to_string());
                } else {
                    sec = Section::None;
                }
            } else {
                sec = Section::None;
            }
            continue;
        }
        let Some((k, v)) = line.split_once('=') else {
            continue;
        };
        let Some(val) = parse_toml_string_val(v) else {
            continue;
        };
        let key = k.trim();
        match &sec {
            Section::Scheme(name) => {
                if key == "description" {
                    schemes.entry(name.clone()).or_default().description = val;
                }
            }
            Section::Theme(slug) => {
                let spec = themes.entry(slug.clone()).or_default();
                match key {
                    "scheme" => spec.scheme = val,
                    "description" => spec.description = val,
                    "appearance" => spec.appearance = val,
                    _ => {}
                }
            }
            Section::Starship(slug) => {
                let sp = &mut themes.entry(slug.clone()).or_default().starship;
                match key {
                    "surface" => sp.surface = val,
                    "error" => sp.error = val,
                    "warn" => sp.warn = val,
                    "accent" => sp.accent = val,
                    "lang" => sp.lang = val,
                    "vcs" => sp.vcs = val,
                    "primary" => sp.primary = val,
                    _ => {}
                }
            }
            Section::Fzf(slug) => {
                let fp = &mut themes.entry(slug.clone()).or_default().fzf;
                match key {
                    "fg" => fp.fg = val,
                    "bg" => fp.bg = val,
                    "hl" => fp.hl = val,
                    "fgPlus" => fp.fg_plus = val,
                    "bgPlus" => fp.bg_plus = val,
                    "border" => fp.border = val,
                    "header" => fp.header = val,
                    "spinner" => fp.spinner = val,
                    "info" => fp.info = val,
                    "pointer" => fp.pointer = val,
                    "marker" => fp.marker = val,
                    "prompt" => fp.prompt = val,
                    _ => {}
                }
            }
            Section::None => {}
        }
    }
}

fn load_fast_chezmoi_bootstrap(home: &Path) -> (ChezmoiCheck, Option<ChezmoiData>) {
    let cfg_path = xdg_config_home(home).join("chezmoi/chezmoi.toml");
    let (machine, theme) = fs::read_to_string(&cfg_path)
        .map(|txt| parse_chezmoi_config_data(&txt))
        .unwrap_or_default();

    let source_dir = xdg_data_home(home).join("chezmoi");
    let source_path = source_dir
        .is_dir()
        .then(|| source_dir.to_string_lossy().into_owned());
    let data_dir = source_dir.join(".chezmoidata");

    let mut data = ChezmoiData {
        machine: machine.clone(),
        theme: theme.clone(),
        ..Default::default()
    };

    if data_dir.is_dir() {
        if let Ok(txt) = fs::read_to_string(data_dir.join("machines.toml")) {
            data.machines = parse_machines_toml(&txt);
        }
        if let Ok(txt) = fs::read_to_string(data_dir.join("vpns.toml")) {
            data.vpns = parse_vpns_toml(&txt);
        }
        if let Ok(entries) = fs::read_dir(&data_dir) {
            let mut theme_files: Vec<PathBuf> = entries
                .flatten()
                .map(|e| e.path())
                .filter(|p| {
                    p.file_name()
                        .and_then(|n| n.to_str())
                        .is_some_and(|n| n.starts_with("themes-") && n.ends_with(".toml"))
                })
                .collect();
            theme_files.sort();
            for path in theme_files {
                if let Ok(txt) = fs::read_to_string(&path) {
                    parse_themes_toml(&txt, &mut data.schemes, &mut data.themes);
                }
            }
        }
    }

    let m_info = data.machines.get(&machine);
    let bundles = m_info.map(|m| m.bundles.clone()).unwrap_or_default();
    let description = m_info.map(|m| m.description.clone()).unwrap_or_default();
    let sudo = m_info.map(|m| m.sudo).unwrap_or(false);
    let manage_system = m_info.map(|m| m.manage_system).unwrap_or(false);

    let has_any = !machine.is_empty() || !theme.is_empty() || !data.machines.is_empty();
    let check = ChezmoiCheck {
        status: "pending".to_string(),
        detail: None,
        machine: (!machine.is_empty()).then_some(machine),
        description: (!description.is_empty()).then_some(description),
        theme: (!theme.is_empty()).then_some(theme),
        bundles,
        sudo,
        manage_system,
        source_path,
        drifted_count: 0,
        drifted: Vec::new(),
        nested_chezmoidata: Vec::new(),
    };

    (check, has_any.then_some(data))
}

/// Zero-subprocess bootstrap snapshot for instant TUI first paint (<5 ms).
/// Populates active theme palette, machine catalog, secrets metadata, host sysfs,
/// and `/proc`+`/sys` network skeleton without spawning any external processes.
pub fn build_bootstrap_snapshot() -> FullSnapshot {
    let home = home_dir();
    let (chezmoi, data) = load_fast_chezmoi_bootstrap(&home);
    let bundles = chezmoi.bundles.clone();
    let (secrets, policy) = check_secrets(&home, data.as_ref());
    let host = crate::host::collect_bootstrap_report(&bundles);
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
        status: "pending".to_string(),
        pixi: None,
        mise: None,
        selected_mise_tools: Vec::new(),
        missing_mise_shims: Vec::new(),
        pending_markers: Vec::new(),
        shadow_dotfiles_bin: None,
        issues: Vec::new(),
    };
    let shell_git = ShellGitCheck {
        status: "pending".to_string(),
        env_sh: false,
        git_xdg_config: false,
        git_diff_algorithm: None,
        git_diff_external: None,
        zoxide: None,
        sbc_route: None,
        issues: Vec::new(),
    };
    let agents = AgentsCheck {
        status: "pending".to_string(),
        agent_tools_selected: bundles.iter().any(|b| b == "dev"),
        agent_notify: false,
        gh_agent_configured: false,
        agent_jail_backends: Vec::new(),
        active_jail,
        agents: BTreeMap::new(),
        issues: Vec::new(),
    };
    let system = SystemCheck {
        status: "pending".to_string(),
        skipped: !chezmoi.sudo || !chezmoi.manage_system,
        skip_reason: None,
        managed_files: 0,
        drifted_files: Vec::new(),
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
        status: "pending".to_string(),
        ..Default::default()
    };

    let report = DoctorReport {
        status: "pending".to_string(),
        checks: DoctorChecks {
            chezmoi,
            reconcile,
            secrets,
            toolchain,
            shell_git,
            agents,
            system,
            wg: None,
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
                description: None,
                theme: None,
                bundles: Vec::new(),
                sudo: false,
                manage_system: false,
                source_path: None,
                drifted_count: 0,
                drifted: Vec::new(),
                nested_chezmoidata: Vec::new(),
            },
            None,
        ),
        Ok(data) => {
            let m_info = data.machines.get(&data.machine);
            let bundles = m_info.map(|m| m.bundles.clone()).unwrap_or_default();
            let description = m_info.map(|m| m.description.clone()).unwrap_or_default();
            let sudo = m_info.map(|m| m.sudo).unwrap_or(false);
            let manage_system = m_info.map(|m| m.manage_system).unwrap_or(false);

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
            let (status, detail) = if !nested_chezmoidata.is_empty() {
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
                machine: Some(if data.machine.is_empty() {
                    "unknown".to_string()
                } else {
                    data.machine.clone()
                }),
                description: Some(description),
                theme: Some(if data.theme.is_empty() {
                    "unknown".to_string()
                } else {
                    data.theme.clone()
                }),
                bundles,
                sudo,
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

    // Phase 1: run independent chezmoi queries and shell/git probe concurrently.
    let (data_res, src_res, st_res, shell_git) = thread::scope(|scope| {
        let h_data = scope.spawn(load_chezmoi_data);
        let h_src = scope.spawn(|| {
            if which("chezmoi").is_some() {
                run_capture("chezmoi", &["source-path"])
            } else {
                (127, String::new(), String::new())
            }
        });
        let h_st = scope.spawn(|| {
            if which("chezmoi").is_some() {
                run_capture("chezmoi", &["status", "--exclude", "externals"])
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
    });

    let (chezmoi, data) = finish_chezmoi_check(data_res, src_res, st_res);
    let bundles = chezmoi.bundles.clone();
    let (machine_name, vpns, wg_enabled) = data
        .as_ref()
        .map(|d| {
            let (v, w) = d
                .machines
                .get(&d.machine)
                .map(|m| (m.vpns.clone(), m.wg))
                .unwrap_or_default();
            (d.machine.clone(), v, w)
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
            let tc = check_toolchain(home_ref, bundles_ref, data_ref);
            let fetch = if for_doctor_cli {
                Vec::new()
            } else {
                load_fetch_items(home_ref, bundles_ref, data_ref)
            };
            (sec_pol, tc, fetch)
        });
        let h_reconcile = scope.spawn(move || check_reconcile(home_ref, bundles_ref, data_ref));
        let h_agents = scope.spawn(move || check_agents(home_ref, bundles_ref));
        let h_system = scope.spawn(move || check_system(chezmoi_ref, data_ref));
        let h_herdr = scope.spawn(move || crate::herdr::collect_report_from_data(data_ref, false));

        if for_doctor_cli {
            let h_wg = scope.spawn(move || {
                crate::wg::check_wg_doctor(machine_ref, wg_enabled, vpns_ref, true)
            });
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
                crate::host::collect_bootstrap_report(bundles_ref),
                crate::network::NetworkReport::default(),
                wg_check,
                herdr_rep,
            )
        } else {
            let h_host = scope.spawn(move || crate::host::collect_report(bundles_ref));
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

    let herdr_check = crate::herdr::evaluate_herdr_doctor(&herdr_rep);

    let mut statuses = vec![
        chezmoi.status.as_str(),
        reconcile.status.as_str(),
        secrets.status.as_str(),
        toolchain.status.as_str(),
        shell_git.status.as_str(),
        agents.status.as_str(),
        system.status.as_str(),
    ];
    if let Some(wg_check) = &wg {
        statuses.push(wg_check.status.as_str());
    }
    if let Some(hc) = &herdr_check {
        statuses.push(hc.status.as_str());
    }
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
        checks: DoctorChecks {
            chezmoi,
            reconcile,
            secrets,
            toolchain,
            shell_git,
            agents,
            system,
            wg,
            herdr: herdr_check,
        },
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

pub fn warning_footer_hint(checks: &DoctorChecks) -> &'static str {
    let agents_sync_reconcilable = checks.agents.status == "warn"
        && checks.agents.issues.iter().any(|i| {
            !i.starts_with("gh-agent:") && !i.starts_with("pi: stale binary shadows mise")
        });
    let sync_reconcilable = [
        checks.chezmoi.status.as_str(),
        checks.toolchain.status.as_str(),
        checks.shell_git.status.as_str(),
        checks.system.status.as_str(),
    ]
    .contains(&"warn")
        || agents_sync_reconcilable
        || checks
            .secrets
            .issues
            .iter()
            .any(|i| i.contains("dotfiles sync"))
        || checks
            .wg
            .as_ref()
            .is_some_and(|w| w.issues.iter().any(|i| i.contains("dotfiles sync")))
        || checks
            .herdr
            .as_ref()
            .is_some_and(|h| h.issues.iter().any(|i| i.contains("dotfiles sync")));
    if sync_reconcilable {
        "run `dotfiles sync` to reconcile"
    } else if checks.reconcile.status == "warn" {
        "run `dotfiles reconcile` to reconcile"
    } else {
        "inspect findings above"
    }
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

    // reconcile
    let rec = &report.checks.reconcile;
    let rec_summary = if rec.status == "ok" {
        if rec.state_present && !rec.domains.is_empty() {
            u.dim(&format!("clean{sep}{} domains ok", rec.domains.len()))
        } else {
            u.dim("clean")
        }
    } else {
        let mut parts = Vec::new();
        if !rec.error_domains.is_empty() {
            parts.push(u.red(&format!("{} error", rec.error_domains.len())));
        }
        if !rec.deferred_domains.is_empty() {
            parts.push(u.yellow(&format!("{} deferred", rec.deferred_domains.len())));
        }
        if rec.alma_running_stale {
            parts.push(u.yellow("alma stale"));
        }
        if rec.zotero_skill_stale {
            parts.push(u.yellow("zotero-cli skill stale"));
        }
        if rec.zotero_plugins_stale {
            parts.push(u.yellow("zotero plugins stale"));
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
    u.print_status_row(&rec.status, "reconcile", &rec_summary);
    for issue in &rec.issues {
        u.print_detail(&rec.status, issue);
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
        format!("{} {}", u.dim("policy"), u.yellow("missing"))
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
        tc_parts.push(u.yellow(&format!("pending {}", tc.pending_markers.join(", "))));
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
    if let Some(route) = &sg.sbc_route {
        sg_parts.push(format!("{} {}", u.dim("sbc"), crate::ui::clean_sbc_route(route)));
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
        if !sys.prune_files.is_empty() {
            parts.push(u.yellow(&format!("{} obsolete", sys.prune_files.len())));
        }
        parts.join(&sep)
    };
    u.print_status_row(&sys.status, "system", &sys_summary);
    for issue in &sys.issues {
        u.print_detail(&sys.status, issue);
    }

    // wireguard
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
        } else {
            h_parts.push(u.dim("no peers declared"));
        }
        u.print_status_row(&hc.status, "herdr", &h_parts.join(&sep));
        for issue in &hc.issues {
            u.print_detail(&hc.status, issue);
        }
    }

    if report.status != "ok" {
        let mut statuses = vec![
            cz.status.as_str(),
            rec.status.as_str(),
            sec.status.as_str(),
            tc.status.as_str(),
            sg.status.as_str(),
            ag.status.as_str(),
            sys.status.as_str(),
        ];
        if let Some(wg) = &report.checks.wg {
            statuses.push(wg.status.as_str());
        }
        if let Some(hc) = &report.checks.herdr {
            statuses.push(hc.status.as_str());
        }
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
        if errors > 0 {
            println!(
                "  {} {}  {}",
                u.red(u.glyphs.err),
                u.bold_red(&summary),
                u.dim("inspect findings above")
            );
        } else {
            println!(
                "  {} {}  {}",
                u.yellow(u.glyphs.warn),
                u.bold_yellow(&summary),
                u.dim(warning_footer_hint(&report.checks))
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{find_nested_chezmoidata, load_fetch_items, warning_footer_hint};
    use crate::model::{
        AgentsCheck, ChezmoiCheck, ChezmoiData, DoctorChecks, MachineSpec, ReconcileCheck,
        SecretsCheck, ShellGitCheck, SystemCheck, ToolchainCheck, WgDoctorCheck,
    };
    use std::collections::BTreeMap;
    use std::fs;

    fn clean_checks() -> DoctorChecks {
        DoctorChecks {
            chezmoi: ChezmoiCheck {
                status: "ok".to_string(),
                detail: None,
                machine: Some("laptop".to_string()),
                description: None,
                theme: Some("rose-pine-moon".to_string()),
                bundles: vec![],
                sudo: true,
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
                sbc_route: None,
                issues: vec![],
            },
            agents: AgentsCheck {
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
            herdr: None,
        }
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
            "run `dotfiles sync` to reconcile"
        );

        let mut chezmoi_drift = clean_checks();
        chezmoi_drift.chezmoi.status = "warn".to_string();
        assert_eq!(
            warning_footer_hint(&chezmoi_drift),
            "run `dotfiles sync` to reconcile"
        );

        let mut herdr_missing_peer = clean_checks();
        herdr_missing_peer.herdr = Some(crate::model::HerdrDoctorCheck {
            status: "warn".to_string(),
            installed: true,
            local_bin_symlink_ok: true,
            plugin_ok: true,
            declared_count: 1,
            saved_count: 0,
            enabled_count: 0,
            missing_declared: vec!["imrl".to_string()],
            issues: vec!["missing declared Herdr machine(s): imrl (run `dotfiles network herdr sync`)".to_string()],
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
            saved_count: 0,
            enabled_count: 0,
            missing_declared: vec![],
            issues: vec!["~/.local/bin/herdr symlink missing or broken (run `dotfiles sync`)".to_string()],
        });
        assert_eq!(
            warning_footer_hint(&herdr_missing_symlink),
            "run `dotfiles sync` to reconcile"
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
            "run `dotfiles sync` to reconcile"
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
    fn bootstrap_toml_parsers_match_real_chezmoidata_and_stay_fast() {
        use super::{
            build_bootstrap_snapshot, parse_chezmoi_config_data, parse_machines_toml,
            parse_themes_toml, parse_vpns_toml,
        };
        use std::path::Path;
        use std::time::Instant;

        let sample_cfg = r#"
umask = 0o022
[age]
    identity = "/tmp/fake-key.txt"
[data]
    machine = "laptop" # host selector
    theme = "rose-pine-moon"
"#;
        let (m, t) = parse_chezmoi_config_data(sample_cfg);
        assert_eq!(m, "laptop");
        assert_eq!(t, "rose-pine-moon");

        let data_dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../.chezmoidata");
        let machines = parse_machines_toml(
            &fs::read_to_string(data_dir.join("machines.toml")).expect("machines.toml"),
        );
        let laptop = machines.get("laptop").expect("laptop machine");
        assert!(laptop.wg);
        assert!(laptop.alma);
        assert_eq!(laptop.vpns, vec!["um".to_string()]);
        assert_eq!(
            laptop.herdr_machines,
            vec!["workstation".to_string(), "imrl".to_string()]
        );
        assert!(laptop.bundles.iter().any(|b| b == "laptop"));
        let workstation = machines.get("workstation").expect("workstation machine");
        assert!(workstation.alma);
        assert_eq!(workstation.herdr_machines, vec!["imrl".to_string()]);
        assert!(machines.get("vps").is_some_and(|v| !v.alma));
        assert!(machines.get("container").is_some_and(|c| c.is_virtual));

        let vpns = parse_vpns_toml(
            &fs::read_to_string(data_dir.join("vpns.toml")).expect("vpns.toml"),
        );
        let um = vpns.get("um").expect("um vpn");
        assert_eq!(um.provider, "ivanti-nc");
        assert_eq!(um.campus_ssh_host, "imrl");

        let mut schemes = BTreeMap::new();
        let mut themes = BTreeMap::new();
        for file in ["themes-rose-pine.toml", "themes-catppuccin.toml"] {
            parse_themes_toml(
                &fs::read_to_string(data_dir.join(file)).expect(file),
                &mut schemes,
                &mut themes,
            );
        }
        assert!(schemes.contains_key("rose-pine"));
        assert!(schemes.contains_key("catppuccin"));
        for slug in [
            "rose-pine",
            "rose-pine-moon",
            "rose-pine-dawn",
            "catppuccin-mocha",
            "catppuccin-macchiato",
            "catppuccin-frappe",
            "catppuccin-latte",
        ] {
            let spec = themes.get(slug).unwrap_or_else(|| panic!("missing theme {slug}"));
            assert!(spec.fzf.bg.starts_with('#'), "{slug} fzf.bg missing");
            assert!(spec.starship.primary.starts_with('#'), "{slug} primary missing");
        }
        let moon = themes.get("rose-pine-moon").expect("rose-pine-moon");
        assert_eq!(moon.fzf.bg, "#232136");
        assert_eq!(moon.starship.primary, "#c4a7e7");

        let t0 = Instant::now();
        let snap = build_bootstrap_snapshot();
        let elapsed = t0.elapsed();
        assert_eq!(snap.report.status, "pending");
        assert!(
            elapsed.as_millis() < 50,
            "build_bootstrap_snapshot() took {}ms (expected <50ms)",
            elapsed.as_millis()
        );
    }

    #[test]
    fn load_fetch_items_selects_alma_server_on_alma_enabled_hosts() {
        let mut data = ChezmoiData {
            machine: "workstation".to_string(),
            ..ChezmoiData::default()
        };
        data.machines.insert(
            "workstation".to_string(),
            MachineSpec {
                alma: true,
                ..MachineSpec::default()
            },
        );
        data.machines.insert(
            "vps".to_string(),
            MachineSpec {
                alma: false,
                ..MachineSpec::default()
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
        let ws_items = load_fetch_items(&tmp, &[], Some(&data));
        let alma_ws = ws_items
            .iter()
            .find(|i| i.id == "alma-server")
            .expect("alma-server fetch item");
        assert!(alma_ws.selected);

        data.machine = "vps".to_string();
        let vps_items = load_fetch_items(&tmp, &[], Some(&data));
        let alma_vps = vps_items
            .iter()
            .find(|i| i.id == "alma-server")
            .expect("alma-server fetch item");
        assert!(!alma_vps.selected);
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

        let repo_root = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("..");
        let lid_src = repo_root.join("system/laptop/etc/systemd/logind.conf.d/10-dotfiles-lid.conf");
        let lid_bytes = fs::read(&lid_src).expect("read 10-dotfiles-lid.conf");
        let digest = super::compute_logind_manifest_sha256(&[(
            "/etc/systemd/logind.conf.d/10-dotfiles-lid.conf",
            lid_bytes.as_slice(),
        )])
        .expect("logind digest");
        let expected_digest = super::sha256_hex(
            format!(
                "/etc/systemd/logind.conf.d/10-dotfiles-lid.conf={}",
                super::sha256_hex(&lid_bytes)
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
    fn run_capture_timeout_does_not_hang_when_grandchild_inherits_pipes() {
        const ITERS: usize = 20;
        let count_pipe_fds = || -> usize {
            fs::read_dir("/proc/self/fd")
                .map(|entries| {
                    entries
                        .flatten()
                        .filter(|ent| {
                            fs::read_link(ent.path())
                                .ok()
                                .is_some_and(|p| p.to_string_lossy().starts_with("pipe:"))
                        })
                        .count()
                })
                .unwrap_or(0)
        };
        let pipes_before = count_pipe_fds();
        let t0 = std::time::Instant::now();
        for _ in 0..ITERS {
            let res = super::run_capture_timeout(
                "sh",
                &["-c", "(sleep 2) >/dev/stdout 2>/dev/stderr & echo done; exit 0"],
                std::time::Duration::from_millis(250),
            );
            let (rc, out, _err) = res.expect("child exited cleanly before deadline");
            assert_eq!(rc, 0);
            assert_eq!(out, "done");
        }
        let elapsed = t0.elapsed();
        let pipes_after = count_pipe_fds();
        assert!(
            elapsed < std::time::Duration::from_millis(1200),
            "run_capture_timeout hung waiting on grandchild pipe: {elapsed:?}"
        );
        // 20 calls leaking 1-2 pipes each would keep +20..+40 pipe fds open for 2s;
        // single-threaded non-blocking poll drops both pipes immediately on child exit.
        assert!(
            pipes_after < pipes_before + ITERS,
            "pipe fds leaked across {ITERS} calls: before={pipes_before}, after={pipes_after}"
        );
    }

    #[test]
    fn check_reconcile_detects_physical_staleness_and_ledger_state() {
        use crate::model::{BundleSpec, MiseToolSpec};
        use std::os::unix::fs::PermissionsExt;

        let base = std::env::temp_dir().join(format!("dotfiles-reconcile-audit-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(&base).unwrap();

        // Build minimal ChezmoiData selecting dev + desktop and mise tool `agy`.
        let mut data = ChezmoiData {
            machine: "workstation".to_string(),
            ..Default::default()
        };
        data.bundles.insert(
            "dev".to_string(),
            BundleSpec {
                mise: vec!["agy".to_string()],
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
        let bundles = vec!["dev".to_string(), "desktop".to_string()];
        let xdg_state = base.join(".local/state");
        let xdg_data = base.join(".local/share");

        // 1. Clean home -> ok.
        let clean = super::check_reconcile_with_xdg(&base, &xdg_state, &xdg_data, &bundles, Some(&data));
        assert_eq!(clean.status, "ok", "{clean:?}");
        assert!(!clean.zotero_skill_stale);
        assert!(!clean.zotero_plugins_stale);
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

        // 3. Stale Zotero plugin .xpi when not inside jail.
        if std::env::var("DOTFILES_AGENT_JAIL").as_deref() != Ok("1") {
            let zotero_root = base.join(".zotero/zotero");
            let prof_dir = zotero_root.join("abc.default");
            fs::create_dir_all(prof_dir.join("extensions")).unwrap();
            fs::write(
                zotero_root.join("profiles.ini"),
                "[Profile0]\nName=default\nIsRelative=1\nPath=abc.default\nDefault=1\n",
            )
            .unwrap();
            let src_xpi = base.join(".local/opt/dotfiles/better-bibtex/current/better-bibtex.xpi");
            fs::create_dir_all(src_xpi.parent().unwrap()).unwrap();
            fs::write(&src_xpi, b"new-xpi-bytes").unwrap();
            fs::write(
                prof_dir.join("extensions/better-bibtex@iris-advies.com.xpi"),
                b"old-xpi-bytes",
            )
            .unwrap();
            let audit2 =
                super::check_reconcile_with_xdg(&base, &xdg_state, &xdg_data, &bundles, Some(&data));
            assert!(audit2.zotero_plugins_stale, "{audit2:?}");
        }

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn collect_cgroup_pids_walks_child_cgroups_recursively() {
        let base = std::env::temp_dir().join(format!("dotfiles-cg-walk-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        let child = base.join("nested/payload");
        fs::create_dir_all(&child).unwrap();
        fs::write(base.join("cgroup.procs"), "101\n").unwrap();
        fs::write(child.join("cgroup.procs"), "202\n303\n").unwrap();

        let mut pids = std::collections::BTreeSet::new();
        super::collect_cgroup_pids(&base, 0, &mut pids);
        assert_eq!(pids, std::collections::BTreeSet::from([101, 202, 303]));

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
}
