# Remote Visual Workflow

Updated on 2026-12-28. Status: **Draft design**. Baseline: `dotfiles v0.23.1` (M6 `#68`–`#71` complete; see [refactor-roadmap.md](../refactor-roadmap.md)).

**Goal:** Add a zero-VPN, multi-device (desktop, portable, mobile) visual companion layer for remote research work—covering images/figures, live LaTeX PDF preview with bidirectional SyncTeX, and `pdfpc`-compatible Beamer slides with embedded H.264 videos—while minimizing custom code and preserving the four-tier trust model.

---

## 1. Context, Constraints, and Non-Goals

Persistent terminal and coding-agent control already works across devices via Herdr (desktop SSH federation) and Alma (outbound mobile relay). Visual inspection remains the gap.

### Hard architectural constraints

- **Zero-VPN mobile coexistence:** iOS permits one active `NEPacketTunnelProvider` VPN slot, typically occupied by the user's proxy client. Overlay VPN apps (Tailscale, Headscale, NetBird, WireGuard) conflict with it; clientless HTTPS web access (browser / PWA) coexists cleanly.
- **No pixel-streaming for documents or video slides:** Forwarding Wayland windows (`waypipe`) or desktop video streams over WAN degrades HiDPI typography, drains battery, breaks on mobile, and re-encodes H.264 Beamer clips into frame-by-frame bitmaps.
- **Persistent multiplexer display ambiguity:** Long-lived `herdr` panes on a logged-in desktop host inherit local `WAYLAND_DISPLAY` and lack `SSH_CLIENT`/`SSH_TTY`. Launching local GUI viewers directly from those panes pops windows onto unattended physical monitors.
- **Compose mature binaries; minimize custom code:** Reuse single-binary upstream tools wherever possible; isolate unavoidable domain glue into a small standalone repository (`<500 LOC`).

### Explicit non-goals

- Not a custom file manager (delegated to `FileBrowser Quantum`).
- Not a web IDE or remote text editor (editing stays in Herdr + Neovim).
- Not a general remote desktop or Wayland compositor (heavy interactive native 3D GUIs remain a separate optional GPU-streaming concern).
- Not an unrestricted dynamic port proxy (arbitrary `*.port` forwarding introduces loopback SSRF against local control ports).

---

## 2. Three-Layer Ownership Boundary

Every managed file, service, and credential keeps one owner aligned with [App direction](../../README.md#app-direction) and the M6/M7 boundaries in [refactor-roadmap.md](../refactor-roadmap.md):

| Layer | Location | Owns | Must never contain |
| --- | --- | --- | --- |
| **1. Public `dotfiles`** | `~/.local/share/chezmoi` | Generic catalog entries ([mise.toml](../../.chezmoidata/mise.toml) / [downloads.toml](../../.chezmoidata/downloads.toml)), `bwrap` sandbox launchers, [policy.toml](../../.chezmoidata/policy.toml) Landlock port blocks and secret masks, systemd-249-compatible user unit templates, `.chezmoiignore` secret guards, and seat-aware `vimtex.lua` / `zathura` dispatch hooks. | Personal domains, host names, tunnel tokens, Access AUD tags, ad-hoc machine booleans, or bundled frontend assets. |
| **2. Private overlay (`personal/` tier)** | `~/.local/share/dotfiles-private/` | `data/*.toml` overlays (private policy port/path extensions, anchor-host bundle selection) and `personal/` Age-encrypted (`personal.key`) Cloudflare Tunnel credentials, `<domain>` ingress routing, Access `teamName`/`audTag`, and read-only root allowlist. | Never placed in `shared/` or public `dotfiles` (`shared` hosts cannot decrypt `personal/`); no `exact_`/`remove_`/`modify_`/scripts/symlinks (enforced by [overlay.py](../../app/runtime/reconcile/overlay.py)). |
| **3. Standalone Rust micro-tool (`<stage-tool>`, Phase 2)** | Separate public Git repository (consumed via `mise` / `downloads.toml`) | `<500 LOC` Rust single binary (`axum` + `lopdf` + `notify`) bundling upstream prebuilt `pdf.js` and `misc0110/pdf-webslides-js` static assets, SyncTeX ↔ Neovim RPC bridge, PDF video annotation sidecar, and multi-video comparison view. | Personal hostnames, auth proxies, or coupling to `dotfiles` release cadence. |

---

## 3. Target Architecture

All visual services anchor on a single `personal`-tier solo desktop host (`Linger=yes`, sole root, fast LAN access to compute nodes) and publish outbound through Cloudflare Tunnel:

```text
  Portable / Mobile Clients (Browser / PWA, zero VPN, coexists with mobile proxy)
     │
     │  HTTPS (first-level subdomains under <domain>, Bypass Cache)
     ▼
  Cloudflare Edge + Cloudflare Access (GitHub OAuth, single user allowlist)
     │
     │  Outbound QUIC tunnel (zero inbound ports, zero public-edge traffic)
     ▼
  Anchor Host (trust = personal, non-virtual, 127.0.0.1 loopback only)
   ├─ cloudflared (bwrap sandbox, native per-route originRequest.access JWKS JWT check)
   │    ├─ <files-sub>.<domain>  ──► 127.0.0.1:23002  FileBrowser Quantum (bwrap RO)
   │    ├─ <view-sub>.<domain>   ──► 127.0.0.1:23003  <stage-tool> (Phase 2, Rust)
   │    └─ <app-sub>.<domain>    ──► explicit allowlisted viz ports (Rerun/Viser/TB)
   │
   └─ Herdr Server
        ├─ Neovim + VimTeX ◄── Unix socket (v:servername) ──► <stage-tool> (synctex)
        └─ agent-jail (bwrap + Landlock blocks TCP [23001, 23002, 23003])
             └─ emits plain OSC 8 URLs only (zero direct access to preview backends)
```

### Component roles

| Component | Packaging | Phase | Role |
| --- | --- | :---: | --- |
| **`cloudflared`** | `mise` (`aqua:cloudflare/cloudflared`) invoked via dedicated sandbox launcher (no `$PATH` wrapper collision) | 1 | Outbound zero-VPN tunnel, hostname routing, and native per-route `originRequest.access` RS256 JWT + `audTag` verification (eliminates custom `xcaddy` in Phase 1). |
| **Cloudflare Access** | Cloudflare Zero Trust | 1 | Edge authentication via GitHub OAuth (single Self-Hosted Application covering explicit private subdomains, 14–30 day session). |
| **`FileBrowser Quantum`** | [downloads.toml](../../.chezmoidata/downloads.toml) (`github = "gtsteffaniak/filebrowser"`, `verify` only—no `$PATH` `bin`) | 1 | Read-only image gallery (PNG/SVG), PDF thumbnail/reader (`muPDF`), and video hover/streaming (`FFmpeg`) via proxy-auth header trusted only behind verified `cloudflared` + Landlock. |
| **`<stage-tool>` (TBD)** | Standalone Rust single binary (`axum` + `lopdf` + `notify`) | 2 | Live LaTeX PDF (`pdf.js`), bidirectional SyncTeX (`synctex` CLI + Neovim 0.10+ `v:servername`), `pdfpc` Beamer video presentations (`misc0110/pdf-webslides-js`), and synchronized multi-video comparison. |

---

## 4. Domain, Port, Security, and `dotfiles` Integration Contract

### 4.1 Subdomains, TLS, and Caching

- **First-level subdomains only** (e.g., `<files>.<domain>`, `<view>.<domain>`, `<viser>.<domain>`): Cloudflare Free Universal SSL covers apex and first-level `*.<domain>` only; second-level wildcards (`*.*.<domain>`) fail TLS without paid ACM.
- **Dedicated subdomains over subpaths:** Interactive 3D web tools (`Rerun --serve-web`, `Viser`) assume root-path assets and root WebSockets; flat first-level subdomains work out of the box.
- **Explicit Access domain list:** Bind one Cloudflare Access application to explicit private subdomains rather than wildcarding the apex, keeping the root domain available for public sites.
- **Mandatory Bypass Cache rule:** Configure a Cloudflare Cache Rule setting **Bypass Cache** on all private preview subdomains to preserve strong `ETag` and HTTP `206 Partial Content` `Range` behavior for Safari video playback.

### 4.2 Loopback Port Registry and Isolation (Fail-Closed)

All local listeners bind strictly to `127.0.0.1`. Ports follow the existing Alma port (`23001`) and are blocked inside `agent-jail` via Linux Landlock ABI v4+ (`blocked_tcp_ports`):

| Port | Service | Isolation | `agent-jail` access |
| ---: | --- | --- | --- |
| `23001` | `alma-server` *(existing)* | [alma-server-sandbox](../../app/runtime/alma-server-sandbox) | Blocked (Landlock) |
| `23002` | `FileBrowser Quantum` | `bwrap` read-only allowlisted roots + `0700` `--bind-fd` state/cache dir | Blocked (Landlock) |
| `23003` | `<stage-tool>` *(Phase 2)* | Explicit registered document slugs + safe relative-path check + allowlisted Neovim socket callback | Blocked (Landlock) |
| `23004` | `easytier-core` RPC *(see [easytier-relay-mesh.md](easytier-relay-mesh.md))* | Loopback-pinned RPC (`127.0.0.1/32`) under `dotfiles-mesh@.service` | Blocked (Landlock) |

- **Solo `personal` host invariant:** Like `alma` in [check_repo_invariants.py](../../tests/check_repo_invariants.py), loopback services on `23002`/`23003` must only run on non-virtual `trust = "personal"` single-user hosts (multi-tenant `shared` hosts share `127.0.0.1` across local UIDs).
- **No header-spoofing escalation:** Because `FileBrowser Quantum` trusts the authenticated user header forwarded by `cloudflared`, both defenses are mandatory: (1) `cloudflared` enforces `originRequest.access.required = true` with `teamName` and `audTag` per ingress rule (never global-only), and (2) Landlock blocks jailed agents from connecting to `127.0.0.1:23002` or `127.0.0.1:23003`.
- **Reuse `alma-server-sandbox` `bwrap` patterns:** Wipe `/run`, `/tmp`, `/var/tmp`, `/mnt`, `/media` and `$HOME` with empty `tmpfs`; restore DNS for `cloudflared` via symlink-chain tracing + `--ro-bind-fd` (`trace_resolv_chain`, required under `systemd-resolved`); open `0700` writable state dirs with `O_DIRECTORY | O_NOFOLLOW` + `--bind-fd`; reject any read-only project root overlapping `policy.secrets` (lexical or symlink-resolved).
- **Three-directory XDG split & repo invariants:** Follow Alma's directory layout (`~/.config/dotfiles/<svc>` RO config/creds deployed by `dotfiles-private/personal/`, `~/.local/share/dotfiles/<svc>` `0700` sandbox-writable state/cache, `~/.local/state/dotfiles/<svc>` enablement). Keep those paths ignored in public `.chezmoiignore`, absent from public target claims (avoiding [overlay.py](../../app/runtime/reconcile/overlay.py) conflicts), and listed in `masked_dirs`.
- **Policy overlays & M7 capability alignment:**
  - Do not add ad-hoc `MachineSpec` booleans (`visual = true`); align with M7's orthogonal capability bundles in [refactor-roadmap.md](../refactor-roadmap.md).
  - Phase 1 can extend Landlock `blocked_tcp_ports` and `masked_dirs` immediately via private `[policy.overlays.<ns>.*]` in `dotfiles-private/data/policy.toml` (already merged by [policy.json.tmpl](../../private_dot_config/dotfiles/policy.json.tmpl) and [policy.rs](../../app/src/jail/policy.rs)), and optionally use a `reconcile.d/` companion ([handoff.py](../../app/runtime/reconcile/handoff.py)) before upstreaming into public `dotfiles`.
  - When promoted to public `dotfiles`, keep `.chezmoidata/policy.toml`, `default_policy()` in [policy.rs](../../app/src/jail/policy.rs), `DEFAULT_POLICY` in [alma-server-sandbox](../../app/runtime/alma-server-sandbox), `check_config_jail_classification`, `check_sandbox_wrapper_isolation`, and `systemd 249` unit compatibility in sync.
- **Reconcile ordering & fail-open optionality:** `overlay` runs before `user-services` and `companions` (`secrets → overlay → system → toolchain → skills → integrations → user-services → companions`), so encrypted tunnel configs are in place before services start. Units use `ConditionPathExists=` / `ConditionFileIsExecutable=` so hosts without credentials or payloads report `Not selected` cleanly.

---

## 5. Core Workflow Contracts

### 5.1 Seat-Aware LaTeX Preview and Bidirectional SyncTeX (Phase 2)

- **Seat-aware routing:** A thin viewer dispatcher checks physical session state rather than `SSH_CLIENT` alone. Route to `<stage-tool>` when the physical graphical session is locked (`loginctl` `LockedHint=yes`), when `SSH_CLIENT`/`SSH_TTY` is set, or when a remote preview WebSocket client is attached; otherwise fall back to local `zathura` when available (fail-open).
- **Forward search (`\lv`):** Invokes `<stage-tool>` with PDF path, source `.tex`, line/column, and Neovim's native `v:servername` socket (`$NVIM`); runs `synctex view`, pushes page/highlight coordinates over WebSocket to connected browsers, and emits a clickable **OSC 8** URL when no viewer is attached.
- **Inverse search (`Ctrl+Click`):** Browser sends `(slug, page, x, y)` over WebSocket; `<stage-tool>` runs `synctex edit` and calls `nvim --server <v:servername> --remote-expr "vimtex#view#inverse_search(<line>, '<file>')"` (no Python `nvr` dependency).
- **Flicker-free reload:** Debounce `notify` events (`~120 ms`) on `build/` until PDF `%%EOF` and `.synctex.gz` stabilize, then reload in-place preserving page and zoom.

### 5.2 `pdfpc` Beamer Video Presentations (Phase 2)

Built around the existing 16:9 LuaLaTeX Beamer + H.264 `yuv420p` (`videos/*.mp4` + `*_poster.png`) slide standard in [figures-and-slides.md](../../private_dot_agents/skills/academic-research/references/figures-and-slides.md):

- **Zero `.tex` changes:** Source files keep standard `\href{run:videos/*.mp4?autostart&loop}{...}` (or `\movie`) links so in-person talks continue using native `pdfpc`.
- **Server-side annotation sidecar:** Because stock `pdf.js` workers strip `/S /Launch` and `/Subtype /Movie` annotations, `<stage-tool>` parses raw PDF `/Annots` via `lopdf` on the anchor host, validates relative media paths against the slide project root, and serves normalized `[page, rect, url, autostart, loop, start, stop]` metadata alongside optional `.pdfpc` / `speaker_notes.md` notes to same-origin `misc0110/pdf-webslides-js`.
- **iOS Safari media resilience:** Clips `<= 32 MB` prefetch via same-origin `fetch(..., { credentials: "same-origin" })` into in-memory `Blob` URLs and render with `<video muted playsinline>` (with an unmute toggle), avoiding iOS `AVCoreMedia` dropping `CF_Authorization` cookies across `Range` requests and guaranteeing gapless looping. Larger videos stream via standard HTTP `206 Partial Content`.

### 5.3 Terminal and Mobile Handoff

- Desktop Herdr panes emit standard **OSC 8** links (`Ctrl+Click` opens directly in the local browser).
- Mobile Alma sessions stay isolated in their existing sandbox and act as a control plane + clickable link launcher into mobile Safari / PWA.

---

## 6. Phased Rollout

M6 is complete; Phase 1 can either prototype privately on `v0.23.1` (`dotfiles-private` overlays + optional `reconcile.d/` companion) or land directly on M7's unified capability bundles.

1. **Phase 1 (`0 LOC` infrastructure MVP):**
   - Provision Cloudflare Tunnel, Cloudflare Access (GitHub OAuth), and Bypass Cache rule on chosen first-level subdomains.
   - Declare `cloudflared` + `FileBrowser Quantum` (`downloads.toml` `verify`), `bwrap` sandbox launchers (reusing `alma-server-sandbox` DNS/FD/secret-overlap hardening), Landlock port blocks (`23002`, `23003`), secret masks, and systemd-249 user units; store encrypted tunnel credentials, ingress rules, and read-only roots in `dotfiles-private/personal/`.
   - Validate image/figure browsing, MP4 playback on desktop + mobile Safari, and optional single-subdomain forwarding (`Viser`/`Rerun`/`TensorBoard`).
2. **Phase 2 (Standalone Rust `<stage-tool>`):**
   - Inspect real Beamer slide PDF `/Annots` encoding first, then create an independent Rust repository (`axum` + `lopdf` + `notify`), bundling prebuilt `pdf.js` and `misc0110/pdf-webslides-js` for LaTeX live reload + bidirectional SyncTeX, `pdfpc` video overlay, and multi-video comparison.
   - Consume releases via `mise` / `downloads.toml` and wire seat-aware dispatch into `vimtex.lua` and `dot_local/bin/executable_zathura`.
3. **Phase 3 (Control-plane polish):**
   - Expose passive status and toggle controls in `dotfiles` CLI/TUI and `dotfiles doctor` (`<200 ms` offline probe budget, stale-binary cgroup checks matching [user_services.py](../../app/runtime/reconcile/user_services.py)).
   - Optionally add a local mesh TLS fast-path (Caddy DNS-01 over `mesh0` in [easytier-relay-mesh.md](easytier-relay-mesh.md)) only if real-world Cloudflare edge latency warrants it.

---

## 7. Open Decisions (`TBD`)

Finalize before starting Phase 1 / Phase 2 implementation:

| Item | Status | Notes |
| --- | --- | --- |
| **First-level subdomain names** | `TBD` | Flat names under `<domain>` (avoid `relay`, which semantically belongs to transport hops like Alma relay). |
| **`FileBrowser Quantum` read-only root list** | `TBD` | Explicit allowlist in `dotfiles-private/personal/` (e.g., project workspace dirs; never `$HOME` root or secret dirs). |
| **Phase 2 Rust repository & CLI name** | `TBD` | Short single-word CLI/repo name for the LaTeX + `pdfpc` + video-compare micro-tool. |
| **Phase 1 landing timing** | `TBD` | Prototype privately on `v0.23.1` via `dotfiles-private` overlays + `reconcile.d/` companion now, or wait for M7 capability bundles. |
| **Optional local mesh fast-path** | Deferred | Covered at L3 by [easytier-relay-mesh.md](easytier-relay-mesh.md) (`mesh0`); only add local Caddy TLS over `mesh0` if browser HTTPS contexts are specifically required. |
