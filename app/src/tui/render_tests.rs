use crate::tui::theme::parse_hex;
use ratatui::style::Color;

#[test]
fn hex_parser_works() {
    assert_eq!(parse_hex("#eb6f92"), Some(Color::Rgb(0xeb, 0x6f, 0x92)));
    assert_eq!(parse_hex("#191724"), Some(Color::Rgb(0x19, 0x17, 0x24)));
    assert_eq!(parse_hex("invalid"), None);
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
