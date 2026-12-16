use crate::tui::theme::parse_hex;
use ratatui::style::Color;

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

    let mut app = App::new(build_snapshot());
    assert_eq!(app.tab, Tab::Network);
    for tab in Tab::ALL {
        app.set_tab(tab);
        let iterations = match tab {
            Tab::Network => app.network_items.len().max(1),
            Tab::Hardware => app.hardware_cards.len().max(1),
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
                terminal
                    .draw(|f| ui::render(f, &mut app))
                    .expect("render tab");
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
    terminal
        .draw(|f| ui::render(f, &mut app))
        .expect("render 80x24 nf");
    let row0: String = (0..80)
        .map(|x| terminal.backend().buffer()[(x, 0)].symbol())
        .collect();
    for &(tab, start, end) in &app.visible_tab_bounds {
        assert!(
            row0.contains(tab.label()),
            "rendered row0 missing {tab:?}: {row0}"
        );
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

fn screen(app: &mut super::App) -> Vec<String> {
    let mut term = ratatui::Terminal::new(ratatui::backend::TestBackend::new(150, 42)).unwrap();
    term.draw(|f| super::ui::render(f, app)).unwrap();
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
fn dynamic_tabs_match_numbers_cycles_and_mouse_cells() {
    use super::{App, Tab};
    use crossterm::event::KeyCode::*;
    let mut app = App::new(crate::doctor::build_bootstrap_snapshot());
    app.has_nerd_icons = false;
    app.glyphs = crate::ui::Glyphs::for_nerd_font(false);
    for desktop in [true, false] {
        let mut next = app.snapshot.clone();
        let h = &mut next.host;
        h.desktop_selected = desktop;
        h.keymap.installed = false;
        h.keymap.config_present = false;
        h.dgpu = None;
        h.refresh = None;
        h.battery = None;
        h.logid = None;
        app.update_snapshot(next, None);
        let tabs = app.visible_tabs();
        assert_eq!(app.tab, Tab::Network);
        assert_eq!(tabs.len(), if desktop { 6 } else { 5 });
        assert_eq!(tabs.contains(&Tab::Hardware), desktop);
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
        if desktop {
            app.set_tab(Tab::Hardware);
        } else {
            press(&mut app, Char('1'));
            press(&mut app, Char('6'));
            assert_eq!(app.tab, Tab::Network);
        }
    }
}

#[test]
fn builtin_reports_keep_all_controls_and_foreground_modes() {
    use super::{App, PauseMode, PendingAction, Tab};
    use crate::{host, network};
    use crossterm::event::KeyCode::Char;
    let mut snap = super::tests::mesh_fixture();
    snap.host = host::collect_bootstrap_report(&["desktop".into(), "laptop".into()]);
    snap.host.dgpu.as_mut().unwrap().helper_present = true;
    snap.host.battery.as_mut().unwrap().available = true;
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
    for (i, key, mode) in [
        (0, 'e', PauseMode::Never),
        (1, ' ', PauseMode::Always),
        (2, 't', PauseMode::Never),
        (3, 'a', PauseMode::Always),
        (4, 'R', PauseMode::Never),
    ] {
        app.hardware_idx = i;
        let panel = screen(&mut app).join("\n");
        assert!(panel.contains(&app.hardware_cards[i].heading));
        press(&mut app, Char(key));
        let PendingAction::RunCommand { pause, .. } = app.pending_action.take().unwrap();
        assert_eq!(pause, mode);
    }
    app.set_tab(Tab::Network);
    for i in 0..4 {
        app.network_idx = i;
        let card = app.connection_cards[i].clone();
        let raw = screen(&mut app).join("\n");
        assert!(raw.contains(&card.heading));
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
    let PendingAction::RunCommand { args, pause, .. } = app.pending_action.take().unwrap();
    assert_eq!(args, ["network", "alma", "pair"]);
    assert_eq!(pause, PauseMode::Always);
}

#[test]
fn serialized_cards_drive_both_panels_shortcuts_and_mask() {
    use super::{App, PauseMode, PendingAction, Tab, cards::*};
    use crossterm::event::KeyCode::{Char, Enter};
    let mut snap = super::tests::relay_fixture();
    snap.host.desktop_selected = true;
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
            let PendingAction::RunCommand { label, pause, .. } = app.pending_action.take().unwrap();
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
