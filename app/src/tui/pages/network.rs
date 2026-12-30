use crate::herdr::HerdrOrigin;
use crate::network::{
    InterfaceInfo, InterfaceRateState, LatencySeries, MuxCleanResult, MuxState, SparkSampleKind,
    format_bytes, format_ms, format_rate, semantic_route_label, warn_rtt_threshold_ms,
};
use crate::tui::adapters::{self, PeerVisualState, classify_peer_visual, private};
use crate::tui::app::{App, NetworkItemKind, PauseMode, Toast, TopologyView};
use crate::tui::cards::ControlCard;
use crate::tui::jobs::{Jobs, Update};
use crate::tui::theme::TuiTheme;
use crate::tui::widgets::{
    ListLayout, RenderCtx, card_hints, display_width, inset_horizontal, kv, masked_text, push_card, push_rows,
    render_inspector_panel, render_pane_header, render_selectable_list, section_heading,
    split_pane_header, split_workspace,
};
use crate::{herdr, network};
use crossterm::event::KeyCode;
use ratatui::Frame;
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};

fn render_topology_canvas(frame: &mut Frame, app: &mut App, ctx: RenderCtx, area: Rect) {
    app.topology_rect = area;
    if area.width == 0 || area.height == 0 {
        return;
    }
    let p = ctx.p;
    let inner = inset_horizontal(area, 1, 1);
    if inner.width == 0 || inner.height == 0 {
        return;
    }

    let (hdr, body) = split_pane_header(inner);
    let view = app.topology.view(app.topology_view, body);
    let title = match (view, app.mask_ips) {
        (TopologyView::Layered, true) => "Topology · Global · Masked",
        (TopologyView::Layered, false) => "Topology · Global",
        (TopologyView::Local, true) => "Topology · Local · Masked",
        (TopologyView::Local, false) => "Topology · Local",
    };
    let view_hint = match view {
        TopologyView::Layered => " local routes",
        TopologyView::Local => " global map",
    };
    let mut hint = Line::default();
    if app.probe_in_flight {
        hint.push_span("probing · ");
    }
    hint.push_span(Span::styled("v", p.fg_bright));
    hint.push_span(Span::styled(view_hint, p.fg_muted));
    render_pane_header(frame, ctx, hdr, title, hint);
    app.topology.draw(frame.buffer_mut(), body, app, p, view);
}

fn push_latency_block(
    lines: &mut Vec<Line<'static>>,
    title: &str,
    series: Option<&LatencySeries>,
    paused_note: Option<&str>,
    warn_ms: f64,
    p: TuiTheme,
) {
    lines.push(Line::raw(""));
    lines.push(section_heading(title, p));
    if let Some(note) = paused_note {
        lines.push(Line::from(Span::styled(
            format!("  {note}"),
            Style::default().fg(p.fg),
        )));
        return;
    }
    let Some(s) = series.filter(|ser| !ser.samples.is_empty()) else {
        lines.push(Line::from(Span::styled(
            "  collecting live samples...",
            Style::default().fg(p.fg),
        )));
        return;
    };
    let st = s.stats();
    let spark = s.sparkline(34, warn_ms);
    let mut spark_spans = vec![Span::raw("  ")];
    for (ch, kind) in spark {
        let col = match kind {
            SparkSampleKind::Ok => p.ok,
            SparkSampleKind::Warn => p.warn,
            SparkSampleKind::Loss => p.error,
        };
        spark_spans.push(Span::styled(ch.to_string(), Style::default().fg(col)));
    }
    let latest_str = match st.latest_ms {
        Some(ms) => format!("  {}", format_ms(ms)),
        None => "  timeout".to_string(),
    };
    let latest_col = match st.latest_ms {
        Some(ms) if ms >= warn_ms => p.warn,
        Some(_) => p.ok,
        None => p.error,
    };
    spark_spans.push(Span::styled(
        latest_str,
        Style::default().fg(latest_col).add_modifier(Modifier::BOLD),
    ));
    lines.push(Line::from(spark_spans));

    let fmt_opt = |v: Option<f64>| v.map(format_ms).unwrap_or_else(|| "-".to_string());
    let jitter_str = st
        .jitter_ms
        .map(|j| format!("±{}", format_ms(j)))
        .unwrap_or_else(|| "-".to_string());
    lines.push(kv(
        "Min / Avg / Max",
        &format!(
            "{} / {} / {}",
            fmt_opt(st.min_ms),
            fmt_opt(st.avg_ms),
            fmt_opt(st.max_ms)
        ),
        p,
    ));
    lines.push(kv(
        "Jitter / Loss",
        &format!(
            "{jitter_str} · {:.1}% ({}/{} ok)",
            st.loss_pct, st.received, st.total
        ),
        p,
    ));
}

fn push_interface_block(
    lines: &mut Vec<Line<'static>>,
    iface: &InterfaceInfo,
    rate: Option<&InterfaceRateState>,
    mask_ips: bool,
    p: TuiTheme,
) {
    let ip_str = iface
        .ipv4
        .as_deref()
        .map(|ip| private(ip, mask_ips))
        .unwrap_or_else(|| "no ipv4".to_string());
    let mtu_str = iface.mtu.map(|m| format!(" · MTU {m}")).unwrap_or_default();
    let st_col = if iface.up { p.ok } else { p.fg_muted };
    lines.push(Line::from(vec![
        Span::styled(
            format!("{} ", if iface.up { "●" } else { "○" }),
            Style::default().fg(st_col),
        ),
        Span::styled(
            iface.name.clone(),
            Style::default()
                .fg(p.fg_bright)
                .add_modifier(Modifier::BOLD),
        ),
        Span::styled(
            format!(" ({})  {ip_str}{mtu_str}", iface.kind),
            Style::default().fg(p.fg),
        ),
    ]));
    let (rx_rate, tx_rate, rx_spark, tx_spark) = match rate {
        Some(r) => (
            format_rate(r.rx_bps),
            format_rate(r.tx_bps),
            InterfaceRateState::sparkline_bytes(&r.rx_history, 16),
            InterfaceRateState::sparkline_bytes(&r.tx_history, 16),
        ),
        None => (
            "0 B/s".to_string(),
            "0 B/s".to_string(),
            String::new(),
            String::new(),
        ),
    };
    lines.push(Line::from(vec![
        Span::styled("  RX ", Style::default().fg(p.ok)),
        Span::styled(format!("{rx_rate:<12} "), Style::default().fg(p.fg_bright)),
        Span::styled(format!("{rx_spark:<16} "), Style::default().fg(p.ok)),
        Span::styled(
            format!("total {}", format_bytes(iface.rx_bytes)),
            Style::default().fg(p.fg),
        ),
    ]));
    lines.push(Line::from(vec![
        Span::styled("  TX ", Style::default().fg(p.info)),
        Span::styled(format!("{tx_rate:<12} "), Style::default().fg(p.fg_bright)),
        Span::styled(format!("{tx_spark:<16} "), Style::default().fg(p.info)),
        Span::styled(
            format!("total {}", format_bytes(iface.tx_bytes)),
            Style::default().fg(p.fg),
        ),
    ]));
}

pub(super) fn render(frame: &mut Frame, app: &mut App, ctx: RenderCtx, area: Rect) {
    if area.width == 0 || area.height == 0 {
        return;
    }
    let p = ctx.p;
    let bottom_area = if area.height >= 12 {
        let height = if area.height >= 19 && area.width >= 80 {
            app.topology.height(area, app.topology_view)
        } else {
            4
        };
        let [canvas, divider, workspace] = Layout::vertical([
            Constraint::Length(height),
            Constraint::Length(1),
            Constraint::Min(0),
        ])
        .areas(area);
        render_topology_canvas(frame, app, ctx, canvas);
        frame.render_widget(
            Span::styled("─".repeat(divider.width as usize), p.rule),
            divider,
        );
        workspace
    } else {
        area
    };
    let (left, right) = split_workspace(frame, ctx, bottom_area);
    let (lhdr, lbody) = split_pane_header(left);

    let net = &app.snapshot.network;
    let live_rate_hint = if app.herdr_probe_in_flight {
        "probing herdr".to_string()
    } else {
        net.underlay
            .default_iface
            .as_deref()
            .and_then(|d| app.iface_rates.get(d))
            .filter(|r| r.rx_bps >= 1.0 || r.tx_bps >= 1.0)
            .map(|r| format!("↓{} ↑{}", format_rate(r.rx_bps), format_rate(r.tx_bps)))
            .unwrap_or_default()
    };
    render_pane_header(frame, ctx, lhdr, "Network", live_rate_hint);

    let machine = adapters::host_label(
        app,
        if net.machine.is_empty() {
            app.snapshot
                .report
                .checks
                .chezmoi
                .machine
                .as_deref()
                .unwrap_or("host")
        } else {
            net.machine.as_str()
        },
    );

    // Cached masked presentations cover rows and subtitles, not card titles or headings.
    let hide_vpn_name = |card: &ControlCard| app.mask_ips && card.id == "vpn";
    let layout = ListLayout::new(lbody, p);
    let has_connections = app.network_items.iter().any(NetworkItemKind::is_connection);
    let has_herdr = app.network_items.iter().any(NetworkItemKind::is_herdr);
    let has_hosts = app.network_items.iter().any(NetworkItemKind::is_host);
    let est_rows: usize = app
        .network_items
        .iter()
        .map(|k| if k.is_herdr() { 1 } else { 2 })
        .sum::<usize>()
        + usize::from(has_connections)
        + usize::from(has_herdr)
        + usize::from(has_hosts);
    let group_top_gap = est_rows + 2 <= lbody.height as usize;

    let mut items = Vec::with_capacity(app.network_items.len() + 3);
    let mut emitted_connections = false;
    let mut emitted_herdr = false;
    let mut emitted_hosts = false;

    for (idx, kind) in app.network_items.iter().enumerate() {
        if kind.is_connection() && !emitted_connections {
            items.push(layout.group_header("Connections", false));
            emitted_connections = true;
        } else if kind.is_herdr() && !emitted_herdr {
            items.push(
                layout.group_header("Herdr Machines", emitted_connections && group_top_gap),
            );
            emitted_herdr = true;
        } else if kind.is_host() && !emitted_hosts {
            items.push(layout.group_header(
                "Hosts",
                (emitted_connections || emitted_herdr) && group_top_gap,
            ));
            emitted_hosts = true;
        }

        if let NetworkItemKind::HerdrFederation(key) = kind {
            if let Some(entry) = app.snapshot.herdr.entries.iter().find(|e| &e.key == key) {
                let (icon, col, state_lbl) = herdr_state(app, entry, p);
                let origin = entry.origin.label();
                let mut status = vec![Span::styled(state_lbl.to_owned(), col)];
                if layout.content_width() >= 2 + 8 + status[0].width() + 3 + display_width(origin) {
                    status.push(Span::styled(format!(" · {origin}"), p.info));
                }
                let icon = if entry.selected && entry.saved && entry.enabled {
                    "◉"
                } else {
                    icon
                };
                items.push(layout.single_line_row(
                    idx,
                    (icon, col),
                    layout.title(herdr_label(app, entry)),
                    Line::from(status),
                ));
            } else {
                items.push(layout.single_line_row(idx, (" ", p.fg), layout.title(if app.mask_ips { "***" } else { key }), ""));
            }
            continue;
        }

        let (icon, col, state_txt, title, sub) = match kind {
            NetworkItemKind::HerdrFederation(_) => unreachable!(),
            NetworkItemKind::LocalHost => {
                let rate_txt = net
                    .underlay
                    .default_iface
                    .as_deref()
                    .and_then(|d| app.iface_rates.get(d))
                    .filter(|r| r.rx_bps >= 1.0 || r.tx_bps >= 1.0)
                    .map(|r| {
                        format!(
                            "this host · ↓{} ↑{}",
                            format_rate(r.rx_bps),
                            format_rate(r.tx_bps)
                        )
                    })
                    .unwrap_or_else(|| "this host · local interfaces".to_string());
                let (st_lbl, c) = match net.underlay.mode.as_str() {
                    "offline" => ("offline", p.warn),
                    "campus-lan" => ("campus lan", p.ok),
                    _ => ("online", p.ok),
                };
                ("◉", c, st_lbl.to_string(), machine.to_string(), rate_txt)
            }
            NetworkItemKind::Connection(i) if hide_vpn_name(&app.connection_cards[*i]) => {
                let card = &app.connection_cards[*i];
                let (icon, color) = crate::tui::widgets::visual(app, p, card.state);
                (
                    icon,
                    color,
                    card.state_label.clone(),
                    adapters::VPN_TITLE.into(),
                    card.presentation(true).subtitle.clone(),
                )
            }
            NetworkItemKind::Connection(i) => {
                items.push(layout.control_card(idx, &app.connection_cards[*i], app));
                continue;
            }
            NetworkItemKind::Peer(name) => {
                if let Some(peer) = net.peers.iter().find(|pr| pr.name == *name) {
                    let (st, rtt) = classify_peer_visual(app, peer);
                    let (ic, col, state_s) = match st {
                        PeerVisualState::Live => {
                            (app.glyphs.on, p.ok, rtt.map(format_ms).unwrap_or_default())
                        }
                        PeerVisualState::Warn => (
                            app.glyphs.on,
                            p.warn,
                            rtt.map(format_ms).unwrap_or_default(),
                        ),
                        PeerVisualState::Unreachable => {
                            (app.glyphs.warn, p.warn, "unreachable".to_string())
                        }
                        PeerVisualState::Unrouted | PeerVisualState::Pending => {
                            (app.glyphs.off, p.fg_muted, String::new())
                        }
                    };
                    let mut badges: Vec<String> = Vec::new();
                    let route_lbl = semantic_route_label(net, peer.route_class);
                    if !route_lbl.is_empty() {
                        badges.push(route_lbl.to_string());
                    }
                    match peer.mux_state {
                        MuxState::Alive { .. } => badges.push("ssh active".to_string()),
                        MuxState::Stale => badges.push("ssh stale".to_string()),
                        MuxState::None => {}
                    }
                    if !peer.mosh_pids.is_empty() {
                        badges.push(if peer.mosh_pids.len() == 1 {
                            "mosh".to_string()
                        } else {
                            format!("mosh×{}", peer.mosh_pids.len())
                        });
                    }
                    if let Some(badge) = app.herdr_peer_badge(&peer.name) {
                        badges.push(badge.into());
                    }
                    (
                        ic,
                        col,
                        state_s,
                        adapters::host_label(app, &peer.name).into(),
                        badges.join(" · "),
                    )
                } else {
                    (
                        app.glyphs.off,
                        p.fg_muted,
                        String::new(),
                        adapters::host_label(app, name).into(),
                        String::new(),
                    )
                }
            }
        };

        items.push(layout.two_line_card(
            idx,
            (icon, col),
            &title,
            Span::styled(state_txt, col),
            (&sub, p.fg),
        ));
    }
    render_selectable_list(
        frame,
        &mut app.click_targets,
        ctx,
        lbody,
        items,
        app.network_idx,
    );

    let mut lines: Vec<Line<'static>> = Vec::new();
    let title = match app.network_items.get(app.network_idx) {
        Some(NetworkItemKind::LocalHost) => {
            lines.push(kv("Host", machine, p));
            let access_mode = match net.underlay.mode.as_str() {
                "direct" => "direct (public internet)",
                "campus-lan" => "campus-lan (campus network)",
                "vpn" => "vpn (campus SSL VPN)",
                "offline" => "offline",
                other => other,
            };
            lines.push(kv("Network Access", access_mode, p));
            lines.push(kv(
                "Default Route",
                net.underlay.default_iface.as_deref().unwrap_or("none"),
                p,
            ));
            if let Some(row) = adapters::service(app, machine, true) {
                push_rows(&mut lines, &[row], app, p);
            }
            lines.push(Line::raw(""));
            lines.push(section_heading("Network Interfaces & Live Traffic", p));
            if net.underlay.interfaces.is_empty() {
                lines.push(Line::from(Span::styled(
                    "  No active network interfaces detected.",
                    Style::default().fg(p.fg),
                )));
            } else {
                for iface in &net.underlay.interfaces {
                    push_interface_block(
                        &mut lines,
                        iface,
                        app.iface_rates.get(&iface.name),
                        app.mask_ips,
                        p,
                    );
                }
            }
            "Local Interfaces".to_string()
        }
        Some(NetworkItemKind::Connection(i)) => {
            let card = &app.connection_cards[*i];
            push_card(&mut lines, card, app, p);
            push_card_telemetry(&mut lines, card, app, p);
            if hide_vpn_name(card) {
                adapters::VPN_TITLE.into()
            } else {
                card.heading.clone()
            }
        }
        Some(NetworkItemKind::Peer(name)) => {
            if let Some(peer) = net.peers.iter().find(|pr| pr.name == *name) {
                let hide_alias =
                    adapters::mask_host(app, &peer.name) || adapters::mask_host(app, &peer.alias);
                lines.push(kv(
                    "SSH Alias",
                    if hide_alias { "***" } else { &peer.alias },
                    p,
                ));
                lines.push(kv(
                    "Endpoint",
                    &format!("{}:{}", private(&peer.hostname, app.mask_ips), peer.port),
                    p,
                ));
                push_rows(&mut lines, &adapters::peer_rows(peer, app.mask_ips), app, p);
                if let Some(fb) = &peer.fallback_alias {
                    lines.push(kv(
                        "Fallback Alias",
                        if app.mask_ips { "***" } else { fb },
                        p,
                    ));
                }
                if let Some(row) = adapters::service(app, &peer.name, false) {
                    push_rows(&mut lines, &[row], app, p);
                }

                let entries: Vec<_> = app.herdr_entries_for_peer(&peer.name).collect();
                for entry in &entries {
                    let (_, _, state) = herdr_state(app, entry, p);
                    let mut detail = format!("{state} ({})", entry.origin.label());
                    if entries.len() > 1 {
                        detail.push_str(&format!(" · {}", herdr_label(app, entry)));
                    }
                    lines.push(kv("Herdr Machine", &detail, p));
                }

                let paused_note = if peer.via_mesh() && peer.unrouted(net) {
                    Some(match peer.route_detail.as_str() {
                        "mesh0 checking" => "mesh0 checking",
                        "mesh0 unrouted" => "mesh0 unrouted",
                        _ => "mesh0 inactive",
                    })
                } else if peer.campus_paused(&net.underlay.mode) {
                    Some("campus route unavailable")
                } else if peer.probe_ip.is_none() {
                    Some("Indirect route (ping unavailable without direct IP)")
                } else {
                    None
                };
                push_latency_block(
                    &mut lines,
                    "Live RTT Latency",
                    app.latency_history.get(&peer.name),
                    paused_note,
                    warn_rtt_threshold_ms(peer.route_class),
                    p,
                );

                lines.push(Line::raw(""));
                lines.push(section_heading("Active Sessions (SSH & Mosh)", p));
                let mux_str = match &peer.mux_state {
                    MuxState::Alive { pid: Some(pid) } => {
                        format!("active (pid {pid}) — press 'x' to close")
                    }
                    MuxState::Alive { pid: None } => "active — press 'x' to close".to_string(),
                    MuxState::Stale => "stale socket detected — press 'x' to clean".to_string(),
                    MuxState::None => "none".to_string(),
                };
                lines.push(kv("SSH Multiplexer", &mux_str, p));
                if let Some(cp) = &peer.control_path {
                    lines.push(kv("SSH Socket Path", if app.mask_ips { "***" } else { cp }, p));
                }
                let mosh_str = if peer.mosh_pids.is_empty() {
                    "none".to_string()
                } else {
                    let pids = peer
                        .mosh_pids
                        .iter()
                        .map(u32::to_string)
                        .collect::<Vec<_>>()
                        .join(", ");
                    format!("{} active (pid {pids})", peer.mosh_pids.len())
                };
                lines.push(kv("Mosh Clients", &mosh_str, p));
            }
            if adapters::mask_host(app, name) {
                "Peer Telemetry · Edge Relay".into()
            } else {
                "Peer Telemetry".into()
            }
        }
        Some(NetworkItemKind::HerdrFederation(key)) => {
            if let Some(entry) = app.snapshot.herdr.entries.iter().find(|e| &e.key == key) {
                lines.push(section_heading("Remote Terminal (Herdr)", p));
                let summary = if !entry.saved && entry.origin == HerdrOrigin::Fleet {
                    "Discovered from SSH config and host list; press Space to add to Herdr."
                } else if !entry.saved {
                    "Required by this host's config; press Space to add or s to sync."
                } else if entry.enabled {
                    "Saved in Herdr for remote panes (Space to disable, p to test SSH)."
                } else {
                    "Saved in Herdr but disabled (kept as-is by sync; press Space to enable)."
                };
                lines.push(Line::styled(summary, Style::default().fg(p.fg_muted)));
                lines.push(Line::raw(""));
                let label = herdr_label(app, entry);
                lines.push(kv("Label", label, p));
                lines.push(kv("SSH Target", &masked_text(&entry.target, app.mask_ips), p));
                lines.push(kv("Remote Session", &masked_text(&entry.session, app.mask_ips), p));
                lines.push(kv(
                    "Source",
                    match entry.origin {
                        HerdrOrigin::Required => "required by host config (network.herdr.required)",
                        HerdrOrigin::Fleet => "auto-discovered from SSH config + host list",
                        HerdrOrigin::Extra => "manually added in Herdr",
                    },
                    p,
                ));
                let state_desc = if !entry.saved && entry.origin == HerdrOrigin::Fleet {
                    "ready to add (opt-in — press Space)"
                } else if !entry.saved {
                    "not added yet (Space to add, s to sync)"
                } else if entry.enabled {
                    "saved · enabled"
                } else {
                    "saved · disabled (kept by sync)"
                };
                lines.push(kv("State", state_desc, p));
                if let Some(peer) = net.peers.iter().find(|peer| entry.matches_peer(&peer.name)) {
                    let (state, rtt) = classify_peer_visual(app, peer);
                    let live = match state {
                        PeerVisualState::Live | PeerVisualState::Warn => {
                            rtt.map(format_ms).unwrap_or_else(|| "live".into())
                        }
                        PeerVisualState::Unreachable => "unreachable".into(),
                        PeerVisualState::Unrouted => "unrouted".into(),
                        PeerVisualState::Pending => "checking".into(),
                    };
                    let route = private(&peer.route_detail, app.mask_ips);
                    lines.push(kv("Live Route", &format!("{route} · {live}"), p));
                }
                if let Some(id) = &entry.profile_id {
                    lines.push(kv("Profile ID", &masked_text(id, app.mask_ips), p));
                }
                if entry.selected {
                    lines.push(kv("Client Focus", "currently selected endpoint", p));
                }
                if let Some(st) = herdr_status(app, entry) {
                    lines.push(kv("Reachability", st, p));
                } else if entry.saved {
                    lines.push(kv("Reachability", "not probed (press p to probe)", p));
                }
                if let Some(err) = &entry.probe_error {
                    lines.push(Line::from(vec![
                        Span::styled(format!("{:<16} ", "Probe Error"), Style::default().fg(p.fg)),
                        Span::styled(masked_text(err, app.mask_ips), Style::default().fg(p.warn)),
                    ]));
                }

                let h = &app.snapshot.herdr.health;
                lines.push(Line::raw(""));
                lines.push(section_heading("Local Herdr Health", p));
                lines.push(kv(
                    "~/.local/bin",
                    if h.local_bin_symlink_ok {
                        if app.mask_ips { "ok (executable)" } else { h.local_bin_target.as_deref().unwrap_or("ok (executable)") }
                    } else {
                        "missing or broken (run dotfiles sync)"
                    },
                    p,
                ));
                lines.push(kv(
                    "Nav Plugin",
                    if h.plugin_linked && h.plugin_enabled && h.plugin_scrollback_overlay {
                        "dotfiles.herdr-nav enabled (scrollback overlay ready)"
                    } else if !h.plugin_linked {
                        "not linked (run dotfiles sync)"
                    } else if !h.plugin_enabled {
                        "disabled"
                    } else {
                        "outdated (run dotfiles sync)"
                    },
                    p,
                ));

                if !app.mask_ips && let Some(spec) = app
                    .snapshot
                    .data
                    .as_ref()
                    .and_then(|d| d.resolve_target(&entry.target).ok())
                {
                    lines.push(Line::raw(""));
                    lines.push(section_heading("Peer Host Profile", p));
                    lines.push(kv("Role", &spec.description, p));
                    lines.push(kv(
                        "System (/)",
                        if spec.manage_system { "managed" } else { "~ only" },
                        p,
                    ));
                    lines.push(kv("Bundles", &spec.bundles.join(" · "), p));
                    if !spec.docs.is_empty() {
                        lines.push(kv("Skill Doc", &spec.docs, p));
                    }
                }
                format!("Herdr · {label}")
            } else {
                "Herdr Machines".to_string()
            }
        }
        None => "Network".to_string(),
    };

    render_inspector_panel(frame, app, ctx, right, &title, Vec::new(), lines);
}

fn push_card_telemetry(lines: &mut Vec<Line<'static>>, card: &ControlCard, app: &App, p: TuiTheme) {
    if let Some(key) = &card.latency_key {
        push_latency_block(
            lines,
            card.latency_title.as_deref().unwrap_or("RTT"),
            app.latency_history.get(key),
            card.latency_paused_msg.as_deref(),
            card.latency_warn_ms.unwrap_or(f64::INFINITY),
            p,
        );
    }
    if let Some((kind, title)) = &card.interface
        && let Some(iface) = app
            .snapshot
            .network
            .underlay
            .interfaces
            .iter()
            .find(|i| i.kind == *kind)
    {
        lines.push(Line::raw(""));
        lines.push(section_heading(title, p));
        push_interface_block(
            lines,
            iface,
            app.iface_rates.get(&iface.name),
            app.mask_ips,
            p,
        );
    }
}

pub(super) fn handle_key(app: &mut App, code: KeyCode, jobs: &mut Jobs) -> bool {
    match code {
        _ if app.refreshing => return false,
        KeyCode::Char(' ' | 't') | KeyCode::Enter if app.selected_herdr_entry().is_some() => {
            activate_herdr_entry_in_tui(app, jobs);
        }
        KeyCode::Char('R') => {
            if let Some(entry) = app.selected_herdr_entry() {
                if let Some(id) = entry.profile_id.clone() {
                    herdr_command(app, "reconnect", [id]);
                }
            } else {
                app.last_rate_at = None;
                jobs.probe_network(app);
                app.status_msg = Some("Refreshing network telemetry...".into());
            }
        }
        KeyCode::Char('s') => {
            if can_sync_herdr(app) {
                herdr_command(app, "sync", []);
            }
        }
        KeyCode::Char('p') if app.selected_herdr_entry().is_some() => jobs.probe_herdr(app),
        KeyCode::Char(' ' | 't') | KeyCode::Enter if app.selected_card().is_some() => return false,
        KeyCode::Char('p' | ' ' | 't') | KeyCode::Enter => {
            app.status_msg = Some("Probing network peers...".into());
            jobs.probe_network(app);
        }
        KeyCode::Char('x') => {
            if app.network_items.get(app.network_idx).is_some_and(NetworkItemKind::is_herdr) {
                if let Some(entry) = app.selected_herdr_entry()
                    && entry.saved
                    && let Some(id) = entry.profile_id.clone()
                {
                    herdr_command(app, "remove", [id]);
                }
            } else {
                clean_mux_in_tui(app, jobs);
            }
        }
        KeyCode::Char('v') => toggle_topology(app),
        KeyCode::Char('e') => {
            app.status_msg = Some("No editable config file for this item.".into())
        }
        _ => return false,
    }
    true
}

pub(super) fn footer_hints(app: &App) -> Vec<(&'static str, &str)> {
    let mut hints = vec![("j/k", "select")];
    match app.network_items.get(app.network_idx) {
        Some(NetworkItemKind::Connection(_)) => hints.extend(card_hints(app)),
        Some(NetworkItemKind::HerdrFederation(_)) => {
            if let Some(entry) = app.selected_herdr_entry() {
                if !entry.saved {
                    hints.push(("Space", "add"));
                } else {
                    hints.push(("Space", if entry.enabled { "disable" } else { "enable" }));
                    hints.push(("p", "probe"));
                    hints.push(("R", "reconnect"));
                    hints.push(("x", "remove"));
                }
                if can_sync_herdr(app) {
                    hints.push(("s", "sync"));
                }
            }
        }
        Some(NetworkItemKind::LocalHost | NetworkItemKind::Peer(_)) | None => {
            hints.push(("Space", "probe"));
            if app.selected_peer_has_mux() {
                hints.push(("x", "reset ssh"));
            }
        }
    }
    hints.extend_from_slice(&[
        ("v", "view"),
        ("m", if app.mask_ips { "unmask" } else { "mask" }),
        ("r", "refresh"),
    ]);
    hints
}

pub(crate) fn toggle_topology(app: &mut App) {
    app.topology_view = app.topology_view.toggle();
    app.status_msg = Some(match app.topology_view {
        TopologyView::Layered => "Topology view: global layered".to_string(),
        TopologyView::Local => "Topology view: local routes".to_string(),
    });
}

fn can_sync_herdr(app: &App) -> bool {
    app.selected_herdr_entry().is_some() && !app.snapshot.herdr.required_peers.is_empty()
}

fn herdr_label<'a>(app: &App, entry: &'a herdr::HerdrFederationEntry) -> &'a str {
    if app.mask_ips
        && (entry.origin != HerdrOrigin::Required || adapters::mask_host(app, &entry.target) || entry.name != entry.target)
    {
        "***"
    } else {
        adapters::host_label(app, &entry.name)
    }
}

fn herdr_state<'a>(
    app: &App,
    entry: &'a herdr::HerdrFederationEntry,
    p: TuiTheme,
) -> (&'static str, Color, &'a str) {
    let g = app.glyphs;
    if !entry.saved {
        return if entry.origin == HerdrOrigin::Fleet {
            (g.off, p.info, "available")
        } else {
            ("+", p.warn, "not added")
        };
    }
    if !entry.enabled {
        return (g.off, p.fg_muted, "disabled");
    }
    match herdr_status(app, entry) {
        None => (g.on, p.ok, "enabled"),
        Some(st @ ("ready" | "connected" | "online" | "ok")) => (g.on, p.ok, st),
        Some("disabled") => (g.off, p.fg_muted, "disabled"),
        Some(st) => (g.warn, p.warn, st),
    }
}

fn herdr_status<'a>(app: &App, entry: &'a herdr::HerdrFederationEntry) -> Option<&'a str> {
    entry.probe_status.as_deref().map(|status| match status {
        "ready" | "connected" | "online" | "ok" | "disabled" => status,
        _ if app.mask_ips => "unavailable",
        _ => status,
    })
}

fn activate_herdr_entry_in_tui(app: &mut App, jobs: &mut Jobs) {
    let Some(entry) = app.selected_herdr_entry().cloned() else {
        return;
    };
    if !entry.saved {
        herdr_command(app, "add", [entry.target, "--label".into(), entry.name]);
        return;
    }

    let Some(profile_id) = entry.profile_id else {
        return;
    };
    let enable = !entry.enabled;
    let action = if enable { "Enabling" } else { "Disabling" };
    let state = if enable { "enabled" } else { "disabled" };
    let name = entry.name;
    app.show_toast(Toast::private(
        format!("{action} Herdr machine '{name}'..."),
        format!("{action} Herdr machine..."),
    ));
    jobs.change(app, move || match herdr::set_machine_enabled(&profile_id, enable) {
        Ok(()) => Toast::private(format!("Herdr machine '{name}': {state}"), format!("Herdr machine {state}.")),
        Err(err) => Toast::private(format!("Failed to update Herdr machine '{name}': {err}"), "Herdr update failed.".into()),
    });
}

fn herdr_command(app: &mut App, verb: &str, params: impl IntoIterator<Item = String>) {
    let mut args = vec!["network".into(), "herdr".into(), verb.into()];
    args.extend(params);
    app.queue_runtime(format!("dotfiles network herdr {verb}"), args, PauseMode::Always);
}

pub(crate) fn clean_mux_in_tui(app: &mut App, jobs: &mut Jobs) {
    // Capture the exact selection before starting work. Only an explicitly selected peer
    // may have a live session closed; bulk cleanup is always stale-only.
    let selected = match app.network_items.get(app.network_idx) {
        Some(NetworkItemKind::Peer(name)) => Some(name.clone()),
        _ => None,
    };
    let targets: Vec<_> = app
        .snapshot
        .network
        .peers
        .iter()
        .filter(|peer| selected.as_ref().is_none_or(|name| name == &peer.name))
        .filter_map(|peer| {
            Some((
                peer.name.clone(),
                adapters::host_label_for(app, &peer.name, true).to_owned(),
                peer.alias.clone(),
                peer.control_path.clone()?,
            ))
        })
        .collect();
    if let Some(name) = &selected
        && targets.is_empty()
    {
        let message = |name: &str| format!("No SSH ControlPath configured for {name}.");
        app.show_toast(Toast::private(
            message(name),
            message(adapters::host_label_for(app, name, true)),
        ));
        return;
    }
    app.status_msg = Some("Checking SSH mux sockets...".into());
    jobs.run(app, move || {
        let mut cleaned = Vec::new();
        let mut masked = Vec::new();
        let mut states = Vec::new();
        for (name, label, alias, path) in targets {
            let result = network::clean_mux_socket(&alias, &path, selected.is_some());
            let state = network::inspect_control_socket(&alias, &path);
            states.push((name.clone(), state));
            if selected.is_some() {
                let message = |name: &str| match result {
                    MuxCleanResult::Closed => format!("Closed SSH mux master for {name}."),
                    MuxCleanResult::RemovedStale => {
                        format!("Removed stale SSH mux socket for {name}.")
                    }
                    MuxCleanResult::NotPresent => format!("No SSH mux socket present for {name}."),
                    MuxCleanResult::SkippedAlive => format!("Kept active SSH mux for {name}."),
                    MuxCleanResult::Failed => format!("Failed to clean SSH mux socket for {name}."),
                };
                return Update::Mux(states, Toast::private(message(&name), message(&label)));
            }
            if result == MuxCleanResult::RemovedStale {
                cleaned.push(name);
                masked.push(label);
            }
        }
        let message = |cleaned: &[String]| {
            if cleaned.is_empty() {
                "No stale SSH mux sockets found.".to_string()
            } else {
                format!("Removed stale SSH mux socket(s): {}.", cleaned.join(", "))
            }
        };
        Update::Mux(states, Toast::private(message(&cleaned), message(&masked)))
    });
}
