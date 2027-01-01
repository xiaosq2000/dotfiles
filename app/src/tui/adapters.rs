//! Pure report adapters; command handlers are isolated in actions.
mod actions;
use super::{app::{App, Toast}, cards::*, topology::TopologyContribution};
use crate::{
    host,
    vpn::VpnEntry,
    network::{
        CAMPUS_WARN_RTT_MS, MESH_RELAY_KEY, RouteClass, PeerStatus, ProbeUpdate, WAN_WARN_RTT_MS, format_ms,
        mask_client_device_name, tunnel_is_running_or_retrying,
        tunnel_state_label, warn_rtt_threshold_ms,
    },
};
pub use actions::{dispatch, dispatch_provider};
use serde::{Deserialize, Serialize};
use std::{borrow::Cow, time::Instant};

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Control {
    Vpn,
    Mesh,
    Wg,
    Tunnel,
    Alma,
}
impl Control {
    fn card(self, state: State, label: &str, title: &str, subtitle: String) -> ControlCard {
        use ActionKey::*;
        let bindings: &[(ActionKey, &str)] = match self {
            Self::Vpn => &[(Toggle, "toggle"), (Edit, "edit")],
            Self::Mesh | Self::Wg | Self::Tunnel => &[(Toggle, "toggle"), (Restart, "restart")],
            Self::Alma => &[
                (Toggle, "toggle"),
                (Restart, "restart"),
                (Edit, "relay url"),
                (Pair, "pair"),
                (Clean, "clean ssh"),
            ],
        };
        ControlCard {
            id: format!("{self:?}").to_ascii_lowercase(),
            state,
            state_label: label.into(),
            content: Presentation {
                title: title.into(),
                heading: title.into(),
                subtitle,
                rows: vec![],
            },
            masked: None,
            latency_key: None,
            latency_title: None,
            rtt_ms: None,
            latency_warn_ms: None,
            latency_paused_msg: None,
            interface: None,
            actions: bindings
                .iter()
                .map(|&(key, label)| CardAction {
                    key,
                    label: label.into(),
                    execution: Execution::Builtin(self),
                })
                .collect(),
        }
    }
}

pub use crate::network::mask_sensitive_addr as private;

pub fn hardware(h: &host::HostReport) -> Vec<ControlCard> {
    h.providers
        .iter()
        .map(crate::hardware_providers::ProviderRecord::to_control_card)
        .collect()
}

const VPN_TITLE: &str = "Institutional VPN";
const MESH_TITLE: &str = "Private Mesh";
const WG_MASKED_TITLE: &str = "Legacy Mesh";
const TUNNEL_TITLE: &str = "Reverse Tunnel";

fn vpn_card_id(local_entries: &[VpnEntry], id: &str) -> String {
    if matches!(local_entries, [entry] if entry.id == id) {
        "vpn".into()
    } else {
        format!("vpn:{id}")
    }
}

fn connection(app: &App, kind: Control, idx: usize, mask: bool) -> ControlCard {
    let net = &app.snapshot.network;
    let machine = if net.machine.is_empty() {
        app.snapshot
            .report
            .checks
            .chezmoi
            .machine
            .as_deref()
            .unwrap_or("host")
    } else {
        net.machine.as_str()
    };
    let (state, label, title, subtitle) = match kind {
        Control::Vpn => {
            let v = net.vpn.as_ref().expect("vpn present");
            let entry = &v.entries[idx];
            let title_name = if mask && v.entries.len() > 1 {
                format!("{VPN_TITLE} {}", idx + 1)
            } else if mask || entry.name.trim().is_empty() {
                VPN_TITLE.into()
            } else {
                entry.name.trim().into()
            };
            let st = entry.state.as_str();
            let tr = entry.transport.as_deref();
            let rtt = entry.rtt_ms;
            let (state, lbl, sub) = if !v.openconnect_plugin {
                (
                    State::Warn,
                    "missing".to_string(),
                    "openconnect · plugin unavailable".to_string(),
                )
            } else {
                match st {
                    "on" => {
                        let degraded = tr == Some("tls");
                        let rtt_lbl = rtt
                            .map(|ms| format!("{ms}ms"))
                            .unwrap_or_else(|| "on".to_string());
                        let sub_txt = if degraded {
                            "openconnect · connected · tls".to_string()
                        } else {
                            "openconnect · connected".to_string()
                        };
                        (
                            if degraded { State::Warn } else { State::On },
                            rtt_lbl,
                            sub_txt,
                        )
                    }
                    "standby" => (
                        State::Info,
                        "standby".to_string(),
                        "openconnect · on campus lan".to_string(),
                    ),
                    "connecting" | "needs-auth" | "stalled" => {
                        (State::Warn, st.to_string(), "openconnect".to_string())
                    }
                    _ => (State::Muted, String::new(), "openconnect".to_string()),
                }
            };
            (state, lbl, title_name, sub)
        }
        Control::Mesh => {
            let m = net.mesh.as_ref().expect("mesh present");
            let state = if m.degraded() {
                State::Warn
            } else if m.active() {
                State::On
            } else {
                State::Muted
            };
            let name = app.snapshot.data.as_ref()
                .map(|d| d.network.mesh.name.trim())
                .filter(|s| !mask && !s.is_empty())
                .unwrap_or(MESH_TITLE);
            let subtitle = if m.active() {
                format!("easytier · mesh0 · {} peers", m.peers.len())
            } else {
                format!("easytier · {}", if m.state.is_empty() { "off" } else { &m.state })
            };
            (
                state,
                m.state.clone(),
                name.into(),
                subtitle,
            )
        }
        Control::Wg => {
            let w = net.wg.as_ref().expect("wg present");
            let (state, lbl, sub) = match w.state.as_str() {
                "on" => (
                    State::On,
                    "on".to_string(),
                    if w.role.as_deref() == Some("hub") {
                        "wireguard · hub".to_string()
                    } else {
                        "wireguard · active".to_string()
                    },
                ),
                "standby" => (
                    State::Info,
                    "standby".to_string(),
                    "wireguard · ready on campus".to_string(),
                ),
                "warn" => (
                    State::Warn,
                    "degraded".to_string(),
                    "wireguard · degraded".to_string(),
                ),
                "uninitialized" => (
                    State::Muted,
                    "setup needed".to_string(),
                    "wireguard · setup needed".to_string(),
                ),
                _ => (State::Muted, String::new(), "wireguard".to_string()),
            };
            let title = if mask { WG_MASKED_TITLE } else { net.wg_name() };
            (state, lbl, title.into(), sub)
        }
        Control::Tunnel => {
            let t = net.tunnel.as_ref().expect("tunnel present");
            let all_active = !t.entries.is_empty() && t.entries.iter().all(|e| e.active);
            let any_running = t
                .entries
                .iter()
                .any(|e| tunnel_is_running_or_retrying(&e.service_state));
            let (state, lbl) = if !t.template_present {
                (State::Warn, "not deployed")
            } else if all_active {
                (State::On, "on")
            } else if any_running {
                (State::Warn, "retrying")
            } else {
                (State::Muted, "")
            };
            let targets = t
                .entries
                .iter()
                .map(|e| format!("via {}", host_label_for(app, &e.target, mask)))
                .collect::<Vec<_>>()
                .join(" · ");
            let sub = if targets.is_empty() {
                "ssh · reverse".to_string()
            } else {
                format!("ssh · {targets}")
            };
            (state, lbl.to_string(), TUNNEL_TITLE.into(), sub)
        }
        Control::Alma => {
            let a = net.alma.as_ref().expect("alma present");
            let rtt = app
                .latency_history
                .get("alma-relay")
                .and_then(|s| s.stats().latest_ms)
                .or(a.rtt_ms);
            let live_first = a
                .clients
                .iter()
                .enumerate()
                .find(|(_, c)| c.connected)
                .map(|(i, c)| mask_client_device_name(&c.name, i, mask));
            let badge = |pr: &crate::alma::AlmaProviderSummary| host_label_for(app, &pr.machine, mask).into_owned();
            let active = a
                .providers
                .iter()
                .filter(|pr| matches!(pr.state.as_str(), "on" | "standby"));
            let active_hosts: Vec<_> = active.clone().map(badge).collect();
            let remote_active_hosts: Vec<_> = active.filter(|pr| !pr.is_local).map(badge).collect();
            let remote_on = a
                .providers
                .iter()
                .any(|pr| !pr.is_local && pr.state == "on");
            let host_tag = if active_hosts.is_empty() {
                a.role.clone()
            } else {
                active_hosts.join("+")
            };
            let (state, lbl, sub) = match a.state.as_str() {
                "on" => (
                    State::On,
                    rtt.map(format_ms).unwrap_or_else(|| "on".to_string()),
                    match live_first {
                        Some(name) => format!("{host_tag} · {name}"),
                        None => format!("{host_tag} · herdr"),
                    },
                ),
                "standby" if remote_on || live_first.is_some() => {
                    let remote_tag = if remote_active_hosts.is_empty() {
                        host_tag.clone()
                    } else {
                        remote_active_hosts.join("+")
                    };
                    let badge = if remote_active_hosts.is_empty() {
                        rtt.map(format_ms).unwrap_or_else(|| "on".to_string())
                    } else {
                        "remote:on".to_string()
                    };
                    (
                        State::On,
                        badge,
                        match live_first {
                            Some(name) => format!("local idle · {remote_tag} · {name}"),
                            None => format!("local idle · {remote_tag} active"),
                        },
                    )
                }
                "standby" => (
                    State::Info,
                    rtt.map(format_ms).unwrap_or_else(|| "standby".to_string()),
                    if !a.clients.is_empty() {
                        format!("{host_tag} · {} paired (idle)", a.clients.len())
                    } else {
                        format!("{host_tag} · herdr")
                    },
                ),
                "unpaired" => (
                    State::Warn,
                    "unpaired".to_string(),
                    "unpaired".to_string(),
                ),
                "starting" => (
                    State::Warn,
                    "starting".to_string(),
                    "starting".to_string(),
                ),
                "degraded" => (
                    State::Warn,
                    "degraded".to_string(),
                    "degraded · check unit".to_string(),
                ),
                "uninstalled" if !remote_active_hosts.is_empty() => {
                    let remote_tag = remote_active_hosts.join("+");
                    if remote_on || live_first.is_some() {
                        (
                            State::On,
                            "remote:on".to_string(),
                            match live_first {
                                Some(name) => format!("local unsynced · {remote_tag} · {name}"),
                                None => format!("local unsynced · {remote_tag} active"),
                            },
                        )
                    } else {
                        (
                            State::Info,
                            "remote:idle".to_string(),
                            format!("local unsynced · {remote_tag} standby"),
                        )
                    }
                }
                "uninstalled" => (
                    State::Muted,
                    "not synced".to_string(),
                    "not synced".to_string(),
                ),
                _ if !remote_active_hosts.is_empty() => {
                    let remote_tag = remote_active_hosts.join("+");
                    if remote_on || live_first.is_some() {
                        (
                            State::On,
                            "remote:on".to_string(),
                            match live_first {
                                Some(name) => format!("local off · {remote_tag} · {name}"),
                                None => format!("local off · {remote_tag} active"),
                            },
                        )
                    } else {
                        (
                            State::Info,
                            "remote:idle".to_string(),
                            format!("local off · {remote_tag} standby"),
                        )
                    }
                }
                _ => (State::Muted, String::new(), "stopped".into()),
            };
            (state, lbl, crate::alma::ALMA_DISPLAY_NAME.to_string(), format!("alma · {sub}"))
        }
    };
    let mut card = kind.card(state, &label, &title, subtitle);
    let lines = &mut card.content.rows;
    match kind {
        Control::Vpn => {
            let vs = net.vpn.as_ref().expect("vpn present");
            let e = &vs.entries[idx];
            lines.push(CardRow::Dim(
                "On-demand institutional SSL VPN for campus-only services (Space to toggle)."
                    .into(),
            ));
            lines.push(CardRow::kv(
                "Template",
                if vs.template_present {
                    "~/.config/systemd/user/vpn@.service"
                } else {
                    "missing (run `dotfiles sync`)"
                },
            ));
            lines.push(CardRow::kv(
                "NM Plugin",
                if vs.openconnect_plugin {
                    "network-manager-openconnect (present)"
                } else {
                    "missing (run `dotfiles sync`)"
                },
            ));
            lines.push(CardRow::kv(
                "Browser",
                if mask {
                    if vs.browser.is_some() { "present" } else { "missing" }
                } else {
                    vs.browser
                        .as_deref()
                        .unwrap_or("missing (install Google Chrome)")
                },
            ));
            lines.push(CardRow::Text(String::new()));
            lines.push(CardRow::section("Configured Profile"));
            let mut detail =
                format!("{} · {} · unit {}", e.state, e.provider, e.service_state);
            if let Some(addr) = &e.address {
                detail.push_str(&format!(" · {}", private(addr, mask)));
            }
            if let Some(tr) = &e.transport {
                detail.push_str(&format!(" · {tr}"));
            }
            if let Some(ms) = e.rtt_ms {
                detail.push_str(&format!(" · {ms}ms"));
            }
            let profile = if mask {
                "profile".into()
            } else {
                format!("{} ({})", e.id, e.name)
            };
            lines.push(CardRow::kv(&profile, &detail));
            lines.push(CardRow::kv("  Portal", &private(&e.portal, mask)));
            if let Some(note) = &e.detail {
                lines.push(CardRow::Warn(if mask {
                    "details hidden".into()
                } else {
                    note.clone()
                }));
            }
            card.id = vpn_card_id(&vs.entries, &e.id);
            card.latency_key = Some(format!("@vpn:{}", e.id));
            card.latency_title = Some("Campus DNS RTT".into());
            card.latency_paused_msg = match e.state.as_str() {
                "on" => None,
                "off" | "needs-auth" => Some(format!("VPN {} — press Space to connect", e.state)),
                st => Some(format!("VPN {st}")),
            };
            card.latency_warn_ms = Some(CAMPUS_WARN_RTT_MS);
            card.rtt_ms = e.rtt_ms.map(|ms| ms as f64);
            if vs.entries.len() == 1 {
                card.interface = Some(("vpn".into(), "Tunnel Interface".into()));
            }
        }
        Control::Mesh => {
            let m = net.mesh.as_ref().expect("mesh present");
            let rtt = |ms: Option<f64>| ms.map(format_ms).unwrap_or_else(|| "–".into());
            lines.push(CardRow::Dim(
                if m.active() {
                    "Encrypted P2P/relay overlay network (mesh0) for cross-machine SSH."
                } else {
                    "Encrypted P2P/relay overlay network (mesh0) — press Space to start."
                }
                .into(),
            ));
            lines.push(CardRow::kv(
                "Service",
                &format!("{} (auto-start: {})", m.state, m.intent_label()),
            ));
            if let Some(local) = &m.local {
                lines.push(CardRow::kv(
                    "Local Node",
                    &format!(
                        "{} · {} · {}",
                        private(&local.hostname, mask),
                        private(&local.ipv4.to_string(), mask),
                        if mask { "–" } else { &local.version }
                    ),
                ));
            }
            lines.push(CardRow::kv(
                "Interface",
                if m.interface {
                    "mesh0 up"
                } else {
                    "mesh0 down"
                },
            ));
            let ssh = if m.ssh {
                "mesh routes active"
            } else {
                "fallback routes"
            };
            lines.push(CardRow::kv(
                "SSH Aliases",
                &format!("~/{} ({ssh})", crate::mesh::DROPIN),
            ));
            if m.rpc_partial {
                lines.push(CardRow::Warn("Partial EasyTier RPC data".into()));
            }
            if app.snapshot.report.checks.reconcile.mesh_running_stale {
                lines.push(CardRow::Warn(
                    "Stale Mesh binary — restart to update".into(),
                ));
            }
            if !m.relays.is_empty() {
                lines.push(CardRow::section("Relays"));
                for relay in &m.relays {
                    lines.push(CardRow::kv(&host_label_for(app, &relay.name, mask), &rtt(relay.rtt_ms)));
                }
            }
            if !m.peers.is_empty() {
                lines.push(CardRow::section("Peers"));
                for peer in &m.peers {
                    lines.push(CardRow::kv(
                        &private(&peer.hostname, mask),
                        &format!(
                            "{} · {} · {}",
                            peer.route_label(|r| {
                                let label = host_label_for(app, r, mask);
                                if mask && label == r { private(r, true) } else { label.into_owned() }
                            }),
                            private(&peer.ipv4.to_string(), mask),
                            rtt(peer.rtt_ms)
                        ),
                    ));
                    for cidr in &peer.proxy_cidrs {
                        lines.push(CardRow::kv("Proxied Target", &private(cidr, mask)));
                    }
                }
            }
            card.interface = Some(("mesh".into(), "Mesh Interface".into()));
            card.latency_key = Some(MESH_RELAY_KEY.into());
            card.latency_title = Some("Mesh RTT".into());
            card.latency_warn_ms = Some(CAMPUS_WARN_RTT_MS);
            card.latency_paused_msg = (!m.active()).then(|| "Mesh inactive".into());
            card.rtt_ms = crate::network::mesh_rtt_ms(m);
        }
        Control::Wg => {
            if let Some(wg) = &net.wg {
                lines.push(CardRow::Dim(
                    "Legacy WireGuard overlay tunnel (wg0) — press Space to toggle.".into(),
                ));
                lines.push(CardRow::kv("Backend", &wg.backend));
                lines.push(CardRow::kv(
                    "State",
                    &format!("{} ({})", wg.state, wg.service_state),
                ));
                let mode_desc = match wg.role.as_deref() {
                    Some("responder") => "responder (accepts incoming WG)",
                    Some("initiator") => "initiator (connects to hub)",
                    Some("hub") => "hub (relays WG traffic)",
                    Some(other) => other,
                    None => "uninitialized",
                };
                lines.push(CardRow::kv("Mode", mode_desc));
                if let Some(addr) = &wg.address {
                    let mtu_str = wg.mtu.map(|m| format!(" · MTU {m}")).unwrap_or_default();
                    lines.push(CardRow::kv(
                        "Peer IP",
                        &format!("{}{mtu_str}", private(addr, mask)),
                    ));
                }
                if let Some(route) = &wg.route {
                    lines.push(CardRow::kv("Route", &private(route, mask)));
                }
                if let Some(linger) = &wg.linger {
                    lines.push(CardRow::kv("Boot Linger", linger));
                }
                if matches!(wg.role.as_deref(), Some("initiator") | Some("responder")) {
                    lines.push(CardRow::kv(
                        "SSH Drop-In",
                        if wg.dropin_stale {
                            "~/.ssh/config.d/10-dotfiles-wg.conf (stale — press r to refresh)"
                        } else if wg.dropin_present {
                            "~/.ssh/config.d/10-dotfiles-wg.conf (active)"
                        } else {
                            "absent (fallback active)"
                        },
                    ));
                }
                if let Some(note) = &wg.detail {
                    lines.push(CardRow::Warn(if mask {
                        "details hidden".into()
                    } else {
                        note.clone()
                    }));
                }
                let paused = (!wg.active)
                    .then(|| "WireGuard inactive — press Space to enable".into());
                card.rtt_ms = wg.rtt_ms.map(|ms| ms as f64);
                card.latency_key = Some("wg-hub".into());
                card.latency_title = Some("WireGuard Hub RTT".into());
                card.latency_paused_msg = paused;
                card.latency_warn_ms = Some(CAMPUS_WARN_RTT_MS);
                card.interface = Some(("wg".into(), "WireGuard Interface".into()));
            }
        }
        Control::Tunnel => {
            if let Some(ts) = &net.tunnel {
                lines.push(CardRow::Dim(
                    "Background reverse SSH tunnel keeping this host reachable via a jump host."
                        .into(),
                ));
                lines.push(CardRow::kv(
                    "Template",
                    if ts.template_present {
                        "~/.config/systemd/user/ssh-tunnel@.service"
                    } else {
                        "not deployed (run `dotfiles sync`)"
                    },
                ));
                lines.push(CardRow::kv(
                    "Supervision",
                    "Type=forking · 1s → 64s (×2 backoff)",
                ));
                lines.push(CardRow::Text(String::new()));
                lines.push(CardRow::section("Configured Targets"));
                for e in &ts.entries {
                    let target = host_label_for(app, &e.target, mask);
                    lines.push(CardRow::kv(
                        &target,
                        &format!(
                            "{} ({}) · Host tunnel-{} · boot {}",
                            tunnel_state_label(&e.service_state),
                            e.service_state,
                            target,
                            if e.enabled { "enabled" } else { "disabled" }
                        ),
                    ));
                }
            }
        }
        Control::Alma => {
            if let Some(a) = &net.alma {
                lines.push(CardRow::Dim(
                    "Sandboxed mobile relay bridging your iPhone Alma client to local Herdr panes."
                        .into(),
                ));
                lines.push(CardRow::kv(
                    "Service",
                    &format!(
                        "{} ({} · {} · {} · boot {})",
                        crate::alma::ALMA_UNIT,
                        a.role,
                        a.state,
                        a.service_state,
                        if a.enabled { "enabled" } else { "disabled" }
                    ),
                ));
                if let Some(linger) = &a.linger {
                    lines.push(CardRow::kv("Boot Linger", linger));
                }
                lines.push(CardRow::kv(
                    "Sandbox",
                    if a.sandbox_present {
                        "Bubblewrap isolated · remote tool approval denied"
                    } else {
                        "missing (reinstall the matching dotfiles release, e.g. mise install)"
                    },
                ));
                lines.push(CardRow::kv(
                    "Binary",
                    if a.binary_present {
                        "~/.local/opt/dotfiles/alma-server/current/bin/alma-server"
                    } else {
                        "missing (run `dotfiles fetch sync`)"
                    },
                ));
                lines.push(CardRow::kv(
                    "Local Health",
                    &if mask {
                        "masked".into()
                    } else {
                        format!(
                            "http://127.0.0.1:{}/api/health ({})",
                            a.port,
                            if a.health_ok {
                                "healthy"
                            } else if a.local_listening {
                                "listening"
                            } else {
                                "stopped"
                            }
                        )
                    },
                ));
                lines.push(CardRow::kv(
                    "Herdr Socket",
                    if a.herdr_socket_present {
                        "~/.config/herdr/herdr.sock (bridge ready)"
                    } else {
                        "absent (start herdr to bridge panes)"
                    },
                ));
                lines.push(CardRow::kv(
                    "Relay Endpoint",
                    &a.relay_url
                        .as_deref()
                        .map(|u| private(u, mask))
                        .unwrap_or_else(|| {
                            "unconfigured (press e to set custom relay URL)".to_string()
                        }),
                ));
                if let Some(note) = &a.detail {
                    lines.push(CardRow::Warn(if mask {
                        "details hidden".into()
                    } else {
                        note.clone()
                    }));
                }

                lines.push(CardRow::Text(String::new()));
                lines.push(CardRow::section("Service Providers (Fleet)"));
                if a.providers.is_empty() {
                    lines.push(CardRow::kv(
                        &host_label_for(app, machine, mask),
                        &format!("{} · {} · local", a.role, a.state),
                    ));
                } else {
                    for prov in &a.providers {
                        let source = if prov.is_local {
                            "local"
                        } else if prov.state == "unknown" {
                            "no active ssh mux"
                        } else {
                            "via ssh mux"
                        };
                        let sock = if prov.herdr_socket_present {
                            " · herdr.sock"
                        } else {
                            ""
                        };
                        lines.push(CardRow::kv(
                            &format!("{} ({})", host_label_for(app, &prov.machine, mask), prov.role),
                            &format!("{}{sock} · {source}", prov.state),
                        ));
                    }
                }

                lines.push(CardRow::Text(String::new()));
                lines.push(CardRow::section("Paired & Connected Clients"));
                if a.clients.is_empty() {
                    let msg = if a.paired == Some(true) {
                        "  paired on relay · no mobile client details yet"
                    } else {
                        "  none paired — run `dotfiles network alma pair`"
                    };
                    lines.push(CardRow::Text(msg.into()));
                } else {
                    for (idx, dev) in a.clients.iter().enumerate() {
                        let disp_name = mask_client_device_name(&dev.name, idx, mask);
                        let st_lbl = if dev.connected {
                            "connected"
                        } else {
                            "paired (idle)"
                        };
                        let mut meta = vec![st_lbl.to_string(), dev.platform.clone()];
                        if let Some(tr) = &dev.transport {
                            meta.push(format!("via {}", private(tr, mask)));
                        }
                        if let Some(h) = &dev.host {
                            let h = if mask && !a.providers.iter().any(|pr| pr.machine == *h) {
                                "***".into()
                            } else {
                                host_label_for(app, h, mask)
                            };
                            meta.push(format!("on {h}"));
                        }
                        lines.push(CardRow::kv(&disp_name, &meta.join(" · ")));
                    }
                }

                let paused_note = if !a.binary_present {
                    Some("alma-server not synced — run `dotfiles fetch sync`".to_string())
                } else if !a.active {
                    Some(format!("{} stopped — press Space to start", crate::alma::ALMA_DISPLAY_NAME))
                } else if a.relay_url.is_none() {
                    Some(
                        "No relay URL set — press e to configure Cloudflare Workers URL"
                            .to_string(),
                    )
                } else {
                    None
                };
                card.latency_key = Some("alma-relay".into());
                card.latency_title = Some("Relay TCP RTT (:443)".into());
                card.latency_paused_msg = paused_note;
                card.latency_warn_ms = Some(WAN_WARN_RTT_MS);
                card.rtt_ms = a.rtt_ms;
            }
        }
    };
    card
}

fn local_vpns(app: &App) -> &[VpnEntry] {
    app.snapshot.network.vpn.as_ref().map_or(&[], |v| &v.entries)
}

// Prefer the declared campus endpoint. A route class alone cannot distinguish
// two active profiles, so never infer ownership from their ordering.
fn peer_vpn<'a>(app: &'a App, peer: &PeerStatus) -> Option<&'a VpnEntry> {
    let entries = local_vpns(app);
    if let [entry] = entries {
        return Some(entry);
    }
    let matches: Vec<_> = entries.iter().filter(|e| {
        app.snapshot.data.as_ref().and_then(|d| d.vpns.get(&e.id))
            .is_some_and(|v| v.campus_ssh_host == peer.name)
    }).collect();
    if let [entry] = matches.as_slice() {
        return Some(entry);
    }
    if !matches.is_empty() {
        let mut active = matches.into_iter().filter(|e| e.state == "on");
        let entry = active.next()?;
        return active.next().is_none().then_some(entry);
    }
    let mut active = entries.iter().filter(|e| e.state == "on");
    let entry = active.next()?;
    active.next().is_none().then_some(entry)
}

pub(super) fn peer_route(app: &App, peer: &PeerStatus, mask: bool) -> String {
    match peer.route_class {
        RouteClass::Wg if mask => "wireguard".into(),
        RouteClass::CampusVpn if mask => "vpn".into(),
        RouteClass::CampusVpn => peer_vpn(app, peer)
            .filter(|e| !e.id.is_empty())
            .map_or_else(|| "vpn".into(), |e| format!("{} vpn", e.id.to_lowercase())),
        route => crate::network::semantic_route_label(&app.snapshot.network, route),
    }
}

pub fn route_card(app: &App, peer: &PeerStatus) -> Option<String> {
    match peer.route_class {
        RouteClass::Mesh | RouteClass::MeshDirect | RouteClass::MeshRelay => Some("mesh".into()),
        RouteClass::Wg => Some("wg".into()),
        RouteClass::CampusVpn => peer_vpn(app, peer).map(|e| vpn_card_id(local_vpns(app), &e.id)),
        RouteClass::SshTunnel => Some("tunnel".into()),
        _ => None,
    }
}

pub fn egress(app: &App) -> String {
    let n = &app.snapshot.network;
    if let Some(m) = n.mesh.as_ref().filter(|m| m.active()) {
        let ip = m
            .local
            .as_ref()
            .map(|l| private(&l.ipv4.to_string(), app.mask_ips))
            .unwrap_or_else(|| "active".into());
        return format!("mesh0 {ip}");
    }
    if let Some(w) = n.wg.as_ref().filter(|w| w.active) {
        let ip = w
            .address
            .as_deref()
            .map(|a| private(a, app.mask_ips))
            .unwrap_or_else(|| "active".into());
        return format!("{} · wg0 {ip}", w.role.as_deref().unwrap_or("host"));
    }
    let iface = n.underlay.default_iface.as_deref().unwrap_or("–");
    let ip = n
        .underlay
        .interfaces
        .iter()
        .find(|i| i.name == iface)
        .and_then(|i| i.ipv4.as_deref())
        .map(|addr| private(addr, app.mask_ips))
        .unwrap_or_default();
    format!("{iface} {ip}")
}

pub(super) fn mesh_fleet(app: &App, hosts: &[crate::model::ResolvedTarget]) -> bool {
    app.snapshot.network.mesh.is_some()
        || (app
            .snapshot
            .data
            .as_ref()
            .is_some_and(|d| !d.host.trim().is_empty())
            && hosts.iter().any(|s| s.mesh()))
}

fn sensitive_address(name: &str) -> bool {
    name.parse::<std::net::IpAddr>().is_ok() || name.contains(['@', ':', '/', '[', ']'])
}

fn numbered(label: &'static str, idx: usize, count: usize) -> Cow<'static, str> {
    if count == 1 {
        label.into()
    } else {
        format!("{label} {}", idx + 1).into()
    }
}

fn private_host<'a>(snapshot: &crate::model::FullSnapshot, name: &'a str) -> Cow<'a, str> {
    if sensitive_address(name) {
        return "***".into();
    }
    let data = snapshot.data.as_ref();
    let mut relays = Vec::new();
    let configured = data.into_iter().flat_map(|d| d.network.mesh.relays.iter().map(String::as_str));
    let mut bundle_relays: Vec<&str> = data.into_iter().flat_map(|d| {
        d.hosts.keys().filter(|id| d.resolve_host(id).is_ok_and(|s| s.mesh_relay())).map(String::as_str)
    }).collect();
    bundle_relays.sort_by_key(|id| (data.map_or(usize::MAX, |d| d.network.order_index(id)), *id));
    let mut live: Vec<_> = snapshot.network.mesh.iter()
        .flat_map(|m| m.relays.iter().map(|r| r.name.as_str())
            .chain(m.peers.iter().filter_map(|p| p.relay.as_deref())))
        .collect();
    live.sort_by_key(|id| id.to_ascii_lowercase());
    for id in configured.chain(bundle_relays).chain(live) {
        if !id.trim().is_empty() && !sensitive_address(id)
            && !relays.iter().any(|r: &&str| r.eq_ignore_ascii_case(id))
        {
            relays.push(id);
        }
    }
    if let Some(idx) = relays.iter().position(|r| r.eq_ignore_ascii_case(name)) {
        return numbered("Edge Relay", idx, relays.len());
    }
    if let Some(data) = data {
        let mut public: Vec<_> = data.hosts.iter()
            .filter(|(id, spec)| spec.trust.unwrap_or_default() == crate::model::Trust::Public
                && !relays.iter().any(|r| r.eq_ignore_ascii_case(id)))
            .map(|(id, _)| id)
            .collect();
        public.sort_by_key(|id| (data.network.order_index(id), *id));
        if let Some(idx) = public.iter().position(|id| id.eq_ignore_ascii_case(name)) {
            return numbered("Cloud VPS", idx, public.len());
        }
    }
    name.into()
}

pub fn mask_host(app: &App, name: &str) -> bool {
    app.mask_ips && private_host(&app.snapshot, name) != name
}

pub fn host_label<'a>(app: &App, name: &'a str) -> Cow<'a, str> {
    host_label_for(app, name, app.mask_ips)
}

pub fn host_label_for<'a>(app: &App, name: &'a str, mask: bool) -> Cow<'a, str> {
    if mask { private_host(&app.snapshot, name) } else { name.into() }
}

pub(super) fn vpn_disconnect_toasts(display: &str, masked: &str) -> [Toast; 3] {
    [
        Toast::private(format!("Disconnecting {display}..."), format!("Disconnecting {masked}...")),
        Toast::private(format!("{display}: OFF"), format!("{masked}: OFF")),
        Toast::private(format!("Failed to disconnect {display}"), format!("Failed to disconnect {masked}")),
    ]
}

pub(super) fn wg_failure(name: &str, action: &str, err: &anyhow::Error) -> Toast {
    Toast::private(
        format!("Failed to {action} {name}: {err:#}"),
        format!("Failed to {action} WireGuard."),
    )
}

pub(super) fn tunnel_toast(app: &App, targets: &[String], verb: &str) -> Toast {
    let message = |mask| {
        let names = targets.iter().map(|t| host_label_for(app, t, mask)).collect::<Vec<_>>();
        format!("{verb} reverse SSH tunnel(s): {}", names.join(", "))
    };
    Toast::private(message(false), message(true))
}

pub(super) fn topology(app: &App) -> Vec<TopologyContribution> {
    use super::topology::{
        EdgeState, NodeState, Rank, TopologyContribution::*, TopologyEdge, TopologyNode, node_rank,
    };
    let net = &app.snapshot.network;
    let data = app.snapshot.data.as_ref();
    let hub = data
        .and_then(|d| d.wireguard.hub.as_deref())
        .or_else(|| net.wg_topology.as_ref().map(|w| w.hub.as_str()));
    let mut parts = vec![];
    let mut providers = std::collections::BTreeSet::new();
    let mut link = |from: &str, to: &str, id: &str, label: &str, state: EdgeState| {
        parts.push(Edge(TopologyEdge {
            from: from.into(),
            to: to.into(),
            card: Some(id.into()),
            label: label.into(),
            state,
        }));
    };
    let wg_state = net.wg.as_ref().map_or(EdgeState::Off, |w| {
        if w.state == "warn" {
            EdgeState::Warn
        } else if w.active {
            EdgeState::Active
        } else {
            EdgeState::Off
        }
    });
    let resolved_hosts: Vec<_> = data
        .map(crate::model::ChezmoiData::resolved_hosts)
        .unwrap_or_default();
    let mesh = net.mesh.as_ref();
    let mesh_state = match mesh {
        Some(m) if m.degraded() => EdgeState::Warn,
        Some(m) if m.active() => EdgeState::Active,
        _ => EdgeState::Off,
    };
    let mesh_fleet = mesh_fleet(app, &resolved_hosts);
    let active_mesh = mesh.filter(|m| m.active());
    let live_relays = active_mesh.map(|m| m.relays.as_slice()).unwrap_or_default();
    let relay = live_relays.first();
    let relays = data.map(|d| d.network.mesh.relays.as_slice()).unwrap_or_default();
    if mesh_fleet {
        let ingress: Vec<_> = if relays.is_empty() {
            vec!["@mesh"]
        } else {
            relays.iter().map(String::as_str).collect()
        };
        // Proxy wins a same-state tie when the SSH target also runs a relay.
        if let Some(data) = data {
            for (anchor, targets) in &data.network.mesh.proxies {
                for target in targets {
                    let active = active_mesh.is_some() && net.peers.iter().any(|p| {
                        p.name == *target && p.via_mesh() && p.probe_ip.is_some()
                            && p.proxy_anchor.as_ref().is_some_and(|id| id.eq_ignore_ascii_case(anchor))
                    });
                    link(anchor, target, "mesh", "mesh proxy", if active { EdgeState::Active } else { EdgeState::Off });
                }
            }
        }
        for &from in &ingress {
            let matched = live_relays.iter().find(|r| {
                from == "@mesh" || (ingress.len() == 1 && live_relays.len() == 1)
                    || r.name.eq_ignore_ascii_case(from)
            });
            let via = |hop: Option<&str>| {
                matched.is_some_and(|r| hop.map_or(live_relays.len() == 1, |name| {
                    if from == "@mesh" {
                        live_relays.iter().any(|lr| !lr.name.is_empty() && name.eq_ignore_ascii_case(&lr.name))
                    } else {
                        (!r.name.is_empty() && name.eq_ignore_ascii_case(&r.name))
                            || name.eq_ignore_ascii_case(from)
                    }
                }))
            };
            let relay_spec = resolved_hosts.iter().find(|s| s.name == from);
            let left = from == "@mesh" || node_rank(from, relay_spec, data, &net.machine) == Rank::Ingress;
            for spec in resolved_hosts.iter().filter(|s| s.mesh()) {
                let host = &spec.name;
                let involves = |name: &str| host == &net.machine || name.eq_ignore_ascii_case(host);
                let active = active_mesh.is_some_and(|m| {
                    m.peers.iter().any(|p| {
                        RouteClass::from_mesh(p) == RouteClass::MeshRelay && involves(&p.hostname)
                            && via(p.relay.as_deref())
                    }) || net.peers.iter().any(|p| {
                        let anchor = p.proxy_anchor.as_ref().unwrap_or(&p.name);
                        if p.route_class != RouteClass::MeshRelay || !involves(anchor) {
                            return false;
                        }
                        let ip = p.probe_ip.as_deref().and_then(|s| s.parse().ok());
                        let route = m.peers.iter().find(|r| r.hostname.eq_ignore_ascii_case(anchor) || Some(r.ipv4) == ip)
                            .or_else(|| m.proxy_anchor(ip?));
                        via(route.and_then(|r| r.relay.as_deref()))
                    })
                });
                let state = if active {
                    EdgeState::Active
                } else if matched.is_some() {
                    EdgeState::Info
                } else {
                    EdgeState::Off
                };
                let (src, dst) = if left { (from, host.as_str()) } else { (host.as_str(), from) };
                link(src, dst, "mesh", "mesh relay", state);
            }
        }
    }
    for spec in &resolved_hosts {
        let name = spec.name.as_str();
        if spec.alma() {
            providers.insert(name);
        }
        if spec.wg && let Some(hub) = hub {
            link(name, hub, "wg", &net.wg_name().to_lowercase(), wg_state);
        }
    }
    if let Some(data) = data {
        for (id, vpn) in &data.vpns {
            for client in &vpn.clients {
                let state = net.vpn.as_ref()
                    .filter(|_| client == &net.machine)
                    .and_then(|v| v.entries.iter().find(|e| e.id == *id))
                    .map_or(EdgeState::Off, |e| match e.state.as_str() {
                        "on" if e.transport.as_deref() == Some("tls") => EdgeState::Warn,
                        "on" => EdgeState::Active,
                        "standby" => EdgeState::Info,
                        "stalled" | "needs-auth" => EdgeState::Warn,
                        _ => EdgeState::Off,
                    });
                link(client, &vpn.campus_ssh_host, &vpn_card_id(local_vpns(app), id), &format!("{id} vpn"), state);
            }
        }
        for (name, targets) in &data.network.tunnels {
            for target in targets {
                let active = (name == &net.machine && net.tunnel.as_ref()
                    .is_some_and(|t| t.entries.iter().any(|e| e.target == *target && e.active)))
                    || net.peers.iter().any(|p| p.name == *name && p.route_class == RouteClass::SshTunnel
                        && p.proxy_jump.as_deref() == Some(target));
                link(name, target, "tunnel", "ssh tunnel", if active { EdgeState::Active } else { EdgeState::Off });
            }
        }
    }
    if providers.is_empty()
        && let Some(a) = &net.alma
    {
        providers.insert(net.machine.as_str());
        providers.extend(a.providers.iter().map(|pr| pr.machine.as_str()));
    }
    if !providers.is_empty() {
        let a = net.alma.as_ref();
        let mut state = NodeState::Offline;
        let mut route = "alma relay".to_string();
        for name in providers {
            let provider = a.and_then(|a| a.providers.iter().find(|pr| pr.machine == name));
            let status = if name == net.machine {
                a.map(|a| a.state.as_str())
            } else {
                provider.map(|pr| pr.state.as_str())
            };
            let edge = match status {
                Some("on") => {
                    state = NodeState::Live;
                    if name != net.machine && !a.is_some_and(|a| a.state == "on") {
                        route = format!("alma via {name} · alma relay");
                    }
                    EdgeState::Active
                }
                Some("standby") => EdgeState::Info,
                Some("unpaired" | "degraded" | "starting") => {
                    if state != NodeState::Live {
                        state = NodeState::Warn;
                    }
                    EdgeState::Warn
                }
                _ => EdgeState::Off,
            };
            link("@alma", name, "alma", "alma relay", edge);
        }
        let count = a.map_or(0, |a| a.clients.iter().filter(|c| c.connected).count());
        let label = if count > 1 {
            format!("iPhone +{} · Alma", count - 1)
        } else {
            "iPhone · Alma".into()
        };
        parts.push(Node(TopologyNode {
            id: "@alma".into(),
            label,
            state,
            rtt: a.and_then(|a| a.rtt_ms),
            card: Some("alma".into()),
            route,
        }));
    }
    if mesh_fleet && relays.is_empty() {
        let label = relay
            .filter(|r| !r.name.is_empty())
            .map_or("Mesh Relay", |r| &r.name);
        parts.push(Node(TopologyNode {
            id: "@mesh".into(),
            label: label.into(),
            state: match mesh_state {
                EdgeState::Active if relay.is_some() => NodeState::Live,
                EdgeState::Active | EdgeState::Warn => NodeState::Warn,
                _ => NodeState::Offline,
            },
            rtt: relay.and_then(|r| r.rtt_ms),
            card: Some("mesh".into()),
            route: if relay.is_some() {
                "mesh relay"
            } else {
                "mesh"
            }
            .into(),
        }));
    }
    parts
}
pub fn connections(app: &App) -> Vec<ControlCard> {
    let n = &app.snapshot.network;
    let mut cards = Vec::new();
    let mut add = |kind, idx| {
        let mut card = connection(app, kind, idx, false);
        card.masked = Some(connection(app, kind, idx, true).content);
        cards.push(card);
    };
    if let Some(vs) = &n.vpn {
        for (idx, _) in vs.entries.iter().enumerate() {
            add(Control::Vpn, idx);
        }
    }
    for (present, kind) in [
        (n.mesh.is_some(), Control::Mesh),
        (n.wg.is_some(), Control::Wg),
        (n.tunnel.is_some(), Control::Tunnel),
        (n.alma.is_some(), Control::Alma),
    ] {
        if present {
            add(kind, 0);
        }
    }
    cards
}

impl App {
    pub fn apply_probe_update(&mut self, upd: ProbeUpdate) {
        self.last_probe_at = Some(Instant::now());
        let net = &mut self.snapshot.network;
        let previous = if let Some(peers) = upd.peers {
            std::mem::replace(&mut net.peers, peers)
        } else {
            let previous = net.peers.clone();
            if let Some(mesh) = &upd.mesh {
                for peer in &mut net.peers {
                    peer.invalidate_mesh_route(mesh);
                }
            }
            previous
        };
        if net.mesh.is_some() && upd.mesh.is_some() {
            net.mesh = upd.mesh;
        }
        if let Some(active) = upd.wg_active
            && let Some(wg) = &mut net.wg
        {
            wg.active = active;
        }
        self.reset_peer_latency(&previous);
        let net = &mut self.snapshot.network;
        for (key, rtt) in upd.rtts {
            if key == "alma-relay" {
                if let Some(a) = &mut net.alma {
                    a.rtt_ms = rtt;
                }
            } else if key != MESH_RELAY_KEY && let Some(i) = net.peers.iter().position(|p| p.name == key) {
                if net.peers[i].unrouted(net) {
                    continue;
                }
                net.peers[i].rtt_ms = rtt;
            }
            self.latency_history.entry(key).or_default().push(rtt);
        }
        for peer in &mut net.peers {
            if let Some(mux) = upd.mux_states.get(&peer.name) {
                peer.mux_state = mux.clone();
            }
            if let Some(pids) = upd.mosh_by_peer.get(&peer.name) {
                peer.mosh_pids = pids.clone();
            }
        }
        if let Some(vpn) = upd.vpn {
            for entry in &vpn.entries {
                if entry.rtt_ms.is_some() || entry.state == "stalled" {
                    let rtt = entry.rtt_ms.filter(|_| entry.state != "stalled");
                    self.latency_history.entry(format!("@vpn:{}", entry.id))
                        .or_default().push(rtt.map(|ms| ms as f64));
                }
            }
            net.vpn = Some(vpn);
        }
        if let Some(mut live_alma) = upd.alma {
            if live_alma.rtt_ms.is_none()
                && live_alma.active
                && let Some(prev) = &net.alma
            {
                live_alma.rtt_ms = prev.rtt_ms;
            }
            if !live_alma.active {
                live_alma.rtt_ms = None;
            }
            net.alma = Some(live_alma);
        }
        self.refresh_connections();
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum PeerVisualState {
    Live,
    Warn,
    Unrouted,
    Unreachable,
    Pending,
}

pub fn classify_peer_visual(app: &App, peer: &PeerStatus) -> (PeerVisualState, Option<f64>) {
    let net = &app.snapshot.network;
    if peer.unrouted(net) {
        return (PeerVisualState::Unrouted, None);
    }
    let latest = app
        .latency_history
        .get(&peer.name)
        .and_then(|s| s.stats().latest_ms)
        .or(peer.rtt_ms);
    if let Some(ms) = latest {
        let st = if ms >= warn_rtt_threshold_ms(peer.route_class) {
            PeerVisualState::Warn
        } else {
            PeerVisualState::Live
        };
        return (st, Some(ms));
    }
    if peer.route_class == RouteClass::SshTunnel {
        let campus_up = net.underlay.mode != "off-campus" && net.underlay.mode != "offline";
        return (
            if campus_up {
                PeerVisualState::Live
            } else {
                PeerVisualState::Unrouted
            },
            None,
        );
    }
    let has_samples = app
        .latency_history
        .get(&peer.name)
        .is_some_and(|s| !s.samples.is_empty());
    if has_samples {
        (PeerVisualState::Unreachable, None)
    } else {
        (PeerVisualState::Pending, None)
    }
}

pub fn machine_tags(s: &crate::model::ResolvedTarget, meta: &mut Vec<String>) {
    if s.mesh() {
        meta.push("mesh".into());
    }
    if s.wg {
        meta.push("wg".to_string());
    }
    if s.alma() {
        meta.push("alma".to_string());
    }

}
pub fn sandbox(app: &App) -> Option<(bool, String, Vec<CardRow>)> {
    let a = app.snapshot.network.alma.as_ref()?;
    let mut lines = vec![];
    lines.push(CardRow::Text(String::new()));
    lines.push(CardRow::section("Alma Mobile Relay Sandbox"));
    lines.push(CardRow::kv(
        "bwrap Wrapper",
        if a.sandbox_present {
            "dotfiles alma-sandbox (engine runtime) (ok)"
        } else {
            "missing (reinstall the matching dotfiles release, e.g. mise install)"
        },
    ));
    lines.push(CardRow::kv(
        "Service",
        &format!("{} ({} · {})", a.state, a.role, a.service_state),
    ));
    Some((
        a.sandbox_present,
        format!(
            "alma {}",
            if a.sandbox_present {
                "bwrap"
            } else {
                "missing"
            }
        ),
        lines,
    ))
}
pub fn process_status(app: &App) -> CardRow {
    CardRow::kv(
        "Alma Process",
        if app.snapshot.report.checks.reconcile.alma_running_stale {
            "stale binary"
        } else {
            "current / inactive"
        },
    )
}
pub fn service(app: &App, machine: &str, local: bool) -> Option<CardRow> {
    let a = app.snapshot.network.alma.as_ref()?;
    let (role, state, live) = if local {
        (
            &a.role,
            &a.state,
            a.clients
                .iter()
                .filter(|c| c.connected && c.host.as_deref().unwrap_or(machine) == machine)
                .count(),
        )
    } else {
        let pr = a.providers.iter().find(|pr| pr.machine == machine)?;
        (
            &pr.role,
            &pr.state,
            pr.clients.iter().filter(|c| c.connected).count(),
        )
    };
    let mut value = format!("{role} · {state}");
    if live > 0 {
        value.push_str(&format!(" · {live} client(s) connected"));
    }
    Some(CardRow::kv("Alma Service", &value))
}
pub fn peer_rows(peer: &PeerStatus, mask: bool) -> Vec<CardRow> {
    let mut rows = vec![CardRow::kv(
        "Active Route",
        &private(&peer.route_detail, mask),
    )];
    if let Some(ip) = &peer.mesh_address {
        rows.push(CardRow::kv("Mesh Address", &private(ip, mask)));
    }
    if let Some(ip) = &peer.wg_address {
        rows.push(CardRow::kv("WG Address", &private(ip, mask)));
    }
    if let Some(jump) = &peer.proxy_jump {
        rows.push(CardRow::kv("ProxyJump", &private(jump, mask)));
    }
    rows
}
