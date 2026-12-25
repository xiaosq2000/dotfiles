//! Best-effort notifications after publication. Each target shares one deadline
//! across discovery, probes and all of its commands.
use super::state::current_link_path;
use crate::infra::{which, xdg_state_home};
use crate::process::capture;
use std::collections::BTreeSet;
use std::os::unix::fs::{FileTypeExt, MetadataExt};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};
use std::{env, fs};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Reload {
    Kitty,
    Tmux,
    Herdr,
    Desktop(bool), // true for dark
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum ReloadOutcome {
    Done,
    Skipped(&'static str),
    Failed(&'static str),
}
use ReloadOutcome::*;

impl ReloadOutcome {
    pub fn label(&self) -> String {
        match self {
            Done => "reloaded".into(),
            Skipped(reason) => format!("skipped ({reason})"),
            Failed(reason) => format!("failed ({reason})"),
        }
    }
}

fn run(cmd: &mut Command, deadline: Instant) -> ReloadOutcome {
    let Some(left) = deadline.checked_duration_since(Instant::now()) else {
        return Failed("timeout");
    };
    match capture(cmd, left) {
        Some((0, _, _)) => Done,
        Some(_) => Failed("command failed"),
        None => Failed("timeout or unavailable"),
    }
}

impl Reload {
    pub fn label(self) -> &'static str {
        match self {
            Self::Kitty => "kitty",
            Self::Tmux => "tmux",
            Self::Herdr => "herdr",
            Self::Desktop(true) => "GNOME prefer-dark",
            Self::Desktop(false) => "GNOME prefer-light",
        }
    }

    pub fn notify(self, home: &Path) -> ReloadOutcome {
        self.notify_in(home, |key| env::var_os(key).is_some_and(|v| !v.is_empty()))
    }

    fn notify_in(self, home: &Path, set: impl Fn(&str) -> bool) -> ReloadOutcome {
        if matches!(self, Self::Kitty | Self::Desktop(_))
            && (set("SSH_CONNECTION") || set("SSH_TTY"))
        {
            return Skipped("ssh session");
        }
        let deadline = Instant::now() + Duration::from_secs(2);
        match self {
            Self::Kitty => kitty(home, set("KITTY_WINDOW_ID"), deadline),
            Self::Tmux => {
                let Some(bin) = which("tmux") else {
                    return Skipped("tmux unavailable");
                };
                if run(Command::new(&bin).arg("list-sessions"), deadline) != Done {
                    return Skipped("no tmux session");
                }
                run(
                    Command::new(bin)
                        .arg("source-file")
                        .arg(current_link_path(home).join("tmux.conf")),
                    deadline,
                )
            }
            Self::Herdr => {
                let Some(bin) = which("herdr") else {
                    return Skipped("herdr unavailable");
                };
                run(
                    Command::new(bin).args(["server", "reload-config"]),
                    deadline,
                )
            }
            Self::Desktop(dark) => {
                if !set("DISPLAY") && !set("WAYLAND_DISPLAY") {
                    return Skipped("headless");
                }
                let Some(bin) = which("gsettings") else {
                    return Skipped("gsettings unavailable");
                };
                run(
                    Command::new(bin).args([
                        "set",
                        "org.gnome.desktop.interface",
                        "color-scheme",
                        if dark { "prefer-dark" } else { "prefer-light" },
                    ]),
                    deadline,
                )
            }
        }
    }
}

fn kitty(home: &Path, window: bool, deadline: Instant) -> ReloadOutcome {
    let Some(bin) = which("kitten") else {
        return Skipped("kitten unavailable");
    };
    let theme = current_link_path(home).join("kitty.conf");
    if fs::File::open(&theme).is_err() {
        return Skipped("theme unavailable");
    }
    let send = |socket: Option<&Path>| {
        let mut cmd = Command::new(&bin);
        // Don't let an inherited address silently redirect a window request.
        cmd.env_remove("KITTY_LISTEN_ON").arg("@");
        if let Some(path) = socket {
            cmd.arg("--to").arg(format!("unix:{}", path.display()));
        }
        run(
            cmd.args(["set-colors", "--all", "--configured"])
                .arg(&theme),
            deadline,
        )
    };
    let sockets = kitty_sockets(home, window);
    if window && sockets.is_empty() {
        return send(None);
    }

    let mut outcome = Skipped("no local socket");
    for socket in sockets {
        if Instant::now() >= deadline {
            return if outcome == Done {
                Done
            } else {
                Failed("timeout")
            };
        }
        let result = send(Some(&socket));
        // Keep notifying other instances, but a stale socket cannot undo success.
        if outcome != Done {
            outcome = result;
        }
    }
    outcome
}

fn kitty_sockets(home: &Path, window: bool) -> BTreeSet<PathBuf> {
    // SAFETY: geteuid has no preconditions.
    let uid = unsafe { libc::geteuid() };
    let owned_socket = |path: &PathBuf| {
        path.to_str().is_some()
            && path
                .symlink_metadata()
                .is_ok_and(|m| m.uid() == uid && m.file_type().is_socket())
    };
    let address = |value: &str| {
        value
            .strip_prefix("unix:")
            .map(PathBuf::from)
            .filter(|p| p.is_absolute())
            .filter(owned_socket)
    };
    let mut paths = BTreeSet::new();
    if let Ok(value) = env::var("KITTY_LISTEN_ON")
        && let Some(path) = address(&value)
    {
        paths.insert(path);
        // A socket-only window must use its own verified listener, not the TTY.
        if window {
            return paths;
        }
    }
    let pointer = env::var_os("XDG_RUNTIME_DIR")
        .filter(|v| !v.is_empty())
        .map(|v| PathBuf::from(v).join("dotfiles-kitty-socket"))
        .unwrap_or_else(|| xdg_state_home(home).join("dotfiles/kitty-socket"));
    if pointer
        .symlink_metadata()
        .is_ok_and(|m| m.is_file() && m.uid() == uid && m.len() <= 4096)
        && let Ok(value) = fs::read_to_string(&pointer)
        && let Some(path) = address(value.trim())
    {
        paths.insert(path);
    }
    if let Ok(dir) = fs::read_dir("/tmp") {
        for entry in dir.flatten() {
            if entry
                .file_name()
                .to_str()
                .is_some_and(|s| s == "kitty" || s.starts_with("kitty-"))
                && owned_socket(&entry.path())
            {
                paths.insert(entry.path());
            }
        }
    }
    paths
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ssh_precedes_window_and_desktop_detection() {
        for ssh in ["SSH_CONNECTION", "SSH_TTY"] {
            for target in [Reload::Kitty, Reload::Desktop(true)] {
                let result = target.notify_in(Path::new("/"), |name| {
                    assert_ne!(
                        name, "KITTY_WINDOW_ID",
                        "must skip before checking the window"
                    );
                    [ssh, "DISPLAY", "KITTY_WINDOW_ID"].contains(&name)
                });
                assert_eq!(result, Skipped("ssh session"));
            }
        }
        assert_eq!(
            Reload::Desktop(false).notify_in(Path::new("/"), |_| false),
            Skipped("headless")
        );
    }
}
