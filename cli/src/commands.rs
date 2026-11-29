use crate::doctor::{
    build_snapshot, home_dir, inspect_system_plan, load_chezmoi_data, print_doctor_pretty,
    run_capture, which,
};
use crate::model::SystemCheck;
use anyhow::{Result, bail};
use std::env;
use std::fs;
use std::io::{self, IsTerminal};
use std::os::unix::process::CommandExt;
use std::process::Command;

#[derive(Debug, Clone, Copy, Default)]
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

fn print_system_plan(plan: &SystemCheck, no_initramfs: bool, dry_run: bool) {
    let header = if dry_run {
        "dotfiles sync: [dry-run] pending / changes:"
    } else {
        "dotfiles sync: pending / changes:"
    };
    println!("{header}");
    for path in &plan.drifted_files {
        println!("  install   {path}");
    }
    for path in &plan.prune_files {
        println!("  remove    {path}");
    }
    for pkg in &plan.missing_packages {
        println!("  package   {pkg}");
    }
    if plan.manifest_needs_update {
        println!("  manifest  {}", plan.manifest_path);
    }
    if plan.needs_initramfs {
        if no_initramfs {
            println!("  initramfs skipped (--no-initramfs)");
        } else {
            println!("  initramfs rebuild via update-initramfs -u -k all (or dracut)");
        }
    }
}

pub fn exec_helper(name: &str, args: &[String]) -> Result<i32> {
    let binary = home_dir().join(".local/libexec/dotfiles").join(name);
    if !binary.is_file() {
        eprintln!(
            "dotfiles: helper '{name}' not found at {}; run 'chezmoi apply'",
            binary.display()
        );
        return Ok(1);
    }

    let err = Command::new(&binary).args(args).exec();
    Err(anyhow::anyhow!("failed to exec {}: {err}", binary.display()))
}

pub fn cmd_doctor(json_out: bool) -> Result<i32> {
    let snap = build_snapshot();
    if json_out {
        println!("{}", serde_json::to_string_pretty(&snap.report)?);
    } else {
        print_doctor_pretty(&snap.report);
    }
    Ok(if snap.report.status == "error" { 1 } else { 0 })
}

pub fn cmd_sync(opts: SyncOptions) -> Result<i32> {
    if which("chezmoi").is_none() {
        bail!("chezmoi not found on PATH");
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
                        eprintln!(
                            "dotfiles sync: warning: source repo ({src}) has {} uncommitted change(s):",
                            lines.len()
                        );
                    } else {
                        eprintln!(
                            "dotfiles sync: source repo ({src}) has {} uncommitted change(s); refusing to auto-stash during update:",
                            lines.len()
                        );
                    }
                    for line in lines.iter().take(10) {
                        eprintln!("  {line}");
                    }
                    if lines.len() > 10 {
                        eprintln!("  ... ({} more)", lines.len() - 10);
                    }
                    if !opts.dry_run {
                        eprintln!(
                            "Run `git -C {src} status` to inspect, then commit/stash/clean them before retrying `dotfiles sync --update`."
                        );
                        return Ok(1);
                    }
                }
                let (stash_rc, stashes, _) = run_capture("git", &["-C", &src, "stash", "list"]);
                if stash_rc == 0 && !stashes.is_empty() {
                    let count = stashes.lines().count();
                    eprintln!(
                        "dotfiles sync: note: {count} git stash entr{} in {src} (inspect with `git -C {src} stash list`)",
                        if count == 1 { "y" } else { "ies" }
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
        }
    }

    let plan = inspect_system_plan();
    let system_pending = matches!(&plan, Ok(p) if p.has_pending_changes());
    if let Ok(p) = &plan
        && p.has_pending_changes()
    {
        print_system_plan(p, opts.no_initramfs, opts.dry_run);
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
            .env("DOTFILES_SKIP_SYSTEM", "1")
            .status()?;
        return Ok(status.code().unwrap_or(1));
    }

    let mut system_will_skip = opts.no_sudo;
    if system_pending {
        let in_agent_jail = env::var("DOTFILES_AGENT_JAIL").as_deref() == Ok("1");
        let in_ci = env::var_os("CI").is_some_and(|v| !v.is_empty());
        let is_tty = io::stdin().is_terminal();

        if opts.no_sudo {
            eprintln!("dotfiles sync: skipping / changes (--no-sudo).");
        } else if sudo_cached() {
            // Sudo timestamp is already active; proceed without another prompt.
        } else if should_prompt_sudo(is_tty, opts.no_sudo, in_agent_jail, in_ci) {
            if which("sudo").is_none() {
                eprintln!("dotfiles sync: sudo not found on PATH; / changes will be skipped.");
                system_will_skip = true;
            } else {
                eprintln!("dotfiles sync: authenticating with sudo for / changes...");
                let auth_status = Command::new("sudo").arg("-v").status()?;
                if !auth_status.success() {
                    eprintln!("dotfiles sync: sudo authentication failed or cancelled; aborting.");
                    return Ok(auth_status.code().unwrap_or(1));
                }
            }
        } else {
            eprintln!(
                "dotfiles sync: non-interactive environment without cached sudo; / changes will be skipped."
            );
            system_will_skip = true;
        }
    }

    let mut apply_cmd = Command::new("chezmoi");
    apply_cmd.arg("apply");
    if opts.no_externals {
        apply_cmd.args(["--exclude", "externals"]);
    }
    if opts.no_sudo {
        apply_cmd.env("DOTFILES_SKIP_SYSTEM", "1");
    }
    if opts.no_initramfs {
        apply_cmd.env("DOTFILES_SKIP_INITRAMFS", "1");
    }
    let apply_status = apply_cmd.status()?;
    if !apply_status.success() {
        return Ok(apply_status.code().unwrap_or(1));
    }

    let mut verify_cmd = Command::new("chezmoi");
    verify_cmd.arg("verify");
    if system_will_skip && system_pending {
        if opts.no_externals {
            verify_cmd.args(["--exclude", "externals,scripts"]);
        } else {
            verify_cmd.args(["--exclude", "scripts"]);
        }
    } else if opts.no_externals {
        verify_cmd.args(["--exclude", "externals"]);
    }
    let verify_status = verify_cmd.status()?;
    if !verify_status.success() {
        eprintln!("dotfiles sync: `chezmoi verify` reported remaining drift.");
        return Ok(verify_status.code().unwrap_or(1));
    }

    if system_will_skip && system_pending {
        println!(
            "dotfiles sync: ~ verified (pending / changes skipped; run `dotfiles sync` on an interactive terminal)."
        );
    } else if matches!(&plan, Ok(p) if !p.skipped) {
        if matches!(inspect_system_plan(), Ok(post) if post.has_pending_changes()) {
            eprintln!(
                "dotfiles sync: ~ verified, but some / items remain pending (run `dotfiles doctor` for details)."
            );
        } else {
            println!("dotfiles sync: verified (~ and / converged).");
        }
    } else {
        println!("dotfiles sync: verified (~ converged).");
    }
    Ok(0)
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
    println!(
        "dev bundle (agents): {}",
        if agents.agent_tools_selected { "enabled" } else { "disabled" }
    );
    let mut jail = if agents.agent_jail_backends.is_empty() {
        "none".to_string()
    } else {
        agents.agent_jail_backends.join(", ")
    };
    if let Some(active) = &agents.active_jail {
        jail.push_str(&format!(" (active: {active})"));
    }
    println!("agent-jail backends: {jail}");
    println!(
        "hooks: key-guard={} notify={}",
        if agents.key_guard { "ok" } else { "missing" },
        if agents.agent_notify { "ok" } else { "missing" }
    );
    for name in ["claude", "codex", "agy", "pi"] {
        if let Some(info) = agents.agents.get(name) {
            let bin = info.binary.as_deref().unwrap_or("not installed");
            let guard = if name == "pi" {
                info.guard_extension.unwrap_or(false)
            } else {
                info.key_guard_configured.unwrap_or(false)
            };
            let mut line = format!(
                "  {name:<7} binary={bin} instructions={} guard={}",
                if info.instructions { "ok" } else { "missing" },
                if guard { "ok" } else { "missing" }
            );
            if let Some(sandbox) = info.sandbox_profile {
                line.push_str(&format!(
                    " sandbox={}",
                    if sandbox { "ok" } else { "missing" }
                ));
            }
            println!("{line}");
        }
    }
    Ok(0)
}

pub fn cmd_complete(kind: &str) -> Result<i32> {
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
        _ => {}
    }
    Ok(0)
}
