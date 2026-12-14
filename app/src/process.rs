//! Subprocess capture for non-interactive commands and bounded status probes.
use std::io::{Read, Write};
use std::os::fd::AsRawFd;
use std::process::{Command, Stdio};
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

pub fn capture_output(
    cmd: &mut Command,
    timeout: Duration,
    verbose: bool,
) -> Option<(i32, String, String)> {
    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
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
        let _ = child.kill();
        let _ = child.wait();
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
                    let _ = child.kill();
                    let _ = child.wait();
                    return None;
                };
                if rem.is_zero() {
                    drop(stdout_pipe);
                    drop(stderr_pipe);
                    let _ = child.kill();
                    let _ = child.wait();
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
                let _ = child.kill();
                let _ = child.wait();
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
}
