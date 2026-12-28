use super::policy::{
    detect_runtime_dir, overlaps_protected, protected_nonwritable_roots, protected_secret_roots,
    resolve, validate_ro_target, validate_rw_target, validate_unix_socket,
};
use crate::model::{PolicyFile, PolicySecrets};
use anyhow::{Context, Result, ensure};
use serde::Serialize;
use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

const PRE_COMMIT: &str = ".cache/dotfiles-agent-pre-commit";

#[derive(Default, Serialize)]
pub struct Access {
    pub mask_gh: bool,
    pub allow_herdr: bool,
    pub allow_ssh: bool,
    pub allow_x11: bool,
}

#[derive(Default, Serialize)]
pub struct JailPlan {
    #[serde(skip)]
    home: PathBuf,
    workspace: PathBuf,
    repo_root: Option<PathBuf>,
    home_allowlist: bool,
    agent: Option<String>,
    extra_ro: Vec<PathBuf>,
    extra_rw: Vec<PathBuf>,
    ro_dirs: Vec<PathBuf>,
    ro_files: Vec<PathBuf>,
    rw_dirs: Vec<PathBuf>,
    rw_files: Vec<PathBuf>,
    ro_overrides: Vec<PathBuf>,
    ro_empty_dirs: Vec<PathBuf>,
    hide_home_dirs: Vec<PathBuf>,
    masked_dirs: Vec<PathBuf>,
    #[serde(skip)]
    post_mask_rw_dirs: Vec<PathBuf>,
    masked_files: Vec<PathBuf>,
    #[serde(skip)]
    hide_system_dirs: Vec<PathBuf>,
    #[serde(skip)]
    runtime_dir: Option<PathBuf>,
    allowed_sockets: Vec<PathBuf>,
    #[serde(flatten)]
    pub access: Access,
    #[serde(skip)]
    gh_agent_dir: PathBuf,
    gh_agent_active: bool,
    pub blocked_tcp_ports: Vec<u16>,
}

struct GitContext {
    root: PathBuf,
    gitfile: Option<PathBuf>,
    git: PathBuf,
    common: PathBuf,
}

fn regular(path: &Path) -> bool {
    path.symlink_metadata().is_ok_and(|m| m.is_file())
}

fn git_pointer(dir: &Path, name: &str) -> Option<PathBuf> {
    let path = dir.join(name);
    if !regular(&path) {
        return None;
    }
    let contents = fs::read_to_string(path).ok()?;
    let target = contents.trim();
    if target.is_empty() {
        return None;
    }
    dir.join(target).canonicalize().ok()
}

fn git_context_at(root: &Path, dot_git: PathBuf, meta: fs::Metadata) -> Option<GitContext> {
    let root = root.to_owned();
    if meta.is_dir() {
        return Some(GitContext {
            root,
            git: dot_git.clone(),
            common: dot_git,
            gitfile: None,
        });
    }
    // lstat: a symlink, device or FIFO must never be followed as a gitfile.
    if !meta.is_file() {
        return None;
    }
    let contents = fs::read_to_string(&dot_git).ok()?;
    let target = contents
        .lines()
        .next()?
        .trim()
        .strip_prefix("gitdir:")?
        .trim();
    if target.is_empty() {
        return None;
    }
    let git = root.join(target).canonicalize().ok()?;
    if !git.is_dir() {
        return None;
    }
    let common = git_pointer(&git, "commondir").filter(|p| p.is_dir());
    let common = if git.starts_with(&root) {
        common
            .filter(|p| p.starts_with(&root))
            .unwrap_or_else(|| git.clone())
    } else {
        // Only host-created linked worktrees may authorize mounts outside the
        // checkout. Require both sides of the relationship, not just .git.
        let common = common?;
        if git.parent()? != common.join("worktrees")
            || !common.join("HEAD").is_file()
            || !git.join("HEAD").is_file()
            || git_pointer(&git, "gitdir")? != dot_git.canonicalize().ok()?
        {
            return None;
        }
        common
    };
    Some(GitContext {
        root,
        gitfile: Some(dot_git),
        git,
        common,
    })
}

fn resolve_git_context(workspace: &Path, home: Option<&Path>) -> Option<GitContext> {
    let workspace = workspace.canonicalize().ok()?;
    let home = home.and_then(|p| p.canonicalize().ok());
    let dev = workspace.symlink_metadata().ok()?.dev();
    for root in workspace.ancestors() {
        if Some(root) == home.as_deref() || root.symlink_metadata().ok()?.dev() != dev {
            break;
        }
        let dot_git = root.join(".git");
        if let Ok(meta) = dot_git.symlink_metadata() {
            return git_context_at(root, dot_git, meta);
        }
    }
    None
}

// Only descend through real directories. An unreadable sibling must not
// prevent us from locking the remaining checkouts in a project collection.
fn child_git_contexts(parent: &Path, home: &Path, depth: usize) -> Vec<GitContext> {
    let mut contexts = Vec::new();
    let Ok(entries) = fs::read_dir(parent) else {
        return contexts;
    };
    for entry in entries.flatten() {
        let child = entry.path();
        if child == home
            || entry.file_name() == ".git"
            || !entry.file_type().is_ok_and(|ty| ty.is_dir())
        {
            continue;
        }
        let dot_git = child.join(".git");
        if let Ok(meta) = dot_git.symlink_metadata()
            && let Some(context) = git_context_at(&child, dot_git, meta)
        {
            contexts.push(context);
        }
        if depth > 1 {
            contexts.extend(child_git_contexts(&child, home, depth - 1));
        }
    }
    contexts.sort_by(|a, b| a.root.cmp(&b.root));
    contexts
}

impl JailPlan {
    fn add_checkout(&mut self, checkout: &Path, protected: &[PathBuf]) -> Option<PathBuf> {
        let root = resolve_git_context(checkout, Some(&self.home)).map(|context| {
            let root = context.root.clone();
            if root != checkout && !overlaps_protected(&root, &self.home, protected) {
                self.ro_dirs.push(root.clone());
            }
            self.add_checkout_context(checkout, context, protected);
            root
        });
        // A containing repository doesn't cover independent clones or worktrees below it.
        for context in child_git_contexts(checkout, &self.home, 2) {
            self.add_checkout_context(checkout, context, protected);
        }
        root
    }

    fn add_checkout_context(
        &mut self,
        checkout: &Path,
        context: GitContext,
        protected: &[PathBuf],
    ) {
        let GitContext {
            root: _,
            gitfile,
            git,
            common,
        } = context;
        let linked = gitfile.is_some();
        if let Some(path) = gitfile {
            self.ro_overrides.push(path);
            for name in ["commondir", "gitdir"] {
                let path = git.join(name);
                if regular(&path) {
                    self.ro_overrides.push(path);
                }
            }
        }
        if !git.starts_with(checkout) && !overlaps_protected(&git, &self.home, protected) {
            self.rw_dirs.push(git.clone());
        }
        if linked
            && common != git
            && !common.starts_with(checkout)
            && !overlaps_protected(&common, &self.home, protected)
        {
            // Never grant writes to the whole common dir or sibling worktrees.
            for name in ["objects", "refs", "logs"] {
                let path = common.join(name);
                if path.symlink_metadata().is_ok_and(|m| m.is_dir()) {
                    self.rw_dirs.push(path);
                }
            }
            let info = common.join("info");
            if info.symlink_metadata().is_ok_and(|m| m.is_dir()) {
                self.ro_dirs.push(info);
            }
            for name in ["HEAD", "config", "packed-refs"] {
                let path = common.join(name);
                if regular(&path) {
                    self.ro_files.push(path);
                }
            }
        }
        for dir in std::iter::once(&git).chain((common != git).then_some(&common)) {
            for name in ["hooks", "config", "config.worktree"] {
                let path = dir.join(name);
                if path.exists() {
                    self.ro_overrides.push(path);
                } else if name == "hooks" {
                    self.ro_empty_dirs.push(path);
                }
            }
        }
    }

    fn add_ssh(&mut self, secrets: &PolicySecrets) {
        let Ok(children) = fs::read_dir(self.home.join(".ssh")) else {
            return;
        };
        let mut children: Vec<_> = children.flatten().map(|entry| entry.path()).collect();
        children.sort();
        for child in children {
            let name = child.file_name().unwrap().to_string_lossy();
            let public =
                name.ends_with(".pub") || secrets.ssh_public_names.iter().any(|n| n == &name);
            if child.is_dir() {
                if secrets.ssh_public_dirs.iter().any(|n| n == &name) {
                    if self.access.allow_ssh {
                        self.ro_dirs.push(child);
                    }
                } else if !public {
                    self.masked_dirs.push(child);
                }
            } else if !public {
                self.masked_files.push(child);
            } else if self.access.allow_ssh {
                self.ro_files.push(child);
            }
        }
    }

    fn add_sockets(&mut self, env: &BTreeMap<String, String>) {
        if let (Some(dir), Some(display)) = (&self.runtime_dir, env.get("WAYLAND_DISPLAY"))
            && let Some(socket) = validate_unix_socket(&dir.join(display), Some(dir))
        {
            self.allowed_sockets.push(socket);
        }
        for (allow, key) in [
            (self.access.allow_ssh, "SSH_AUTH_SOCK"),
            (self.access.allow_herdr, "HERDR_SOCKET_PATH"),
        ] {
            if allow
                && let Some(raw) = env.get(key)
                && let Some(socket) = validate_unix_socket(Path::new(raw), None)
            {
                self.allowed_sockets.push(socket);
            }
        }
    }

    fn deduplicate(&mut self) {
        // Preserve first occurrence: bwrap applies mounts in argument order.
        for list in [
            &mut self.ro_dirs,
            &mut self.ro_files,
            &mut self.rw_dirs,
            &mut self.rw_files,
            &mut self.ro_overrides,
            &mut self.ro_empty_dirs,
            &mut self.hide_home_dirs,
            &mut self.masked_dirs,
            &mut self.post_mask_rw_dirs,
            &mut self.masked_files,
            &mut self.hide_system_dirs,
            &mut self.allowed_sockets,
        ] {
            let mut seen = HashSet::new();
            list.retain(|p| seen.insert(p.clone()));
        }
    }
}

pub fn expand_home(path: &Path, home: &Path) -> PathBuf {
    path.strip_prefix("~")
        .map_or_else(|_| path.to_owned(), |rest| home.join(rest))
}

fn present_or_parent(path: &Path) -> bool {
    path.exists() || path.parent().is_some_and(Path::is_dir)
}

#[allow(clippy::too_many_arguments)]
pub fn collect_plan(
    home: &Path,
    workspace: &Path,
    extra_rw: &[PathBuf],
    extra_ro: &[PathBuf],
    agent: Option<&str>,
    policy: &PolicyFile,
    access: Access,
    env: &BTreeMap<String, String>,
) -> Result<JailPlan> {
    let home = home.canonicalize().context("cannot resolve $HOME")?;
    let workspace = expand_home(workspace, &home);
    ensure!(
        workspace.is_dir(),
        "workspace must be a directory: {}",
        workspace.display()
    );
    let workspace = workspace.canonicalize()?;
    let jail = &policy.jail;
    let runtime_dir = detect_runtime_dir(env);
    let protected = protected_nonwritable_roots(&home, policy, runtime_dir.as_deref(), env);
    validate_rw_target(&workspace, "workspace", &home, &protected)?;
    let mut checkouts = vec![workspace.clone()];
    for raw in extra_rw {
        let path = resolve(&expand_home(raw, &home))?;
        validate_rw_target(&path, "--rw", &home, &protected)?;
        if path.exists() {
            ensure!(
                path.is_dir(),
                "--rw target must be a directory, not a file: {}",
                path.display()
            );
            if !checkouts.contains(&path) {
                checkouts.push(path);
            }
        }
    }
    let gh_agent_dir = home.join(&jail.gh_agent_dir);
    let gh_agent_active =
        !access.mask_gh && gh_agent_dir.symlink_metadata().is_ok_and(|m| m.is_dir());
    let mut plan = JailPlan {
        home: home.clone(),
        workspace,
        home_allowlist: true,
        runtime_dir,
        agent: agent.map(str::to_owned),
        access,
        gh_agent_dir,
        gh_agent_active,
        extra_rw: checkouts[1..].to_vec(),
        rw_dirs: checkouts.clone(),
        blocked_tcp_ports: jail.blocked_tcp_ports.clone(),
        ..Default::default()
    };
    let secrets = protected_secret_roots(&home, policy, plan.runtime_dir.as_deref());
    if !extra_ro.is_empty() {
        for raw in extra_ro {
            let path = resolve(&expand_home(raw, &home))?;
            validate_ro_target(&path, "--ro", &home, &secrets)?;
            if path.exists() {
                ensure!(
                    path.is_dir(),
                    "--ro target must be a directory, not a file: {}",
                    path.display()
                );
                if !plan.extra_ro.contains(&path) {
                    plan.extra_ro.push(path);
                }
            }
        }
    }
    let under_home = |rel: &String| home.join(rel);
    let non_dir = |p: &PathBuf| p.exists() && !p.is_dir();
    plan.ro_dirs.extend(
        jail.home_ro_dirs
            .iter()
            .map(under_home)
            .filter(|p| p.is_dir()),
    );
    for path in jail.home_ro_files.iter().map(under_home) {
        validate_ro_target(&path, "home_ro_files", &home, &secrets)?;
        if path.is_file() {
            validate_ro_target(&resolve(&path)?, "home_ro_files", &home, &secrets)?;
            plan.ro_files.push(path);
        }
    }
    if gh_agent_active {
        plan.ro_dirs.push(plan.gh_agent_dir.clone());
    }

    plan.rw_dirs.extend(
        jail.common_rw_dirs
            .iter()
            .map(under_home)
            .filter(|p| p.exists()),
    );
    let config_root = resolve(&home.join(".config")).unwrap_or_else(|_| home.join(".config"));
    for raw in &jail.machine_rw_dirs {
        if let Ok(path) = expand_home(Path::new(raw), &home).canonicalize()
            && !overlaps_protected(&path, &home, &protected)
            && !path.starts_with(&config_root)
        {
            plan.rw_dirs.push(path);
        }
    }
    let cfg = agent.and_then(|name| jail.agents.get(name));
    if let Some(cfg) = cfg {
        plan.rw_dirs
            .extend(cfg.rw_dirs.iter().map(under_home).filter(|p| p.exists()));
        plan.rw_files
            .extend(cfg.rw_files.iter().map(under_home).filter(non_dir));
    }
    // A bind of a descendant (or an alias) would escape masks on its parent.
    for path in plan
        .ro_dirs
        .iter()
        .chain(&plan.rw_dirs)
        .chain(&plan.rw_files)
    {
        let target = resolve(path)?;
        ensure!(
            !secrets.iter().any(|root| target.starts_with(root)),
            "bind overlaps protected path: {}",
            path.display()
        );
    }
    plan.add_ssh(&policy.secrets);
    for (index, checkout) in checkouts.iter().enumerate() {
        let root = plan.add_checkout(checkout, &protected);
        if index == 0 {
            plan.repo_root = root;
        }
    }
    // Built-in caches and agent state can legitimately overlap credential
    // masks, but must not expose jail defaults or host execution paths via
    // writable parents, symlink aliases or relocated XDG directories.
    let write_roots = super::policy::protected_write_roots(&home, env);
    for dir in plan.rw_dirs.iter().chain(&plan.rw_files) {
        validate_rw_target(&resolve(dir)?, "writable bind", &home, &write_roots)?;
    }
    plan.ro_dirs.extend(plan.extra_ro.iter().cloned());
    // Compute masks AFTER all RW/RO mounts (including SSH public dirs, checkouts,
    // and --ro) are finalized so absent credentials, symlinked mount aliases, and
    // atomic host replacements under ANY exposed directory (RW or RO) are isolated
    // via parent-dir `--tmpfs`.
    let exposed_roots: Vec<(PathBuf, PathBuf)> = plan
        .rw_dirs
        .iter()
        .chain(&plan.ro_dirs)
        .map(|root| {
            let resolved = resolve(root).unwrap_or_else(|_| root.clone());
            (root.clone(), resolved)
        })
        .collect();
    let exposed_aliases = |p: &Path| -> Vec<PathBuf> {
        let p_res = resolve(p).unwrap_or_else(|_| p.to_path_buf());
        let mut out = Vec::new();
        for (root, root_res) in &exposed_roots {
            if p.starts_with(root) && p != root {
                out.push(p.to_path_buf());
            }
            if p_res.starts_with(root_res)
                && p_res != *root_res
                && let Ok(rel) = p_res.strip_prefix(root_res)
            {
                let mapped = root.join(rel);
                if !out.contains(&mapped) {
                    out.push(mapped);
                }
            }
        }
        out
    };
    for cand in policy
        .secrets
        .masked_dirs
        .iter()
        .map(under_home)
        .chain([home.join(".config/gh")])
    {
        let aliases = exposed_aliases(&cand);
        if cand.is_dir() || !aliases.is_empty() {
            plan.masked_dirs.push(cand);
            plan.masked_dirs.extend(aliases);
        }
    }
    let gh_hosts = plan
        .access
        .mask_gh
        .then(|| plan.gh_agent_dir.join("hosts.yml"));
    for cand in policy
        .secrets
        .masked_files
        .iter()
        .map(under_home)
        .chain(gh_hosts)
        .filter(|p| {
            !cfg.is_some_and(|c| c.own_auth_files.iter().any(|rel| home.join(rel) == *p))
        })
    {
        let aliases = exposed_aliases(&cand);
        if non_dir(&cand) || !aliases.is_empty() {
            plan.masked_files.push(cand);
            plan.masked_files.extend(aliases);
        }
    }
    // File bind-mounts (`--ro-bind /dev/null <file>`) do NOT survive host-side
    // atomic `rename()` replacements inside a shared host directory (RW or RO).
    // Isolate the entire credential-bearing parent directory with `--tmpfs` instead,
    // and selectively re-expose explicitly safe non-secret HF cache subdirectories.
    let hf_cache = home.join(".cache/huggingface");
    let mut parent_masks = Vec::new();
    for file in &plan.masked_files {
        for mapped in exposed_aliases(file) {
            if let Some(parent) = mapped.parent()
                && parent != home
            {
                parent_masks.push(parent.to_path_buf());
            }
        }
    }
    plan.masked_dirs.extend(parent_masks);
    if plan.masked_dirs.contains(&hf_cache) && plan.rw_dirs.contains(&home.join(".cache")) {
        for sub in ["hub", "datasets", "assets", "xet", "modules"] {
            let dir = hf_cache.join(sub);
            if dir.symlink_metadata().is_ok_and(|m| m.is_dir())
                && let Ok(resolved) = resolve(&dir)
                && !overlaps_protected(&resolved, &home, &protected)
            {
                plan.post_mask_rw_dirs.push(dir);
            }
        }
    }
    // Reapply nested read-only mounts after all writable parents, but
    // before the more specific Git locks (including linked worktrees).
    let nested = plan
        .extra_ro
        .iter()
        .filter(|path| plan.rw_dirs.iter().any(|dir| path.starts_with(dir)))
        .cloned();
    plan.ro_overrides.splice(..0, nested);
    plan.hide_system_dirs.extend(
        jail.hide_system_dirs
            .iter()
            .map(PathBuf::from)
            .filter(|p| p.is_dir()),
    );
    plan.hide_home_dirs.extend(
        jail.hide_home_dirs
            .iter()
            .map(under_home)
            .filter(|p| present_or_parent(p)),
    );
    if let Some(raw) = env.get("PRE_COMMIT_HOME").filter(|s| !s.is_empty()) {
        let path = resolve(&expand_home(Path::new(raw), &home))?;
        if path != home
            && path.starts_with(&home)
            && path != resolve(&home.join(PRE_COMMIT))?
            && present_or_parent(&path)
        {
            plan.hide_home_dirs.push(path);
        }
    }
    plan.add_sockets(env);
    plan.deduplicate();
    Ok(plan)
}

pub fn prepare_sandbox_env(
    plan: &JailPlan,
    base_env: &BTreeMap<String, String>,
) -> BTreeMap<String, String> {
    let mut env = base_env.clone();
    env.insert("DOTFILES_AGENT_JAIL".into(), "1".into());
    env.insert(
        "GH_CONFIG_DIR".into(),
        plan.gh_agent_dir.display().to_string(),
    );
    for (key, rel) in [
        ("PRE_COMMIT_HOME", PRE_COMMIT),
        ("LLS_LOG_PATH", ".cache/dotfiles-agent-lua-ls/log"),
        ("LLS_META_PATH", ".cache/dotfiles-agent-lua-ls/meta"),
    ] {
        env.insert(key.into(), plan.home.join(rel).display().to_string());
    }
    for key in [
        "GH_TOKEN",
        "GITHUB_TOKEN",
        "GH_ENTERPRISE_TOKEN",
        "GITHUB_ENTERPRISE_TOKEN",
        "DBUS_SESSION_BUS_ADDRESS",
        "BW_SESSION",
        "SOPS_AGE_KEY",
        "SOPS_AGE_KEY_FILE",
        "SOPS_AGE_RECIPIENTS",
        "AGE_IDENTITIES",
        "AGE_IDENTITY_FILE",
    ] {
        env.remove(key);
    }
    for (agent, key, rel) in [
        ("claude", "CLAUDE_CONFIG_DIR", ".claude"),
        ("pi", "PI_CODING_AGENT_DIR", ".pi/agent"),
    ] {
        if plan.agent.as_deref() == Some(agent) {
            env.entry(key.into())
                .or_insert_with(|| plan.home.join(rel).display().to_string());
        }
    }
    for (allow, keys) in [
        (
            plan.access.allow_herdr,
            ["HERDR_SOCKET_PATH", "HERDR_SOCKET"],
        ),
        (plan.access.allow_ssh, ["SSH_AUTH_SOCK", "SSH_AGENT_PID"]),
        (plan.access.allow_x11, ["DISPLAY", "XAUTHORITY"]),
    ] {
        if !allow {
            for key in keys {
                env.remove(key);
            }
        }
    }
    env
}

/// Safely pre-create absent secret mountpoints inside writable parent dirs (e.g. ~/.cache)
/// right before executing bwrap so post-launch secrets never appear inside long-lived jails
/// and bwrap does not create 0755/0444 host stubs that break host tools.
pub fn stage_absent_rw_masks(plan: &JailPlan) -> Result<()> {
    use std::fs::{DirBuilder, OpenOptions};
    use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};

    fn ensure_dir_chain(root: &Path, target_dir: &Path, leaf_mode: u32) -> Result<()> {
        let Ok(rel) = target_dir.strip_prefix(root) else {
            return Ok(());
        };
        let mut cur = root.to_path_buf();
        let comps: Vec<_> = rel.components().collect();
        for (idx, comp) in comps.iter().enumerate() {
            cur.push(comp);
            match fs::symlink_metadata(&cur) {
                Ok(meta) => {
                    ensure!(
                        !meta.is_symlink() && meta.is_dir(),
                        "unsafe non-directory or symlink at masked mountpoint {}",
                        cur.display()
                    );
                }
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                    let mode = if idx + 1 == comps.len() { leaf_mode } else { 0o700 };
                    DirBuilder::new().mode(mode).create(&cur)?;
                }
                Err(e) => return Err(e.into()),
            }
        }
        Ok(())
    }

    for dir in &plan.masked_dirs {
        let Some(exposed_root) = plan
            .rw_dirs
            .iter()
            .chain(&plan.ro_dirs)
            .find(|r| r.starts_with(&plan.home) && dir.starts_with(r) && dir != *r)
        else {
            continue;
        };
        if dir.symlink_metadata().is_err() {
            ensure_dir_chain(exposed_root, dir, 0o700)?;
        }
    }
    for file in &plan.masked_files {
        // When a masked file's parent directory is already covered by a private tmpfs
        // in `masked_dirs`, bwrap creates any file mountpoint inside that tmpfs without
        // touching the host filesystem (and without leaving bogus empty credential stubs).
        if plan.masked_dirs.iter().any(|d| file.starts_with(d)) {
            continue;
        }
        let Some(exposed_root) = plan
            .rw_dirs
            .iter()
            .chain(&plan.ro_dirs)
            .find(|r| r.starts_with(&plan.home) && file.starts_with(r) && file != *r)
        else {
            continue;
        };
        match fs::symlink_metadata(file) {
            Ok(meta) => {
                ensure!(
                    !meta.is_symlink() && !meta.is_dir(),
                    "unsafe masked file mountpoint {}",
                    file.display()
                );
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                if let Some(parent) = file.parent() {
                    ensure_dir_chain(exposed_root, parent, 0o700)?;
                }
                match OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .mode(0o600)
                    .custom_flags(libc::O_NOFOLLOW)
                    .open(file)
                {
                    Ok(_) => {}
                    Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
                    Err(e) => return Err(e.into()),
                }
            }
            Err(e) => return Err(e.into()),
        }
    }
    Ok(())
}

pub fn build_bwrap_argv(
    plan: &JailPlan,
    cmd: &[String],
    env: &BTreeMap<String, String>,
) -> Vec<String> {
    let mut argv = Vec::from(
        [
            "bwrap",
            "--die-with-parent",
            "--unshare-pid",
            "--ro-bind",
            "/",
            "/",
            "--dev",
            "/dev",
            "--proc",
            "/proc",
            "--tmpfs",
            "/tmp",
        ]
        .map(String::from),
    );
    let bind = |flag: &str, path: &Path| {
        [
            flag.to_owned(),
            path.display().to_string(),
            path.display().to_string(),
        ]
    };
    if let Some(dir) = &plan.runtime_dir {
        argv.extend(["--tmpfs".into(), dir.display().to_string()]);
    }
    let x11 = Path::new("/tmp/.X11-unix");
    if plan.access.allow_x11 && env.get("DISPLAY").is_some_and(|s| !s.is_empty()) && x11.is_dir() {
        argv.extend(bind("--ro-bind", x11));
    }
    argv.extend(["--tmpfs".into(), plan.home.display().to_string()]);
    for path in plan.ro_dirs.iter().chain(&plan.ro_files) {
        argv.extend(bind("--ro-bind", path));
    }
    for path in plan
        .rw_dirs
        .iter()
        .chain(&plan.rw_files)
        .chain(plan.allowed_sockets.iter().filter(|p| p.exists()))
    {
        argv.extend(bind("--bind", path));
    }
    // Apply negative permissions after all parent mounts, never before them.
    for path in &plan.ro_overrides {
        argv.extend(bind("--ro-bind", path));
    }
    for path in &plan.ro_empty_dirs {
        argv.extend([
            "--tmpfs".into(),
            path.display().to_string(),
            "--remount-ro".into(),
            path.display().to_string(),
        ]);
    }
    for path in &plan.hide_system_dirs {
        argv.extend(["--tmpfs".into(), path.display().to_string()]);
    }
    let mounted = |path: &&PathBuf| {
        plan.ro_dirs
            .iter()
            .chain(&plan.rw_dirs)
            .chain(&plan.ro_files)
            .chain(&plan.rw_files)
            .any(|root| path.starts_with(root))
    };
    for path in plan
        .hide_home_dirs
        .iter()
        .chain(&plan.masked_dirs)
        .filter(mounted)
    {
        argv.extend(["--tmpfs".into(), path.display().to_string()]);
    }
    for path in &plan.post_mask_rw_dirs {
        argv.extend(bind("--bind", path));
    }
    for path in plan.masked_files.iter().filter(mounted) {
        argv.extend([
            "--ro-bind".into(),
            "/dev/null".into(),
            path.display().to_string(),
        ]);
    }
    argv.extend([
        "--chdir".into(),
        plan.workspace.display().to_string(),
        "--".into(),
    ]);
    argv.extend_from_slice(cmd);
    argv
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn masks_apply_to_individual_file_binds() {
        let files: Vec<PathBuf> = ["/fixture/read", "/fixture/write"]
            .map(PathBuf::from)
            .into();
        let plan = JailPlan {
            ro_files: vec![files[0].clone()],
            rw_files: vec![files[1].clone()],
            masked_files: files.clone(),
            ..Default::default()
        };
        let argv = build_bwrap_argv(&plan, &[], &BTreeMap::new());
        for file in files {
            assert!(
                argv.windows(3)
                    .any(|args| args == ["--ro-bind", "/dev/null", file.to_str().unwrap()])
            );
        }
    }

    #[test]
    fn child_env_is_scoped_without_overwriting_agent_config() {
        let plan = JailPlan {
            home: "/fixture".into(),
            gh_agent_dir: "/fixture/gh".into(),
            agent: Some("pi".into()),
            ..Default::default()
        };
        let base = [
            "GH_TOKEN",
            "BW_SESSION",
            "SOPS_AGE_KEY",
            "SOPS_AGE_KEY_FILE",
            "SOPS_AGE_RECIPIENTS",
            "AGE_IDENTITIES",
            "AGE_IDENTITY_FILE",
            "SSH_AUTH_SOCK",
            "HERDR_SOCKET",
            "DISPLAY",
            "PI_CODING_AGENT_DIR",
        ]
        .map(|key| (key.into(), "host".into()))
        .into();
        let env = prepare_sandbox_env(&plan, &base);
        assert_eq!(
            env["LLS_LOG_PATH"],
            "/fixture/.cache/dotfiles-agent-lua-ls/log"
        );
        assert_eq!(
            env["LLS_META_PATH"],
            "/fixture/.cache/dotfiles-agent-lua-ls/meta"
        );
        assert_eq!(env["PI_CODING_AGENT_DIR"], "host");
        assert_eq!(env["GH_CONFIG_DIR"], "/fixture/gh");
        assert_eq!(
            env["PRE_COMMIT_HOME"],
            "/fixture/.cache/dotfiles-agent-pre-commit"
        );
        assert_eq!(env["DOTFILES_AGENT_JAIL"], "1");
        assert_eq!(env.len(), 6);
    }
}
