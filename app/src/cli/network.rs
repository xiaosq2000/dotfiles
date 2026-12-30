use crate::alma::{self, AlmaAction};
use crate::mesh::{self, MeshAction};
use crate::platform::unit_is_active;
use crate::network::{
    MuxCleanResult, MuxState, MuxReportEntry, collect_mux, clean_mux_socket, collect_tunnel, current_report,
    format_ms, resolve_control_path, resolve_tunnel_targets, restart_tunnel_targets,
    semantic_route_label, set_tunnel_targets, tunnel_is_running_or_retrying, tunnel_state_label,
    tunnel_unit_name, warn_rtt_threshold_ms,
};
use crate::ui::Ui;
use crate::vpn::{self, VpnAction};
use crate::wg::{self, WgAction};
use anyhow::Result;
use clap::Subcommand;

#[derive(Subcommand, Debug)]
pub enum NetworkAction {
    /// Show network topology, underlay interfaces, VPN, WireGuard, tunnels, and peers (default)
    Status {
        /// Emit machine-readable JSON
        #[arg(long)]
        json: bool,
    },
    /// Open the interactive TUI directly on the Network monitor tab
    Tui,
    /// Connect, supervise, or inspect campus SSL VPN profiles (vpn@<id>.service)
    Vpn {
        #[command(subcommand)]
        action: Option<VpnAction>,
    },
    /// Manage the EasyTier overlay mesh (mesh0) and its SSH aliases
    Mesh {
        #[command(subcommand)]
        action: Option<MeshAction>,
    },
    /// Manage WireGuard L3 mesh (kernel wg0 via NetworkManager on peers; sing-box on the hub)
    Wg {
        #[command(subcommand)]
        action: Option<WgAction>,
    },
    /// Control reverse SSH tunnel user services (ssh-tunnel@<target>.service)
    Tunnel {
        #[command(subcommand)]
        action: Option<TunnelAction>,
    },
    /// Manage sandboxed Alma headless mobile relay server (alma-server.service)
    Alma {
        #[command(subcommand)]
        action: Option<AlmaAction>,
    },
    /// Manage remote Herdr terminal machines over SSH (status, sync, add, enable, disable, reconnect, remove)
    Herdr {
        #[command(subcommand)]
        action: Option<crate::herdr::HerdrAction>,
    },
    /// Inspect or clean SSH ControlMaster sockets and active Mosh sessions
    Mux {
        #[command(subcommand)]
        action: Option<MuxAction>,
    },
}

#[derive(Subcommand, Debug)]
pub enum TunnelAction {
    /// Show status of configured ssh-tunnel@<target>.service user units (default)
    Status,
    /// Start ssh-tunnel@<target>.service (all configured targets if omitted)
    On {
        /// Specific tunnel target name (e.g. `dev-host`)
        target: Option<String>,
    },
    /// Stop ssh-tunnel@<target>.service (all configured targets if omitted)
    Off {
        /// Specific tunnel target name (e.g. `dev-host`)
        target: Option<String>,
    },
    /// Restart ssh-tunnel@<target>.service (all configured targets if omitted)
    Restart {
        /// Specific tunnel target name (e.g. `dev-host`)
        target: Option<String>,
    },
    /// Toggle ssh-tunnel@<target>.service on/off (all configured targets if omitted)
    Toggle {
        /// Specific tunnel target name (e.g. `dev-host`)
        target: Option<String>,
    },
}

#[derive(Subcommand, Debug)]
pub enum MuxAction {
    /// List SSH ControlMaster socket state and active Mosh sessions across known peers (default)
    Status {
        /// Emit machine-readable JSON
        #[arg(long)]
        json: bool,
    },
    /// Clean stale SSH ControlMaster sockets, or close an explicit peer's mux socket (`--all` closes all)
    Clean {
        /// Specific peer alias to close/clean (e.g. `dev-host`, `gpu-box`)
        target: Option<String>,
        /// Also close live SSH ControlMaster sessions, not just stale sockets
        #[arg(long)]
        all: bool,
    },
}

fn cmd_tunnel(action: TunnelAction) -> Result<i32> {
    let u = Ui::stdout();
    let uerr = Ui::stderr();
    let sep = u.sep();
    match action {
        TunnelAction::Status => {
            let configured = resolve_tunnel_targets(None);
            let Some(ts) = collect_tunnel(&configured) else {
                u.print_status_row("off", "tunnel", &u.dim("no reverse SSH tunnels configured"));
                return Ok(0);
            };
            if ts.entries.is_empty() {
                u.print_status_row(
                    "off",
                    "tunnel",
                    &u.dim(&format!(
                        "template {} · no active targets",
                        if ts.template_present { "present" } else { "missing" }
                    )),
                );
                return Ok(0);
            }
            for e in &ts.entries {
                let lbl = tunnel_state_label(&e.service_state);
                let st = match lbl {
                    "on" => "on",
                    "retrying" => "warn",
                    _ => "off",
                };
                let styled_lbl = match lbl {
                    "on" => u.green(lbl),
                    "retrying" => u.yellow(lbl),
                    _ => u.dim(lbl),
                };
                u.print_status_row(
                    st,
                    &e.target,
                    &format!(
                        "{styled_lbl} {}{sep}{}{sep}{} {}",
                        u.dim(&format!("({})", e.service_state)),
                        u.dim(&e.unit),
                        u.dim("boot"),
                        if e.enabled { "enabled" } else { "disabled" }
                    ),
                );
            }
            Ok(0)
        }
        TunnelAction::On { target } => {
            let targets = resolve_tunnel_targets(target.as_deref());
            if targets.is_empty() {
                uerr.print_err_stderr("no tunnel targets configured on this host", None);
                return Ok(1);
            }
            let joined = targets.join(", ");
            if set_tunnel_targets(&targets, true)? {
                u.print_ok("tunnel on", Some(&joined));
                Ok(0)
            } else {
                uerr.print_err_stderr("failed to start tunnel unit(s)", Some(&joined));
                Ok(1)
            }
        }
        TunnelAction::Off { target } => {
            let targets = resolve_tunnel_targets(target.as_deref());
            if targets.is_empty() {
                uerr.print_err_stderr("no tunnel targets configured on this host", None);
                return Ok(1);
            }
            let joined = targets.join(", ");
            if set_tunnel_targets(&targets, false)? {
                u.print_ok("tunnel off", Some(&joined));
                Ok(0)
            } else {
                uerr.print_err_stderr("failed to stop tunnel unit(s)", Some(&joined));
                Ok(1)
            }
        }
        TunnelAction::Restart { target } => {
            let targets = resolve_tunnel_targets(target.as_deref());
            if targets.is_empty() {
                uerr.print_err_stderr("no tunnel targets configured on this host", None);
                return Ok(1);
            }
            let joined = targets.join(", ");
            if restart_tunnel_targets(&targets)? {
                u.print_ok("tunnel restarted", Some(&joined));
                Ok(0)
            } else {
                uerr.print_err_stderr("failed to restart tunnel unit(s)", Some(&joined));
                Ok(1)
            }
        }
        TunnelAction::Toggle { target } => {
            let targets = resolve_tunnel_targets(target.as_deref());
            if targets.is_empty() {
                uerr.print_err_stderr("no tunnel targets configured on this host", None);
                return Ok(1);
            }
            let any_running = targets.iter().any(|t| {
                let (_, state) = unit_is_active(&tunnel_unit_name(t), true);
                tunnel_is_running_or_retrying(&state)
            });
            let enable = !any_running;
            let joined = targets.join(", ");
            if set_tunnel_targets(&targets, enable)? {
                u.print_ok(if enable { "tunnel on" } else { "tunnel off" }, Some(&joined));
                Ok(0)
            } else {
                uerr.print_err_stderr("failed to toggle tunnel unit(s)", Some(&joined));
                Ok(1)
            }
        }
    }
}

// --- Mux subcommand ---------------------------------------------------------

fn cmd_mux(action: MuxAction) -> Result<i32> {
    let (machine, entries) = collect_mux();
    let u = Ui::stdout();
    let uerr = Ui::stderr();
    let sep = u.sep();

    match action {
        MuxAction::Status { json } => {
            if json {
                println!("{}", serde_json::to_string_pretty(&entries)?);
                return Ok(0);
            }
            u.print_header("network mux", Some(&machine), None);
            println!();
            if entries.is_empty() {
                u.print_submeta("no configured SSH peers discovered");
                return Ok(0);
            }
            for e in &entries {
                let (st, mux_lbl) = match &e.mux {
                    MuxState::Alive { pid: Some(pid) } => ("on", u.green(&format!("mux pid {pid}"))),
                    MuxState::Alive { pid: None } => ("on", u.green("mux active")),
                    MuxState::Stale => ("warn", u.yellow("stale socket")),
                    MuxState::None => ("off", u.dim("no mux")),
                };
                let mut parts = vec![mux_lbl, u.dim(&e.route)];
                if !e.mosh_pids.is_empty() {
                    let pids = e
                        .mosh_pids
                        .iter()
                        .map(u32::to_string)
                        .collect::<Vec<_>>()
                        .join(",");
                    parts.push(u.cyan(&format!("mosh ({pids})")));
                }
                u.print_status_row(st, &e.peer, &parts.join(&sep));
            }
            Ok(0)
        }
        MuxAction::Clean { target, all } => {
            let selected: Vec<&MuxReportEntry> = entries.iter()
                .filter(|p| target.as_ref().is_none_or(|want| p.peer == *want))
                .collect();
            if let Some(ref want) = target
                && selected.is_empty()
            {
                // Allow cleaning an arbitrary alias resolved directly via `ssh -G`.
                if let Some(cp) = resolve_control_path(want) {
                    let res = clean_mux_socket(want, &cp, true);
                    match res {
                        MuxCleanResult::Closed => u.print_ok("mux closed", Some(want)),
                        MuxCleanResult::RemovedStale => u.print_ok("stale mux removed", Some(want)),
                        MuxCleanResult::NotPresent => u.print_ok("no mux socket", Some(want)),
                        MuxCleanResult::SkippedAlive => u.print_ok("mux active (kept)", Some(want)),
                        MuxCleanResult::Failed => {
                            uerr.print_err_stderr("failed to clean mux socket", Some(want));
                            return Ok(1);
                        }
                    }
                    return Ok(0);
                }
                uerr.print_err_stderr("unknown SSH peer target", Some(want));
                return Ok(1);
            }

            let force_alive = target.is_some() || all;
            let mut cleaned = Vec::new();
            let mut failed = Vec::new();
            for p in selected {
                let Some(cp) = &p.control_path else {
                    continue;
                };
                match clean_mux_socket(&p.peer, cp, force_alive) {
                    MuxCleanResult::Closed => cleaned.push(format!("{} (closed)", p.peer)),
                    MuxCleanResult::RemovedStale => cleaned.push(format!("{} (stale)", p.peer)),
                    MuxCleanResult::Failed => failed.push(p.peer.clone()),
                    MuxCleanResult::NotPresent | MuxCleanResult::SkippedAlive => {}
                }
            }
            if !failed.is_empty() {
                uerr.print_err_stderr("failed to clean mux socket(s)", Some(&failed.join(", ")));
                return Ok(1);
            }
            if cleaned.is_empty() {
                u.print_ok("mux clean", Some("no stale SSH mux sockets found"));
            } else {
                u.print_ok("mux cleaned", Some(&cleaned.join(", ")));
            }
            Ok(0)
        }
    }
}

// --- Top-level CLI dispatch & `dotfiles network status` ---------------------

pub fn cmd_network(action: Option<NetworkAction>) -> Result<i32> {
    match action.unwrap_or(NetworkAction::Status { json: false }) {
        NetworkAction::Status { json } => cmd_status(json),
        NetworkAction::Tui => crate::tui::run_with_tab(crate::tui::app::Tab::Network),
        NetworkAction::Vpn { action } => vpn::cmd_vpn(action),
        NetworkAction::Mesh { action } => mesh::cmd_mesh(action),
        NetworkAction::Wg { action } => wg::cmd_wg(action),
        NetworkAction::Tunnel { action } => cmd_tunnel(action.unwrap_or(TunnelAction::Status)),
        NetworkAction::Alma { action } => alma::cmd_alma(action),
        NetworkAction::Herdr { action } => crate::herdr::cmd_herdr(action),
        NetworkAction::Mux { action } => cmd_mux(action.unwrap_or(MuxAction::Status { json: false })),
    }
}

fn cmd_status(json_out: bool) -> Result<i32> {
    let report = current_report(true);
    if json_out {
        println!("{}", serde_json::to_string_pretty(&report)?);
        return Ok(0);
    }

    let u = Ui::stdout();
    let sep = u.sep();
    let ctx = if report.machine.is_empty() {
        None
    } else {
        Some(report.machine.as_str())
    };
    u.print_header("network", ctx, Some(&report.underlay.mode));
    if !report.underlay.interfaces.is_empty() {
        let iface_meta: Vec<String> = report
            .underlay
            .interfaces
            .iter()
            .map(|i| match &i.ipv4 {
                Some(ip) => format!("{} {ip}", i.name),
                None => i.name.clone(),
            })
            .collect();
        u.print_submeta(&iface_meta.join(" · "));
    }
    println!();

    // Underlay
    let ul_st = if report.underlay.mode == "offline" {
        "warn"
    } else {
        "on"
    };
    let ul_summary = match &report.underlay.default_iface {
        Some(dev) => format!("{} {}{sep}{}", u.dim("default"), dev, report.underlay.mode),
        None => u.yellow("no default route"),
    };
    u.print_status_row(ul_st, "underlay", &ul_summary);

    // VPN
    if let Some(vs) = &report.vpn {
        if vs.entries.is_empty() {
            u.print_status_row("off", "vpn", &u.dim("no profiles configured"));
        } else {
            let all_on = vs
                .entries
                .iter()
                .all(|e| e.state == "on" || e.state == "standby");
            let any_warn = vs
                .entries
                .iter()
                .any(|e| matches!(e.state.as_str(), "connecting" | "needs-auth" | "stalled"));
            let st = if !vs.openconnect_plugin || any_warn {
                "warn"
            } else if all_on {
                "on"
            } else {
                "off"
            };
            let parts: Vec<String> = vs
                .entries
                .iter()
                .map(|e| {
                    let styled = match e.state.as_str() {
                        "on" => u.green("on"),
                        "standby" => u.cyan("standby"),
                        "connecting" | "needs-auth" | "stalled" => u.yellow(&e.state),
                        _ => u.dim("off"),
                    };
                    let mut seg = format!("{} {styled}", e.id);
                    if let Some(addr) = &e.address {
                        seg.push_str(&format!(" {}", u.dim(addr)));
                    }
                    if let Some(tr) = &e.transport {
                        if tr == "esp" {
                            seg.push_str(&format!(" {}", u.green("esp")));
                        } else {
                            seg.push_str(&format!(" {}", u.yellow(tr)));
                        }
                    }
                    if let Some(rtt) = e.rtt_ms {
                        seg.push_str(&format!(" {}", u.green(&format!("{rtt}ms"))));
                    }
                    seg
                })
                .collect();
            u.print_status_row(st, "vpn", &parts.join(&sep));
        }
    }

    if let Some(mesh) = &report.mesh {
        let (st, state) = if mesh.degraded() {
            ("warn", u.yellow(&mesh.state))
        } else if mesh.active() {
            ("on", u.green(&mesh.state))
        } else {
            ("off", u.dim(&mesh.state))
        };
        let mut parts = vec![
            state,
            u.dim(&format!("intent {}", mesh.intent_label())),
            u.dim(if mesh.interface {
                "mesh0 up"
            } else {
                "mesh0 down"
            }),
            u.dim(if mesh.ssh {
                "SSH active"
            } else {
                "SSH fallback"
            }),
            u.dim(&format!("{} peers", mesh.peers.len())),
        ];
        if mesh.rpc_partial {
            parts.push(u.yellow("partial RPC"));
        }
        u.print_status_row(st, "mesh", &parts.join(&sep));
    }

    // WireGuard
    if let Some(wg) = &report.wg {
        let (st, styled) = match wg.state.as_str() {
            "on" => ("on", u.green("on")),
            "standby" => ("ok", u.cyan("standby")),
            "uninitialized" => ("off", u.dim("uninitialized")),
            "warn" => ("warn", u.yellow("warn")),
            _ => ("off", u.dim("off")),
        };
        let mut parts = vec![styled];
        if let Some(role) = &wg.role {
            parts.push(u.dim(role));
        }
        parts.push(u.dim(&wg.backend));
        if let Some(route) = &wg.route {
            parts.push(u.dim(route));
        }
        if let Some(ms) = wg.rtt_ms {
            parts.push(u.green(&format!("{ms}ms")));
        }
        u.print_status_row(st, "wg", &parts.join(&sep));
    }

    // Reverse Tunnel
    if let Some(ts) = &report.tunnel {
        if ts.entries.is_empty() {
            u.print_status_row("off", "tunnel", &u.dim("no targets configured"));
        } else {
            let all_on = ts.entries.iter().all(|e| e.active);
            let any_run = ts
                .entries
                .iter()
                .any(|e| tunnel_is_running_or_retrying(&e.service_state));
            let st = if all_on {
                "on"
            } else if any_run {
                "warn"
            } else {
                "off"
            };
            let parts: Vec<String> = ts
                .entries
                .iter()
                .map(|e| {
                    let lbl = tunnel_state_label(&e.service_state);
                    let styled = match lbl {
                        "on" => u.green(lbl),
                        "retrying" => u.yellow(lbl),
                        _ => u.dim(lbl),
                    };
                    format!("{} {styled}", e.target)
                })
                .collect();
            u.print_status_row(st, "tunnel", &parts.join(&sep));
        }
    }

    // Alma Mobile Relay
    if let Some(a) = &report.alma {
        let (st, styled) = match a.state.as_str() {
            "on" => ("on", u.green("on")),
            "standby" => ("ok", u.cyan("standby")),
            "unpaired" => ("warn", u.yellow("unpaired")),
            "starting" => ("warn", u.yellow("starting")),
            "degraded" => ("warn", u.yellow("degraded")),
            "uninstalled" => ("off", u.dim("not synced")),
            _ => ("off", u.dim("off")),
        };
        let mut parts = vec![styled, u.dim(&a.role), u.dim(&format!("127.0.0.1:{}", a.port))];
        if a.herdr_socket_present {
            parts.push(u.dim("herdr.sock"));
        }
        let live_clients: Vec<&str> = a
            .clients
            .iter()
            .filter(|c| c.connected)
            .map(|c| c.name.as_str())
            .collect();
        if !live_clients.is_empty() {
            parts.push(u.green(&live_clients.join(", ")));
        }
        if let Some(ms) = a.rtt_ms {
            parts.push(u.green(&format_ms(ms)));
        }
        u.print_status_row(st, "alma", &parts.join(&sep));
    }

    // Peers
    if !report.peers.is_empty() {
        println!();
        for p in &report.peers {
            let route_lbl = semantic_route_label(&report, p.route_class);
            let mut parts: Vec<String> = Vec::new();
            let st = match p.rtt_ms {
                Some(ms) if ms >= warn_rtt_threshold_ms(p.route_class) => {
                    parts.push(u.yellow(&format_ms(ms)));
                    "ok"
                }
                Some(ms) => {
                    parts.push(u.green(&format_ms(ms)));
                    "on"
                }
                None if p.via_mesh() && p.probe_ip.is_none() => {
                    parts.push(u.dim(&p.route_detail));
                    "info"
                }
                None if p.campus_paused(&report.underlay.mode) => "off",
                None if p.probe_ip.is_none() => "info",
                None => {
                    parts.push(u.yellow("unreachable"));
                    "warn"
                }
            };
            if !route_lbl.is_empty() {
                parts.push(u.dim(&route_lbl));
            }
            match &p.mux_state {
                MuxState::Alive { .. } => parts.push(u.cyan("ssh mux")),
                MuxState::Stale => parts.push(u.yellow("ssh mux!")),
                MuxState::None => {}
            }
            if !p.mosh_pids.is_empty() {
                parts.push(u.cyan(&format!("mosh×{}", p.mosh_pids.len())));
            }
            u.print_status_row(st, &p.name, &parts.join(&sep));
        }
    }

    Ok(0)
}
