pub(crate) mod agents;
pub(crate) mod hardware;
pub(crate) mod machines;
pub(crate) mod network;
pub(crate) mod safety;
pub(crate) mod software;
pub(crate) mod themes;

use super::{
    app::{App, Tab},
    jobs::Jobs,
    widgets::RenderCtx,
};
use crossterm::event::{KeyCode, KeyModifiers};
use ratatui::{Frame, layout::Rect};

pub(crate) fn render(frame: &mut Frame, app: &mut App, ctx: RenderCtx, area: Rect) {
    match app.tab {
        Tab::Network => network::render(frame, app, ctx, area),
        Tab::Hardware => hardware::render(frame, app, ctx, area),
        Tab::Machines => machines::render(frame, app, ctx, area),
        Tab::Safety => safety::render(frame, app, ctx, area),
        Tab::Software => software::render(frame, app, ctx, area),
        Tab::Agents => agents::render(frame, app, ctx, area),
        Tab::Themes => themes::render(frame, app, ctx, area),
    }
}

pub(crate) fn handle_key(
    app: &mut App,
    code: KeyCode,
    mods: KeyModifiers,
    jobs: &mut Jobs,
) -> bool {
    match app.tab {
        Tab::Network => network::handle_key(app, code, jobs),
        Tab::Hardware => hardware::handle_key(app, code),
        Tab::Machines => machines::handle_key(app, code),
        Tab::Safety => safety::handle_key(app, code),
        Tab::Software => {
            let pending_z = app.pending_z.take();
            software::handle_key(app, code, mods, pending_z)
        }
        Tab::Agents => agents::handle_key(app, code),
        Tab::Themes => themes::handle_key(app, code, jobs),
    }
}

pub(crate) fn footer_hints(app: &App) -> Vec<(&'static str, &str)> {
    match app.tab {
        Tab::Network => network::footer_hints(app),
        Tab::Hardware => hardware::footer_hints(app),
        Tab::Machines => machines::footer_hints(app),
        Tab::Safety => safety::footer_hints(app),
        Tab::Software => software::footer_hints(app),
        Tab::Agents => agents::footer_hints(app),
        Tab::Themes => themes::footer_hints(app),
    }
}

fn start_filter(app: &mut App) {
    let list = app.browser_mut();
    list.before_search.get_or_insert(list.index);
    app.filter_active = true;
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::doctor::build_bootstrap_snapshot;
    use crate::tui::handle_key as dispatch;
    use KeyCode::{Char, Enter};
    use KeyModifiers as Mods;

    #[test]
    fn software_chords_respect_modal_input_and_cancel_on_intervening_keys() {
        let mut app = App::new(build_bootstrap_snapshot());
        app.set_tab(Tab::Software);
        let mut jobs = Jobs::default();
        let mut press = |app: &mut App, key, mods| dispatch(app, key, mods, &mut jobs);

        app.refreshing = true;
        press(&mut app, Char('/'), Mods::NONE);
        press(&mut app, Char('z'), Mods::NONE);
        press(&mut app, Char('M'), Mods::SHIFT);
        assert_eq!(app.software.query, "zM");
        press(&mut app, Enter, Mods::NONE);
        press(&mut app, Char('z'), Mods::NONE);
        press(&mut app, Char('R'), Mods::SHIFT);
        assert!(app.library.focused);
        assert!(app.software.query.is_empty());

        press(&mut app, Char(']'), Mods::NONE);
        press(&mut app, Char('z'), Mods::NONE);
        press(&mut app, Char('g'), Mods::NONE);
        assert!(app.pending_z.is_none() && app.pending_g.is_some());
        press(&mut app, Char('a'), Mods::NONE);
        assert!(!app.library.focused);
        press(&mut app, Char('z'), Mods::CONTROL);
        assert!(app.pending_z.is_none());

        app.show_help = true;
        press(&mut app, Char('z'), Mods::NONE);
        assert!(app.pending_z.is_none());
        press(&mut app, Char('c'), Mods::CONTROL);
        assert!(app.should_quit);
    }

    #[test]
    fn refreshing_keeps_page_navigation_but_blocks_actions() {
        let mut app = App::new(build_bootstrap_snapshot());
        let mut jobs = Jobs::default();
        app.refreshing = true;
        for (tab, navigation, actions) in [
            (Tab::Software, "[]/", "uUf"),
            (Tab::Agents, "/", "xS"),
            (Tab::Machines, "[]", "e"),
            (Tab::Network, "", " tRspxve"),
            (Tab::Hardware, "", "e"),
            (Tab::Safety, "", "sudcx"),
            (Tab::Themes, "", "p"),
        ] {
            app.tab = tab;
            if tab == Tab::Agents {
                assert!(handle_key(&mut app, Enter, Mods::NONE, &mut jobs));
                assert!(app.jail_panel.focused);
                app.move_down();
                assert!(!app.jail_panel.focused);
            }
            for key in actions.chars().map(Char).chain([Enter]) {
                assert!(
                    !handle_key(&mut app, key, Mods::NONE, &mut jobs),
                    "{tab:?} {key:?}"
                );
            }
            for key in navigation.chars().map(Char) {
                assert!(
                    handle_key(&mut app, key, Mods::NONE, &mut jobs),
                    "{tab:?} {key:?}"
                );
            }
            app.filter_active = false;
        }
        assert!(app.pending_action.is_none());
        assert!(!app.request_upgrade_probe);
    }
}
