//! Bubblewrap supplies the mount/PID namespace. Landlock limits TCP connects
//! and, since ABI 6, abstract sockets that have no filesystem path to hide.

#[cfg(target_os = "linux")]
pub use linux::{bwrap_available, enforce_landlock_net_denylist, landlock_abi_version};

pub fn sandbox_backend_ready(require_net_block: bool) -> bool {
    bwrap_available(require_net_block) && (!require_net_block || landlock_abi_version() >= 4)
}

#[cfg(not(target_os = "linux"))]
pub fn landlock_abi_version() -> i32 {
    0
}

#[cfg(not(target_os = "linux"))]
pub fn bwrap_available(_: bool) -> bool {
    false
}

#[cfg(not(target_os = "linux"))]
pub fn enforce_landlock_net_denylist(_: &[u16], _: bool) -> anyhow::Result<()> {
    anyhow::bail!("Linux Landlock is unavailable")
}

#[cfg(target_os = "linux")]
mod linux {
    use anyhow::{Context, Result, ensure};
    use std::io;
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
    use std::os::unix::fs::MetadataExt;
    use std::process::Command;
    use std::time::Duration;

    pub fn bwrap_available(require_net_block: bool) -> bool {
        let Some(bin) = crate::infra::which("bwrap") else {
            return false;
        };
        if require_net_block && !bin.metadata().is_ok_and(|m| m.mode() & libc::S_ISUID == 0) {
            return false;
        }
        let mut probe = Command::new(bin);
        probe.args([
            "--unshare-pid",
            "--ro-bind",
            "/",
            "/",
            "--dev",
            "/dev",
            "--proc",
            "/proc",
            "--",
            "/bin/true",
        ]);
        matches!(
            crate::process::capture(&mut probe, Duration::from_secs(5)),
            Some((0, _, _))
        )
    }

    const SYS_LANDLOCK_CREATE_RULESET: libc::c_long = 444;
    const SYS_LANDLOCK_ADD_RULE: libc::c_long = 445;
    const SYS_LANDLOCK_RESTRICT_SELF: libc::c_long = 446;
    const LANDLOCK_CREATE_RULESET_VERSION: u32 = 1;
    const LANDLOCK_RULE_NET_PORT: u32 = 2;
    const CONNECT_TCP: u64 = 1 << 1;
    const SCOPE_ABSTRACT_UNIX_SOCKET: u64 = 1;

    #[repr(C)]
    struct LandlockRulesetAttrV4 {
        handled_access_fs: u64,
        handled_access_net: u64,
    }
    #[repr(C)]
    struct LandlockRulesetAttrV6 {
        handled_access_fs: u64,
        handled_access_net: u64,
        scoped: u64,
    }
    #[repr(C)]
    struct LandlockNetPortAttr {
        allowed_access: u64,
        port: u64,
    }

    pub fn landlock_abi_version() -> i32 {
        // SAFETY: the version query explicitly takes a null attribute and zero length.
        let abi = unsafe {
            libc::syscall(
                SYS_LANDLOCK_CREATE_RULESET,
                std::ptr::null::<libc::c_void>(),
                0usize,
                LANDLOCK_CREATE_RULESET_VERSION,
            )
        };
        abi.max(0) as i32
    }

    fn create_ruleset(net: u64, scoped: bool) -> Result<OwnedFd> {
        let attr = LandlockRulesetAttrV6 {
            handled_access_fs: 0,
            handled_access_net: net,
            scoped: if scoped {
                SCOPE_ABSTRACT_UNIX_SOCKET
            } else {
                0
            },
        };
        // The first two u64s are the complete ABI 4 layout. Older kernels must
        // not receive the scope field even when it is zero.
        let size = if scoped {
            size_of::<LandlockRulesetAttrV6>()
        } else {
            size_of::<LandlockRulesetAttrV4>()
        };
        // SAFETY: attr is repr(C), initialized and live for the requested prefix.
        let fd = unsafe { libc::syscall(SYS_LANDLOCK_CREATE_RULESET, &raw const attr, size, 0u32) };
        if fd < 0 {
            return Err(io::Error::last_os_error()).context("landlock_create_ruleset(net) failed");
        }
        // SAFETY: successful creation transfers ownership of a new descriptor.
        Ok(unsafe { OwnedFd::from_raw_fd(fd as i32) })
    }

    pub fn enforce_landlock_net_denylist(
        blocked_ports: &[u16],
        scope_abstract_unix: bool,
    ) -> Result<()> {
        let abi = landlock_abi_version();
        ensure!(
            blocked_ports.is_empty() || abi >= 4,
            "Linux Landlock ABI v4+ is required to block TCP ports {blocked_ports:?} (kernel reports ABI v{abi})"
        );
        let scoped = scope_abstract_unix && abi >= 6;
        if blocked_ports.is_empty() && !scoped {
            return Ok(());
        }
        let net = if blocked_ports.is_empty() {
            0
        } else {
            CONNECT_TCP
        };
        let ruleset = create_ruleset(net, scoped)?;
        let fd = ruleset.as_raw_fd();
        if net != 0 {
            // Landlock only grants access. Allow every other port, including
            // ephemeral ones used by distributed training and test servers.
            let mut blocked = vec![false; 65536];
            for &port in blocked_ports {
                blocked[port as usize] = true;
            }
            for port in 1..=u16::MAX {
                if blocked[port as usize] {
                    continue;
                }
                let rule = LandlockNetPortAttr {
                    allowed_access: CONNECT_TCP,
                    port: port.into(),
                };
                // SAFETY: the kernel copies this initialized repr(C) port rule during the call.
                if unsafe {
                    libc::syscall(
                        SYS_LANDLOCK_ADD_RULE,
                        fd,
                        LANDLOCK_RULE_NET_PORT,
                        &raw const rule,
                        0u32,
                    )
                } < 0
                {
                    return Err(io::Error::last_os_error())
                        .with_context(|| format!("landlock_add_rule(net port {port}) failed"));
                }
            }
        }
        // SAFETY: scalar-only calls on this thread; ruleset owns fd through both calls.
        if unsafe { libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) } != 0 {
            return Err(io::Error::last_os_error()).context("prctl(PR_SET_NO_NEW_PRIVS) failed");
        }
        if unsafe { libc::syscall(SYS_LANDLOCK_RESTRICT_SELF, fd, 0u32) } != 0 {
            return Err(io::Error::last_os_error()).context("landlock_restrict_self(net) failed");
        }
        Ok(())
    }

    #[test]
    fn tcp_rules_are_enforced_even_without_user_namespaces() {
        use std::net::{TcpListener, TcpStream};

        if landlock_abi_version() < 4 {
            assert!(enforce_landlock_net_denylist(&[23001, 23004], false).is_err());
            return;
        }
        // Restrictions are irreversible and per-thread. Never apply them on
        // a test-runner thread, which may execute other tests afterwards.
        std::thread::spawn(|| {
            let blocked = TcpListener::bind(("127.0.0.1", 0)).unwrap();
            let allowed = TcpListener::bind(("127.0.0.1", 0)).unwrap();
            let addr = blocked.local_addr().unwrap();
            let mut ports = crate::jail::policy::default_policy().jail.blocked_tcp_ports;
            ports.push(addr.port());
            enforce_landlock_net_denylist(&ports, true).unwrap();
            let mesh = TcpStream::connect(("127.0.0.1", 23004)).unwrap_err();
            assert_eq!(mesh.raw_os_error(), Some(libc::EACCES));
            let error = TcpStream::connect(addr).unwrap_err();
            assert_eq!(error.raw_os_error(), Some(libc::EACCES));
            TcpStream::connect(allowed.local_addr().unwrap()).unwrap();
        })
        .join()
        .unwrap();
    }
}
