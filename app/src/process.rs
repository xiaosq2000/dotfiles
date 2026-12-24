//! Subprocess capture for non-interactive commands and bounded status probes.
use std::io::{Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::process::CommandExt;
use std::process::{Child, Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

const MAX_CAPTURE_BYTES: usize = 512 * 1024;

/// Status checks must not keep the dashboard or Doctor waiting on external tools.
pub fn run_probe(prog: &str, args: &[&str]) -> (i32, String, String) {
    run_capture_timeout(prog, args, Duration::from_secs(10)).unwrap_or_else(|| {
        (
            124,
            String::new(),
            format!("{prog} probe failed to start or timed out"),
        )
    })
}

pub fn run_capture(prog: &str, args: &[&str]) -> (i32, String, String) {
    match Command::new(prog).args(args).stdin(Stdio::null()).output() {
        Ok(out) => (
            out.status.code().unwrap_or(1),
            String::from_utf8_lossy(&out.stdout).trim().to_string(),
            String::from_utf8_lossy(&out.stderr).trim().to_string(),
        ),
        Err(err) => (127, String::new(), err.to_string()),
    }
}

pub fn run_capture_timeout(
    prog: &str,
    args: &[&str],
    timeout: Duration,
) -> Option<(i32, String, String)> {
    run_capture_timeout_env(prog, args, &[], timeout)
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

fn drain_nonblocking<R: Read>(slot: &mut Option<R>, buf: &mut Vec<u8>, verbose: bool) {
    let mut chunk = [0u8; 4096];
    let mut close = false;
    if let Some(reader) = slot.as_mut() {
        // Drain excess bytes instead of closing a noisy tool's pipe (SIGPIPE).
        // Bound each turn so a continuously writable pipe cannot starve the deadline.
        for _ in 0..MAX_CAPTURE_BYTES / chunk.len() {
            match reader.read(&mut chunk) {
                Ok(0) => {
                    close = true;
                    break;
                }
                Ok(n) => {
                    if verbose {
                        let _ = std::io::stderr().write_all(&chunk[..n]);
                    }
                    let keep = n.min(MAX_CAPTURE_BYTES - buf.len());
                    buf.extend_from_slice(&chunk[..keep]);
                }
                Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => break,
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

pub fn run_capture_timeout_env(
    prog: &str,
    args: &[&str],
    envs: &[(&str, &str)],
    timeout: Duration,
) -> Option<(i32, String, String)> {
    let mut cmd = Command::new(prog);
    cmd.args(args);
    for &(k, v) in envs {
        cmd.env(k, v);
    }
    capture(&mut cmd, timeout)
}

pub fn capture(cmd: &mut Command, timeout: Duration) -> Option<(i32, String, String)> {
    capture_output(cmd, timeout, false)
}

fn kill_child_group(child: &mut Child) {
    if let Ok(pgid) = libc::pid_t::try_from(child.id())
        && pgid > 1
    {
        // SAFETY: `pre_exec` placed the child into its own process group (`pgid == pid > 1`).
        unsafe {
            let _ = libc::kill(-pgid, libc::SIGKILL);
        }
    }
    let _ = child.kill();
    let _ = child.wait();
}

pub fn capture_output(
    cmd: &mut Command,
    timeout: Duration,
    verbose: bool,
) -> Option<(i32, String, String)> {
    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    // SAFETY: `getpid` is always safe and returns the current process PID.
    #[cfg(target_os = "linux")]
    let parent_pid = unsafe { libc::getpid() };
    // SAFETY: `setpgid`, `prctl`, `getppid`, and `_exit` are async-signal-safe.
    // Isolating the child in its own process group lets timeout/error cleanup kill
    // grandchildren too, while `PR_SET_PDEATHSIG` ensures parent death (SIGINT/SIGTERM/SIGKILL)
    // immediately terminates the direct backend child instead of leaving an orphan.
    unsafe {
        cmd.pre_exec(move || {
            if libc::setpgid(0, 0) != 0 {
                return Err(std::io::Error::last_os_error());
            }
            #[cfg(target_os = "linux")]
            {
                if libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL) != 0 {
                    return Err(std::io::Error::last_os_error());
                }
                if libc::getppid() != parent_pid {
                    libc::_exit(1);
                }
            }
            Ok(())
        });
    }
    let mut child = cmd.spawn().ok()?;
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
        kill_child_group(&mut child);
        return None;
    }

    let mut out_bytes = Vec::new();
    let mut err_bytes = Vec::new();
    let deadline = Instant::now() + timeout;
    loop {
        drain_nonblocking(&mut stdout_pipe, &mut out_bytes, verbose);
        drain_nonblocking(&mut stderr_pipe, &mut err_bytes, verbose);

        match child.try_wait() {
            Ok(Some(status)) => {
                // One final non-blocking drain captures buffered child output; dropping
                // both pipes immediately guarantees zero leaked fds/threads even if a
                // detached grandchild inherited the pipe write ends.
                drain_nonblocking(&mut stdout_pipe, &mut out_bytes, verbose);
                drain_nonblocking(&mut stderr_pipe, &mut err_bytes, verbose);
                drop(stdout_pipe);
                drop(stderr_pipe);
                return Some((
                    status.code().unwrap_or(1),
                    String::from_utf8_lossy(&out_bytes).trim().to_string(),
                    String::from_utf8_lossy(&err_bytes).trim().to_string(),
                ));
            }
            Ok(None) => {
                let Some(rem) = deadline.checked_duration_since(Instant::now()) else {
                    drop(stdout_pipe);
                    drop(stderr_pipe);
                    kill_child_group(&mut child);
                    return None;
                };
                if rem.is_zero() {
                    drop(stdout_pipe);
                    drop(stderr_pipe);
                    kill_child_group(&mut child);
                    return None;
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
            Err(_) => {
                drop(stdout_pipe);
                drop(stderr_pipe);
                kill_child_group(&mut child);
                return None;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::fs;

    #[test]
    fn large_outputs_are_drained_without_breaking_the_child_pipe() {
        let (rc, stdout, stderr) = super::run_capture_timeout(
            "sh",
            &["-c", "head -c 1048576 /dev/zero && echo done >&2"],
            std::time::Duration::from_secs(5),
        )
        .unwrap();
        assert_eq!(rc, 0);
        assert_eq!(stdout.len(), super::MAX_CAPTURE_BYTES);
        assert_eq!(stderr, "done");
    }

    #[test]
    fn a_stalled_probe_cannot_hold_the_caller_indefinitely() {
        let start = std::time::Instant::now();
        assert!(
            super::run_capture_timeout("sleep", &["10"], std::time::Duration::from_millis(30))
                .is_none()
        );
        assert!(start.elapsed() < std::time::Duration::from_secs(2));
    }

    #[test]
    fn run_capture_timeout_does_not_hang_when_grandchild_inherits_pipes() {
        const ITERS: usize = 20;
        let count_pipe_fds = || -> usize {
            fs::read_dir("/proc/self/fd")
                .map(|entries| {
                    entries
                        .flatten()
                        .filter(|ent| {
                            fs::read_link(ent.path())
                                .ok()
                                .is_some_and(|p| p.to_string_lossy().starts_with("pipe:"))
                        })
                        .count()
                })
                .unwrap_or(0)
        };
        let pipes_before = count_pipe_fds();
        let t0 = std::time::Instant::now();
        for _ in 0..ITERS {
            let res = super::run_capture_timeout(
                "sh",
                &[
                    "-c",
                    "(sleep 2) >/dev/stdout 2>/dev/stderr & echo done; exit 0",
                ],
                std::time::Duration::from_millis(250),
            );
            let (rc, out, _err) = res.expect("child exited cleanly before deadline");
            assert_eq!(rc, 0);
            assert_eq!(out, "done");
        }
        let elapsed = t0.elapsed();
        let pipes_after = count_pipe_fds();
        assert!(
            elapsed < std::time::Duration::from_millis(1200),
            "run_capture_timeout hung waiting on grandchild pipe: {elapsed:?}"
        );
        // 20 calls leaking 1-2 pipes each would keep +20..+40 pipe fds open for 2s;
        // single-threaded non-blocking poll drops both pipes immediately on child exit.
        assert!(
            pipes_after < pipes_before + ITERS,
            "pipe fds leaked across {ITERS} calls: before={pipes_before}, after={pipes_after}"
        );
    }

    #[test]
    fn timeout_kills_child_process_group_including_grandchildren() {
        let pid_file = std::env::temp_dir().join(format!(
            "dotfiles-pgid-grandchild-{}-{}.pid",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        let pid_str = pid_file.to_string_lossy().into_owned();
        let script = format!(
            "sleep 30 & gpid=$!; printf '%s\\n' \"$gpid\" > '{pid_str}.tmp' && mv '{pid_str}.tmp' '{pid_str}'; wait"
        );

        let res = super::run_capture_timeout(
            "sh",
            &["-c", &script],
            std::time::Duration::from_millis(300),
        );
        assert!(res.is_none(), "expected command to time out");

        let raw_pid = fs::read_to_string(&pid_file)
            .expect("shell should have recorded grandchild PID before timeout");
        let _ = fs::remove_file(&pid_file);
        let gpid: libc::pid_t = raw_pid.trim().parse().expect("valid grandchild PID");
        assert!(gpid > 1);

        fn pid_exited(pid: libc::pid_t) -> bool {
            // SAFETY: signal 0 only probes process existence without delivering a signal.
            if unsafe { libc::kill(pid, 0) } != 0 {
                return std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH);
            }
            fs::read_to_string(format!("/proc/{pid}/stat"))
                .ok()
                .and_then(|s| s.rsplit_once(") ").map(|(_, rest)| rest.starts_with('Z')))
                .unwrap_or(false)
        }

        // Poll briefly for PID 1 / subreaper to reap (or observe zombie state on) the killed grandchild.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        let mut gone = false;
        while std::time::Instant::now() < deadline {
            if pid_exited(gpid) {
                gone = true;
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        if !gone {
            // Clean up any leaked grandchild before failing the test.
            unsafe {
                let _ = libc::kill(gpid, libc::SIGKILL);
            }
            panic!("grandchild PID {gpid} survived parent timeout");
        }
    }
}
