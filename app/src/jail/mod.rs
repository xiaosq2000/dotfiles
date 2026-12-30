mod landlock;
pub(crate) mod overrides;
mod plan;
pub(crate) use plan::expand_home;
pub(crate) mod policy;

use anyhow::{Context, Result, bail, ensure};
use clap::Parser;
pub use landlock::sandbox_backend_ready;
use landlock::{bwrap_available, enforce_landlock_net_denylist, landlock_abi_version};
use plan::{Access, build_bwrap_argv, collect_plan, prepare_sandbox_env, stage_absent_rw_masks};
use serde::Serialize;
use std::collections::BTreeMap;
use std::fs;
use std::os::unix::fs::{DirBuilderExt, MetadataExt};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Command;

/// Run a coding agent or command inside a bubblewrap + Landlock sandbox.
#[derive(Debug, Parser)]
#[command(bin_name = "dotfiles jail")]
struct Args {
    /// Writable workspace (default: current directory)
    #[arg(long, value_name = "DIR")]
    workspace: Option<PathBuf>,
    /// Additional writable directory (repeatable)
    #[arg(long, value_name = "DIR")]
    rw: Vec<PathBuf>,
    /// Additional read-only directory (repeatable)
    #[arg(long, value_name = "DIR")]
    ro: Vec<PathBuf>,
    /// Ignore saved defaults and DOTFILES_JAIL_* settings
    #[arg(long)]
    strict: bool,
    /// Ignore inherited read-only directories
    #[arg(long)]
    no_ro: bool,
    /// Ignore inherited writable directories
    #[arg(long)]
    no_rw: bool,
    /// Agent profile whose own state and auth stay accessible
    #[arg(long, default_value = "auto", value_parser = ["auto", "none", "claude", "codex", "agy", "pi"])]
    agent: String,
    /// Prepend the agent binary and apply interactive wrapper defaults
    #[arg(long, value_parser = ["claude", "codex", "agy", "pi"])]
    wrap: Option<String>,
    #[arg(long, default_value = "auto", value_parser = ["auto", "bwrap"])]
    backend: String,
    /// Override the deployed dotfiles/policy.json
    #[arg(long, value_name = "FILE")]
    policy: Option<PathBuf>,
    /// Disable scoped GitHub CLI access (DOTFILES_JAIL_MASK_GH=1)
    #[arg(long)]
    mask_gh: bool,
    /// Expose the Herdr control socket (DOTFILES_JAIL_ALLOW_HERDR=1)
    #[arg(long)]
    allow_herdr: bool,
    /// Expose SSH_AUTH_SOCK and public SSH metadata (DOTFILES_JAIL_ALLOW_SSH=1)
    #[arg(long)]
    allow_ssh: bool,
    /// Expose DISPLAY and X11 sockets (DOTFILES_JAIL_ALLOW_X11=1)
    #[arg(long)]
    allow_x11: bool,
    /// Disable inherited SSH access
    #[arg(long, overrides_with = "allow_ssh")]
    no_ssh: bool,
    /// Disable inherited Herdr access
    #[arg(long, overrides_with = "allow_herdr")]
    no_herdr: bool,
    /// Disable inherited X11 access
    #[arg(long, overrides_with = "allow_x11")]
    no_x11: bool,
    /// Restore scoped GitHub CLI access
    #[arg(long, overrides_with = "mask_gh")]
    no_mask_gh: bool,
    /// Enter the sandbox even when already jailed
    #[arg(long)]
    force: bool,
    /// Print the sandbox plan without executing
    #[arg(long)]
    dry_run: bool,
    /// Command to execute
    #[arg(trailing_var_arg = true, required_unless_present = "wrap")]
    command: Vec<String>,
}

fn binary_agent(binary: &str) -> Option<&'static str> {
    match Path::new(binary)
        .file_name()?
        .to_str()?
        .to_ascii_lowercase()
        .as_str()
    {
        "claude" => Some("claude"),
        "codex" => Some("codex"),
        "agy" | "antigravity" => Some("agy"),
        "pi" => Some("pi"),
        _ => None,
    }
}

fn is_passthrough(agent: &str, args: &[String]) -> bool {
    let Some(first) = args.first().map(String::as_str) else {
        return false;
    };
    if matches!(
        first,
        "-h" | "--help"
            | "-v"
            | "-V"
            | "--version"
            | "doctor"
            | "help"
            | "install"
            | "plugin"
            | "plugins"
            | "update"
    ) {
        return true;
    }
    match agent {
        "claude" => matches!(first, "auth" | "config" | "mcp" | "setup-token"),
        "codex" => {
            first.starts_with("migrate-")
                || matches!(
                    first,
                    "agents"
                        | "apply"
                        | "archive"
                        | "completion"
                        | "debug"
                        | "delete"
                        | "features"
                        | "login"
                        | "logout"
                        | "mcp"
                        | "queue"
                        | "sandbox"
                        | "unarchive"
                )
        }
        "agy" => matches!(
            first,
            "agent" | "agents" | "changelog" | "mcp" | "mic-serve" | "models" | "remote-control"
        ),
        "pi" if first == "mcp" => matches!(
            args.get(1).map(String::as_str),
            Some("add" | "remove" | "login" | "logout" | "-h" | "--help")
        ),
        "pi" => matches!(first, "auth" | "config" | "list" | "remove" | "uninstall"),
        _ => false,
    }
}

fn extract_codex_paths(args: &[String]) -> (Option<PathBuf>, Vec<PathBuf>) {
    let mut workspace = None;
    let mut extra = vec![];
    let mut tokens = args.iter().map(String::as_str);
    while let Some(token) = tokens.next() {
        match token {
            "--" => break,
            "-C" | "--cd" => {
                if let Some(dir) = tokens.next() {
                    workspace = Some(dir.into());
                }
            }
            "--add-dir" => {
                if let Some(dir) = tokens.next() {
                    extra.push(dir.into());
                }
            }
            _ => {
                if let Some(dir) = token.strip_prefix("--cd=") {
                    workspace = Some(dir.into());
                }
                if let Some(dir) = token.strip_prefix("--add-dir=") {
                    extra.push(dir.into());
                }
            }
        }
    }
    (workspace, extra)
}

fn explicit_sandbox(args: &[String]) -> bool {
    let mut tokens = args.iter().map(String::as_str);
    while let Some(token) = tokens.next() {
        match token {
            "--" => break,
            "-s" | "--sandbox" | "--dangerously-bypass-approvals-and-sandbox" => return true,
            "-c" | "--config" => {
                if tokens.next().is_some_and(|s| s.contains("sandbox_mode")) {
                    return true;
                }
            }
            _ if token.starts_with("--sandbox=")
                || (token.starts_with("--config=") && token.contains("sandbox_mode")) =>
            {
                return true;
            }
            _ => (),
        }
    }
    false
}

fn adapt_agent_cmd(cmd: &mut Vec<String>, jailed: bool, wrap_mode: bool) {
    let Some(agent) = binary_agent(&cmd[0]) else {
        return;
    };
    let args = &cmd[1..];
    if is_passthrough(agent, args) {
        return;
    }
    let mut prefix = vec![];
    if agent == "agy" && wrap_mode && !args.iter().any(|s| s == "--dangerously-skip-permissions") {
        prefix.push("--dangerously-skip-permissions");
    }
    if agent == "codex" && jailed {
        // The outer namespace enforces isolation. Don't nest bwrap or connect
        // to an unjailed host daemon with the inner sandbox disabled.
        if !explicit_sandbox(args) {
            prefix.extend(["-s", "danger-full-access"]);
        }
        if !args
            .iter()
            .take_while(|s| *s != "--")
            .any(|s| matches!(s.as_str(), "--no-daemon" | "--remote") || s.starts_with("--remote="))
        {
            prefix.push("--no-daemon");
        }
    }
    cmd.splice(1..1, prefix.into_iter().map(String::from));
}

fn environment() -> BTreeMap<String, String> {
    std::env::vars_os()
        .filter_map(|(key, value)| Some((key.into_string().ok()?, value.into_string().ok()?)))
        .collect()
}

fn exec_direct(cmd: &[String]) -> Result<i32> {
    Err(Command::new(&cmd[0]).args(&cmd[1..]).exec())
        .with_context(|| format!("cannot execute {}", cmd[0]))
}

#[derive(Serialize)]
struct Summary<'a> {
    backend: &'static str,
    #[serde(flatten)]
    plan: &'a plan::JailPlan,
    command: &'a [String],
    bwrap_argv: &'a [String],
}

fn launch(args: Args) -> Result<i32> {
    let mut cmd = args.command;
    let wrap_mode = args.wrap.is_some();
    if let Some(binary) = &args.wrap {
        cmd.insert(0, binary.clone());
    }
    let binary = binary_agent(&cmd[0]);
    let agent = args.wrap.as_deref().or(match args.agent.as_str() {
        "auto" => binary,
        "none" => None,
        name => Some(name),
    });
    let env = environment();
    let enabled = |key: &str| env.get(key).is_some_and(|v| v == "1");
    if !args.dry_run {
        if let Some(wrapper) = &args.wrap
            && is_passthrough(wrapper, &cmd[1..])
        {
            return exec_direct(&cmd);
        }
        let bypass = enabled("DOTFILES_NO_JAIL");
        if bypass || (enabled("DOTFILES_AGENT_JAIL") && !args.force) {
            adapt_agent_cmd(&mut cmd, !bypass, wrap_mode);
            return exec_direct(&cmd);
        }
    }
    let home = crate::infra::home_dir()
        .canonicalize()
        .context("cannot resolve $HOME")?;
    let defaults = if args.strict {
        Default::default()
    } else {
        overrides::load(&home, &env).into_defaults()?
    };
    let mut extra = args.rw;
    let mut ro = args.ro;
    for (paths, disabled, key, entries) in [
        (
            &mut extra,
            args.no_rw,
            "DOTFILES_JAIL_RW",
            defaults.extra_rw,
        ),
        (&mut ro, args.no_ro, "DOTFILES_JAIL_RO", defaults.extra_ro),
    ] {
        if args.strict || disabled {
            continue;
        }
        if let Some(value) = env.get(key) {
            paths.extend(std::env::split_paths(value).filter(|p| !p.as_os_str().is_empty()));
        }
        paths.extend(
            entries
                .into_iter()
                .filter(|e| e.enabled)
                .map(|e| PathBuf::from(e.path)),
        );
    }
    let mut workspace = args.workspace;
    if binary == Some("codex") {
        let (inferred, dirs) = extract_codex_paths(&cmd[1..]);
        extra.extend(dirs);
        workspace = workspace.or_else(|| inferred.filter(|p| expand_home(p, &home).is_dir()));
    }
    let workspace = match workspace {
        Some(path) => path,
        None => std::env::current_dir()?,
    };
    let policy = policy::load_policy(args.policy.as_deref(), &env)?;
    let setting = |on: bool, off: bool, key: &str, saved: bool| {
        if on || off || args.strict {
            return on;
        }
        match env.get(key).map(String::as_str) {
            Some("1") => true,
            Some("0") => false,
            _ => saved,
        }
    };
    let access = Access {
        mask_gh: setting(
            args.mask_gh,
            args.no_mask_gh,
            "DOTFILES_JAIL_MASK_GH",
            defaults.mask_gh,
        ),
        allow_herdr: setting(
            args.allow_herdr,
            args.no_herdr,
            "DOTFILES_JAIL_ALLOW_HERDR",
            defaults.allow_herdr,
        ),
        allow_ssh: setting(
            args.allow_ssh,
            args.no_ssh,
            "DOTFILES_JAIL_ALLOW_SSH",
            defaults.allow_ssh,
        ),
        allow_x11: setting(
            args.allow_x11,
            args.no_x11,
            "DOTFILES_JAIL_ALLOW_X11",
            defaults.allow_x11,
        ),
    };
    if !args.dry_run
        && let Some(cfg) = agent.and_then(|name| policy.jail.agents.get(name))
    {
        for rel in &cfg.rw_dirs {
            let dir = home.join(rel);
            if !dir.exists() {
                let _ = fs::DirBuilder::new()
                    .recursive(true)
                    .mode(0o700)
                    .create(dir);
            }
        }
    }
    adapt_agent_cmd(&mut cmd, true, wrap_mode);
    let plan = collect_plan(&home, &workspace, &extra, &ro, agent, &policy, access, &env)?;
    let ports = &plan.blocked_tcp_ports;
    if args.backend == "auto" && !bwrap_available(!ports.is_empty()) {
        if ports.is_empty() {
            bail!(
                "bubblewrap (bwrap --unshare-pid) is unavailable (bypass with DOTFILES_NO_JAIL=1 or unjail)"
            );
        }
        bail!(
            "non-setuid bubblewrap (bwrap --unshare-pid) with Linux Landlock ABI v4+ (required to block TCP ports {ports:?}) is unavailable (bypass with DOTFILES_NO_JAIL=1 or unjail)"
        );
    }
    let mut env = prepare_sandbox_env(&plan, &env);
    env.insert("DOTFILES_AGENT_JAIL_BACKEND".into(), "bwrap".into());
    let argv = build_bwrap_argv(&plan, &cmd, &env);
    if args.dry_run {
        let summary = Summary {
            backend: "bwrap",
            plan: &plan,
            command: &cmd,
            bwrap_argv: &argv,
        };
        println!("{}", serde_json::to_string_pretty(&summary)?);
        return Ok(0);
    }
    let bin = crate::infra::which("bwrap").context("bwrap not found on PATH")?;
    stage_absent_rw_masks(&plan)?;
    restrict_bwrap(&bin, ports, !plan.access.allow_x11)?;
    Err(Command::new(bin)
        .arg0(&argv[0])
        .args(&argv[1..])
        .env_clear()
        .envs(env)
        .exec())
    .context("cannot execute bwrap")
}

fn restrict_bwrap(bin: &Path, ports: &[u16], scope_abstract_unix: bool) -> Result<()> {
    if !ports.is_empty() || (scope_abstract_unix && landlock_abi_version() >= 6) {
        if bin.metadata().context("cannot stat bwrap")?.mode() & libc::S_ISUID != 0 {
            ensure!(
                ports.is_empty(),
                "setuid bwrap cannot inherit Landlock TCP port blocks for {ports:?} (use non-setuid bwrap)"
            );
        } else {
            enforce_landlock_net_denylist(ports, scope_abstract_unix)?;
        }
    }
    Ok(())
}

// The runtime already pinned the mount FDs and sanitized the environment.
// Restrict this process, then replace it without spawning or reopening paths.
pub fn exec_alma_bwrap(mut ports: Vec<u16>, args: &[std::ffi::OsString]) -> Result<i32> {
    let alma_port = std::env::var("ALMA_PORT")?.parse::<u16>()?;
    ports.extend(policy::DEFAULT_BLOCKED_TCP_PORTS);
    if alma_port == crate::alma::ALMA_DEFAULT_PORT {
        ports.retain(|&p| p != alma_port);
    }
    ensure!(
        alma_port != 0 && !ports.contains(&alma_port),
        "invalid or reserved ALMA_PORT: {alma_port}"
    );
    ports.sort_unstable();
    ports.dedup();
    let bin = crate::infra::which("bwrap").context("bwrap not found on PATH")?;
    restrict_bwrap(&bin, &ports, true)?;
    Err(Command::new(bin).args(args).exec()).context("cannot execute bwrap")
}

pub fn run(args: &[String]) -> Result<i32> {
    let options = match Args::try_parse_from(
        std::iter::once("dotfiles jail").chain(args.iter().map(String::as_str)),
    ) {
        Ok(options) => options,
        Err(err) => {
            if err.use_stderr() {
                eprintln!("agent-jail: {err}");
            } else {
                err.print()?;
            }
            return Ok(err.exit_code());
        }
    };
    match launch(options) {
        Ok(code) => Ok(code),
        Err(err) => {
            eprintln!("agent-jail: error: {err:#}");
            Ok(1)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn jail_cli_preserves_command_flags_and_requires_a_command_or_wrapper() {
        use clap::error::ErrorKind;

        let help = Args::try_parse_from(["dotfiles jail", "--help"]).unwrap_err();
        assert_eq!(help.kind(), ErrorKind::DisplayHelp);
        assert_eq!(help.exit_code(), 0);

        let wrapper =
            Args::try_parse_from(["dotfiles jail", "--wrap", "agy", "--", "--version"]).unwrap();
        assert_eq!(wrapper.wrap.as_deref(), Some("agy"));
        assert_eq!(wrapper.command, ["--version"]);

        let dry_run = Args::try_parse_from([
            "dotfiles jail",
            "--backend",
            "bwrap",
            "--dry-run",
            "--",
            "codex",
            "--version",
        ])
        .unwrap();
        assert_eq!(dry_run.command, ["codex", "--version"]);

        let invalid = Args::try_parse_from([
            "dotfiles jail",
            "--backend",
            "landlock",
            "--dry-run",
            "--",
            "/bin/true",
        ])
        .unwrap_err();
        assert_eq!(invalid.kind(), ErrorKind::InvalidValue);
        let missing = Args::try_parse_from(["dotfiles jail", "--dry-run"]).unwrap_err();
        assert_eq!(missing.kind(), ErrorKind::MissingRequiredArgument);
    }

    #[test]
    fn codex_respects_explicit_flags_and_option_boundary() {
        for flags in [
            "-s read-only",
            "--sandbox=read-only",
            "-c sandbox_mode=read-only",
            "--config=sandbox_mode=read-only",
        ] {
            let mut cmd: Vec<_> = format!("codex {flags} --remote=socket")
                .split_whitespace()
                .map(String::from)
                .collect();
            let original = cmd.clone();
            adapt_agent_cmd(&mut cmd, true, true);
            assert_eq!(cmd, original);
        }
        let mut cmd = ["codex", "--", "-s", "--no-daemon"]
            .map(String::from)
            .to_vec();
        adapt_agent_cmd(&mut cmd, true, true);
        assert_eq!(
            cmd,
            [
                "codex",
                "-s",
                "danger-full-access",
                "--no-daemon",
                "--",
                "-s",
                "--no-daemon"
            ]
        );
    }
}
