# Self-Hosted EasyTier Relay Mesh

Updated on 2026-12-29. Status: **Approved design**. Baseline: `dotfiles v0.24.0` (M7.1–M7.2 complete; see [refactor-roadmap.md](../refactor-roadmap.md)).

**Goal:** Replace the institutional-VPN-dependent WireGuard mesh (`wg0` + hub `sing-box`) with an always-on, end-to-end encrypted EasyTier L3 overlay mesh anchored on a low-latency, zero-secret public blind relay VPS and a solo campus anchor host—removing institutional VPN congestion and surprise MFA prompts from daily off-campus workflows while keeping the institutional SSL VPN intact as an independent on-demand rescue and campus-IP fallback.

---

## 1. Context, Constraints, and Non-Goals

Off-campus access to campus compute nodes currently relies on an institutional SSL VPN (`vpn@<id>.service`) as the sole underlay for the `100.64.0.0/24` WireGuard mesh (`wg0`). That coupling causes MFA interruptions, ESP-to-TLS degradation, CGNAT stalls, double encapsulation, and peak-hour gateway congestion.

### Hard architectural constraints

- **Zero-secret `public` blind relay boundary:** The public relay VPS sits in the `public` trust zone (`trust = "public"`, no `dotfiles-private`, no Age keys). It must never hold the mesh `network_secret`, SSH private keys, or internal fleet credentials, and cannot decrypt E2EE overlay payloads (it only sees peer public IPs, the whitelisted random `network_name`, and traffic timing/volume).
- **No shared-host credential exposure:** Multi-tenant `shared` compute hosts (where third-party root exists) must not join the EasyTier mesh or hold its shared network secret. Reach them strictly through explicit `/32` proxy mappings advertised by the solo `personal` anchor host (shared hosts observe the anchor's campus source IP via SNAT, preserving existing campus-VPN reachability without exposing mesh secrets).
- **Orthogonal routing & decoupled campus probe (zero conflict with retained Campus VPN):** Mesh routes must never shadow physical campus subnets, and physical campus LAN detection (`app/src/vpn.rs` `is_directly_on_campus()`) must probe an explicit physical campus endpoint rather than a Mesh-overridden SSH alias. Users must be able to turn on the campus SSL VPN explicitly at any time alongside an active mesh.
- **Always-on, zero-ceremony UX:** Once configured, the mesh connects automatically on boot and laptop wake without manual toggling, default-route hijacking, DNS mutation, or mobile OS VPN slot contention.
- **Single source of truth (SSOT):** Maintain fleet mesh identity, peer IPs, and mapped `/32` proxies in **one** encrypted manifest under `dotfiles-private/personal/` rather than duplicating IPs across per-host encrypted configs and `hosts.toml`.
- **Full L3 + UDP and systemd 249 compatibility:** Preserve `mosh` (UDP `60000+`), bidirectional `ssh` / `kitten ssh` / `herdr`, non-multiplexed bulk `rsync`, and `waypipe` across roaming networks. All public systemd units must pass [check_repo_invariants.py](../../tests/check_repo_invariants.py) systemd 249 checks and fail open when unconfigured.

### Explicit non-goals

- Not retiring the campus SSL VPN (`vpn@<id>.service` stays 100% intact for emergency rescue and full campus source-IP web access).
- Not a global L3 Exit Node (`0.0.0.0/0`) or mesh-bound web proxy (avoids routing fights with local proxies).
- Not retaining `wg0` / [app/src/wg.rs](../../app/src/wg.rs) after cutover; `wg0` and its hub `sing-box` configuration are retired cleanly via M3 proof-based handoff once the EasyTier mesh soaks stably.
- Not coupling mesh rollout to declarative VPS host hardening (tracked separately as the future *Disposable public edge / VPS baseline* in [refactor-roadmap.md](../refactor-roadmap.md#planned-features)) or to [remote-visual-workflow.md](remote-visual-workflow.md).
- Not adding a multi-host SSH key-scraping `bootstrap` wizard (provide a pure offline `dotfiles network mesh init` template generator instead).

---

## 2. Four-Zone Ownership Boundary

Every binary, configuration file, service unit, and secret has one owner aligned with [refactor-roadmap.md](../refactor-roadmap.md):

| Layer | Location | Owns | Must never contain |
| --- | --- | --- | --- |
| **1. Public `dotfiles`** | `~/.local/share/chezmoi` | Generic [downloads.toml](../../.chezmoidata/downloads.toml) `easytier` entry, orthogonal `mesh` bundle in [tools.toml](../../.chezmoidata/tools.toml), `system/mesh/` template unit + NetworkManager unmanaged rule + fail-closed launcher + polkit rule, [policy.toml](../../.chezmoidata/policy.toml) masks, `/run/dbus` isolation & Landlock port block (`23004`), `dotfiles network mesh` CLI/TUI/topology/doctor, deterministic runtime config & SSH drop-in compiler, [underlay.rs](../../app/src/underlay.rs) guard, and Phase 3 `wg` retirement. | Personal host names, IPs, domains, relay ports, network names/secrets, or encrypted files. |
| **2. Private overlay (`personal/` tier)** | `~/.local/share/dotfiles-private/` | `data/hosts.toml` host declarations (`mesh` in `extra_bundles`, public relay `edge` host entry), `data/network.toml` (`[network]` order, mesh relays/proxies, tunnels and required Herdr peers; `[vpns.*]` clients and `campus_probe_endpoint`), **one** `personal.key`-encrypted `~/.local/share/dotfiles/personal/mesh/manifest.toml` (`0600`), private `system/hosts/<host>/` `sshd`/`ssh.socket` `100.64.10.x` listener bindings, and host-only relay ops/recovery runbooks under `~/.local/share/dotfiles/personal/`. | Never placed in `shared/` or public `dotfiles`; no `exact_`/`remove_`/`modify_`/scripts/symlinks (enforced by [overlay.py](../../app/runtime/reconcile/overlay.py)). |
| **3. Public relay VPS (`trust = "public"`)** | External infra / future `edge` baseline | Runs `profile = "minimal"` (no `dotfiles-private`, no Age keys); optionally consumes generic `easytier` via `local.toml` (`extra_downloads = ["easytier"]`). Host hardening (`fail2ban`, `ufw`, key-only `sshd`, BBR, `journald` budget) and zero-privilege `easytier-relay.service` (`DynamicUser=yes`) live outside public `dotfiles` until the future public `edge` baseline lands. | Private keys, Age identities, `dotfiles-private`, fleet topology, or the mesh `network_secret`. |
| **4. Shared compute hosts (`trust = "shared"`)** | Unmodified campus hosts | Standard `server` + `shared/` overlay only; zero mesh daemon and zero mesh secrets. Reached through explicit `/32` mapped virtual IPs (`100.64.11.0/24`) proxied by the `personal` anchor host. | `personal/` keys, mesh `manifest.toml`, or mesh credentials. |

---

## 3. Target Architecture and Resilience Hierarchy

The mesh connects only `trust = "personal"` (`manageSystem = true`) hosts over `100.64.10.0/24` and maps proxied `shared` cluster hosts into the orthogonal virtual block `100.64.11.0/24`, preferring direct LAN/P2P paths and falling back automatically to the nearby zero-knowledge public relay VPS:

```text
  Public Relay VPS (trust = public, zero secrets, DynamicUser=yes, empty capabilities)
   └─ easytier-core (--no-tun, unrelated local identity)
        • listeners: tcp + udp on one custom high port (>1024, no 80/443, no domain)
        • [flags] private_mode = false, relay_all_peer_rpc = false
        • [flags] relay_network_whitelist = "<>=128-bit random network_name>"
        • ZERO network_secret, ZERO L3 decryption, ZERO fleet credentials
            ▲                                            ▲
            │ low-RTT regional E2EE relay                │ outbound keepalive
            │                                            │
  ┌─────────┴──────────────────────┐          ┌──────────┴─────────────────────┐
  │ Portable Host (trust=personal) │◄══P2P═══►│ Anchor Host (trust=personal)   │
  │ 100.64.10.3/24 · TUN mesh0     │ (LAN /   │ 100.64.10.2/24 · TUN mesh0     │
  │ dotfiles-mesh@<user>.service   │  UDP)    │ • proxy_network (mapped_cidr): │
  │ 127.0.0.1:23004 (RPC, jailed)  │          │     ├─ <node-a>/32 -> 100.64.11.1/32
  └────────────────────────────────┘          │     └─ <node-b>/32 -> 100.64.11.2/32
                                              │ • out-of-band: Alma relay      │
                                              │ • fallback: ssh-tunnel@<hub>   │
                                              └────────────────────────────────┘
```

### Multi-path resilience and fail-fast fallback contract

| Priority | Path | Scope & trigger | Purpose |
| :---: | --- | --- | --- |
| **Primary** | EasyTier Mesh (`mesh-direct` P2P/LAN → `mesh-relay` regional VPS) | **Always-on** by default when `mesh` bundle + `manifest.toml` are present (`10-dotfiles-mesh.conf`) | Day-to-day off-campus and on-campus SSH, Mosh, Herdr, Waypipe, bulk `rsync`, and fast-path access to anchor preview ports. |
| **Rescue 1** | Outbound Alma Relay (`alma-server.service`) | Always-on outbound control plane on anchor host | Zero-VPN out-of-band Herdr terminal & agent access to the anchor host when all inbound paths are unavailable. |
| **Rescue 2** | Campus SSL VPN (`vpn@<id>.service`) | **Explicit** (`dotfiles network vpn on`) while `mesh` is enabled; auto-trigger restored when `mesh` is turned `off` | Independent rescue path during anchor host maintenance/reboots and on-demand full campus source-IP access—with zero surprise MFA popups and zero route collision with `100.64.10.0/24` or `100.64.11.0/24`. |
| **Rescue 3** | Reverse SSH tunnel (`ssh-tunnel@<target>`) + optional `cloudflared` SSH | Independent background unit on anchor host (+ optional `<anchor>-cf` when [remote-visual-workflow.md](remote-visual-workflow.md) lands) | Campus-internal jump path (`<anchor>-<hub>` over Rescue 2) and optional HTTPS/QUIC escape hatch. |

---

## 4. Data-Plane, Privilege, Security, and `dotfiles` Contract

### 4.1 Orthogonal Subnets, Single Manifest SSOT, and Relay Hardening

- **Disjoint RFC 6598 address blocks & decoupled campus probe:**
  - `100.64.10.0/24`: assigned permanently to `personal` mesh peers (`mesh0`), avoiding overlap with legacy `wg0` (`100.64.0.0/24`) during parallel Phase 1–2 soak.
  - `100.64.11.0/24`: assigned to `shared` compute hosts via EasyTier `[[proxy_network]]` `mapped_cidr` (`cidr = "<campus-ip>/32"`, `mapped_cidr = "100.64.11.x/32"`, `allow = ["tcp", "udp", "icmp"]`). ICMP forwarding covers only IPv4 Echo Request and Echo Reply (types 8/0), not arbitrary ICMP errors or traceroute. The mapped route was verified on EasyTier `v2.7.2` to propagate only the mapped `/32` (`100.64.11.x`), leaking zero physical campus CIDRs into portable peers; shared hosts see the anchor's campus IP as SNAT source IP.
  - Decouple `app/src/vpn.rs` `is_directly_on_campus()` and legacy `wg` underlay resolution from Mesh-overridden SSH aliases: configure an explicit physical `campus_probe_endpoint` (or dedicated non-overridden `*-campus` alias) in private `data/network.toml`, and update `route_uses_physical_lan()` to check routing regardless of VPN active state while excluding `mesh*` interfaces.
- **Single fleet manifest (`~/.local/share/dotfiles/personal/mesh/manifest.toml`):**
  - Stored once in `dotfiles-private/personal/` (`0600`, `personal.key`-encrypted; `schema_version = 1`) and deployed identically to `personal` hosts under the existing M6/M7 `~/.local/share/dotfiles/personal/` physical isolation root (already forbidden to `shared/` in [overlay.py](../../app/runtime/reconcile/overlay.py) and masked from `agent-jail` in [policy.toml](../../.chezmoidata/policy.toml)): declares `relay_peers`, `[identity]` (`network_name` ≥128-bit hex, `network_secret` ≥256-bit hex), and `[nodes.<host>]` (`ipv4`, optional `ssh_port`, and optional `proxies` table mapping `<alias>` to `{ cidr, mapped }`).
  - `dotfiles` compiles `manifest.toml` + the active host name deterministically into the local EasyTier runtime config and `~/.ssh/config.d/10-dotfiles-mesh.conf`. TUI topology uses only `data/network.toml`, effective host capabilities, and live observations. Keep a concise key-rotation runbook under `~/.local/share/dotfiles/personal/` in case a portable device is lost.
  - `dotfiles network mesh init` generates a starter `manifest.toml` and matching zero-secret VPS `relay.toml` locally using `/dev/urandom` (never overwriting existing files or printing `network_secret` to stdout; zero remote SSH mutations), and guides the user to encrypt it with `dotfiles overlay add --tier personal ~/.local/share/dotfiles/personal/mesh/manifest.toml`.
- **Upgradable EasyTier packaging & empirically verified `v2.7.2` transport/RPC invariants:**
  - Declare `[downloads.easytier]` without a hardcoded `tag` (matching `alma-server` and `kitty` so `dotfiles upgrade easytier` / `dotfiles upgrade @mesh` works interactively with `downloads.lock.json` SHA256 tracking; baseline verified on `v2.7.2`).
  - Runtime client config enforces `dev_name = "mesh0"`, `encryption_algorithm = "aes-gcm"`, `private_mode = true` (verified compatible with a foreign `private_mode = false` blind relay on `v2.7.2`), `latency_first = true`, `bind_device = false` (so OS routing sends split-tunnel campus VPN relays over `vpn0` without `SO_BINDTODEVICE` locking sockets to the physical default interface; safe because subnet proxies use disjoint `mapped_cidr`), ephemeral UDP and TCP P2P listeners, KCP proxying with UDP FEC, and `enable_quic_proxy = false` by default (MTU defaults to `1360` with encryption; tune only if soak reveals fragmentation).
  - **CLI-enforced RPC loopback binding (`v2.7.2` critical invariant):** `easytier-core v2.7.2` ignores `rpc_portal` and `rpc_portal_whitelist` keys in TOML and falls back to `0.0.0.0:15888`, while `easytier-cli -o json node` returns plaintext `network_secret`. Both client and relay launchers **must** pass `-r 127.0.0.1:<port> --rpc-portal-whitelist 127.0.0.1/32` on the command line (verified to bind strictly `127.0.0.1%lo:<port>`).
  - Public relay VPS runs `--no-tun` under systemd `DynamicUser=yes` with `LoadCredential=relay.toml:/etc/easytier/relay.toml` (`CapabilityBoundingSet=`, `ProtectSystem=strict`, `ProtectHome=yes`, `PrivateDevices=yes`, `RestrictAddressFamilies=AF_INET AF_INET6 AF_NETLINK AF_UNIX`, `MemoryMax=128M`) on one custom high TCP+UDP port (`>1024`) with an unrelated dummy local identity, `[flags] private_mode = false`, `relay_all_peer_rpc = false`, `enable_relay_foreign_network_kcp = true`, and `relay_network_whitelist = "<real-network-name>"` (verified on `v2.7.2` to drop non-whitelisted handshakes immediately).

### 4.6 Concrete Schemas and Reference Templates (Implementation Handover)

1. **Encrypted fleet manifest (`~/.local/share/dotfiles/personal/mesh/manifest.toml`, `0600` in `dotfiles-private/personal/`):**
   ```toml
   schema_version = 1
   # Add a TCP relay peer only if UDP is blocked.
   relay_peers = ["udp://<relay-public-ip>:<high-port>"]

   [identity]
   network_name = "<32-hex-chars-128-bit>"
   network_secret = "<64-hex-chars-256-bit>"

   [nodes.<anchor-host>]
   ipv4 = "100.64.10.2/24"
   [nodes.<anchor-host>.proxies]
   <cluster-a> = { cidr = "<campus-ip-a>/32", mapped = "100.64.11.1/32" }
   <cluster-b> = { cidr = "<campus-ip-b>/32", mapped = "100.64.11.2/32" }

   [nodes.<portable-host>]
   ipv4 = "100.64.10.3/24"
   ```

2. **Compiled local EasyTier config (rendered by `dotfiles-mesh-run` for `<active-host>`, invoked with `-r 127.0.0.1:23004 --rpc-portal-whitelist 127.0.0.1/32`):**
   ```toml
   instance_name = "dotfiles-mesh"
   hostname = "<active-host>"
   ipv4 = "100.64.10.2/24"
   dhcp = false
   listeners = ["udp://0.0.0.0:0", "tcp://0.0.0.0:0"]

   [network_identity]
   network_name = "<from-manifest>"
   network_secret = "<from-manifest>"

   [[peer]]
   uri = "udp://<relay-public-ip>:<high-port>"

   # Emitted only for nodes declaring `proxies`:
   [[proxy_network]]
   cidr = "<campus-ip-a>/32"
   mapped_cidr = "100.64.11.1/32"
   allow = ["tcp", "udp", "icmp"]

   [flags]
   dev_name = "mesh0"
   encryption_algorithm = "aes-gcm"
   private_mode = true
   latency_first = true
   bind_device = false
   enable_kcp_proxy = true
   enable_udp_fec = true
   enable_udp_fec_kcp = true
   enable_quic_proxy = false
   no_tun = false
   ```

3. **Zero-secret public blind relay (`/etc/easytier/relay.toml` `0600 root:root` + `/etc/systemd/system/easytier-relay.service`):**
   ```toml
   # /etc/easytier/relay.toml (ZERO private Mesh network_secret)
   instance_name = "edge-relay"
   hostname = "<relay-host>"
   dhcp = false
   listeners = ["tcp://0.0.0.0:<high-port>", "udp://0.0.0.0:<high-port>"]

   [network_identity]
   network_name = "relay-local-<random-hex>"
   network_secret = "<unrelated-local-random-hex>"

   [flags]
   no_tun = true
   private_mode = false
   relay_all_peer_rpc = false
   enable_relay_foreign_network_kcp = true
   relay_network_whitelist = "<real-32-hex-network-name>"
   ```
   ```ini
   # /etc/systemd/system/easytier-relay.service
   [Unit]
   Description=Zero-secret EasyTier blind relay
   After=network-online.target
   Wants=network-online.target

   [Service]
   Type=simple
   DynamicUser=yes
   LoadCredential=relay.toml:/etc/easytier/relay.toml
   ExecStart=/usr/local/bin/easytier-core -c ${CREDENTIALS_DIRECTORY}/relay.toml -r 127.0.0.1:15888 --rpc-portal-whitelist 127.0.0.1/32
   Restart=always
   RestartSec=3s
   NoNewPrivileges=yes
   CapabilityBoundingSet=
   AmbientCapabilities=
   ProtectSystem=strict
   ProtectHome=yes
   PrivateTmp=yes
   PrivateDevices=yes
   ProtectKernelTunables=yes
   ProtectKernelModules=yes
   ProtectControlGroups=yes
   RestrictSUIDSGID=yes
   RestrictNamespaces=yes
   RestrictAddressFamilies=AF_INET AF_INET6 AF_NETLINK AF_UNIX
   LockPersonality=yes
   SystemCallArchitectures=native
   MemoryMax=128M

   [Install]
   WantedBy=multi-user.target
   ```

### 4.2 Packaging (`downloads.toml`) and Capability Bundle (`tools.toml`)

- **Fetch catalog ([downloads.toml](../../.chezmoidata/downloads.toml)):**
  - Add `[downloads.easytier]` with `tags = { roles = ["vpn", "remote-access"] }` (automatically categorized under `System → Networking` in [collections.toml](../../.chezmoidata/collections.toml)), `github = "EasyTier/EasyTier"`, `asset = { linux-amd64 = "easytier-linux-x86_64-*.zip", linux-arm64 = "easytier-linux-aarch64-*.zip" }`, `strip = 1`, and `verify = ["easytier-core", "easytier-cli"]` (kept off user `$PATH`; unpinned so `dotfiles upgrade easytier` / `@mesh` upgrades interactively while `downloads.lock.json` tracks SHA256).
- **Orthogonal capability bundle ([tools.toml](../../.chezmoidata/tools.toml)):**
  - Add `[bundles.mesh]` selecting `downloads = ["easytier"]` and the `system/mesh/` root (`reconcile.json.tmpl` automatically compiles the `@mesh` upgrade group from `[bundles.mesh]`; forbid `local.toml` exclusion of `easytier` when `mesh` is active in [.chezmoitemplates/software-selection](../../.chezmoitemplates/software-selection)).
  - Enforce in [app/src/model.rs](../../app/src/model.rs), [app/runtime/reconcile/common.py](../../app/runtime/reconcile/common.py), and [.chezmoitemplates/effective-host](../../.chezmoitemplates/effective-host) that `bundles.mesh` is valid **only** on concrete hosts with `trust = "personal"` and `manageSystem = true` (disallowed on public profiles; forbid legacy host boolean `mesh` in `$forbiddenCommon` / `HostSpec`, matching `alma`).
  - Fix public `system/` root selection in [app/runtime/reconcile/system.py](../../app/runtime/reconcile/system.py) (and [app/src/doctor.rs](../../app/src/doctor.rs) / `reconcile.json.tmpl`) so public `system/` selects strictly by `bundles` (never `sys_root / target`), eliminating host-name / bundle-name collisions.
  - **Single intent source, zero `HostSpec` boolean bloat:** no `mesh` or `meshAlwaysOn` host schema field. `~/.local/state/dotfiles/mesh/enabled` is the sole user intent source (absent = `auto` / enabled when `bundles.mesh` + `manifest.toml` are present; explicit `on`/`off` written by CLI/TUI). Systemd state, `mesh0`, RPC, and `10-dotfiles-mesh.conf` are derived projections/observations.

### 4.3 Client Privilege, Systemd 249 Unit, NetworkManager, and Polkit Control

Running kernel `mesh0` requires `CAP_NET_ADMIN` without running as `root`, placing `setcap` bits on `$HOME` binaries, or executing user-writable binaries with elevated capabilities:

- **Root-owned daemon binary (`/usr/local/libexec/dotfiles/easytier-core`, `0755 root:root`):**
  - During authorized `system` reconcile, when `mesh` is selected and `~/.local/opt/dotfiles/easytier/current/easytier-core` exists, stage the verified binary in the destination directory and atomically replace `/usr/local/libexec/dotfiles/easytier-core` (tracked in `/var/lib/dotfiles/managed-system-files`, already permitted under `/usr/local/libexec/` in [system.toml](../../.chezmoidata/system.toml), and recognized by [app/src/doctor.rs](../../app/src/doctor.rs)). Because `system` runs ahead of `toolchain` (`dotfiles-fetch`), if Fetch has not populated `easytier-core` yet on first sync, `system` installs the remaining static `system/mesh/` files and returns `deferred` (`Pending`, retry hint `Run dotfiles sync`) rather than failing. Likewise, `dotfiles upgrade easytier` stays rootless (only updating `~/.local/opt/dotfiles/easytier/current/` without disrupting an active mesh); `dotfiles doctor` reports the pending system binary sync until the operator runs `dotfiles sync` + `dotfiles network mesh restart`. `easytier-cli` remains user-space under `~/.local/opt/dotfiles/easytier/current/`.
- **Templated system service (`system/mesh/etc/systemd/system/dotfiles-mesh@.service`):**
  - Runs as `User=%i` with `CapabilityBoundingSet=CAP_NET_ADMIN CAP_NET_RAW`, `AmbientCapabilities=CAP_NET_ADMIN CAP_NET_RAW`, `NoNewPrivileges=yes`, `ProtectSystem=strict`, `ProtectHome=read-only`, `PrivateTmp=yes`, `ProtectKernelTunables=yes`, `ProtectKernelModules=yes`, `ProtectControlGroups=yes`, `RestrictSUIDSGID=yes`, `RestrictAddressFamilies=AF_INET AF_INET6 AF_NETLINK AF_UNIX`, `RestrictNamespaces=yes`, `LockPersonality=yes`, `SystemCallArchitectures=native`, and `MemoryMax=256M` (100% systemd 249 compatible; never uses `%h`).
  - **ICMP privilege boundary:** The launcher starts with `CAP_NET_RAW`. Only a node with local proxy mappings (the anchor) retains it in EasyTier. The address-family allowlist excludes `AF_PACKET`, but does **not** restrict raw IPv4 sockets to `mesh0`. The anchor's ICMP socket has host-wide IPv4 ICMP receive visibility, including unrelated traffic. Echo-only forwarding is application behavior, not a kernel filter.
  - With absent or empty local `proxies`, the launcher calls `prctl(PR_CAP_AMBIENT, PR_CAP_AMBIENT_LOWER, CAP_NET_RAW, 0, 0)` and `capset()` (Linux v3) to remove `CAP_NET_RAW` from ambient, effective, permitted and inheritable sets before `execv`. It verifies all four via `/proc/self/status` and refuses to start if the drop cannot be confirmed. `CAP_NET_ADMIN` remains for the TUN interface.
  - **Upgrade:** Run `dotfiles sync` to install the unit and launcher, then explicitly run `dotfiles network mesh restart` on the anchor from a safe connection. Sync alone does not give a running instance the new capability or regenerate its proxy configuration.
  - `ConditionFileIsExecutable` skips startup before the binary is installed. The launcher exits cleanly on deselection and returns `EX_CONFIG` (78) for unsafe or invalid configuration. `RestartPreventExitStatus=78` prevents a restart loop.
- **NetworkManager isolation (`system/mesh/etc/NetworkManager/conf.d/90-dotfiles-mesh-unmanaged.conf`):**
  - Uses a `[device-dotfiles-mesh]` `match-device=interface-name:mesh0` + `managed=0` section (rather than overwriting global `[keyfile] unmanaged-devices`) so NetworkManager never interferes with `mesh0` across Wi-Fi roaming and suspend/resume without clobbering other unmanaged rules.
- **Fail-closed launcher (`system/mesh/usr/local/libexec/dotfiles-mesh-run`):**
  - Only a personal host with system management and mesh selected in `reconcile.json` can start. If present, `context.json` must agree on the host. Node addresses must be unique with prefixes /16 through /30. Each mapped /32 must differ from its physical /32, be unique across the fleet and fall outside all node subnets.
  - Resolves target home via `getpwuid(getuid())`, checks `~/.local/state/dotfiles/mesh/enabled` (exiting cleanly without starting when explicitly `off`), opens `~/.local/share/dotfiles/personal/mesh/manifest.toml` fd-safely (`O_NOFOLLOW`, `0600` owned by `%i`, verifying `0700`/non-group-writable parent dirs), validates `schema_version = 1` and strict fields (no unknown keys, no default-route injection), renders the compiled `0600` TOML under `PrivateTmp=yes`, and `exec`s `/usr/local/libexec/dotfiles/easytier-core -c <tmp-toml> -r 127.0.0.1:23004 --rpc-portal-whitelist 127.0.0.1/32` (never placing `network_secret` in `argv` or env).
- **Scoped Polkit control (`system/mesh/usr/share/polkit-1/rules.d/60-dotfiles-mesh.rules`) & full `@.service` lifecycle:**
  - `system` reconcile owns installing the unit, verifying persistent enablement of `dotfiles-mesh@<user>.service` on every sync, and ordered teardown (`stop → verify exit → disable persistent and runtime links → verify removal → remove unit & polkit → daemon-reload`) before pruning—never leaving orphaned privileged instances.
  - Polkit authorizes **only** `org.freedesktop.systemd1.manage-units` (`start`, `stop`, `restart` — **not** `manage-unit-files`) for `dotfiles-mesh@<subject.user>.service` for users in `sudo` or `wheel` (without requiring desktop-only `subject.active`, so SSH/Herdr sessions work seamlessly while `agent-jail` remains isolated by hidden `/run/dbus`).
  - JavaScript `.rules` target modern Polkit (Ubuntu 24.04+, Debian 12+, Arch and Fedora). On Ubuntu 22.04 with polkit 0.105, use `sudo` for service control instead.
- **Private `sshd` / `ssh.socket` listener update (safe filename & staging rule):**
  - On `personal` hosts restricting `sshd` in `dotfiles-private/system/hosts/<host>/`, keep the existing managed filenames (`10-dotfiles-loopback.conf` / `zz-dotfiles-loopback.conf`, avoiding accidental `sshd_retire` in `system.py`), append `100.64.10.x` alongside `127.0.0.1` **only after `mesh0` is verified up** (and include `FreeBind=yes` on `ssh.socket` so boot-time binds never fail before `mesh0` arrives). Retiring legacy `100.64.0.x` listeners waits for Phase 3.

### 4.4 Loopback Port Registry and `agent-jail` Isolation (Fail-Closed)

All local control ports bind to `127.0.0.1`. Both `agent-jail` and `alma-server-sandbox` enforce the Landlock TCP block on `23004` (Linux ABI v4+, `policy.jail.blocked_tcp_ports`). The Alma sandbox applies the block through the Rust exec helper before executing Bubblewrap for filesystem and `/run` isolation, including system D-Bus.

| Port | Service | Status | `agent-jail` access |
| ---: | --- | --- | --- |
| `23001` | `alma-server` | Existing | Blocked (Landlock) |
| `23002` | `FileBrowser Quantum` | Planned ([remote-visual-workflow.md](remote-visual-workflow.md)) | Blocked (Landlock) |
| `23003` | `<stage-tool>` | Planned ([remote-visual-workflow.md](remote-visual-workflow.md)) | Blocked (Landlock) |
| `23004` | `easytier-core` RPC portal | Planned (this design) | Blocked (Landlock) + `rpc_portal_whitelist = ["127.0.0.1/32"]` |

- **Secret masking & repo guards:**
  - Reuse `.local/share/dotfiles/personal` (already in `policy.secrets.masked_dirs` and `overlay.py`'s `shared/` forbidden zone) for `manifest.toml` (`~/.local/share/dotfiles/personal/mesh/manifest.toml`), and additionally mask `.config/dotfiles/mesh` and `.local/share/dotfiles/mesh` in [.chezmoidata/policy.toml](../../.chezmoidata/policy.toml), `default_policy()` in [app/src/jail/policy.rs](../../app/src/jail/policy.rs), and `DEFAULT_POLICY` in [app/runtime/alma-server-sandbox](../../app/runtime/alma-server-sandbox) as defense-in-depth; guard `.config/dotfiles/mesh`, `.local/share/dotfiles/mesh`, `.local/share/dotfiles/personal/mesh`, and `.local/state/dotfiles/mesh` against public tracking in [check_repo_invariants.py](../../tests/check_repo_invariants.py).
- **System D-Bus isolation (mandatory union):**
  - Add `/run/dbus` to `policy.jail.hide_system_dirs` in [.chezmoidata/policy.toml](../../.chezmoidata/policy.toml) (and fallback defaults) **and** make `jail.hide_system_dirs` a mandatory union with `default_policy()` in [app/src/jail/policy.rs](../../app/src/jail/policy.rs) (matching `masked_dirs` and `blocked_tcp_ports`) so older or partial policy files cannot drop `/run/dbus` isolation and expose polkit-authorized systemd/NM sockets to jailed agents.

### 4.5 SSH Drop-In, `underlay.rs`, Reconcile, and CLI/TUI Surface

- **SSH drop-in (`~/.ssh/config.d/10-dotfiles-mesh.conf`):**
  - Written atomically (`0600`) when `mesh` is enabled (and refreshed via `refresh-ssh`); removed immediately on `dotfiles network mesh off`, instantaneously restoring pre-existing `vpn@<id>` on-demand behavior.
  - Routes personal mesh peers (`<peer>`, `<peer>-mesh`, `<peer>-bulk`) to `100.64.10.x` and mapped shared cluster proxies (`<cluster>`, `<cluster>-mesh`, `<cluster>-bulk`) to `100.64.11.x` (`ProxyJump none`, `HostKeyAlias <alias>`, `ConnectTimeout 4`, dedicated Mesh `ControlPath` namespace to avoid reusing stale campus mux sockets, plus `ControlMaster no` / `ControlPath none` on `*-bulk`). Never overrides explicit `<host>-campus` rescue aliases.
  - For `moshPixi` hosts, the Mosh wrapper and Kitty SSH configuration select the Pixi environment for `<host>`, `<host>-mesh` and `<host>-campus`. Mosh session labels for all three map to the same peer.
  - Short-circuits campus `vpn ensure` whenever `10-dotfiles-mesh.conf` is present (both in `~/.ssh/config` `Match ... exec "test ! -f $HOME/.ssh/config.d/10-dotfiles-mesh.conf && ..."` and inside `vpn::ensure` / [underlay.rs](../../app/src/underlay.rs)), guaranteeing **fail-fast SSH with zero surprise MFA popups** while Mesh is on.
- **Module boundary invariant:** `app/src/mesh.rs` never imports `crate::vpn` or `crate::doctor` (enforced by `check_rust_module_boundaries` in [check_repo_invariants.py](../../tests/check_repo_invariants.py)).
- **CLI ([app/src/cli/network.rs](../../app/src/cli/network.rs)):**
  - `dotfiles network mesh` (`status [--json]`, `init`, `on`, `off`, `toggle`, `restart`, `logs [-n N]`, `refresh-ssh`). `toggle` flips the persisted intent file (not interface presence); `restart` does not flip `off` to `on`.
- **Passive TUI card and 3-tier topology ([app/src/tui/adapters.rs](../../app/src/tui/adapters.rs), [app/src/tui/topology.rs](../../app/src/tui/topology.rs), [app/src/network.rs](../../app/src/network.rs)):**
  - Zero-side-effect probe (`<200 ms` total budget) reading local `systemctl is-active` + `easytier-cli -p 127.0.0.1:23004 -o json peer` / `route` / `node`; recognizes `mesh0` as `InterfaceInfo { kind: "mesh" }` and narrows legacy `wg0` matching from `100.64.0.0/16` to `100.64.0.0/24` (preventing `100.64.10/11.x` from being misclassified as `wg0 down`).
  - Do not skip off-campus probes for Mesh-routed `shared` hosts, and decouple VPN topology edges in `adapters.rs` from legacy `wg` Hub presence.
  - Classifies peer routes from `v2.7.2` JSON into `"mesh-direct"` (`cost == "p2p"`, `CAMPUS_WARN_RTT_MS = 180 ms`) and `"mesh-relay"` (`cost.starts_with("relay")`, noting EasyTier's synthetic `+500 ms` foreign-relay path metric offset), rendering `Control::Mesh` and three ranks (`Ingress` relay → `Core` mesh peers → `Target` mapped hosts); `proxy_anchor` identifies the advertiser independently of transport. Mask private addresses with `adapters::private()`.
- **Connectivity-safe reconciliation:** `dotfiles sync` never restarts an already-active `dotfiles-mesh@<user>.service` when prior digests are absent (`Pending` instead), and detects stale running `easytier-core` binaries via system-manager `MainPID` `/proc/<pid>/exe` inspection (not `systemctl --user`).

---

## 5. Phased Rollout and `wg0` Retirement Plan

1. **Phase 0 — Regional public relay bring-up (production-grade, zero public code changes):**
   - Harden the regional public relay VPS (`trust = "public"`, key-only SSH, `ufw`, `fail2ban` with `backend = systemd` on Ubuntu 24.04+, `fq` + `BBR`, `journald` cap, zero private keys). Open the single chosen high port (`TCP` + `UDP`) in **both** the cloud provider console security group and host `ufw`.
   - Fetch and SHA256-verify the pinned EasyTier release (`v2.7.2`) and `scp` `easytier-core` + `easytier-cli` (`0755 root:root`) to `/usr/local/bin/` rather than adding proxies or GitHub tokens to the `public` VPS.
   - Deploy `/etc/easytier/relay.toml` (`0600`) and `/etc/systemd/system/easytier-relay.service` (`DynamicUser=yes` + `LoadCredential=` + CLI `-r 127.0.0.1:15888 --rpc-portal-whitelist 127.0.0.1/32`), then prove live end-to-end relay + `mapped_cidr` + non-whitelisted rejection before touching client hosts.
   - Register the relay host in `dotfiles-private` (`data/hosts.toml`, `network.mesh.relays` in `data/network.toml`, `shared/` `~/.ssh/config` + `machines` skill boundary reference, and `personal/` `~/.local/share/dotfiles/personal/` recovery & key-rotation runbook).
2. **Phase 1 — Public `mesh` bundle, `manifest.toml`, and staged `100.64.10.0/24` + `100.64.11.0/24` soak (never mutate Alma, `ssh-tunnel`, and `sshd` in one unverified `sync`):**
   - **Public `dotfiles` touch-list:** `.chezmoidata/downloads.toml` (unpinned `easytier` with `tags = { roles = ["vpn", "remote-access"] }`), `.chezmoidata/tools.toml` (`[bundles.mesh]`, auto-compiling `@mesh` upgrade group), `.chezmoitemplates/effective-host` + `.chezmoitemplates/software-selection` + `private_dot_config/dotfiles/reconcile.json.tmpl` + [app/src/model.rs](../../app/src/model.rs) (`VpnProfileSpec.campus_probe_endpoint`, `ResolvedTarget.mesh()`, forbidden legacy `mesh` boolean) + [app/runtime/reconcile/common.py](../../app/runtime/reconcile/common.py) (`personal` + `manageSystem` bundle check), `system/mesh/` (`dotfiles-mesh@.service`, `90-dotfiles-mesh-unmanaged.conf`, `dotfiles-mesh-run`, `60-dotfiles-mesh.rules`), [app/runtime/reconcile/system.py](../../app/runtime/reconcile/system.py) (root-owned `/usr/local/libexec/dotfiles/easytier-core` install with `deferred` when Fetch is not populated yet, strict bundle-only public `system/` selection, and `@.service` instance enable + ordered teardown before prune), [app/src/doctor.rs](../../app/src/doctor.rs) (recognize `/usr/local/libexec/dotfiles/easytier-core` + strict bundle-only public `system/` scan), [app/runtime/reconcile/cli.py](../../app/runtime/reconcile/cli.py) (iterate `FETCH_ROUTES.values()` when `--tool` is omitted), [.chezmoidata/policy.toml](../../.chezmoidata/policy.toml) + [app/src/jail/policy.rs](../../app/src/jail/policy.rs) (mandatory `hide_system_dirs` union) + [app/src/jail/overrides.rs](../../app/src/jail/overrides.rs) + [app/runtime/alma-server-sandbox](../../app/runtime/alma-server-sandbox) (`masked_dirs`, `/run/dbus`; both sandboxes block TCP `23004`), and [tests/check_repo_invariants.py](../../tests/check_repo_invariants.py) + [tests/check_agent_jail.py](../../tests/check_agent_jail.py).
   - **Private `dotfiles-private` staged rollout:** first bring up `mesh0` purely on data plane (`~/.local/share/dotfiles/personal/mesh/manifest.toml` + `extra_bundles = ["mesh"]`) while leaving `sshd` and `~/.ssh/config` untouched; verify `mesh0` + relay/P2P reachability; only then append `100.64.10.x` to existing `10-dotfiles-loopback.conf` / `zz-dotfiles-loopback.conf` (with `FreeBind=yes`) and verify with a fresh SSH session alongside untouched legacy `wg0`.
3. **Phase 2 — Control plane (`app/src/mesh.rs`), decoupled campus probe, SSH drop-in, TUI/topology, and `doctor`:**
   - **Public `dotfiles` touch-list:** `app/src/mesh.rs`, [app/src/cli/network.rs](../../app/src/cli/network.rs), [app/src/vpn.rs](../../app/src/vpn.rs) + [app/src/underlay.rs](../../app/src/underlay.rs) (explicit `campus_probe_endpoint`, `route_uses_physical_lan()` running unconditionally & excluding `mesh*`, and `10-dotfiles-mesh.conf` short-circuit), [app/src/network.rs](../../app/src/network.rs) (`mesh0`, narrow `wg0` match to `100.64.0.0/24`, probe Mesh-routed `shared` hosts off-campus), [app/src/tui/adapters.rs](../../app/src/tui/adapters.rs) + [app/src/tui/topology.rs](../../app/src/tui/topology.rs) (`Control::Mesh`, 3-tier edges, VPN topology independent of WG Hub), `dot_zshrc` (Mosh Pixi `*-mesh` matching), [app/runtime/reconcile/cli.py](../../app/runtime/reconcile/cli.py) (`FETCH_ROUTES["easytier"]`), and [app/src/doctor.rs](../../app/src/doctor.rs) (system-manager `MainPID` stale check).
   - **Private `dotfiles-private` touch-list:** `data/network.toml` (`campus_probe_endpoint` + explicit `<host>-campus` aliases), `shared/` `~/.ssh/config` (`test ! -f $HOME/.ssh/config.d/10-dotfiles-mesh.conf` short-circuit on campus `Match ... exec`), and `shared/` `machines` skill `references/network.md`. Publish `*-mesh` first, verify `ssh -G` matrix across all aliases, then take over default aliases.
4. **Phase 3 — Proof-based handoff and two-step `wg0` retirement (3A disable → 3B remove, retaining Campus VPN):**
   - **Phase 3A (reversible stop):** After live off-campus and on-campus soak confirms `mesh` stability **and** confirms `dotfiles network vpn on` works independently alongside `mesh`, set `wg = false` in `dotfiles-private/data/hosts.toml`, fix `wg` teardown to delete (not just `down`) managed `wg0` NM profiles, decouple `vpn.rs` from `wg::sync_wg_for_campus_change`, remove `100.64.0.x` from private `sshd` configs, update `machines` skill `references/network.md`, and run `dotfiles sync` to tear down `wg.service`, `wg0`, `10-dotfiles-wg.conf`, and the shared-host `sing-box` hub.
   - **Phase 3B (code removal):** Remove [app/src/wg.rs](../../app/src/wg.rs), `private_dot_config/systemd/user/wg.service`, `wireguard` schema defaults, and legacy `wg` CLI/TUI/doctor/reconcile code in a clean public `dotfiles` PR (`mise run app:check && mise run check`), while keeping [app/src/vpn.rs](../../app/src/vpn.rs) (`dotfiles network vpn`) 100% intact.

---

## 6. Verification Checklist

- **Static & schema invariants (every PR):** `mise run app:check` and `mise run check` (`check_repo_invariants.py`, `check_dual_profile.py`, `check_agent_jail.py`, `check_adoption_trial.py`), confirming public profiles (`minimal`, `server`, `desktop`) stay untouched when `mesh` is unselected.
- **Security fail-closed checks:** verify `agent-jail` blocks `127.0.0.1:23004` (Landlock `EACCES`), masks `~/.local/share/dotfiles/personal` / `~/.config/dotfiles/mesh` and `/run/dbus` (including under older/empty `hide_system_dirs` policies), and strips credentials; verify `dotfiles-mesh-run` rejects symlinks/loose modes and keeps `network_secret` out of `/proc/<pid>/cmdline`; verify the public relay VPS holds zero private `network_secret`, binds RPC strictly to `127.0.0.1`, and runs with empty `CapBnd`.
- **Live UX & coexistence drills:** off-campus `ssh`/`mosh`/`herdr`/`rsync` to both anchor (`100.64.10.x`) and mapped cluster hosts (`100.64.11.x`) with Campus VPN off; explicit `dotfiles network vpn on` while Mesh remains active (confirming zero false `standby` and zero tunnel disconnects); laptop sleep/wake recovery; and fail-fast SSH with zero unexpected MFA popups when `mesh` is active.
