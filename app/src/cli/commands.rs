use crate::doctor::{
    ReconcileLedger, SetupDetailLine, build_doctor_snapshot, build_snapshot,
    format_setup_domain_lines, inspect_system_plan, load_reconcile_ledger, print_doctor_pretty,
};
use crate::infra::{
    ValidatedRuntime, home_dir, load_chezmoi_data, which, xdg_config_home, xdg_state_home,
};
use crate::overlay::{self, State};
use crate::model::{Trust, SetupState, SystemCheck, project_domain_state};
use crate::process::run_capture;
use crate::theme::{
    catalog::load_catalog,
    publish::{ThemePlan, ensure_locked},
    state::resolve_active_theme,
};
use crate::ui::{Spinner, Ui, format_duration};
use anyhow::{Result, bail, ensure};
use std::env;
use std::fs::{self, DirBuilder, OpenOptions};
use std::io::{self, IsTerminal, Write};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Instant, SystemTime, UNIX_EPOCH};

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
    for unit in &plan.pending_enables {
        u.print_detail("dim", &format!("{}  {unit}", u.green("enable   ")));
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

pub fn checked_runtime() -> Option<ValidatedRuntime> {
    ValidatedRuntime::resolve()
        .map_err(|err| {
            Ui::stderr().print_err_stderr(&format!("{err:#}"), None);
        })
        .ok()
}

pub fn cmd_alma_sandbox(dry_run: bool, args: &[String]) -> Result<i32> {
    // Clap consumes the separator; restore it before argparse sees payload flags.
    let flags = dry_run.then_some("--dry-run").into_iter().chain(["--"]);
    exec_helper(
        "alma-server-sandbox",
        flags.chain(args.iter().map(String::as_str)),
    )
}

pub fn exec_helper(
    name: &str,
    args: impl IntoIterator<Item = impl AsRef<std::ffi::OsStr>>,
) -> Result<i32> {
    let Some(rt) = checked_runtime() else {
        return Ok(1);
    };
    let binary = rt.helper(name);
    let err = Command::new(&binary)
        .env("DOTFILES_ENGINE_BIN", &rt.engine_bin)
        .args(args)
        .exec();
    Err(anyhow::anyhow!(
        "failed to exec {}: {err}",
        binary.display()
    ))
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

// chezmoi locates its BoltDB beside --config. Keep both private and temporary.
struct SyncFiles(PathBuf);

impl Drop for SyncFiles {
    fn drop(&mut self) { let _ = fs::remove_dir_all(&self.0); }
}

impl SyncFiles {
    fn new() -> Result<Self> {
        let stamp = SystemTime::now().duration_since(UNIX_EPOCH)?.as_nanos();
        let dir = env::temp_dir().join(format!("dotfiles-sync-{}-{stamp}", std::process::id()));
        DirBuilder::new().mode(0o700).create(&dir)?;
        Ok(Self(dir))
    }

    fn write(&self, name: &str, bytes: &[u8]) -> Result<PathBuf> {
        let path = self.0.join(name);
        OpenOptions::new().write(true).create_new(true).mode(0o600).open(&path)?.write_all(bytes)?;
        Ok(path)
    }

    fn refresh(&self, home: &Path, dry: bool) -> Result<PathBuf> {
        crate::infra::ensure_migrated_chezmoi_config(home)?;
        let real = xdg_config_home(home).join("chezmoi/chezmoi.toml");
        let old = crate::infra::read_config_file(&real, 0o022)?;
        let tmp = self.write("chezmoi.toml", old.as_deref().unwrap_or_default())?;
        if dry {
            let db = real.with_file_name("chezmoistate.boltdb");
            if db.symlink_metadata().is_ok_and(|m| m.is_file()) {
                let mut src = OpenOptions::new().read(true).custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK).open(db)?;
                ensure!(src.metadata()?.is_file(), "unsafe chezmoi database");
                let mut dst = OpenOptions::new().write(true).create_new(true).mode(0o600)
                    .open(self.0.join("chezmoistate.boltdb"))?;
                io::copy(&mut src, &mut dst)?;
            }
        }
        let args = ["--no-tty", "init", "--promptDefaults"];
        ensure!(Command::new("chezmoi").arg("--config").arg(&tmp).args(args).status()?.success(),
            "cannot render candidate chezmoi.toml");
        if !dry && old.as_ref() != Some(&fs::read(&tmp)?) {
            ensure!(Command::new("chezmoi").args(args).status()?.success(), "chezmoi init failed");
        }
        Ok(tmp)
    }
}

fn preview_config(files: &SyncFiles, flags: &[&str], mut cmd: Command) -> Result<Option<PathBuf>> {
    let (rc, source, _) = run_capture("chezmoi", &[flags, &["source-path"]].concat());
    let template = Path::new(&source).join("private_dot_config/dotfiles/reconcile.json.tmpl");
    if rc != 0 || !template.is_absolute() || !template.is_file() {
        return Ok(None);
    }
    let rendered = cmd.args(flags).arg("execute-template")
        .stdin(fs::File::open(template)?)
        .output()?;
    if !rendered.status.success() || rendered.stdout.is_empty() {
        bail!(
            "cannot render reconcile.json: {}",
            String::from_utf8_lossy(&rendered.stderr).trim()
        );
    }
    Ok(Some(files.write("reconcile.json", &rendered.stdout)?))
}

pub fn cmd_sync(opts: SyncOptions) -> Result<i32> {
    let Some(rt) = checked_runtime() else {
        return Ok(1);
    };
    let reconcile_bin = rt.helper("dotfiles-reconcile");
    let home = home_dir();
    if which("chezmoi").is_none() {
        bail!("chezmoi not found on PATH");
    }
    let started = Instant::now();
    let u = Ui::stdout();
    let uerr = Ui::stderr();

    let writer_lock = if !opts.dry_run {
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

    let state = overlay::state()?;
    let mut overlay_pull_pending = false;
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
                .args(["update", "--apply=false", "--init=false"])
                .status()?;
            if !pull_status.success() {
                return Ok(pull_status.code().unwrap_or(1));
            }
        } else {
            uerr.print_note_stderr("Previewing local checkouts without fetching remotes", None);
        }
        overlay_pull_pending = state == State::Offline;
        if state == State::Available && overlay::pull_pending(opts.dry_run) {
            if opts.dry_run {
                uerr.print_warn_stderr("dotfiles-private has uncommitted changes or cannot be inspected", None);
            } else {
                overlay_pull_pending = true;
            }
        }
    }

    let offline = state == State::Offline || overlay_pull_pending;
    let files = SyncFiles::new()?;
    let candidate = if offline { None } else { Some(files.refresh(&home, opts.dry_run)?) };
    if !opts.dry_run && state == State::Available && overlay::state()? == State::Available {
        overlay::record()?;
    }
    let mut flags = Vec::new();
    if let Some(path) = candidate.as_ref().filter(|_| opts.dry_run) {
        flags.extend(["--config", path.to_str().ok_or_else(|| anyhow::anyhow!("invalid config path"))?]);
    }
    let data = crate::infra::load_data_with(&flags).map_err(anyhow::Error::msg)?;
    data.secrets.validate()?;
    let target = data.active_target()?;
    let trust = target.trust;
    let theme = resolve_active_theme(&home, Some(&data.theme));

    let mode_title = match (opts.update, opts.dry_run) {
        (true, true) => "sync --update (dry-run)",
        (true, false) => "sync --update",
        (false, true) => "sync (dry-run)",
        (false, false) => "sync",
    };
    let mut ctx_parts = Vec::new();
    if !target.name.is_empty() {
        ctx_parts.push(u.bold_cyan(&target.name));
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

    let plan = inspect_system_plan(&data, &flags, offline);
    // Don't let template digests read a partially updated or unreadable tree.
    let public = || {
        let mut cmd = Command::new("chezmoi");
        if offline || matches!(&plan, Ok(p) if p.skipped && p.status == "warn") {
            cmd.env("DOTFILES_OVERLAY_OFFLINE", "1");
        }
        cmd
    };
    let system_pending = matches!(&plan, Ok(p) if p.has_pending_changes());
    if let Ok(p) = &plan
        && p.has_pending_changes()
    {
        print_system_plan(&u, p, opts.no_initramfs, opts.dry_run);
    }

    if opts.dry_run {
        let mut args = flags.clone();
        args.extend(["apply", "--dry-run", "--verbose"]);
        if opts.no_externals {
            args.push("--exclude");
            args.push("externals");
        }
        let status = public()
            .args(&args)
            .env("DOTFILES_SYNC_MANAGED", "1")
            .env("DOTFILES_SKIP_SYSTEM", "1")
            .status()?;
        if !status.success() {
            return Ok(status.code().unwrap_or(1));
        }
        if let Some(cat) = load_catalog(&home)? {
            let plan = ThemePlan::ensure(&home, &cat, Some(&data.theme), Default::default())?;
            if plan.changed() {
                print!("{}", plan.preview());
            }
        }
        {
            let mut rec_cmd = crate::provider_exec::reconcile_command(&reconcile_bin);
            rec_cmd.args(["--trigger", "sync", "--dry-run"]);
            if offline { rec_cmd.env("DOTFILES_OVERLAY_OFFLINE", "1"); }
            if let Some(path) = &candidate { rec_cmd.env("DOTFILES_PREVIEW_CONFIG", path); }
            let temporary = preview_config(&files, &flags, public())?;
            if let Some(path) = &temporary {
                rec_cmd.arg("--config").arg(path);
            } else if !xdg_config_home(&home)
                .join("dotfiles/reconcile.json")
                .try_exists()?
            {
                uerr.print_note_stderr(
                    "skipping reconcile preview: configuration not yet available",
                    None,
                );
                return Ok(0);
            }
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

    let missing = |key: &crate::model::AgeKeyConfig| {
        !key.age_recipient.is_empty() && !overlay::key_present(&home.join(key.identity()))
    };
    let shared = &data.secrets.shared;
    if trust == Trust::Personal && (missing(shared) || data.secrets.personal.as_ref().is_some_and(missing)) {
        let payload = serde_json::json!({
            "schema_version": 3,
            "target": target.name,
            "kind": target.kind(),
            "host": if target.is_profile { "" } else { target.name.as_str() },
            "profile": target.profile.as_deref().unwrap_or(""),
            "trust": trust,
            "manage_system": target.manage_system,
            "bundles": target.bundles,
            "secrets": data.secrets,
        });
        let cfg = files.write("secrets.json", &serde_json::to_vec(&payload)?)?;
        let _ = crate::provider_exec::reconcile_command(&reconcile_bin)
            .args(["--trigger", "sync", "--domain", "secrets", "--config"])
            .arg(cfg).env("DOTFILES_SYNC_KEYLESS", if missing(shared) { "1" } else { "0" }).status();
    }
    let key_present_before_apply = !missing(shared);

    let mut apply_cmd = public();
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

    let mut verify_cmd = public();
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

    // Use the existing outer writer gate, before reconcile takes its own lock.
    if let Some(cat) = load_catalog(&home)? {
        let gate = writer_lock
            .as_ref()
            .expect("non-preview sync holds the writer gate");
        let report = ensure_locked(&home, &cat, Some(&data.theme), gate)?;
        if report.changed() {
            u.print_detail("dim", &report.summary());
        }
    }

    let reconcile_exit_code = {
        let mut rec_cmd = crate::provider_exec::reconcile_command(&reconcile_bin);
        rec_cmd.args(["--trigger", "sync"]);
        if offline { rec_cmd.env("DOTFILES_OVERLAY_OFFLINE", "1"); }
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
    };

    if !offline && (state == State::Available || data.overlay.attached) {
        ensure!(verify_cmd.status()?.success(), "public targets drifted after overlay reconcile");
    }
    let elapsed = format_duration(started.elapsed());
    let state_dir = xdg_state_home(&home).join("dotfiles");
    let ledger = load_reconcile_ledger(&state_dir);
    let upgrade_pending = has_upgrade_pending_marker(&state_dir);
    let system_outcome = if system_will_skip && system_pending {
        SystemSyncOutcome::SkippedPending
    } else if matches!(&plan, Ok(p) if !p.skipped) {
        match inspect_system_plan(&data, &flags, offline) {
            Ok(post) if post.skipped => SystemSyncOutcome::SkippedClean,
            Ok(post) if post.has_pending_changes() => SystemSyncOutcome::StillPending,
            Ok(_) => SystemSyncOutcome::Verified,
            Err(err) => SystemSyncOutcome::VerifyError(err),
        }
    } else {
        SystemSyncOutcome::SkippedClean
    };

    let summary = build_sync_summary(
        &ledger,
        upgrade_pending,
        overlay_pull_pending,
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
struct SyncFinalSummary {
    lines: Vec<SetupDetailLine>,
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
    overlay_pull_pending: bool,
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
            let domain_summary = format_setup_domain_lines(domains);
            lines.extend(domain_summary.lines);
            failed_count = domain_summary.failed_count;
            pending_count = domain_summary.pending_count;
            system_already_pending = domains
                .get("system")
                .is_some_and(|d| project_domain_state(d) == SetupState::Pending);
        }
        ReconcileLedger::Corrupt(err) => {
            ledger_corrupt = true;
            lines.push(SetupDetailLine {
                severity: "warn",
                text: format!(
                    "Warning · setup state ledger unreadable ({err}) — run `dotfiles doctor`"
                ),
            });
        }
        ReconcileLedger::Missing => {}
    }

    if overlay_pull_pending {
        pending_count += 1;
        lines.push(SetupDetailLine {
            severity: "warn",
            text: "Pending · Private checkout not updated; check git status and retry dotfiles sync --update".into(),
        });
    }

    if upgrade_pending {
        pending_count += 1;
        lines.push(SetupDetailLine {
            severity: "warn",
            text: "Pending · Upgrade recovery: run `dotfiles upgrade --recover`".to_string(),
        });
    }

    match system_outcome {
        SystemSyncOutcome::SkippedPending if !system_already_pending => {
            pending_count += 1;
            lines.push(SetupDetailLine {
                severity: "warn",
                text: "Pending · System (/): / changes skipped — run `dotfiles sync` interactively"
                    .to_string(),
            });
        }
        SystemSyncOutcome::StillPending if !system_already_pending => {
            pending_count += 1;
            lines.push(SetupDetailLine {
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

pub(super) fn cmd_agent_jail(action: super::AgentJailAction) -> Result<i32> {
    use super::{AgentJailAction::*, ToggleState};
    use crate::jail::{expand_home, overrides};

    let home = home_dir();
    let writable = matches!(action, AddRw { .. } | RemoveRw { .. });
    let ov = match action {
        Show { json } => {
            let summary = overrides::summarize(&home);
            if json {
                println!("{}", serde_json::to_string_pretty(&summary)?);
            } else {
                println!(
                    "Jail defaults: {}\nState: {}",
                    summary.label(),
                    summary.path
                );
                if let Some(error) = summary.error {
                    println!("{error}");
                } else {
                    let ov = summary.overrides;
                    for (name, enabled) in [
                        ("SSH", ov.allow_ssh),
                        ("Herdr", ov.allow_herdr),
                        ("X11", ov.allow_x11),
                        ("gh-agent PAT", !ov.mask_gh),
                    ] {
                        println!("{name}: {}", if enabled { "on" } else { "off" });
                    }
                    for (kind, paths) in [("RO", ov.extra_ro), ("RW", ov.extra_rw)] {
                        for entry in paths {
                            let mark = if entry.enabled { "x" } else { " " };
                            let missing = if Path::new(&entry.path).is_dir() {
                                ""
                            } else {
                                " [missing]"
                            };
                            println!("[{mark}] Extra {kind}: {}{missing}", entry.path);
                        }
                    }
                }
                println!("Always enforced (locked): {}", overrides::LOCKED);
            }
            return Ok(0);
        }
        Reset => {
            if overrides::reset(&home)? {
                println!("Removed jail overrides.");
            } else {
                println!("Jail defaults already strict.");
            }
            return Ok(0);
        }
        Set {
            ssh,
            herdr,
            x11,
            gh,
        } => {
            let mut ov = overrides::load_for_mutation(&home)?;
            for (value, setting) in [
                (ssh, &mut ov.allow_ssh),
                (herdr, &mut ov.allow_herdr),
                (x11, &mut ov.allow_x11),
            ] {
                if let Some(value) = value {
                    *setting = value == ToggleState::On;
                }
            }
            if let Some(gh) = gh {
                ov.mask_gh = gh == ToggleState::Off;
            }
            ov
        }
        AddRo { path } | AddRw { path } => {
            let mut ov = overrides::load_for_mutation(&home)?;
            let path = overrides::validate_local_path(&home, &path, writable)?;
            overrides::add_path(&mut ov, writable, path, true);
            ov
        }
        RemoveRo { path } | RemoveRw { path } => {
            let mut ov = overrides::load_for_mutation(&home)?;
            let raw = path.trim();
            let expanded = expand_home(Path::new(raw), &home);
            let canonical = expanded.canonicalize().ok();
            if ![
                Some(raw),
                expanded.to_str(),
                canonical.as_deref().and_then(Path::to_str),
            ]
            .into_iter()
            .flatten()
            .any(|path| overrides::remove_path(&mut ov, writable, path))
            {
                bail!("no matching jail path: {raw}");
            }
            ov
        }
    };
    overrides::save(&home, &ov)?;
    println!("Saved jail defaults.");
    Ok(0)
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
    u.print_submeta(&format!("Jail defaults: {}", agents.jail_overrides.label()));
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

    if kind == "themes" && let Some(cat) = load_catalog(&home_dir())? {
        for (slug, spec) in cat.themes {
            let desc = spec.description.replace(':', "\\:");
            println!("{slug}:{desc}");
        }
        return Ok(0);
    }
    let data = if crate::infra::in_agent_jail() {
        let (_, d) = crate::infra::deployed_context(&home_dir());
        if !d.has_targets() {
            return Ok(0);
        }
        d
    } else {
        let Ok(d) = load_chezmoi_data() else {
            return Ok(0);
        };
        d
    };
    match kind {
        "themes" => {
            for (slug, spec) in &data.themes {
                let desc = spec.description.replace(':', "\\:");
                println!("{slug}:{desc}");
            }
        }
        "machines" => {
            for (name, spec) in &data.hosts {
                let desc = spec.description.replace(':', "\\:");
                println!("{name}:{desc}");
            }
            for (name, spec) in &data.profiles {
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
    use crate::model::ReconcileDomainSummary;
    use std::collections::BTreeMap;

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
            false,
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
            false,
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
            false,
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
