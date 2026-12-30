use crate::tui::app::{App, PauseMode};
use crate::tui::jobs::Jobs;
use crate::tui::widgets::{
    ListLayout, RenderCtx, kv, render_inspector_panel, render_pane_header, render_selectable_list,
    section_heading, split_pane_header, split_workspace,
};
use crossterm::event::KeyCode;
use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};

pub(super) fn render(frame: &mut Frame, app: &mut App, ctx: RenderCtx, area: Rect) {
    let p = ctx.p;
    let (left, right) = split_workspace(frame, ctx, area);
    let (lhdr, lbody) = split_pane_header(left);

    render_pane_header(
        frame,
        ctx,
        lhdr,
        "Theme Studio",
        format!("{} variants", app.themes.len()),
    );

    let layout = ListLayout::new(lbody, p);
    let items = app
        .themes
        .iter()
        .enumerate()
        .map(|(i, item)| {
            let marker = if item.active { app.glyphs.on } else { " " };
            let mode = &item.spec.appearance;
            let mode_col = if mode == "light" { p.warn } else { p.info };
            layout.two_line_card(
                i,
                (marker, p.ok),
                &item.slug,
                Span::styled(mode.clone(), mode_col),
                (&item.spec.description, p.fg),
            )
        })
        .collect();
    render_selectable_list(
        frame,
        &mut app.click_targets,
        ctx,
        lbody,
        items,
        app.theme_idx,
    );

    let mut lines: Vec<Line<'static>> = Vec::new();
    if let Some(item) = app.themes.get(app.theme_idx) {
        let s = &item.spec;
        lines.push(Line::styled(
            "Preview palette and prompt; press Space or Enter to apply across managed apps.",
            Style::default().fg(p.fg_muted),
        ));
        lines.push(Line::raw(""));
        lines.push(kv("Variant", &item.slug, p));
        lines.push(kv("Scheme", &s.scheme, p));
        lines.push(kv("Appearance", &s.appearance, p));
        lines.push(kv(
            "Targets",
            app.snapshot
                .data
                .as_ref()
                .and_then(|d| d.theme_targets.as_deref())
                .unwrap_or("kitty · tmux · fzf · starship · nvim · btop · zathura · herdr"),
            p,
        ));
        lines.push(Line::raw(""));
        lines.push(section_heading("Palette", p));

        let swatches = [
            ("bg", p.bg),
            ("surface", p.surface),
            ("bright", p.fg_bright),
            ("fg", p.fg),
            ("muted", p.fg_muted),
            ("rule", p.rule),
            ("primary", p.primary),
            ("accent", p.accent),
            ("info", p.info),
            ("vcs", p.vcs),
            ("warn", p.warn),
            ("error", p.error),
        ];
        for chunk in swatches.chunks(2) {
            let mut spans = Vec::new();
            for &(label, col) in chunk {
                let Color::Rgb(r, g, b) = col else { continue };
                let hex = format!("#{r:02x}{g:02x}{b:02x}");
                spans.push(Span::styled("███ ", Style::default().fg(col)));
                spans.push(Span::styled(
                    format!("{label:<8}"),
                    Style::default().fg(p.fg_bright),
                ));
                spans.push(Span::styled(
                    format!("{hex:<10}"),
                    Style::default().fg(p.fg),
                ));
            }
            lines.push(Line::from(spans));
        }

        lines.push(Line::raw(""));
        lines.push(section_heading("Prompt Preview", p));
        let user_host = format!(
            "{}@{} ",
            app.preview_user,
            app.snapshot
                .report
                .checks
                .chezmoi
                .machine
                .as_deref()
                .unwrap_or("host")
        );
        lines.push(Line::from(vec![
            Span::styled(
                user_host,
                Style::default().fg(p.accent).add_modifier(Modifier::BOLD),
            ),
            Span::styled(
                "~/dotfiles ",
                Style::default().fg(p.info).add_modifier(Modifier::BOLD),
            ),
            Span::styled("main ", Style::default().fg(p.vcs)),
            Span::styled("pixi ", Style::default().fg(p.accent)),
            Span::styled(
                "❯ ",
                Style::default().fg(p.accent).add_modifier(Modifier::BOLD),
            ),
            Span::styled("dotfiles doctor", Style::default().fg(p.fg_bright)),
        ]));

        lines.push(Line::raw(""));
        lines.push(section_heading("CLI Sample", p));
        lines.push(Line::from(vec![
            Span::styled(format!("{}  ", app.glyphs.ok), Style::default().fg(p.ok)),
            Span::styled(
                "chezmoi     ",
                Style::default()
                    .fg(p.fg_bright)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled("clean", Style::default().fg(p.fg)),
        ]));
        lines.push(Line::from(vec![
            Span::styled(
                format!("{}  ", app.glyphs.warn),
                Style::default().fg(p.warn),
            ),
            Span::styled(
                "toolchain   ",
                Style::default().fg(p.warn).add_modifier(Modifier::BOLD),
            ),
            Span::styled("1 update available", Style::default().fg(p.fg)),
        ]));
        lines.push(Line::from(vec![
            Span::styled(
                format!("{}  ", app.glyphs.err),
                Style::default().fg(p.error),
            ),
            Span::styled(
                "secrets     ",
                Style::default().fg(p.error).add_modifier(Modifier::BOLD),
            ),
            Span::styled("permission check", Style::default().fg(p.fg)),
        ]));
    } else {
        lines.push(Line::from(Span::styled(
            "No theme metadata loaded from chezmoi.",
            Style::default().fg(p.warn),
        )));
    }

    let preview_title = if app.is_previewing_other_theme() {
        "Live Preview (Unsaved)"
    } else {
        "Active Palette"
    };
    render_inspector_panel(frame, app, ctx, right, preview_title, Vec::new(), lines);
}

pub(super) fn handle_key(app: &mut App, code: KeyCode, jobs: &mut Jobs) -> bool {
    match code {
        _ if app.refreshing => return false,
        KeyCode::Enter => {
            if let Some(item) = app.themes.get(app.theme_idx) {
                jobs.apply_theme(app, item.slug.clone());
            }
        }
        KeyCode::Char('p') => {
            if let Some(item) = app.themes.get(app.theme_idx) {
                app.queue_runtime(
                    format!("theme --dry-run {}", item.slug),
                    vec!["theme".into(), "--dry-run".to_string(), item.slug.clone()],
                    PauseMode::Always,
                );
            }
        }
        _ => return false,
    }
    true
}

pub(super) fn footer_hints(_app: &App) -> Vec<(&'static str, &str)> {
    vec![
        ("j/k", "preview"),
        ("Enter", "apply"),
        ("p", "dry-run"),
        ("r", "refresh"),
    ]
}
