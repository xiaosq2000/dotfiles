use clap::builder::styling::{AnsiColor, Effects, Styles};
use std::env;
use std::io::{self, IsTerminal, Write};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

/// Check whether ANSI color output should be emitted for a stream.
pub fn color_enabled(stream_is_tty: bool) -> bool {
    if !stream_is_tty {
        return false;
    }
    if env::var_os("NO_COLOR").is_some_and(|v| !v.is_empty()) {
        return false;
    }
    !matches!(env::var("TERM").as_deref(), Ok("dumb") | Ok(""))
}

/// Detect whether the current terminal is expected to render Nerd Font glyphs.
///
/// Mirrors the detection logic in `dot_sh_utils/lib/ui.sh`, including Herdr,
/// kitty, WezTerm, Alacritty, Ghostty, and explicit `NERD_FONT` overrides.
pub fn nerd_font_enabled() -> bool {
    if let Ok(v) = env::var("NERD_FONT") {
        let low = v.trim().to_ascii_lowercase();
        if matches!(low.as_str(), "0" | "false" | "no" | "off") {
            return false;
        }
        if !low.is_empty() {
            return true;
        }
    }
    if let Ok(v) = env::var("USE_NERD_FONT") {
        let low = v.trim().to_ascii_lowercase();
        if low == "true" || low == "1" {
            return true;
        }
        if low == "false" || low == "0" {
            return false;
        }
    }

    let utf8 = ["LC_ALL", "LC_CTYPE", "LANG"].iter().any(|var| {
        env::var(var)
            .map(|v| {
                let up = v.to_ascii_uppercase();
                up.contains("UTF-8") || up.contains("UTF8")
            })
            .unwrap_or(false)
    });
    if !utf8 {
        return false;
    }

    if env::var("HERDR_ENV").as_deref() == Ok("1") {
        return true;
    }
    if matches!(
        env::var("TERM_PROGRAM").as_deref(),
        Ok("herdr") | Ok("WezTerm") | Ok("iTerm.app") | Ok("ghostty") | Ok("Rio")
    ) {
        return true;
    }
    if [
        "KITTY_WINDOW_ID",
        "ALACRITTY_SOCKET",
        "WEZTERM_EXECUTABLE",
        "GHOSTTY_RESOURCES_DIR",
    ]
    .iter()
    .any(|var| env::var_os(var).is_some_and(|v| !v.is_empty()))
    {
        return true;
    }
    if let Ok(term) = env::var("TERM") {
        let low = term.to_ascii_lowercase();
        if low.contains("kitty")
            || low.contains("alacritty")
            || low.contains("wezterm")
            || low.contains("ghostty")
        {
            return true;
        }
    }
    false
}

/// Shared semantic glyph set with Nerd Font icons and clean Unicode fallbacks.
#[derive(Debug, Clone, Copy)]
pub struct Glyphs {
    pub brand: &'static str,
    pub ok: &'static str,
    pub warn: &'static str,
    pub err: &'static str,
    pub info: &'static str,
    pub step: &'static str,
    pub on: &'static str,
    pub off: &'static str,
    pub search: &'static str,
}

impl Glyphs {
    pub const UNICODE: Self = Self {
        brand: "◈",
        ok: "✓",
        warn: "▲",
        err: "✗",
        info: "●",
        step: "▸",
        on: "●",
        off: "○",
        search: "/",
    };

    #[expect(
        dead_code,
        reason = "retain CLI auto-detection for callers without a Ui"
    )]
    pub fn detect() -> Self {
        Self::for_nerd_font(nerd_font_enabled())
    }

    pub fn for_nerd_font(nerd: bool) -> Self {
        if nerd {
            Self {
                brand: "",
                ok: "",
                warn: "",
                err: "",
                info: "",
                step: "",
                on: "●",
                off: "○",
                search: "",
            }
        } else {
            Self::UNICODE
        }
    }
}

/// Harmonized ANSI semantic CLI formatter.
#[derive(Debug, Clone, Copy)]
pub struct Ui {
    pub color: bool,
    pub glyphs: Glyphs,
}

impl Ui {
    pub fn stdout() -> Self {
        let is_tty = io::stdout().is_terminal();
        Self {
            color: color_enabled(is_tty),
            glyphs: Glyphs::for_nerd_font(is_tty && nerd_font_enabled()),
        }
    }

    pub fn stderr() -> Self {
        let is_tty = io::stderr().is_terminal();
        Self {
            color: color_enabled(is_tty),
            glyphs: Glyphs::for_nerd_font(is_tty && nerd_font_enabled()),
        }
    }

    pub fn paint(&self, code: &str, text: &str) -> String {
        if self.color {
            format!("\x1b[{code}m{text}\x1b[0m")
        } else {
            text.to_string()
        }
    }

    pub fn bold(&self, text: &str) -> String {
        self.paint("1", text)
    }

    pub fn dim(&self, text: &str) -> String {
        self.paint("2", text)
    }

    pub fn green(&self, text: &str) -> String {
        self.paint("32", text)
    }

    pub fn yellow(&self, text: &str) -> String {
        self.paint("33", text)
    }

    pub fn red(&self, text: &str) -> String {
        self.paint("31", text)
    }

    pub fn cyan(&self, text: &str) -> String {
        self.paint("36", text)
    }

    pub fn blue(&self, text: &str) -> String {
        self.paint("34", text)
    }

    pub fn magenta(&self, text: &str) -> String {
        self.paint("35", text)
    }

    pub fn bold_green(&self, text: &str) -> String {
        self.paint("1;32", text)
    }

    pub fn bold_yellow(&self, text: &str) -> String {
        self.paint("1;33", text)
    }

    pub fn bold_red(&self, text: &str) -> String {
        self.paint("1;31", text)
    }

    pub fn bold_cyan(&self, text: &str) -> String {
        self.paint("1;36", text)
    }

    pub fn sep(&self) -> String {
        self.dim(" · ")
    }

    pub fn status_icon(&self, status: &str) -> String {
        match status {
            "ok" => self.green(self.glyphs.ok),
            "warn" => self.yellow(self.glyphs.warn),
            "error" => self.red(self.glyphs.err),
            "on" => self.green(self.glyphs.on),
            "off" => self.dim(self.glyphs.off),
            _ => self.dim(self.glyphs.info),
        }
    }

    /// Print a clean command header line with optional context metadata.
    pub fn print_header(&self, title: &str, context: Option<&str>, accent: Option<&str>) {
        let mut line = format!(
            "  {} {}",
            self.cyan(self.glyphs.brand),
            self.bold(title)
        );
        if let Some(ctx) = context
            && !ctx.is_empty()
        {
            line.push_str(&self.sep());
            line.push_str(&self.bold_cyan(ctx));
        }
        if let Some(acc) = accent
            && !acc.is_empty()
        {
            line.push_str("  ");
            line.push_str(&self.magenta(acc));
        }
        println!("{line}");
    }

    pub fn print_submeta(&self, text: &str) {
        if !text.is_empty() {
            println!("    {}", self.dim(text));
        }
    }

    pub fn print_status_row(&self, status: &str, label: &str, summary: &str) {
        let icon = self.status_icon(status);
        let styled_label = match status {
            "error" => self.bold_red(&format!("{label:<12}")),
            "warn" => self.bold_yellow(&format!("{label:<12}")),
            _ => self.bold(&format!("{label:<12}")),
        };
        println!("  {icon}  {styled_label} {summary}");
    }

    pub fn print_detail(&self, severity: &str, text: &str) {
        let bar = match severity {
            "error" => self.red("│"),
            "warn" => self.yellow("│"),
            _ => self.dim("│"),
        };
        let body = match severity {
            "error" => self.red(text),
            "warn" => self.yellow(text),
            _ => self.dim(text),
        };
        println!("     {bar} {body}");
    }

    pub fn print_kv(&self, key: &str, width: usize, value: &str) {
        println!("  {}  {value}", self.dim(&format!("{key:<width$}")));
    }

    pub fn print_step(&self, label: &str, detail: Option<&str>) {
        if let Some(d) = detail
            && !d.is_empty()
        {
            println!(
                "  {} {}  {}",
                self.cyan(self.glyphs.step),
                self.bold(label),
                self.dim(d)
            );
        } else {
            println!("  {} {}", self.cyan(self.glyphs.step), self.bold(label));
        }
    }

    pub fn print_ok(&self, headline: &str, detail: Option<&str>) {
        if let Some(d) = detail
            && !d.is_empty()
        {
            println!(
                "  {} {}  {}",
                self.green(self.glyphs.ok),
                self.bold_green(headline),
                self.dim(d)
            );
        } else {
            println!("  {} {}", self.green(self.glyphs.ok), self.bold_green(headline));
        }
    }

    pub fn print_warn_stderr(&self, headline: &str, detail: Option<&str>) {
        if let Some(d) = detail
            && !d.is_empty()
        {
            eprintln!(
                "  {} {}  {}",
                self.yellow(self.glyphs.warn),
                self.bold_yellow(headline),
                self.dim(d)
            );
        } else {
            eprintln!(
                "  {} {}",
                self.yellow(self.glyphs.warn),
                self.bold_yellow(headline)
            );
        }
    }

    pub fn print_err_stderr(&self, headline: &str, detail: Option<&str>) {
        if let Some(d) = detail
            && !d.is_empty()
        {
            eprintln!(
                "  {} {}  {}",
                self.red(self.glyphs.err),
                self.bold_red(headline),
                d
            );
        } else {
            eprintln!(
                "  {} {}",
                self.red(self.glyphs.err),
                self.bold_red(headline)
            );
        }
    }

    pub fn print_note_stderr(&self, headline: &str, detail: Option<&str>) {
        if let Some(d) = detail
            && !d.is_empty()
        {
            eprintln!(
                "  {} {}  {}",
                self.blue(self.glyphs.info),
                self.bold(headline),
                self.dim(d)
            );
        } else {
            eprintln!("  {} {}", self.blue(self.glyphs.info), self.dim(headline));
        }
    }

    /// Standard 1-cell Unicode status glyph (`✓`, `▲`, `✗`, `·`) for aligned CLI tables.
    pub fn unicode_status_icon(&self, status: &str) -> String {
        match status {
            "ok" => self.green("✓"),
            "warn" | "deferred" => self.yellow("▲"),
            "error" => self.red("✗"),
            _ => self.dim("·"),
        }
    }

    /// Print a cleanly aligned status row using uniform 1-cell Unicode icons.
    pub fn print_result_row(
        &self,
        status: &str,
        label: &str,
        label_w: usize,
        summary: &str,
        elapsed: Option<&str>,
    ) {
        let icon = self.unicode_status_icon(status);
        let padded = format!("{label:<label_w$}");
        let styled_label = match status {
            "error" => self.bold_red(&padded),
            "warn" | "deferred" => self.bold_yellow(&padded),
            "skipped" | "noop" => self.dim(&padded),
            _ => self.bold(&padded),
        };
        let styled_summary = match status {
            "error" => self.red(summary),
            "warn" | "deferred" => self.yellow(summary),
            "skipped" | "noop" => self.dim(summary),
            _ => summary.to_string(),
        };
        if let Some(dur) = elapsed
            && !dur.is_empty()
        {
            println!("  {icon}  {styled_label}  {styled_summary}  {}", self.dim(dur));
        } else {
            println!("  {icon}  {styled_label}  {styled_summary}");
        }
    }

    /// Format an arrow-aligned semantic version diff (`old → new`) with delimiter-snapped coloring.
    ///
    /// Shared prefix stays dim while only the changed tail receives bump-severity color
    /// (`patch` green, `minor` yellow, `major` bold red, `git`/other cyan). Padding is applied
    /// outside ANSI/OSC-8 escapes so trailing columns stay strictly aligned.
    #[allow(clippy::too_many_arguments)]
    pub fn format_version_diff(
        &self,
        old: &str,
        new: &str,
        bump: Option<&str>,
        old_w: usize,
        new_w: usize,
        release_url: Option<&str>,
        links_ok: bool,
    ) -> String {
        let old_padded = format!("{old:>old_w$}");
        let (prefix, tail) = if matches!(bump, Some("git" | "new")) {
            ("", new)
        } else {
            split_version_diff(old, new)
        };
        let styled_tail = match bump.unwrap_or("") {
            "major" => self.bold_red(tail),
            "minor" => self.yellow(tail),
            "patch" => self.green(tail),
            "git" | "new" | "pre" => self.cyan(tail),
            _ => self.cyan(tail),
        };
        let styled_new = if prefix.is_empty() {
            styled_tail
        } else {
            format!("{}{}", self.dim(prefix), styled_tail)
        };
        let linked_new = match release_url {
            Some(url) if !url.is_empty() => osc8_link(url, &styled_new, links_ok && self.color),
            _ => styled_new,
        };
        let trailing_pad = " ".repeat(new_w.saturating_sub(new.chars().count()));
        format!(
            "{} {} {}{trailing_pad}",
            self.dim(&old_padded),
            self.dim("→"),
            linked_new
        )
    }
}

/// Wrap `label` in an OSC-8 terminal hyperlink when enabled.
pub fn osc8_link(url: &str, label: &str, enabled: bool) -> String {
    if !enabled || url.is_empty() {
        label.to_string()
    } else {
        format!("\x1b]8;;{url}\x1b\\{label}\x1b]8;;\x1b\\")
    }
}

/// Split `new` into `(shared_prefix, changed_tail)` relative to `old`, snapping the split
/// back to a clean delimiter boundary (`.`, `-`, `_`, `+`) so multi-digit numbers are never
/// broken mid-token (e.g. `2.1.346` -> `2.1.355` yields `("2.1.", "355")`).
pub fn split_version_diff<'a>(old: &str, new: &'a str) -> (&'a str, &'a str) {
    if old.is_empty() || old == "-" || new.is_empty() || old == new {
        return ("", new);
    }
    let mut match_end = 0usize;
    let mut boundary = 0usize;
    for ((idx, oc), (_, nc)) in old.char_indices().zip(new.char_indices()) {
        if oc != nc {
            break;
        }
        let next = idx + nc.len_utf8();
        match_end = next;
        if matches!(nc, '.' | '-' | '_' | '+') {
            boundary = next;
        }
    }
    if match_end == old.len() && new[match_end..].starts_with(['.', '-', '_', '+']) {
        boundary = match_end;
    }
    if boundary == 0 || boundary >= new.len() {
        ("", new)
    } else {
        new.split_at(boundary)
    }
}

/// Format elapsed seconds concisely (`48ms`, `0.4s`, `2.3s`, `1m04s`).
pub fn format_elapsed_secs(secs: f64) -> String {
    if secs < 1.0 {
        format!("{}ms", (secs * 1000.0).round() as u64)
    } else if secs < 60.0 {
        format!("{secs:.1}s")
    } else {
        let total = secs as u64;
        format!("{}m{:02}s", total / 60, total % 60)
    }
}

/// Format elapsed duration cleanly (e.g. `48ms`, `0.4s`, `2.3s`).
pub fn format_duration(d: Duration) -> String {
    let ms = d.as_millis();
    if ms < 100 {
        format!("{ms}ms")
    } else {
        format!("{:.1}s", d.as_secs_f64())
    }
}

/// Strip Python/Rust octal prefix (`0o600` -> `600`) for cleaner human display.
pub fn clean_mode(mode: &str) -> &str {
    mode.strip_prefix("0o").unwrap_or(mode)
}

/// Strip ANSI terminal escape sequences (CSI, OSC, and 2-byte ESC codes).
pub fn strip_ansi_escapes(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut chars = raw.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch != '\x1b' {
            out.push(ch);
            continue;
        }
        match chars.peek().copied() {
            Some('[') => {
                chars.next();
                for c in chars.by_ref() {
                    if ('@'..='~').contains(&c) {
                        break;
                    }
                }
            }
            Some(']') => {
                chars.next();
                let mut prev_esc = false;
                for c in chars.by_ref() {
                    if c == '\x07' || (prev_esc && c == '\\') {
                        break;
                    }
                    prev_esc = c == '\x1b';
                }
            }
            Some(_) => {
                // ECMA-48 nF: zero or more intermediates, then the final byte.
                while chars.next_if(|c| (' '..='/').contains(c)).is_some() {}
                chars.next();
            }
            None => {}
        }
    }
    out
}

fn is_leading_route_icon(ch: char) -> bool {
    !ch.is_alphanumeric() && !ch.is_ascii_punctuation()
}

/// Normalize `sbc route` output into a clean token (e.g. `󰒃 Active route: china-direct` -> `china-direct`).
pub fn clean_sbc_route(raw: &str) -> String {
    let stripped = strip_ansi_escapes(raw);
    let first_line = stripped
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .unwrap_or("");
    let trim_icon = |c: char| c.is_whitespace() || is_leading_route_icon(c);
    let no_icon = first_line.trim_start_matches(trim_icon).trim();
    let lower = no_icon.to_ascii_lowercase();
    for prefix in [
        "路由：",
        "路由:",
        "active route:",
        "current route:",
        "route:",
    ] {
        if lower.starts_with(prefix) {
            let cleaned = no_icon[prefix.len()..].trim_start_matches(trim_icon).trim();
            if !cleaned.is_empty() {
                return cleaned.to_owned();
            }
        }
    }
    no_icon.to_owned()
}

/// Semantic Clap v4 `--help` styling using terminal ANSI colors.
pub fn clap_styles() -> Styles {
    Styles::styled()
        .header(AnsiColor::Cyan.on_default() | Effects::BOLD)
        .usage(AnsiColor::Cyan.on_default() | Effects::BOLD)
        .literal(AnsiColor::Green.on_default() | Effects::BOLD)
        .placeholder(AnsiColor::Yellow.on_default())
        .valid(AnsiColor::Green.on_default())
        .invalid(AnsiColor::Red.on_default() | Effects::BOLD)
        .error(AnsiColor::Red.on_default() | Effects::BOLD)
}

/// Lightweight transient stderr spinner for slow interactive CLI probes.
pub struct Spinner {
    stop: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
}

impl Spinner {
    pub fn start(message: &str) -> Self {
        let is_tty = io::stderr().is_terminal();
        let in_ci = env::var_os("CI").is_some_and(|v| !v.is_empty());
        let color = color_enabled(is_tty);
        let stop = Arc::new(AtomicBool::new(false));
        if !is_tty || in_ci || matches!(env::var("TERM").as_deref(), Ok("dumb") | Ok("")) {
            return Self { stop, handle: None };
        }
        let stop_bg = Arc::clone(&stop);
        let msg = message.to_string();
        let handle = thread::spawn(move || {
            const FRAMES: [&str; 10] = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];
            let mut idx = 0usize;
            let mut stderr = io::stderr();
            while !stop_bg.load(Ordering::Relaxed) {
                let frame = FRAMES[idx % FRAMES.len()];
                if color {
                    let _ = write!(stderr, "\r  \x1b[36m{frame}\x1b[0m \x1b[2m{msg}\x1b[0m");
                } else {
                    let _ = write!(stderr, "\r  {frame} {msg}");
                }
                let _ = stderr.flush();
                idx = idx.wrapping_add(1);
                thread::sleep(Duration::from_millis(80));
            }
            let _ = write!(stderr, "\r\x1b[2K");
            let _ = stderr.flush();
        });
        Self {
            stop,
            handle: Some(handle),
        }
    }

    pub fn finish(mut self) {
        self.stop_inner();
    }

    fn stop_inner(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

impl Drop for Spinner {
    fn drop(&mut self) {
        self.stop_inner();
    }
}

/// Lifecycle state of one row in a [`TaskBoard`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TaskStatus {
    Pending,
    Running,
    Ok,
    Warn,
    Error,
    Skipped,
}

#[derive(Debug, Clone)]
struct TaskEntry {
    id: String,
    label: String,
    status: TaskStatus,
    detail: String,
    started_at: Option<Instant>,
    elapsed: Option<Duration>,
}

#[derive(Debug, Clone)]
struct TaskSnapshot {
    label: String,
    status: TaskStatus,
    detail: String,
    elapsed: Option<Duration>,
}

/// Thread-safe handle for updating rows on an active [`TaskBoard`].
#[derive(Clone, Default)]
pub struct TaskHandle {
    state: Option<Arc<Mutex<Vec<TaskEntry>>>>,
}

impl TaskHandle {
    pub fn noop() -> Self {
        Self { state: None }
    }

    pub fn set_running(&self, id: &str, detail: impl Into<String>) {
        let Some(state) = &self.state else {
            return;
        };
        let detail = detail.into();
        if let Ok(mut entries) = state.lock()
            && let Some(row) = entries.iter_mut().find(|e| e.id == id)
        {
            row.status = TaskStatus::Running;
            row.detail = detail;
            row.started_at.get_or_insert_with(Instant::now);
            row.elapsed = None;
        }
    }

    pub fn set_detail(&self, id: &str, detail: impl Into<String>) {
        let Some(state) = &self.state else {
            return;
        };
        let detail = detail.into();
        if let Ok(mut entries) = state.lock()
            && let Some(row) = entries.iter_mut().find(|e| e.id == id)
        {
            row.detail = detail;
        }
    }

    pub fn finish_task(&self, id: &str, status: TaskStatus, summary: impl Into<String>) {
        let Some(state) = &self.state else {
            return;
        };
        let summary = summary.into();
        if let Ok(mut entries) = state.lock()
            && let Some(row) = entries.iter_mut().find(|e| e.id == id)
        {
            row.status = status;
            row.detail = summary;
            row.elapsed = Some(
                row.started_at
                    .map(|t| t.elapsed())
                    .unwrap_or(Duration::ZERO),
            );
        }
    }
}

fn truncate_chars(text: &str, max_chars: usize) -> String {
    if max_chars == 0 {
        return String::new();
    }
    let count = text.chars().count();
    if count <= max_chars {
        return text.to_string();
    }
    if max_chars == 1 {
        return "…".to_string();
    }
    let mut out: String = text.chars().take(max_chars - 1).collect();
    out.push('…');
    out
}

fn format_board_elapsed(d: Duration) -> String {
    let secs = d.as_secs_f64();
    if secs < 1.0 {
        format!("{:.1}s", secs)
    } else if secs < 60.0 {
        format!("{secs:.1}s")
    } else {
        let total = secs as u64;
        format!("{}m{:02}s", total / 60, total % 60)
    }
}

fn render_task_board_lines(
    rows: &[TaskSnapshot],
    frame_idx: usize,
    max_width: usize,
    color: bool,
) -> Vec<String> {
    const FRAMES: [&str; 10] = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];
    let u = Ui {
        color,
        glyphs: Glyphs::UNICODE,
    };
    let label_w = rows
        .iter()
        .map(|r| r.label.chars().count())
        .max()
        .unwrap_or(4)
        .min(14);
    let time_w = 6usize; // e.g. ` 12.3s`
    // Fixed overhead: `  `(2) + icon(1) + `  `(2) + label(label_w) + `  `(2) + `  `(2) + time(time_w)
    let fixed = 2 + 1 + 2 + label_w + 2 + 2 + time_w;
    let detail_budget = max_width
        .saturating_sub(1)
        .saturating_sub(fixed)
        .clamp(8, 34);

    rows.iter()
        .map(|row| {
            let icon = match row.status {
                TaskStatus::Pending => u.dim("·"),
                TaskStatus::Running => u.cyan(FRAMES[frame_idx % FRAMES.len()]),
                TaskStatus::Ok => u.green("✓"),
                TaskStatus::Warn => u.yellow("▲"),
                TaskStatus::Error => u.red("✗"),
                TaskStatus::Skipped => u.dim("·"),
            };
            let label_plain = format!("{:<label_w$}", truncate_chars(&row.label, label_w));
            let label = match row.status {
                TaskStatus::Pending | TaskStatus::Skipped => u.dim(&label_plain),
                TaskStatus::Warn => u.yellow(&label_plain),
                TaskStatus::Error => u.red(&label_plain),
                TaskStatus::Running | TaskStatus::Ok => u.bold(&label_plain),
            };
            let detail_clamped = truncate_chars(&row.detail, detail_budget);
            let detail_pad = " ".repeat(detail_budget.saturating_sub(detail_clamped.chars().count()));
            let detail = match row.status {
                TaskStatus::Warn => u.yellow(&detail_clamped),
                TaskStatus::Error => u.red(&detail_clamped),
                TaskStatus::Ok => detail_clamped,
                TaskStatus::Pending | TaskStatus::Running | TaskStatus::Skipped => {
                    u.dim(&detail_clamped)
                }
            };
            let timer_plain = row
                .elapsed
                .map(format_board_elapsed)
                .unwrap_or_default();
            let timer = u.dim(&format!("{timer_plain:>time_w$}"));
            format!("  {icon}  {label}  {detail}{detail_pad}  {timer}")
        })
        .collect()
}

/// Transient multi-row stderr task board that animates parallel or sequential tasks
/// and erases itself cleanly on completion so stdout scrollback stays pristine.
pub struct TaskBoard {
    state: Option<Arc<Mutex<Vec<TaskEntry>>>>,
    stop: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
}

impl TaskBoard {
    pub fn start(tasks: &[(&str, &str, &str)], enabled: bool) -> Self {
        let is_tty = io::stderr().is_terminal();
        let in_ci = env::var_os("CI").is_some_and(|v| !v.is_empty());
        let dumb = matches!(env::var("TERM").as_deref(), Ok("dumb") | Ok(""));
        let stop = Arc::new(AtomicBool::new(false));
        if !enabled || tasks.is_empty() || !is_tty || in_ci || dumb {
            return Self {
                state: None,
                stop,
                handle: None,
            };
        }
        let entries: Vec<TaskEntry> = tasks
            .iter()
            .map(|(id, label, detail)| TaskEntry {
                id: (*id).to_string(),
                label: (*label).to_string(),
                status: TaskStatus::Pending,
                detail: (*detail).to_string(),
                started_at: None,
                elapsed: None,
            })
            .collect();
        let state = Arc::new(Mutex::new(entries));
        let state_bg = Arc::clone(&state);
        let stop_bg = Arc::clone(&stop);
        let color = color_enabled(is_tty);
        let handle = thread::spawn(move || {
            let mut idx = 0usize;
            let mut drawn_lines = 0usize;
            let mut stderr = io::stderr();
            while !stop_bg.load(Ordering::Relaxed) {
                let snapshots: Vec<TaskSnapshot> = state_bg
                    .lock()
                    .map(|entries| {
                        entries
                            .iter()
                            .map(|e| TaskSnapshot {
                                label: e.label.clone(),
                                status: e.status,
                                detail: e.detail.clone(),
                                elapsed: e.elapsed.or_else(|| e.started_at.map(|t| t.elapsed())),
                            })
                            .collect()
                    })
                    .unwrap_or_default();
                let max_width = crossterm::terminal::size()
                    .map(|(w, _)| usize::from(w))
                    .unwrap_or(80)
                    .max(40);
                let lines = render_task_board_lines(&snapshots, idx, max_width, color);
                let mut frame = String::new();
                if drawn_lines == 0 {
                    frame.push_str("\x1b[?25l");
                } else {
                    frame.push_str(&format!("\x1b[{drawn_lines}A"));
                }
                for line in &lines {
                    frame.push_str("\r\x1b[2K");
                    frame.push_str(line);
                    frame.push('\n');
                }
                let _ = stderr.write_all(frame.as_bytes());
                let _ = stderr.flush();
                drawn_lines = lines.len();
                idx = idx.wrapping_add(1);
                thread::sleep(Duration::from_millis(80));
            }
            if drawn_lines > 0 {
                let _ = write!(stderr, "\x1b[{drawn_lines}A\r\x1b[J\x1b[?25h");
                let _ = stderr.flush();
            }
        });
        Self {
            state: Some(state),
            stop,
            handle: Some(handle),
        }
    }

    pub fn handle(&self) -> TaskHandle {
        TaskHandle {
            state: self.state.clone(),
        }
    }

    pub fn finish(mut self) {
        self.stop_inner();
    }

    fn stop_inner(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

impl Drop for TaskBoard {
    fn drop(&mut self) {
        self.stop_inner();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sanitizers_normalize_mode_and_sbc_route() {
        assert_eq!(clean_mode("0o600"), "600");
        assert_eq!(clean_mode("0o400"), "400");
        assert_eq!(clean_mode("masked"), "masked");
        assert_eq!(
            clean_sbc_route("\x1b(B\x1b[mActive route: china-direct\x1b(B\x1b[m"),
            "china-direct"
        );
        assert_eq!(clean_sbc_route("路由：ai-only"), "ai-only");
        assert_eq!(clean_sbc_route("路由: gfw-proxy"), "gfw-proxy");
        assert_eq!(clean_sbc_route("route: china-direct"), "china-direct");
        assert_eq!(clean_sbc_route("Active route: china-direct"), "china-direct");
        assert_eq!(
            clean_sbc_route(
                "\x1b[1m\x1b[38;2;196;167;231m\u{f0483}\x1b[0m \x1b[1m\x1b[38;2;224;222;244mActive route: china-direct\x1b[0m\n  China sites direct"
            ),
            "china-direct"
        );
        assert_eq!(clean_sbc_route("ai-only"), "ai-only");
        assert_eq!(clean_sbc_route("route: ○ demo… "), "demo…");
        assert_eq!(clean_sbc_route("route:   "), "route:");
        assert_eq!(
            strip_ansi_escapes("\x1b]8;;https://example.com\x07link\x1b]8;;\x07"),
            "link"
        );
    }

    #[test]
    fn duration_formatter_is_concise() {
        assert_eq!(format_duration(Duration::from_millis(42)), "42ms");
        assert_eq!(format_duration(Duration::from_millis(420)), "0.4s");
        assert_eq!(format_duration(Duration::from_millis(1850)), "1.9s");
    }

    #[test]
    fn glyphs_provide_nerd_and_unicode_sets() {
        let nf = Glyphs::for_nerd_font(true);
        let uni = Glyphs::for_nerd_font(false);
        assert_ne!(nf.ok, uni.ok);
        assert_eq!(uni.ok, "✓");
        assert_eq!(uni.warn, "▲");
        assert_eq!(uni.err, "✗");
    }

    #[test]
    fn split_version_diff_snaps_to_delimiter_boundaries() {
        assert_eq!(split_version_diff("1.6.0", "1.6.2"), ("1.6.", "2"));
        assert_eq!(split_version_diff("2.1.346", "2.1.355"), ("2.1.", "355"));
        assert_eq!(split_version_diff("0.177.3", "0.179.0"), ("0.", "179.0"));
        assert_eq!(
            split_version_diff("v0.4.2798", "v0.4.2994"),
            ("v0.4.", "2994")
        );
        assert_eq!(
            split_version_diff("2026-02-08", "2026-12-18"),
            ("2026-", "12-18")
        );
        assert_eq!(split_version_diff("1.6.2", "2.0.0"), ("", "2.0.0"));
        assert_eq!(split_version_diff("71cc628", "0c54915"), ("", "0c54915"));
        assert_eq!(split_version_diff("-", "1.0.0"), ("", "1.0.0"));
        assert_eq!(split_version_diff("1.2", "1.2.1"), ("1.2", ".1"));
    }

    #[test]
    fn format_version_diff_aligns_and_styles_tails() {
        let plain = Ui {
            color: false,
            glyphs: Glyphs::UNICODE,
        };
        let a = plain.format_version_diff("1.6.0", "1.6.2", Some("patch"), 9, 10, None, false);
        let b = plain.format_version_diff("2.1.346", "2.1.355", Some("patch"), 9, 10, None, false);
        assert_eq!(a.find('→'), b.find('→'));
        assert_eq!(a.chars().count(), b.chars().count());

        let colored = Ui {
            color: true,
            glyphs: Glyphs::UNICODE,
        };
        let patch = colored.format_version_diff("2.1.346", "2.1.355", Some("patch"), 7, 7, None, false);
        assert!(patch.contains("\x1b[2m2.1.\x1b[0m\x1b[32m355\x1b[0m"), "{patch}");
        let major = colored.format_version_diff("1.0.0", "2.0.0", Some("major"), 5, 5, None, false);
        assert!(major.contains("\x1b[1;31m2.0.0\x1b[0m"), "{major}");
    }

    #[test]
    fn task_board_lines_fit_width_and_render_states() {
        let rows = vec![
            TaskSnapshot {
                label: "mise".into(),
                status: TaskStatus::Running,
                detail: "checking outdated with very long detail string that must clamp".into(),
                elapsed: Some(Duration::from_millis(2400)),
            },
            TaskSnapshot {
                label: "pixi".into(),
                status: TaskStatus::Ok,
                detail: "1 update".into(),
                elapsed: Some(Duration::from_millis(600)),
            },
            TaskSnapshot {
                label: "sheldon".into(),
                status: TaskStatus::Error,
                detail: "git ls-remote failed".into(),
                elapsed: Some(Duration::from_millis(1200)),
            },
        ];
        let lines = render_task_board_lines(&rows, 0, 56, false);
        assert_eq!(lines.len(), 3);
        for line in &lines {
            assert!(line.chars().count() < 56, "line too wide: {line}");
        }
        assert!(lines[0].contains('⠋') && lines[0].contains("2.4s"));
        assert!(lines[1].contains('✓') && lines[1].contains("0.6s"));
        assert!(lines[2].contains('✗') && lines[2].contains("1.2s"));
    }
}
