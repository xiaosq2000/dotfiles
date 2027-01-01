use super::{HostSummary, MoshSession, NetDevBytes};
use crate::infra::which;
use crate::process::{run_capture_timeout, run_probe};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::net::Ipv4Addr;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::time::Duration;

const SYSTEMCTL_QUERY_TIMEOUT: Duration = Duration::from_millis(1200);

pub(crate) fn collect_host_summary() -> HostSummary {
    let os_pretty = fs::read_to_string("/etc/os-release")
        .ok()
        .and_then(|txt| {
            txt.lines()
                .find_map(|l| l.strip_prefix("PRETTY_NAME="))
                .map(|v| v.trim().trim_matches('"').to_string())
        })
        .unwrap_or_else(|| "Linux".to_string());

    let kernel = fs::read_to_string("/proc/sys/kernel/osrelease")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "-".to_string());
    let uptime = fs::read_to_string("/proc/uptime")
        .ok()
        .and_then(|txt| txt.split_whitespace().next()?.parse::<f64>().ok())
        .map(format_uptime)
        .unwrap_or_else(|| "-".to_string());

    HostSummary {
        os_pretty,
        kernel,
        uptime,
    }
}

fn format_uptime(secs: f64) -> String {
    let total = secs.max(0.0) as u64;
    let days = total / 86_400;
    let hours = (total % 86_400) / 3_600;
    let mins = (total % 3_600) / 60;
    if days > 0 {
        format!("{days}d {hours}h {mins}m")
    } else if hours > 0 {
        format!("{hours}h {mins}m")
    } else {
        format!("{mins}m")
    }
}

fn process_started_sec(pid: u32) -> Option<i64> {
    // comm (field 2) can contain spaces and closing parentheses.
    let stat = fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let ticks: i64 = stat
        .rsplit_once(')')?
        .1
        .split_whitespace()
        .nth(22 - 3)?
        .parse()
        .ok()?;
    // SAFETY: sysconf takes a valid constant and no pointers.
    let hz = unsafe { libc::sysconf(libc::_SC_CLK_TCK) };
    if hz <= 0 {
        return None;
    }
    let system = fs::read_to_string("/proc/stat").ok()?;
    let boot: i64 = system
        .lines()
        .find_map(|line| line.strip_prefix("btime "))?
        .parse()
        .ok()?;
    boot.checked_add(ticks / hz)
}

/// System manager, not the per-user service manager.
pub(crate) fn active_system_main_process(
    unit: &str,
) -> Option<(u32, Option<PathBuf>, Option<i64>)> {
    if !unit_is_active(unit, false).0 {
        return None;
    }
    let (0, out, _) = run_capture_timeout(
        "systemctl",
        &["show", "-p", "MainPID", "--value", unit],
        SYSTEMCTL_QUERY_TIMEOUT,
    )?
    else {
        return None;
    };
    let pid = out.trim().parse::<u32>().ok().filter(|pid| *pid > 0)?;
    let exe = fs::read_link(format!("/proc/{pid}/exe")).ok();
    Some((pid, exe, process_started_sec(pid)))
}

pub(crate) fn unit_is_active(unit: &str, user: bool) -> (bool, String) {
    if which("systemctl").is_none() {
        return (false, "unavailable".to_string());
    }
    let args: Vec<&str> = if user {
        vec!["--user", "is-active", unit]
    } else {
        vec!["is-active", unit]
    };
    let Some((_, out, _)) = run_capture_timeout("systemctl", &args, SYSTEMCTL_QUERY_TIMEOUT) else {
        return (false, "timeout".to_string());
    };
    let state = if out.is_empty() {
        "unknown".to_string()
    } else {
        out
    };
    (state == "active", state)
}

pub fn parse_proc_net_dev(content: &str) -> BTreeMap<String, NetDevBytes> {
    let mut map = BTreeMap::new();
    for line in content.lines().skip(2) {
        let Some((iface_raw, rest)) = line.split_once(':') else {
            continue;
        };
        let iface = iface_raw.trim();
        if iface.is_empty() || iface == "lo" {
            continue;
        }
        let cols: Vec<&str> = rest.split_whitespace().collect();
        if cols.len() < 9 {
            continue;
        }
        if let (Ok(rx_bytes), Ok(tx_bytes)) = (cols[0].parse::<u64>(), cols[8].parse::<u64>()) {
            map.insert(iface.to_string(), NetDevBytes { rx_bytes, tx_bytes });
        }
    }
    map
}

pub fn read_proc_net_dev() -> BTreeMap<String, NetDevBytes> {
    fs::read_to_string("/proc/net/dev")
        .map(|txt| parse_proc_net_dev(&txt))
        .unwrap_or_default()
}

fn parse_default_physical_iface(route_txt: &str) -> Option<String> {
    let mut fallback: Option<String> = None;
    for line in route_txt.lines().skip(1) {
        let cols: Vec<&str> = line.split_whitespace().collect();
        if cols.len() < 2 {
            continue;
        }
        let iface = cols[0];
        let dest = cols[1];
        if dest != "00000000" || iface == "lo" {
            continue;
        }
        if !is_tunnel_iface(iface) {
            return Some(iface.to_string());
        }
        if fallback.is_none() && !iface.starts_with("mesh") {
            fallback = Some(iface.to_string());
        }
    }
    fallback
}

/// Pure layer-3 interfaces have no link-layer address, regardless of their name.
pub(crate) fn is_l3_tunnel(name: &str) -> bool {
    fs::read_to_string(format!("/sys/class/net/{name}/type"))
        .is_ok_and(|kind| kind.trim().parse() == Ok(libc::ARPHRD_NONE))
}

fn is_tunnel_iface(name: &str) -> bool {
    name.starts_with("tun")
        || name.starts_with("vpn")
        || name.starts_with("mesh")
        || name.starts_with("docker")
        || name.starts_with("br-")
        || name.starts_with("veth")
        || name.starts_with("virbr")
        || is_l3_tunnel(name)
}

pub(crate) fn read_iface_ipv4_addrs() -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    let (rc, text, _) = run_probe("ip", &["-4", "-o", "addr", "show"]);
    if rc != 0 {
        return out;
    }
    for line in text.lines() {
        let cols: Vec<&str> = line.split_whitespace().collect();
        // Format: `2: wlp0s20f3    inet 192.168.1.5/24 brd ...`
        if cols.len() >= 4 && cols[2] == "inet" {
            out.entry(cols[1].to_string())
                .or_insert_with(|| cols[3].to_string());
        }
    }
    out
}

pub(crate) fn read_iface_mtu(name: &str) -> Option<u32> {
    fs::read_to_string(format!("/sys/class/net/{name}/mtu"))
        .ok()
        .and_then(|s| s.trim().parse::<u32>().ok())
}

pub(crate) fn read_iface_up(name: &str) -> bool {
    if let Ok(state) = fs::read_to_string(format!("/sys/class/net/{name}/operstate")) {
        let st = state.trim();
        if st == "up" {
            return true;
        }
        // Tunnel devices frequently report `unknown` when IFF_UP is set.
        if st == "unknown"
            && let Ok(flags) = fs::read_to_string(format!("/sys/class/net/{name}/flags"))
            && let Ok(val) = u32::from_str_radix(flags.trim().trim_start_matches("0x"), 16)
        {
            return (val & 0x1) != 0;
        }
    }
    false
}

pub(crate) fn default_physical_iface() -> Option<String> {
    fs::read_to_string("/proc/net/route")
        .ok()
        .and_then(|txt| parse_default_physical_iface(&txt))
}

pub(crate) fn ip_route_dev(ip: &str) -> Option<String> {
    which("ip")?;
    let (rc, out, _) = run_probe("ip", &["-4", "route", "get", ip]);
    if rc != 0 {
        return None;
    }
    let tokens: Vec<&str> = out.split_whitespace().collect();
    tokens
        .windows(2)
        .find(|w| w[0] == "dev")
        .map(|w| w[1].to_string())
}

pub fn parse_mosh_cmdline(pid: u32, raw_cmdline: &[u8]) -> Option<MoshSession> {
    let args: Vec<String> = raw_cmdline
        .split(|&b| b == 0)
        .filter(|s| !s.is_empty())
        .map(|s| String::from_utf8_lossy(s).into_owned())
        .collect();
    let argv0 = args.first()?;
    let bin = Path::new(argv0)
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("");
    if bin != "mosh-client" {
        return None;
    }
    let mut target_ip = None;
    let mut label = None;
    let mut idx = 1;
    while idx < args.len() {
        let tok = &args[idx];
        if tok == "-#" && idx + 1 < args.len() {
            label = Some(args[idx + 1].clone());
            idx += 2;
            continue;
        }
        if target_ip.is_none() && tok.parse::<Ipv4Addr>().is_ok() {
            target_ip = Some(tok.clone());
        }
        idx += 1;
    }
    Some(MoshSession {
        pid,
        target_ip,
        label,
    })
}

pub fn scan_mosh_clients() -> Vec<MoshSession> {
    // SAFETY: `geteuid` is always safe and has no preconditions.
    let my_uid = unsafe { libc::geteuid() };
    let Ok(entries) = fs::read_dir("/proc") else {
        return Vec::new();
    };
    let mut found = Vec::new();
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(pid) = name.to_string_lossy().parse::<u32>().ok() else {
            continue;
        };
        let path = entry.path();
        if let Ok(meta) = fs::metadata(&path)
            && meta.uid() != my_uid
        {
            continue;
        }
        if let Ok(raw) = fs::read(path.join("cmdline"))
            && let Some(sess) = parse_mosh_cmdline(pid, &raw)
        {
            found.push(sess);
        }
    }
    found.sort_by_key(|s| s.pid);
    found
}

// Preserve the supervisor probes' run_probe budget and state labels, distinct
// from the short timeout used for the interactive host gauges.
pub(crate) fn user_unit_state(unit: &str) -> (bool, String) {
    if which("systemctl").is_none() {
        return (false, "unavailable".to_string());
    }
    let (_, out, _) = run_probe("systemctl", &["--user", "is-active", unit]);
    let st = if out.is_empty() {
        "unknown".to_string()
    } else {
        out
    };
    (st == "active", st)
}

fn collect_cgroup_pids(dir: &Path, depth: usize, pids: &mut BTreeSet<u32>) {
    if depth > 8 {
        return;
    }
    let procs = dir.join("cgroup.procs");
    if let Ok(txt) = fs::read_to_string(&procs) {
        for line in txt.lines() {
            if let Ok(pid) = line.trim().parse::<u32>()
                && pid > 0
            {
                pids.insert(pid);
            }
        }
    }
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        if let Ok(ft) = entry.file_type()
            && ft.is_dir()
        {
            collect_cgroup_pids(&entry.path(), depth + 1, pids);
        }
    }
}

type ProcessInfo = (u32, Option<std::path::PathBuf>, Option<Vec<u8>>);

pub(crate) fn active_user_processes(unit: &str) -> Option<Vec<ProcessInfo>> {
    which("systemctl")?;
    let (act_rc, act_out, _) = run_capture_timeout(
        "systemctl",
        &["--user", "is-active", unit],
        Duration::from_secs(2),
    )?;
    if act_rc != 0 || act_out.trim() != "active" {
        return None;
    }

    let (show_rc, show_out, _) = run_capture_timeout(
        "systemctl",
        &[
            "--user",
            "show",
            "-p",
            "ControlGroup",
            "-p",
            "MainPID",
            unit,
        ],
        Duration::from_secs(2),
    )?;
    if show_rc != 0 {
        return None;
    }

    let mut cg_rel = String::new();
    let mut main_pid: u32 = 0;
    for line in show_out.lines() {
        if let Some(v) = line.strip_prefix("ControlGroup=") {
            cg_rel = v.trim().trim_start_matches('/').to_string();
        } else if let Some(v) = line.strip_prefix("MainPID=") {
            main_pid = v.trim().parse().unwrap_or(0);
        }
    }

    let mut pids = BTreeSet::new();
    if !cg_rel.is_empty() {
        for base in ["/sys/fs/cgroup", "/sys/fs/cgroup/systemd"] {
            let cg_dir = Path::new(base).join(&cg_rel);
            if cg_dir.is_dir() {
                collect_cgroup_pids(&cg_dir, 0, &mut pids);
            }
        }
    }
    if pids.is_empty() && main_pid > 0 {
        pids.insert(main_pid);
    }

    Some(
        pids.into_iter()
            .map(|pid| {
                let exe = fs::read_link(format!("/proc/{pid}/exe")).ok();
                let cmdline = fs::read(format!("/proc/{pid}/cmdline")).ok();
                (pid, exe, cmdline)
            })
            .collect(),
    )
}

#[cfg(test)]
mod tests {
    use std::fs;
    #[test]
    fn mesh_is_never_a_default_physical_interface() {
        let routes = "Iface Destination\nmesh0 00000000\n";
        assert!(super::is_tunnel_iface("mesh0"));
        assert_eq!(super::parse_default_physical_iface(routes), None);
        assert_eq!(
            super::parse_default_physical_iface(&format!("{routes}eth0 00000000\n")).as_deref(),
            Some("eth0")
        );
    }

    #[test]
    fn proc_start_ticks_convert_to_wall_clock_seconds() {
        let started = super::process_started_sec(std::process::id()).unwrap();
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs() as i64;
        assert!((now - 300..=now + 1).contains(&started));
    }

    #[test]
    fn collect_cgroup_pids_walks_child_cgroups_recursively() {
        let base = std::env::temp_dir().join(format!("dotfiles-cg-walk-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        let child = base.join("nested/payload");
        fs::create_dir_all(&child).unwrap();
        fs::write(base.join("cgroup.procs"), "101\n").unwrap();
        fs::write(child.join("cgroup.procs"), "202\n303\n").unwrap();

        let mut pids = std::collections::BTreeSet::new();
        super::collect_cgroup_pids(&base, 0, &mut pids);
        assert_eq!(pids, std::collections::BTreeSet::from([101, 202, 303]));

        let _ = fs::remove_dir_all(&base);
    }
}
