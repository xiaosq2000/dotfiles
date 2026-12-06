--- Seamless <C-hjkl> movement between Neovim splits and surrounding Herdr panes.
--- Pairs with the dotfiles.herdr-nav Herdr plugin (~/.local/libexec/dotfiles/herdr-nav-plugin),
--- which forwards <C-hjkl> into Neovim whenever vim/nvim owns the foreground process group.
local env = require("core.env")

local M = {}

local DIRECTIONS = {
	{ lhs = "<C-h>", vim = "h", herdr = "left", desc = "Navigate left (split or Herdr pane)" },
	{ lhs = "<C-j>", vim = "j", herdr = "down", desc = "Navigate down (split or Herdr pane)" },
	{ lhs = "<C-k>", vim = "k", herdr = "up", desc = "Navigate up (split or Herdr pane)" },
	{ lhs = "<C-l>", vim = "l", herdr = "right", desc = "Navigate right (split or Herdr pane)" },
}

local function navigate(vim_dir, herdr_dir)
	local before = vim.api.nvim_get_current_win()
	vim.cmd(vim.v.count1 .. "wincmd " .. vim_dir)
	if vim.api.nvim_get_current_win() ~= before then
		return
	end

	local herdr_bin = vim.env.HERDR_BIN_PATH or "herdr"
	local cmd = { herdr_bin, "pane", "focus" }
	local pane_id = vim.env.HERDR_PANE_ID
	if pane_id and pane_id ~= "" then
		table.insert(cmd, "--pane")
		table.insert(cmd, pane_id)
	end
	table.insert(cmd, "--direction")
	table.insert(cmd, herdr_dir)
	vim.system(cmd)
end

function M.setup()
	if not env.in_herdr or env.scrollback_pager then
		return
	end

	for _, dir in ipairs(DIRECTIONS) do
		vim.keymap.set("n", dir.lhs, function()
			navigate(dir.vim, dir.herdr)
		end, { silent = true, desc = dir.desc })
	end
end

return M
