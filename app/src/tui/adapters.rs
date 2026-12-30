//! Pure report adapters; command handlers are isolated in actions.
mod actions;
use super::{app::App, cards::*, topology::TopologyContribution};
use crate::{
    host,
    network::{
        CAMPUS_WARN_RTT_MS, MESH_RELAY_KEY, PeerStatus, ProbeUpdate, WAN_WARN_RTT_MS, format_ms,
        mask_client_device_name, mask_sensitive_addr, tunnel_is_running_or_retrying,
        tunnel_state_label, warn_rtt_threshold_ms,
    },
};
pub use actions::{dispatch, dispatch_provider};
use serde::{Deserialize, Serialize};
use std::time::Instant;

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
            title: title.into(),
            state,
            state_label: label.into(),
            heading: String::new(),
            content: Presentation {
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

/// The CLI deliberately exposes overlay IPs. The dashboard's privacy switch
/// must also mask these, opaque hostnames, IPv6 and unstructured route text.
pub fn private(value: &str, mask: bool) -> String {
    if !mask {
        return value.into();
    }
    if let Some((scheme, rest)) = value.split_once("://") {
        let host = rest.split(['/', '?', '#']).next().unwrap_or_default();
        let suffix = if host.len() == rest.len() { "" } else { "/*" };
        let domain = host.split(':').next().unwrap_or_default();
        let tld = domain
            .rsplit_once('.')
            .map(|(_, t)| t)
            .filter(|t| !t.is_empty() && t.chars().all(|c| c.is_ascii_alphabetic()));
        return match tld {
            Some(t) => format!("{scheme}://***.{t}{suffix}"),
            None => format!("{scheme}://***{suffix}"),
        };
    }
    let masked = mask_sensitive_addr(value, true);
    if masked == value || value.contains(' ') || value.matches(':').count() > 2 {
        "***".into()
    } else {
        masked
    }
}

pub fn hardware(h: &host::HostReport) -> Vec<ControlCard> {
    h.providers
        .iter()
        .map(crate::hardware_providers::ProviderRecord::to_control_card)
        .collect()
}

fn connection(app: &App, kind: Control, mask: bool) -> ControlCard {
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
            let first = v.entries.first();
            let title_name = first
                .map(|e| e.name.as_str())
                .filter(|s| !s.is_empty())
                .unwrap_or("Campus SSL VPN")
                .to_string();
            let st = first.map(|e| e.state.as_str()).unwrap_or("off");
            let tr = first.and_then(|e| e.transport.as_deref());
            let rtt = first.and_then(|e| e.rtt_ms);
            let (state, lbl, sub) = if !v.openconnect_plugin {
                (
                    State::Warn,
                    "missing".to_string(),
                    "ssl vpn · plugin unavailable".to_string(),
                )
            } else {
                match st {
                    "on" => {
                        let degraded = tr == Some("tls");
                        let rtt_lbl = rtt
                            .map(|ms| format!("{ms}ms"))
                            .unwrap_or_else(|| "on".to_string());
                        let sub_txt = if degraded {
                            "ssl vpn · connected · tls".to_string()
                        } else {
                            "ssl vpn · connected".to_string()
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
                        "ssl vpn · on campus lan".to_string(),
                    ),
                    "connecting" | "needs-auth" | "stalled" => {
                        (State::Warn, st.to_string(), "ssl vpn".to_string())
                    }
                    _ => (State::Muted, String::new(), "ssl vpn".to_string()),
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
            (
                state,
                m.state.clone(),
                "EasyTier Mesh".into(),
                format!("mesh0 · {} peers", m.peers.len()),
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
            (state, lbl, net.wg_name().to_string(), sub)
        }
        Control::Tunnel => {
            let t = net.tunnel.as_ref().expect("tunnel present");
            let all_active = !t.entries.is_empty() && t.entries.iter().all(|e| e.active);
            let any_running = t
                .entries
                .iter()
                .any(|e| tunnel_is_running_or_retrying(&e.service_state));
            let (state, lbl) = if !t.template_present {
                (State::Warn, "missing")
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
                "reverse tunnel".to_string()
            } else {
                format!("reverse · {targets}")
            };
            (state, lbl.to_string(), "SSH Tunnel".to_string(), sub)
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
            let badge = |pr: &crate::alma::AlmaProviderSummary| pr.machine.clone();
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
                        None => format!("{host_tag} · herdr bridge"),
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
                        format!("{remote_tag}:on")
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
                        format!("{host_tag} · herdr bridge")
                    },
                ),
                "unpaired" => (
                    State::Warn,
                    "unpaired".to_string(),
                    "run `dotfiles net alma pair`".to_string(),
                ),
                "starting" => (
                    State::Warn,
                    "starting".to_string(),
                    "herdr bridge · starting".to_string(),
                ),
                "degraded" => (
                    State::Warn,
                    "degraded".to_string(),
                    "herdr bridge · check unit".to_string(),
                ),
                "uninstalled" if !remote_active_hosts.is_empty() => {
                    let remote_tag = remote_active_hosts.join("+");
                    if remote_on || live_first.is_some() {
                        (
                            State::On,
                            format!("{remote_tag}:on"),
                            match live_first {
                                Some(name) => format!("local unsynced · {remote_tag} · {name}"),
                                None => format!("local unsynced · {remote_tag} active"),
                            },
                        )
                    } else {
                        (
                            State::Info,
                            format!("{remote_tag}:idle"),
                            format!("local unsynced · {remote_tag} standby"),
                        )
                    }
                }
                "uninstalled" => (
                    State::Muted,
                    "not synced".to_string(),
                    "herdr bridge · run fetch sync".to_string(),
                ),
                _ if !remote_active_hosts.is_empty() => {
                    let remote_tag = remote_active_hosts.join("+");
                    if remote_on || live_first.is_some() {
                        (
                            State::On,
                            format!("{remote_tag}:on"),
                            match live_first {
                                Some(name) => format!("local off · {remote_tag} · {name}"),
                                None => format!("local off · {remote_tag} active"),
                            },
                        )
                    } else {
                        (
                            State::Info,
                            format!("{remote_tag}:idle"),
                            format!("local off · {remote_tag} standby"),
                        )
                    }
                }
                _ => (State::Muted, String::new(), format!("{} · stopped", a.role)),
            };
            (state, lbl, crate::alma::ALMA_DISPLAY_NAME.to_string(), sub)
        }
    };
    let mut card = kind.card(state, &label, &title, subtitle);
    let lines = &mut card.content.rows;
    card.heading = match kind {
        Control::Vpn => {
            let mut vpn_title = "Campus SSL VPN".to_string();
            if let Some(vs) = &net.vpn {
                if vs.entries.len() == 1 && !vs.entries[0].name.is_empty() {
                    vpn_title = vs.entries[0].name.clone();
                }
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
                    vs.browser
                        .as_deref()
                        .unwrap_or("missing (install Google Chrome)"),
                ));
                lines.push(CardRow::Text(String::new()));
                lines.push(CardRow::section("Configured Profiles"));
                for e in &vs.entries {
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
                    lines.push(CardRow::kv(&format!("{} ({})", e.id, e.name), &detail));
                    lines.push(CardRow::kv("  Portal", &private(&e.portal, mask)));
                    if let Some(note) = &e.detail {
                        lines.push(CardRow::Warn(if mask {
                            "details hidden".into()
                        } else {
                            note.clone()
                        }));
                    }
                }
                let vpn_paused = vs
                    .entries
                    .first()
                    .filter(|e| e.state != "on")
                    .map(|e| format!("VPN {} — press Space to connect", e.state));
                card.latency_key = Some("vpn".into());
                card.latency_title = Some("Campus DNS RTT".into());
                card.latency_paused_msg = vpn_paused;
                card.latency_warn_ms = Some(CAMPUS_WARN_RTT_MS);
                card.rtt_ms = vs
                    .entries
                    .first()
                    .and_then(|e| e.rtt_ms)
                    .map(|ms| ms as f64);
                card.interface = Some(("vpn".into(), "Tunnel Interface".into()));
            }
            vpn_title
        }
        Control::Mesh => {
            let m = net.mesh.as_ref().expect("mesh present");
            let rtt = |ms: Option<f64>| ms.map(format_ms).unwrap_or_else(|| "–".into());
            lines.push(CardRow::kv(
                "Service",
                &format!("{} · intent {}", m.state, m.intent_label()),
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
            let ssh = if m.ssh { "active" } else { "fallback" };
            lines.push(CardRow::kv(
                "SSH Drop-In",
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
                    lines.push(CardRow::kv(&private(&relay.name, mask), &rtt(relay.rtt_ms)));
                }
            }
            if !m.peers.is_empty() {
                lines.push(CardRow::section("Peers"));
                for peer in &m.peers {
                    lines.push(CardRow::kv(
                        &private(&peer.hostname, mask),
                        &format!(
                            "{} · {} · {}",
                            peer.route,
                            private(&peer.ipv4.to_string(), mask),
                            rtt(peer.rtt_ms)
                        ),
                    ));
                    for cidr in &peer.proxy_cidrs {
                        lines.push(CardRow::kv("Mapped Proxy", &private(cidr, mask)));
                    }
                }
            }
            card.interface = Some(("mesh".into(), "Mesh Interface".into()));
            card.latency_key = Some(MESH_RELAY_KEY.into());
            card.latency_title = Some("Mesh Relay RTT".into());
            card.latency_warn_ms = Some(CAMPUS_WARN_RTT_MS);
            card.latency_paused_msg = (!m.active()).then(|| "Mesh inactive".into());
            card.rtt_ms = m.relays.first().and_then(|r| r.rtt_ms);
            "EasyTier Mesh".into()
        }
        Control::Wg => {
            if let Some(wg) = &net.wg {
                lines.push(CardRow::kv("Backend", &wg.backend));
                lines.push(CardRow::kv(
                    "State",
                    &format!("{} ({})", wg.state, wg.service_state),
                ));
                lines.push(CardRow::kv(
                    "Role",
                    wg.role.as_deref().unwrap_or("uninitialized"),
                ));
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
                    lines.push(CardRow::kv("Linger", linger));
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
                    .then(|| format!("{} inactive — press Space to enable", net.wg_name()));
                card.rtt_ms = wg.rtt_ms.map(|ms| ms as f64);
                card.latency_key = Some("wg-hub".into());
                card.latency_title = Some("Mesh Hub RTT".into());
                card.latency_paused_msg = paused;
                card.latency_warn_ms = Some(CAMPUS_WARN_RTT_MS);
                card.interface = Some(("wg".into(), "WireGuard Interface".into()));
            }
            net.wg_name().to_string()
        }
        Control::Tunnel => {
            if let Some(ts) = &net.tunnel {
                lines.push(CardRow::kv(
                    "Template",
                    if ts.template_present {
                        "~/.config/systemd/user/ssh-tunnel@.service"
                    } else {
                        "missing (run `dotfiles sync`)"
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
                        target,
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
            "Reverse SSH Tunnel".to_string()
        }
        Control::Alma => {
            if let Some(a) = &net.alma {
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
                    lines.push(CardRow::kv("Linger", linger));
                }
                lines.push(CardRow::kv(
                    "Sandbox",
                    if a.sandbox_present {
                        "bwrap pid+allowlist · ALMA_TOOL_APPROVAL=deny"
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
                        machine,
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
                            &format!("{} ({})", prov.machine, prov.role),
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
                            meta.push(format!("via {tr}"));
                        }
                        if let Some(h) = &dev.host {
                            let h = if mask && !a.providers.iter().any(|pr| pr.machine == *h) {
                                "***"
                            } else {
                                h
                            };
                            meta.push(format!("on {h}"));
                        }
                        lines.push(CardRow::kv(&disp_name, &meta.join(" · ")));
                    }
                }

                let paused_note = if !a.binary_present {
                    Some("alma-server not synced — run `dotfiles fetch sync`".to_string())
                } else if !a.active {
                    Some("Alma Relay stopped — press Space to start".to_string())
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
            "Alma Mobile Relay".to_string()
        }
    };
    card
}

pub fn route_card(peer: &PeerStatus) -> Option<&'static str> {
    match peer.route_kind.as_str() {
        "mesh" | "mesh-direct" | "mesh-relay" => Some("mesh"),
        "wg0" => Some("wg"),
        "vpn0" => Some("vpn"),
        "ssh-tunnel" => Some("tunnel"),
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

fn sensitive_host(app: &App, name: &str) -> bool {
    app.topology.public_mesh_edge(name)
        || app.snapshot.network.mesh.as_ref().is_some_and(|m| {
            m.relays
                .iter()
                .any(|r| !r.name.is_empty() && r.name.eq_ignore_ascii_case(name))
        })
}

pub fn mask_host(app: &App, name: &str) -> bool {
    app.mask_ips && sensitive_host(app, name)
}

pub fn host_label<'a>(app: &App, name: &'a str) -> &'a str {
    host_label_for(app, name, app.mask_ips)
}

pub fn host_label_for<'a>(app: &App, name: &'a str, mask: bool) -> &'a str {
    if mask && sensitive_host(app, name) {
        "Edge Relay"
    } else {
        name
    }
}

pub(super) fn topology(app: &App) -> Vec<TopologyContribution> {
    use super::topology::{
        EdgeState, NodeState, Tier, TopologyContribution::*, TopologyEdge, TopologyNode, infer_tier,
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
    let clusters: Vec<_> = resolved_hosts
        .iter()
        .filter(|s| {
            let target = hub == Some(s.name.as_str())
                || resolved_hosts.iter().any(|p| p.tunnels.contains(&s.name));
            infer_tier(Some(s), false, target) == Tier::Cluster
        })
        .collect();
    let mesh = net.mesh.as_ref();
    let mesh_state = match mesh {
        Some(m) if m.degraded() => EdgeState::Warn,
        Some(m) if m.active() => EdgeState::Active,
        _ => EdgeState::Off,
    };
    let mesh_fleet = mesh_fleet(app, &resolved_hosts);
    let active_mesh = mesh.filter(|m| m.active());
    let relay = active_mesh.and_then(|m| m.relays.first());
    let mesh_label = |kind: &str| match kind {
        "mesh-direct" => "mesh p2p",
        "mesh-relay" => "mesh relay",
        _ => "mesh",
    };
    // A mapped cluster belongs to its advertiser, not to every personal node.
    if let Some(m) = active_mesh {
        for cluster in &clusters {
            let Some(peer) = net
                .peers
                .iter()
                .find(|p| p.name == cluster.name && p.via_mesh() && p.probe_ip.is_some())
            else {
                continue;
            };
            let anchor = peer
                .probe_ip
                .as_ref()
                .and_then(|ip| ip.parse().ok())
                .and_then(|ip| m.proxy_anchor(ip))
                .and_then(|p| {
                    resolved_hosts
                        .iter()
                        .find(|s| s.mesh() && s.name.eq_ignore_ascii_case(&p.hostname))
                });
            let from = anchor.map_or(net.machine.as_str(), |s| s.name.as_str());
            link(
                from,
                &cluster.name,
                "mesh",
                mesh_label(&peer.route_kind),
                mesh_state,
            );
        }
    }
    for spec in &resolved_hosts {
        let name = spec.name.as_str();
        if mesh_fleet && spec.mesh() {
            let local = name == net.machine;
            let live = active_mesh.and_then(|m| {
                m.peers
                    .iter()
                    .find(|p| p.hostname.eq_ignore_ascii_case(name))
            });
            let observed = if local {
                relay.is_some()
            } else {
                live.is_some()
            };
            let state = if mesh_state == EdgeState::Active && !observed {
                EdgeState::Warn
            } else {
                mesh_state
            };
            let label = if local && relay.is_some() {
                "mesh relay"
            } else {
                mesh_label(live.map_or("mesh", |p| p.route))
            };
            link("@mesh", name, "mesh", label, state);
        }
        if spec.alma() {
            providers.insert(name);
        }
        if spec.wg
            && let Some(hub) = hub
        {
            link(name, hub, "wg", &net.wg_name().to_lowercase(), wg_state);
        }
        for id in &spec.vpns {
            let target = data
                .and_then(|d| d.vpns.get(id))
                .map(|v| v.campus_ssh_host.as_str())
                .filter(|host| resolved_hosts.iter().any(|s| s.name == *host))
                .or_else(|| hub.filter(|h| resolved_hosts.iter().any(|s| s.name == *h)))
                .or_else(|| clusters.first().map(|s| s.name.as_str()));
            if let Some(target) = target {
                let state = net
                    .vpn
                    .as_ref()
                    .and_then(|v| v.entries.iter().find(|e| e.id == *id))
                    .map_or(EdgeState::Off, |e| match e.state.as_str() {
                        "on" if e.transport.as_deref() == Some("tls") => EdgeState::Warn,
                        "on" => EdgeState::Active,
                        "standby" => EdgeState::Info,
                        "stalled" | "needs-auth" => EdgeState::Warn,
                        _ => EdgeState::Off,
                    });
                link(name, target, "vpn", &format!("{id} vpn"), state);
            }
        }
        for target in &spec.tunnels {
            let active = net
                .tunnel
                .as_ref()
                .is_some_and(|t| t.entries.iter().any(|e| e.target == *target && e.active))
                || net
                    .peers
                    .iter()
                    .any(|p| p.name == name && p.route_kind == "ssh-tunnel");
            link(
                name,
                target,
                "tunnel",
                "ssh tunnel",
                if active {
                    EdgeState::Active
                } else {
                    EdgeState::Off
                },
            );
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
    if mesh_fleet {
        let label = relay
            .filter(|r| !app.mask_ips && !r.name.is_empty())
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
    [
        (n.vpn.is_some(), Control::Vpn),
        (n.mesh.is_some(), Control::Mesh),
        (n.wg.is_some(), Control::Wg),
        (n.tunnel.is_some(), Control::Tunnel),
        (n.alma.is_some(), Control::Alma),
    ]
    .into_iter()
    .filter(|(present, _)| *present)
    .map(|(_, kind)| {
        let mut card = connection(app, kind, false);
        card.masked = Some(connection(app, kind, true).content);
        card
    })
    .collect()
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
                    peer.refresh_mesh_route(mesh, None);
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
        for (key, rtt) in upd.rtts {
            if self
                .snapshot
                .network
                .peers
                .iter()
                .any(|p| p.name == key && p.unrouted(&self.snapshot.network))
            {
                continue;
            }
            self.latency_history
                .entry(key.clone())
                .or_default()
                .push(rtt);
            if key == MESH_RELAY_KEY {
                continue;
            }
            if key == "alma-relay" {
                if let Some(a) = &mut self.snapshot.network.alma {
                    a.rtt_ms = rtt;
                }
            } else if let Some(peer) = self
                .snapshot
                .network
                .peers
                .iter_mut()
                .find(|p| p.name == key)
            {
                peer.rtt_ms = rtt;
            }
        }
        for peer in &mut self.snapshot.network.peers {
            if let Some(mux) = upd.mux_states.get(&peer.name) {
                peer.mux_state = mux.clone();
            }
            if let Some(pids) = upd.mosh_by_peer.get(&peer.name) {
                peer.mosh_pids = pids.clone();
            }
        }
        if let Some(vs) = &mut self.snapshot.network.vpn
            && let Some(e) = vs.entries.first_mut()
            && let Some(st) = upd.vpn_state
        {
            e.state = st;
            e.transport = upd.vpn_transport;
            e.detail = upd.vpn_detail;
            e.address = upd.vpn_address;
            if let Some(svc) = upd.vpn_service_state {
                e.service_state = svc;
            }
            e.rtt_ms = upd.vpn_rtt_ms;
            if let Some(ms) = upd.vpn_rtt_ms {
                self.latency_history
                    .entry("vpn".to_string())
                    .or_default()
                    .push(Some(ms as f64));
            }
        }
        if let Some(mut live_alma) = upd.alma {
            if live_alma.rtt_ms.is_none()
                && live_alma.active
                && let Some(prev) = &self.snapshot.network.alma
            {
                live_alma.rtt_ms = prev.rtt_ms;
            }
            if !live_alma.active {
                live_alma.rtt_ms = None;
            }
            self.snapshot.network.alma = Some(live_alma);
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
        let st = if ms >= warn_rtt_threshold_ms(peer.is_campus) {
            PeerVisualState::Warn
        } else {
            PeerVisualState::Live
        };
        return (st, Some(ms));
    }
    if peer.route_kind == "ssh-tunnel" {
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
    if !s.vpns.is_empty() {
        meta.push(format!("vpn:{}", s.vpns.join(",")));
    }
    if !s.tunnels.is_empty() {
        meta.push(format!("tunnel:{}", s.tunnels.join(",")));
    }
}
pub fn machine_rows(s: &crate::model::ResolvedTarget) -> Vec<CardRow> {
    let mut lines = vec![];
    if !s.tunnels.is_empty() {
        lines.push(CardRow::kv("Tunnels", &s.tunnels.join(" · ")));
    }
    lines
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
