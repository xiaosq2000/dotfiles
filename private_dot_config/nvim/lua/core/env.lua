--- Environment facts that plugin specs branch on.
--- Computed once so specs stay declarative.
local M = {}

--- True when nvim is running as Herdr's pane-scoped scrollback overlay pager.
M.herdr_scrollback = vim.env.HERDR_SCROLLBACK_PAGER == "1"

--- True when nvim is running as Kitty's overlay scrollback pager (dotfiles_bridge.py).
M.kitty_scrollback = vim.env.DOTFILES_SCROLLBACK_PAGER == "1" and vim.env.DOTFILES_SCROLLBACK_BACKEND == "kitty"

--- True when nvim is acting as a transient scrollback pager, where most of the
--- editing stack is dead weight and some of it actively breaks the pager UI.
M.scrollback_pager = M.herdr_scrollback or M.kitty_scrollback

--- True when nvim runs inside dotfiles' `agent-jail` sandbox, where
--- `~/.config/nvim` and `~/.local/share/nvim` are mounted read-only while
--- `$HOME` (`~/.local/state/nvim`, `~/.cache/nvim`) stays ephemeral tmpfs.
M.in_agent_jail = vim.env.DOTFILES_AGENT_JAIL == "1"

--- Derived runtime capabilities consumed by plugin specs and lazy.nvim so
--- read-only / jailed rules live in one place.
M.can_mutate_runtime = not M.scrollback_pager and not M.in_agent_jail
M.can_persist_global_state = not M.scrollback_pager and not M.in_agent_jail
M.can_elevate_privs = not M.scrollback_pager and not M.in_agent_jail

--- Multiplexer ownership for <C-hjkl> pane navigation and OSC 52 clipboard.
--- A nested tmux or Herdr pane owns its splits before Kitty does.
M.in_tmux = vim.env.TMUX ~= nil
M.in_herdr = vim.env.HERDR_ENV == "1" and not M.in_tmux
M.in_kitty = vim.env.KITTY_WINDOW_ID ~= nil and not M.in_tmux and not M.in_herdr

return M
