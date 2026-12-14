use crate::doctor::{
    build_doctor_snapshot, build_snapshot, home_dir, inspect_system_plan, load_chezmoi_data,
    print_doctor_pretty, run_capture, which,
};
use crate::model::SystemCheck;
use crate::ui::{Spinner, Ui, format_duration};
use anyhow::{Result, bail};
use std::env;
use std::fs;
use std::io::{self, IsTerminal};
use std::os::unix::process::CommandExt;
use std::process::Command;
use std::time::Instant;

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

pub fn cmd_sync(opts: SyncOptions) -> Result<i32> {
    if which("chezmoi").is_none() {
        bail!("chezmoi not found on PATH");
    }
    let started = Instant::now();
    let u = Ui::stdout();
    let uerr = Ui::stderr();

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

    // Pre-apply secrets pass: if the host selects both `secrets` and `vault` and the age key
    // is not yet present, attempt an unlocked Bitwarden fetch before `chezmoi apply` so
    // encrypted files converge in a single pass.
    let reconcile_bin = home_dir().join(".local/libexec/dotfiles/dotfiles-reconcile");
    let age_path = chezmoi_data.as_ref().and_then(|data| {
        let m_bundles = data
            .machines
            .get(&data.machine)
            .map(|m| m.bundles.as_slice())
            .unwrap_or(&[]);
        if !m_bundles.iter().any(|b| b == "secrets") {
            return None;
        }
        let age_rel = if data.secrets.age_identity.is_empty() {
            ".config/chezmoi/key.txt"
        } else {
            data.secrets.age_identity.as_str()
        };
        Some((
            home_dir().join(age_rel),
            m_bundles.iter().any(|b| b == "vault"),
        ))
    });
    if reconcile_bin.is_file()
        && let Some((ref key_path, true)) = age_path
        && !key_path.is_file()
    {
        let _ = Command::new(&reconcile_bin)
            .args(["--trigger", "sync", "--domain", "secrets"])
            .status();
    }

    let age_existed_before_apply = age_path.as_ref().is_some_and(|(p, _)| p.is_file());

    let run_apply_and_verify = || -> Result<Option<i32>> {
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
            return Ok(Some(apply_status.code().unwrap_or(1)));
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
            return Ok(Some(verify_status.code().unwrap_or(1)));
        }
        Ok(None)
    };

    if let Some(code) = run_apply_and_verify()? {
        return Ok(code);
    }

    let run_reconcile = || -> Result<Option<i32>> {
        if !reconcile_bin.is_file() {
            return Ok(None);
        }
        let mut rec_cmd = Command::new(&reconcile_bin);
        rec_cmd.args(["--trigger", "sync"]);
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
            uerr.print_err_stderr(
                "reconciliation failed",
                Some("`dotfiles reconcile` reported errors; run `dotfiles doctor`"),
            );
            return Ok(Some(rec_status.code().unwrap_or(1)));
        }
        Ok(None)
    };

    if let Some(code) = run_reconcile()? {
        return Ok(code);
    }

    // If reconciliation acquired a brand-new age identity (for instance on first
    // deployment of dotfiles-reconcile or after pixi installed rbw), apply the
    // newly decryptable targets and converge dependent domains in the same command.
    if !age_existed_before_apply && age_path.as_ref().is_some_and(|(p, _)| p.is_file()) {
        uerr.print_note_stderr(
            "age identity acquired; applying encrypted targets...",
            None,
        );
        if let Some(code) = run_apply_and_verify()? {
            return Ok(code);
        }
        if let Some(code) = run_reconcile()? {
            return Ok(code);
        }
    }

    let elapsed = format_duration(started.elapsed());
    if system_will_skip && system_pending {
        u.print_ok(
            "~ verified",
            Some(&format!(
                "pending / changes skipped — run `dotfiles sync` interactively ({elapsed})"
            )),
        );
    } else if matches!(&plan, Ok(p) if !p.skipped) {
        match inspect_system_plan() {
            Ok((post, _, _)) if post.skipped => {
                u.print_ok("converged", Some(&format!("~ verified ({elapsed})")));
            }
            Ok((post, _, _)) if post.has_pending_changes() => {
                uerr.print_warn_stderr(
                    "~ verified, / items still pending",
                    Some(&format!("run `dotfiles doctor` ({elapsed})")),
                );
            }
            Ok(_) => {
                u.print_ok("converged", Some(&format!("~ and / verified ({elapsed})")));
            }
            Err(err) => {
                uerr.print_warn_stderr(
                    "~ verified, could not verify / state",
                    Some(&format!("{err} ({elapsed})")),
                );
            }
        }
    } else {
        u.print_ok("converged", Some(&format!("~ verified ({elapsed})")));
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
    let u = Ui::stdout();
    let sep = u.sep();
    let bundle_label = if agents.agent_tools_selected {
        "dev bundle"
    } else {
        "dev disabled"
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

fn parse_sheldon_plugin_names(home: &std::path::Path) -> Vec<String> {
    let mut names = std::collections::BTreeSet::new();
    let lock_path = home.join(".local/share/sheldon/plugins.lock");
    if let Ok(text) = fs::read_to_string(&lock_path) {
        let mut in_plugin = false;
        for raw in text.lines() {
            let line = raw.trim();
            if line == "[[plugins]]" {
                in_plugin = true;
                continue;
            }
            if line.starts_with('[') {
                in_plugin = false;
                continue;
            }
            if in_plugin
                && let Some(rest) = line.strip_prefix("name")
                && let Some(rhs) = rest.trim_start().strip_prefix('=')
            {
                let val = rhs.trim().trim_matches('"').trim_matches('\'');
                if !val.is_empty() {
                    names.insert(val.to_string());
                }
            }
        }
    }
    if names.is_empty()
        && let Ok(text) = fs::read_to_string(home.join(".config/sheldon/plugins.toml"))
    {
        for raw in text.lines() {
            let line = raw.trim();
            if let Some(rest) = line.strip_prefix("[plugins.")
                && let Some(name) = rest.strip_suffix(']')
                && !name.is_empty()
                && !name.contains('.')
            {
                names.insert(name.trim_matches('"').trim_matches('\'').to_string());
            }
        }
    }
    names.into_iter().collect()
}

pub fn cmd_complete(kind: &str) -> Result<i32> {
    // Fast-path (<2 ms): read compiled `upgrade_catalog` directly from reconcile.json
    // without spawning `chezmoi data`.
    if kind == "upgrade-targets"
        && let Some(cat) = crate::upgrade::load_compiled_upgrade_catalog()
    {
        for (name, desc) in crate::upgrade::completion_candidates_from_catalog(&cat) {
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
                let kind_label = if spec.fonts.is_some() {
                    "font"
                } else if spec.filename.as_deref().is_some_and(|f| f.ends_with(".xpi")) {
                    "plugin"
                } else {
                    "app"
                };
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
        "upgrade-targets" => {
            let mut entries: std::collections::BTreeMap<String, String> =
                std::collections::BTreeMap::new();

            // Built-in @groups (layer + semantic)
            for (group, desc) in [
                ("@mise", "All mise tools"),
                ("@pixi", "All pixi global environments"),
                ("@fetch", "All dotfiles-fetch downloads"),
                ("@sheldon", "All sheldon Zsh plugins"),
                ("@agents", "Coding agents and workspace tools"),
                ("@apps", "Managed GUI/app downloads"),
                ("@fonts", "Managed font families"),
                ("@zotero", "Zotero desktop, plugins, and MCP/CLI bridge"),
                ("@lsp", "Language servers, formatters, and linters"),
                ("@runtimes", "Language runtimes and build systems"),
                ("@shell", "Zsh, prompt, navigation, and shell plugins"),
                ("@zsh", "Alias for @shell"),
            ] {
                entries.insert(group.to_string(), desc.to_string());
            }
            for (bname, bspec) in &data.bundles {
                let key = format!("@{bname}");
                entries.entry(key).or_insert_with(|| {
                    if bspec.description.is_empty() {
                        format!("Bundle {bname}")
                    } else {
                        bspec.description.clone()
                    }
                });
            }

            // Active bundles for this machine (respecting intentionally empty bundles like `container`)
            let active_bundles: Vec<&str> = match data.machines.get(&data.machine) {
                Some(m) => m.bundles.iter().map(String::as_str).collect(),
                None => data.bundles.keys().map(String::as_str).collect(),
            };

            let mut active_mise = std::collections::BTreeSet::new();
            let mut active_pixi = std::collections::BTreeSet::new();
            let mut active_fetch = std::collections::BTreeSet::new();
            for bname in active_bundles {
                if let Some(bspec) = data.bundles.get(bname) {
                    active_mise.extend(bspec.mise.iter().cloned());
                    active_pixi.extend(bspec.packages.iter().cloned());
                    active_fetch.extend(bspec.downloads.iter().cloned());
                }
            }

            for id in active_mise {
                let desc = data
                    .mise
                    .get(&id)
                    .map(|s| {
                        if s.description.is_empty() {
                            format!("[mise] {}", s.tool)
                        } else {
                            format!("[mise] {}", s.description)
                        }
                    })
                    .unwrap_or_else(|| "[mise] tool".to_string());
                entries.insert(id, desc);
            }
            for pkg in active_pixi {
                entries
                    .entry(pkg)
                    .or_insert_with(|| "[pixi] global environment".to_string());
            }
            for id in active_fetch {
                let kind = data
                    .downloads
                    .get(&id)
                    .map(|s| {
                        if s.fonts.is_some() {
                            "font"
                        } else if s.filename.as_deref().is_some_and(|f| f.ends_with(".xpi")) {
                            "plugin"
                        } else {
                            "app"
                        }
                    })
                    .unwrap_or("download");
                entries
                    .entry(id)
                    .or_insert_with(|| format!("[fetch] {kind}"));
            }
            for plugin in parse_sheldon_plugin_names(&home_dir()) {
                entries
                    .entry(plugin)
                    .or_insert_with(|| "[sheldon] zsh plugin".to_string());
            }

            for (name, desc) in entries {
                let esc_name = name.replace(':', "\\:");
                let esc_desc = desc.replace(':', "\\:");
                println!("{esc_name}:{esc_desc}");
            }
        }
        _ => {}
    }
    Ok(0)
}
