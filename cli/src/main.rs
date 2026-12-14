mod alma;
mod commands;
mod doctor;
mod herdr;
mod host;
mod keymap;
mod model;
mod network;
mod tui;
mod ui;
mod upgrade;
mod vpn;
mod wg;

use clap::{Args, CommandFactory, Parser, Subcommand, ValueEnum};
use clap_complete::{Shell, generate};
use std::io::{self, IsTerminal};
use std::process::ExitCode;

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

    /// Describe this machine or list known machines
    Machine {
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },

    /// Switch or preview colour theme across tools
    Theme {
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },

    /// Manage downloaded apps, fonts, and Zotero plugins via dotfiles-fetch
    Fetch {
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },

    /// Run a coding agent or command inside the OS-level agent-jail sandbox
    Jail {
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },

    /// Manage shared coding agent skills or inspect 4-agent status
    Agent {
        #[command(subcommand)]
        action: AgentAction,
    },

    /// Manage personal hardware & system controls (keymap, dgpu, battery, refresh, logid)
    #[command(visible_alias = "hw", alias = "host")]
    Hardware {
        #[command(subcommand)]
        action: Option<host::HostAction>,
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

    /// Apply or update dotfiles via chezmoi, reconciling / via internal sudo when needed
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

    /// Internal helper used by dynamic shell completions
    #[command(name = "__complete", hide = true)]
    InternalComplete {
        kind: String,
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
    /// Skip / system-files reconciliation even if sudo is available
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

#[derive(ValueEnum, Clone, Copy, Debug)]
enum CompletionShell {
    Zsh,
    Bash,
    Fish,
}

fn wire_zsh_subcommand(script: &str, subcmd: &str, helper: &str) -> String {
    let needle = format!("({subcmd})\n_arguments \"${{_arguments_options[@]}}\" : \\\n'-h[Print help]' \\\n'--help[Print help]' \\\n'*::args:_default'");
    let replacement = format!("({subcmd})\n_arguments \"${{_arguments_options[@]}}\" : \\\n'-h[Print help]' \\\n'--help[Print help]' \\\n'*::args:{helper}'");
    script.replacen(&needle, &replacement, 1)
}

fn generate_zsh_completion_with_dynamic() -> String {
    let mut buf = Vec::new();
    let mut cmd = Cli::command();
    generate(Shell::Zsh, &mut cmd, "dotfiles", &mut buf);
    let base = String::from_utf8_lossy(&buf).into_owned();

    let dynamic_helpers = r#"
_dotfiles_dynamic_themes() {
    local -a opts items
    opts=('--dry-run:Show what would change without applying')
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
        '--agent:Explicit agent profile (auto|none|claude|codex|agy|pi)'
        '--backend:Sandbox backend (auto|bwrap|landlock)'
        '--mask-gh:Disable scoped ~/.config/gh-agent access inside sandbox'
        '--allow-herdr:Expose HERDR_SOCKET_PATH inside sandbox (high-privilege)'
        '--allow-ssh:Expose SSH_AUTH_SOCK and public ~/.ssh metadata inside sandbox'
        '--dry-run:Print sandbox plan JSON without executing'
    )
    agents=(
        'claude:Claude Code inside agent-jail'
        'codex:OpenAI Codex CLI inside agent-jail'
        'agy:Antigravity CLI inside agent-jail'
        'pi:Pi coding agent inside agent-jail'
    )
    if [[ "${words[CURRENT]:-}" == -* ]]; then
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
        'fetch:Managed apps, fonts, and Zotero plugins'
        'sheldon:Zsh plugins'
    )
    _describe -t layers 'upgrade layer' layers
}

_dotfiles_dynamic_reconcile() {
    local -a opts domains triggers
    opts=(
        '--domain:Limit reconciliation to specific domain(s)'
        '--trigger:Invocation trigger (sync,chezmoi,upgrade,mise,fetch,zotero,manual)'
        '-n:Report planned changes without modifying disk'
        '--dry-run:Report planned changes without modifying disk'
        '--json:Emit machine-readable JSON summary'
        '-q:Suppress normal progress output'
        '--quiet:Suppress normal progress output'
        '-v:Print detailed output'
        '--verbose:Print detailed output'
        '--no-sudo:Skip / system reconciliation'
        '--no-initramfs:Skip initramfs rebuild'
        '--no-externals:Skip dotfiles-fetch sync'
        '--no-prune:Do not prune dangling agent skill symlinks'
    )
    domains=(
        'secrets:Bitwarden age identity bootstrap'
        'toolchain:pixi, mise, sheldon, and dotfiles-fetch'
        'skills:zotero-cli skill sync and shared ~/.agents/skills symlinks'
        'integrations:pnpm, herdr, Antigravity RTK hooks, source repo, and Zotero profile'
        'user-services:User systemd units, WG drop-in, and Alma live version'
        'system:Root-owned / system files, packages, and initramfs'
    )
    triggers=(
        'manual:Full reconciliation'
        'sync:Triggered from dotfiles sync'
        'upgrade:Triggered from dotfiles upgrade'
        'mise:Scoped mise postinstall hook'
        'fetch:Scoped dotfiles-fetch hook'
        'zotero:Scoped Zotero launcher flush'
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
        ":target -- SSH target host or alias (e.g. `workstation`, `imrl`, `workstation-imrl`):_default",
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

fn run() -> anyhow::Result<i32> {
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
        Some(Commands::Theme { args }) => commands::exec_helper("theme", &args),
        Some(Commands::Fetch { args }) => commands::exec_helper("dotfiles-fetch", &args),
        Some(Commands::Jail { args }) => commands::exec_helper("agent-jail", &args),
        Some(Commands::Agent { action }) => match action {
            AgentAction::Skills { args } => {
                let mut full_args = Vec::with_capacity(args.len() + 1);
                full_args.push("skills".to_string());
                full_args.extend(args);
                commands::exec_helper("dotfiles-reconcile", &full_args)
            }
            AgentAction::Status { json } => commands::cmd_agent_status(json),
        },
        Some(Commands::Hardware { action }) => host::cmd_host(action),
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
    }
}

fn main() -> ExitCode {
    match run() {
        Ok(code) => ExitCode::from(code as u8),
        Err(err) => {
            ui::Ui::stderr().print_err_stderr("error", Some(&format!("{err:#}")));
            ExitCode::from(1)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tui::theme::parse_hex;
    use ratatui::style::Color;

    #[test]
    fn cli_definition_valid() {
        Cli::command().debug_assert();
    }

    #[test]
    fn hardware_and_network_herdr_subcommands_parse_with_compat_aliases() {
        use crate::herdr::HerdrAction;
        use crate::host::HostAction;
        use crate::network::NetworkAction;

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
                "workstation-imrl",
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
                    assert_eq!(target, "workstation-imrl");
                    assert_eq!(label.as_deref(), Some("ws-fb"));
                    assert_eq!(session.as_deref(), Some("train"));
                }
                other => panic!("unexpected parse: {other:?}"),
            }
            assert!(matches!(
                Cli::try_parse_from(["dotfiles", net_sub, "herdr", "enable", "imrl"])
                    .unwrap()
                    .command,
                Some(Commands::Network {
                    action: Some(NetworkAction::Herdr {
                        action: Some(HerdrAction::Enable { ref target })
                    })
                }) if target == "imrl"
            ));
            assert!(matches!(
                Cli::try_parse_from(["dotfiles", net_sub, "herdr", "disable", "imrl"])
                    .unwrap()
                    .command,
                Some(Commands::Network {
                    action: Some(NetworkAction::Herdr {
                        action: Some(HerdrAction::Disable { ref target })
                    })
                }) if target == "imrl"
            ));
            assert!(matches!(
                Cli::try_parse_from(["dotfiles", net_sub, "herdr", "reconnect", "workstation"])
                    .unwrap()
                    .command,
                Some(Commands::Network {
                    action: Some(NetworkAction::Herdr {
                        action: Some(HerdrAction::Reconnect { ref target })
                    })
                }) if target == "workstation"
            ));
            assert!(matches!(
                Cli::try_parse_from(["dotfiles", net_sub, "herdr", "remove", "imrl", "-y"])
                    .unwrap()
                    .command,
                Some(Commands::Network {
                    action: Some(NetworkAction::Herdr {
                        action: Some(HerdrAction::Remove {
                            ref target,
                            yes: true
                        })
                    })
                }) if target == "imrl"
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
    fn hex_parser_works() {
        assert_eq!(parse_hex("#eb6f92"), Some(Color::Rgb(0xeb, 0x6f, 0x92)));
        assert_eq!(parse_hex("#191724"), Some(Color::Rgb(0x19, 0x17, 0x24)));
        assert_eq!(parse_hex("invalid"), None);
    }

    #[test]
    fn zsh_completion_contains_dynamic_helpers() {
        let script = generate_zsh_completion_with_dynamic();
        assert!(script.starts_with("#compdef dotfiles"));
        assert!(script.contains("'update:"));
        assert!(script.contains("(update)"));
        assert!(script.contains("'*::args:_dotfiles_dynamic_themes'"));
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
    fn tui_six_tabs_render_and_hit_test() {
        use crate::doctor::build_snapshot;
        use crate::tui::app::{App, SafetySection, Tab};
        use crate::tui::ui;
        use ratatui::Terminal;
        use ratatui::backend::TestBackend;

        assert_eq!(Tab::Network.prev(), Tab::Themes);
        assert_eq!(Tab::Themes.next(), Tab::Network);
        assert_eq!(Tab::Network.next(), Tab::Hardware);
        assert_eq!(Tab::Hardware.next(), Tab::Machines);
        assert_eq!(Tab::Machines.next(), Tab::Safety);
        assert_eq!(Tab::Safety.next(), Tab::Tools);
        assert_eq!(Tab::Tools.next(), Tab::Themes);

        let mut app = App::new(build_snapshot());
        assert_eq!(app.tab, Tab::Network);
        for tab in Tab::ALL {
            app.set_tab(tab);
            let iterations = match tab {
                Tab::Network => app.network_items.len().max(1),
                Tab::Hardware => app.hardware_controls.len().max(1),
                Tab::Machines => app.machine_entries.len().max(1),
                Tab::Safety => SafetySection::ALL.len(),
                Tab::Tools => app.filtered_tool_items().len().clamp(1, 6),
                Tab::Themes => 1,
            };
            for idx in 0..iterations {
                match tab {
                    Tab::Network => {
                        app.network_idx = idx;
                        app.mask_ips = idx % 2 == 1;
                    }
                    Tab::Hardware => app.hardware_idx = idx,
                    Tab::Machines => {
                        app.machine_idx = idx;
                        app.mask_ips = idx % 2 == 1;
                    }
                    Tab::Safety => app.safety_idx = idx,
                    Tab::Tools => app.tools_idx = idx,
                    Tab::Themes => {}
                }
                for (w, h) in [(120, 34), (80, 24), (60, 24), (40, 8), (40, 5), (10, 2)] {
                    let backend = TestBackend::new(w, h);
                    let mut terminal = Terminal::new(backend).expect("test terminal");
                    terminal.draw(|f| ui::render(f, &mut app)).expect("render tab");
                }
            }
        }
        app.mask_ips = false;

        // Verify mouse hit-testing matches actual rendered cells and never hits hidden tabs.
        app.set_tab(Tab::Network);
        app.glyphs = crate::ui::Glyphs::for_nerd_font(true);
        app.has_nerd_icons = true;
        let backend = TestBackend::new(80, 24);
        let mut terminal = Terminal::new(backend).expect("test terminal");
        terminal.draw(|f| ui::render(f, &mut app)).expect("render 80x24 nf");
        let row0: String = (0..80)
            .map(|x| terminal.backend().buffer()[(x, 0)].symbol())
            .collect();
        for &(tab, start, end) in &app.visible_tab_bounds {
            assert!(row0.contains(tab.label()), "rendered row0 missing {tab:?}: {row0}");
            assert_eq!(app.tab_at_column(start), Some(tab));
            assert_eq!(app.tab_at_column(end - 1), Some(tab));
        }
        // Hidden tabs that did not fit in 80 columns must not be clickable.
        for tab in Tab::ALL {
            let rendered = row0.contains(tab.label());
            let clickable = app.visible_tab_bounds.iter().any(|&(t, _, _)| t == tab);
            assert_eq!(rendered, clickable, "mismatch for {tab:?} in row0: {row0}");
        }

        // Verify inspector scroll clamps immediately to rendered max scroll.
        app.set_tab(Tab::Safety);
        app.safety_idx = 1; // Sandboxes & Hooks section wraps on narrow panes
        let narrow = TestBackend::new(60, 14);
        let mut narrow_term = Terminal::new(narrow).expect("narrow terminal");
        narrow_term
            .draw(|f| ui::render(f, &mut app))
            .expect("render narrow");
        app.scroll_inspector_down(500);
        assert_eq!(app.inspector_scroll, app.inspector_max_scroll);
        if app.inspector_max_scroll > 0 {
            app.scroll_inspector_up(1);
            assert_eq!(app.inspector_scroll, app.inspector_max_scroll - 1);
        }
    }

    #[test]
    fn tui_bootstrap_pending_render_is_quiet_across_all_tabs() {
        use crate::tui::app::{App, Tab};
        use crate::tui::ui;
        use ratatui::Terminal;
        use ratatui::backend::TestBackend;

        let mut app = App::new(crate::doctor::build_bootstrap_snapshot());
        app.refreshing = true;
        app.initial_hydrating = true;
        app.glyphs = crate::ui::Glyphs::for_nerd_font(false);
        app.has_nerd_icons = false;

        for tab in Tab::ALL {
            app.set_tab(tab);
            for (w, h) in [(120, 34), (80, 24), (40, 8), (10, 2)] {
                let backend = TestBackend::new(w, h);
                let mut terminal = Terminal::new(backend).expect("test terminal");
                terminal
                    .draw(|f| ui::render(f, &mut app))
                    .expect("render bootstrap tab");
                if tab == Tab::Network && w == 120 && h == 34 {
                    let row0: String = (0..w)
                        .map(|x| terminal.backend().buffer()[(x, 0)].symbol())
                        .collect();
                    assert!(
                        !row0.contains(app.glyphs.err),
                        "bootstrap header must not flash error glyph: {row0}"
                    );
                }
            }
        }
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
        use crate::commands::{parse_proc_status_euid, should_prompt_sudo};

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
