# dotfiles (chezmoi source tree)

- Public repository: never commit secrets, private hosts, account names, or tokens in plaintext.
- Edit source files here, never `~`; put git worktrees outside this tree (`../` or `/tmp`).
- Never prompt for `sudo`; ask the user to run `dotfiles sync` for `system/` changes.
- Follow the [app direction](README.md#app-direction). Do not bump versions, tag, or publish a release unless explicitly asked.
- Verify changes with `mise run check` and `mise run cli-check`.
