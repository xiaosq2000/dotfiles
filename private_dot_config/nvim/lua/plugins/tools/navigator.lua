-- Seamless <C-hjkl> movement between nvim splits and tmux panes (e.g. on
-- clusters like sicc). Inside Herdr and Kitty, core.nav + dotfiles_bridge.py
-- own 3-layer <C-hjkl> navigation directly without external plugins.
local env = require("core.env")

return {
	{
		"christoomey/vim-tmux-navigator",
		cond = env.in_tmux and not env.scrollback_pager,
		cmd = {
			"TmuxNavigateLeft",
			"TmuxNavigateDown",
			"TmuxNavigateUp",
			"TmuxNavigateRight",
			"TmuxNavigatePrevious",
		},
		keys = {
			{ "<c-h>", "<cmd>TmuxNavigateLeft<cr>", desc = "Navigate left" },
			{ "<c-j>", "<cmd>TmuxNavigateDown<cr>", desc = "Navigate down" },
			{ "<c-k>", "<cmd>TmuxNavigateUp<cr>", desc = "Navigate up" },
			{ "<c-l>", "<cmd>TmuxNavigateRight<cr>", desc = "Navigate right" },
			{
				"<c-\\>",
				"<cmd>TmuxNavigatePrevious<cr>",
				desc = "Navigate to previous pane",
			},
		},
	},
}
