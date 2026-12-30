use crate::tui::theme::TuiTheme;
use crate::ui::Glyphs;
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MachineDocPage {
    pub slug: String,
    pub label: String,
    pub rel_path: String,
    pub abs_path: PathBuf,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MachineDocAvailability {
    Available(Vec<MachineDocPage>),
    NoSkillDocs,
    EncryptedUnavailable,
}

/// Keep the curated order first, then append local task pages from both roots.
pub fn discover_machine_docs(
    home: &Path,
    machine: &str,
    primary_doc_rel: &str,
) -> MachineDocAvailability {
    let skill = Path::new(".agents/skills/machines");
    let refs = skill.join("references");
    let personal = Path::new(".local/share/dotfiles/personal");
    let primary = Path::new(primary_doc_rel.trim());
    let mut pages = Vec::new();
    let mut seen = BTreeSet::new();
    let mut add = |rel: PathBuf, slug: String, label: String| {
        let Some(root) = [&*refs, personal]
            .into_iter()
            .find(|root| rel.starts_with(root))
        else {
            return;
        };
        let Ok(abs_path) = home.join(&rel).canonicalize() else {
            return;
        };
        if !abs_path.starts_with(home.join(root))
            || !abs_path.extension().is_some_and(|ext| ext.eq_ignore_ascii_case("md"))
            || !abs_path.is_file()
            || !seen.insert(rel.clone())
        {
            return;
        }
        pages.push(MachineDocPage {
            slug,
            label,
            rel_path: rel.to_string_lossy().into_owned(),
            abs_path,
        });
    };

    add(primary.to_owned(), "overview".into(), "Overview".into());
    let overview = format!("{machine}.md");
    add(
        personal.join(&overview),
        "overview".into(),
        "Personal".into(),
    );
    if let Ok(content) = fs::read_to_string(home.join(skill).join("SKILL.md")) {
        for (label, target) in parse_skill_table_links(&content, machine) {
            let rel = skill.join(target);
            if let Some(name) = rel.file_name().and_then(|s| s.to_str()) {
                let slug = slug_from_filename(name, machine);
                add(rel, slug, format_tab_label(&label));
            }
        }
    }

    let prefix = format!("{machine}-");
    for root in [&*refs, personal] {
        let Ok(entries) = fs::read_dir(home.join(root)) else {
            continue;
        };
        let mut names: Vec<_> = entries
            .flatten()
            .filter_map(|entry| entry.file_name().into_string().ok())
            .filter(|name| name.starts_with(&prefix) && name.ends_with(".md"))
            .collect();
        names.sort();
        for name in names {
            let slug = slug_from_filename(&name, machine);
            let label = format_tab_label(&slug.replace('-', " "));
            add(root.join(name), slug, label);
        }
    }

    if !pages.is_empty() {
        MachineDocAvailability::Available(pages)
    } else if primary.as_os_str().is_empty() {
        MachineDocAvailability::NoSkillDocs
    } else {
        MachineDocAvailability::EncryptedUnavailable
    }
}

pub fn discover_shared_network_docs(home: &Path) -> MachineDocAvailability {
    let skill_dir = home.join(".agents/skills/machines");
    let refs_dir = skill_dir.join("references");
    let primary_abs = refs_dir.join("network.md");
    if !primary_abs.is_file() {
        return MachineDocAvailability::EncryptedUnavailable;
    }

    let mut pages = Vec::new();
    let mut seen_files: BTreeSet<String> = BTreeSet::new();

    let skill_md = skill_dir.join("SKILL.md");
    if let Ok(content) = fs::read_to_string(&skill_md) {
        for (raw_task, link_target) in parse_shared_table_links(&content) {
            let candidate = skill_dir.join(&link_target);
            if !candidate.is_file() {
                continue;
            }
            let Some(fname) = candidate.file_name().and_then(|s| s.to_str()) else {
                continue;
            };
            if !seen_files.insert(fname.to_string()) {
                continue;
            }
            let slug = shared_slug_from_filename(fname);
            let label = shared_tab_label(fname, &raw_task);
            pages.push(MachineDocPage {
                slug,
                label,
                rel_path: format!(".agents/skills/machines/{link_target}"),
                abs_path: candidate,
            });
        }
    }

    if seen_files.insert("network.md".to_string()) {
        pages.insert(
            0,
            MachineDocPage {
                slug: "network".to_string(),
                label: "Routes & Mesh".to_string(),
                rel_path: ".agents/skills/machines/references/network.md".to_string(),
                abs_path: primary_abs,
            },
        );
    }

    if let Ok(entries) = fs::read_dir(&refs_dir) {
        let mut extras: Vec<(String, PathBuf)> = entries
            .flatten()
            .filter_map(|entry| {
                let path = entry.path();
                if !path.is_file() {
                    return None;
                }
                let fname = path.file_name()?.to_str()?.to_string();
                if fname.starts_with("network-") && fname.ends_with(".md") {
                    Some((fname, path))
                } else {
                    None
                }
            })
            .collect();
        extras.sort_by(|a, b| a.0.cmp(&b.0));

        for (fname, path) in extras {
            if !seen_files.insert(fname.clone()) {
                continue;
            }
            let slug = shared_slug_from_filename(&fname);
            let label = shared_tab_label(&fname, &slug.replace('-', " "));
            pages.push(MachineDocPage {
                slug,
                label,
                rel_path: format!(".agents/skills/machines/references/{fname}"),
                abs_path: path,
            });
        }
    }

    MachineDocAvailability::Available(pages)
}

/// Extract `(task_desc, relative_path)` entries from the `| Shared task | Reference |` table in `SKILL.md`.
pub fn parse_shared_table_links(skill_md: &str) -> Vec<(String, String)> {
    let mut out = Vec::new();
    let mut in_shared_table = false;
    for line in skill_md.lines() {
        let trimmed = line.trim();
        if !trimmed.starts_with('|') {
            in_shared_table = false;
            continue;
        }
        let cols: Vec<&str> = trimmed
            .trim_matches('|')
            .split('|')
            .map(str::trim)
            .collect();
        if cols.len() < 2 {
            continue;
        }
        if cols[0].eq_ignore_ascii_case("Shared task") {
            in_shared_table = true;
            continue;
        }
        if !in_shared_table {
            continue;
        }
        if cols[0].chars().all(|c| matches!(c, '-' | ':' | ' ')) {
            continue;
        }
        let task = cols[0];
        let mut rest = cols[1];
        while let Some(open_b) = rest.find('[') {
            let after_b = &rest[open_b + 1..];
            let Some(close_b) = after_b.find("](") else {
                break;
            };
            let after_p = &after_b[close_b + 2..];
            let Some(close_p) = after_p.find(')') else {
                break;
            };
            let target = after_p[..close_p].trim();
            if !target.is_empty() {
                out.push((task.to_string(), target.to_string()));
            }
            rest = &after_p[close_p + 1..];
        }
    }
    out
}

fn shared_slug_from_filename(fname: &str) -> String {
    let stem = fname.strip_suffix(".md").unwrap_or(fname);
    stem.strip_prefix("network-").unwrap_or(stem).to_string()
}

fn shared_tab_label(fname: &str, fallback: &str) -> String {
    match fname {
        "network.md" => "Routes & Mesh".to_string(),
        "network-proxy.md" => "Proxy".to_string(),
        "network-vpn.md" => "VPN".to_string(),
        _ => format_tab_label(fallback),
    }
}

/// Extract `(label, relative_path)` markdown links from the `| <machine> | ... |` row in `SKILL.md`.
pub fn parse_skill_table_links(skill_md: &str, machine: &str) -> Vec<(String, String)> {
    let mut out = Vec::new();
    for line in skill_md.lines() {
        let trimmed = line.trim();
        if !trimmed.starts_with('|') {
            continue;
        }
        let cols: Vec<&str> = trimmed
            .trim_matches('|')
            .split('|')
            .map(str::trim)
            .collect();
        if cols.len() < 2 {
            continue;
        }
        let host_col = cols[0].trim_matches('`').trim();
        if !host_col.eq_ignore_ascii_case(machine) {
            continue;
        }
        let mut rest = cols[1];
        while let Some(open_b) = rest.find('[') {
            let after_b = &rest[open_b + 1..];
            let Some(close_b) = after_b.find("](") else {
                break;
            };
            let label = after_b[..close_b].trim();
            let after_p = &after_b[close_b + 2..];
            let Some(close_p) = after_p.find(')') else {
                break;
            };
            let target = after_p[..close_p].trim();
            if !label.is_empty() && !target.is_empty() {
                out.push((label.to_string(), target.to_string()));
            }
            rest = &after_p[close_p + 1..];
        }
    }
    out
}

fn slug_from_filename(fname: &str, machine: &str) -> String {
    let stem = fname.strip_suffix(".md").unwrap_or(fname);
    let prefix = format!("{machine}-");
    stem.strip_prefix(&prefix).unwrap_or(stem).to_string()
}

fn format_tab_label(raw: &str) -> String {
    let mut parts: Vec<String> = Vec::new();
    for (i, word) in raw.split_whitespace().enumerate() {
        if i > 0 && word.eq_ignore_ascii_case("and") {
            parts.push("&".to_string());
            continue;
        }
        let mut chars = word.chars();
        if let Some(first) = chars.next() {
            let mut titled = String::new();
            for c in first.to_uppercase() {
                titled.push(c);
            }
            titled.push_str(chars.as_str());
            parts.push(titled);
        }
    }
    if parts.is_empty() {
        raw.to_string()
    } else {
        parts.join(" ")
    }
}

/// Render a Markdown document into styled Ratatui lines for the inspector panel.
pub fn render_markdown_lines(content: &str, p: TuiTheme, g: Glyphs) -> Vec<Line<'static>> {
    let raw_lines: Vec<&str> = content.lines().collect();
    let mut out: Vec<Line<'static>> = Vec::new();
    let mut idx = 0usize;

    // Skip optional YAML frontmatter (`---` ... `---`) at the very top.
    if raw_lines.first().is_some_and(|l| l.trim() == "---") {
        let mut end = 1usize;
        while end < raw_lines.len() {
            if raw_lines[end].trim() == "---" {
                idx = end + 1;
                break;
            }
            end += 1;
        }
    }

    let mut in_code_block = false;
    while idx < raw_lines.len() {
        let line = raw_lines[idx];
        let trimmed = line.trim();

        // Fenced code blocks.
        if let Some(fence_rest) = trimmed.strip_prefix("```") {
            if !in_code_block {
                in_code_block = true;
                let lang = fence_rest.trim();
                if !lang.is_empty() {
                    out.push(Line::from(vec![
                        Span::styled("┌ ", Style::default().fg(p.rule)),
                        Span::styled(lang.to_string(), Style::default().fg(p.info)),
                    ]));
                }
            } else {
                in_code_block = false;
            }
            idx += 1;
            continue;
        }

        if in_code_block {
            out.push(Line::from(vec![
                Span::styled("│ ", Style::default().fg(p.rule)),
                Span::styled(line.to_string(), Style::default().fg(p.vcs)),
            ]));
            idx += 1;
            continue;
        }

        // Blank lines: collapse consecutive blanks cleanly.
        if trimmed.is_empty() {
            if !out.is_empty() && !line_is_blank(out.last()) {
                out.push(Line::raw(""));
            }
            idx += 1;
            continue;
        }

        // Markdown tables (header + separator row).
        if trimmed.starts_with('|')
            && idx + 1 < raw_lines.len()
            && is_table_separator(raw_lines[idx + 1])
        {
            let mut table_rows: Vec<Vec<String>> = Vec::new();
            table_rows.push(split_table_row(trimmed));
            idx += 2; // skip header + separator
            while idx < raw_lines.len() {
                let row_trim = raw_lines[idx].trim();
                if !row_trim.starts_with('|') {
                    break;
                }
                table_rows.push(split_table_row(row_trim));
                idx += 1;
            }
            render_table(&table_rows, p, &mut out);
            continue;
        }

        // Horizontal rule.
        if trimmed.len() >= 3
            && (trimmed.chars().all(|c| c == '-' || c == ' ')
                || trimmed.chars().all(|c| c == '─' || c == ' '))
            && trimmed.contains('-')
        {
            out.push(Line::from(Span::styled(
                "────────────────────────────────────────",
                Style::default().fg(p.rule),
            )));
            idx += 1;
            continue;
        }

        // Headings (`#`, `##`, `###`).
        if let Some(h1) = trimmed.strip_prefix("# ") {
            if !out.is_empty() && !line_is_blank(out.last()) {
                out.push(Line::raw(""));
            }
            out.push(Line::from(Span::styled(
                h1.trim().to_string(),
                Style::default().fg(p.accent).add_modifier(Modifier::BOLD),
            )));
            idx += 1;
            continue;
        }
        if let Some(h2) = trimmed.strip_prefix("## ") {
            if !out.is_empty() && !line_is_blank(out.last()) {
                out.push(Line::raw(""));
            }
            out.push(Line::from(Span::styled(
                h2.trim().to_string(),
                Style::default().fg(p.accent).add_modifier(Modifier::BOLD),
            )));
            idx += 1;
            continue;
        }
        if let Some(h3) = trimmed.strip_prefix("### ") {
            if !out.is_empty() && !line_is_blank(out.last()) {
                out.push(Line::raw(""));
            }
            out.push(Line::from(Span::styled(
                h3.trim().to_string(),
                Style::default().fg(p.vcs).add_modifier(Modifier::BOLD),
            )));
            idx += 1;
            continue;
        }
        if let Some(h4) = trimmed.strip_prefix("#### ") {
            out.push(Line::from(Span::styled(
                h4.trim().to_string(),
                Style::default().fg(p.info).add_modifier(Modifier::BOLD),
            )));
            idx += 1;
            continue;
        }

        // Blockquotes.
        if let Some(q) = trimmed.strip_prefix("> ") {
            let mut spans = vec![Span::styled("▎ ", Style::default().fg(p.info))];
            spans.extend(parse_inline_spans(q, Style::default().fg(p.fg), p));
            out.push(Line::from(spans));
            idx += 1;
            continue;
        }

        // Unordered list items (preserving leading indent).
        let indent_len = line.len() - line.trim_start_matches(' ').len();
        let unindented = &line[indent_len..];
        if let Some(item_body) = unindented
            .strip_prefix("- ")
            .or_else(|| unindented.strip_prefix("* "))
        {
            let indent = " ".repeat((indent_len / 2) * 2);
            let bullet = if indent_len == 0 { g.step } else { "·" };
            let mut spans = vec![
                Span::raw(indent),
                Span::styled(format!("{bullet} "), Style::default().fg(p.accent)),
            ];
            spans.extend(parse_inline_spans(item_body, Style::default().fg(p.fg_bright), p));
            out.push(Line::from(spans));
            idx += 1;
            continue;
        }

        // Ordered list items (`1. foo`).
        if let Some((num_prefix, rest)) = split_ordered_list(unindented) {
            let indent = " ".repeat((indent_len / 2) * 2);
            let mut spans = vec![
                Span::raw(indent),
                Span::styled(
                    format!("{num_prefix} "),
                    Style::default().fg(p.accent).add_modifier(Modifier::BOLD),
                ),
            ];
            spans.extend(parse_inline_spans(rest, Style::default().fg(p.fg_bright), p));
            out.push(Line::from(spans));
            idx += 1;
            continue;
        }

        // Plain paragraph line with inline markdown spans.
        out.push(Line::from(parse_inline_spans(
            trimmed,
            Style::default().fg(p.fg_bright),
            p,
        )));
        idx += 1;
    }

    // Trim trailing blank lines.
    while line_is_blank(out.last()) {
        out.pop();
    }
    out
}

fn line_is_blank(line: Option<&Line<'static>>) -> bool {
    match line {
        None => false,
        Some(l) => l.spans.iter().all(|s| s.content.trim().is_empty()),
    }
}

fn split_ordered_list(s: &str) -> Option<(&str, &str)> {
    let dot = s.find(". ")?;
    if dot == 0 || dot > 3 {
        return None;
    }
    if s[..dot].chars().all(|c| c.is_ascii_digit()) {
        Some((&s[..=dot], &s[dot + 2..]))
    } else {
        None
    }
}

fn is_table_separator(line: &str) -> bool {
    let t = line.trim();
    if !t.starts_with('|') {
        return false;
    }
    let cells = split_table_row(t);
    !cells.is_empty()
        && cells.iter().all(|c| {
            let ct = c.trim();
            !ct.is_empty() && ct.chars().all(|ch| matches!(ch, '-' | ':' | ' ')) && ct.contains('-')
        })
}

fn split_table_row(line: &str) -> Vec<String> {
    line.trim()
        .trim_matches('|')
        .split('|')
        .map(|c| c.trim().to_string())
        .collect()
}

fn render_table(rows: &[Vec<String>], p: TuiTheme, out: &mut Vec<Line<'static>>) {
    if rows.is_empty() {
        return;
    }
    let col_count = rows.iter().map(Vec::len).max().unwrap_or(0);
    if col_count == 0 {
        return;
    }
    let mut widths = vec![0usize; col_count];
    for row in rows {
        for (c, cell) in row.iter().enumerate() {
            let plain = strip_inline_markers(cell);
            widths[c] = widths[c].max(plain.chars().count()).min(28);
        }
    }

    for (r_idx, row) in rows.iter().enumerate() {
        let mut spans: Vec<Span<'static>> = Vec::new();
        for (c, &w) in widths.iter().enumerate() {
            if c > 0 {
                spans.push(Span::styled(" │ ", Style::default().fg(p.rule)));
            }
            let cell = row.get(c).map(String::as_str).unwrap_or("");
            let plain = strip_inline_markers(cell);
            let char_len = plain.chars().count();
            let base_style = if r_idx == 0 {
                Style::default().fg(p.info).add_modifier(Modifier::BOLD)
            } else if c == 0 {
                Style::default().fg(p.fg_bright).add_modifier(Modifier::BOLD)
            } else {
                Style::default().fg(p.fg_bright)
            };
            if c + 1 == col_count {
                spans.extend(parse_inline_spans(cell, base_style, p));
            } else {
                spans.extend(parse_inline_spans(cell, base_style, p));
                if char_len < w {
                    spans.push(Span::raw(" ".repeat(w - char_len)));
                }
            }
        }
        out.push(Line::from(spans));
        if r_idx == 0 {
            let sep_parts: Vec<String> = widths.iter().map(|&w| "─".repeat(w.max(3))).collect();
            out.push(Line::from(Span::styled(
                sep_parts.join("─┼─"),
                Style::default().fg(p.rule),
            )));
        }
    }
}

fn strip_inline_markers(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while !rest.is_empty() {
        if let Some(after_tick) = rest.strip_prefix('`')
            && let Some(end) = after_tick.find('`')
        {
            out.push_str(&after_tick[..end]);
            rest = &after_tick[end + 1..];
            continue;
        }
        if let Some(after_bold) = rest.strip_prefix("**")
            && let Some(end) = after_bold.find("**")
        {
            out.push_str(&after_bold[..end]);
            rest = &after_bold[end + 2..];
            continue;
        }
        if let Some(after_b) = rest.strip_prefix('[')
            && let Some(mid) = after_b.find("](")
            && let Some(end) = after_b[mid + 2..].find(')')
        {
            out.push_str(&after_b[..mid]);
            rest = &after_b[mid + 2 + end + 1..];
            continue;
        }
        let mut chars = rest.chars();
        if let Some(ch) = chars.next() {
            out.push(ch);
            rest = chars.as_str();
        }
    }
    out
}

fn parse_inline_spans(text: &str, base: Style, p: TuiTheme) -> Vec<Span<'static>> {
    let mut spans: Vec<Span<'static>> = Vec::new();
    let mut buf = String::new();
    let mut rest = text;

    let flush = |buf: &mut String, spans: &mut Vec<Span<'static>>, style: Style| {
        if !buf.is_empty() {
            spans.push(Span::styled(std::mem::take(buf), style));
        }
    };

    while !rest.is_empty() {
        if let Some(after_tick) = rest.strip_prefix('`')
            && let Some(end) = after_tick.find('`')
        {
            flush(&mut buf, &mut spans, base);
            spans.push(Span::styled(
                after_tick[..end].to_string(),
                Style::default().fg(p.accent),
            ));
            rest = &after_tick[end + 1..];
            continue;
        }
        if let Some(after_bold) = rest.strip_prefix("**")
            && let Some(end) = after_bold.find("**")
        {
            flush(&mut buf, &mut spans, base);
            spans.push(Span::styled(
                after_bold[..end].to_string(),
                base.fg(p.fg_bright).add_modifier(Modifier::BOLD),
            ));
            rest = &after_bold[end + 2..];
            continue;
        }
        if let Some(after_b) = rest.strip_prefix('[')
            && let Some(mid) = after_b.find("](")
            && let Some(end) = after_b[mid + 2..].find(')')
        {
            flush(&mut buf, &mut spans, base);
            let label = &after_b[..mid];
            spans.push(Span::styled(
                label.to_string(),
                Style::default()
                    .fg(p.accent)
                    .add_modifier(Modifier::UNDERLINED),
            ));
            rest = &after_b[mid + 2 + end + 1..];
            continue;
        }

        let mut chars = rest.chars();
        if let Some(ch) = chars.next() {
            buf.push(ch);
            rest = chars.as_str();
        }
    }
    flush(&mut buf, &mut spans, base);
    spans
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn tmp_dir(tag: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("time")
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("dotfiles-docs-test-{tag}-{nanos}"));
        fs::create_dir_all(&dir).expect("mkdir");
        dir
    }

    #[test]
    fn parse_skill_table_links_extracts_curated_order_and_labels() {
        let md = r#"
| Host | Task references |
| --- | --- |
| host-a | [storage](references/host-a-storage.md), [drivers and boot](references/host-a-drivers.md) |
| host-b | [network and browsers](references/host-b-network.md), [hardware](references/host-b-hardware.md) |
"#;
        let links = parse_skill_table_links(md, "host-a");
        assert_eq!(
            links,
            vec![
                ("storage".to_string(), "references/host-a-storage.md".to_string()),
                (
                    "drivers and boot".to_string(),
                    "references/host-a-drivers.md".to_string()
                ),
            ]
        );
        assert!(parse_skill_table_links(md, "lab-node").is_empty());
    }

    #[test]
    fn discover_machine_docs_combines_skill_md_and_extra_reference_files() {
        let home = tmp_dir("discover");
        let skill_dir = home.join(".agents/skills/machines");
        let refs_dir = skill_dir.join("references");
        fs::create_dir_all(&refs_dir).expect("refs dir");
        fs::write(
            skill_dir.join("SKILL.md"),
            "| Host | Task references |\n| --- | --- |\n| host-b | [power and displays](references/host-b-power.md) |\n",
        )
        .expect("write SKILL.md");
        fs::write(refs_dir.join("host-b.md"), "# Host B\n").expect("write primary");
        fs::write(refs_dir.join("host-b-power.md"), "# Power\n").expect("write power");
        fs::write(refs_dir.join("host-b-extra.md"), "# Extra\n").expect("write extra");

        let avail = discover_machine_docs(
            &home,
            "host-b",
            ".agents/skills/machines/references/host-b.md",
        );
        match avail {
            MachineDocAvailability::Available(pages) => {
                let labels: Vec<&str> = pages.iter().map(|p| p.label.as_str()).collect();
                assert_eq!(labels, vec!["Overview", "Power & Displays", "Extra"]);
                assert_eq!(pages[0].slug, "overview");
                assert_eq!(pages[1].slug, "power");
                assert_eq!(pages[2].slug, "extra");
            }
            other => panic!("expected Available, got {other:?}"),
        }

        assert_eq!(
            discover_machine_docs(&home, "container", ""),
            MachineDocAvailability::NoSkillDocs
        );
        assert_eq!(
            discover_machine_docs(&home, "edge-node", ".agents/skills/machines/references/edge-node.md"),
            MachineDocAvailability::EncryptedUnavailable
        );

        let _ = fs::remove_dir_all(&home);
    }

    #[test]
    fn machine_docs_reject_non_markdown_canonical_targets() {
        let home = tmp_dir("non-markdown");
        let manifest = ".local/share/dotfiles/personal/mesh/manifest.toml";
        let path = home.join(manifest);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, "private").unwrap();
        std::os::unix::fs::symlink(&path, home.join(".local/share/dotfiles/personal/node.md")).unwrap();
        assert_eq!(
            discover_machine_docs(&home, "node", manifest),
            MachineDocAvailability::EncryptedUnavailable
        );
        fs::remove_dir_all(home).unwrap();
    }

    #[test]
    fn personal_docs_work_without_overview_and_stay_inside_their_root() {
        let home = tmp_dir("personal");
        let personal = home.join(".local/share/dotfiles/personal");
        fs::create_dir_all(&personal).unwrap();
        fs::write(personal.join("node-recovery.md"), "notes").unwrap();
        fs::write(home.join("outside"), "private").unwrap();
        std::os::unix::fs::symlink(home.join("outside"), personal.join("node-link.md")).unwrap();
        let primary = ".agents/skills/machines/references/node.md";
        let MachineDocAvailability::Available(pages) =
            discover_machine_docs(&home, "node", primary)
        else {
            panic!("missing personal docs");
        };
        assert_eq!(pages.len(), 1);
        assert_eq!(pages[0].label, "Recovery");
        let refs = home.join(".agents/skills/machines/references");
        fs::create_dir_all(&refs).unwrap();
        fs::write(refs.join("node-recovery.md"), "shared").unwrap();
        let MachineDocAvailability::Available(pages) = discover_machine_docs(&home, "node", "")
        else {
            panic!("missing task pages");
        };
        assert_eq!(pages.len(), 2);
        assert_ne!(pages[0].rel_path, pages[1].rel_path);
        fs::remove_dir_all(home).unwrap();
    }

    #[test]
    fn discover_shared_network_docs_parses_skill_md_and_extra_files() {
        let home = tmp_dir("shared-net");
        let skill_dir = home.join(".agents/skills/machines");
        let refs_dir = skill_dir.join("references");
        fs::create_dir_all(&refs_dir).expect("refs dir");
        fs::write(
            skill_dir.join("SKILL.md"),
            concat!(
                "| Shared task | Reference |\n",
                "| --- | --- |\n",
                "| SSH routes, tunnels, transfers | [network.md](references/network.md) |\n",
                "| AI proxy or direct downloads | [network-proxy.md](references/network-proxy.md) |\n",
                "| Off-campus university VPN | [network-vpn.md](references/network-vpn.md) |\n",
            ),
        )
        .expect("write SKILL.md");
        fs::write(refs_dir.join("network.md"), "# Routes\n").unwrap();
        fs::write(refs_dir.join("network-proxy.md"), "# Proxy\n").unwrap();
        fs::write(refs_dir.join("network-vpn.md"), "# VPN\n").unwrap();

        match discover_shared_network_docs(&home) {
            MachineDocAvailability::Available(pages) => {
                let labels: Vec<&str> = pages.iter().map(|p| p.label.as_str()).collect();
                assert_eq!(labels, vec!["Routes & Mesh", "Proxy", "VPN"]);
            }
            other => panic!("expected Available, got {other:?}"),
        }

        let _ = fs::remove_dir_all(&home);
    }

    #[test]
    fn render_markdown_lines_handles_headings_tables_code_and_inline_spans() {
        let sample = "---\nname: test\n---\n\n# Host A\n\n- **GPU**: `RTX 4080` ([drivers](host-a-drivers.md))\n\n| Mount | Role |\n| --- | --- |\n| `/` | NVMe |\n\n```sh\nnvidia-smi\n```\n";
        let lines = render_markdown_lines(sample, TuiTheme::default(), Glyphs::for_nerd_font(false));
        let rendered: Vec<String> = lines
            .iter()
            .map(|l| l.spans.iter().map(|s| s.content.as_ref()).collect::<String>())
            .collect();
        assert!(rendered.iter().any(|l| l == "Host A"));
        assert!(rendered.iter().any(|l| l.contains("GPU") && l.contains("RTX 4080")));
        assert!(rendered.iter().any(|l| l.contains("Mount") && l.contains("Role")));
        assert!(rendered.iter().any(|l| l.contains("nvidia-smi")));
        assert!(!rendered.iter().any(|l| l.contains("name: test")));
    }
}
