//! Construct child environments without changing the caller or its proxy settings.
use crate::infra::{home_dir, which, xdg_data_home};
use crate::process::capture_output;
use anyhow::{Result, ensure};
use std::ffi::OsString;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;
use std::{env, thread};

pub fn setting(key: &str) -> Option<String> {
    env::var(key).ok().filter(|s| !s.trim().is_empty())
}

pub fn pixi_home() -> PathBuf {
    setting("PIXI_HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| home_dir().join(".pixi"))
}

fn tool_path() -> OsString {
    let home = home_dir();
    let data = xdg_data_home(&home);
    let pnpm = setting("PNPM_HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| data.join("pnpm"));
    let mut paths = vec![
        home.join(".local/bin"),
        data.join("mise/shims"),
        pixi_home().join("bin"),
        home.join(".cargo/bin"),
        pnpm,
    ];
    let current = env::var_os("PATH").unwrap_or_default();
    for dir in env::split_paths(&current) {
        if !dir.as_os_str().is_empty() && !paths.contains(&dir) {
            paths.push(dir);
        }
    }
    env::join_paths(paths).unwrap_or(current)
}

fn executable(p: &Path) -> bool {
    p.metadata()
        .is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
}

pub fn find(name: &str) -> Option<PathBuf> {
    if matches!(name, "dotfiles-reconcile" | "dotfiles-fetch") {
        return crate::infra::ValidatedRuntime::resolve()
            .ok()
            .map(|rt| rt.helper(name));
    }
    env::split_paths(&tool_path())
        .map(|p| p.join(name))
        .find(|p| executable(p))
}

pub fn command(name: &str, batch: bool) -> Command {
    let path = find(name).unwrap_or_else(|| match name {
        "dotfiles-fetch" | "dotfiles-reconcile" => PathBuf::new(),
        _ => name.into(),
    });
    let mut cmd = Command::new(path);
    if matches!(name, "mise" | "pixi") {
        cmd.current_dir(home_dir());
    }
    cmd.env("PATH", tool_path())
        .env("DOTFILES_INTERACTIVE_PROGRESS", "1");
    if batch {
        cmd.env("DOTFILES_UPGRADE_BATCH", "1");
    } else {
        cmd.env_remove("DOTFILES_UPGRADE_BATCH");
    }
    cmd
}

pub struct Output {
    pub code: i32,
    pub out: String,
    pub err: String,
}
impl Output {
    pub fn tail(&self) -> String {
        let lines = self
            .err
            .lines()
            .chain(self.out.lines())
            .filter(|s| !s.trim().is_empty())
            .collect::<Vec<_>>();
        lines[lines.len().saturating_sub(12)..].join("\n")
    }
    pub fn checked(self) -> Result<String> {
        let msg = self.tail();
        ensure!(
            self.code == 0,
            "{}",
            if msg.is_empty() {
                format!("command exited {}", self.code)
            } else {
                msg
            }
        );
        Ok(self.out)
    }
}

pub fn run(cmd: &mut Command, seconds: u64, verbose: bool) -> Output {
    let (code, out, err) = capture_output(cmd, Duration::from_secs(seconds), verbose)
        .unwrap_or_else(|| {
            (
                124,
                String::new(),
                format!(
                    "{} failed to start or timed out",
                    cmd.get_program().to_string_lossy()
                ),
            )
        });
    Output { code, out, err }
}

pub fn proxy_warning() -> Option<String> {
    if setting("DOTFILES_UPGRADE_SKIP_PROXY_CHECK").as_deref() == Some("1") {
        return None;
    }
    let vars = [
        "HTTP_PROXY",
        "HTTPS_PROXY",
        "ALL_PROXY",
        "http_proxy",
        "https_proxy",
        "all_proxy",
    ]
    .into_iter()
    .filter(|k| setting(k).is_some())
    .take(2)
    .collect::<Vec<_>>();
    let raw = which("sbc")
        .and_then(|p| {
            let result = run(Command::new(p).arg("route").env("NO_COLOR", "1"), 2, false);
            (result.code == 0).then_some(if result.out.is_empty() {
                result.err
            } else {
                result.out
            })
        })
        .unwrap_or_default();
    proxy_warning_for_route(&raw, &vars)
}

fn proxy_warning_for_route(raw: &str, vars: &[&str]) -> Option<String> {
    let route = crate::ui::clean_sbc_route(raw);
    if !route.is_empty()
        && !["ai-only", "gfw-proxy", "china-direct", "direct", "off"]
            .iter()
            .any(|s| route.eq_ignore_ascii_case(s))
    {
        return Some(format!(
            "metered proxy route (`sbc route`: {}); switch to ai-only/gfw-proxy or unset proxy vars",
            route
        ));
    }
    let hint = if route.is_empty() {
        "verify unmetered before large downloads"
    } else {
        "unset before large downloads if metered"
    };
    (!vars.is_empty()).then(|| format!("proxy env active ({}) — {hint}", vars.join(", ")))
}

#[test]
fn proxy_warning_matches_only_the_clean_route_token() {
    let raw = "\x1b(B\x1b[m\u{f0483} Active route: metered\x1b[m\nother sites direct";
    let warning = proxy_warning_for_route(raw, &[]).unwrap();
    assert!(warning.contains(": metered)"));
    assert!(!warning.contains(['\x1b', '\u{f0483}', '\n']));
    assert_eq!(
        proxy_warning_for_route("Active route: china-direct\n  China sites direct", &[]),
        None
    );
    for route in ["ai-only", "gfw-proxy", "DIRECT", "off"] {
        let raw = format!("\x1b(B\x1b[mActive route: {route}\x1b[m\nmetered");
        assert_eq!(proxy_warning_for_route(&raw, &[]), None);
    }
}

/// Bounded concurrency, deterministic output ordering.
pub fn parallel<T: Sync, U: Send>(input: &[T], limit: usize, f: impl Fn(&T) -> U + Sync) -> Vec<U> {
    input
        .chunks(limit)
        .flat_map(|chunk| {
            thread::scope(|scope| {
                let workers: Vec<_> = chunk.iter().map(|value| scope.spawn(|| f(value))).collect();
                workers
                    .into_iter()
                    .map(|worker| worker.join().expect("probe worker"))
                    .collect::<Vec<_>>()
            })
        })
        .collect()
}
