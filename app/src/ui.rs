use clap::builder::styling::{AnsiColor, Effects, Styles};
use std::env;
use std::io::{self, IsTerminal, Write};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::{self, JoinHandle};
use std::time::Duration;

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
}
