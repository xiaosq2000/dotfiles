pub(crate) mod commands;
mod hardware;
mod network;
mod upgrade;

use crate::{herdr, tui, ui};

use clap::{Args, CommandFactory, Parser, Subcommand, ValueEnum};
use clap_complete::{Shell, generate};
use std::io::{self, IsTerminal};

#[derive(Parser, Debug)]
#[command(
    name = "dotfiles",
    version,
    styles = ui::clap_styles(),
    about = "Unified Rust CLI & TUI for managing and diagnosing this dotfiles environment",
    long_about = "Run `dotfiles` with no arguments on a terminal to open the interactive Ratatui TUI.\nRun `dotfiles <subcommand> --help` for subcommand usage."
)]
struct Cli {
    #[command(subcommand)]
    command: Option<Commands>,
}

#[derive(Subcommand, Debug)]
enum Commands {
    /// Launch the interactive Ratatui dashboard & Theme Studio
    Tui,

    /// Check host health, drift, secrets, toolchain, agents, and sandbox
    Doctor {
        /// Emit machine-readable JSON
        #[arg(long)]
        json: bool,
    },

    /// Manage private chezmoi sources
    Overlay {
        #[command(subcommand)]
        action: Option<OverlayAction>,
    },

    /// Describe this machine or list known machines
    Machine {
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },

    /// Switch or preview colour theme across tools
    #[command(disable_help_flag = true)]
    Theme {
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },

    /// Manage downloaded apps and fonts via dotfiles-fetch
    Fetch {
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },

    /// Run a coding agent or command inside the OS-level agent-jail sandbox
    #[command(disable_help_flag = true)]
    Jail {
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },

    #[command(name = "__runtime-check", hide = true)]
    RuntimeCheck,

    #[command(name = "__alma-exec-bwrap", hide = true)]
    AlmaExecBwrap {
        #[arg(long, value_parser = clap::value_parser!(u16).range(1..))]
        port: Vec<u16>,
        #[arg(last = true, required = true)]
        args: Vec<std::ffi::OsString>,
    },

    #[command(name = "alma-sandbox", hide = true)]
    AlmaSandbox {
        #[arg(long)]
        dry_run: bool,
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },

    /// Manage shared coding agent skills or inspect 4-agent status
    Agent {
        #[command(subcommand)]
        action: AgentAction,
    },

    /// Manage configured hardware & system controls (hardware.d providers)
    #[command(visible_alias = "hw", alias = "host")]
    Hardware {
        #[command(subcommand)]
        action: Option<hardware::HostAction>,
    },

    /// Manage network topology, VPN, WireGuard mesh, tunnels, Alma relay, Herdr federation, and SSH mux
    #[command(visible_alias = "net")]
    Network {
        #[command(subcommand)]
        action: Option<network::NetworkAction>,
    },

    /// Hidden compatibility alias for `dotfiles network herdr`
    #[command(hide = true)]
    Herdr {
        #[command(subcommand)]
        action: Option<herdr::HerdrAction>,
    },

    /// Apply or update dotfiles via chezmoi, syncing / via internal sudo when needed
    Sync {
        /// Pull latest git changes before applying
        #[arg(long)]
        update: bool,
        #[command(flatten)]
        common: SyncCommonArgs,
    },

    /// Pull latest dotfiles git changes and apply (alias for `sync --update`)
    Update {
        #[command(flatten)]
        common: SyncCommonArgs,
    },

    /// Reconcile runtime toolchain, skills, integrations, user services, and /
    #[command(hide = true)]
    Reconcile {
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },

    /// Upgrade managed toolchains locally (mise, pixi, fetch, sheldon)
    Upgrade(upgrade::UpgradeArgs),

    /// Run repository pre-commit hooks and full test suite via `mise run check`
    Check,

    /// Apply dotfiles and run `dotfiles doctor`
    Bootstrap,

    /// Generate shell completion script (cached automatically on fpath in zsh)
    Completion {
        /// Target shell
        shell: CompletionShell,
    },

    #[command(name = "__companion", hide = true)]
    Companion {
        id: String,
        #[arg(long)]
        dry_run: bool,
        #[arg(long)]
        no_sudo: bool,
        #[arg(long)]
        no_externals: bool,
    },

    /// Internal helper used by dynamic shell completions
    #[command(name = "__complete", hide = true)]
    InternalComplete {
        kind: String,
    },
}

#[derive(Debug, Subcommand)]
pub(crate) enum OverlayAction {
    /// Show attachment, trust, and key availability.
    Status { #[arg(long)] json: bool },
    /// Clone or register the private checkout.
    Attach { source: String },
    /// Edit targets in a private tier.
    Edit {
        #[arg(long)] tier: crate::overlay::Tier,
        #[arg(long)] apply: bool,
        #[arg(required = true)] targets: Vec<String>,
    },
    /// Add or re-add individual files, encrypted by default.
    Add {
        #[arg(long)] tier: crate::overlay::Tier,
        #[arg(long)] plain: bool,
        #[arg(required = true)] targets: Vec<String>,
    },
    /// Inspect or forget private targets with chezmoi.
    Chezmoi {
        #[arg(long, default_value = "shared")] tier: crate::overlay::Tier,
        #[arg(last = true, required = true)] args: Vec<String>,
    },
}

#[derive(Args, Debug, Clone, Copy, Default)]
struct SyncCommonArgs {
    /// Show what would change (~ and /) without modifying anything or prompting sudo
    #[arg(long)]
    dry_run: bool,
    /// Skip external downloads during apply
    #[arg(long)]
    no_externals: bool,
    /// Skip / system-files sync even if sudo is available
    #[arg(long)]
    no_sudo: bool,
    /// Skip initramfs rebuild when udev/modprobe/dracut rules change
    #[arg(long)]
    no_initramfs: bool,
}

impl SyncCommonArgs {
    fn into_options(self, update: bool) -> commands::SyncOptions {
        commands::SyncOptions {
            update,
            dry_run: self.dry_run,
            no_externals: self.no_externals,
            no_sudo: self.no_sudo,
            no_initramfs: self.no_initramfs,
        }
    }
}

#[derive(Subcommand, Debug)]
enum AgentAction {
    /// Manage persistent agent-jail defaults
    Jail {
        #[command(subcommand)]
        action: AgentJailAction,
    },
    /// Inspect or sync shared agent skills
    Skills {
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },
    /// Show 4-Agent installation, hooks, and agent-jail status
    Status {
        /// Emit machine-readable JSON
        #[arg(long)]
        json: bool,
    },
}

#[derive(ValueEnum, Clone, Copy, Debug, PartialEq, Eq)]
enum ToggleState {
    On,
    Off,
}

#[derive(Subcommand, Debug)]
enum AgentJailAction {
    /// Inspect saved defaults and locked boundaries
    Show {
        #[arg(long)]
        json: bool,
    },
    /// Enable or disable capabilities (gh controls scoped PAT access)
    #[command(group(clap::ArgGroup::new("settings").required(true).multiple(true).args(["ssh", "herdr", "x11", "gh"])))]
    Set {
        #[arg(long)]
        ssh: Option<ToggleState>,
        #[arg(long)]
        herdr: Option<ToggleState>,
        #[arg(long)]
        x11: Option<ToggleState>,
        #[arg(long)]
        gh: Option<ToggleState>,
    },
    AddRo {
        #[arg(value_hint = clap::ValueHint::DirPath)]
        path: String,
    },
    RemoveRo {
        #[arg(value_hint = clap::ValueHint::DirPath)]
        path: String,
    },
    AddRw {
        #[arg(value_hint = clap::ValueHint::DirPath)]
        path: String,
    },
    RemoveRw {
        #[arg(value_hint = clap::ValueHint::DirPath)]
        path: String,
    },
    /// Remove all saved defaults
    Reset,
}

#[derive(ValueEnum, Clone, Copy, Debug)]
enum CompletionShell {
    Zsh,
    Bash,
    Fish,
}

fn wire_zsh_subcommand(script: &str, subcmd: &str, helper: &str) -> String {
    let marker = format!("({subcmd})\n_arguments ");
    let Some((prefix, rest)) = script.split_once(&marker) else { return script.into() };
    let Some((args, suffix)) = rest.split_once(";;") else { return script.into() };
    let args = args.replace("'*::args:_default'", &format!("'*::args:{helper}'"));
    format!("{prefix}{marker}{args};;{suffix}")
}

fn generate_zsh_completion_with_dynamic() -> String {
    let mut buf = Vec::new();
    let mut cmd = Cli::command();
    generate(Shell::Zsh, &mut cmd, "dotfiles", &mut buf);
    let base = String::from_utf8_lossy(&buf).into_owned();

    let dynamic_helpers = r#"
_dotfiles_dynamic_themes() {
    local -a opts items
    opts=(
        '--dry-run:Show what would change without applying'
        '--ensure:Repair the active theme'
        '--desktop:Sync desktop appearance once'
        '--no-desktop:Skip desktop sync once'
        '--desktop-sync:Remember desktop sync preference'
    )
    if [[ "${words[CURRENT-1]:-}" == --desktop-sync ]]; then
        _values 'desktop sync' on off
        return
    fi
    if [[ "${words[CURRENT]:-}" == -* ]]; then
        _describe -t options 'theme option' opts
        return
    fi
    items=("${(@f)$(command dotfiles __complete themes 2>/dev/null)}")
    if (( ${#items[@]} > 0 )) && [[ -n "${items[1]}" ]]; then
        _describe -t themes 'theme' items
    fi
}

_dotfiles_dynamic_machines() {
    local -a items
    items=("${(@f)$(command dotfiles __complete machines 2>/dev/null)}")
    if (( ${#items[@]} > 0 )) && [[ -n "${items[1]}" ]]; then
        _describe -t machines 'machine' items
    fi
}

_dotfiles_dynamic_herdr_machines() {
    local -a items
    items=("${(@f)$(command dotfiles __complete herdr-machines 2>/dev/null)}")
    if (( ${#items[@]} > 0 )) && [[ -n "${items[1]}" ]]; then
        _describe -t herdr-machines 'herdr machine' items
    fi
}

_dotfiles_dynamic_fetch() {
    local -a subcmds items
    subcmds=(
        'status:Show installed vs declared downloads'
        'sync:Install or update declared downloads'
        'outdated:Check upstream for newer releases'
        'update:Update unpinned downloads to latest'
    )
    case "${words[1]:-}" in
        outdated)
            local -a opts
            opts=('--json:Emit machine-readable JSON')
            if [[ "${words[CURRENT]:-}" == -* ]]; then
                _describe -t options 'outdated option' opts
            else
                items=("${(@f)$(command dotfiles __complete downloads 2>/dev/null)}")
                (( ${#items[@]} > 0 )) && [[ -n "${items[1]}" ]] && _describe -t downloads 'download id' items
            fi
            ;;
        status|sync|update)
            items=("${(@f)$(command dotfiles __complete downloads 2>/dev/null)}")
            (( ${#items[@]} > 0 )) && [[ -n "${items[1]}" ]] && _describe -t downloads 'download id' items
            ;;
        *)
            _describe -t fetch-commands 'fetch action' subcmds
            ;;
    esac
}

_dotfiles_dynamic_jail() {
    local -a opts agents
    opts=(
        '--workspace:Writable workspace directory'
        '--rw:Additional writable directory'
        '--ro:Additional read-only directory'
        '--strict:Ignore local defaults and environment settings'
        '--no-ssh:Disable SSH access'
        '--no-herdr:Disable Herdr access'
        '--no-x11:Disable X11 access'
        '--no-mask-gh:Restore scoped gh-agent access'
        '--no-ro:Ignore inherited read-only directories'
        '--no-rw:Ignore inherited writable directories'
        '--agent:Explicit agent profile (auto|none|claude|codex|agy|pi)'
        '--wrap:Interactive agent wrapper (claude|codex|agy|pi)'
        '--backend:Sandbox backend (auto|bwrap)'
        '--policy:Path to policy.json'
        '--force:Enter the sandbox even if already jailed'
        '--mask-gh:Disable scoped ~/.config/gh-agent access inside sandbox'
        '--allow-herdr:Expose HERDR_SOCKET_PATH inside sandbox (high-privilege)'
        '--allow-ssh:Expose SSH_AUTH_SOCK and public ~/.ssh metadata inside sandbox'
        '--allow-x11:Expose DISPLAY and X11 sockets'
        '--dry-run:Print sandbox plan JSON without executing'
        '--help:Print help'
    )
    agents=(
        'claude:Claude Code inside agent-jail'
        'codex:OpenAI Codex CLI inside agent-jail'
        'agy:Antigravity CLI inside agent-jail'
        'pi:Pi coding agent inside agent-jail'
    )
    if [[ "${words[CURRENT-1]:-}" == (--workspace|--ro|--rw) ]]; then
        _files -/
    elif [[ "${words[CURRENT]:-}" == -* ]]; then
        _describe -t options 'agent-jail option' opts
    else
        _describe -t agents 'coding agent' agents
    fi
}

_dotfiles_dynamic_upgrade_targets() {
    local -a targets
    targets=("${(@f)$(command dotfiles __complete upgrade-targets 2>/dev/null)}")
    (( ${#targets[@]} > 0 )) && [[ -n "${targets[1]}" ]] && _describe -t upgrade-targets 'upgrade target or @group' targets
}

_dotfiles_dynamic_upgrade_layers() {
    local -a layers
    layers=(
        'mise:CLIs, runtimes, LSPs, and agents'
        'pixi:Global pixi environments'
        'fetch:Managed apps and fonts'
        'sheldon:Zsh plugins'
    )
    _describe -t layers 'upgrade layer' layers
}

_dotfiles_dynamic_reconcile() {
    local -a opts domains triggers
    opts=(
        '--domain:Limit reconciliation to specific domain(s)'
        '--trigger:Invocation trigger (sync,chezmoi,upgrade,mise,fetch,manual)'
        '-n:Report planned changes without modifying disk'
        '--dry-run:Report planned changes without modifying disk'
        '--json:Emit machine-readable JSON summary'
        '-q:Suppress normal progress output'
        '--quiet:Suppress normal progress output'
        '-v:Print detailed output'
        '--verbose:Print detailed output'
        '--no-sudo:Skip / system reconciliation'
        '--no-initramfs:Skip initramfs rebuild'
        '--no-externals:Skip Fetch sync and Zotero plugin downloads'
        '--no-prune:Do not prune dangling agent skill symlinks'
    )
    domains=(
        'secrets:Bitwarden age identity bootstrap'
        'overlay:Private chezmoi sources'
        'toolchain:pixi, mise, sheldon, and dotfiles-fetch'
        'skills:zotero-cli skill sync and shared ~/.agents/skills symlinks'
        'integrations:pnpm, herdr, source repo, and Zotero profile'
        'user-services:User systemd units, WG drop-in, and Alma live version'
        'system:Root-owned / system files, packages, and initramfs'
        'companions:Declared companion ownership checks'
    )
    triggers=(
        'manual:Full reconciliation'
        'sync:Triggered from dotfiles sync'
        'upgrade:Triggered from dotfiles upgrade'
        'mise:Scoped mise postinstall hook'
        'fetch:Scoped dotfiles-fetch hook'
    )
    case "${words[CURRENT-1]:-}" in
        --domain)
            _describe -t domains 'reconcile domain' domains
            ;;
        --trigger)
            _describe -t triggers 'reconcile trigger' triggers
            ;;
        *)
            _describe -t options 'reconcile option' opts
            ;;
    esac
}
"#;

    let mut out = wire_zsh_subcommand(&base, "theme", "_dotfiles_dynamic_themes");
    out = wire_zsh_subcommand(&out, "machine", "_dotfiles_dynamic_machines");
    out = wire_zsh_subcommand(&out, "fetch", "_dotfiles_dynamic_fetch");
    out = wire_zsh_subcommand(&out, "jail", "_dotfiles_dynamic_jail");
    out = wire_zsh_subcommand(&out, "reconcile", "_dotfiles_dynamic_reconcile");
    // Typed `upgrade` subcommand keeps clap-generated flags and wires dynamic value completers.
    out = out.replace(":TARGET:_default", ":TARGET:_dotfiles_dynamic_upgrade_targets");
    out = out.replace(
        "'*::targets -- Targets (`gh`, `kitty`, `layer\\:name`, `@group`). Omit to check all layers:_default'",
        "'*::targets -- Targets (`gh`, `kitty`, `layer\\:name`, `@group`). Omit to check all layers:_dotfiles_dynamic_upgrade_targets'",
    );
    out = out.replace(":LAYERS:_default", ":LAYERS:_dotfiles_dynamic_upgrade_layers");
    out = out.replace(
        ":target -- SSH target host or alias (e.g. `gpu-box`, `dev-host`, `gpu-box-dev-host`):_default",
        ":target -- SSH target host or alias:_dotfiles_dynamic_herdr_machines",
    );
    out = out.replace(
        ":target -- Saved machine label, SSH target, or profile ID:_default",
        ":target -- Saved machine label, SSH target, or profile ID:_dotfiles_dynamic_herdr_machines",
    );

    // Insert helpers right before the final autoload/compdef line.
    if let Some(pos) = out.rfind("\nif [ \"$funcstack[1]\"") {
        out.insert_str(pos, &format!("\n{dynamic_helpers}\n"));
    } else {
        out.push('\n');
        out.push_str(dynamic_helpers);
    }
    out
}

pub fn run() -> anyhow::Result<i32> {
    let cli = Cli::parse();
    let allow_root = matches!(
        cli.command,
        Some(Commands::Completion { .. }) | Some(Commands::InternalComplete { .. })
    );
    if !allow_root && commands::is_running_as_root() {
        let u = ui::Ui::stderr();
        u.print_err_stderr("refusing to run as root", None);
        u.print_note_stderr(
            "Run `dotfiles` as your normal user — `sync`, `update`, and `hardware` invoke `sudo` internally only for `/` operations.",
            None,
        );
        return Ok(1);
    }
    match cli.command {
        None => {
            if io::stdout().is_terminal() && io::stdin().is_terminal() {
                tui::run()
            } else {
                Cli::command().print_help()?;
                println!();
                Ok(0)
            }
        }
        Some(Commands::Tui) => tui::run(),
        Some(Commands::Doctor { json }) => commands::cmd_doctor(json),
        Some(Commands::Machine { args }) => commands::exec_helper("machine", &args),
        Some(Commands::Theme { args }) => crate::theme::cli::cmd_theme(&args),
        Some(Commands::Fetch { args }) => commands::exec_helper("dotfiles-fetch", &args),
        Some(Commands::RuntimeCheck) => Ok(i32::from(commands::checked_runtime().is_none())),
        Some(Commands::AlmaSandbox { dry_run, args }) => commands::cmd_alma_sandbox(dry_run, &args),
        Some(Commands::AlmaExecBwrap { port, args }) => crate::jail::exec_alma_bwrap(port, &args),
        Some(Commands::Jail { args }) => crate::jail::run(&args),
        Some(Commands::Agent { action }) => match action {
            AgentAction::Skills { args } => {
                let mut full_args = Vec::with_capacity(args.len() + 1);
                full_args.push("skills".to_string());
                full_args.extend(args);
                commands::exec_helper("dotfiles-reconcile", &full_args)
            }
            AgentAction::Jail { action } => commands::cmd_agent_jail(action),
            AgentAction::Status { json } => commands::cmd_agent_status(json),
        },
        Some(Commands::Overlay { action }) => crate::overlay::run(action.unwrap_or(OverlayAction::Status { json: false })),
        Some(Commands::Hardware { action }) => hardware::cmd_host(action),
        Some(Commands::Network { action }) => network::cmd_network(action),
        Some(Commands::Herdr { action }) => herdr::cmd_herdr(action),
        Some(Commands::Sync { update, common }) => {
            commands::cmd_sync(common.into_options(update))
        }
        Some(Commands::Update { common }) => commands::cmd_sync(common.into_options(true)),
        Some(Commands::Reconcile { args }) => commands::exec_helper("dotfiles-reconcile", &args),
        Some(Commands::Upgrade(args)) => upgrade::cmd_upgrade(args),
        Some(Commands::Check) => commands::cmd_check(),
        Some(Commands::Bootstrap) => commands::cmd_bootstrap(),
        Some(Commands::Completion { shell }) => {
            match shell {
                CompletionShell::Zsh => print!("{}", generate_zsh_completion_with_dynamic()),
                CompletionShell::Bash => {
                    let mut cmd = Cli::command();
                    generate(Shell::Bash, &mut cmd, "dotfiles", &mut io::stdout());
                }
                CompletionShell::Fish => {
                    let mut cmd = Cli::command();
                    generate(Shell::Fish, &mut cmd, "dotfiles", &mut io::stdout());
                }
            }
            Ok(0)
        }
        Some(Commands::InternalComplete { kind }) => commands::cmd_complete(&kind),
        Some(Commands::Companion { id, dry_run, no_sudo, no_externals }) => {
            let outcome = crate::provider_exec::companion(&id, dry_run, no_sudo, no_externals);
            println!("{outcome}");
            Ok(0)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cli_definition_valid() {
        Cli::command().debug_assert();
        let mut cmd = Cli::command();
        let root_help = cmd.render_help().to_string();
        assert!(
            !root_help.to_lowercase().contains("reconcil"),
            "root --help must hide internal reconcile plumbing: {root_help}"
        );
        // Hidden `reconcile` subcommand still parses and keeps its own `--help`.
        assert!(matches!(
            Cli::try_parse_from(["dotfiles", "reconcile", "--domain", "skills"])
                .unwrap()
                .command,
            Some(Commands::Reconcile { ref args }) if args == &["--domain", "skills"]
        ));
        let rec_help = cmd
            .find_subcommand_mut("reconcile")
            .expect("reconcile subcommand")
            .render_help()
            .to_string();
        assert!(rec_help.contains("Reconcile"), "{rec_help}");

        // Hidden `network wg refresh-ssh` parses cleanly without appearing in `wg --help`.
        assert!(matches!(
            Cli::try_parse_from(["dotfiles", "network", "wg", "refresh-ssh"])
                .unwrap()
                .command,
            Some(Commands::Network {
                action: Some(super::network::NetworkAction::Wg {
                    action: Some(crate::wg::WgAction::RefreshSsh)
                })
            })
        ));
        let wg_help = cmd
            .find_subcommand_mut("network")
            .expect("network subcommand")
            .find_subcommand_mut("wg")
            .expect("wg subcommand")
            .render_help()
            .to_string();
        assert!(
            !wg_help.contains("refresh-ssh"),
            "wg --help must hide internal refresh-ssh: {wg_help}"
        );

        let hw_help = cmd
            .find_subcommand_mut("hardware")
            .expect("hardware subcommand")
            .render_help()
            .to_string()
            .to_lowercase();
        assert!(hw_help.contains("run"), "hardware --help missing run: {hw_help}");
    }

    #[test]
    fn hardware_and_network_herdr_subcommands_parse_with_compat_aliases() {
        use crate::herdr::HerdrAction;
        use super::hardware::HostAction;
        use super::network::NetworkAction;

        // `hardware`, visible alias `hw`, and hidden compat alias `host` all parse identically.
        for bin_sub in ["hardware", "hw", "host"] {
            assert!(matches!(
                Cli::try_parse_from(["dotfiles", bin_sub]).unwrap().command,
                Some(Commands::Hardware { action: None })
            ));
            assert!(matches!(
                Cli::try_parse_from(["dotfiles", bin_sub, "status", "--json"])
                    .unwrap()
                    .command,
                Some(Commands::Hardware {
                    action: Some(HostAction::Status { json: true })
                })
            ));
            assert!(matches!(
                Cli::try_parse_from(["dotfiles", bin_sub, "tui"])
                    .unwrap()
                    .command,
                Some(Commands::Hardware {
                    action: Some(HostAction::Tui)
                })
            ));
            assert!(matches!(
                Cli::try_parse_from(["dotfiles", bin_sub, "run", "battery"])
                    .unwrap()
                    .command,
                Some(Commands::Hardware {
                    action: Some(HostAction::Run {
                        ref provider,
                        action: None,
                        json: false
                    })
                }) if provider == "battery"
            ));
            assert!(matches!(
                Cli::try_parse_from(["dotfiles", bin_sub, "run", "keymap", "status", "--json"])
                    .unwrap()
                    .command,
                Some(Commands::Hardware {
                    action: Some(HostAction::Run {
                        ref provider,
                        action: Some(ref act),
                        json: true
                    })
                }) if provider == "keymap" && act == "status"
            ));
        }

        // Canonical `network herdr` & `net herdr` parse all Herdr actions.
        for net_sub in ["network", "net"] {
            assert!(matches!(
                Cli::try_parse_from(["dotfiles", net_sub, "herdr"])
                    .unwrap()
                    .command,
                Some(Commands::Network {
                    action: Some(NetworkAction::Herdr { action: None })
                })
            ));
            assert!(matches!(
                Cli::try_parse_from(["dotfiles", net_sub, "herdr", "status", "-p", "--json"])
                    .unwrap()
                    .command,
                Some(Commands::Network {
                    action: Some(NetworkAction::Herdr {
                        action: Some(HerdrAction::Status {
                            probe: true,
                            json: true
                        })
                    })
                })
            ));
            assert!(matches!(
                Cli::try_parse_from(["dotfiles", net_sub, "herdr", "sync", "--dry-run"])
                    .unwrap()
                    .command,
                Some(Commands::Network {
                    action: Some(NetworkAction::Herdr {
                        action: Some(HerdrAction::Sync { dry_run: true })
                    })
                })
            ));
            match Cli::try_parse_from([
                "dotfiles",
                net_sub,
                "herdr",
                "add",
                "host-a-mesh-hub",
                "--label",
                "ws-fb",
                "--session",
                "train",
            ])
            .unwrap()
            .command
            {
                Some(Commands::Network {
                    action:
                        Some(NetworkAction::Herdr {
                            action:
                                Some(HerdrAction::Add {
                                    target,
                                    label,
                                    session,
                                }),
                        }),
                }) => {
                    assert_eq!(target, "host-a-mesh-hub");
                    assert_eq!(label.as_deref(), Some("ws-fb"));
                    assert_eq!(session.as_deref(), Some("train"));
                }
                other => panic!("unexpected parse: {other:?}"),
            }
            assert!(matches!(
                Cli::try_parse_from(["dotfiles", net_sub, "herdr", "enable", "mesh-hub"])
                    .unwrap()
                    .command,
                Some(Commands::Network {
                    action: Some(NetworkAction::Herdr {
                        action: Some(HerdrAction::Enable { ref target })
                    })
                }) if target == "mesh-hub"
            ));
            assert!(matches!(
                Cli::try_parse_from(["dotfiles", net_sub, "herdr", "disable", "mesh-hub"])
                    .unwrap()
                    .command,
                Some(Commands::Network {
                    action: Some(NetworkAction::Herdr {
                        action: Some(HerdrAction::Disable { ref target })
                    })
                }) if target == "mesh-hub"
            ));
            assert!(matches!(
                Cli::try_parse_from(["dotfiles", net_sub, "herdr", "reconnect", "host-a"])
                    .unwrap()
                    .command,
                Some(Commands::Network {
                    action: Some(NetworkAction::Herdr {
                        action: Some(HerdrAction::Reconnect { ref target })
                    })
                }) if target == "host-a"
            ));
            assert!(matches!(
                Cli::try_parse_from(["dotfiles", net_sub, "herdr", "remove", "mesh-hub", "-y"])
                    .unwrap()
                    .command,
                Some(Commands::Network {
                    action: Some(NetworkAction::Herdr {
                        action: Some(HerdrAction::Remove {
                            ref target,
                            yes: true
                        })
                    })
                }) if target == "mesh-hub"
            ));
        }

        // Hidden top-level compat `dotfiles herdr ...` continues to parse cleanly.
        assert!(matches!(
            Cli::try_parse_from(["dotfiles", "herdr"]).unwrap().command,
            Some(Commands::Herdr { action: None })
        ));
        assert!(matches!(
            Cli::try_parse_from(["dotfiles", "herdr", "sync", "--dry-run"])
                .unwrap()
                .command,
            Some(Commands::Herdr {
                action: Some(HerdrAction::Sync { dry_run: true })
            })
        ));
    }

    #[test]
    fn update_subcommand_matches_sync_update_options() {
        let parse_sync_opts = |argv: &[&str]| -> commands::SyncOptions {
            match Cli::try_parse_from(argv).expect("parse argv").command {
                Some(Commands::Sync { update, common }) => common.into_options(update),
                Some(Commands::Update { common }) => common.into_options(true),
                other => panic!("unexpected parsed command: {other:?}"),
            }
        };

        assert_eq!(
            parse_sync_opts(&["dotfiles", "update"]),
            parse_sync_opts(&["dotfiles", "sync", "--update"]),
        );
        assert_eq!(
            parse_sync_opts(&[
                "dotfiles",
                "update",
                "--dry-run",
                "--no-externals",
                "--no-sudo",
                "--no-initramfs",
            ]),
            parse_sync_opts(&[
                "dotfiles",
                "sync",
                "--update",
                "--dry-run",
                "--no-externals",
                "--no-sudo",
                "--no-initramfs",
            ]),
        );
        assert!(Cli::try_parse_from(["dotfiles", "update", "--update"]).is_err());
    }

    #[test]
    fn zsh_completion_contains_dynamic_helpers() {
        let script = generate_zsh_completion_with_dynamic();
        assert!(script.starts_with("#compdef dotfiles"));
        assert!(script.contains("'update:"));
        assert!(script.contains("(update)"));
        assert!(script.contains("'*::args:_dotfiles_dynamic_themes'"));
        for flag in ["--dry-run", "--desktop", "--no-desktop", "--desktop-sync", "--ensure"] {
            assert!(script.contains(&format!("'{flag}:")));
        }
        assert!(script.contains("'*::args:_dotfiles_dynamic_machines'"));
        assert!(script.contains("'*::args:_dotfiles_dynamic_fetch'"));
        assert!(script.contains("'*::args:_dotfiles_dynamic_jail'"));
        assert!(script.contains(":TARGET:_dotfiles_dynamic_upgrade_targets"));
        assert!(script.contains(":LAYERS:_dotfiles_dynamic_upgrade_layers"));
        assert!(script.contains("Omit to check all layers:_dotfiles_dynamic_upgrade_targets"));
        assert!(script.contains("dotfiles __complete upgrade-targets"));
        assert!(script.contains("--yes["));
        assert!(script.contains("--interactive["));
        assert!(script.contains("--exclude="));
        assert!(script.contains("--list-targets["));
        assert!(script.contains("--changelog="));
        assert!(script.contains("--refresh["));
        assert!(script.contains("'*::args:_dotfiles_dynamic_reconcile'"));
        assert!(script.contains("'companions:Declared companion ownership checks'"));
        assert!(script.contains("'reconcile:"));
        assert!(script.contains(":target -- SSH target host or alias:_dotfiles_dynamic_herdr_machines"));
        assert!(script.contains(
            ":target -- Saved machine label, SSH target, or profile ID:_dotfiles_dynamic_herdr_machines"
        ));
        assert!(script.contains("'hardware:"));
        assert!(script.contains("'herdr:"));
        assert!(script.contains("--verbose["));
        assert!(script.contains("--no-doctor["));
        assert!(script.contains("--json["));
    }

    #[test]
    fn git_credential_helper_audit_catches_ephemeral_and_missing_paths() {
        use crate::doctor::check_git_credential_helper_issue;
        assert!(
            check_git_credential_helper_issue(
                "https://github.com",
                "!f() { PATH=\"$HOME/.local/share/mise/shims:$HOME/.pixi/bin:$PATH\"; command -v gh >/dev/null 2>&1 || return 0; exec gh auth git-credential \"$@\"; }; f"
            )
            .is_none()
        );
        assert!(check_git_credential_helper_issue("https://github.com", "").is_none());
        assert!(
            check_git_credential_helper_issue(
                "https://github.com",
                "!/tmp/user/.local/share/mise/installs/aqua-cli-cli/2.105.0/bin/gh auth git-credential"
            )
            .is_some()
        );
        assert!(
            check_git_credential_helper_issue(
                "https://github.com",
                "!/tmp/user/.pixi/envs/gh/bin/gh auth git-credential"
            )
            .is_some()
        );
        assert!(
            check_git_credential_helper_issue(
                "https://github.com",
                "!/nonexistent/path/to/gh auth git-credential"
            )
            .is_some()
        );
    }

    #[test]
    fn system_prune_allowlist_and_manifest_planning() {
        use crate::doctor::{
            format_expected_manifest, is_prune_path_allowed, parse_manifest_entries,
            path_triggers_initramfs, plan_prune_paths,
        };
        use crate::model::{SupersededFileSpec, SystemPolicy};
        use std::collections::BTreeSet;

        let prefixes = vec![
            "/etc/systemd/system/".to_string(),
            "/etc/udev/rules.d/".to_string(),
            "/etc/logid.cfg".to_string(),
            "/usr/local/sbin/".to_string(),
        ];

        assert!(is_prune_path_allowed("/etc/udev/rules.d/99-old.rules", &prefixes));
        assert!(is_prune_path_allowed("/etc/logid.cfg", &prefixes));
        assert!(!is_prune_path_allowed("/etc/logid.cfg.bak", &prefixes));
        assert!(!is_prune_path_allowed("/etc/udev/rules.d/", &prefixes));
        assert!(!is_prune_path_allowed("/etc/passwd", &prefixes));
        assert!(!is_prune_path_allowed(
            "/etc/systemd/system/../../etc/passwd",
            &prefixes
        ));
        assert!(!is_prune_path_allowed("etc/udev/rules.d/a.rules", &prefixes));

        let manifest = format_expected_manifest(&[
            "/etc/keyd/default.conf".to_string(),
            "/etc/systemd/system/logid.service".to_string(),
        ]);
        assert_eq!(
            parse_manifest_entries(&manifest),
            vec![
                "/etc/keyd/default.conf".to_string(),
                "/etc/systemd/system/logid.service".to_string(),
            ]
        );

        let desired: BTreeSet<String> = ["/etc/systemd/system/logid.service".to_string()]
            .into_iter()
            .collect();
        let old_manifest = vec![
            "/etc/systemd/system/logid.service".to_string(),
            "/etc/udev/rules.d/99-removed.rules".to_string(),
            "/etc/passwd".to_string(),
            "/etc/udev/rules.d/99-already-gone.rules".to_string(),
        ];
        let policy = SystemPolicy {
            manifest_path: "/var/lib/dotfiles/managed-system-files".to_string(),
            allowed_prune_prefixes: prefixes,
            superseded_files: vec![
                SupersededFileSpec {
                    path: "/etc/systemd/system/logid.service.d/bluetooth.conf".to_string(),
                    replaced_by: Some("/etc/systemd/system/logid.service".to_string()),
                },
                SupersededFileSpec {
                    path: "/usr/local/sbin/bt-autoenable".to_string(),
                    replaced_by: Some("/usr/local/libexec/bt-autoenable".to_string()),
                },
            ],
        };
        let on_disk: BTreeSet<&str> = [
            "/etc/udev/rules.d/99-removed.rules",
            "/etc/passwd",
            "/etc/systemd/system/logid.service.d/bluetooth.conf",
            "/usr/local/sbin/bt-autoenable",
        ]
        .into_iter()
        .collect();
        let planned = plan_prune_paths(&desired, &old_manifest, &policy, |p| on_disk.contains(p));
        assert_eq!(
            planned,
            vec![
                "/etc/systemd/system/logid.service.d/bluetooth.conf".to_string(),
                "/etc/udev/rules.d/99-removed.rules".to_string(),
            ]
        );

        assert!(path_triggers_initramfs("/etc/udev/rules.d/99-old.rules"));
        assert!(path_triggers_initramfs("/etc/modprobe.d/nvidia-pm.conf"));
        assert!(path_triggers_initramfs("/etc/dracut.conf.d/custom.conf"));
        assert!(!path_triggers_initramfs("/etc/systemd/system/logid.service"));
    }

    #[test]
    fn sync_sudo_prompt_and_euid_guards() {
        use super::commands::{parse_proc_status_euid, should_prompt_sudo};

        assert!(should_prompt_sudo(true, false, false, false));
        assert!(!should_prompt_sudo(false, false, false, false));
        assert!(!should_prompt_sudo(true, true, false, false));
        assert!(!should_prompt_sudo(true, false, true, false));
        assert!(!should_prompt_sudo(true, false, false, true));

        assert_eq!(parse_proc_status_euid("Name:\tdotfiles\nUid:\t0\t0\t0\t0\n"), Some(0));
        assert_eq!(
            parse_proc_status_euid("Name:\tdotfiles\nUid:\t1000\t1000\t1000\t1000\n"),
            Some(1000)
        );
        assert_eq!(
            parse_proc_status_euid("Name:\tdotfiles\nUid:\t1000\t0\t0\t0\n"),
            Some(0)
        );
        assert_eq!(parse_proc_status_euid("Name:\tdotfiles\n"), None);
    }
}
