use crate::tui::theme::parse_hex;
use ratatui::style::Color;

fn is_pua(ch: char) -> bool {
    let cp = ch as u32;
    (0xE000..=0xF8FF).contains(&cp) || (0xF0000..=0x10FFFF).contains(&cp)
}

fn buffer_row(buf: &ratatui::buffer::Buffer, y: u16, w: u16) -> String {
    (0..w).map(|x| buf[(x, y)].symbol()).collect()
}

fn edge_fixture() -> crate::model::FullSnapshot {
    let mut snap = super::tests::easytier_fixture();
    snap.data.as_mut().unwrap().hosts.insert(
        "edge-demo".into(),
        serde_json::from_value(serde_json::json!({
            "trust": "public", "bundles": []
        })).unwrap(),
    );
    snap.data.as_mut().unwrap().network.mesh.relays.push("edge-demo".into());
    snap
}

#[test]
fn herdr_fleet_links_hosts_routes_and_actions_without_sync_or_mux_cleanup() {
    use super::app::{App, NetworkItemKind, PendingAction, Tab, TopologyView};
    use crate::herdr::{SavedHerdrMachine, build_federation_entries};
    use crossterm::event::KeyCode;

    let mut snap = super::tests::mesh_fixture();
    let saved = SavedHerdrMachine {
        id: "ssh:work".into(),
        target: "host-a".into(),
        label: "work 192.0.2.7".into(),
        ..Default::default()
    };
    snap.herdr.dev_selected = true;
    snap.herdr.required_peers.clear();
    snap.herdr.entries = build_federation_entries(
        &[], &["host-a".into(), "mesh-hub".into()], &[saved], &[],
    );
    let mut app = App::new(snap);
    app.set_tab(Tab::Network);
    app.topology_view = TopologyView::Layered;
    app.network_idx = app.network_items.iter().position(NetworkItemKind::is_herdr).unwrap() + 1;
    let text = screen(&mut app).join("\n");
    for token in ["available · discovered", "auto-discovered from SSH config", "Live Route", "vpn0"] {
        assert!(text.contains(token), "{token}: {text}");
    }
    let footer = text.lines().last().unwrap();
    assert!(footer.contains("add") && !footer.contains("sync"), "{footer}");
    app.status_msg = Some("idle".into());
    for key in ['x', 's'] {
        press(&mut app, KeyCode::Char(key));
        assert_eq!(app.status_msg.as_deref(), Some("idle"));
        assert!(app.pending_action.is_none() && !app.refreshing);
    }
    press(&mut app, KeyCode::Char(' '));
    assert!(matches!(app.pending_action.take(), Some(PendingAction::RunCommand { args, .. })
        if args == ["network", "herdr", "add", "mesh-hub", "--label", "mesh-hub"]));

    app.network_idx -= 1;
    press(&mut app, KeyCode::Char('s'));
    assert!(app.pending_action.is_none());
    let entry = &mut app.snapshot.herdr.entries[0];
    entry.probe_error = Some("secret endpoint 192.0.2.8".into());
    entry.probe_status = Some("failure 192.0.2.9".into());
    let raw = screen(&mut app).join("\n");
    assert!(raw.contains("secret endpoint") && raw.contains("work 192.0.2.7"), "{raw}");
    press(&mut app, KeyCode::Char('m'));
    let masked = screen(&mut app).join("\n");
    assert!(masked.contains("Herdr · ***") && masked.contains("unavailable"), "{masked}");
    assert!(!masked.contains("192.0.2.") && !masked.contains("secret endpoint"), "{masked}");
    app.network_idx += 1;
    let masked = screen(&mut app).join("\n");
    assert!(masked.contains("Herdr · ***") && !masked.contains("Herdr · mesh-hub"), "{masked}");

    app.network_idx = app.network_items.iter()
        .position(|i| *i == NetworkItemKind::Peer("host-a".into())).unwrap();
    let text = screen(&mut app).join("\n");
    assert!(text.contains("herdr off") && text.contains("disabled (discovered)"), "{text}");
    assert!(!text.contains("192.0.2."), "{text}");

    // Extra sessions must not bypass the label/status mask in Peer Telemetry.
    let extra = SavedHerdrMachine {
        id: "ssh:private".into(),
        target: "host-a".into(),
        label: "private-session".into(),
        enabled: true,
        ..Default::default()
    };
    app.snapshot.herdr.entries.extend(build_federation_entries(&[], &[], &[extra], &[]));
    app.user_interacted = true;
    app.refresh_connections();
    let text = screen(&mut app).join("\n");
    assert!(text.contains("enabled (manual) · ***"), "{text}");
    assert!(!text.contains("private-session") && !text.contains("192.0.2."), "{text}");
}

#[test]
fn herdr_server_opt_out_and_safety_drift_are_visible_and_masked() {
    use super::app::{App, SafetySection, Tab};
    use crate::model::HerdrDoctorCheck;
    use crossterm::event::KeyCode;

    let mut snap = super::tests::easytier_fixture();
    snap.data.as_mut().unwrap().hosts.get_mut("host-a").unwrap().herdr_server = Some(false);
    snap.report.status = "warn".into();
    let checks = &mut snap.report.checks;
    checks.chezmoi.status = "ok".into();
    checks.system.status = "ok".into();
    checks.reconcile.status = "ok".into();
    checks.agents.status = "ok".into();
    checks.secrets.status = "ok".into();
    checks.shell_git.status = "ok".into();
    checks.herdr = Some(HerdrDoctorCheck {
        status: "warn".into(),
        installed: true,
        local_bin_symlink_ok: true,
        plugin_ok: true,
        declared_count: 1,
        saved_count: 1,
        enabled_count: 0,
        available_count: 2,
        missing_declared: vec!["private-peer".into()],
        issues: vec!["missing private-peer".into()],
    });
    let mut app = App::new(snap);
    app.set_tab(Tab::Machines);
    app.machine_idx = app.machine_names.iter().position(|name| name == "host-a").unwrap();
    let text = screen(&mut app).join("\n");
    assert!(text.lines().any(|l| l.contains("Herdr Server") && l.contains("disabled")), "{text}");

    app.set_tab(Tab::Safety);
    app.safety_idx = SafetySection::ALL.iter().position(|s| *s == SafetySection::Drift).unwrap();
    let text = screen(&mut app).join("\n");
    for token in ["3/4 ok", "herdr warn", "Herdr Remote Terminals & Plugin", "0/1 enabled", "1 missing",
                  "2 ready to add", "missing private-peer"] {
        assert!(text.contains(token), "{token}: {text}");
    }
    press(&mut app, KeyCode::Char('m'));
    assert!(!screen(&mut app).join("\n").contains("private-peer"));
    let check = app.snapshot.report.checks.herdr.as_mut().unwrap();
    check.status = "ok".into();
    check.issues.clear();
    check.missing_declared.clear();
    let text = screen(&mut app).join("\n");
    assert!(text.contains("4/4 ok") && !text.contains("herdr warn"), "{text}");
}

#[test]
fn mesh_privacy_covers_machines_herdr_and_live_tunnel_toasts_without_rpc() {
    use super::{adapters, app::{App, NetworkItemKind, Tab}};
    use crate::herdr::{HerdrFederationEntry, HerdrProbeUpdate};
    use crossterm::event::KeyCode;

    let mut snap = edge_fixture();
    snap.network.mesh = None;
    let network = &mut snap.data.as_mut().unwrap().network;
    network.tunnels.insert("host-b".into(), vec!["100.64.11.1".into(), "EDGE-DEMO".into()]);
    network.herdr.required.insert("host-b".into(), vec!["edge-demo".into()]);
    snap.herdr.dev_selected = true;
    snap.herdr.entries = vec![HerdrFederationEntry {
        key: "saved:ssh:edge-demo".into(),
        name: "edge-demo".into(),
        target: "user@100.64.11.1".into(),
        profile_id: Some("ssh:edge-demo".into()),
        origin: crate::herdr::HerdrOrigin::Required,
        saved: true,
        enabled: true,
        probe_error: Some("edge-demo unreachable at 100.64.10.2".into()),
        ..Default::default()
    }];
    let mut app = App::new(snap);
    let hidden = |app: &mut App| {
        let text = screen(app).join("\n").to_lowercase();
        for token in ["edge-demo", "100.64.10.", "100.64.11.", "user@", "unreachable at"] {
            assert!(!text.contains(token), "{text}");
        }
    };
    app.set_tab(Tab::Machines);
    assert!(screen(&mut app).join("\n").contains("edge-demo"));
    press(&mut app, KeyCode::Char('m'));
    for name in ["host-b", "edge-demo"] {
        app.machine_idx = app.machine_names.iter().position(|n| n == name).unwrap();
        hidden(&mut app);
    }
    app.set_tab(Tab::Network);
    app.network_idx = app.network_items.iter().position(NetworkItemKind::is_herdr).unwrap();
    hidden(&mut app);
    let entry = &mut app.snapshot.herdr.entries[0];
    entry.target = "host-a".into();
    entry.name = "build 100.64.11.1".into();
    hidden(&mut app);
    press(&mut app, KeyCode::Char('m'));
    let raw = screen(&mut app).join("\n");
    assert!(raw.contains("build 100.64.11.1"));
    assert!(raw.contains("unreachable at 100.64.10.2"));
    app.apply_herdr_probe_update(HerdrProbeUpdate {
        error: Some("edge-demo: 100.64.10.2".into()), ..Default::default()
    });
    press(&mut app, KeyCode::Char('m'));
    assert_eq!(app.status_msg.as_deref(), Some("Herdr probe failed."));
    app.snapshot.report.checks.chezmoi.machine = Some("edge-demo".into());
    hidden(&mut app);
    let targets = ["100.64.11.1".into(), "EDGE-DEMO".into()];
    app.show_toast(adapters::tunnel_toast(&app, &targets, "Restarted"));
    hidden(&mut app);
    press(&mut app, KeyCode::Char('m'));
    assert!(app.status_msg.as_deref().unwrap().contains("100.64.11.1, EDGE-DEMO"));
    press(&mut app, KeyCode::Char('m'));
    hidden(&mut app);
    assert!(app.status_msg.as_deref().unwrap().contains("Restarted reverse SSH tunnel"));
}

#[test]
fn wg_errors_follow_live_privacy_toggles() {
    use super::{App, adapters, tests::mesh_fixture};

    let mut app = App::new(mesh_fixture());
    let err = anyhow::anyhow!("invalid topology address 192.0.2.7");
    for action in ["toggle", "restart"] {
        app.mask_ips = true;
        app.show_toast(adapters::wg_failure("private-link", action, &err));
        let masked = format!("Failed to {action} WireGuard.");
        assert_eq!(app.status_msg.as_deref(), Some(masked.as_str()));
        app.toggle_privacy();
        assert!(app.status_msg.as_deref().unwrap().contains("192.0.2.7"));
        app.toggle_privacy();
        assert_eq!(app.status_msg.as_deref(), Some(masked.as_str()));
    }
}

#[test]
fn connection_legacy_json_keeps_flat_fields_and_mask_fallbacks() {
    use super::cards::ControlCard;
    let legacy = serde_json::json!({
        "id": "vpn", "title": "Example", "heading": "Inspector",
        "state": "Off", "state_label": "", "subtitle": "original", "rows": [],
        "masked": {"subtitle": "hidden", "rows": []},
        "actions": [{"key": "Toggle", "label": "toggle", "execution": {"Builtin": "vpn"}}]
    });
    let card: ControlCard = serde_json::from_value(legacy).unwrap();
    assert_eq!(card.title(true), "Example");
    assert_eq!(card.heading(true), "Inspector");
    assert_eq!(card.presentation(true).subtitle, "hidden");
    let json = serde_json::to_value(card).unwrap();
    assert_eq!(json["title"], "Example");
    assert_eq!(json["heading"], "Inspector");
    assert!(json.get("content").is_none());
    assert_eq!(json["actions"][0]["execution"]["Builtin"], "vpn");
}

fn topology_buffer(app: &super::App, view: super::app::TopologyView) -> ratatui::buffer::Buffer {
    let area = ratatui::layout::Rect::new(0, 0, 180, 40);
    assert_eq!(app.topology.view(view, area), view);
    let mut buf = ratatui::buffer::Buffer::empty(area);
    app.topology.draw(&mut buf, area, app, app.active_palette(), view);
    buf
}

fn topology_text(app: &super::App, view: super::app::TopologyView) -> String {
    let buf = topology_buffer(app, view);
    (0..buf.area.height).map(|y| buffer_row(&buf, y, buf.area.width))
        .collect::<Vec<_>>().join("\n")
}

fn two_vpns() -> crate::model::FullSnapshot {
    let mut snap = super::tests::easytier_fixture();
    let data = snap.data.as_mut().unwrap();
    let spec = data.vpns.remove("campus").unwrap();
    let entries = &mut snap.network.vpn.as_mut().unwrap().entries;
    entries.push(entries[0].clone());
    for (i, (id, name)) in [("slotx", "Example X"), ("sloty", "Example Y")].iter().enumerate() {
        let peer = &mut snap.network.peers[i];
        peer.route_class = crate::network::RouteClass::CampusVpn;
        peer.proxy_anchor = None;
        let mut profile = spec.clone();
        profile.campus_ssh_host = peer.name.clone();
        data.vpns.insert(id.to_string(), profile);
        entries[i].id = id.to_string();
        entries[i].name = format!(" {name} ");
        entries[i].rtt_ms = None;
    }
    snap
}

#[test]
fn connection_vpns_dispatch_probe_and_highlight_independently() {
    use super::app::{App, PendingAction, Tab, TopologyView};
    use crossterm::event::KeyCode;
    let mut app = App::new(two_vpns());
    app.set_tab(Tab::Network);
    for (i, (id, name)) in [("slotx", "Example X"), ("sloty", "Example Y")].into_iter().enumerate() {
        app.network_idx = i;
        let card = app.selected_card().unwrap();
        assert_eq!(card.id, format!("vpn:{id}"));
        assert_eq!(card.title(false), name);
        assert_eq!(card.title(true), format!("Institutional VPN {}", i + 1));
        assert_eq!(card.latency_key, Some(format!("@vpn:{id}")));
        assert!(card.interface.is_none());
        let raw = serde_json::to_string(&card.content).unwrap();
        assert!(raw.contains(id) && !raw.contains(if i == 0 { "sloty" } else { "slotx" }));
        for view in [TopologyView::Layered, TopologyView::Local] {
            let buf = topology_buffer(&app, view);
            let token = format!("{id} vpn");
            let selected = (0..buf.area.height).any(|y| {
                let row = buffer_row(&buf, y, buf.area.width);
                row.find(&token).is_some_and(|start| {
                    let x = row[..start].chars().count() as u16;
                    buf[(x, y)].fg == app.active_palette().primary
                        && buf[(x, y)].modifier.contains(ratatui::style::Modifier::BOLD)
                })
            });
            assert!(selected, "{token}: {}", topology_text(&app, view));
        }
        press(&mut app, KeyCode::Char('m'));
        press(&mut app, KeyCode::Enter);
        let Some(PendingAction::RunCommand { args, label, .. }) = app.pending_action.take() else {
            panic!("expected foreground VPN connect");
        };
        assert_eq!(args, ["network", "vpn", "on", id]);
        assert_eq!(label, format!("Connect Institutional VPN {}", i + 1));
        press(&mut app, KeyCode::Char('m'));
    }

    let mut vpn = app.snapshot.network.vpn.clone().unwrap();
    // Idle ("off") probes must not record false packet-loss samples.
    app.apply_probe_update(crate::network::ProbeUpdate {
        vpn: Some(vpn.clone()), ..Default::default()
    });
    assert!(!app.latency_history.contains_key("@vpn:slotx"));
    for (i, entry) in vpn.entries.iter_mut().enumerate() {
        entry.state = "on".into();
        entry.rtt_ms = Some(10 + i as u64);
    }
    app.apply_probe_update(crate::network::ProbeUpdate {
        vpn: Some(vpn.clone()), ..Default::default()
    });
    assert_eq!(app.latency_history["@vpn:slotx"].samples.back(), Some(&Some(10.)));
    assert_eq!(app.latency_history["@vpn:sloty"].samples.back(), Some(&Some(11.)));
    vpn.entries[1].state = "stalled".into();
    vpn.entries[0].transport = Some("tls".into());
    app.apply_probe_update(crate::network::ProbeUpdate {
        vpn: Some(vpn), ..Default::default()
    });
    assert_eq!(app.connection_cards[0].content.subtitle, "openconnect · connected · tls");
    assert_eq!(app.connection_cards[1].state_label, "stalled");
    assert_eq!(app.latency_history["@vpn:sloty"].samples.back(), Some(&None));
    assert!(!app.latency_history.contains_key("vpn"));
}

#[test]
fn connection_privacy_hides_cached_names_routes_profiles_and_badges() {
    use super::app::{App, Tab, TopologyView};
    use crossterm::event::KeyCode;
    let mut snap = two_vpns();
    snap.network.vpn.as_mut().unwrap().browser = Some("/opt/privatebrowser/bin/chrome".into());
    let data = snap.data.as_mut().unwrap();
    data.network.mesh.name = "Example Net".into();
    data.hosts.get_mut("host-b").unwrap().wg = true;
    data.wireguard.hub = Some("host-a".into());
    snap.network.wg = super::tests::mesh_fixture().network.wg;
    snap.network.wg.as_mut().unwrap().active = false;
    snap.network.wg_connection_name = "Example Link".into();
    snap.network.peers[0].route_class = crate::network::RouteClass::Wg;
    let mut app = App::new(snap);
    app.set_tab(Tab::Network);
    let views = [TopologyView::Layered, TopologyView::Local];
    for (i, (raw, masked)) in [
        ("Example X", "Institutional VPN 1"), ("Example Y", "Institutional VPN 2"),
        ("Example Net", "Private Mesh"), ("Example Link", "Legacy Mesh"),
    ].into_iter().enumerate() {
        app.network_idx = i;
        let card = app.selected_card().unwrap();
        for (mask, title) in [(false, raw), (true, masked)] {
            assert_eq!(card.presentation(mask).title, title);
            assert_eq!(card.presentation(mask).heading, title);
        }
    }
    for view in views {
        assert!(topology_text(&app, view).contains("example link"));
    }
    let hidden = |text: &str| {
        for token in ["slotx", "sloty", "example x", "example y", "example net", "example link", "privatebrowser"] {
            assert!(!text.to_lowercase().contains(token), "{token}: {text}");
        }
    };
    press(&mut app, KeyCode::Char('m'));
    assert_eq!(app.selected_card().unwrap().latency_paused_msg.as_deref(),
        Some("WireGuard inactive — press Space to enable"));
    for card in &app.connection_cards {
        hidden(&serde_json::to_string(card.presentation(true)).unwrap());
    }
    for view in views {
        app.topology_view = view;
        let map = topology_text(&app, view);
        hidden(&map);
        assert!(map.contains("wireguard"), "{map}");
        for i in 0..app.network_items.len() {
            app.network_idx = i;
            hidden(&screen(&mut app).join("\n"));
        }
    }
    use super::docs::{MachineDocAvailability, MachineDocPage};
    app.machine_docs.insert("host-b".into(), MachineDocAvailability::Available(vec![MachineDocPage {
        slug: "overview".into(),
        label: "Overview".into(),
        rel_path: "overview.md".into(),
        abs_path: Default::default(),
    }]));
    app.set_tab(Tab::Machines);
    app.machine_idx = app.machine_names.iter().position(|id| id == "host-b").unwrap();
    let masked = screen(&mut app).join("\n");
    hidden(&masked);
    assert!(masked.contains("vpn×2"), "{masked}");
    press(&mut app, KeyCode::Char('m'));
    assert!(screen(&mut app).join("\n").contains("vpn:slotx,sloty"));
}

#[test]
fn connection_public_hosts_keep_distinct_labels_across_views() {
    use super::{adapters, app::{App, NetworkItemKind, Tab, TopologyView}};
    use crossterm::event::KeyCode;
    let mut snap = edge_fixture();
    let hosts = [("edge-demo", "Edge Relay"), ("cloud-b", "Cloud VPS 1"), ("cloud-a", "Cloud VPS 2")];
    let data = snap.data.as_mut().unwrap();
    data.network.order = vec!["cloud-b".into()];
    snap.network.mesh.as_mut().unwrap().relays[0].name = "EDGE-DEMO".into();
    for (id, _) in hosts {
        data.hosts.insert(id.into(), data.hosts["edge-demo"].clone());
        let mut peer = snap.network.peers[0].clone();
        peer.name = id.into();
        peer.alias = id.into();
        peer.route_class = crate::network::RouteClass::WanDirect;
        snap.network.peers.push(peer);
    }
    let mut alma = super::tests::relay_fixture().network.alma.unwrap();
    alma.state = "off".into();
    alma.providers[0].machine = "cloud-b".into();
    alma.providers[0].is_local = false;
    snap.network.alma = Some(alma);
    let mut app = App::new(snap);
    app.set_tab(Tab::Network);
    assert!(topology_text(&app, TopologyView::Local).contains("alma via cloud-b"));
    press(&mut app, KeyCode::Char('m'));
    let check = |text: &str| {
        for (id, label) in hosts {
            assert!(text.contains(label) && !text.to_lowercase().contains(id), "{text}");
        }
    };
    for view in [TopologyView::Layered, TopologyView::Local] {
        check(&topology_text(&app, view));
    }
    for (id, label) in hosts {
        app.set_tab(Tab::Machines);
        app.machine_idx = app.machine_names.iter().position(|n| n == id).unwrap();
        let machines = screen(&mut app).join("\n");
        check(&machines);
        assert!(machines.contains(&format!("Host · {label}")));
        app.set_tab(Tab::Network);
        app.network_idx = app.network_items.iter()
            .position(|k| matches!(k, NetworkItemKind::Peer(n) if n == id)).unwrap();
        let network = screen(&mut app).join("\n");
        check(&network);
        assert!(network.contains(&format!("Peer Telemetry · {label}")), "{network}");
    }
    app.snapshot.data = None;
    let live = &mut app.snapshot.network.mesh.as_mut().unwrap().relays;
    for name in ["extra", "alpha", "ALPHA", "", "tcp://hidden"] {
        live.push(crate::mesh::MeshRelayInfo { name: name.into(), rtt_ms: None });
    }
    assert_eq!(adapters::host_label(&app, "tcp://hidden"), "***");
    assert_eq!(adapters::host_label(&app, "ALPHA"), "Edge Relay 1");
    assert_eq!(adapters::host_label(&app, "edge-demo"), "Edge Relay 2");
    assert_eq!(adapters::host_label(&app, "extra"), "Edge Relay 3");
}

#[test]
fn vpn_profile_and_disconnect_toasts_follow_live_privacy_toggles() {
    use super::{App, Tab, adapters, tests::easytier_fixture};
    use crossterm::event::KeyCode;

    let mut snap = easytier_fixture();
    let name = "Campus (192.0.2.8)";
    snap.network.vpn.as_mut().unwrap().entries[0].name = name.into();
    let mut app = App::new(snap);
    app.set_tab(Tab::Network);
    app.network_idx = app.connection_cards.iter().position(|c| c.id == "vpn").unwrap();
    assert!(screen(&mut app).join("\n").contains(name));
    for toast in adapters::vpn_disconnect_toasts(name, "Institutional VPN") {
        app.show_toast(toast);
        press(&mut app, KeyCode::Char('m'));
        let masked = screen(&mut app).join("\n");
        assert!(masked.contains("Institutional VPN"), "{masked}");
        assert!(!masked.contains("192.0.2.8"), "{masked}");
        press(&mut app, KeyCode::Char('m'));
        assert!(app.status_msg.as_deref().unwrap().contains(name));
    }
}

#[test]
fn multi_relay_mask_covers_hosts_topologies_and_route_only_next_hops() {
    use super::{adapters, app::{App, NetworkItemKind, Tab, TopologyView}};
    use crossterm::event::KeyCode;
    let mut snap = super::tests::easytier_fixture();
    let data = snap.data.as_mut().unwrap();
    let mesh = snap.network.mesh.as_mut().unwrap();
    mesh.relays.clear();
    for (id, trust) in [("edge-a", "public"), ("relay-b", "shared")] {
        data.hosts.insert(id.into(), serde_json::from_value(serde_json::json!({
            "trust": trust, "bundles": ["mesh-relay"]
        })).unwrap());
        data.network.mesh.relays.push(id.into());
        mesh.relays.push(crate::mesh::MeshRelayInfo { name: id.into(), rtt_ms: None });
        let mut peer = snap.network.peers[0].clone();
        peer.name = id.into();
        peer.alias = id.into();
        peer.route_class = crate::network::RouteClass::WanDirect;
        snap.network.peers.push(peer);
    }
    mesh.peers[0].route = "mesh-relay";
    mesh.peers[0].relay = Some("RELAY-B".into());
    let mut app = App::new(snap);
    app.set_tab(Tab::Network);
    let inspector = |app: &App| {
        let card = app.connection_cards.iter().find(|c| c.id == "mesh").unwrap();
        serde_json::to_string(card.presentation(app.mask_ips)).unwrap()
    };
    assert!(inspector(&app).contains("mesh-relay (via RELAY-B)"));
    press(&mut app, KeyCode::Char('m'));
    let check = |text: String| {
        for (id, label) in [("edge-a", "Edge Relay 1"), ("relay-b", "Edge Relay 2")] {
            assert!(!text.to_lowercase().contains(id) && text.contains(label), "{text}");
        }
    };
    assert!(inspector(&app).contains("mesh-relay (via Edge Relay 2)"));
    check(inspector(&app));
    for view in [TopologyView::Layered, TopologyView::Local] {
        check(topology_text(&app, view));
    }
    for id in ["edge-a", "relay-b"] {
        app.set_tab(Tab::Machines);
        app.machine_idx = app.machine_names.iter().position(|n| n == id).unwrap();
        check(screen(&mut app).join("\n"));
        app.set_tab(Tab::Network);
        app.network_idx = app.network_items.iter()
            .position(|k| matches!(k, NetworkItemKind::Peer(n) if n == id)).unwrap();
        check(screen(&mut app).join("\n"));
    }
    app.snapshot.network.mesh.as_mut().unwrap().peers[0].relay = Some("route-only".into());
    app.refresh_connections();
    assert_eq!(adapters::host_label(&app, "ROUTE-ONLY"), "Edge Relay 3");
    assert!(inspector(&app).contains("via Edge Relay 3") && !inspector(&app).contains("route-only"));
    // Sanitized context.json omits network.mesh.relays; mesh-relay bundle hosts still mask.
    app.snapshot.data.as_mut().unwrap().network.mesh.relays.clear();
    app.snapshot.network.mesh = None;
    assert_eq!(adapters::host_label(&app, "relay-b"), "Edge Relay 2");
}

#[test]
fn easytier_card_and_both_topologies_mask_addresses_and_relay() {
    use crate::tui::{
        adapters::{PeerVisualState, classify_peer_visual},
        app::{App, Tab, TopologyView},
        cards::{ActionKey, State},
        tests::easytier_fixture,
    };

    let mut app = App::new(easytier_fixture());
    app.set_tab(Tab::Network);
    app.network_idx = app
        .connection_cards
        .iter()
        .position(|c| c.id == "mesh")
        .unwrap();
    let card = app.selected_card().unwrap();
    assert_eq!(card.title(false), "Private Mesh");
    assert!(matches!(card.state, State::On));
    assert_eq!(
        card.actions.iter().map(|a| a.key).collect::<Vec<_>>(),
        [ActionKey::Toggle, ActionKey::Restart]
    );
    assert_eq!(card.latency_key.as_deref(), Some("@mesh:relay"));
    assert_eq!(card.rtt_ms, Some(12.));
    let raw = serde_json::to_string(card.presentation(false)).unwrap();
    let masked = serde_json::to_string(card.masked.as_ref().unwrap()).unwrap();
    let sensitive = ["100.64.10.", "100.64.11.", "relay.example"];
    for token in sensitive {
        assert!(raw.contains(token) && !masked.contains(token), "{token}");
    }
    let cluster = &app.snapshot.network.peers[1];
    assert!(matches!(
        classify_peer_visual(&app, cluster).0,
        PeerVisualState::Live
    ));
    let render = |app: &mut App| screen(app).join("\n");
    let screen = render(&mut app);
    for label in [
        "Private Mesh",
        "Mesh RTT",
        "100.64.11.1/32",
        "relay.example",
    ] {
        assert!(screen.contains(label), "{screen}");
    }
    // Mask immediately, before a background refresh rebuilds the topology.
    app.mask_ips = true;
    for view in [TopologyView::Layered, TopologyView::Local] {
        app.topology_view = view;
        for i in 0..app.network_items.len() {
            app.network_idx = i;
            let screen = render(&mut app);
            assert!(!sensitive.iter().any(|s| screen.contains(s)), "{screen}");
            assert!(!screen.chars().any(is_pua) && !screen.contains('\u{2605}'));
        }
    }
    app.snapshot.network.mesh.as_mut().unwrap().rpc_partial = true;
    app.refresh_connections();
    assert!(
        app.connection_cards
            .iter()
            .any(|c| c.id == "mesh" && matches!(c.state, State::Warn))
    );
    app.snapshot.network.mesh.as_mut().unwrap().state = "inactive".into();
    app.refresh_connections();
    assert!(
        app.connection_cards
            .iter()
            .any(|c| c.id == "mesh" && matches!(c.state, State::Muted))
    );
    assert!(matches!(
        classify_peer_visual(&app, &app.snapshot.network.peers[1]).0,
        PeerVisualState::Unrouted
    ));
}

#[test]
fn bootstrap_peer_inspector_reports_mesh_checking() {
    use super::{
        app::{App, NetworkItemKind, Tab},
        tests::easytier_fixture,
    };
    let mut snap = easytier_fixture();
    let mesh = snap.network.mesh.as_mut().unwrap();
    mesh.state = "checking".into();
    mesh.interface = false;
    snap.network.peers[1].refresh_mesh_route(mesh, None);
    let mut app = App::new(snap);
    app.set_tab(Tab::Network);
    app.network_idx = app
        .network_items
        .iter()
        .position(|item| matches!(item, NetworkItemKind::Peer(name) if name == "cluster"))
        .unwrap();
    app.mask_ips = true;
    let screen = screen(&mut app).join("\n");
    assert!(
        screen.contains("mesh0 checking") && !screen.contains("mesh0 inactive"),
        "{screen}"
    );
}

#[test]
fn mux_results_and_tunnel_targets_follow_live_privacy_toggles() {
    use super::{
        app::{App, NetworkItemKind, Tab},
        clean_mux_in_tui, handle_key,
        jobs::Jobs,
    };
    use crate::network::{TunnelEntry, TunnelStatus};
    use crossterm::event::{KeyCode, KeyModifiers};
    use std::time::{Duration, Instant};

    let mut snap = edge_fixture();
    let name = "edge-demo";
    snap.network.mesh.as_mut().unwrap().relays.clear();
    let peer = &mut snap.network.peers[0];
    peer.name = name.into();
    peer.alias = name.into();
    peer.control_path = None;
    snap.network.tunnel = Some(TunnelStatus {
        template_present: true,
        entries: vec![TunnelEntry {
            target: name.to_ascii_uppercase(),
            unit: String::new(),
            active: false,
            service_state: "inactive".into(),
            enabled: false,
        }],
    });
    let mut app = App::new(snap);
    app.set_tab(Tab::Network);
    app.user_interacted = true;
    let card = app
        .connection_cards
        .iter()
        .find(|c| c.id == "tunnel")
        .unwrap();
    let content = |mask| {
        serde_json::to_string(card.presentation(mask))
            .unwrap()
            .to_ascii_lowercase()
    };
    assert!(content(false).contains(name));
    assert!(content(true).contains("edge relay") && !content(true).contains(name));
    app.network_idx = app
        .network_items
        .iter()
        .position(|item| matches!(item, NetworkItemKind::Peer(n) if n == name))
        .unwrap();

    let mut jobs = Jobs::default();
    let toggle = |app: &mut App, jobs: &mut Jobs| {
        handle_key(app, KeyCode::Char('m'), KeyModifiers::NONE, jobs);
    };
    let check = |app: &mut App, expected: &str| {
        let screen = screen(app).join("\n");
        assert!(screen.contains(expected), "{screen}");
        assert_eq!(
            screen.to_ascii_lowercase().contains(name),
            !app.mask_ips,
            "{screen}"
        );
    };
    toggle(&mut app, &mut jobs);
    clean_mux_in_tui(&mut app, &mut jobs);
    check(&mut app, "No SSH ControlPath configured for Edge Relay");
    toggle(&mut app, &mut jobs);
    check(&mut app, "No SSH ControlPath configured for edge-demo");

    app.snapshot.network.peers[0].control_path = Some("/dev/null/missing".into());
    for _ in 0..2 {
        clean_mux_in_tui(&mut app, &mut jobs);
        assert!(app.refreshing);
        toggle(&mut app, &mut jobs);
        let deadline = Instant::now() + Duration::from_secs(2);
        while app.refreshing && Instant::now() < deadline {
            jobs.poll(&mut app);
            std::thread::yield_now();
        }
        assert!(!app.refreshing);
        for _ in 0..2 {
            let label = if app.mask_ips { "Edge Relay" } else { name };
            check(&mut app, &format!("No SSH mux socket present for {label}"));
            toggle(&mut app, &mut jobs);
        }
    }
}

#[test]
fn declared_edge_is_private_even_when_relay_rpc_disappears() {
    use super::{
        adapters,
        app::{App, NetworkItemKind, Tab, TopologyView},
        tests::easytier_fixture,
    };
    use crossterm::event::KeyCode;

    let mut snap = edge_fixture();
    let name = "edge-demo";
    let mut peer = snap.network.peers[0].clone();
    peer.name = name.into();
    peer.alias = name.into();
    peer.route_class = crate::network::RouteClass::WanDirect;
    peer.mesh_address = None;
    peer.hostname = "192.0.2.1".into();
    peer.fallback_alias = Some(format!("{name}-campus"));
    snap.network.peers.push(peer);
    snap.network.mesh.as_mut().unwrap().relays[0].name = name.to_uppercase();
    let mut app = App::new(snap);
    app.set_tab(Tab::Network);
    app.user_interacted = true;
    app.network_idx = app
        .network_items
        .iter()
        .position(|k| matches!(k, NetworkItemKind::Peer(id) if id == name))
        .unwrap();
    let render = |app: &mut App| screen(app).join("\n");
    assert!(render(&mut app).contains(name));
    press(&mut app, KeyCode::Char('m'));
    assert!(app.mask_ips);
    for phase in 0..4 {
        if phase == 1 {
            app.refresh_connections();
        } else if phase == 2 {
            let mesh = app.snapshot.network.mesh.as_mut().unwrap();
            mesh.relays.clear();
            mesh.state = "inactive".into();
            app.refresh_connections();
        } else if phase == 3 {
            app.snapshot.network.mesh = None;
            app.refresh_connections();
        }
        for view in [TopologyView::Layered, TopologyView::Local] {
            app.topology_view = view;
            let screen = render(&mut app);
            assert!(
                screen.contains("SSH Alias") && screen.contains("Edge Relay"),
                "{screen}"
            );
            assert!(!screen.to_ascii_lowercase().contains(name), "{screen}");
        }
    }
    let mut rpc_only = App::new(easytier_fixture());
    rpc_only.mask_ips = true;
    assert!(adapters::mask_host(&rpc_only, "RELAY.EXAMPLE"));
}

#[test]
fn hex_parser_works() {
    assert_eq!(parse_hex("#eb6f92"), Some(Color::Rgb(0xeb, 0x6f, 0x92)));
    assert_eq!(parse_hex("#191724"), Some(Color::Rgb(0x19, 0x17, 0x24)));
    assert_eq!(parse_hex("invalid"), None);
}

#[test]
fn tui_visible_tabs_render_and_hit_test() {
    use crate::doctor::build_snapshot;
    use crate::tui::app::{App, SafetySection, Tab};
    use crate::tui::ui;
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;

    let mut snapshot = build_snapshot();
    if snapshot.host.providers.is_empty() {
        snapshot.host = crate::host::collect_bootstrap_report_with_trusted(&["keymap".into()]);
    }
    let mut app = App::new(snapshot);
    assert_eq!(app.tab, Tab::Network);
    for tab in Tab::ALL {
        app.set_tab(tab);
        let iterations = match tab {
            Tab::Network => app.network_items.len().max(1),
            Tab::Hardware => app.hardware_cards.len().max(1),
            Tab::Machines => app.machine_entries.len().max(1),
            Tab::Safety => SafetySection::ALL.len(),
            Tab::Software | Tab::Agents => app.filtered_tool_items().len().clamp(1, 6),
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
                Tab::Software | Tab::Agents => app.browser_mut().index = idx,
                Tab::Themes => {}
            }
            for (w, h) in [(120, 34), (80, 24), (60, 24), (40, 8), (40, 5), (10, 2)] {
                let backend = TestBackend::new(w, h);
                let mut terminal = Terminal::new(backend).expect("test terminal");
                terminal
                    .draw(|f| ui::render(f, &mut app))
                    .expect("render tab");
                for cell in terminal.backend().buffer().content() {
                    assert!(!cell.symbol().chars().any(is_pua), "{tab:?}: {cell:?}");
                    assert!(!cell.symbol().contains('★'), "{tab:?}: {cell:?}");
                }
            }
        }
    }
    app.mask_ips = false;

    // Verify mouse hit-testing matches actual rendered cells across wide and narrow widths,
    // and that active tab stays visible even in a narrow 40-col split pane.
    for (tab, w) in [(Tab::Network, 80), (Tab::Themes, 60), (Tab::Themes, 40)] {
        app.set_tab(tab);
        let backend = TestBackend::new(w, 24);
        let mut terminal = Terminal::new(backend).expect("test terminal");
        terminal.draw(|f| ui::render(f, &mut app)).expect("render tab width");
        let row0 = buffer_row(terminal.backend().buffer(), 0, w);
        assert!(
            row0.contains(tab.label()),
            "active tab {tab:?} must remain visible at width {w}: {row0}"
        );
        for &(t, start, end) in &app.visible_tab_bounds {
            assert!(row0.contains(t.label()), "rendered row0 missing {t:?}: {row0}");
            assert_eq!(app.tab_at_column(start), Some(t));
            assert_eq!(app.tab_at_column(end - 1), Some(t));
        }
        for t in Tab::ALL {
            let rendered = row0.contains(t.label());
            let clickable = app.visible_tab_bounds.iter().any(|&(vt, _, _)| vt == t);
            assert_eq!(rendered, clickable, "mismatch for {t:?} at w={w} in row0: {row0}");
        }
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

fn screen(app: &mut super::App) -> Vec<String> {
    let mut term = ratatui::Terminal::new(ratatui::backend::TestBackend::new(150, 42)).unwrap();
    term.draw(|f| super::render_dashboard(f, app)).unwrap();
    (0..42)
        .map(|y| {
            (0..150)
                .map(|x| term.backend().buffer()[(x, y)].symbol())
                .collect()
        })
        .collect()
}

fn press(app: &mut super::App, key: crossterm::event::KeyCode) {
    super::handle_key(
        app,
        key,
        crossterm::event::KeyModifiers::NONE,
        &mut super::jobs::Jobs::default(),
    );
}

#[test]
fn jail_defaults_focus_persistence_and_recovery() {
    use crate::jail::overrides::*;
    use crossterm::event::KeyCode::*;
    use std::fs;
    let Some(home) = test_home() else { return };
    let mut app = super::App::new(crate::doctor::build_bootstrap_snapshot());
    app.set_tab(super::Tab::Agents);
    let view = screen(&mut app).join("\n");
    assert!(
        view.contains("Jail Defaults")
            && view.contains("strict")
            && view.contains("Always Blocked (Cannot Override)")
    );
    assert!(view.contains("dotfiles agent jail add-ro|add-rw"));
    press(&mut app, Enter);
    assert!(app.jail_panel.focused);
    press(&mut app, Char('G'));
    assert!(!app.jail_panel.focused);
    assert_eq!(
        app.selected_tool_item(),
        Some(super::ToolItemKind::Agent("pi"))
    );
    press(&mut app, Home);
    press(&mut app, Enter);
    assert!(app.jail_panel.focused);
    for i in 0..4 {
        assert_eq!(app.jail_panel.index, i);
        press(&mut app, Char(' '));
        press(&mut app, Char('j'));
    }
    let mut ov = load_for_mutation(&home).unwrap();
    assert!(ov.allow_ssh && ov.allow_herdr && ov.allow_x11 && ov.mask_gh);
    assert!(screen(&mut app).join("\n").contains("relaxed"));
    press(&mut app, Esc);
    assert!(!app.jail_panel.focused && !app.should_quit);
    press(&mut app, Char('x'));
    assert!(
        matches!(app.pending_action.take(), Some(super::app::PendingAction::RunCommand { args, .. })
        if args == ["jail", "--agent", "none", "--dry-run", "--", "true"])
    );

    let work = home.join("work");
    fs::create_dir(&work).unwrap();
    add_path(&mut ov, false, work.display().to_string(), true);
    add_path(
        &mut ov,
        true,
        home.join("offline").display().to_string(),
        true,
    );
    save(&home, &ov).unwrap();
    press(&mut app, Char(']'));
    press(&mut app, Enter);
    assert!(app.status_msg.as_deref().unwrap().contains("changed"));
    assert_eq!(load_for_mutation(&home).unwrap(), ov);
    app.update_snapshot(crate::doctor::build_bootstrap_snapshot(), None);
    assert!(screen(&mut app).join("\n").contains("[missing]"));
    press(&mut app, Down);
    press(&mut app, Enter);
    assert!(!load_for_mutation(&home).unwrap().extra_ro[0].enabled);
    press(&mut app, Enter);
    assert!(load_for_mutation(&home).unwrap().extra_ro[0].enabled);
    press(&mut app, Char('d'));
    assert!(load_for_mutation(&home).unwrap().extra_ro.is_empty());
    press(&mut app, Char(' '));
    press(&mut app, Char(' ')); // missing: cannot re-enable
    assert!(!load_for_mutation(&home).unwrap().extra_rw[0].enabled);
    press(&mut app, Char('x'));
    assert_eq!(app.jail_panel.index, 3);
    assert!(load_for_mutation(&home).unwrap().extra_rw.is_empty());
    press(&mut app, Char('R'));
    assert_eq!(load_default(&home), OverrideLoadState::Absent);

    save(&home, &ov).unwrap();
    fs::write(default_overrides_path(&home), "{").unwrap();
    assert!(app.jail_panel.focused);
    app.update_snapshot(crate::doctor::build_bootstrap_snapshot(), None);
    assert!(!app.jail_panel.focused);
    for key in [Enter, Char(' '), Char(']')] {
        press(&mut app, key);
        assert!(!app.jail_panel.focused);
    }
    let view = screen(&mut app).join("\n");
    assert!(view.contains("error") && view.contains("Press R to reset overrides"));
    press(&mut app, Char('R'));
    assert_eq!(
        app.snapshot.report.checks.agents.jail_overrides.status,
        "strict"
    );
    assert_eq!(load_default(&home), OverrideLoadState::Absent);
}

#[test]
fn safety_jail_summary_masks_paths_and_keeps_leaf() {
    use crate::jail::overrides::*;
    use crossterm::event::KeyCode::*;
    let Some(home) = test_home() else { return };
    let mut ov = crate::model::JailOverrides {
        allow_ssh: true,
        ..Default::default()
    };
    let deep = format!("/{}private-leaf", "long-directory/".repeat(12));
    add_path(&mut ov, false, deep, true);
    save(&home, &ov).unwrap();
    let mut app = super::App::new(crate::doctor::build_bootstrap_snapshot());
    crate::doctor::update_jail_findings(&mut app.snapshot.report.checks.agents);
    app.set_tab(super::Tab::Safety);
    app.safety_idx = 1;
    let view = screen(&mut app);
    assert!(
        view.iter()
            .any(|line| line.contains("relaxed (+ssh +ro(1))"))
    );
    assert!(view.iter().any(|line| line.contains("Extra RO")
        && line.contains('…')
        && line.contains("private-leaf")));
    press(&mut app, Char(' '));
    press(&mut app, Char('R'));
    assert_eq!(load_for_mutation(&home).unwrap(), ov);
    press(&mut app, Char('m'));
    let masked = screen(&mut app).join("\n");
    assert!(
        masked.contains("[hidden]")
            && !masked.contains("long-directory")
            && !masked.contains("private-leaf")
    );
    app.set_tab(super::Tab::Agents);
    let masked = screen(&mut app).join("\n");
    assert!(masked.contains("[hidden]") && !masked.contains("private-leaf"));
}

#[test]
fn jumps_follow_filtered_rows_and_leave_search_input_alone() {
    use crossterm::event::KeyCode::*;
    let mut app = super::App::new(crate::doctor::build_bootstrap_snapshot());
    app.set_tab(super::Tab::Agents);
    press(&mut app, Char('/'));
    for c in "agent".chars() {
        press(&mut app, Char(c));
    }
    assert_eq!(app.agents.query, "agent");
    press(&mut app, Enter);
    press(&mut app, Char('G'));
    let last = app.filtered_tool_items().len() - 1;
    assert!(last > 0);
    assert_eq!(app.agents.index, last);
    press(&mut app, Char('g'));
    assert_eq!(app.agents.index, last);
    press(&mut app, Char('g'));
    assert_eq!(app.agents.index, 0);
    press(&mut app, Char('g'));
    press(&mut app, End);
    press(&mut app, Char('g'));
    assert_eq!(app.agents.index, last);
    press(&mut app, Home);
    assert_eq!(app.agents.index, 0);
    app.agents.query = "nothing matches".into();
    press(&mut app, End);
    assert_eq!(app.agents.index, 0);
}

#[test]
fn software_collections_overlap_without_duplicating_assets() {
    use crossterm::event::KeyCode::*;
    let mut snap = crate::doctor::build_bootstrap_snapshot();
    let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../.chezmoidata");
    let data = super::software::Inventory::preview(&dir).expect("checkout metadata");
    snap.data = Some(data);
    snap.report.checks.toolchain.selected_mise_tools =
        ["herdr", "tmux", "ruff", "stylua", "uv"].map(String::from).into();
    let mut app = super::App::new(snap);
    app.set_tab(super::Tab::Software);
    let members = |path: &str| {
        app.library
            .groups
            .iter()
            .find(|g| g.path == path)
            .unwrap()
            .members
            .iter()
            .copied()
            .collect::<Vec<_>>()
    };
    assert_eq!(members("Terminal & Shell › Terminal › Multiplexers"), [0, 1]);
    assert_eq!(members("Development › AI › Orchestration"), [0]);
    assert_eq!(members("Development › Languages › Python › Formatters"), [2]);
    assert_eq!(members("Development › Languages › Python › Linters"), [2]);
    assert_eq!(members("Development › Code Intelligence › Formatters"), [2, 3]);
    assert_eq!(members("Development"), [0, 2, 3, 4]);
    assert_eq!(app.filtered_tool_items().len(), 5);
    let rendered = screen(&mut app).join("\n");
    for label in ["Collections", "Software", "Package Detail", "Roles"] {
        assert!(rendered.contains(label), "{label}");
    }
    press(&mut app, Char('['));
    press(&mut app, Down);
    press(&mut app, Enter);
    let open = app.library.visible();
    assert!(open.len() > 4);
    assert_eq!(app.filtered_tool_items().len(), 2);
    press(&mut app, Char('U'));
    assert!(app.pending_action.is_none());
    for c in "/linter".chars() {
        press(&mut app, Char(c));
    }
    press(&mut app, Enter);
    assert_eq!(app.filtered_tool_items().len(), 1);
    press(&mut app, Char('U'));
    let super::PendingAction::RunCommand { args, .. } = app.pending_action.take().unwrap() else {
        panic!("expected RunCommand");
    };
    assert_eq!(args, ["upgrade", "mise:ruff"]);
    press(&mut app, Esc);
    assert_eq!(app.library.visible(), open);
    assert_eq!(app.filtered_tool_items().len(), 2);
    for c in "zR".chars() {
        press(&mut app, Char(c));
    }
    assert_eq!(app.library.visible().len(), app.library.groups.len());
    for c in "zM".chars() {
        press(&mut app, Char(c));
    }
    assert_eq!(app.library.visible().len(), 4);
}

#[test]
fn software_merges_managed_sources_without_expanding_upgrade_scope() {
    use crate::model::{BundleSpec, ChezmoiData, FetchItemStatus};
    let mut snapshot = crate::doctor::build_bootstrap_snapshot();
    let mut data = ChezmoiData::default();
    data.bundles.insert(
        "core".into(),
        BundleSpec {
            packages: vec!["git".into(), "sqlite".into()],
            ..Default::default()
        },
    );
    data.host = "host".into();
    data.hosts.entry("host".into()).or_default().bundles = Some(vec!["core".into()]);
    data.local.exclude_packages.insert("sqlite".into());
    data.local.extra_packages.insert("curl".into());
    snapshot.data = Some(data);
    snapshot.report.checks.chezmoi.bundles = vec!["core".into()];
    snapshot.report.checks.toolchain.status = "warn".into();
    snapshot.report.checks.system.selected_system_packages = vec!["fonts-inter".into()];
    for (id, selected) in [("maple-mono", true), ("pingfang", false)] {
        snapshot.fetch_items.push(FetchItemStatus {
            id: id.into(),
            kind: "font".into(),
            source: "fixture".into(),
            installed_version: None,
            selected,
        });
    }
    let mut app = super::App::new(snapshot);
    app.set_tab(super::Tab::Software);
    app.software.query = "font".into();
    assert_eq!(app.filtered_tool_items().len(), 2);
    assert!(!app.toolchain_rows.iter().any(|r| r.id == "pingfang"));
    assert!(!app.toolchain_rows.iter().any(|r| r.id == "sqlite"));
    assert!(app.toolchain_rows.iter().any(|r| r.id == "curl"));
    let git = app.toolchain_rows.iter().find(|r| r.id == "git").unwrap();
    assert_eq!(git.status, "unverified");
    assert!(git.managed_by_sync());
    app.software.query = "git".into();
    press(&mut app, crossterm::event::KeyCode::Char('U'));
    assert!(app.pending_action.is_none());
}

#[test]
fn software_panes_work_in_narrow_terminals() {
    use crossterm::event::KeyCode::Char;
    let mut app = super::App::new(crate::doctor::build_bootstrap_snapshot());
    app.set_tab(super::Tab::Software);
    let mut terminal = ratatui::Terminal::new(ratatui::backend::TestBackend::new(80, 24)).unwrap();
    for (key, visible) in [('[', true), (']', false)] {
        press(&mut app, Char(key));
        terminal.draw(|f| super::ui::render(f, &mut app)).unwrap();
        assert_eq!(
            buffer_row(terminal.backend().buffer(), 2, 80).contains("Collections"),
            visible
        );
    }
}

#[test]
fn dynamic_tabs_match_numbers_cycles_and_mouse_cells() {
    use super::{App, Tab};
    use crossterm::event::KeyCode::*;
    let mut app = App::new(crate::doctor::build_bootstrap_snapshot());

    for has_hw in [true, false] {
        let mut next = app.snapshot.clone();
        next.host = if has_hw {
            crate::host::collect_bootstrap_report_with_trusted(&["keymap".into()])
        } else {
            crate::host::collect_bootstrap_report_with_trusted(&[])
        };
        app.update_snapshot(next, None);
        let tabs = app.visible_tabs();
        assert_eq!(app.tab, Tab::Network);
        assert_eq!(tabs.len(), if has_hw { 7 } else { 6 });
        assert_eq!(tabs.contains(&Tab::Hardware), has_hw);
        let header = &screen(&mut app)[0];
        assert_eq!(app.visible_tab_bounds.len(), tabs.len());
        for (i, tab) in tabs.iter().enumerate() {
            let (hit, start, end) = app.visible_tab_bounds[i];
            assert_eq!(*tab, hit);
            assert_eq!(app.tab_at_column(start), Some(*tab));
            assert_eq!(app.tab_at_column(end - 1), Some(*tab));
            assert!(
                header.contains(&format!("{} {}", i + 1, tab.label())),
                "{header}"
            );
            press(&mut app, Char((b'1' + i as u8) as char));
            assert_eq!(app.tab, *tab);
            for (next, prev) in [(Tab, BackTab), (Right, Left), (Char('l'), Char('h'))] {
                press(&mut app, next);
                assert_eq!(app.tab, tabs[(i + 1) % tabs.len()]);
                press(&mut app, prev);
                assert_eq!(app.tab, *tab);
            }
        }
        if has_hw {
            app.set_tab(Tab::Hardware);
        } else {
            press(&mut app, Char('1'));
            press(&mut app, Char('7'));
            assert_eq!(app.tab, Tab::Network);
        }
    }
}

#[test]
fn control_cards_keep_all_controls_and_foreground_modes() {
    use super::{App, PauseMode, PendingAction, Tab};
    use crate::hardware_providers::{
        PROVIDER_SCHEMA_VERSION, ProviderActionMode, ProviderActionSpec, ProviderRecord,
        WireActionKey, WirePauseMode, WireState, hardware_dir_for_home,
    };
    use crate::network;
    use crossterm::event::KeyCode::Char;
    use std::fs;
    use std::os::unix::fs::PermissionsExt;

    let tmp_home = std::env::temp_dir().join(format!(
        "dotfiles-tui-controls-{}",
        std::process::id()
    ));
    let _ = fs::remove_dir_all(&tmp_home);
    let mut cur = tmp_home.clone();
    fs::create_dir_all(&cur).unwrap();
    fs::set_permissions(&cur, fs::Permissions::from_mode(0o755)).unwrap();
    for comp in [".local", "libexec", "dotfiles", "hardware.d"] {
        cur.push(comp);
        fs::create_dir_all(&cur).unwrap();
        fs::set_permissions(&cur, fs::Permissions::from_mode(0o755)).unwrap();
    }
    let hw_dir = hardware_dir_for_home(&tmp_home);
    let source_dir = tmp_home.join("source");
    fs::create_dir_all(source_dir.join("system/desktop/etc/keyd")).unwrap();
    fs::write(
        source_dir.join("system/desktop/etc/keyd/default.conf"),
        "[main]\n",
    )
    .unwrap();

    let trusted: Vec<String> = ["keymap", "dgpu", "battery", "refresh", "logid"]
        .into_iter()
        .map(String::from)
        .collect();
    for id in &trusted {
        let script = hw_dir.join(id);
        fs::write(&script, "#!/bin/sh\nexit 0\n").unwrap();
        fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();
    }

    let make_provider = |id: &str,
                         title: &str,
                         heading: &str,
                         edit_path: Option<&str>,
                         actions: Vec<ProviderActionSpec>| ProviderRecord {
        schema_version: PROVIDER_SCHEMA_VERSION,
        id: id.into(),
        ok: true,
        error: None,
        title: title.into(),
        state: WireState::On,
        state_label: "on".into(),
        heading: heading.into(),
        subtitle: format!("{title} subtitle"),
        cli_summary: None,
        rows: vec![],
        masked: None,
        edit_path: edit_path.map(String::from),
        actions,
        data: None,
    };

    let mut snap = super::tests::mesh_fixture();
    snap.report.checks.chezmoi.source_path = Some(source_dir.to_string_lossy().into_owned());
    snap.host = crate::host::collect_bootstrap_report_with_trusted(&trusted);
    snap.host.provider_home = Some(tmp_home.clone());
    snap.host.providers = vec![
        make_provider(
            "keymap",
            "Keymap (keyd)",
            "Keymap · keyd",
            Some("system/desktop/etc/keyd/default.conf"),
            vec![ProviderActionSpec {
                id: "edit".into(),
                key: WireActionKey::Edit,
                label: "edit".into(),
                mode: ProviderActionMode::Edit,
                pause: WirePauseMode::Never,
            }],
        ),
        make_provider(
            "dgpu",
            "dGPU Display",
            "NVIDIA dGPU",
            None,
            vec![ProviderActionSpec {
                id: "toggle".into(),
                key: WireActionKey::Toggle,
                label: "toggle".into(),
                mode: ProviderActionMode::Foreground,
                pause: WirePauseMode::Always,
            }],
        ),
        make_provider(
            "battery",
            "Battery Cap",
            "Battery Cap",
            None,
            vec![ProviderActionSpec {
                id: "toggle".into(),
                key: WireActionKey::Toggle,
                label: "toggle".into(),
                mode: ProviderActionMode::Foreground,
                pause: WirePauseMode::Never,
            }],
        ),
        make_provider(
            "refresh",
            "Refresh Rate",
            "Refresh Rate",
            None,
            vec![ProviderActionSpec {
                id: "sync".into(),
                key: WireActionKey::Sync,
                label: "sync".into(),
                mode: ProviderActionMode::Sync,
                pause: WirePauseMode::Always,
            }],
        ),
        make_provider(
            "logid",
            "LogiOps (logid)",
            "LogiOps · logid",
            None,
            vec![ProviderActionSpec {
                id: "restart".into(),
                key: WireActionKey::Restart,
                label: "reload".into(),
                mode: ProviderActionMode::Foreground,
                pause: WirePauseMode::Never,
            }],
        ),
    ];
    snap.network.alma = super::tests::relay_fixture().network.alma;
    snap.network.tunnel = Some(network::TunnelStatus {
        template_present: true,
        entries: vec![network::TunnelEntry {
            target: "gateway".into(),
            unit: "reverse".into(),
            active: true,
            service_state: "active".into(),
            enabled: true,
        }],
    });
    let mut app = App::new(snap);
    app.set_tab(Tab::Hardware);
    let ids = |cards: &[super::cards::ControlCard]| {
        cards.iter().map(|c| c.id.clone()).collect::<Vec<_>>()
    };
    assert_eq!(
        ids(&app.hardware_cards),
        ["keymap", "dgpu", "battery", "refresh", "logid"]
    );
    assert_eq!(ids(&app.connection_cards), ["vpn", "wg", "tunnel", "alma"]);
    for (i, key, mode, expect_action) in [
        (0, 'e', PauseMode::Never, None),
        (1, ' ', PauseMode::Always, Some("toggle")),
        (2, 't', PauseMode::Never, Some("toggle")),
        (3, 'a', PauseMode::Always, None),
        (4, 'R', PauseMode::Never, Some("restart")),
    ] {
        app.hardware_idx = i;
        let panel = screen(&mut app).join("\n");
        assert!(panel.contains(app.hardware_cards[i].heading(false)));
        press(&mut app, Char(key));
        if key == 'e' && super::tests::jailed_edit(&app) {
            continue;
        }
        if key == 'e'
            && let Err(err) = crate::overlay::writable(crate::overlay::Tier::Shared)
        {
            assert!(app.pending_action.is_none());
            assert_eq!(app.status_msg.as_deref(), Some(format!("Edit path rejected: {err}").as_str()));
            continue;
        }
        match app.pending_action.take().unwrap() {
            PendingAction::RunProvider {
                provider_id,
                action_id,
                pause,
                ..
            } => {
                let expected = expect_action
                    .unwrap_or_else(|| panic!("unexpected RunProvider for card {i}"));
                assert_eq!(provider_id, app.hardware_cards[i].id);
                assert_eq!(action_id, expected);
                assert_eq!(pause, mode);
            }
            PendingAction::RunCommand { pause, .. } => {
                assert!(
                    expect_action.is_none(),
                    "unexpected RunCommand for card {i} (expected provider action {expect_action:?})"
                );
                assert_eq!(pause, mode);
            }
        }
    }
    app.set_tab(Tab::Network);
    for i in 0..4 {
        app.network_idx = i;
        let card = app.connection_cards[i].clone();
        let raw = screen(&mut app).join("\n");
        assert!(raw.contains(card.heading(false)));
        if let Some(title) = &card.latency_title {
            assert!(raw.contains(title));
        }
        press(&mut app, Char('m'));
        let masked = screen(&mut app).join("\n");
        for private in [
            app.snapshot
                .network
                .wg
                .as_ref()
                .unwrap()
                .address
                .as_ref()
                .unwrap(),
            app.snapshot.network.vpn.as_ref().unwrap().entries[0]
                .address
                .as_ref()
                .unwrap(),
        ] {
            assert!(!masked.contains(private));
        }
        press(&mut app, Char('m'));
    }
    press(&mut app, Char('p'));
    let PendingAction::RunCommand { args, pause, .. } = app.pending_action.take().unwrap() else {
        panic!("expected RunCommand");
    };
    assert_eq!(args, ["network", "alma", "pair"]);
    assert_eq!(pause, PauseMode::Always);
    let _ = fs::remove_dir_all(&tmp_home);
}

#[test]
fn control_card_subtitles_select_the_corresponding_item() {
    use super::{App, Tab, handle_mouse};
    use crossterm::event::{MouseButton, MouseEventKind};
    use ratatui::layout::Position;

    let mut snapshot = super::tests::mesh_fixture();
    snapshot.host =
        crate::host::collect_bootstrap_report_with_trusted(&["keymap".into(), "dgpu".into()]);
    let mut app = App::new(snapshot);
    for tab in [Tab::Hardware, Tab::Network] {
        app.set_tab(tab);
        let cards = if tab == Tab::Hardware {
            &app.hardware_cards
        } else {
            &app.connection_cards
        };
        let second = cards[1].clone();
        let rows = screen(&mut app);
        let title_y = rows
            .iter()
            .position(|row| {
                row.split('│')
                    .next()
                    .unwrap_or_default()
                    .contains(second.title(false))
            })
            .expect("second card");
        app.inspector_scroll = 5;
        handle_mouse(
            &mut app,
            MouseEventKind::Down(MouseButton::Left),
            Position::new(4, title_y as u16 + 1),
        );
        assert_eq!(app.selected_card().unwrap().id, second.id);
        assert_eq!(app.inspector_scroll, 0);
        let updated = screen(&mut app);
        for row in &updated[title_y..=title_y + 1] {
            assert!(row.starts_with(" ▎"), "{row}");
        }
    }
}

#[test]
fn serialized_cards_drive_both_panels_shortcuts_and_mask() {
    use super::{App, PauseMode, PendingAction, Tab, cards::*};
    use crossterm::event::KeyCode::{Char, Enter};
    let mut snap = super::tests::relay_fixture();
    snap.host = crate::host::collect_bootstrap_report_with_trusted(&["keymap".into()]);
    let mut app = App::new(snap);
    let mut card = app.connection_cards[0].clone();
    card.actions = [
        ActionKey::Toggle,
        ActionKey::Restart,
        ActionKey::Edit,
        ActionKey::Pair,
        ActionKey::Clean,
        ActionKey::Sync,
    ]
    .into_iter()
    .map(|key| {
        let label = format!("do-{}", key.hint());
        CardAction {
            key,
            label: label.clone(),
            execution: Execution::Foreground(PendingAction::RunCommand {
                label,
                prog: "demo".into(),
                args: vec![],
                pause: PauseMode::OnError,
            }),
        }
    })
    .collect();
    let json = serde_json::to_string(&card).unwrap();
    let restored: ControlCard = serde_json::from_str(&json).unwrap();
    for tab in [Tab::Hardware, Tab::Network] {
        app.set_tab(tab);
        if tab == Tab::Hardware {
            app.hardware_cards[0] = restored.clone();
        } else {
            app.connection_cards[0] = restored.clone();
        }
        let raw = screen(&mut app);
        assert!(raw.join("\n").contains("Demo's iPhone"));
        let footer = raw.last().unwrap();
        assert!(footer.contains("j/k select"), "{footer}");
        assert!(footer.trim_end().ends_with("? help   q quit"), "{footer}");
        for (code, key) in [
            (Char(' '), "Space"),
            (Enter, "Space"),
            (Char('t'), "Space"),
            (Char('R'), "R"),
            (Char('e'), "e"),
            (Char('p'), "p"),
            (Char('x'), "x"),
            (Char('a'), "a"),
        ] {
            assert!(raw.last().unwrap().contains(&format!("do-{key}")));
            press(&mut app, code);
            let PendingAction::RunCommand { label, pause, .. } = app.pending_action.take().unwrap()
            else {
                panic!("expected RunCommand");
            };
            assert_eq!(pause, PauseMode::OnError);
            assert_eq!(label, format!("do-{key}"));
        }
        press(&mut app, Char('m'));
        let masked = screen(&mut app).join("\n");
        for secret in [
            "Demo's iPhone",
            "relay.secret.example.com",
            "/private/path",
            "127.0.0.1",
        ] {
            assert!(!masked.contains(secret));
        }
        assert!(masked.contains("iPhone #1"));
        press(&mut app, Char('m'));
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

    for tab in Tab::ALL {
        app.set_tab(tab);
        for (w, h) in [(120, 34), (80, 24), (40, 8), (10, 2)] {
            let backend = TestBackend::new(w, h);
            let mut terminal = Terminal::new(backend).expect("test terminal");
            terminal
                .draw(|f| ui::render(f, &mut app))
                .expect("render bootstrap tab");
            if tab == Tab::Network && w == 120 && h == 34 {
                assert_eq!(
                    buffer_row(terminal.backend().buffer(), h - 2, w),
                    "─".repeat(w as usize)
                );
                let row0 = buffer_row(terminal.backend().buffer(), 0, w);
                assert!(
                    !row0.contains('✗'),
                    "bootstrap header must not flash error glyph: {row0}"
                );
            }
        }
    }
}

#[test]
fn tui_chrome_is_minimalist_pua_free_and_aligned() {
    use crate::tui::app::{App, Tab};
    use crate::tui::ui;
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;

    let mut snap = crate::doctor::build_bootstrap_snapshot();
    snap.report.status = "ok".to_string();
    snap.report.checks.chezmoi.machine = Some("host-b".to_string());
    snap.report.checks.chezmoi.theme = Some("rose-pine-dawn".to_string());
    snap.report.checks.shell_git.network_route = Some("unmetered".to_string());
    snap.host = crate::host::collect_bootstrap_report_with_trusted(&["keymap".into()]);

    let mut app = App::new(snap);
    app.set_tab(Tab::Hardware);
    app.status_msg = Some("Saved layout.".to_string());

    let (w, h) = (120u16, 30u16);
    let backend = TestBackend::new(w, h);
    let mut terminal = Terminal::new(backend).expect("test terminal");
    terminal.draw(|f| ui::render(f, &mut app)).expect("render chrome");

    let buf = terminal.backend().buffer();
    let row0 = buffer_row(buf, 0, w);
    let row1 = buffer_row(buf, 1, w);
    let row2 = buffer_row(buf, 2, w);
    let footer_rule = buffer_row(buf, h - 2, w);
    let footer_keys = buffer_row(buf, h - 1, w);

    // Zero PUA glyphs or raw ANSI escapes in header or footer chrome.
    for (name, line) in [
        ("header row0", &row0),
        ("header row1", &row1),
        ("footer rule", &footer_rule),
        ("footer keys", &footer_keys),
    ] {
        assert!(
            !line.chars().any(is_pua) && !line.contains('\x1b'),
            "{name} leaked PUA or ANSI escape: {line:?}"
        );
    }

    // Minimalist top bar: numbered tabs only (no redundant app title), right status is `● host-b`.
    assert!(!row0.contains("dotfiles"), "redundant app title should be omitted: {row0}");
    assert!(row0.contains("1 Network") && row0.contains("2 Hardware") && row0.contains("7 Themes"), "{row0}");
    assert!(row0.contains("● host-b"), "{row0}");
    assert!(!row0.contains("rose-pine-dawn"), "theme should not clutter header: {row0}");
    assert!(!row0.contains("hhkb"), "hhkb should not clutter header: {row0}");
    assert!(!row0.contains("unmetered"), "network route should not clutter header: {row0}");
    assert!(!row0.contains("private"), "private badge should be absent when mask_ips=false: {row0}");

    // Active tab underline (`▔`) sits snug under `2 Hardware` (pure typography, no box).
    let &(_, start, end) = app
        .visible_tab_bounds
        .iter()
        .find(|&&(t, _, _)| t == Tab::Hardware)
        .expect("Hardware tab visible");
    assert_eq!(usize::from(end - start), "2 Hardware".len());
    assert!(!row0.contains('│'), "header should not draw a floating vertical stick: {row0}");
    let p = app.active_palette();
    for x in 0..w {
        assert_ne!(
            buf[(x, 0)].bg,
            p.surface,
            "header row0 should use pure typography without surface boxes (x={x})"
        );
        let cell = &buf[(x, 1)];
        assert_eq!(cell.symbol(), "▔", "expected top-aligned hairline at x={x}: {row1}");
        if x >= start && x < end {
            assert_eq!(cell.fg, p.primary, "expected primary accent at x={x}");
        } else {
            assert_eq!(cell.fg, p.rule, "expected quiet rule color at x={x}");
        }
    }

    // Pane header begins directly on row 2 (row 1's lower 7/8 supplies natural breathing space).
    assert!(row2.contains("Hardware Controls"), "expected pane header on row2: {row2:?}");

    // Footer: clean toast on hairline, right-aligned `? help   q quit`, no surface keycap boxes.
    assert!(footer_rule.contains("▸ Saved layout."), "{footer_rule}");
    assert!(footer_keys.trim_end().ends_with("? help   q quit"), "{footer_keys}");
    for x in 0..w {
        assert_ne!(
            buf[(x, h - 1)].bg,
            p.surface,
            "footer key hints should not paint surface keycap blocks (x={x})"
        );
    }

    // Transient badges appear when triggered (`private`, `jail`, refreshing spinner).
    app.mask_ips = true;
    app.refreshing = true;
    app.snapshot.report.checks.agents.active_jail = Some("claude".to_string());
    terminal.draw(|f| ui::render(f, &mut app)).expect("render transient badges");
    let row0_active = buffer_row(terminal.backend().buffer(), 0, w);
    assert!(row0_active.contains("private"), "{row0_active}");
    assert!(row0_active.contains("jail:claude"), "{row0_active}");
    assert!(row0_active.contains("● host-b"), "{row0_active}");
}

#[test]
fn toast_expires_after_idle_ticks_even_with_periodic_probes() {
    use crate::tui::{app::App, ui};
    use ratatui::{Terminal, backend::TestBackend};

    let mut app = App::new(crate::doctor::build_bootstrap_snapshot());
    let mut terminal = Terminal::new(TestBackend::new(120, 24)).unwrap();
    let mut draw = |app: &mut App, elapsed| {
        app.tick += elapsed;
        terminal.draw(|f| ui::render(f, app)).unwrap();
        buffer_row(terminal.backend().buffer(), 22, 120)
    };
    app.status_msg = Some("Starting".into());
    assert!(draw(&mut app, 0).contains("Starting"));
    draw(&mut app, 50);
    app.status_msg = Some("Saved".into());
    assert!(draw(&mut app, 5).contains("Saved"));
    for _ in 0..2 {
        assert!(draw(&mut app, 27).contains("Saved"));
        app.probe_in_flight = true;
        assert!(draw(&mut app, 60).contains("Saved"));
        app.probe_in_flight = false;
    }
    assert_eq!(draw(&mut app, 1), "─".repeat(120));
    assert!(app.status_msg.is_none());
}

#[test]
fn mouse_selects_scrolled_cards_and_skips_group_headers() {
    use crate::tui::{
        app::{App, Tab},
        handle_mouse, ui,
    };
    use crossterm::event::{MouseButton, MouseEventKind};
    use ratatui::{Terminal, backend::TestBackend, layout::Position};

    let click = MouseEventKind::Down(MouseButton::Left);
    let mut app = App::new(crate::doctor::build_bootstrap_snapshot());
    app.set_tab(Tab::Safety);
    app.safety_idx = 3;
    let mut terminal = Terminal::new(TestBackend::new(100, 10)).unwrap();
    terminal.draw(|f| ui::render(f, &mut app)).unwrap();
    // Four available lines: only cards 2 and 3 fit. Click card 2's subtitle.
    app.inspector_scroll = 5;
    handle_mouse(&mut app, click, Position::new(5, 5));
    assert_eq!((app.safety_idx, app.inspector_scroll), (2, 0));

    app.set_tab(Tab::Agents);
    let mut terminal = Terminal::new(TestBackend::new(100, 24)).unwrap();
    terminal.draw(|f| ui::render(f, &mut app)).unwrap();
    assert!(buffer_row(terminal.backend().buffer(), 6, 100).contains("Sandbox"));
    app.inspector_scroll = 4;
    handle_mouse(&mut app, click, Position::new(5, 6));
    assert_eq!((app.agents.index, app.inspector_scroll), (0, 4));
    handle_mouse(&mut app, click, Position::new(5, 9));
    assert_eq!((app.agents.index, app.inspector_scroll), (1, 0));
}

#[test]
fn overflow_chevrons_move_one_tab_in_either_direction() {
    use crate::tui::{
        app::{App, Tab},
        handle_mouse, ui,
    };
    use crossterm::event::{MouseButton, MouseEventKind};
    use ratatui::{Terminal, backend::TestBackend, layout::Position};

    let mut app = App::new(crate::doctor::build_bootstrap_snapshot());
    app.hardware_cards.clear();
    assert!(!app.visible_tabs().contains(&Tab::Hardware));
    let mut terminal = Terminal::new(TestBackend::new(24, 16)).unwrap();
    for (from, arrow, to) in [
        (Tab::Network, "›", Tab::Software),
        (Tab::Software, "‹", Tab::Network),
        (Tab::Themes, "‹", Tab::Safety),
    ] {
        app.set_tab(from);
        terminal.draw(|f| ui::render(f, &mut app)).unwrap();
        if from == Tab::Software {
            assert!(buffer_row(terminal.backend().buffer(), 0, 24).contains("2 Software"));
        }
        let x = (0..24)
            .find(|&x| terminal.backend().buffer()[(x, 0)].symbol() == arrow)
            .unwrap();
        handle_mouse(
            &mut app,
            MouseEventKind::Down(MouseButton::Left),
            Position::new(x, 0),
        );
        assert_eq!(app.tab, to);
    }
}

fn theme_app() -> crate::tui::app::App {
    use crate::model::{FzfPalette, StarshipPalette, ThemeSpec};
    use crate::tui::app::{App, Tab};

    let make_theme = |appearance: &str, desc: &str| ThemeSpec {
        scheme: "test".to_string(),
        description: desc.to_string(),
        appearance: appearance.to_string(),
        starship: StarshipPalette {
            surface: "#f2e9e1".to_string(),
            error: "#b4637a".to_string(),
            warn: "#ea9d34".to_string(),
            accent: "#d7827e".to_string(),
            lang: "#286983".to_string(),
            vcs: "#56949f".to_string(),
            primary: "#907aa9".to_string(),
        },
        fzf: FzfPalette {
            fg: "#797593".to_string(),
            bg: "#faf4ed".to_string(),
            hl: "#d7827e".to_string(),
            fg_plus: "#575279".to_string(),
            bg_plus: "#f2e9e1".to_string(),
            border: "#dfdad9".to_string(),
            header: "#286983".to_string(),
            spinner: "#ea9d34".to_string(),
            info: "#56949f".to_string(),
            pointer: "#907aa9".to_string(),
            marker: "#b4637a".to_string(),
            prompt: "#797593".to_string(),
        },
    };

    let mut data = crate::model::ChezmoiData::default();
    let mut dark = make_theme("dark", "Catppuccin Macchiato — dark");
    dark.starship.primary = "#c6a0f6".into();
    data.themes.insert("catppuccin-macchiato".into(), dark);
    data.themes.insert(
        "rose-pine-dawn".into(),
        make_theme("light", "Rosé Pine Dawn — light"),
    );
    let mut snapshot = crate::doctor::build_bootstrap_snapshot();
    snapshot.report.checks.chezmoi.theme = Some("rose-pine-dawn".into());
    snapshot.data = Some(data);
    let mut app = App::new(snapshot);
    app.set_tab(Tab::Themes);
    app
}

#[test]
fn theme_activation_updates_the_live_palette_without_moving_the_preview() {
    use ratatui::{Terminal, backend::TestBackend};
    let mut app = theme_app();
    let selected = app.themes[0].slug.clone();
    app.activate_theme(selected.clone());
    assert_eq!(app.theme_idx, 1);
    assert!(app.themes[0].active && !app.themes[1].active);
    assert_eq!(app.active_theme_palette.primary, app.themes[0].palette.primary);
    assert_eq!(app.active_palette().primary, app.themes[1].palette.primary);
    let data = app.snapshot.data.as_mut().unwrap();
    assert_eq!(data.theme, selected);
    data.theme_targets = Some("fzf · starship".into());
    let mut terminal = Terminal::new(TestBackend::new(120, 26)).unwrap();
    terminal.draw(|f| super::ui::render(f, &mut app)).unwrap();
    let screen = (0..26)
        .map(|y| buffer_row(terminal.backend().buffer(), y, 120))
        .collect::<String>();
    assert!(screen.contains("fzf · starship") && !screen.contains("kitty"));
}

#[test]
fn help_consumes_clicks_and_wheel_without_changing_theme_or_tab() {
    use crate::tui::{app::Tab, ui};
    use ratatui::{Terminal, backend::TestBackend};
    let mut app = theme_app();
    let p = app.active_palette();
    let mut terminal = Terminal::new(TestBackend::new(120, 26)).unwrap();
    use crate::tui::handle_mouse;
    use crossterm::event::{MouseButton, MouseEventKind};
    use ratatui::layout::Position;
    let click = MouseEventKind::Down(MouseButton::Left);
    app.show_help = true;
    terminal.draw(|f| ui::render(f, &mut app)).unwrap();
    let inside = Position::new(60, 10);
    assert_eq!(terminal.backend().buffer()[(60, 10)].bg, p.surface);
    let modal = app.help_modal_rect;
    assert_eq!(
        terminal.backend().buffer()[(modal.x, modal.y)].fg,
        p.fg_muted
    );
    handle_mouse(&mut app, click, inside);
    handle_mouse(&mut app, MouseEventKind::ScrollUp, Position::new(5, 4));
    assert!(app.show_help);
    assert_eq!(app.theme_idx, 1);
    handle_mouse(&mut app, click, Position::new(5, 4));
    assert!(!app.show_help);
    assert_eq!(app.theme_idx, 1);
    app.show_help = true;
    handle_mouse(&mut app, click, Position::new(5, 0));
    assert!(!app.show_help);
    assert_eq!(app.tab, Tab::Themes);
    handle_mouse(&mut app, click, Position::new(5, 4));
    assert_eq!(app.theme_idx, 0);
    assert_eq!(app.active_palette().primary, app.themes[0].palette.primary);
}

#[test]
fn tui_lists_span_full_height_gutter_and_separate_columns() {
    use crate::tui::app::{Tab, ToolchainRow};
    use crate::tui::ui;
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;
    let mut app = theme_app();
    assert_eq!(app.theme_idx, 1);
    assert_eq!(app.active_theme_palette.bg, app.themes[1].palette.bg);
    for width in 78..=81 {
        let mut terminal = Terminal::new(TestBackend::new(width, 24)).unwrap();
        terminal.draw(|f| ui::render(f, &mut app)).unwrap();
        let buf = terminal.backend().buffer();
        let row = buffer_row(buf, 6, width);
        assert!(row.contains("light  │"), "{row}");
        assert_eq!(buf[(width * 42 / 100, 6)].symbol(), "│");
    }

    let (w, h) = (120u16, 26u16);
    let backend = TestBackend::new(w, h);
    let mut terminal = Terminal::new(backend).expect("test terminal");
    terminal.draw(|f| ui::render(f, &mut app)).expect("render themes");
    let buf = terminal.backend().buffer();
    let p = app.active_palette();

    let rows: Vec<String> = (0..h).map(|y| buffer_row(buf, y, w)).collect();
    let macchiato_row = rows
        .iter()
        .find(|r| r.contains("catppuccin-macchiato"))
        .expect("catppuccin-macchiato row");
    let list_row = macchiato_row.split('│').next().unwrap();
    assert!(list_row.ends_with("  dark  "), "{list_row}");
    assert!(!list_row.contains('●'), "{list_row}");
    assert_eq!(buf[(1, 2)].fg, p.fg_bright);
    assert_eq!(buf[(48, 2)].fg, p.rule);
    let dawn_y = rows
        .iter()
        .position(|r| r.split('│').next().unwrap_or("").contains("rose-pine-dawn"))
        .expect("selected rose-pine-dawn row") as u16;
    let active_row = rows[dawn_y as usize].split('│').next().unwrap();
    assert_eq!(active_row.matches('●').count(), 1);
    assert_eq!(buf[(3, dawn_y)].symbol(), "●");
    assert_eq!(buf[(3, dawn_y)].fg, p.ok);
    // Both lines of the selected 2-line card carry `▎` in primary color on `surface` bg.
    for dy in [0u16, 1u16] {
        let cell = &buf[(1, dawn_y + dy)];
        assert_eq!(
            cell.symbol(),
            "▎",
            "expected full-height left accent bar on line +{dy}: {:?}",
            rows[(dawn_y + dy) as usize]
        );
        assert_eq!(cell.fg, p.primary);
        assert_eq!(cell.bg, p.surface);
    }
    // Selected title retains bright foreground instead of being clobbered to monochrome primary.
    let slug_x = 5;
    assert_eq!(buf[(slug_x, dawn_y)].symbol(), "r");
    assert_eq!(buf[(slug_x, dawn_y)].fg, p.fg_bright);
    assert_eq!(buf[(slug_x, dawn_y)].bg, p.surface);

    // Safety 2-line selected item also spans `▎` across both rows.
    app.set_tab(Tab::Safety);
    app.safety_idx = 0;
    terminal.draw(|f| ui::render(f, &mut app)).expect("render safety");
    let sbuf = terminal.backend().buffer();
    let srows: Vec<String> = (0..h).map(|y| buffer_row(sbuf, y, w)).collect();
    let sec_y = srows
        .iter()
        .position(|r| r.split('│').next().unwrap_or("").contains("Secrets & Policy"))
        .expect("Secrets & Policy row") as u16;
    assert_eq!(sbuf[(1, sec_y)].symbol(), "▎");
    assert_eq!(sbuf[(1, sec_y + 1)].symbol(), "▎");

    // Software tab keeps at least 2 spaces between long package IDs and status badges.
    app.toolchain_rows = vec![ToolchainRow {
        tags: Default::default(),
        layer: "mise",
        category: "mise",
        id: "very-long-package-identifier-name".to_string(),
        detail: "1.0.0".to_string(),
        status: "installed".to_string(),
        ok: true,
        upgrade: None,
    }];
    app.set_tab(Tab::Software);
    app.library.rebuild(&app.toolchain_rows, &[]);
    terminal.draw(|f| ui::render(f, &mut app)).expect("render tools");
    let tbuf = terminal.backend().buffer();
    let trows: Vec<String> = (0..h).map(|y| buffer_row(tbuf, y, w)).collect();
    let pkg_row = trows
        .iter()
        .find(|r| r.contains("very-long") && r.contains("installed"))
        .expect("long tool row");
    assert!(
        pkg_row.contains("  installed"),
        "leave space before status: {pkg_row}"
    );
}

#[test]
fn shared_network_docs_hides_without_docs_and_shows_when_declared_or_present() {
    use crate::model::ChezmoiData;
    use crate::tui::app::{App, MachineListEntry};
    use crate::tui::docs::{MachineDocAvailability, MachineDocPage};
    use std::collections::BTreeMap;
    use std::path::PathBuf;

    let mut hosts = BTreeMap::new();
    hosts.insert(
        "lab-server".to_string(),
        crate::model::HostSpec {
            description: "Rootless compute host".to_string(),
            bundles: Some(vec!["core".to_string()]),
            ..Default::default()
        },
    );
    let mut snap = crate::doctor::build_bootstrap_snapshot();
    snap.data = Some(ChezmoiData {
        host: "lab-server".to_string(),
        theme: "rose-pine".to_string(),
        hosts,
        ..Default::default()
    });
    let mut app = App::new(snap.clone());
    assert!(!app.machine_entries.contains(&MachineListEntry::SharedNetwork));

    // Declaring `docs` on any host keeps Shared Docs visible (even when locked).
    let mut with_declared = snap.clone();
    with_declared
        .data
        .as_mut()
        .unwrap()
        .hosts
        .get_mut("lab-server")
        .unwrap()
        .docs = ".agents/skills/machines/references/lab-server.md".to_string();
    app.update_snapshot(with_declared, None);
    assert!(app.machine_entries.contains(&MachineListEntry::SharedNetwork));

    // Local shared docs also make it visible even without per-machine `docs`.
    app.shared_network_docs = MachineDocAvailability::Available(vec![MachineDocPage {
        slug: "network".to_string(),
        label: "Routes & Mesh".to_string(),
        rel_path: ".agents/skills/machines/references/network.md".to_string(),
        abs_path: PathBuf::from("/dev/null"),
    }]);
    app.update_snapshot(snap, None);
    assert!(app.machine_entries.contains(&MachineListEntry::SharedNetwork));
}

#[test]
fn dual_profile_tui_clean_sample_and_representative_existing_profile() {
    use crate::model::ChezmoiData;
    use crate::tui::app::{App, MachineListEntry, Tab, TopologyView};
    use crate::tui::ui;
    use crossterm::event::KeyCode;
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;
    use std::path::Path;

    let repo_root = Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
    let clean_dir = repo_root.join("tests/fixtures/clean_sample");
    let shared_dir = repo_root.join(".chezmoidata");

    let merge_toml = |paths: &[std::path::PathBuf]| -> ChezmoiData {
        let mut buf = String::new();
        for p in paths {
            buf.push_str(&std::fs::read_to_string(p).unwrap_or_else(|e| panic!("{}: {e}", p.display())));
            buf.push('\n');
        }
        basic_toml::from_str(&buf).expect("parse merged fixture toml")
    };

    // 1) Clean-sample profile loaded from tests/fixtures/clean_sample + shared starter metadata.
    let mut clean_data = merge_toml(&[
        clean_dir.join("profiles.toml"),
        clean_dir.join("tools.toml"),
        clean_dir.join("mise.toml"),
        shared_dir.join("themes-rose-pine.toml"),
        shared_dir.join("vocabulary.toml"),
        shared_dir.join("collections.toml"),
    ]);
    clean_data.profile = "lab-server".into();
    clean_data.theme = "rose-pine".into();

    #[derive(serde::Deserialize)]
    struct PolicyWrap {
        policy: crate::model::PolicyFile,
    }
    let clean_policy: PolicyWrap = basic_toml::from_str(
        &std::fs::read_to_string(clean_dir.join("policy.toml")).expect("clean policy.toml"),
    )
    .expect("parse clean policy.toml");

    let mut clean_snap = crate::doctor::build_bootstrap_snapshot();
    clean_snap.policy = Some(clean_policy.policy);
    clean_snap.fetch_items.clear();
    let clean_trusted =
        crate::hardware_providers::trusted_providers_with_overrides(Some(&clean_data), None);
    assert!(clean_trusted.is_empty());
    clean_snap.host = crate::host::collect_bootstrap_report_with_trusted(&clean_trusted);
    clean_snap.network = crate::network::NetworkReport {
        machine: "lab-server".into(),
        ..Default::default()
    };
    clean_snap.herdr = Default::default();
    clean_snap.report.checks.chezmoi.machine = Some("lab-server".into());
    clean_snap.report.checks.chezmoi.theme = Some("rose-pine".into());
    clean_snap.report.checks.chezmoi.bundles = vec!["core".into(), "dev".into()];
    clean_snap.report.checks.chezmoi.source_path = Some("/srv/clean-sample".into());
    clean_snap.report.checks.agents.agent_tools_selected = false;
    clean_snap.report.checks.agents.agents.clear();
    clean_snap.report.checks.secrets.age_identity_present = false;
    clean_snap.report.checks.secrets.policy_json_valid = true;
    clean_snap.report.checks.secrets.issues.clear();
    clean_snap.report.checks.secrets.loose_ssh_keys.clear();
    clean_snap.report.checks.secrets.status = "ok".into();
    clean_snap.report.checks.shell_git.network_route = None;
    clean_snap.report.checks.toolchain.status = "ok".into();
    clean_snap.report.checks.toolchain.selected_mise_tools =
        ["dotfiles", "starship", "fzf", "ripgrep", "uv", "ruff"]
            .map(String::from)
            .into();
    clean_snap.data = Some(clean_data);

    let mut clean_app = App::new(clean_snap);
    clean_app.preview_user = "researcher".into();
    assert_eq!(
        clean_app.visible_tabs(),
        vec![
            Tab::Network,
            Tab::Software,
            Tab::Machines,
            Tab::Agents,
            Tab::Safety,
            Tab::Themes,
        ],
        "Hardware tab must be hidden on clean rootless profile"
    );
    assert_eq!(
        clean_app.machine_entries,
        vec![
            MachineListEntry::Host("lab-server".into()),
            MachineListEntry::Host("sandbox-host".into()),
        ],
        "clean sample must show only fictional hosts and hide SharedNetwork"
    );
    assert!(clean_app.hardware_cards.is_empty());
    assert!(clean_app.connection_cards.is_empty());

    // Cycling tabs via Tab never lands on hidden Hardware tab; number keys map to visible tabs.
    press(&mut clean_app, KeyCode::Tab);
    assert_eq!(clean_app.tab, Tab::Software);
    press(&mut clean_app, KeyCode::Char('6'));
    assert_eq!(clean_app.tab, Tab::Themes);
    assert!(clean_app.themes.iter().any(|t| t.slug == "rose-pine-moon"));
    press(&mut clean_app, KeyCode::Char('1'));
    assert_eq!(clean_app.tab, Tab::Network);
    press(&mut clean_app, KeyCode::Char('v'));
    assert_eq!(clean_app.topology_view, TopologyView::Local);
    press(&mut clean_app, KeyCode::Char('v'));
    assert_eq!(clean_app.topology_view, TopologyView::Layered);

    // Every visible tab renders cleanly at wide and narrow widths.
    for tab in clean_app.visible_tabs() {
        clean_app.set_tab(tab);
        for (w, h) in [(120u16, 34u16), (80, 24)] {
            let mut term = Terminal::new(TestBackend::new(w, h)).unwrap();
            term.draw(|f| ui::render(f, &mut clean_app)).unwrap();
        }
    }
    clean_app.set_tab(Tab::Software);
    let clean_sw_ids: Vec<&str> = clean_app
        .toolchain_rows
        .iter()
        .map(|r| r.id.as_str())
        .collect();
    for expected in ["dotfiles", "starship", "ripgrep", "uv", "ruff", "git", "mise"] {
        assert!(clean_sw_ids.contains(&expected), "{clean_sw_ids:?}");
    }
    for personal in ["herdr", "zotero", "claude-code"] {
        assert!(!clean_sw_ids.contains(&personal), "{clean_sw_ids:?}");
    }

    // 2) Representative existing profile (consistent host-b mesh + VPN/WG/Alma + hardware + docs).
    let mut existing_data = merge_toml(&[
        shared_dir.join("profiles.toml"),
        repo_root.join("tests/fixtures/fleet.toml"),
        shared_dir.join("tools.toml"),
        shared_dir.join("mise.toml"),
        shared_dir.join("downloads.toml"),
        shared_dir.join("themes-rose-pine.toml"),
        shared_dir.join("vocabulary.toml"),
        shared_dir.join("collections.toml"),
    ]);
    existing_data.host = "host-b".into();
    existing_data.theme = "rose-pine".into();

    let mut existing_snap = super::tests::mesh_fixture();
    existing_snap.network.alma = super::tests::relay_fixture().network.alma;
    let existing_trusted =
        crate::hardware_providers::trusted_providers_with_overrides(Some(&existing_data), None);
    assert!(!existing_trusted.is_empty());
    existing_snap.host = crate::host::collect_bootstrap_report_with_trusted(&existing_trusted);
    existing_snap.report.checks.chezmoi.machine = Some("host-b".into());
    existing_snap.report.checks.chezmoi.theme = Some("rose-pine".into());
    existing_snap.report.checks.chezmoi.bundles = existing_data.active_target().unwrap().bundles;
    existing_snap.report.checks.toolchain.status = "ok".into();
    existing_snap.report.checks.toolchain.selected_mise_tools =
        ["dotfiles", "herdr", "claude-code", "neovim"]
            .map(String::from)
            .into();
    existing_snap.data = Some(existing_data);

    let mut existing_app = App::new(existing_snap);
    assert_eq!(
        existing_app.visible_tabs(),
        Tab::ALL.to_vec(),
        "existing host-b profile keeps Hardware and all 7 tabs visible"
    );
    let existing_hw_ids: Vec<&str> = existing_app
        .hardware_cards
        .iter()
        .map(|c| c.id.as_str())
        .collect();
    assert_eq!(
        existing_hw_ids,
        vec!["keymap", "logid", "dgpu", "battery", "refresh"]
    );
    assert!(existing_app.connection_cards.len() >= 3);
    assert!(
        existing_app
            .machine_entries
            .contains(&MachineListEntry::SharedNetwork),
        "existing profile with declared docs keeps SharedNetwork entry"
    );

    // Privacy masking (`m`) hides sensitive VPN/WG IPs and Alma relay details without breaking controls.
    existing_app.set_tab(Tab::Network);
    let alma_idx = existing_app
        .connection_cards
        .iter()
        .position(|c| c.id == "alma")
        .expect("alma card");
    existing_app.network_idx = alma_idx;
    let unmasked = screen(&mut existing_app).join("\n");
    assert!(unmasked.contains("relay.secret.example.com"), "{unmasked}");
    assert!(unmasked.contains("host-a") && unmasked.contains("mesh-hub"), "{unmasked}");
    press(&mut existing_app, KeyCode::Char('m'));
    assert!(existing_app.mask_ips);
    let masked = screen(&mut existing_app).join("\n");
    assert!(!masked.contains("relay.secret.example.com"), "{masked}");
    assert!(!masked.contains("Demo's iPhone"), "{masked}");
    assert!(!masked.contains("192.0.2.123"), "{masked}");

    // Hardware shortcut `2` lands on Hardware tab with cards intact.
    press(&mut existing_app, KeyCode::Char('2'));
    assert_eq!(existing_app.tab, Tab::Hardware);
    let hw_screen = screen(&mut existing_app).join("\n");
    assert!(hw_screen.contains("Hardware"), "{hw_screen}");
}

#[test]
fn external_hardware_providers_tui_mask_escalation_mutual_exclusion_and_bootstrap() {
    use super::{App, PauseMode, PendingAction, Tab, handle_key, jobs::Jobs};
    use crate::hardware_providers::hardware_dir_for_home;
    use crate::host;
    use crossterm::event::{KeyCode, KeyModifiers};
    use std::fs;
    use std::os::unix::fs::PermissionsExt;
    use std::time::{Duration, Instant};

    let tmp_home = std::env::temp_dir().join(format!(
        "dotfiles-tui-ext-hw-{}",
        std::process::id()
    ));
    let _ = fs::remove_dir_all(&tmp_home);
    let mut cur = tmp_home.clone();
    fs::create_dir_all(&cur).unwrap();
    fs::set_permissions(&cur, fs::Permissions::from_mode(0o755)).unwrap();
    for comp in [".local", "libexec", "dotfiles", "hardware.d"] {
        cur.push(comp);
        fs::create_dir_all(&cur).unwrap();
        fs::set_permissions(&cur, fs::Permissions::from_mode(0o755)).unwrap();
    }
    let hw_dir = hardware_dir_for_home(&tmp_home);
    let source_dir = tmp_home.join("source");
    let outside_dir = tmp_home.join("outside");
    fs::create_dir_all(source_dir.join("system/desktop/etc/keyd")).unwrap();
    fs::create_dir_all(&outside_dir).unwrap();
    fs::write(source_dir.join("system/desktop/etc/keyd/default.conf"), "[main]\n").unwrap();
    fs::write(outside_dir.join("secret.conf"), "secret\n").unwrap();
    std::os::unix::fs::symlink(
        outside_dir.join("secret.conf"),
        source_dir.join("system/escape.conf"),
    )
    .unwrap();

    // Provider 1: keymap with masked view, edit_path, background actions, and exit-77 escalation.
    let keymap_script = r#"#!/bin/sh
if [ "$1" = "status" ]; then
  cat <<'EOF'
{
  "schema_version": 1,
  "id": "keymap",
  "title": "External Keymap",
  "state": "on",
  "state_label": "on",
  "heading": "External Keymap Inspector",
  "subtitle": "secret-usb-keyboard-name",
  "rows": [
    { "type": "kv", "key": "Device", "value": "Secret Keyboard Serial 12345" },
    { "type": "device", "id": "0001:0001", "name": "Secret Board", "status": "remapped", "state": "on", "hint": "" }
  ],
  "masked": {
    "subtitle": "masked-keyboard-summary",
    "rows": [
      { "type": "kv", "key": "Device", "value": "redacted-device" }
    ]
  },
  "edit_path": "system/desktop/etc/keyd/default.conf",
  "actions": [
    { "id": "toggle", "key": "toggle", "label": "toggle", "mode": "background", "pause": "on_error" },
    { "id": "quiet_ok", "key": "restart", "label": "reload", "mode": "background", "pause": "never" },
    { "id": "edit", "key": "edit", "label": "edit", "mode": "edit" },
    { "id": "sync", "key": "sync", "label": "sync", "mode": "sync" }
  ],
  "data": { "installed": true, "active": true }
}
EOF
  exit 0
fi
if [ "$1" = "run" ] && [ "$2" = "toggle" ]; then
  if [ "${DOTFILES_NONINTERACTIVE:-0}" = "1" ]; then
    exit 77
  fi
  echo "toggled interactively"
  exit 0
fi
if [ "$1" = "run" ] && [ "$2" = "quiet_ok" ]; then
  echo "secret-stdout-serial-777"
  exit 0
fi
exit 1
"#;
    fs::write(hw_dir.join("keymap"), keymap_script).unwrap();
    fs::set_permissions(hw_dir.join("keymap"), fs::Permissions::from_mode(0o755)).unwrap();

    // Provider 2: missing ("battery") — shows fail-visible error card.
    let trusted = vec!["keymap".to_string(), "battery".to_string()];

    // 1. Bootstrap placeholder cards make Hardware tab visible on frame 1 without executing scripts.
    let mut boot_snap = crate::doctor::build_bootstrap_snapshot();
    boot_snap.host = host::collect_bootstrap_report_with_trusted(&trusted);
    let boot_app = App::new(boot_snap);
    assert!(boot_app.visible_tabs().contains(&Tab::Hardware));
    assert_eq!(boot_app.hardware_cards.len(), 2);
    assert_eq!(boot_app.hardware_cards[0].state_label, "checking");

    // 2. Clean server with empty providers hides Hardware tab.
    let mut clean_snap = crate::doctor::build_bootstrap_snapshot();
    clean_snap.host = host::collect_bootstrap_report_with_trusted(&[]);
    let clean_app = App::new(clean_snap);
    assert!(!clean_app.visible_tabs().contains(&Tab::Hardware));
    assert!(clean_app.hardware_cards.is_empty());

    // 3. Real probe: working keymap provider + missing battery provider (fail-visible error card).
    let mut snap = crate::doctor::build_bootstrap_snapshot();
    snap.report.checks.chezmoi.source_path = Some(source_dir.to_string_lossy().into_owned());
    snap.host = host::collect_report_with_trusted(&tmp_home, &trusted);
    let mut app = App::new(snap);
    app.set_tab(Tab::Hardware);
    let card_ids: Vec<&str> = app.hardware_cards.iter().map(|c| c.id.as_str()).collect();
    assert_eq!(card_ids, vec!["keymap", "battery"]);
    assert_eq!(app.hardware_cards[0].title(false), "External Keymap");
    assert_eq!(app.hardware_cards[1].state_label, "error");

    // 4. Privacy mask (`m`) toggles both subtitle and inspector rows of external card.
    app.hardware_idx = 0;
    let unmasked = screen(&mut app).join("\n");
    assert!(unmasked.contains("secret-usb-keyboard-name"), "{unmasked}");
    assert!(unmasked.contains("Secret Keyboard Serial 12345"), "{unmasked}");
    press(&mut app, KeyCode::Char('m'));
    let masked = screen(&mut app).join("\n");
    assert!(!masked.contains("secret-usb-keyboard-name"), "{masked}");
    assert!(!masked.contains("Secret Keyboard Serial 12345"), "{masked}");
    assert!(masked.contains("masked-keyboard-summary"), "{masked}");
    assert!(masked.contains("redacted-device"), "{masked}");
    press(&mut app, KeyCode::Char('m'));

    // 5. Edit key (`e`) opens validated relative edit_path inside canonical source tree,
    //    and rejects symlink escapes outside source_root with an error toast.
    press(&mut app, KeyCode::Char('e'));
    if !super::tests::jailed_edit(&app) {
        match crate::overlay::edit_path(&source_dir, "system/desktop/etc/keyd/default.conf") {
            Ok(path) => {
                let expected_edit = path.to_string_lossy().into_owned();
                let Some(PendingAction::RunCommand { args, .. }) = app.pending_action.take() else {
                    panic!("expected editor RunCommand");
                };
                assert_eq!(args, vec![expected_edit]);
            }
            Err(err) => {
                assert!(app.pending_action.is_none());
                assert_eq!(app.status_msg.as_deref(), Some(format!("Edit path rejected: {err}").as_str()));
            }
        }
    }
    let orig_edit_action = app.hardware_cards[0].actions[2].clone();
    if let super::cards::Execution::Provider {
        ref mut edit_path, ..
    } = app.hardware_cards[0].actions[2].execution
    {
        *edit_path = Some("system/escape.conf".to_string());
    }
    press(&mut app, KeyCode::Char('e'));
    assert!(app.pending_action.is_none());
    assert!(
        super::tests::jailed_edit(&app)
            || crate::overlay::writable(crate::overlay::Tier::Shared).is_err()
            || app.status_msg.as_deref().unwrap_or("").contains("escapes source tree"),
        "{:?}",
        app.status_msg
    );
    app.hardware_cards[0].actions[2] = orig_edit_action;
    app.status_msg = None;

    // 6. While `app.refreshing` is true, card actions are blocked while navigation/mask/help/quit work.
    app.refreshing = true;
    let mut busy_jobs = Jobs::default();
    for code in [
        KeyCode::Char(' '),
        KeyCode::Enter,
        KeyCode::Char('t'),
        KeyCode::Char('R'),
        KeyCode::Char('e'),
        KeyCode::Char('a'),
    ] {
        handle_key(&mut app, code, KeyModifiers::NONE, &mut busy_jobs);
        assert!(app.pending_action.is_none(), "action leaked for {code:?}");
        assert!(app.status_msg.is_none(), "status leaked for {code:?}");
    }
    handle_key(&mut app, KeyCode::Char('j'), KeyModifiers::NONE, &mut busy_jobs);
    assert_eq!(app.hardware_idx, 1);
    handle_key(&mut app, KeyCode::Char('k'), KeyModifiers::NONE, &mut busy_jobs);
    assert_eq!(app.hardware_idx, 0);
    handle_key(&mut app, KeyCode::Char('m'), KeyModifiers::NONE, &mut busy_jobs);
    assert!(app.mask_ips);
    handle_key(&mut app, KeyCode::Char('m'), KeyModifiers::NONE, &mut busy_jobs);
    assert!(!app.mask_ips);
    handle_key(&mut app, KeyCode::Char('?'), KeyModifiers::NONE, &mut busy_jobs);
    assert!(app.show_help);
    handle_key(&mut app, KeyCode::Esc, KeyModifiers::NONE, &mut busy_jobs);
    assert!(!app.show_help);
    app.refreshing = false;
    app.status_msg = None;

    // 7. Background provider action in privacy mode emits generic toast instead of raw stdout.
    app.mask_ips = true;
    let mut jobs = Jobs::default();
    handle_key(&mut app, KeyCode::Char('R'), KeyModifiers::SHIFT, &mut jobs);
    assert!(app.refreshing);
    let deadline = Instant::now() + Duration::from_secs(3);
    while app.refreshing && Instant::now() < deadline {
        jobs.poll(&mut app);
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(!app.refreshing);
    assert_eq!(app.status_msg.as_deref(), Some("Hardware action completed."));
    app.mask_ips = false;

    // 8. Background toggle hits exit 77 -> escalates via Jobs to PendingAction::RunProvider.
    handle_key(&mut app, KeyCode::Char(' '), KeyModifiers::NONE, &mut jobs);
    assert!(app.refreshing);
    let deadline = Instant::now() + Duration::from_secs(3);
    while app.refreshing && Instant::now() < deadline {
        jobs.poll(&mut app);
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(!app.refreshing, "background action should finish quickly");
    match app.pending_action.take() {
        Some(PendingAction::RunProvider {
            provider_id,
            action_id,
            pause,
            ..
        }) => {
            assert_eq!(provider_id, "keymap");
            assert_eq!(action_id, "toggle");
            assert_eq!(pause, PauseMode::OnError);
        }
        other => panic!("expected exit-77 escalation to RunProvider, got {other:?}"),
    }

    // 9. Error card masks raw error details in privacy mode and supports `a` (sync) action cleanly.
    app.hardware_idx = 1;
    let err_view = screen(&mut app).join("\n");
    assert!(err_view.contains("not found"), "{err_view}");
    press(&mut app, KeyCode::Char('m'));
    let masked_err_view = screen(&mut app).join("\n");
    assert!(!masked_err_view.contains("not found"), "{masked_err_view}");
    assert!(masked_err_view.contains("provider error"), "{masked_err_view}");
    assert!(
        masked_err_view.contains("Hardware provider error (hidden in privacy mode)."),
        "{masked_err_view}"
    );
    press(&mut app, KeyCode::Char('m'));
    press(&mut app, KeyCode::Char('a'));
    match app.pending_action.take() {
        Some(PendingAction::RunCommand { args, pause, .. }) => {
            assert_eq!(args, vec!["sync"]);
            assert_eq!(pause, PauseMode::Always);
        }
        other => panic!("expected sync action on error card, got {other:?}"),
    }

    let _ = fs::remove_dir_all(&tmp_home);
}

#[test]
fn in_flight_privacy_toggle_masks_background_provider_toast() {
    use super::{App, Tab, handle_key, jobs::Jobs};
    use crate::hardware_providers::hardware_dir_for_home;
    use crate::host;
    use crossterm::event::{KeyCode, KeyModifiers};
    use std::fs;
    use std::os::unix::fs::PermissionsExt;
    use std::time::{Duration, Instant};

    let tmp_home = std::env::temp_dir().join(format!(
        "dotfiles-tui-inflight-mask-{}",
        std::process::id()
    ));
    let _ = fs::remove_dir_all(&tmp_home);
    let mut cur = tmp_home.clone();
    fs::create_dir_all(&cur).unwrap();
    fs::set_permissions(&cur, fs::Permissions::from_mode(0o755)).unwrap();
    for comp in [".local", "libexec", "dotfiles", "hardware.d"] {
        cur.push(comp);
        fs::create_dir_all(&cur).unwrap();
        fs::set_permissions(&cur, fs::Permissions::from_mode(0o755)).unwrap();
    }
    let hw_dir = hardware_dir_for_home(&tmp_home);
    let started_ok = tmp_home.join("started-ok");
    let release_ok = tmp_home.join("release-ok");
    let started_fail = tmp_home.join("started-fail");
    let release_fail = tmp_home.join("release-fail");

    let script = format!(
        r#"#!/bin/sh
if [ "$1" = "status" ]; then
  cat <<'EOF'
{{
  "schema_version": 1,
  "id": "keymap",
  "title": "External Keymap",
  "state": "on",
  "state_label": "on",
  "heading": "External Keymap Inspector",
  "subtitle": "ready",
  "rows": [],
  "actions": [
    {{ "id": "quiet_ok", "key": "restart", "label": "reload", "mode": "background", "pause": "never" }},
    {{ "id": "quiet_fail", "key": "toggle", "label": "toggle", "mode": "background", "pause": "never" }}
  ]
}}
EOF
  exit 0
fi
if [ "$1" = "run" ] && [ "$2" = "quiet_ok" ]; then
  : > "{started_ok}"
  i=0
  while [ ! -f "{release_ok}" ] && [ "$i" -lt 300 ]; do
    sleep 0.01
    i=$((i + 1))
  done
  echo "secret-stdout-serial-777"
  exit 0
fi
if [ "$1" = "run" ] && [ "$2" = "quiet_fail" ]; then
  : > "{started_fail}"
  i=0
  while [ ! -f "{release_fail}" ] && [ "$i" -lt 300 ]; do
    sleep 0.01
    i=$((i + 1))
  done
  echo "secret-stderr-token-999" >&2
  exit 2
fi
exit 1
"#,
        started_ok = started_ok.display(),
        release_ok = release_ok.display(),
        started_fail = started_fail.display(),
        release_fail = release_fail.display(),
    );
    fs::write(hw_dir.join("keymap"), script).unwrap();
    fs::set_permissions(hw_dir.join("keymap"), fs::Permissions::from_mode(0o755)).unwrap();

    let trusted = vec!["keymap".to_string()];
    let mut snap = crate::doctor::build_bootstrap_snapshot();
    snap.host = host::collect_report_with_trusted(&tmp_home, &trusted);
    let mut app = App::new(snap);
    app.set_tab(Tab::Hardware);
    let mut jobs = Jobs::default();

    // 1. Success path: start unmasked, toggle privacy ON while in-flight, verify masked toast.
    app.mask_ips = false;
    handle_key(&mut app, KeyCode::Char('R'), KeyModifiers::SHIFT, &mut jobs);
    assert!(app.refreshing);
    let wait_start = Instant::now() + Duration::from_secs(3);
    while !started_ok.exists() && Instant::now() < wait_start {
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(started_ok.exists(), "background provider action did not start");
    jobs.poll(&mut app);
    assert!(app.refreshing, "action should still be in-flight before release");

    handle_key(&mut app, KeyCode::Char('m'), KeyModifiers::NONE, &mut jobs);
    assert!(app.mask_ips);
    fs::write(&release_ok, "go").unwrap();

    let deadline = Instant::now() + Duration::from_secs(3);
    while app.refreshing && Instant::now() < deadline {
        jobs.poll(&mut app);
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(!app.refreshing);
    assert_eq!(app.status_msg.as_deref(), Some("Hardware action completed."));
    assert!(
        !app.status_msg
            .as_deref()
            .unwrap_or("")
            .contains("secret-stdout-serial-777")
    );

    // 2. Failure path: start unmasked, toggle privacy ON while in-flight, verify masked failure toast.
    app.mask_ips = false;
    handle_key(&mut app, KeyCode::Char(' '), KeyModifiers::NONE, &mut jobs);
    assert!(app.refreshing);
    let wait_start = Instant::now() + Duration::from_secs(3);
    while !started_fail.exists() && Instant::now() < wait_start {
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(started_fail.exists(), "background failure action did not start");
    jobs.poll(&mut app);
    assert!(app.refreshing);

    handle_key(&mut app, KeyCode::Char('m'), KeyModifiers::NONE, &mut jobs);
    assert!(app.mask_ips);
    fs::write(&release_fail, "go").unwrap();

    let deadline = Instant::now() + Duration::from_secs(3);
    while app.refreshing && Instant::now() < deadline {
        jobs.poll(&mut app);
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(!app.refreshing);
    assert_eq!(app.status_msg.as_deref(), Some("Hardware action failed."));
    assert!(
        !app.status_msg
            .as_deref()
            .unwrap_or("")
            .contains("secret-stderr-token-999")
    );

    let _ = fs::remove_dir_all(&tmp_home);
}

#[test]
fn mid_session_provider_revocation_blocks_execution_without_running_script() {
    use super::{App, Tab, handle_key, jobs::Jobs};
    use crate::hardware_providers::{hardware_dir_for_home, trusted_providers_with_overrides};
    use crate::host;
    use crossterm::event::{KeyCode, KeyModifiers};
    use std::fs;
    use std::os::unix::fs::PermissionsExt;
    use std::time::{Duration, Instant};

    let tmp_home = std::env::temp_dir().join(format!(
        "dotfiles-tui-mid-revoke-{}",
        std::process::id()
    ));
    let _ = fs::remove_dir_all(&tmp_home);
    let mut cur = tmp_home.clone();
    fs::create_dir_all(&cur).unwrap();
    fs::set_permissions(&cur, fs::Permissions::from_mode(0o755)).unwrap();
    for comp in [".local", "libexec", "dotfiles", "hardware.d"] {
        cur.push(comp);
        fs::create_dir_all(&cur).unwrap();
        fs::set_permissions(&cur, fs::Permissions::from_mode(0o755)).unwrap();
    }
    let cfg_dir = tmp_home.join(".config/dotfiles");
    fs::create_dir_all(&cfg_dir).unwrap();
    let ctx_path = cfg_dir.join("context.json");
    let source_dir = tmp_home.join("source");
    fs::create_dir_all(&source_dir).unwrap();

    let write_context = |providers: &[&str]| {
        let value = serde_json::json!({
            "schema_version": 2,
            "host": "test-host",
            "profile": "",
            "theme": "rose-pine",
            "source_dir": source_dir.to_string_lossy(),
            "working_tree": source_dir.to_string_lossy(),
            "hosts": {
                "test-host": {
                    "bundles": ["core", "hw"]
                }
            },
            "bundles": {
                "core": {},
                "hw": {
                    "hardware_providers": providers
                }
            }
        });
        fs::write(&ctx_path, serde_json::to_vec(&value).unwrap()).unwrap();
        fs::set_permissions(&ctx_path, fs::Permissions::from_mode(0o644)).unwrap();
    };

    let hw_dir = hardware_dir_for_home(&tmp_home);
    let marker = tmp_home.join("provider-executed.marker");
    let script = format!(
        r#"#!/bin/sh
if [ "$1" = "status" ]; then
  cat <<'EOF'
{{
  "schema_version": 1,
  "id": "keymap",
  "title": "External Keymap",
  "state": "on",
  "state_label": "on",
  "heading": "External Keymap Inspector",
  "subtitle": "ready",
  "rows": [],
  "actions": [
    {{ "id": "toggle", "key": "toggle", "label": "toggle", "mode": "background", "pause": "never" }},
    {{ "id": "restart", "key": "restart", "label": "reload", "mode": "foreground", "pause": "never" }}
  ]
}}
EOF
  exit 0
fi
: > "{marker}"
echo "should-never-run"
exit 0
"#,
        marker = marker.display(),
    );
    fs::write(hw_dir.join("keymap"), script).unwrap();
    fs::set_permissions(hw_dir.join("keymap"), fs::Permissions::from_mode(0o755)).unwrap();

    // Authorize `keymap` initially and probe the card into App.
    write_context(&["keymap"]);
    let initial_data = host::deployed_context_data_in_home(&tmp_home);
    let initial_trusted = trusted_providers_with_overrides(initial_data.as_ref(), None);
    assert_eq!(initial_trusted, vec!["keymap"]);

    let mut snap = crate::doctor::build_bootstrap_snapshot();
    snap.host = host::collect_report_with_trusted(&tmp_home, &initial_trusted);
    let mut app = App::new(snap);
    app.set_tab(Tab::Hardware);
    assert_eq!(app.hardware_cards.len(), 1);
    assert_eq!(app.hardware_cards[0].id, "keymap");
    assert_eq!(app.snapshot.host.trusted_provider_ids, vec!["keymap"]);

    // Mid-session revocation: overwrite context.json with empty hardware_providers.
    write_context(&[]);

    // Background action must be blocked by live re-resolution and NEVER run the script.
    let mut jobs = Jobs::default();
    handle_key(&mut app, KeyCode::Char(' '), KeyModifiers::NONE, &mut jobs);
    let deadline = Instant::now() + Duration::from_secs(3);
    while app.refreshing && Instant::now() < deadline {
        jobs.poll(&mut app);
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(!app.refreshing);
    assert!(app.pending_action.is_none());
    assert!(!marker.exists(), "revoked background provider script must not execute");
    let bg_msg = app.status_msg.as_deref().unwrap_or("");
    assert!(
        bg_msg.contains("blocked") && bg_msg.contains("allowlist"),
        "expected revocation block message, got: {bg_msg:?}"
    );

    // Foreground action must also be blocked by live re-resolution without queuing PendingAction.
    app.status_msg = None;
    handle_key(&mut app, KeyCode::Char('R'), KeyModifiers::SHIFT, &mut jobs);
    assert!(app.pending_action.is_none());
    assert!(!marker.exists(), "revoked foreground provider script must not execute");
    let fg_msg = app.status_msg.as_deref().unwrap_or("");
    assert!(
        fg_msg.contains("blocked") && fg_msg.contains("allowlist"),
        "expected foreground revocation block message, got: {fg_msg:?}"
    );

    let _ = fs::remove_dir_all(&tmp_home);
}

#[test]
fn safety_drift_renders_five_state_setup_and_upgrade_pending_without_reconcile_jargon() {
    use crate::model::ReconcileDomainSummary;
    use crate::tui::app::{App, SafetySection, Tab};

    // 1. Bootstrap loading snapshot renders calm "checking..." without confusing Loading with Pending.
    let mut boot_app = App::new(crate::doctor::build_bootstrap_snapshot());
    boot_app.set_tab(Tab::Safety);
    boot_app.safety_idx = SafetySection::ALL
        .iter()
        .position(|s| *s == SafetySection::Drift)
        .unwrap();
    let boot_rendered = screen(&mut boot_app).join("\n");
    assert!(boot_rendered.contains("Setup & Sync"), "{boot_rendered}");
    assert!(boot_rendered.contains("checking..."), "{boot_rendered}");
    assert!(boot_rendered.contains("Checking live state..."), "{boot_rendered}");
    assert!(
        !boot_rendered.to_ascii_lowercase().contains("reconcil"),
        "bootstrap safety view leaked reconcile jargon:\n{boot_rendered}"
    );

    // 2. Populated 5-state domains (including Failed with dom.issues + compact Not selected) + upgrade-pending.json.
    let mut snap = crate::doctor::build_bootstrap_snapshot();
    snap.report.status = "error".into();
    snap.report.checks.chezmoi.status = "ok".into();
    snap.report.checks.system.status = "ok".into();
    snap.report.checks.system.skipped = true;
    snap.report.checks.system.skip_reason = Some("rootless host".into());
    snap.report.checks.toolchain.status = "warn".into();
    snap.report.checks.toolchain.pending_markers = vec!["upgrade-pending.json".into()];
    snap.report.checks.reconcile.status = "error".into();
    snap.report.checks.reconcile.state_present = true;
    snap.report.checks.reconcile.error_domains = vec!["toolchain".into()];
    snap.report.checks.reconcile.deferred_domains = vec!["secrets".into()];
    snap.report.checks.reconcile.domains.insert(
        "secrets".into(),
        ReconcileDomainSummary {
            status: "deferred".into(),
            summary: "Bitwarden locked".into(),
            reason: Some("vault_locked".into()),
            retry_hint: Some("rbw unlock && dotfiles sync".into()),
            issues: vec![],
        },
    );
    snap.report.checks.reconcile.domains.insert(
        "toolchain".into(),
        ReconcileDomainSummary {
            status: "error".into(),
            summary: "1 toolchain error(s)".into(),
            reason: Some("toolchain_sync_failed".into()),
            retry_hint: Some("run `dotfiles sync`".into()),
            issues: vec![
                "1 toolchain error(s)".into(),
                "mise reshim failed: exit 1".into(),
            ],
        },
    );
    snap.report.checks.reconcile.domains.insert(
        "integrations".into(),
        ReconcileDomainSummary {
            status: "ok".into(),
            summary: "up to date".into(),
            reason: None,
            retry_hint: None,
            issues: vec![],
        },
    );
    snap.report.checks.reconcile.domains.insert(
        "system".into(),
        ReconcileDomainSummary {
            status: "skipped".into(),
            summary: "rootless host".into(),
            reason: Some("rootless".into()),
            retry_hint: None,
            issues: vec![],
        },
    );
    snap.report.checks.reconcile.domains.insert(
        "skills".into(),
        ReconcileDomainSummary {
            status: "skipped".into(),
            summary: "not selected".into(),
            reason: Some("not_selected".into()),
            retry_hint: None,
            issues: vec![],
        },
    );
    snap.report.checks.reconcile.domains.insert(
        "user-services".into(),
        ReconcileDomainSummary {
            status: "skipped".into(),
            summary: "not selected".into(),
            reason: Some("not_selected".into()),
            retry_hint: None,
            issues: vec![],
        },
    );

    let mut app = App::new(snap.clone());
    app.set_tab(Tab::Safety);
    app.safety_idx = SafetySection::ALL
        .iter()
        .position(|s| *s == SafetySection::Drift)
        .unwrap();
    let rendered = screen(&mut app).join("\n");
    assert!(rendered.contains("Setup & Sync"), "{rendered}");
    assert!(rendered.contains("1 failed"), "{rendered}");
    assert!(rendered.contains("Secrets") && rendered.contains("Pending"), "{rendered}");
    assert!(rendered.contains("rbw unlock && dotfiles sync"), "{rendered}");
    assert!(rendered.contains("Tools") && rendered.contains("Failed"), "{rendered}");
    assert!(
        rendered.contains("mise reshim failed: exit 1"),
        "failed domain issues must be surfaced in TUI:\n{rendered}"
    );
    assert!(rendered.contains("App integrations") && rendered.contains("Ready"), "{rendered}");
    assert!(rendered.contains("System (/)") && rendered.contains("Unsupported"), "{rendered}");
    assert!(
        rendered.contains("Not selected")
            && rendered.contains("Agent skills, User services"),
        "compact Not selected summary row must render cleanly:\n{rendered}"
    );
    assert!(
        rendered.contains("Upgrade recovery") && rendered.contains("dotfiles upgrade --recover"),
        "{rendered}"
    );
    assert!(
        !rendered.contains("All selected setup tasks are ready."),
        "must not claim ready while failures/pending exist:\n{rendered}"
    );
    assert!(
        !rendered.to_ascii_lowercase().contains("reconcil"),
        "safety drift view leaked reconcile jargon:\n{rendered}"
    );

    // 3. Uninitialized ledger (`!state_present`) MUST NOT claim "All selected setup tasks are ready."
    let mut uninit_snap = snap.clone();
    uninit_snap.report.status = "ok".into();
    uninit_snap.report.checks.toolchain.status = "ok".into();
    uninit_snap.report.checks.toolchain.pending_markers.clear();
    uninit_snap.report.checks.reconcile.status = "ok".into();
    uninit_snap.report.checks.reconcile.state_present = false;
    uninit_snap.report.checks.reconcile.error_domains.clear();
    uninit_snap.report.checks.reconcile.deferred_domains.clear();
    uninit_snap.report.checks.reconcile.domains.clear();
    let mut uninit_app = App::new(uninit_snap);
    uninit_app.set_tab(Tab::Safety);
    uninit_app.safety_idx = app.safety_idx;
    let uninit_rendered = screen(&mut uninit_app).join("\n");
    assert!(
        !uninit_rendered.contains("All selected setup tasks are ready."),
        "uninitialized ledger must not claim ready:\n{uninit_rendered}"
    );
    assert!(
        uninit_rendered.contains("Setup state not recorded yet"),
        "uninitialized ledger should prompt dotfiles sync:\n{uninit_rendered}"
    );

    // 4. All ready state with `state_present = true` prints calm ready confirmation.
    let mut ready_snap = snap;
    ready_snap.report.status = "ok".into();
    ready_snap.report.checks.toolchain.status = "ok".into();
    ready_snap.report.checks.toolchain.pending_markers.clear();
    ready_snap.report.checks.reconcile.status = "ok".into();
    ready_snap.report.checks.reconcile.state_present = true;
    ready_snap.report.checks.reconcile.error_domains.clear();
    ready_snap.report.checks.reconcile.deferred_domains.clear();
    ready_snap.report.checks.reconcile.domains.remove("secrets");
    ready_snap.report.checks.reconcile.domains.remove("toolchain");
    let mut ready_app = App::new(ready_snap);
    ready_app.set_tab(Tab::Safety);
    ready_app.safety_idx = app.safety_idx;
    let ready_rendered = screen(&mut ready_app).join("\n");
    assert!(
        ready_rendered.contains("All selected setup tasks are ready."),
        "{ready_rendered}"
    );
    assert!(
        !ready_rendered.to_ascii_lowercase().contains("reconcil"),
        "{ready_rendered}"
    );
}

#[test]
fn safety_drift_renders_companion_domain_and_pending_initramfs_cleanly() {
    use crate::model::ReconcileDomainSummary;
    use crate::tui::app::{App, SafetySection, Tab};

    let mut snap = crate::doctor::build_bootstrap_snapshot();
    snap.report.status = "warn".into();
    snap.report.checks.chezmoi.status = "ok".into();
    snap.report.checks.system.status = "warn".into();
    snap.report.checks.system.skipped = false;
    snap.report.checks.system.managed_files = 3;
    snap.report.checks.system.manifest_needs_update = true;
    snap.report.checks.system.needs_initramfs = true;
    snap.report.checks.system.issues = vec![
        "initramfs rebuild pending (run `dotfiles sync`)".into(),
    ];
    snap.report.checks.reconcile.status = "warn".into();
    snap.report.checks.reconcile.state_present = true;
    snap.report.checks.reconcile.deferred_domains = vec!["companion:example-net".into()];
    snap.report.checks.reconcile.issues = vec![
        "companion:example-net: companion 'example-net' not installed (Install companion 'example-net' and run `dotfiles sync`)".into(),
    ];
    snap.report.checks.reconcile.domains.insert(
        "toolchain".into(),
        ReconcileDomainSummary {
            status: "ok".into(),
            summary: "up to date".into(),
            reason: None,
            retry_hint: None,
            issues: vec![],
        },
    );
    snap.report.checks.reconcile.domains.insert(
        "companion:example-net".into(),
        ReconcileDomainSummary {
            status: "deferred".into(),
            summary: "companion 'example-net' not installed".into(),
            reason: Some("companion_not_installed".into()),
            retry_hint: Some("Install companion 'example-net' and run `dotfiles sync`".into()),
            issues: vec![],
        },
    );

    let mut app = App::new(snap);
    app.set_tab(Tab::Safety);
    app.safety_idx = SafetySection::ALL
        .iter()
        .position(|s| *s == SafetySection::Drift)
        .unwrap();
    let rendered = screen(&mut app).join("\n");

    assert!(rendered.contains("Setup & Sync"), "{rendered}");
    assert!(rendered.contains("1 pending"), "{rendered}");
    assert!(rendered.contains("sys initramfs"), "{rendered}");
    assert!(
        rendered.contains("Companion (example-net)")
            && rendered.contains("Pending")
            && rendered.contains("companion 'example-net' not installed")
            && rendered.contains("Install companion 'example-net' and run `dotfiles sync`"),
        "companion domain must render cleanly in Safety -> Drift:\n{rendered}"
    );
    assert!(
        !rendered.contains("companion:example-net"),
        "raw companion domain key should not leak into rendered TUI:\n{rendered}"
    );
    assert!(
        rendered.contains("Initramfs") && rendered.contains("rebuild queued"),
        "{rendered}"
    );
    assert!(
        rendered.contains("initramfs rebuild pending (run `dotfiles sync`)"),
        "{rendered}"
    );
    assert!(
        !rendered.contains("All selected setup tasks are ready."),
        "{rendered}"
    );
    assert!(
        !rendered.to_ascii_lowercase().contains("reconcil"),
        "companion & initramfs safety drift view leaked reconcile jargon:\n{rendered}"
    );
}
