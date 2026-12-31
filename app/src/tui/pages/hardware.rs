use crate::tui::app::App;
use crate::tui::widgets::{
    ListLayout, RenderCtx, card_hints, push_card, render_inspector_panel, render_pane_header,
    render_selectable_list, split_pane_header, split_workspace,
};
use crossterm::event::KeyCode;
use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::text::Line;

pub(super) fn render(frame: &mut Frame, app: &mut App, ctx: RenderCtx, area: Rect) {
    let p = ctx.p;
    let (left, right) = split_workspace(frame, ctx, area);
    let (lhdr, lbody) = split_pane_header(left);

    render_pane_header(
        frame,
        ctx,
        lhdr,
        "Hardware Controls",
        format!("{} controls", app.hardware_cards.len()),
    );

    let layout = ListLayout::new(lbody, p);
    let items = app
        .hardware_cards
        .iter()
        .enumerate()
        .map(|(idx, card)| layout.control_card(idx, card, app))
        .collect();
    render_selectable_list(
        frame,
        &mut app.click_targets,
        ctx,
        lbody,
        items,
        app.hardware_idx,
    );

    let mut lines: Vec<Line<'static>> = Vec::new();
    if let Some(card) = app.selected_card() {
        push_card(&mut lines, card, app, p);
        let title = card.heading(app.mask_ips).to_owned();
        render_inspector_panel(frame, app, ctx, right, &title, Vec::new(), lines);
    }
}

pub(super) fn handle_key(app: &mut App, code: KeyCode) -> bool {
    match code {
        _ if app.refreshing => return false,
        KeyCode::Char('e') => {
            app.status_msg = Some("No editable config file for this item.".into())
        }
        _ => return false,
    }
    true
}

pub(super) fn footer_hints(app: &App) -> Vec<(&'static str, &str)> {
    let mut hints = vec![("j/k", "select")];
    hints.extend(card_hints(app));
    hints.push(("r", "refresh"));
    hints
}
