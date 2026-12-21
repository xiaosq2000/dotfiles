# dotfiles (chezmoi source tree)

- Public repository: never commit secrets, private hosts, account names, or tokens in plaintext.
- Edit source files here, never `~`; put git worktrees outside this tree (`../` or `/tmp`).
- Never prompt for `sudo`; ask the user to run `dotfiles sync` for `system/` changes.
- Follow [App direction](README.md#app-direction). For architecture, template, TUI, reconcile, or packaging changes, check the current milestone and review table in [docs/refactor-roadmap.md](docs/refactor-roadmap.md).
- Keep shared code, runtime scripts, and templates free of new personal host names, organization names, private paths, or assumptions that `app/` or encrypted files exist in every source tree.
- Keep security fail-closed (never bypass sandboxing, privacy masking, upgrade locks, or prune allowlists) and optional features fail-open (missing `sudo`, desktop, credentials, or add-ons must not block basic setup).
- Do not bump versions, tag, or publish a release unless explicitly asked.
- Verify changes with `mise run app:check` and `unset DOTFILES_APP_BIN && mise run check`.
