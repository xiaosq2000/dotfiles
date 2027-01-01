# Agent Jail Capabilities, Workspace Rules, and Single-Brain Compute Workflow

Updated on 2027-01-02. Status: **Draft design**. Original baseline: `dotfiles v0.25.3` (M7.1–M7.2 complete; see [refactor-roadmap.md](../refactor-roadmap.md)).

**Goal:** Redesign `dotfiles jail` and its companion multi-agent / remote-compute workflow around three orthogonal primitives—(1) composable in-cell multi-agent execution (`--with-agent`) that eliminates permanent local `allow_herdr` host escapes, (2) a fail-closed, compute-scoped SSH agent (`dotfiles-agent-ssh.sock`, isomorphic to `gh-agent`) paired with read-only Herdr client endpoint visibility, and (3) host-owned per-workspace capability rules (`overrides.json` schema v2) over a `strict` global default—supporting a Single-Brain desktop workflow where remote cluster hosts act purely as compute and storage engines.

---

## 1. Context, Constraints, and Non-Goals

Empirical testing of multi-agent orchestration (Shipyard) and cross-host remote compute dispatch uncovered five coupled architectural failures in the current `agent-jail` and workflow stack:

1. **Symlinked `SSH_AUTH_SOCK` breakage:** Terminal multiplexers such as Herdr export a symlinked agent path (`~/.config/herdr/herdr.sock.agent -> /run/user/<uid>/gcr/ssh`). [policy.rs](../../app/src/jail/policy.rs) (`validate_unix_socket`) canonicalizes the target and [plan.rs](../../app/src/jail/plan.rs) (`add_sockets`) bind-mounts the canonical socket, while `prepare_sandbox_env` leaves `SSH_AUTH_SOCK` pointing to the unmounted symlink path, causing `ENOENT` even with `--allow-ssh`. Any symlinked `HERDR_SOCKET_PATH` hits the same mismatch.
2. **Broken `herdr --machine <host>` inside `agent-jail`:** Remote Herdr CLI commands (`herdr --machine <host> ...`) act as direct SSH clients reading `~/.local/state/herdr/client/endpoints.json`; they do **not** use the local `HERDR_SOCKET_PATH` control daemon. Because `~/.local/state/herdr/client` is absent inside the `$HOME` tmpfs, `herdr machine list` returns empty and `herdr --machine` fails with `unknown machine`.
3. **Permanent `allow_herdr` nullifies host isolation:** Because `--wrap agy` leaves `~/.pi` unmounted, orchestrators running Shipyard cannot invoke headless `pi` inside the sandbox (Channel 1). Operators fall back to persistent `allow_herdr = true` in `overrides.json` to drive sibling Herdr panes (Channel 2). However, `HERDR_SOCKET_PATH` lets any jailed process execute arbitrary unsandboxed host commands via `herdr pane run`, completely bypassing `$HOME` allowlists, secret masks, `gh-agent`, and `.git/hooks` locks—turning Channel 2 into strictly **more** privilege than sharing LLM auth inside the same `bwrap` cell.
4. **Global `overrides.json` leaks privileges to untrusted repos, while `allow_ssh` exposes all personal keys:** Granting `+ssh` or `+ro` globally exposes those relaxations to unrelated third-party repositories. Worse, passing the host's personal `SSH_AUTH_SOCK` lets a prompt-injected agent laterally authenticate to high-privilege non-compute targets (e.g., public relay VPS root accounts or personal GitHub SSH).
5. **Cross-sandbox `/tmp` blindness, asymmetric agent auth protection, and silent credential gaps:** Each `bwrap` owns a private `--tmpfs /tmp`, breaking Shipyard's `/tmp/<topic>-review` handoff for both sibling panes (Channel 2) and human host inspection / HITL relay (Channel 3). Separately, [policy.toml](../../.chezmoidata/policy.toml) and [alma-server-sandbox](../../app/runtime/alma-server-sandbox) omit `agy`'s OAuth files from `masked_files`/`own_auth_files`, and missing `~/.config/gh-agent` degrades silently mid-task.

### Threat model and hard architectural constraints

- **In-scope threats:** Prompt injection and accidental destructive actions inside a coding agent attempting to (a) read host secrets (`personal.key`, `key.txt`, `rbw`, SOPS, personal `~/.config/gh`, host SSH private keys), (b) mutate host execution paths (`~/.zshrc`, `.git/hooks`, `overrides.json`, sibling repositories), or (c) pivot laterally via SSH to high-privilege non-compute hosts (public VPS root, personal GitHub, or personal hosts).
- **Explicit security trade-off (in-cell worker auth vs. host escape):** Sharing LLM API/OAuth tokens among explicitly composed coding agents inside one `bwrap` workspace cell (e.g., `--wrap agy --with-agent pi`) is strictly safer than exposing host `HERDR_SOCKET_PATH` (`allow_herdr`), because all composed agents remain bound to the workspace, `$HOME` allowlist, secret masks, and Landlock TCP blocks with zero host execution path.
- **Fail-closed security, fail-open optionality ([App direction](../../README.md#app-direction)):**
  - Scoped compute SSH (`--allow-ssh`) must **never** silently fall back to the host's personal `SSH_AUTH_SOCK`.
  - Workspace rules must live **only** in `0600` host-owned state protected from sandbox writes; `dotfiles jail` must **never** read repository-local privilege manifests (e.g., `.jail.toml`).
  - Missing optional credentials (`dotfiles-agent-ssh.sock`, `~/.config/gh-agent`) must never block basic `dotfiles sync` or strict `agent-jail` execution; they fail closed only when explicitly required or surface clearly in passive diagnostics.
- **Zero personal identifiers in public `dotfiles`:** Shared Rust code, templates, systemd units, tests, and public skills must stay free of personal host names, account names, repository names, or private paths (enforced by [check_repo_invariants.py](../../tests/check_repo_invariants.py)).

### Explicit non-goals

- Not building a protocol-level MITM proxy for Herdr's private Unix control socket (fragile across upstream Herdr releases; violates the Information Axiom).
- Not running full multi-host coding-agent / Shipyard replication across every compute server; remote compute hosts operate as pure compute and storage engines.
- Not introducing `sshfs` or permanent FUSE mounts for companion repositories.
- Not letting untrusted git repositories declare or elevate their own sandbox permissions.

---

## 2. Ownership and Trust Boundary

Aligned with the four trust zones in [refactor-roadmap.md](../refactor-roadmap.md):

| Layer | Location | Owns | Must never contain |
| --- | --- | --- | --- |
| **1. Public `dotfiles`** | `~/.local/share/chezmoi` | `dotfiles jail` engine ([app/src/jail/](../../app/src/jail/mod.rs)), symmetric agent auth policy ([policy.toml](../../.chezmoidata/policy.toml), [alma-server-sandbox](../../app/runtime/alma-server-sandbox)), `overrides.json` schema v2 CLI/TUI/doctor, generic `dotfiles-agent-ssh.service` user unit template, and generic workflow skills (`shipyard`, `academic-research`). | Personal host names, repo names, private workspace paths, SSH keys, or PATs. |
| **2. Host-local private state** | `~/.local/state/dotfiles/jail/overrides.json` (`0600`), `~/.config/ssh-agent/` (`0700`/`0600`), `~/.config/gh-agent/` (`0700`/`0600`), `~/.local/state/herdr/client/` | Concrete per-workspace capability bindings (e.g., `~/Projects/<code-repo>` -> `+pi`, `+ssh`), dedicated compute SSH private key (never mounted into `agent-jail`), scoped GitHub Fine-Grained PAT, and saved Herdr SSH endpoints. | Never committed to Git; never writable from inside `agent-jail`. |
| **3. Private overlay (`dotfiles-private`)** | `~/.local/share/dotfiles-private/` | Private SSH aliases (including non-multiplexed `*-bulk` aliases), Herdr `required` peer inventory, and host-specific `machines` operational notes. | Plaintext secrets or private SSH keys. |
| **4. Remote compute hosts (`trust = "shared"`)** | Campus/cluster GPU hosts | Slurm workloads, datasets, checkpoints, clean pull-only code checkouts, and `herdr` daemon for persistent, disconnect-safe job panes. Authorizes the dedicated agent compute public key only (never personal host/VPS keys). | `personal/` Age keys, personal GitHub tokens, or mandatory primary coding-agent state. |

---

## 3. Target Architecture

### 3.1 Single-Brain Control Topology

Human interaction, coding, worktree management, Shipyard orchestration, and manuscript drafting all reside on one `personal`-tier primary desktop host (`<anchor-host>`). Portable and mobile clients attach remotely to that single primary session, while `<compute-host>` serves purely as a compute and storage engine:

```text
  Portable / Mobile Clients (Herdr SSH federation / Alma mobile relay)
     │  attach to single primary session + observe remote compute panes
     ▼
  Primary Desktop Host (<anchor-host>, trust = personal)
   ├─ Global jail default: STRICT (zero SSH, zero Herdr, zero extra mounts)
   ├─ Host-owned overrides.json v2 (0600, write-protected from all sandboxes)
   │    ├─ ~/Projects/<code-repo>   ──► +pi (in-cell Channel 1), +ssh(scoped)
   │    ├─ ~/Projects/<paper-repo>  ──► +ro(~/Projects/<code-repo>), +ssh(scoped)
   │    └─ <unregistered repo>      ──► STRICT (Ring 0)
   │
   ├─ agent-jail (bwrap + Landlock)
   │    ├─ Primary Agent (agy) ──► Direct headless Worker (pi -p) [SAME bwrap cell]
   │    ├─ ~/.config/gh-agent (RO, Fine-Grained PAT)
   │    ├─ ~/.local/state/herdr/client (RO, when SSH or Herdr enabled)
   │    ├─ $XDG_RUNTIME_DIR/dotfiles-agent-ssh.sock (scoped compute SSH only)
   │    └─ ZERO local HERDR_SOCKET_PATH (host escape closed)
   │
   └─ Host-side dotfiles-agent-ssh.service (systemd --user)
        └─ holds ~/.config/ssh-agent/id_ed25519 (masked from sandbox; authorized ONLY on compute hosts)
                │
                │  Git push/pull (code & git_sha SSOT)
                │  herdr --machine <compute-host> (persistent observable job panes)
                │  rsync via <compute-host>-bulk (non-mux result/figure pulls)
                ▼
  Remote Compute Host (<compute-host>, trust = shared)
   └─ Pure Compute & Storage Engine: Slurm + GPU + datasets/checkpoints + Herdr daemon
```

### 3.2 Honest Capability Rings

Rather than flat booleans that blur host escapes with benign capabilities, sandbox privileges separate into three clear rings:

| Ring | Capabilities | Host escape? | Typical use |
| :---: | --- | :---: | --- |
| **Ring 0 · `strict`** *(global default)* | Workspace RW, `$HOME` RO allowlist, `common_rw_dirs`, scoped `gh-agent` RO, symmetric agent auth isolation, Landlock TCP denylist. | **No** | Any unregistered or untrusted repository. |
| **Ring 1 · `composable`** *(opt-in via workspace rule or CLI)* | • `--with-agent <name>`: adds named worker's `rw_dirs` + `own_auth_files` inside the **same** `bwrap` cell.<br>• `--allow-ssh` (`scoped`): binds `$XDG_RUNTIME_DIR/dotfiles-agent-ssh.sock` + `.ssh` public metadata + `~/.local/state/herdr/client` RO.<br>• `--ro` / `--rw`: validated companion directories. | **No** *(local host isolated; SSH cryptographically bounded to compute hosts)* | Local Shipyard (`agy` + `pi`), companion-repo drafting (`<paper-repo>` with `--ro <code-repo>`), and remote compute control (`herdr --machine <compute-host>`). |
| **Ring 2 · `host-escape`** *(explicit escape hatches only)* | • `--allow-herdr`: exposes local `HERDR_SOCKET_PATH` (allows unsandboxed host shell via `herdr pane run`).<br>• `--allow-host-ssh`: exposes host personal `SSH_AUTH_SOCK` (canonicalized).<br>• `unjail`: disables sandbox entirely. | **Yes** *(labeled `[host-escape]` / `[host-ssh]` in CLI/TUI/startup summary)* | Rare explicit local multiplexer automation or personal SSH operations. |

---

## 4. Detailed Contracts, Schemas, and Security Invariants

### 4.1 Canonical Socket Resolution and Environment Rewriting

Fix symlinked Unix sockets uniformly in [plan.rs](../../app/src/jail/plan.rs):

- Replace the bare `allowed_sockets: Vec<PathBuf>` tracking for env-backed sockets with structured bindings `(env_key, canonical_path)` (retaining `allowed_sockets` in the serialized dry-run JSON plan for test/schema clarity, plus an optional `rewritten_socket_env` map or direct reflection in `prepare_sandbox_env`).
- For every allowed env-backed socket (`SSH_AUTH_SOCK`, `HERDR_SOCKET_PATH`):
  1. Resolve and validate via `validate_unix_socket()` (canonicalize, verify `S_IFSOCK`, verify `metadata.uid() == getuid()`, and for `WAYLAND_DISPLAY` keep `must_be_within = runtime_dir`).
  2. Bind-mount the canonical socket path inside `bwrap` (`--bind <canonical> <canonical>`).
  3. In `prepare_sandbox_env()`, rewrite the corresponding environment variable (`SSH_AUTH_SOCK` or `HERDR_SOCKET_PATH`) to `<canonical>` (and unset it if validation failed or the socket is absent).
- **Reconnect semantics:** Because `/tmp` and `$XDG_RUNTIME_DIR` are private tmpfs mounts inside `bwrap`, a long-lived jailed session remains pinned to the socket inode active at launch; after an upstream SSH agent-forwarding reconnect, restarting the jailed session picks up the refreshed target. Do not weaken `/tmp` or `$XDG_RUNTIME_DIR` isolation to track host-side symlink swaps.

### 4.2 Scoped Compute SSH (`dotfiles-agent-ssh.sock`) and `herdr/client` Mount

Mirror `gh-agent`'s fail-closed separation for SSH:

1. **Three-state `SshAccess` in [plan.rs](../../app/src/jail/plan.rs) and [mod.rs](../../app/src/jail/mod.rs):**
   ```rust
   #[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
   #[serde(rename_all = "lowercase")]
   pub enum SshAccess {
       #[default]
       None,
       Scoped, // --allow-ssh / workspace allow_ssh = true -> ONLY dotfiles-agent-ssh.sock
       Host,   // --allow-host-ssh -> host SSH_AUTH_SOCK (canonicalized)
   }
   ```
   - **`Scoped` (fail-closed):** Resolves strictly to `<runtime_dir>/dotfiles-agent-ssh.sock` (via `detect_runtime_dir(env)`). If `runtime_dir` is unavailable or `dotfiles-agent-ssh.sock` is missing/not a user-owned socket, `dotfiles jail` **aborts with a clear error** pointing to setup/service start (`systemctl --user status dotfiles-agent-ssh.service`) and **never** falls back to the caller's personal `SSH_AUTH_SOCK`.
   - **`Host` (explicit opt-in):** `--allow-host-ssh` (and `DOTFILES_JAIL_ALLOW_HOST_SSH=1`; never persisted as a default workspace `allow_ssh = true`) uses the caller's `SSH_AUTH_SOCK` with canonical rewriting. Keep `--no-ssh` overriding both `--allow-ssh` and `--allow-host-ssh`.
2. **Read-only Herdr client catalog:**
   - Whenever `access.ssh != SshAccess::None || access.allow_herdr`, resolve `herdr_client_dir = xdg_state_home(&home).join("herdr/client")`.
   - Validate via `validate_ro_target(&resolved, ...)` against `protected_secret_roots`; if the directory exists, append it to `plan.ro_dirs`. Mounting the directory (rather than `endpoints.json` alone) preserves visibility across host-side atomic `rename()` updates when saved machines change.
3. **Key placement, OpenSSH `IdentitiesOnly` compatibility, and `ControlPath` invariant:**
   - Private key directory: `~/.config/ssh-agent/` (`0700` dir, `id_ed25519` mode `0600`). Add `.config/ssh-agent` to `policy.secrets.masked_dirs` in [policy.toml](../../.chezmoidata/policy.toml), [policy.rs](../../app/src/jail/policy.rs), and [alma-server-sandbox](../../app/runtime/alma-server-sandbox) (not `policy.repo.unexposed_config_dirs`, since chezmoi does not deploy it). The private key bytes are never mounted into `agent-jail`.
   - Optional public key mirror: `~/.ssh/dotfiles-agent.pub` (covered by the existing `*.pub` allowlist in `add_ssh()`). If `~/.ssh/config` uses `IdentitiesOnly yes` on compute aliases, referencing `IdentityFile ~/.ssh/dotfiles-agent.pub` (or omitting `IdentitiesOnly yes` on compute aliases) allows OpenSSH inside the jail to select the compute key from `dotfiles-agent-ssh.sock` without needing private key access.
   - `ControlPath` invariant: Host SSH `ControlPath` sockets must stay under `~/.ssh/` or `/tmp/` (never under `common_rw_dirs` such as `~/.cache/`), ensuring personal host `ControlMaster` sessions cannot be hijacked from inside `agent-jail`.
4. **Systemd user unit (`private_dot_config/systemd/user/dotfiles-agent-ssh.service`):**
   - Fail-open via `ConditionPathExists=%h/.config/ssh-agent/id_ed25519` (cleanly skipped on hosts without a compute key).
   - Runs `ssh-agent -D -a %t/dotfiles-agent-ssh.sock` and loads the dedicated compute key non-interactively (`SSH_ASKPASS_REQUIRE=never`) via a small helper or `ExecStartPost` (supporting optional OpenSSH 8.9+ `ssh-add -h <dest>` destination constraints from `~/.config/ssh-agent/destinations` when present).
   - Verify private key permissions (`0600`, user-owned, non-symlink) before loading; fail closed on loose permissions.

### 4.3 Symmetric Agent Auth Protection and Composable `--with-agent`

1. **Symmetric `agy` auth files:**
   - Add `.gemini/oauth_creds.json` and `.gemini/antigravity-cli/antigravity-oauth-token` to:
     - `policy.secrets.masked_files` in [policy.toml](../../.chezmoidata/policy.toml), `default_policy()` in [policy.rs](../../app/src/jail/policy.rs), and `DEFAULT_POLICY` in [alma-server-sandbox](../../app/runtime/alma-server-sandbox).
     - `policy.jail.agents.agy.own_auth_files` (updating [alma-server-sandbox](../../app/runtime/alma-server-sandbox#L229)'s `auth_files` validator from `str` to `set[str]` so multi-file `own_auth_files` validate cleanly).
2. **Composable worker profiles (`--with-agent <agent>`):**
   - Add repeatable `--with-agent <agent>` (`value_parser = ["claude", "codex", "agy", "pi"]`) and `--no-with-agents` to [mod.rs](../../app/src/jail/mod.rs), plus `DOTFILES_JAIL_WITH_AGENTS` (colon/comma-separated).
   - In [plan.rs](../../app/src/jail/plan.rs):
     - Compute `active_agents: Vec<String>` = `[primary_agent] ∪ with_agents` (deduplicated, preserving order).
     - Mount `rw_dirs` and `rw_files` for every agent in `active_agents` (creating absent `rw_dirs` with mode `0700` when not `--dry-run`, matching existing primary-agent behavior).
     - Exempt the union of `own_auth_files` across all `active_agents` from `plan.masked_files` so parent-directory tmpfs masking (`plan.rs` `parent_masks`) does not wipe `~/.pi/agent` and OAuth token refresh via atomic `rename()` continues to work.
     - Export per-agent config env vars (`CLAUDE_CONFIG_DIR`, `PI_CODING_AGENT_DIR`) in `prepare_sandbox_env()` for every agent in `active_agents`.
   - Nested invocation compatibility: When `agy` inside `agent-jail` invokes `pi` (directly or through the shell wrapper `pi()`), `DOTFILES_AGENT_JAIL=1` is already set, so [mod.rs](../../app/src/jail/mod.rs#L232) runs `exec_direct` inside the existing sandbox rather than attempting nested `bwrap`.

### 4.4 Host-Owned Workspace Rules (`overrides.json` Schema v2)

Upgrade [overrides.rs](../../app/src/jail/overrides.rs) and [model.rs](../../app/src/model.rs) from flat global relaxations to global defaults + host-owned per-workspace rules:

```json
{
  "schema_version": 2,
  "allow_ssh": false,
  "allow_herdr": false,
  "allow_x11": false,
  "mask_gh": false,
  "extra_ro": [],
  "extra_rw": [],
  "workspaces": [
    {
      "path": "/home/<user>/Projects/<code-repo>",
      "enabled": true,
      "with_agents": ["pi"],
      "allow_ssh": true,
      "allow_herdr": null,
      "allow_x11": null,
      "mask_gh": null,
      "extra_ro": [],
      "extra_rw": []
    },
    {
      "path": "/home/<user>/Projects/<paper-repo>",
      "enabled": true,
      "with_agents": [],
      "allow_ssh": true,
      "extra_ro": [
        { "path": "/home/<user>/Projects/<code-repo>", "enabled": true }
      ],
      "extra_rw": []
    }
  ]
}
```

- **Backward compatibility:** `read_state()` accepts `schema_version` `1` or `2` (decoding v1 with empty `workspaces`, rejecting unknown fields and positional JSON arrays as today); `save()` writes `schema_version: 2`. Existing `0600` file, `0700` directory, `O_NOFOLLOW`, and `protected_write_roots` invariants remain unchanged.
- **Validation:** Every `workspace.path` must be absolute, NUL-free, non-`$HOME`, and pass `validate_rw_target` on mutation. Every `with_agents` entry must name a known agent in `policy.jail.agents`. Every `extra_ro` / `extra_rw` entry undergoes the exact same `validate_extra_path` checks as global paths.
- **Deterministic matching & linked-worktree inheritance:**
  1. Canonicalize `workspace` first (so a symlink inside a trusted repo pointing to `/tmp/untrusted` never matches the trusted rule).
  2. Match enabled rules where `workspace == rule.path` or `workspace.starts_with(&rule.path)` (component boundary), picking the **single deepest (longest-path) match**.
  3. If no direct prefix matches, check `resolve_git_context(&workspace, Some(&home))`: if `workspace` is a verified host-created linked worktree (passing `git_context_at`'s existing two-way `.git` ↔ `common/worktrees/<name>/gitdir` proof), match the parent repository root (`common.parent()`) against enabled workspace rules. Forged `.git` files fail the two-way proof and receive zero elevation.
- **Precedence:**
  - `--strict` ignores global defaults, workspace rules, and `DOTFILES_JAIL_*` env vars.
  - Otherwise: `CLI flags > DOTFILES_JAIL_* env > matched workspace rule (tri-state Option<bool>, list union) > global defaults`.
  - Global `allow_ssh` and workspace `allow_ssh = Some(true)` map strictly to `SshAccess::Scoped` (never `Host`).
- **CLI & TUI surface:**
  - Extend `dotfiles agent jail` in [commands.rs](../../app/src/cli/commands.rs) with `workspace list|set|enable|disable|remove` (e.g., `dotfiles agent jail workspace set ~/Projects/<code-repo> --with-agent pi --allow-ssh`).
  - Update [agents.rs](../../app/src/tui/pages/agents.rs) to show global defaults (`strict` recommended), registered workspace rules (with `[missing]` path markers), and an explicit `[host-escape]` warning tag whenever `allow_herdr` is enabled globally or on a workspace.

### 4.5 Launch Observability and Offline Doctor Checks

1. **Interactive one-line startup summary (`stderr`):**
   - Emitted only when `--wrap <agent>` is set, `--dry-run` is false, and `std::io::stderr().is_terminal()` is true (never polluting headless `-p` pipes or JSON output).
   - Format example:
     - `[jail] strict · gh=ok`
     - `[jail] ws=<code-repo> +pi +ssh(scoped) · gh=ok`
     - `[jail] strict · gh=unset (run: GH_CONFIG_DIR=~/.config/gh-agent gh auth login --insecure-storage -p https)`
     - `[jail] ws=<repo> +herdr[host-escape] · gh=ok`
2. **Offline `dotfiles doctor` & `dotfiles agent status` additions ([doctor.rs](../../app/src/doctor.rs)):**
   - **Per-agent auth readiness (pure `stat`, zero network):** For each installed agent (`claude`, `codex`, `agy`, `pi`), check presence and `0600` mode of its `own_auth_files` (for `agy`, accept either `.gemini/antigravity-cli/antigravity-oauth-token` or `.gemini/oauth_creds.json`, reporting missing auth clearly in `dotfiles agent status` and `doctor`).
   - **Scoped compute SSH readiness (fail-open unless configured/referenced):** Inspect `~/.config/ssh-agent/id_ed25519` (mode `0600`, non-symlink) and `$XDG_RUNTIME_DIR/dotfiles-agent-ssh.sock` (live user-owned socket). Silent (`unset`) when neither key nor any `allow_ssh` override/workspace rule exists; warns when `allow_ssh` is configured in `overrides.json` but the key or socket is absent/unhealthy, or when key permissions are loose.
   - **Risk callout for `+herdr`:** Surface `[host-escape]` prominently on `+herdr` in TUI `Jail Defaults`, `dotfiles agent status`, and `dotfiles doctor` summary text without turning intentionally configured relaxations into fatal errors.
   - **Remote compute verification:** Keep remote compute health lightweight—rely on existing `dotfiles network herdr status -p` for SSH/Herdr reachability rather than building a multi-host agent-login aggregator.

### 4.6 One writer per task worktree (proposed enforcement)

**Scope:** Prevent accidental cross-task file writes, including writes before a
commit. A Git hook is too late. Workflow instructions are advisory; this
section proposes a host-side boundary, not a property of today's jail.

- Keep the primary checkout read-only or hidden for agent sessions, even on a
  feature branch. Allow inspection without creating a worktree. For writes, a
  trusted host launcher assigns a distinct linked worktree and branch at an
  agreed commit. Never migrate dirty files or silently fall back to the primary.
- Hold an exclusive writer lease for the canonical task worktree for the
  lifetime of the writing process tree. Refuse a competing writer. Do not
  infer ownership from a clean status, a path prefix or a Git backlink.
  Section 4.4 capability inheritance cannot grant a second write assignment.
- Restrict writable mounts to the assigned checkout and necessary task state.
  Mask sibling worktrees even beneath writable cache or companion mounts.
  The shared cache layout in §5.1 is not an isolation boundary. Reject
  overlapping grants and host-control capabilities for isolated sessions.
- Linked worktrees still share Git state. The current planner grants access
  to common objects, refs and logs. Before claiming isolation, keep shared
  refs and other checkouts' metadata read-only and perform authorized ref
  updates through a trusted host operation. Serialize primary integration
  separately and recheck the expected branch, tip and clean state.

**Acceptance:** In a disposable repository, leave staged, unstaged and
untracked changes in the primary checkout. Run two writers in separate task
worktrees. Verify normal edits and builds succeed, a second writer for either
task is rejected, and neither can change the primary, its index, sibling
files or protected refs (including via aliases). Repeat with a missing
assignment and after an interrupted task. Fail closed without deleting work.

---

## 5. Workflow and Skill Alignment

### 5.1 Shipyard Exchange Root and Channel Priority

Update [shipyard/SKILL.md](../../private_dot_agents/skills/shipyard/SKILL.md) and [shipyard/references/commands.md](../../private_dot_agents/skills/shipyard/references/commands.md) (plus the `/tmp/` mention in [academic-research/SKILL.md](../../private_dot_agents/skills/academic-research/SKILL.md)):

- **Unified exchange root:** Replace `REVIEW_DIR="/tmp/<topic>-review"` with:
  ```bash
  SHIPYARD_CACHE="${XDG_CACHE_HOME:-$HOME/.cache}/shipyard"
  REVIEW_DIR="$SHIPYARD_CACHE/<repo>-<topic>"
  ```
  Because `~/.cache` is in `common_rw_dirs`, `REVIEW_DIR` is simultaneously readable by Channel 1 in-cell workers, Channel 2 sibling panes (when used), and the human on the host (for reviewing `decisions.md` and running Channel 3 HITL Relay Pack commands).
- **External worktrees:** Give each writer a separate task checkout outside the primary tree (§4.6). Use `$SHIPYARD_CACHE/worktrees/<repo>/<slug>` only if sibling mounts are isolated. A verified Git backlink identifies a repository, not a grant of write access.
- **Security note on `~/.cache` sharing:** Because `~/.cache` is shared across jailed sessions (`common_rw_dirs`), never store secrets or tokens in `$REVIEW_DIR`, and remove review directories or worktrees only with explicit cleanup approval. (See Section 7 for whether a stricter per-workspace exchange path is warranted.)
- **Channel selection order:**
  1. **Channel 1 (Primary):** Direct headless `pi` inside the same `bwrap` cell (`--with-agent pi` via workspace rule). Zero host escape, shared `/tmp`, clean exit codes.
  2. **Channel 2 (Optional):** Sibling Herdr pane only when `HERDR_ENV=1` and the operator explicitly enabled local `allow_herdr`.
  3. **Channel 3 (Fail-closed fallback):** HITL Relay Pack written to `$REVIEW_DIR` (now directly visible on the host).

### 5.2 Single-Brain Dual-Repo Research Workflow

Extend [manuscript-ops.md](../../private_dot_agents/skills/academic-research/references/manuscript-ops.md) with the generic **local dual-repo + remote pure-compute** contract (zero personal host names in public docs; concrete host aliases stay in private `machines` references):

- **Local dual-repo co-location:** Keep both `~/Projects/<code-repo>` and `~/Projects/<paper-repo>` on the primary desktop host. Bind `<paper-repo>`'s workspace rule to `extra_ro = ["~/Projects/<code-repo>"]` so drafting agents can verify metrics, scripts, and `git_sha` locally without mutating code.
- **Git-first code discipline to `<compute-host>`:** Edit, test, and run Shipyard locally on the primary host; push code branches (e.g., `exp/<topic>`) to the remote Git origin; pull cleanly (`git pull --ff-only`) on `<compute-host>` before launching experiments so every run logs a clean, reproducible `git_sha` (no dirty-tree drift between hosts).
- **Persistent observable execution on `<compute-host>`:** Launch and monitor long runs via `herdr --machine <compute-host>` (combined with Slurm `sbatch`/`sdebug` on cluster hosts). The human can inspect or attach to those remote panes directly from the Herdr sidebar on either the desktop or portable client.
- **Artifact return path:** Commit compact summaries (`results/**/summary.json`) and curated publication figures to `<code-repo>`, or pull heavier artifacts/intermediate plots on demand via a non-multiplexed `*-bulk` SSH alias (`ControlPath none`) with `rsync` so bulk transfers never stall interactive SSH/Herdr sessions. Heavy checkpoints, datasets, and raw videos remain solely on `<compute-host>` storage (indexed by `storage_manifest.json`).

---

## 6. Phased Rollout and Verification Plan

Split implementation into three orthogonal, independently revertible slices (aligned with the [review table for independence](../refactor-roadmap.md#review-table-for-independence)):

| Slice | Scope | Key files | Verification gates |
| :---: | --- | --- | --- |
| **Slice 1 · Sandbox Core & Scoped SSH** | Canonical socket env rewriting (`SSH_AUTH_SOCK`, `HERDR_SOCKET_PATH`), fail-closed `SshAccess::{None, Scoped, Host}`, `herdr/client` RO mount, `agy` `own_auth_files` + `.config/ssh-agent` masks, `--with-agent <agent>`, TTY startup summary, `dotfiles-agent-ssh.service` template. | [policy.toml](../../.chezmoidata/policy.toml), [policy.rs](../../app/src/jail/policy.rs), [plan.rs](../../app/src/jail/plan.rs), [mod.rs](../../app/src/jail/mod.rs), [alma-server-sandbox](../../app/runtime/alma-server-sandbox), `private_dot_config/systemd/user/dotfiles-agent-ssh.service`, [check_agent_jail.py](../../tests/check_agent_jail.py) | `mise run app:check`, `mise run check`, unit + `bwrap` integration tests covering symlinked socket rewrite, fail-closed missing `dotfiles-agent-ssh.sock`, `herdr/client` RO visibility, `--with-agent pi` atomic auth write, and `agy` auth masking under `--agent pi`. |
| **Slice 2 · Workspace Rules (`v2`) & Diagnostics** | `overrides.json` schema v2 (v1 compat), longest-prefix + verified linked-worktree matching, `dotfiles agent jail workspace` CLI, TUI `Agents` updates + `[host-escape]` badge, offline per-agent auth & scoped SSH checks in `doctor` / `agent status`. | [model.rs](../../app/src/model.rs), [overrides.rs](../../app/src/jail/overrides.rs), [commands.rs](../../app/src/cli/commands.rs), [doctor.rs](../../app/src/doctor.rs), [agents.rs](../../app/src/tui/pages/agents.rs) | `mise run app:check`, `mise run check`, dual-profile TUI render tests, symlink-escape & forged-`.git` negative tests on workspace rule matching, v1→v2 upgrade & malformed-v2 fail-closed tests. |
| **Slice 3 · Workflow & Skill Alignment** | Shipyard `$XDG_CACHE_HOME/shipyard` exchange root & external worktrees, Channel 1 priority, `academic-research` local-dual-repo + remote-compute contract, operator runbook notes (private overlay updated separately). | [shipyard/SKILL.md](../../private_dot_agents/skills/shipyard/SKILL.md), [shipyard/references/commands.md](../../private_dot_agents/skills/shipyard/references/commands.md), [academic-research/SKILL.md](../../private_dot_agents/skills/academic-research/SKILL.md), [manuscript-ops.md](../../private_dot_agents/skills/academic-research/references/manuscript-ops.md) | `mise run check` (`check_repo_invariants.py` link & public-independence checks) + live UAT: `agy` in `<code-repo>` invoking headless `pi` and `herdr --machine <compute-host> status` with `allow_herdr = false` and global `overrides.json = strict`. |

---

## 7. Open Questions for Review (`TBD`)

The following design edges are intentionally surfaced for multi-agent / adversarial review before implementation:

1. **Blast radius of `~/.cache/shipyard/` across concurrent sandboxes:**
   - Because `.cache` is in `common_rw_dirs`, an untrusted repository running in Ring 0 (`strict`) can also read/write `~/.cache/shipyard/`. Should `REVIEW_DIR` stay under `~/.cache/shipyard/` (simple, works for HITL + Channel 2, keep secrets out of diffs) OR should `dotfiles jail` hide `~/.cache/shipyard` by default (`hide_home_dirs`) and mount only a workspace-scoped subdirectory (or keep Channel 1 reviews in private `/tmp` and write to `~/.cache/shipyard/` only on Channel 2/3)?
2. **External worktree privilege inheritance (`git_context_at` provenance):**
   - Inheriting a repo's workspace rule when running inside a verified two-way linked worktree (e.g., `~/.cache/shipyard/worktrees/<repo>/<slug>`) is convenient for repos that forbid nested `.worktrees/`. Is two-way `.git` ↔ `common/worktrees/<name>/gitdir` verification sufficient against forged worktrees, or should workspace rules require explicit path prefixes only?
3. **Scoped SSH service (`dotfiles-agent-ssh.service`) vs. OpenSSH `ssh-add -h` destination constraints:**
   - Is host-level authorization (installing the dedicated public key *only* in compute hosts' `authorized_keys`) sufficient as the primary cryptographic boundary, with optional `~/.config/ssh-agent/destinations` (`ssh-add -h`) as defense-in-depth—or should destination constraints be mandatory when `~/.config/ssh-agent/id_ed25519` is loaded?
4. **Live `herdr --machine` write expectations inside `agent-jail`:**
   - Before locking Slice 1, verify empirically whether `herdr --machine <host> agent list|prompt|read` and `herdr pane ...` require any writable state under `~/.local/state/herdr/` or `~/.cache/herdr/` (e.g., client logs or manifest cache), or whether read-only `~/.local/state/herdr/client` + writable `~/.cache` is completely sufficient.
5. **CLI ergonomics for `--allow-ssh` vs. `--allow-host-ssh` on public single-machine installs:**
   - For a first-time public `dotfiles` user who has not created `~/.config/ssh-agent/id_ed25519`, failing closed on `--allow-ssh` with a clear setup command + `--allow-host-ssh` pointer maximizes security against prompt injection. Should the error message also provide a one-command bootstrap helper (`dotfiles agent ssh-init`), or stay as concise manual `ssh-keygen` + `systemctl --user enable --now dotfiles-agent-ssh.service` instructions (matching `gh-agent`'s manual setup in [README.md](../../README.md))?
6. **Remote compute host Git pull authentication:**
   - Under the Git-first workflow, `<compute-host>` runs `git pull --ff-only` for private `<code-repo>` updates pushed from `<anchor-host>`. Confirm whether `<compute-host>` uses a read-only GitHub deploy key or its own scoped `gh-agent` read token, and whether `dotfiles doctor` on compute hosts needs any hint for it.
