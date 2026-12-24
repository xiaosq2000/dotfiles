use crate::doctor::{
    build_doctor_snapshot, build_snapshot, inspect_system_plan,
    print_doctor_pretty,
};
use crate::infra::{home_dir, is_executable, load_chezmoi_data, which, xdg_state_home};
use crate::model::{
    ChezmoiData, ReconcileDomainSummary, SetupState, SystemCheck, domain_display_name,
    ordered_domain_entries, project_domain_state, unique_domain_issues,
};
use crate::process::{run_capture, run_capture_timeout};
use crate::ui::{Spinner, Ui, format_duration};
use anyhow::{Result, bail};
use std::collections::BTreeMap;
use std::env;
use std::ffi::OsStr;
use std::fs::{self, File, OpenOptions};
use std::io::{self, IsTerminal, Write};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::os::unix::process::CommandExt;
use std::path::{Component, Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SyncOptions {
    pub update: bool,
    pub dry_run: bool,
    pub no_externals: bool,
    pub no_sudo: bool,
    pub no_initramfs: bool,
}

pub fn parse_proc_status_euid(status: &str) -> Option<u32> {
    for line in status.lines() {
        if let Some(rest) = line.strip_prefix("Uid:") {
            let mut cols = rest.split_whitespace();
            let _real = cols.next()?;
            let effective = cols.next()?;
            return effective.parse::<u32>().ok();
        }
    }
    None
}

pub fn is_running_as_root() -> bool {
    if let Ok(status) = fs::read_to_string("/proc/self/status")
        && let Some(euid) = parse_proc_status_euid(&status)
    {
        return euid == 0;
    }
    if env::var("EUID").as_deref() == Ok("0") {
        return true;
    }
    run_capture("id", &["-u"]).1 == "0"
}

pub fn should_prompt_sudo(
    is_tty: bool,
    no_sudo: bool,
    in_agent_jail: bool,
    in_ci: bool,
) -> bool {
    is_tty && !no_sudo && !in_agent_jail && !in_ci
}

fn sudo_cached() -> bool {
    which("sudo").is_some() && run_capture("sudo", &["-n", "true"]).0 == 0
}

fn print_system_plan(u: &Ui, plan: &SystemCheck, no_initramfs: bool, dry_run: bool) {
    let title = if dry_run {
        "system plan (dry-run)"
    } else {
        "system plan (/)"
    };
    u.print_step(title, None);
    for path in &plan.drifted_files {
        u.print_detail("dim", &format!("{}  {path}", u.green("install  ")));
    }
    for path in &plan.prune_files {
        u.print_detail("dim", &format!("{}  {path}", u.red("remove   ")));
    }
    for pkg in &plan.missing_packages {
        u.print_detail("dim", &format!("{}  {pkg}", u.cyan("package  ")));
    }
    if plan.manifest_needs_update {
        u.print_detail("dim", &format!("{}  {}", u.dim("manifest "), plan.manifest_path));
    }
    if plan.needs_initramfs {
        if no_initramfs {
            u.print_detail("dim", "initramfs  skipped (--no-initramfs)");
        } else {
            u.print_detail(
                "warn",
                "initramfs  rebuild via update-initramfs -u -k all (or dracut)",
            );
        }
    }
}

pub fn exec_helper(name: &str, args: &[String]) -> Result<i32> {
    let binary = home_dir().join(".local/libexec/dotfiles").join(name);
    if !binary.is_file() {
        Ui::stderr().print_err_stderr(
            &format!("helper '{name}' not found"),
            Some(&format!("{} — run `chezmoi apply`", binary.display())),
        );
        return Ok(1);
    }

    let err = Command::new(&binary).args(args).exec();
    Err(anyhow::anyhow!("failed to exec {}: {err}", binary.display()))
}

pub fn cmd_doctor(json_out: bool) -> Result<i32> {
    let spinner = (!json_out).then(|| Spinner::start("Checking host health..."));
    let snap = build_doctor_snapshot();
    if let Some(s) = spinner {
        s.finish();
    }
    if json_out {
        println!("{}", serde_json::to_string_pretty(&snap.report)?);
    } else {
        print_doctor_pretty(&snap.report);
    }
    Ok(if snap.report.status == "error" { 1 } else { 0 })
}

fn resolve_managed_tool_in(
    home: &Path,
    name: &str,
    pixi_home: Option<&OsStr>,
    path_env: Option<&OsStr>,
) -> Option<PathBuf> {
    let pixi_dir = pixi_home
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| home.join(".pixi"));
    let managed = [
        home.join(".local/opt/dotfiles/bin"),
        home.join(".local/share/mise/shims"),
        pixi_dir.join("bin"),
        home.join(".local/bin"),
    ];
    for dir in &managed {
        let candidate = dir.join(name);
        if is_executable(&candidate) {
            return Some(candidate);
        }
    }
    let path_var = path_env?;
    for dir in env::split_paths(path_var) {
        let candidate = dir.join(name);
        if is_executable(&candidate) {
            return Some(candidate);
        }
    }
    None
}

fn resolve_age_key_path(data: &ChezmoiData, home: &Path) -> Option<PathBuf> {
    let age_rel = if data.secrets.age_identity.trim().is_empty() {
        ".config/chezmoi/key.txt"
    } else {
        data.secrets.age_identity.trim()
    };
    let rel_path = Path::new(age_rel);
    if rel_path.is_absolute()
        || rel_path
            .components()
            .any(|c| matches!(c, Component::ParentDir))
    {
        return None;
    }
    Some(home.join(rel_path))
}

fn is_nonempty_regular_key(path: &Path) -> bool {
    matches!(
        fs::symlink_metadata(path),
        Ok(meta) if !meta.file_type().is_symlink() && meta.is_file() && meta.len() > 0
    )
}

fn is_ignorable_dir_fsync_err(err: &io::Error) -> bool {
    matches!(
        err.raw_os_error(),
        Some(libc::EINVAL | libc::EBADF | libc::EROFS | libc::ENOTSUP)
    )
}

fn sync_parent_dir(parent: &Path, uerr: &Ui) {
    let dir_file = match File::open(parent) {
        Ok(f) => f,
        Err(err) => {
            if !is_ignorable_dir_fsync_err(&err) {
                uerr.print_warn_stderr(
                    "failed to open age identity directory for sync",
                    Some(&err.to_string()),
                );
            }
            return;
        }
    };
    if let Err(err) = dir_file.sync_all()
        && !is_ignorable_dir_fsync_err(&err)
    {
        uerr.print_warn_stderr(
            "failed to fsync age identity directory",
            Some(&err.to_string()),
        );
    }
}

/// Atomically link a staged 0600 temp file to `key_path` without clobbering a
/// concurrently-provisioned valid key. Returns `Ok(true)` if newly installed,
/// `Ok(false)` if another writer already installed a non-empty key.
fn install_staged_key_no_clobber(tmp_path: &Path, key_path: &Path) -> io::Result<bool> {
    match fs::symlink_metadata(key_path) {
        Ok(meta) => {
            if meta.file_type().is_symlink() || !meta.is_file() {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!("refusing unsafe age identity target {}", key_path.display()),
                ));
            }
            if meta.len() > 0 {
                return Ok(false);
            }
            if let Err(err) = fs::remove_file(key_path)
                && err.kind() != io::ErrorKind::NotFound
            {
                return Err(err);
            }
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => {}
        Err(err) => return Err(err),
    }
    match fs::hard_link(tmp_path, key_path) {
        Ok(()) => Ok(true),
        Err(err) if err.kind() == io::ErrorKind::AlreadyExists => Ok(false),
        Err(err) => Err(err),
    }
}

fn try_fetch_age_identity_pre_apply(data: &ChezmoiData, home: &Path, uerr: &Ui) {
    let pixi_home = env::var_os("PIXI_HOME");
    let path_env = env::var_os("PATH");
    try_fetch_age_identity_pre_apply_in(
        data,
        home,
        uerr,
        pixi_home.as_deref(),
        path_env.as_deref(),
    );
}

fn try_fetch_age_identity_pre_apply_in(
    data: &ChezmoiData,
    home: &Path,
    uerr: &Ui,
    pixi_home: Option<&OsStr>,
    path_env: Option<&OsStr>,
) {
    let Some(machine) = data.machines.get(&data.machine) else {
        return;
    };
    if !machine.bundles.iter().any(|b| b == "secrets")
        || !machine.bundles.iter().any(|b| b == "vault")
    {
        return;
    }
    let recipient = data.secrets.age_recipient.trim();
    if recipient.is_empty() {
        return;
    }

    let Some(key_path) = resolve_age_key_path(data, home) else {
        uerr.print_warn_stderr(
            "refusing unsafe age identity path",
            Some(data.secrets.age_identity.trim()),
        );
        return;
    };
    let Some(parent) = key_path.parent() else {
        return;
    };

    // Fail closed if any existing ancestor below `home` (including `parent`) is a symlink or non-dir.
    if let Ok(rel_parent) = parent.strip_prefix(home) {
        let mut cur = home.to_path_buf();
        for comp in rel_parent.components() {
            cur.push(comp);
            match fs::symlink_metadata(&cur) {
                Ok(meta) if meta.file_type().is_symlink() || !meta.is_dir() => {
                    uerr.print_warn_stderr(
                        "refusing unsafe age identity parent directory",
                        Some(&cur.display().to_string()),
                    );
                    return;
                }
                Ok(_) => {}
                Err(e) if e.kind() == io::ErrorKind::NotFound => break,
                Err(e) => {
                    uerr.print_warn_stderr(
                        "cannot inspect age identity directory",
                        Some(&e.to_string()),
                    );
                    return;
                }
            }
        }
    }

    match fs::symlink_metadata(&key_path) {
        Ok(meta) => {
            if meta.file_type().is_symlink() || !meta.is_file() {
                uerr.print_warn_stderr(
                    "refusing unsafe age identity target",
                    Some(&key_path.display().to_string()),
                );
                return;
            }
            if meta.len() > 0 {
                return;
            }
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => {
            uerr.print_warn_stderr(
                "cannot inspect age identity path",
                Some(&e.to_string()),
            );
            return;
        }
    }

    let Some(rbw) = resolve_managed_tool_in(home, "rbw", pixi_home, path_env) else {
        return;
    };
    let rbw_str = rbw.to_string_lossy();
    if !matches!(
        run_capture_timeout(&rbw_str, &["unlocked"], Duration::from_secs(15)),
        Some((0, _, _))
    ) {
        return;
    }

    // Fail closed: never install an unverified key when `age-keygen` is unavailable.
    let Some(age_keygen) = resolve_managed_tool_in(home, "age-keygen", pixi_home, path_env) else {
        uerr.print_warn_stderr(
            "age-keygen not found; refusing to install unverified age identity",
            Some("retry after `dotfiles sync` installs toolchain"),
        );
        return;
    };

    let item = if data.secrets.bitwarden_item.trim().is_empty() {
        "chezmoi age identity"
    } else {
        data.secrets.bitwarden_item.trim()
    };
    let field = data.secrets.bitwarden_field.trim();
    let mut get_args = vec!["get"];
    if !field.is_empty() {
        get_args.push("--field");
        get_args.push(field);
    }
    get_args.push(item);

    let Some((0, raw_key, _)) = run_capture_timeout(&rbw_str, &get_args, Duration::from_secs(30))
    else {
        uerr.print_warn_stderr(&format!("could not read Bitwarden item '{item}'"), None);
        return;
    };
    if raw_key.is_empty() || !raw_key.lines().any(|l| l.starts_with("AGE-SECRET-KEY-")) {
        uerr.print_warn_stderr(
            &format!("Bitwarden item '{item}' does not contain a valid AGE-SECRET-KEY"),
            None,
        );
        return;
    }

    if let Err(err) = fs::DirBuilder::new().recursive(true).mode(0o700).create(parent)
        && err.kind() != io::ErrorKind::AlreadyExists
    {
        uerr.print_warn_stderr(
            "failed to create age identity directory",
            Some(&err.to_string()),
        );
        return;
    }
    let Ok(parent_meta) = fs::symlink_metadata(parent) else {
        uerr.print_warn_stderr(
            "cannot inspect age identity directory",
            Some(&parent.display().to_string()),
        );
        return;
    };
    if parent_meta.file_type().is_symlink() || !parent_meta.is_dir() {
        uerr.print_warn_stderr(
            "refusing unsafe age identity parent directory",
            Some(&parent.display().to_string()),
        );
        return;
    }
    if parent != home
        && let Err(err) = fs::set_permissions(parent, fs::Permissions::from_mode(0o700))
    {
        uerr.print_warn_stderr(
            "failed to tighten age identity directory permissions",
            Some(&err.to_string()),
        );
        return;
    }

    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let tmp_path = parent.join(format!(".key.txt.{}.{stamp}.tmp", std::process::id()));
    let mut file = match OpenOptions::new()
        .write(true)
        .create_new(true)
        .custom_flags(libc::O_NOFOLLOW)
        .mode(0o600)
        .open(&tmp_path)
    {
        Ok(f) => f,
        Err(err) => {
            uerr.print_warn_stderr(
                "failed to stage temporary age identity file",
                Some(&err.to_string()),
            );
            return;
        }
    };
    let write_res = (|| -> io::Result<()> {
        file.set_permissions(fs::Permissions::from_mode(0o600))?;
        file.write_all(raw_key.as_bytes())?;
        file.write_all(b"\n")?;
        file.sync_all()
    })();
    drop(file);
    if let Err(err) = write_res {
        let _ = fs::remove_file(&tmp_path);
        uerr.print_warn_stderr(
            "failed to write temporary age identity file",
            Some(&err.to_string()),
        );
        return;
    }

    let kg_str = age_keygen.to_string_lossy();
    let tmp_str = tmp_path.to_string_lossy();
    let got = match run_capture_timeout(&kg_str, &["-y", &tmp_str], Duration::from_secs(15)) {
        Some((0, out, _)) if !out.trim().is_empty() => out.trim().to_string(),
        _ => {
            let _ = fs::remove_file(&tmp_path);
            uerr.print_warn_stderr(
                &format!(
                    "age identity in Bitwarden item '{item}' could not be parsed by age-keygen"
                ),
                None,
            );
            return;
        }
    };
    if got != recipient {
        let _ = fs::remove_file(&tmp_path);
        uerr.print_warn_stderr(
            &format!(
                "age identity in Bitwarden item '{item}' is for {got}, expected {recipient}"
            ),
            None,
        );
        return;
    }

    let install_res = install_staged_key_no_clobber(&tmp_path, &key_path);
    let _ = fs::remove_file(&tmp_path);
    match install_res {
        Ok(true) => {
            sync_parent_dir(parent, uerr);
            uerr.print_note_stderr("age identity fetched from Bitwarden", None);
        }
        Ok(false) => {
            // Another process concurrently provisioned a valid key; keep it intact.
        }
        Err(err) => {
            uerr.print_warn_stderr("failed to install age identity", Some(&err.to_string()));
        }
    }
}

pub fn cmd_sync(opts: SyncOptions) -> Result<i32> {
    if which("chezmoi").is_none() {
        bail!("chezmoi not found on PATH");
    }
    let started = Instant::now();
    let u = Ui::stdout();
    let uerr = Ui::stderr();

    let _writer_lock = if !opts.dry_run {
        match crate::upgrade::state::try_lock() {
            Ok(Some(lock)) => Some(lock),
            Ok(None) => {
                uerr.print_err_stderr(
                    "another dotfiles sync or upgrade is already running",
                    Some("wait for it to finish, then retry `dotfiles sync`"),
                );
                return Ok(1);
            }
            Err(err) => {
                uerr.print_err_stderr("failed to acquire sync lock", Some(&format!("{err:#}")));
                return Ok(1);
            }
        }
    } else {
        None
    };

    let mut chezmoi_data = load_chezmoi_data().ok();
    let (machine, theme) = chezmoi_data
        .as_ref()
        .map(|d| {
            (
                (!d.machine.is_empty()).then(|| d.machine.clone()),
                (!d.theme.is_empty()).then(|| d.theme.clone()),
            )
        })
        .unwrap_or((None, None));

    let mode_title = match (opts.update, opts.dry_run) {
        (true, true) => "sync --update (dry-run)",
        (true, false) => "sync --update",
        (false, true) => "sync (dry-run)",
        (false, false) => "sync",
    };
    let mut ctx_parts = Vec::new();
    if let Some(m) = &machine {
        ctx_parts.push(u.bold_cyan(m));
    }
    if let Some(t) = &theme {
        ctx_parts.push(u.magenta(t));
    }
    if ctx_parts.is_empty() {
        u.print_step(mode_title, None);
    } else {
        println!(
            "  {} {}  {}",
            u.cyan(u.glyphs.step),
            u.bold(mode_title),
            ctx_parts.join(&u.sep())
        );
    }

    if opts.update {
        let (src_rc, src, _) = run_capture("chezmoi", &["source-path"]);
        if src_rc == 0 && !src.is_empty() && which("git").is_some() {
            let (in_git, _, _) =
                run_capture("git", &["-C", &src, "rev-parse", "--is-inside-work-tree"]);
            if in_git == 0 {
                let (st_rc, dirty, _) = run_capture("git", &["-C", &src, "status", "--porcelain"]);
                if st_rc == 0 && !dirty.is_empty() {
                    let lines: Vec<&str> = dirty.lines().collect();
                    if opts.dry_run {
                        uerr.print_warn_stderr(
                            &format!("source repo has {} uncommitted change(s)", lines.len()),
                            Some(&src),
                        );
                    } else {
                        uerr.print_err_stderr(
                            &format!("source repo has {} uncommitted change(s)", lines.len()),
                            Some(&format!("{src} — refusing to auto-stash during update")),
                        );
                    }
                    for line in lines.iter().take(10) {
                        eprintln!("     {} {line}", uerr.dim("│"));
                    }
                    if lines.len() > 10 {
                        eprintln!("     {} ... ({} more)", uerr.dim("│"), lines.len() - 10);
                    }
                    if !opts.dry_run {
                        uerr.print_note_stderr(
                            &format!(
                                "Inspect with `git -C {src} status`, then commit/stash/clean before retrying."
                            ),
                            None,
                        );
                        return Ok(1);
                    }
                }
                let (stash_rc, stashes, _) = run_capture("git", &["-C", &src, "stash", "list"]);
                if stash_rc == 0 && !stashes.is_empty() {
                    let count = stashes.lines().count();
                    uerr.print_note_stderr(
                        &format!(
                            "{count} git stash entr{} in {src}",
                            if count == 1 { "y" } else { "ies" }
                        ),
                        Some(&format!("`git -C {src} stash list`")),
                    );
                }
            }
        }

        if !opts.dry_run {
            let pull_status = Command::new("chezmoi")
                .args(["update", "--apply=false", "--init"])
                .status()?;
            if !pull_status.success() {
                return Ok(pull_status.code().unwrap_or(1));
            }
            chezmoi_data = load_chezmoi_data().ok();
        }
    }

    // Compute the / system plan *after* `chezmoi update --apply=false --init` so
    // newly pulled root-owned files or packages are included in display & sudo decisions.
    let plan = inspect_system_plan().map(|(p, _, _)| p);
    let system_pending = matches!(&plan, Ok(p) if p.has_pending_changes());
    if let Ok(p) = &plan
        && p.has_pending_changes()
    {
        print_system_plan(&u, p, opts.no_initramfs, opts.dry_run);
    }

    if opts.dry_run {
        let mut args = vec![if opts.update { "update" } else { "apply" }];
        if opts.update {
            args.push("--init");
        }
        args.push("--dry-run");
        args.push("--verbose");
        if opts.no_externals {
            args.push("--exclude");
            args.push("externals");
        }
        let status = Command::new("chezmoi")
            .args(&args)
            .env("DOTFILES_SYNC_MANAGED", "1")
            .env("DOTFILES_SKIP_SYSTEM", "1")
            .status()?;
        if !status.success() {
            return Ok(status.code().unwrap_or(1));
        }
        let reconcile_bin = home_dir().join(".local/libexec/dotfiles/dotfiles-reconcile");
        if reconcile_bin.is_file() {
            let mut rec_cmd = Command::new(&reconcile_bin);
            rec_cmd.args(["--trigger", "sync", "--dry-run"]);
            if opts.no_sudo {
                rec_cmd.arg("--no-sudo");
            }
            if opts.no_initramfs {
                rec_cmd.arg("--no-initramfs");
            }
            if opts.no_externals {
                rec_cmd.arg("--no-externals");
            }
            let rec_status = rec_cmd.status()?;
            if !rec_status.success() {
                return Ok(rec_status.code().unwrap_or(1));
            }
        }
        return Ok(0);
    }

    let mut system_will_skip = opts.no_sudo;
    if system_pending {
        let in_agent_jail = env::var("DOTFILES_AGENT_JAIL").as_deref() == Ok("1");
        let in_ci = env::var_os("CI").is_some_and(|v| !v.is_empty());
        let is_tty = io::stdin().is_terminal();

        if opts.no_sudo {
            uerr.print_note_stderr("skipping / changes (--no-sudo)", None);
        } else if sudo_cached() {
            // Sudo timestamp is already active; proceed without another prompt.
        } else if should_prompt_sudo(is_tty, opts.no_sudo, in_agent_jail, in_ci) {
            if which("sudo").is_none() {
                uerr.print_warn_stderr("sudo not found on PATH", Some("/ changes skipped"));
                system_will_skip = true;
            } else {
                uerr.print_note_stderr("authenticating with sudo for / changes...", None);
                let auth_status = Command::new("sudo").arg("-v").status()?;
                if !auth_status.success() {
                    uerr.print_err_stderr("sudo authentication failed or cancelled", None);
                    return Ok(auth_status.code().unwrap_or(1));
                }
            }
        } else {
            uerr.print_note_stderr(
                "non-interactive session without cached sudo",
                Some("/ changes skipped"),
            );
            system_will_skip = true;
        }
    }

    // Pre-apply secrets pass: if the host selects both `secrets` and `vault`,
    // `ageRecipient` is configured, and `key.txt` is absent/empty, attempt an
    // unlocked Bitwarden fetch before `chezmoi apply` so encrypted targets
    // converge in a single pass.
    let home = home_dir();
    if let Some(ref data) = chezmoi_data {
        try_fetch_age_identity_pre_apply(data, &home, &uerr);
    }
    let key_present_before_apply = match chezmoi_data.as_ref() {
        Some(data) => resolve_age_key_path(data, &home).is_some_and(|p| is_nonempty_regular_key(&p)),
        None => is_nonempty_regular_key(&home.join(".config/chezmoi/key.txt")),
    };

    let mut apply_cmd = Command::new("chezmoi");
    apply_cmd.arg("apply");
    apply_cmd.env("DOTFILES_SYNC_MANAGED", "1");
    if system_will_skip {
        apply_cmd.env("DOTFILES_SKIP_SYSTEM", "1");
    }
    if opts.no_initramfs {
        apply_cmd.env("DOTFILES_SKIP_INITRAMFS", "1");
    }
    if opts.no_externals {
        apply_cmd.args(["--exclude", "externals"]);
    }
    let apply_status = apply_cmd.status()?;
    if !apply_status.success() {
        return Ok(apply_status.code().unwrap_or(1));
    }

    let mut verify_cmd = Command::new("chezmoi");
    verify_cmd.arg("verify");
    if opts.no_externals {
        verify_cmd.args(["--exclude", "externals"]);
    }
    let verify_status = verify_cmd.status()?;
    if !verify_status.success() {
        uerr.print_err_stderr(
            "verification failed",
            Some("`chezmoi verify` reported remaining drift"),
        );
        return Ok(verify_status.code().unwrap_or(1));
    }

    let reconcile_bin = home.join(".local/libexec/dotfiles/dotfiles-reconcile");
    let reconcile_exit_code = if reconcile_bin.is_file() {
        let mut rec_cmd = Command::new(&reconcile_bin);
        rec_cmd.args(["--trigger", "sync"]);
        if !key_present_before_apply {
            rec_cmd.env("DOTFILES_SYNC_KEYLESS", "1");
        } else {
            rec_cmd.env_remove("DOTFILES_SYNC_KEYLESS");
        }
        if system_will_skip {
            rec_cmd.arg("--no-sudo");
        }
        if opts.no_initramfs {
            rec_cmd.arg("--no-initramfs");
        }
        if opts.no_externals {
            rec_cmd.arg("--no-externals");
        }
        let rec_status = rec_cmd.status()?;
        if !rec_status.success() {
            Some(rec_status.code().unwrap_or(1))
        } else {
            None
        }
    } else {
        None
    };

    let elapsed = format_duration(started.elapsed());
    let state_dir = xdg_state_home(&home).join("dotfiles");
    let ledger = load_reconcile_ledger(&state_dir);
    let upgrade_pending = has_upgrade_pending_marker(&state_dir);
    let system_outcome = if system_will_skip && system_pending {
        SystemSyncOutcome::SkippedPending
    } else if matches!(&plan, Ok(p) if !p.skipped) {
        match inspect_system_plan() {
            Ok((post, _, _)) if post.skipped => SystemSyncOutcome::SkippedClean,
            Ok((post, _, _)) if post.has_pending_changes() => SystemSyncOutcome::StillPending,
            Ok(_) => SystemSyncOutcome::Verified,
            Err(err) => SystemSyncOutcome::VerifyError(err),
        }
    } else {
        SystemSyncOutcome::SkippedClean
    };

    let summary = build_sync_summary(
        &ledger,
        upgrade_pending,
        &system_outcome,
        reconcile_exit_code,
        &elapsed,
    );
    for line in &summary.lines {
        u.print_detail(line.severity, &line.text);
    }
    if summary.is_error {
        uerr.print_err_stderr(&summary.headline, Some(&summary.detail));
    } else if summary.is_warning {
        uerr.print_warn_stderr(&summary.headline, Some(&summary.detail));
    } else {
        u.print_ok(&summary.headline, Some(&summary.detail));
    }
    Ok(summary.exit_code)
}

#[derive(serde::Deserialize)]
struct RawSyncDomainState {
    #[serde(default)]
    domains: BTreeMap<String, ReconcileDomainSummary>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum ReconcileLedger {
    Missing,
    Loaded(BTreeMap<String, ReconcileDomainSummary>),
    Corrupt(String),
}

fn load_reconcile_ledger(state_dir: &Path) -> ReconcileLedger {
    let path = state_dir.join("reconcile-state.json");
    match fs::symlink_metadata(&path) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return ReconcileLedger::Missing,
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
    match serde_json::from_value::<RawSyncDomainState>(val) {
        Ok(parsed) => ReconcileLedger::Loaded(parsed.domains),
        Err(e) => ReconcileLedger::Corrupt(format!("malformed state in {}: {e}", path.display())),
    }
}

fn has_upgrade_pending_marker(state_dir: &Path) -> bool {
    let marker = state_dir.join("upgrade-pending.json");
    marker.exists() || fs::symlink_metadata(&marker).is_ok()
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum SystemSyncOutcome {
    SkippedPending,
    SkippedClean,
    Verified,
    StillPending,
    VerifyError(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct SyncAreaLine {
    severity: &'static str,
    text: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct SyncFinalSummary {
    lines: Vec<SyncAreaLine>,
    converged: bool,
    headline: String,
    detail: String,
    is_warning: bool,
    is_error: bool,
    exit_code: i32,
}

fn build_sync_summary(
    ledger: &ReconcileLedger,
    upgrade_pending: bool,
    system_outcome: &SystemSyncOutcome,
    reconcile_exit_code: Option<i32>,
    elapsed: &str,
) -> SyncFinalSummary {
    let mut lines = Vec::new();
    let mut pending_count = 0usize;
    let mut failed_count = 0usize;
    let mut system_already_pending = false;
    let mut ledger_corrupt = false;

    match ledger {
        ReconcileLedger::Loaded(domains) => {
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
                    SetupState::Failed => {
                        failed_count += 1;
                        let detail = if dom.summary.is_empty() {
                            "failed"
                        } else {
                            dom.summary.as_str()
                        };
                        lines.push(SyncAreaLine {
                            severity: "error",
                            text: format!("Failed · {label}: {detail}{hint}"),
                        });
                        let (dom_issues, more) = unique_domain_issues(dom, 5);
                        for iss in dom_issues {
                            lines.push(SyncAreaLine {
                                severity: "error",
                                text: format!("  {iss}"),
                            });
                        }
                        if more > 0 {
                            lines.push(SyncAreaLine {
                                severity: "dim",
                                text: format!("  ... ({more} more)"),
                            });
                        }
                    }
                    SetupState::Pending => {
                        pending_count += 1;
                        if name == "system" {
                            system_already_pending = true;
                        }
                        let detail = if dom.summary.is_empty() {
                            "awaiting prerequisite"
                        } else {
                            dom.summary.as_str()
                        };
                        lines.push(SyncAreaLine {
                            severity: "warn",
                            text: format!("Pending · {label}: {detail}{hint}"),
                        });
                        let (dom_issues, more) = unique_domain_issues(dom, 5);
                        for iss in dom_issues {
                            lines.push(SyncAreaLine {
                                severity: "warn",
                                text: format!("  {iss}"),
                            });
                        }
                        if more > 0 {
                            lines.push(SyncAreaLine {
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
                        lines.push(SyncAreaLine {
                            severity: "dim",
                            text: format!("Unsupported · {label}: {detail}"),
                        });
                    }
                    SetupState::Ready | SetupState::NotSelected => {}
                }
            }
        }
        ReconcileLedger::Corrupt(err) => {
            ledger_corrupt = true;
            lines.push(SyncAreaLine {
                severity: "warn",
                text: format!(
                    "Warning · setup state ledger unreadable ({err}) — run `dotfiles doctor`"
                ),
            });
        }
        ReconcileLedger::Missing => {}
    }

    if upgrade_pending {
        pending_count += 1;
        lines.push(SyncAreaLine {
            severity: "warn",
            text: "Pending · Upgrade recovery: run `dotfiles upgrade --recover`".to_string(),
        });
    }

    match system_outcome {
        SystemSyncOutcome::SkippedPending if !system_already_pending => {
            pending_count += 1;
            lines.push(SyncAreaLine {
                severity: "warn",
                text: "Pending · System (/): / changes skipped — run `dotfiles sync` interactively"
                    .to_string(),
            });
        }
        SystemSyncOutcome::StillPending if !system_already_pending => {
            pending_count += 1;
            lines.push(SyncAreaLine {
                severity: "warn",
                text: "Pending · System (/): / items still pending — run `dotfiles doctor`"
                    .to_string(),
            });
        }
        _ => {}
    }

    let nonzero_reconcile = reconcile_exit_code.filter(|&c| c != 0);
    if failed_count > 0 || nonzero_reconcile.is_some() {
        let exit_code = nonzero_reconcile.unwrap_or(1);
        let headline = if failed_count > 0 {
            if pending_count > 0 {
                format!("~ verified · {failed_count} failed · {pending_count} pending")
            } else {
                format!("~ verified · {failed_count} failed")
            }
        } else if pending_count > 0 {
            format!("setup tasks failed · {pending_count} pending")
        } else {
            "setup tasks failed".to_string()
        };
        SyncFinalSummary {
            lines,
            converged: false,
            headline,
            detail: format!("run `dotfiles doctor` for details ({elapsed})"),
            is_warning: false,
            is_error: true,
            exit_code,
        }
    } else if ledger_corrupt {
        let headline = if pending_count > 0 {
            format!("~ verified · {pending_count} pending · setup state ledger unreadable")
        } else {
            "~ verified · setup state ledger unreadable".to_string()
        };
        SyncFinalSummary {
            lines,
            converged: false,
            headline,
            detail: format!("run `dotfiles doctor` ({elapsed})"),
            is_warning: true,
            is_error: false,
            exit_code: 0,
        }
    } else if pending_count > 0 {
        let detail = if matches!(system_outcome, SystemSyncOutcome::SkippedPending)
            && pending_count == 1
        {
            format!("pending / changes skipped — run `dotfiles sync` interactively ({elapsed})")
        } else if upgrade_pending && pending_count == 1 {
            format!("run `dotfiles upgrade --recover` ({elapsed})")
        } else {
            format!("run `dotfiles doctor` ({elapsed})")
        };
        SyncFinalSummary {
            lines,
            converged: false,
            headline: format!("~ verified · {pending_count} pending"),
            detail,
            is_warning: true,
            is_error: false,
            exit_code: 0,
        }
    } else if let SystemSyncOutcome::VerifyError(err) = system_outcome {
        SyncFinalSummary {
            lines,
            converged: false,
            headline: "~ verified, could not verify / state".to_string(),
            detail: format!("{err} ({elapsed})"),
            is_warning: true,
            is_error: false,
            exit_code: 0,
        }
    } else {
        let detail = match system_outcome {
            SystemSyncOutcome::Verified => format!("~ and / verified ({elapsed})"),
            _ => format!("~ verified ({elapsed})"),
        };
        SyncFinalSummary {
            lines,
            converged: true,
            headline: "converged".to_string(),
            detail,
            is_warning: false,
            is_error: false,
            exit_code: 0,
        }
    }
}

pub fn cmd_check() -> Result<i32> {
    let (rc, src, _) = run_capture("chezmoi", &["source-path"]);
    let cwd = if rc == 0 && !src.is_empty() {
        src
    } else {
        env::current_dir()?.to_string_lossy().into_owned()
    };
    let status = if which("mise").is_some() {
        Command::new("mise")
            .args(["run", "check"])
            .current_dir(&cwd)
            .status()?
    } else {
        Command::new("python3")
            .args(["-m", "unittest", "discover", "-s", "tests", "-v"])
            .current_dir(&cwd)
            .status()?
    };
    Ok(status.code().unwrap_or(1))
}

pub fn cmd_bootstrap() -> Result<i32> {
    let rc = cmd_sync(SyncOptions::default())?;
    if rc != 0 {
        return Ok(rc);
    }
    cmd_doctor(false)
}

pub fn cmd_agent_status(json_out: bool) -> Result<i32> {
    let snap = build_snapshot();
    let agents = &snap.report.checks.agents;
    if json_out {
        println!("{}", serde_json::to_string_pretty(agents)?);
        return Ok(0);
    }
    let u = Ui::stdout();
    let sep = u.sep();
    let bundle_label = if agents.agent_tools_selected {
        "agents selected"
    } else {
        "agents not selected"
    };
    u.print_header("agent status", Some(bundle_label), None);

    let mut jail = if agents.agent_jail_backends.is_empty() {
        "none".to_string()
    } else {
        agents.agent_jail_backends.join(", ")
    };
    if let Some(active) = &agents.active_jail {
        jail.push_str(&format!(" ({active} active)"));
    }
    let hooks_summary = format!(
        "notify {} · gh-agent {} · jail {jail}",
        if agents.agent_notify { "ok" } else { "missing" },
        if agents.gh_agent_configured { "configured" } else { "unset" },
    );
    u.print_submeta(&hooks_summary);
    println!();

    let home = home_dir().to_string_lossy().into_owned();
    for name in ["claude", "codex", "agy", "pi"] {
        if let Some(info) = agents.agents.get(name) {
            let installed = info.binary.is_some();
            let icon = u.status_icon(if installed { "on" } else { "off" });
            let notify_ok = info.notify_configured.unwrap_or(false);
            let ok_flag = |key: &str, ok: bool| -> String {
                if u.color {
                    format!(
                        "{}{}",
                        u.dim(&format!("{key}=")),
                        if ok { u.green("ok") } else { u.yellow("missing") }
                    )
                } else {
                    format!("{key}={}", if ok { "ok" } else { "missing" })
                }
            };
            let traits = [
                ok_flag("instructions", info.instructions),
                ok_flag("notify", notify_ok),
            ];
            let bin_part = match info.binary.as_deref() {
                Some(b) => {
                    let short = b
                        .strip_prefix(&home)
                        .map(|rest| format!("~{rest}"))
                        .unwrap_or_else(|| b.to_string());
                    u.dim(&short)
                }
                None => u.dim("not installed"),
            };
            println!(
                "  {icon}  {}  {}",
                u.bold(&format!("{name:<7}")),
                traits.join(&sep)
            );
            println!("     {} {bin_part}", u.dim("│"));
        }
    }
    Ok(0)
}

pub fn cmd_complete(kind: &str) -> Result<i32> {
    if kind == "upgrade-targets" {
        let Ok(cat) = crate::upgrade::Catalog::load() else {
            return Ok(0);
        };
        for (name, desc) in cat.completions() {
            let esc_name = name.replace(':', "\\:");
            let esc_desc = desc.replace(':', "\\:");
            println!("{esc_name}:{esc_desc}");
        }
        return Ok(0);
    }

    let Ok(data) = load_chezmoi_data() else {
        return Ok(0);
    };
    match kind {
        "themes" => {
            for (slug, spec) in &data.themes {
                let desc = spec.description.replace(':', "\\:");
                println!("{slug}:{desc}");
            }
        }
        "machines" => {
            for (name, spec) in &data.machines {
                let desc = spec.description.replace(':', "\\:");
                println!("{name}:{desc}");
            }
        }
        "downloads" => {
            for (id, spec) in &data.downloads {
                let kind_label = if spec.fonts.is_some() { "font" } else { "app" };
                println!("{id}:{kind_label}");
            }
        }
        "vpns" => {
            for (id, spec) in &data.vpns {
                let desc = spec.description.replace(':', "\\:");
                println!("{id}:{desc}");
            }
        }
        "herdr-machines" => {
            for (name, desc) in crate::herdr::completion_candidates(Some(&data)) {
                let desc = desc.replace(':', "\\:");
                println!("{name}:{desc}");
            }
        }
        _ => {}
    }
    Ok(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dom(status: &str, summary: &str, reason: Option<&str>, hint: Option<&str>) -> ReconcileDomainSummary {
        ReconcileDomainSummary {
            status: status.to_string(),
            summary: summary.to_string(),
            reason: reason.map(str::to_string),
            retry_hint: hint.map(str::to_string),
            issues: vec![],
        }
    }

    #[test]
    fn sync_summary_converges_when_all_selected_domains_ready() {
        let mut domains = BTreeMap::new();
        domains.insert("toolchain".into(), dom("ok", "up to date", None, None));
        domains.insert("secrets".into(), dom("skipped", "not selected", Some("not_selected"), None));
        domains.insert("system".into(), dom("skipped", "skipped (rootless host)", Some("rootless"), None));

        let res = build_sync_summary(
            &ReconcileLedger::Loaded(domains),
            false,
            &SystemSyncOutcome::SkippedClean,
            None,
            "0.4s",
        );
        assert!(res.converged);
        assert!(!res.is_warning && !res.is_error);
        assert_eq!(res.exit_code, 0);
        assert_eq!(res.headline, "converged");
        assert_eq!(res.detail, "~ verified (0.4s)");
        assert_eq!(res.lines.len(), 1);
        assert_eq!(res.lines[0].severity, "dim");
        assert!(res.lines[0].text.contains("Unsupported · System (/):"));
    }

    #[test]
    fn sync_summary_never_converges_when_domain_pending() {
        let mut domains = BTreeMap::new();
        domains.insert(
            "secrets".into(),
            dom(
                "deferred",
                "Bitwarden vault locked",
                Some("vault_locked"),
                Some("rbw unlock && dotfiles sync"),
            ),
        );
        domains.insert("toolchain".into(), dom("ok", "up to date", None, None));

        let res = build_sync_summary(
            &ReconcileLedger::Loaded(domains),
            false,
            &SystemSyncOutcome::Verified,
            None,
            "1.2s",
        );
        assert!(!res.converged);
        assert!(res.is_warning && !res.is_error);
        assert_eq!(res.exit_code, 0);
        assert!(!res.headline.contains("converged"));
        assert_eq!(res.headline, "~ verified · 1 pending");
        assert_eq!(res.lines.len(), 1);
        assert_eq!(res.lines[0].severity, "warn");
        assert!(res.lines[0].text.contains("Pending · Secrets: Bitwarden vault locked"));
        assert!(res.lines[0].text.contains("rbw unlock && dotfiles sync"));
        assert!(!res.lines[0].text.to_ascii_lowercase().contains("reconcil"));
    }

    #[test]
    fn sync_summary_never_converges_when_upgrade_pending_marker_exists() {
        let res = build_sync_summary(
            &ReconcileLedger::Missing,
            true,
            &SystemSyncOutcome::Verified,
            None,
            "0.8s",
        );
        assert!(!res.converged);
        assert!(res.is_warning);
        assert_eq!(res.exit_code, 0);
        assert!(!res.headline.contains("converged"));
        assert_eq!(res.headline, "~ verified · 1 pending");
        assert!(res.detail.contains("dotfiles upgrade --recover"));
        assert!(
            res.lines
                .iter()
                .any(|l| l.text.contains("Pending · Upgrade recovery")
                    && l.text.contains("dotfiles upgrade --recover"))
        );
    }

    #[test]
    fn sync_summary_exits_nonzero_on_failed_domain_and_renders_issues_on_post_failure() {
        // 1. Even when reconcile helper did not run (`None`), a Failed domain in state MUST exit 1.
        let mut domains = BTreeMap::new();
        let mut tc = dom(
            "error",
            "1 toolchain error(s)",
            Some("toolchain_sync_failed"),
            Some("run `dotfiles sync`"),
        );
        tc.issues = vec![
            "1 toolchain error(s)".to_string(),
            "mise reshim failed: exit 1".to_string(),
        ];
        domains.insert("toolchain".into(), tc);
        domains.insert(
            "secrets".into(),
            dom(
                "deferred",
                "Bitwarden locked",
                Some("vault_locked"),
                Some("rbw unlock && dotfiles sync"),
            ),
        );

        let stale_fail = build_sync_summary(
            &ReconcileLedger::Loaded(domains.clone()),
            false,
            &SystemSyncOutcome::SkippedClean,
            None,
            "2.0s",
        );
        assert!(!stale_fail.converged);
        assert!(stale_fail.is_error && !stale_fail.is_warning);
        assert_eq!(stale_fail.exit_code, 1, "Failed domain must never exit 0");
        assert!(!stale_fail.headline.contains("converged"));
        assert_eq!(stale_fail.headline, "~ verified · 1 failed · 1 pending");
        assert!(stale_fail.lines.iter().any(|l| l.text.contains("Failed · Tools: 1 toolchain error(s)")));
        assert!(stale_fail.lines.iter().any(|l| l.text.contains("mise reshim failed: exit 1")));
        assert_eq!(
            stale_fail
                .lines
                .iter()
                .filter(|l| l.text.contains("1 toolchain error(s)"))
                .count(),
            1,
            "summary-identical issue must be deduplicated"
        );

        // 2. When reconcile exited non-zero (e.g. exit 2), post-failure summary still renders
        //    Failed/Pending areas AND upgrade-pending notice and preserves exit code 2.
        let post_fail = build_sync_summary(
            &ReconcileLedger::Loaded(domains),
            true,
            &SystemSyncOutcome::SkippedClean,
            Some(2),
            "2.1s",
        );
        assert!(!post_fail.converged && post_fail.is_error);
        assert_eq!(post_fail.exit_code, 2);
        assert_eq!(post_fail.headline, "~ verified · 1 failed · 2 pending");
        assert!(post_fail.lines.iter().any(|l| l.text.contains("Failed · Tools:")));
        assert!(post_fail.lines.iter().any(|l| l.text.contains("Pending · Secrets:")));
        assert!(
            post_fail
                .lines
                .iter()
                .any(|l| l.text.contains("Pending · Upgrade recovery"))
        );

        // 3. Non-zero reconcile exit with missing state file still emits error headline + exit code.
        let early_fail = build_sync_summary(
            &ReconcileLedger::Missing,
            true,
            &SystemSyncOutcome::SkippedClean,
            Some(1),
            "0.2s",
        );
        assert!(!early_fail.converged && early_fail.is_error);
        assert_eq!(early_fail.exit_code, 1);
        assert_eq!(early_fail.headline, "setup tasks failed · 1 pending");
        assert!(
            early_fail
                .lines
                .iter()
                .any(|l| l.text.contains("Pending · Upgrade recovery"))
        );
    }

    #[test]
    fn sync_summary_detects_corrupt_state_ledger_and_never_converges() {
        let base = env::temp_dir().join(format!("dotfiles-sync-ledger-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(&base).unwrap();

        // Missing file -> Missing
        assert_eq!(load_reconcile_ledger(&base), ReconcileLedger::Missing);

        // Corrupt JSON -> Corrupt
        let state_file = base.join("reconcile-state.json");
        fs::write(&state_file, "{truncated json").unwrap();
        let corrupt = load_reconcile_ledger(&base);
        assert!(matches!(corrupt, ReconcileLedger::Corrupt(_)), "{corrupt:?}");

        let res = build_sync_summary(
            &corrupt,
            false,
            &SystemSyncOutcome::Verified,
            None,
            "0.5s",
        );
        assert!(!res.converged);
        assert!(res.is_warning && !res.is_error);
        assert!(!res.headline.contains("converged"));
        assert!(res.headline.contains("setup state ledger unreadable"));
        assert!(
            res.lines
                .iter()
                .any(|l| l.text.contains("setup state ledger unreadable"))
        );

        // Missing `domains` object -> Corrupt
        fs::write(&state_file, "{}").unwrap();
        assert!(matches!(
            load_reconcile_ledger(&base),
            ReconcileLedger::Corrupt(_)
        ));

        // Valid JSON -> Loaded
        fs::write(&state_file, r#"{"schema_version":1,"domains":{}}"#).unwrap();
        assert_eq!(
            load_reconcile_ledger(&base),
            ReconcileLedger::Loaded(BTreeMap::new())
        );

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn sync_summary_handles_skipped_system_without_double_counting() {
        // When `system` is already recorded as deferred in reconcile-state.json, count once.
        let mut domains = BTreeMap::new();
        domains.insert(
            "system".into(),
            dom(
                "deferred",
                "2 / change(s) deferred (skipped)",
                Some("skipped"),
                Some("Run `dotfiles sync` interactively to authenticate with sudo"),
            ),
        );
        let dedup = build_sync_summary(
            &ReconcileLedger::Loaded(domains),
            false,
            &SystemSyncOutcome::SkippedPending,
            None,
            "0.5s",
        );
        assert!(!dedup.converged);
        assert_eq!(dedup.exit_code, 0);
        assert_eq!(dedup.headline, "~ verified · 1 pending");
        assert_eq!(dedup.lines.len(), 1);

        // Even without reconcile-state.json, SkippedPending still blocks `converged`.
        let fallback = build_sync_summary(
            &ReconcileLedger::Missing,
            false,
            &SystemSyncOutcome::SkippedPending,
            None,
            "0.5s",
        );
        assert!(!fallback.converged);
        assert_eq!(fallback.exit_code, 0);
        assert_eq!(fallback.headline, "~ verified · 1 pending");
        assert!(fallback.lines[0].text.contains("Pending · System (/)"));
    }

    fn write_stub_exe(path: &Path, body: &str) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, body).unwrap();
        fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
    }

    fn test_vault_data(bundles: &[&str], recipient: &str) -> ChezmoiData {
        use crate::model::{MachineSpec, SecretsConfig};
        let mut machines = BTreeMap::new();
        machines.insert(
            "test-host".to_string(),
            MachineSpec {
                bundles: bundles.iter().map(|s| (*s).to_string()).collect(),
                ..Default::default()
            },
        );
        ChezmoiData {
            machine: "test-host".to_string(),
            machines,
            secrets: SecretsConfig {
                age_recipient: recipient.to_string(),
                age_identity: ".config/chezmoi/key.txt".to_string(),
                bitwarden_item: "chezmoi age identity".to_string(),
                bitwarden_field: String::new(),
            },
            ..Default::default()
        }
    }

    fn unique_test_home(tag: &str) -> PathBuf {
        let dir = env::temp_dir().join(format!(
            "dotfiles-preapply-{tag}-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn pre_apply_age_fetch_installs_0600_verified_key_when_rbw_unlocked() {
        let home = unique_test_home("unlocked");
        let recipient = "age1testrecipient0000000000000000000000000000000000000000000";
        let mut data = test_vault_data(&["core", "secrets", "vault"], recipient);
        data.secrets.bitwarden_field = "private_key".to_string();

        let rbw_args_log = home.join("rbw-args.log");
        write_stub_exe(
            &home.join(".local/bin/rbw"),
            &format!(
                "#!/bin/sh\nprintf '%s\\n' \"$*\" >> '{}'\nif [ \"$1\" = \"unlocked\" ]; then exit 0; fi\nif [ \"$1\" = \"get\" ]; then printf 'AGE-SECRET-KEY-1TESTUNLOCKEDKEY\\n'; exit 0; fi\nexit 1\n",
                rbw_args_log.display()
            ),
        );
        write_stub_exe(
            &home.join(".local/bin/age-keygen"),
            &format!(
                "#!/bin/sh\nif [ \"$1\" = \"-y\" ] && grep -q '^AGE-SECRET-KEY-1TESTUNLOCKEDKEY$' \"$2\"; then\n  printf '{recipient}\\n'\n  exit 0\nfi\nexit 1\n"
            ),
        );

        // Pre-create a 0-byte key.txt to also verify empty files are replaced atomically.
        let key_path = home.join(".config/chezmoi/key.txt");
        fs::create_dir_all(key_path.parent().unwrap()).unwrap();
        fs::write(&key_path, "").unwrap();

        let uerr = Ui::stderr();
        try_fetch_age_identity_pre_apply_in(&data, &home, &uerr, None, Some(OsStr::new("")));

        assert!(key_path.is_file());
        assert_eq!(
            fs::read_to_string(&key_path).unwrap(),
            "AGE-SECRET-KEY-1TESTUNLOCKEDKEY\n"
        );
        assert_eq!(
            fs::metadata(&key_path).unwrap().permissions().mode() & 0o777,
            0o600
        );
        assert_eq!(
            fs::metadata(key_path.parent().unwrap())
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o700
        );
        let logged = fs::read_to_string(&rbw_args_log).unwrap();
        assert!(logged.contains("unlocked\n"), "{logged}");
        assert!(
            logged.contains("get --field private_key chezmoi age identity\n"),
            "{logged}"
        );

        let _ = fs::remove_dir_all(&home);
    }

    #[test]
    fn pre_apply_age_fetch_is_noop_when_rbw_locked() {
        let home = unique_test_home("locked");
        let data = test_vault_data(
            &["secrets", "vault"],
            "age1testrecipient0000000000000000000000000000000000000000000",
        );
        let get_called = home.join("rbw-get-called");
        write_stub_exe(
            &home.join(".local/bin/rbw"),
            &format!(
                "#!/bin/sh\nif [ \"$1\" = \"unlocked\" ]; then exit 1; fi\ntouch '{}'\nexit 0\n",
                get_called.display()
            ),
        );

        let uerr = Ui::stderr();
        try_fetch_age_identity_pre_apply_in(&data, &home, &uerr, None, Some(OsStr::new("")));

        assert!(!home.join(".config/chezmoi/key.txt").exists());
        assert!(!get_called.exists());
        let _ = fs::remove_dir_all(&home);
    }

    #[test]
    fn pre_apply_age_fetch_rejects_recipient_mismatch_and_cleans_temp_file() {
        let home = unique_test_home("mismatch");
        let data = test_vault_data(
            &["secrets", "vault"],
            "age1expectedrecipient000000000000000000000000000000000000000",
        );
        write_stub_exe(
            &home.join(".local/bin/rbw"),
            "#!/bin/sh\nif [ \"$1\" = \"unlocked\" ]; then exit 0; fi\nprintf 'AGE-SECRET-KEY-1WRONGKEY\\n'\n",
        );
        write_stub_exe(
            &home.join(".local/bin/age-keygen"),
            "#!/bin/sh\nprintf 'age1differentrecipient00000000000000000000000000000000000000\\n'\n",
        );

        let uerr = Ui::stderr();
        try_fetch_age_identity_pre_apply_in(&data, &home, &uerr, None, Some(OsStr::new("")));

        let parent = home.join(".config/chezmoi");
        assert!(!parent.join("key.txt").exists());
        let leftovers: Vec<_> = fs::read_dir(&parent)
            .unwrap()
            .filter_map(|e| e.ok())
            .collect();
        assert!(
            leftovers.is_empty(),
            "temp file leaked after recipient mismatch: {leftovers:?}"
        );
        let _ = fs::remove_dir_all(&home);
    }

    #[test]
    fn pre_apply_age_fetch_refuses_symlinked_target_and_skips_non_vault_hosts() {
        use std::os::unix::fs::symlink;

        // 1. Symlinked key.txt target must be refused without touching victim or invoking rbw.
        let sym_home = unique_test_home("symlink");
        let data = test_vault_data(
            &["secrets", "vault"],
            "age1expectedrecipient000000000000000000000000000000000000000",
        );
        let rbw_ran = sym_home.join("rbw-ran");
        write_stub_exe(
            &sym_home.join(".local/bin/rbw"),
            &format!("#!/bin/sh\ntouch '{}'\nexit 0\n", rbw_ran.display()),
        );
        let victim = sym_home.join("victim.txt");
        fs::write(&victim, "SAFE\n").unwrap();
        let key_path = sym_home.join(".config/chezmoi/key.txt");
        fs::create_dir_all(key_path.parent().unwrap()).unwrap();
        symlink(&victim, &key_path).unwrap();

        let uerr = Ui::stderr();
        try_fetch_age_identity_pre_apply_in(&data, &sym_home, &uerr, None, Some(OsStr::new("")));

        assert!(!rbw_ran.exists(), "rbw must not be invoked for symlinked key.txt");
        assert_eq!(fs::read_to_string(&victim).unwrap(), "SAFE\n");
        let _ = fs::remove_dir_all(&sym_home);

        // 2. Non-vault host (`secrets` without `vault`) must never invoke rbw.
        let non_vault_home = unique_test_home("nonvault");
        let non_vault_data = test_vault_data(
            &["core", "secrets"],
            "age1expectedrecipient000000000000000000000000000000000000000",
        );
        let non_vault_ran = non_vault_home.join("rbw-ran");
        write_stub_exe(
            &non_vault_home.join(".local/bin/rbw"),
            &format!("#!/bin/sh\ntouch '{}'\nexit 0\n", non_vault_ran.display()),
        );

        try_fetch_age_identity_pre_apply_in(
            &non_vault_data,
            &non_vault_home,
            &uerr,
            None,
            Some(OsStr::new("")),
        );

        assert!(
            !non_vault_ran.exists(),
            "non-vault host must never invoke rbw"
        );
        assert!(!non_vault_home.join(".config/chezmoi/key.txt").exists());
        let _ = fs::remove_dir_all(&non_vault_home);
    }

    #[test]
    fn pre_apply_age_fetch_fails_closed_when_age_keygen_missing() {
        let home = unique_test_home("no-keygen");
        let data = test_vault_data(
            &["secrets", "vault"],
            "age1expectedrecipient000000000000000000000000000000000000000",
        );
        let get_called = home.join("rbw-get-called");
        write_stub_exe(
            &home.join(".local/bin/rbw"),
            &format!(
                "#!/bin/sh\nif [ \"$1\" = \"unlocked\" ]; then exit 0; fi\ntouch '{}'\nprintf 'AGE-SECRET-KEY-1UNVERIFIED\\n'\n",
                get_called.display()
            ),
        );

        let uerr = Ui::stderr();
        try_fetch_age_identity_pre_apply_in(&data, &home, &uerr, None, Some(OsStr::new("")));

        assert!(
            !home.join(".config/chezmoi/key.txt").exists(),
            "must refuse installing unverified key when age-keygen is absent"
        );
        assert!(
            !get_called.exists(),
            "should fail closed before even reading secret when age-keygen is absent"
        );
        let _ = fs::remove_dir_all(&home);
    }

    #[test]
    fn pre_apply_age_fetch_no_clobber_preserves_concurrent_key() {
        let home = unique_test_home("noclobber");
        let recipient = "age1testrecipient0000000000000000000000000000000000000000000";
        let data = test_vault_data(&["secrets", "vault"], recipient);
        let key_path = home.join(".config/chezmoi/key.txt");

        write_stub_exe(
            &home.join(".local/bin/rbw"),
            "#!/bin/sh\nif [ \"$1\" = \"unlocked\" ]; then exit 0; fi\nprintf 'AGE-SECRET-KEY-1FROMRBW\\n'\n",
        );
        // Simulate a concurrent process installing key.txt while age-keygen is verifying the staged temp file.
        write_stub_exe(
            &home.join(".local/bin/age-keygen"),
            &format!(
                "#!/bin/sh\nprintf 'AGE-SECRET-KEY-1CONCURRENT\\n' > '{}'\nchmod 600 '{}'\nprintf '{recipient}\\n'\n",
                key_path.display(),
                key_path.display()
            ),
        );

        let uerr = Ui::stderr();
        try_fetch_age_identity_pre_apply_in(&data, &home, &uerr, None, Some(OsStr::new("")));

        assert_eq!(
            fs::read_to_string(&key_path).unwrap(),
            "AGE-SECRET-KEY-1CONCURRENT\n",
            "concurrently provisioned key must not be overwritten"
        );
        let parent_entries: Vec<_> = fs::read_dir(key_path.parent().unwrap())
            .unwrap()
            .filter_map(|e| e.ok())
            .map(|e| e.file_name())
            .collect();
        assert_eq!(parent_entries, vec![OsStr::new("key.txt")]);

        // Also directly exercise hard_link AlreadyExists path when key_path already exists.
        let staged = key_path.parent().unwrap().join(".staged.tmp");
        fs::write(&staged, "AGE-SECRET-KEY-1STAGED\n").unwrap();
        let installed = install_staged_key_no_clobber(&staged, &key_path).unwrap();
        let _ = fs::remove_file(&staged);
        assert!(!installed);
        assert_eq!(
            fs::read_to_string(&key_path).unwrap(),
            "AGE-SECRET-KEY-1CONCURRENT\n"
        );

        let _ = fs::remove_dir_all(&home);
    }

    #[test]
    fn sync_summary_renders_pending_companion_cleanly_without_reconcile_jargon() {
        let mut domains = BTreeMap::new();
        domains.insert("toolchain".into(), dom("ok", "up to date", None, None));
        domains.insert(
            "companion:example-net".into(),
            dom(
                "deferred",
                "companion 'example-net' not installed",
                Some("companion_not_installed"),
                Some("Install companion 'example-net' and run `dotfiles sync`"),
            ),
        );
        domains.insert(
            "companion:alpha-sync".into(),
            dom(
                "deferred",
                "companion 'alpha-sync' not installed",
                Some("companion_not_installed"),
                Some("Install companion 'alpha-sync' and run `dotfiles sync`"),
            ),
        );

        let res = build_sync_summary(
            &ReconcileLedger::Loaded(domains),
            false,
            &SystemSyncOutcome::SkippedClean,
            None,
            "0.7s",
        );
        assert!(!res.converged);
        assert!(res.is_warning && !res.is_error);
        assert_eq!(res.exit_code, 0);
        assert_eq!(res.headline, "~ verified · 2 pending");
        assert_eq!(res.lines.len(), 2, "{:?}", res.lines);
        assert_eq!(
            res.lines[0].text,
            "Pending · Companion (alpha-sync): companion 'alpha-sync' not installed — Install companion 'alpha-sync' and run `dotfiles sync`"
        );
        assert_eq!(
            res.lines[1].text,
            "Pending · Companion (example-net): companion 'example-net' not installed — Install companion 'example-net' and run `dotfiles sync`"
        );
        for line in &res.lines {
            assert!(!line.text.to_ascii_lowercase().contains("reconcil"));
        }
    }
}
