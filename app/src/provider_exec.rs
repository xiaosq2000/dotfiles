//! Shared trust checks and bounded subprocess capture for local providers.

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::env;
use std::ffi::OsStr;
use std::fs;
use std::io::{self, Read};
use std::os::fd::AsRawFd;
use std::os::unix::fs::MetadataExt;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::{Duration, Instant};

pub const NONINTERACTIVE_ENV_VAR: &str = "DOTFILES_NONINTERACTIVE";

pub fn reconcile_command(path: &Path) -> Command {
    let mut cmd = Command::new(path);
    cmd.env_remove("DOTFILES_ENGINE_BIN");
    if let Ok(engine) = env::current_exe() {
        cmd.env("DOTFILES_ENGINE_BIN", engine);
    }
    cmd
}

#[derive(Deserialize, Serialize)]
struct CompanionReport {
    #[serde(skip_serializing)]
    schema_version: u32,
    status: String,
    summary: String,
    reason: Option<String>,
    retry_hint: Option<String>,
    #[serde(default)]
    actions: Vec<String>,
    #[serde(default)]
    issues: Vec<String>,
}

fn run_companion(mut cmd: Command) -> Result<CompanionReport, String> {
    let timeout_ms = env::var("DOTFILES_COMPANION_TIMEOUT_MS")
        .ok()
        .filter(|s| s.bytes().all(|b| b.is_ascii_digit()))
        .and_then(|s| s.parse::<u64>().ok())
        .filter(|ms| (50..=30_000).contains(ms))
        .unwrap_or(30_000);
    let timeout = Duration::from_millis(timeout_ms);
    // Only the hidden companion command owns cancellation, not hardware probes.
    let cancelled = Arc::new(AtomicBool::new(false));
    let mut handlers = Vec::new();
    let outcome = (|| {
        for signal in [libc::SIGINT, libc::SIGTERM] {
            let id = signal_hook::flag::register(signal, Arc::clone(&cancelled))
                .map_err(|e| format!("cannot register cancellation handler: {e}"))?;
            handlers.push(id);
        }
        Ok::<_, String>(capture_cancellable(
            &mut cmd, timeout, 64 * 1024, 32 * 1024, &cancelled,
        ))
    })();
    for id in handlers {
        signal_hook::low_level::unregister(id);
    }
    let (code, stdout, stderr) = match outcome? {
        CaptureOutcome::Exited {
            code,
            stdout,
            stderr,
        } => (code, stdout, stderr),
        CaptureOutcome::SpawnError(e) => return Err(format!("cannot run companion: {e}")),
        CaptureOutcome::TimedOut => {
            return Err(format!("companion timed out after {timeout_ms} ms"));
        }
        CaptureOutcome::StdoutOverflow => return Err("companion stdout exceeded 64 KiB".into()),
    };
    let diagnostic = stderr
        .split(|&byte| byte == b'\n')
        .filter_map(|line| std::str::from_utf8(line).ok())
        .map(str::trim)
        .find(|line| !line.is_empty())
        .map(|line| format!(": {line}"))
        .unwrap_or_default();
    let mut report: CompanionReport = serde_json::from_slice(&stdout)
        .map_err(|_| format!("invalid companion JSON (exit {code}){diagnostic}"))?;
    if report.schema_version != 1
        || !matches!(
            report.status.as_str(),
            "ok" | "deferred" | "error" | "skipped"
        )
    {
        return Err("invalid companion schema version or status".into());
    }
    if code != 0 && report.status != "error" {
        return Err(format!("companion exited with code {code}{diagnostic}"));
    }
    if report.summary.trim().is_empty() {
        report.summary = format!("companion reported {}", report.status);
    }
    Ok(report)
}

/// Stateless filter: only the caller coordinates transactions and records outcomes.
pub fn companion(id: &str, dry_run: bool, no_sudo: bool, no_externals: bool) -> Value {
    const COMPONENTS: &[(&str, &str)] = &[
        (".local", ".local"),
        ("libexec", ".local/libexec"),
        ("dotfiles", ".local/libexec/dotfiles"),
        ("reconcile.d", "reconcile.d"),
    ];
    let domain = format!("companion:{id}");
    let path = env::var_os("HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .ok_or_else(|| "HOME must be an absolute path".to_string())
        .and_then(|home| resolve_trusted_path(&home, id, COMPONENTS, false, 64));
    let mut cmd = match path {
        Ok(ProviderPath::Installed(path)) => Command::new(path),
        Ok(ProviderPath::Missing(_)) => {
            return json!({
                "domain": domain, "status": "deferred", "reason": "companion_not_installed",
                "summary": format!("companion '{id}' not installed"),
                "retry_hint": format!("Install companion '{id}' and run `dotfiles sync`"),
                "actions": [], "issues": [],
            });
        }
        Err(msg) => {
            return json!({
                "domain": domain, "status": "error", "reason": "unsafe_companion_path",
                "summary": msg, "actions": [], "issues": [msg],
                "retry_hint": format!("Fix permissions/ownership on ~/.local/libexec/dotfiles/reconcile.d/{id} and run `dotfiles sync`"),
            });
        }
    };
    apply_sanitized_env(&mut cmd, false);
    cmd.arg("reconcile")
        .env("DOTFILES_RECONCILE_ACTIVE", "1")
        .env("DOTFILES_UPGRADE_BATCH", "1");
    if dry_run {
        cmd.arg("--dry-run");
    }
    if no_sudo {
        cmd.arg("--no-sudo").env("DOTFILES_NO_SUDO", "1");
    }
    if no_externals {
        cmd.arg("--no-externals").env("DOTFILES_NO_EXTERNALS", "1");
    }
    match run_companion(cmd) {
        Ok(report) => {
            let mut outcome = json!(report);
            outcome["domain"] = json!(domain);
            outcome
        }
        Err(msg) => json!({
            "domain": domain, "status": "error", "reason": "companion_exec_failed",
            "summary": msg, "actions": [], "issues": [msg],
            "retry_hint": format!("Check companion '{id}' and run `dotfiles sync`"),
        }),
    }
}

/// Exact environment allowlist forwarded to provider subprocesses.
pub const ALLOWED_ENV_VARS: &[&str] = &[
    "PATH",
    "HOME",
    "USER",
    "LOGNAME",
    "XDG_CONFIG_HOME",
    "XDG_DATA_HOME",
    "XDG_STATE_HOME",
    "XDG_CACHE_HOME",
    "XDG_RUNTIME_DIR",
    "DBUS_SESSION_BUS_ADDRESS",
    "WAYLAND_DISPLAY",
    "DISPLAY",
    "LANG",
    "LC_ALL",
    "LC_CTYPE",
    "TERM",
    "NO_COLOR",
];

pub fn valid_id(s: &str, max_id_len: usize) -> bool {
    let bytes = s.as_bytes();
    if bytes.is_empty() || bytes.len() > max_id_len {
        return false;
    }
    if !matches!(bytes[0], b'a'..=b'z' | b'0'..=b'9') {
        return false;
    }
    bytes[1..]
        .iter()
        .all(|&b| matches!(b, b'a'..=b'z' | b'0'..=b'9' | b'_' | b'-'))
}

fn validate_trusted_dir(meta: fs::Metadata, label: &str, euid: u32) -> Result<(), String> {
    if meta.file_type().is_symlink() {
        return Err(format!("{label} must not be a symlink"));
    }
    if !meta.is_dir() {
        return Err(format!("{label} is not a directory"));
    }
    let uid = meta.uid();
    if uid != euid && uid != 0 {
        return Err(format!("{label} has untrusted owner uid {uid}"));
    }
    let mode = meta.mode() & 0o7777;
    if mode & 0o022 != 0 {
        return Err(format!(
            "{label} is group/world-writable (mode 0o{mode:04o})"
        ));
    }
    Ok(())
}

#[derive(Deserialize, PartialEq)]
#[serde(rename_all = "lowercase")]
pub enum NetworkStatus {
    Direct,
    Metered,
}

#[derive(Deserialize)]
pub struct NetworkCost {
    pub status: NetworkStatus,
    pub label: String,
    pub warning: Option<String>,
}

pub enum NetworkCostOutcome {
    Absent,
    Ok(NetworkCost),
    Invalid(String),
}

/// A local hook may advise about downloads. It never authorizes a write.
pub fn network_cost(home: &Path) -> NetworkCostOutcome {
    use NetworkCostOutcome::{Absent, Invalid};

    let config = crate::infra::xdg_config_home(home);
    if !config.is_absolute() {
        return Invalid("XDG_CONFIG_HOME must be absolute".into());
    }
    if config
        .symlink_metadata()
        .is_err_and(|e| e.kind() == io::ErrorKind::NotFound)
    {
        return Absent;
    }
    let path = match resolve_trusted_path(
        &config,
        "network-cost",
        &[("dotfiles", "dotfiles"), ("hooks", "hooks")],
        false,
        64,
    ) {
        Ok(ProviderPath::Installed(path)) => path,
        Ok(ProviderPath::Missing(_)) => return Absent,
        Err(reason) => return Invalid(reason),
    };
    let mut cmd = Command::new(path);
    apply_sanitized_env(&mut cmd, false);
    let stdout = match capture(&mut cmd, Duration::from_secs(2), 4096, 2048) {
        CaptureOutcome::Exited { code: 0, stdout, .. } => stdout,
        CaptureOutcome::Exited { code, .. } => return Invalid(format!("exit code {code}")),
        CaptureOutcome::SpawnError(e) => return Invalid(format!("could not run: {e}")),
        CaptureOutcome::TimedOut => return Invalid("timed out after 2 seconds".into()),
        CaptureOutcome::StdoutOverflow => return Invalid("stdout exceeded 4 KiB".into()),
    };
    let Ok(mut cost) = serde_json::from_slice::<NetworkCost>(&stdout) else {
        return Invalid("invalid JSON or network status".into());
    };
    cost.label = crate::ui::clean_route_label(&cost.label);
    if cost.label.is_empty() {
        return Invalid("empty route label".into());
    }
    cost.warning = cost
        .warning
        .as_deref()
        .map(crate::ui::clean_route_label)
        .filter(|s| !s.is_empty());
    NetworkCostOutcome::Ok(cost)
}

pub enum ProviderPath {
    Installed(PathBuf),
    Missing(String),
}

/// Walk top-down so a missing descendant cannot hide an unsafe ancestor.
pub fn resolve_trusted_path(
    home: &Path,
    id: &str,
    components: &[(&str, &str)],
    allow_contained_leaf_symlink: bool,
    max_id_len: usize,
) -> Result<ProviderPath, String> {
    if !valid_id(id, max_id_len) {
        return Err(format!("invalid provider id: {id:?}"));
    }

    // SAFETY: `geteuid` is always safe to call and has no preconditions.
    let euid = unsafe { libc::geteuid() };

    let mut cur = home.to_path_buf();
    let home_meta = fs::symlink_metadata(home).map_err(|e| {
        if e.kind() == io::ErrorKind::NotFound {
            format!("home directory missing ({})", home.display())
        } else {
            format!("cannot stat home: {e}")
        }
    })?;
    validate_trusted_dir(home_meta, "home", euid)?;
    for &(component, label) in components {
        cur.push(component);
        match fs::symlink_metadata(&cur) {
            Ok(meta) => validate_trusted_dir(meta, label, euid)?,
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                return Ok(ProviderPath::Missing(format!(
                    "{label} directory missing ({})",
                    cur.display()
                )));
            }
            Err(e) => return Err(format!("cannot stat {label}: {e}")),
        }
    }
    let dir = cur.file_name().unwrap_or_default().to_string_lossy();
    let canon_dir =
        fs::canonicalize(&cur).map_err(|e| format!("cannot canonicalize {dir}: {e}"))?;
    let candidate = cur.join(id);
    let cand_lmeta = match fs::symlink_metadata(&candidate) {
        Ok(meta) => meta,
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            return Ok(ProviderPath::Missing(format!(
                "provider '{id}' not found in {dir}"
            )));
        }
        Err(e) => return Err(format!("cannot stat provider '{id}': {e}")),
    };
    if cand_lmeta.file_type().is_symlink() {
        if !allow_contained_leaf_symlink {
            return Err(format!("provider '{id}' must not be a symlink"));
        }
        let link_uid = cand_lmeta.uid();
        if link_uid != euid && link_uid != 0 {
            return Err(format!(
                "provider '{id}' symlink has untrusted owner uid {link_uid}"
            ));
        }
    }

    let canon_file =
        fs::canonicalize(&candidate).map_err(|e| format!("cannot resolve provider '{id}': {e}"))?;
    if !canon_file.starts_with(&canon_dir) || canon_file == canon_dir {
        return Err(format!("provider '{id}' escapes {dir}"));
    }

    // Verify any intermediate subdirectories strictly inside `canon_dir`.
    if let Some(mut parent) = canon_file.parent() {
        while parent != canon_dir {
            let pmeta = fs::metadata(parent)
                .map_err(|e| format!("cannot stat parent dir for '{id}': {e}"))?;
            let puid = pmeta.uid();
            if puid != euid && puid != 0 {
                return Err(format!(
                    "provider '{id}' parent dir has untrusted owner uid {puid}"
                ));
            }
            let pmode = pmeta.mode() & 0o7777;
            if pmode & 0o022 != 0 {
                return Err(format!(
                    "provider '{id}' parent dir is group/world-writable (mode 0o{pmode:04o})"
                ));
            }
            match parent.parent() {
                Some(next) => parent = next,
                None => break,
            }
        }
    }

    let file_meta = fs::metadata(&canon_file)
        .map_err(|e| format!("cannot stat resolved provider '{id}': {e}"))?;
    if !file_meta.is_file() {
        return Err(format!("provider '{id}' is not a regular file"));
    }
    let file_uid = file_meta.uid();
    if file_uid != euid && file_uid != 0 {
        return Err(format!(
            "provider '{id}' has untrusted owner uid {file_uid}"
        ));
    }
    let file_mode = file_meta.mode() & 0o7777;
    if file_mode & 0o022 != 0 {
        return Err(format!(
            "provider '{id}' is group/world-writable (mode 0o{file_mode:04o})"
        ));
    }
    if file_mode & 0o111 == 0 {
        return Err(format!(
            "provider '{id}' is not executable (mode 0o{file_mode:04o})"
        ));
    }

    Ok(ProviderPath::Installed(canon_file))
}

/// Clear all inherited environment variables and apply only the explicit allowlist.
pub fn apply_sanitized_env(cmd: &mut Command, interactive: bool) {
    let vars: Vec<(&str, std::ffi::OsString)> = ALLOWED_ENV_VARS
        .iter()
        .filter_map(|&k| env::var_os(k).map(|v| (k, v)))
        .collect();
    apply_sanitized_env_from(
        cmd,
        interactive,
        vars.iter().map(|(k, v)| (*k, v.as_os_str())),
    );
}

pub fn apply_sanitized_env_from<'a, I>(cmd: &mut Command, interactive: bool, vars: I)
where
    I: IntoIterator<Item = (&'a str, &'a OsStr)>,
{
    cmd.env_clear();
    for (key, val) in vars {
        if ALLOWED_ENV_VARS.contains(&key) {
            cmd.env(key, val);
        }
    }
    if !interactive {
        cmd.env(NONINTERACTIVE_ENV_VAR, "1");
    }
}

#[derive(Debug)]
pub enum CaptureOutcome {
    Exited {
        code: i32,
        stdout: Vec<u8>,
        stderr: Vec<u8>,
    },
    TimedOut,
    StdoutOverflow,
    SpawnError(String),
}

fn set_nonblocking(fd: std::os::fd::RawFd) -> bool {
    // SAFETY: `fd` is a valid open pipe descriptor owned by this process.
    unsafe {
        let flags = libc::fcntl(fd, libc::F_GETFL);
        if flags < 0 {
            return false;
        }
        libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) >= 0
    }
}

fn kill_process_group(pgid: Option<libc::pid_t>) {
    if let Some(pgid) = pgid
        && pgid > 1
    {
        // SAFETY: `pre_exec` placed the child into its own process group (`pgid == pid > 1`).
        unsafe {
            let _ = libc::kill(-pgid, libc::SIGKILL);
        }
    }
}

struct ProcessGroupGuard(Option<libc::pid_t>);

impl Drop for ProcessGroupGuard {
    fn drop(&mut self) {
        kill_process_group(self.0);
    }
}

fn kill_child_group(child: &mut std::process::Child, pgid: Option<libc::pid_t>) {
    kill_process_group(pgid);
    let _ = child.kill();
    let _ = child.wait();
}

enum DrainResult {
    Ok,
    Overflow,
}

fn drain_stdout_strict<R: Read>(
    slot: &mut Option<R>,
    buf: &mut Vec<u8>,
    max_bytes: usize,
) -> DrainResult {
    let mut chunk = [0u8; 4096];
    let mut close = false;
    let max_iters = (max_bytes / chunk.len()) + 2;
    if let Some(reader) = slot.as_mut() {
        for _ in 0..max_iters {
            match reader.read(&mut chunk) {
                Ok(0) => {
                    close = true;
                    break;
                }
                Ok(n) => {
                    if buf.len().saturating_add(n) > max_bytes {
                        *slot = None;
                        return DrainResult::Overflow;
                    }
                    buf.extend_from_slice(&chunk[..n]);
                }
                Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
                Err(err) if err.kind() == io::ErrorKind::WouldBlock => break,
                Err(_) => {
                    close = true;
                    break;
                }
            }
        }
    }
    if close {
        *slot = None;
    }
    DrainResult::Ok
}

fn drain_stderr_bounded<R: Read>(slot: &mut Option<R>, buf: &mut Vec<u8>, max_bytes: usize) {
    let mut chunk = [0u8; 4096];
    let mut close = false;
    if let Some(reader) = slot.as_mut() {
        for _ in 0..8 {
            match reader.read(&mut chunk) {
                Ok(0) => {
                    close = true;
                    break;
                }
                Ok(n) => {
                    let keep = n.min(max_bytes.saturating_sub(buf.len()));
                    buf.extend_from_slice(&chunk[..keep]);
                }
                Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
                Err(err) if err.kind() == io::ErrorKind::WouldBlock => break,
                Err(_) => {
                    close = true;
                    break;
                }
            }
        }
    }
    if close {
        *slot = None;
    }
}

pub fn capture(
    cmd: &mut Command,
    timeout: Duration,
    max_stdout: usize,
    max_stderr: usize,
) -> CaptureOutcome {
    capture_cancellable(cmd, timeout, max_stdout, max_stderr, &AtomicBool::new(false))
}

fn capture_cancellable(
    cmd: &mut Command,
    timeout: Duration,
    max_stdout: usize,
    max_stderr: usize,
    cancelled: &AtomicBool,
) -> CaptureOutcome {
    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    // SAFETY: only direct syscall wrappers in the post-fork child. Check for
    // parent death between fork and prctl before executing the provider.
    unsafe {
        let parent_pid = libc::getpid();
        cmd.pre_exec(move || {
            if libc::setpgid(0, 0) != 0
                || libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL) != 0
            {
                return Err(io::Error::last_os_error());
            }
            if libc::getppid() != parent_pid {
                libc::_exit(128 + libc::SIGKILL);
            }
            Ok(())
        });
    }

    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(err) => return CaptureOutcome::SpawnError(err.to_string()),
    };
    let pgid = libc::pid_t::try_from(child.id()).ok().filter(|&p| p > 1);
    let _pg_guard = ProcessGroupGuard(pgid);

    let mut stdout_pipe = child.stdout.take();
    let mut stderr_pipe = child.stderr.take();
    let stdout_ok = stdout_pipe
        .as_ref()
        .is_some_and(|p| set_nonblocking(p.as_raw_fd()));
    let stderr_ok = stderr_pipe
        .as_ref()
        .is_some_and(|p| set_nonblocking(p.as_raw_fd()));
    if !stdout_ok || !stderr_ok {
        drop(stdout_pipe);
        drop(stderr_pipe);
        kill_child_group(&mut child, pgid);
        return CaptureOutcome::SpawnError("failed to configure non-blocking pipes".to_string());
    }

    let mut out_bytes = Vec::new();
    let mut err_bytes = Vec::new();
    let deadline = Instant::now() + timeout;

    loop {
        if cancelled.load(Ordering::Relaxed) {
            kill_child_group(&mut child, pgid);
            return CaptureOutcome::SpawnError("cancelled by signal".into());
        }
        if matches!(
            drain_stdout_strict(&mut stdout_pipe, &mut out_bytes, max_stdout),
            DrainResult::Overflow
        ) {
            drop(stdout_pipe);
            drop(stderr_pipe);
            kill_child_group(&mut child, pgid);
            return CaptureOutcome::StdoutOverflow;
        }
        drain_stderr_bounded(&mut stderr_pipe, &mut err_bytes, max_stderr);

        match child.try_wait() {
            Ok(Some(status)) => {
                if matches!(
                    drain_stdout_strict(&mut stdout_pipe, &mut out_bytes, max_stdout),
                    DrainResult::Overflow
                ) {
                    drop(stdout_pipe);
                    drop(stderr_pipe);
                    kill_process_group(pgid);
                    return CaptureOutcome::StdoutOverflow;
                }
                drain_stderr_bounded(&mut stderr_pipe, &mut err_bytes, max_stderr);
                drop(stdout_pipe);
                drop(stderr_pipe);
                kill_process_group(pgid);
                return CaptureOutcome::Exited {
                    code: status.code().unwrap_or(1),
                    stdout: out_bytes,
                    stderr: err_bytes,
                };
            }
            Ok(None) => {
                let Some(rem) = deadline.checked_duration_since(Instant::now()) else {
                    drop(stdout_pipe);
                    drop(stderr_pipe);
                    kill_child_group(&mut child, pgid);
                    return CaptureOutcome::TimedOut;
                };
                if rem.is_zero() {
                    drop(stdout_pipe);
                    drop(stderr_pipe);
                    kill_child_group(&mut child, pgid);
                    return CaptureOutcome::TimedOut;
                }

                let mut fds = [libc::pollfd {
                    fd: -1,
                    events: libc::POLLIN,
                    revents: 0,
                }; 2];
                let mut nfds: libc::nfds_t = 0;
                if let Some(p) = stdout_pipe.as_ref() {
                    fds[nfds as usize].fd = p.as_raw_fd();
                    nfds += 1;
                }
                if let Some(p) = stderr_pipe.as_ref() {
                    fds[nfds as usize].fd = p.as_raw_fd();
                    nfds += 1;
                }
                if nfds > 0 {
                    let wait_ms = rem.as_millis().clamp(1, 15) as libc::c_int;
                    // SAFETY: `fds` holds `nfds` valid open pipe descriptors.
                    unsafe {
                        let _ = libc::poll(fds.as_mut_ptr(), nfds, wait_ms);
                    }
                } else {
                    thread::sleep(rem.min(Duration::from_millis(15)));
                }
            }
            Err(err) => {
                drop(stdout_pipe);
                drop(stderr_pipe);
                kill_child_group(&mut child, pgid);
                return CaptureOutcome::SpawnError(err.to_string());
            }
        }
    }
}
