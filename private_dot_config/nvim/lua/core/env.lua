--- Environment facts that plugin specs branch on.
--- Computed once so specs stay declarative.
local M = {}

--- True when nvim is running as kitty's scrollback pager.
M.kitty_scrollback = vim.env.KITTY_SCROLLBACK_NVIM == "true"

--- True when nvim is running as Herdr's pane-scoped scrollback pager popup.
M.herdr_scrollback = vim.env.HERDR_SCROLLBACK_PAGER == "1"

--- True when nvim is acting as a transient scrollback pager, where most of the
--- editing stack is dead weight and some of it actively breaks the pager UI.
M.scrollback_pager = M.kitty_scrollback or M.herdr_scrollback

--- Multiplexer ownership for <C-hjkl> pane navigation.
--- A nested tmux or Herdr pane inside kitty owns the splits, so it wins <C-hjkl>.
M.in_tmux = vim.env.TMUX ~= nil
M.in_herdr = vim.env.HERDR_ENV == "1" and not M.in_tmux
M.in_kitty = vim.env.KITTY_WINDOW_ID ~= nil and not M.in_tmux and not M.in_herdr

return M
