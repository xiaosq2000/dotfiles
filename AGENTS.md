# Agent guide

This repository is the [chezmoi](https://www.chezmoi.io/) source for the user's
dotfiles, applied to five machines. Its usual home is `~/.local/share/chezmoi`,
and `chezmoi source-path` prints it. [README.md](README.md) explains the layout
and daily use. This file lists what an agent has to know before changing
anything, because several mistakes here are silent or public.

## The source tree is not the home directory

chezmoi renders the files here into `~`. Editing `~/.zshrc` changes nothing in
this repository, and the next `chezmoi apply` overwrites the edit. Change the
source, then run `chezmoi diff` to see what would happen in `~`.

File names carry attributes, and the order matters:

| Prefix or suffix | Meaning |
| --- | --- |
| `dot_` | a leading `.` in the target name |
| `private_` | mode 0600 for a file, 0700 for a directory |
| `executable_` | the executable bit |
| `encrypted_` | age ciphertext, decrypted on apply; always `encrypted_private_`, because `private_encrypted_` is silently left unmanaged |
| `.tmpl` | a Go template, rendered on apply |
| `run_onchange_before_` and `run_onchange_after_` | scripts that run when their rendered text changes |

Some files have no target in `~`. `.chezmoidata/*.toml`, `.chezmoiignore`,
`.chezmoiexternal.toml` and `.chezmoi.toml.tmpl` are read by chezmoi and never
deployed, so edit them in the source tree directly. `chezmoi edit` cannot reach
them.

A file at the root that is repository infrastructure, such as `README.md`,
`docs/`, `cli/`, `tests/`, `mise.toml`, this file and `CLAUDE.md`, needs an
entry in `.chezmoiignore`, or chezmoi deploys it into `~`. Names starting with
`.`, such as `.github` and `.gitattributes`, are skipped by chezmoi on their own.

Per-machine behaviour is a lookup in `.chezmoidata/machines.toml`, keyed by the
`machine` answer given at `chezmoi init`, never by the hostname. Run
`dotfiles machine` to see the current entry. Software comes from the bundles in
`.chezmoidata/tools.toml`: pixi packages, `mise` CLIs in
`.chezmoidata/mise.toml` (following upstream `latest`, `node` on `lts`),
and GUI/font/plugin downloads from `.chezmoidata/downloads.toml` that
`dotfiles fetch` installs. A `pixi global install` by hand is undone by the next
apply.

## The repository is public

Anything secret lives in an `encrypted_*` file. That covers `~/.ssh/config` and
the machine pages of the `machines` skill. Addresses, account names, private
domains and tokens are secret, so keep them out of plaintext files, commit
messages and pull request text as well. The filesystem paths in
`machines.toml` are the one deliberate exception; `docs/secrets.md` explains
why.

`chezmoi edit` opens an interactive editor, so an agent works on encrypted files
this way instead:

```sh
chezmoi cat ~/.ssh/config                        # read the plaintext
# edit the deployed file in ~, then:
chezmoi re-add ~/.ssh/config                     # re-encrypts; keeps encrypted_
chezmoi add --encrypt ~/path/to/new-secret-file  # a new encrypted file
```

Never write plaintext into the source tree, even for a moment, and never
`chezmoi add` a secret without `--encrypt`. The `check-encrypted` pre-commit
hook refuses both under the protected directories, but only in a clone where
`pre-commit install` has run.
`.chezmoiscripts/run_onchange_after_08-source-repo.sh.tmpl` does that on every
machine with pre-commit.

A new encrypted target needs two more changes:

1. An entry in the no-key block at the end of `.chezmoiignore`. Without it, a
   machine with no key aborts its whole apply at that file. CI catches this.
2. If it sits in a new directory, add that directory to `protected_source_dirs`
   in `.chezmoidata/policy.toml` (read by both `.github/scripts/check-encrypted.sh`
   and `.github/scripts/check-secrets.py`).

Agents cannot read ssh private keys or the age identity. A hook and each
agent's own read rules refuse any call that could read one, as `docs/secrets.md`
explains. A shell command may still use an ssh key by name, as in `ssh -i`, or
list it with `ls`. If a call is refused, the guard is working, not broken: ask
the user instead of finding another route to the file.

In a clone where the key is present, `git diff` shows `.age` files decrypted
through the `age` diff driver in `.gitattributes`. Difftastic (`git dft`) is
opt-in because external diff tools bypass text-conversion drivers (checked on
2026-11-19). On GitHub the files stay ciphertext. The vps has no key and never
will.

## Checking a change

Checked on 2026-11-22.

```sh
chezmoi diff                          # what apply would change in ~
chezmoi apply && chezmoi verify
dotfiles doctor                       # host health, drift, secrets, tools, agents, sandbox, and system/
mise run check                        # pre-commit + full tests/ suite
mise run cli-check                    # Rust clippy + unit tests for cli/
mise run build-cli                    # compile cli/target/release/dotfiles (mise manages the installed CLI)
```

To check a change without touching `~`, for example from a git worktree, point
chezmoi at the other source tree:

```sh
chezmoi --source "$PWD" diff
chezmoi --source "$PWD" cat ~/.zshrc
chezmoi --source "$PWD" managed
```

### Worktrees go beside the source tree, never inside it

chezmoi reads the whole source directory, not only what it deploys.
`.chezmoiignore` decides what lands in `~`, but it does not stop chezmoi from
reading a nested `.chezmoidata`, whose values then merge into the template
data. A git worktree is a full second copy of the repository, so a checkout of
an older branch inside the source tree can quietly replace the machine
definitions. On 2026-09-23, with two worktrees under `.worktrees/`,
`chezmoi data` gave the workstation an older branch's ten bundles instead of
main's thirteen, plus keys main had dropped. The files rendered that day still
used main's data, so the fault showed only in `chezmoi data`; do not count on
that.

Put worktrees next to the source tree, or under `/tmp`:

```sh
git worktree add ../chezmoi-<name> <branch>        # run in the source tree
git worktree move <nested-path> ../chezmoi-<name>  # rescue a nested one
```

The `.gitignore` entries for `.worktrees/` and `.*/worktrees/` only keep a
nested checkout out of commits; they do not make it safe. An agent tool that
creates worktrees inside the repository, for example under `.claude/worktrees/`,
has the same problem. This prints nothing when the source tree is clean:

```sh
find "$(chezmoi source-path)" -mindepth 2 -name .chezmoidata -not -path '*/.git/*'
```

chezmoi never downloads applications or fonts; `dotfiles-fetch` does, into
`~/.local/opt/dotfiles` and `~/.local/share/fonts/dotfiles`, and nothing else
writes there. Keep it that way, and do not give chezmoi a file that another
program also writes: `kitten ssh` rewrites `~/.terminfo` on every connection,
and chezmoi would then stop a non-interactive apply to ask about the change.
`python3 tests/check_fetch.py` tests `dotfiles-fetch` in seconds.

CI in `.github/workflows/ci.yml` has three jobs, plus
`.github/workflows/release-cli.yml` for `cli-v*` static musl releases
(`linux-amd64` and `linux-arm64`):

- `checks`: pre-commit hooks, excluding the local Gitleaks scan, plus
  `python3 -m unittest tests.test_suite.UnitChecks -v`.
- `cli`: `cargo clippy --all-targets -- -D warnings`, `cargo test`, and
  `zsh -n` verification of generated completions for `cli/`.
- `smoke`: `python3 -m unittest tests.test_suite.ChezmoiChecks -v`, then apply
  and verify in a clean container with no key or software bundles. Skip external
  theme downloads.

Keep CI focused on installation failures and secret protection. Configuration
changes do not require new tests. Do not repeat package versions, key bindings,
colours, descriptions, or migration history in assertions. Add a behavioral test
only when it protects logic that the existing checks do not cover.

A run script must not fail the apply over a missing optional tool. It warns and
exits 0. This matters most for `before` scripts, where a non-zero exit stops the
apply before any file is written.

## Files outside ~

Checked on 2026-11-29. `system/<bundle>/` (for shared bundle hosts such as
`system/desktop/`) and `system/<machine>/` (which overrides shared paths) hold
root-owned files at their paths under `/`.
`.chezmoiscripts/run_after_80-system-files.sh.tmpl` is the single execution
engine on personal hosts with `sudo = true` and `manageSystem = true` (`laptop`
and `workstation`; shared lab servers like `imrl` manage `/` in `lab-infra`):
it installs differing files, prunes obsolete files via the managed-file manifest
(`/var/lib/dotfiles/managed-system-files`) and `.chezmoidata/system.toml`,
installs missing `[system_packages.*]` from `.chezmoidata/tools.toml`, reloads
affected daemons, and rebuilds initramfs (`update-initramfs -u -k all`, falling
back to `dracut`) when `/etc/udev/rules.d/`, `/etc/modprobe.d/`, or
`/etc/dracut.conf.d/` changes.

Run `dotfiles sync` as the normal user (never `sudo dotfiles`): on an
interactive terminal outside `agent-jail`/CI it prints the `/` plan, calls
`sudo -v` once only when `/` changes are pending, runs `chezmoi apply`, and
verifies convergence. An agent's `chezmoi apply` or `dotfiles sync` never
prompts for `sudo` and only lists pending `/` changes, so ask the user to run
`dotfiles sync` (or `sudo -v && chezmoi apply`).

- chezmoi's name prefixes do not apply there. Files install verbatim as root,
  0755 if executable in git, else 0644.
- Internal helpers live under `/usr/local/libexec/` (root) and
  `~/.local/libexec/dotfiles/` (user), not `sbin/` or `~/.local/bin/`; user
  entry points converge on `dotfiles host`.
- Keep every file world-readable, because the comparison and `dotfiles doctor`
  run as the user.
- Removing or renaming a file under `system/` is pruned automatically on the
  next privileged `dotfiles sync` / `chezmoi apply` via
  `/var/lib/dotfiles/managed-system-files`, gated by
  `system_policy.allowed_prune_prefixes` in `.chezmoidata/system.toml`. Add any
  new root directory prefix to `allowed_prune_prefixes` (enforced by CI).
- Do not track a file a program rewrites: `/etc/udev/rules.d/61-dgpu-display-off.rules`
  (dGPU setting), `/var/lib/dotfiles/battery-full` (persistent 100% battery
  override), and `/var/lib/dotfiles/managed-system-files` (reconciliation
  manifest) are runtime state, not tracked source files.

## Commits and writing

Commit messages follow Conventional Commits, and the commit-msg hook enforces
it. `git log --oneline` shows the scopes in use, such as `feat(zsh)`,
`fix(secrets)` and `docs(todo)`.

Comments and documents here explain why, in full sentences, and date any fact
that can go stale ("checked on 2026-09-21"). Match that. Say what was verified
and what was assumed.

Documents under `docs/` say what to do next. History belongs in git: keep a past
event only as a caveat that changes what someone would do, and delete a todo
entry once it is done.

## Instructions for every agent, in every project

[private_dot_agents/AGENTS.md](private_dot_agents/AGENTS.md) holds the user's preferences that
apply in every project. It deploys to `~/.agents/AGENTS.md`, and `symlink_`
entries link it as `~/.claude/CLAUDE.md`, `~/.codex/AGENTS.md`,
`~/.gemini/AGENTS.md` and `~/.pi/agent/AGENTS.md` on `dev` machines.
Each agent loads it at session start. This file adds what is specific to this
repository.

A preference that holds everywhere goes there. A rule about this repository
goes here, and a fact about a machine goes in the `machines` skill. None of
these belongs in one agent's private memory, because the next agent to work
here may be another agent, on another machine.

## Where things are written down

| Topic | Place |
| --- | --- |
| Install, daily use, themes, bundles | [README.md](README.md) |
| Unified Rust CLI and Ratatui TUI | [cli/Cargo.toml](cli/Cargo.toml) |
| Encryption design, `agent-jail`, key handling | [docs/secrets.md](docs/secrets.md) |
| Open work | [docs/todo.md](docs/todo.md) |
| Shell setup constraints | [dot_sh_utils/CAVEATS.md](dot_sh_utils/CAVEATS.md) |
| Preferences for every project | [private_dot_agents/AGENTS.md](private_dot_agents/AGENTS.md), deployed as `~/.agents/AGENTS.md` |
| Shared agent skills | [private_dot_agents/skills/README.md](private_dot_agents/skills/README.md) |
| Facts about each machine | the `machines` skill, at `~/.agents/skills/machines` where the key is |
