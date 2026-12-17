--- Unified <C-hjkl> navigation across Neovim splits, tmux, Herdr panes, and Kitty windows.
--- Pairs with ~/.config/kitty/dotfiles_bridge.py (in-process Kitty kitten) and
--- ~/.local/libexec/dotfiles/herdr-nav-plugin (Herdr plugin_action).
local env = require("core.env")

local M = {}

local DIRECTIONS = {
	{
		lhs = "<C-h>",
		vim = "h",
		herdr = "left",
		kitty = "left",
		desc = "Navigate left (split/pane/window)",
	},
	{
		lhs = "<C-j>",
		vim = "j",
		herdr = "down",
		kitty = "bottom",
		desc = "Navigate down (split/pane/window)",
	},
	{
		lhs = "<C-k>",
		vim = "k",
		herdr = "up",
		kitty = "top",
		desc = "Navigate up (split/pane/window)",
	},
	{
		lhs = "<C-l>",
		vim = "l",
		herdr = "right",
		kitty = "right",
		desc = "Navigate right (split/pane/window)",
	},
}

local function socket_pointer_path()
	local runtime_dir = vim.env.XDG_RUNTIME_DIR
	if runtime_dir and runtime_dir ~= "" then
		return runtime_dir .. "/dotfiles-kitty-socket"
	end
	local state_home = vim.env.XDG_STATE_HOME
		or (vim.fn.expand("~") .. "/.local/state")
	return state_home .. "/dotfiles/kitty-socket"
end

--- Read the live Kitty listen_on address published by dotfiles_bridge.py when
--- it was touched within `max_age_s` seconds and its Unix socket still exists.
---@param max_age_s number?
---@param pointer_path string?
---@return string?
function M.read_fresh_kitty_socket(max_age_s, pointer_path)
	local path = pointer_path or socket_pointer_path()
	local st = vim.uv.fs_stat(path)
	if not st or not st.mtime then
		return nil
	end
	if max_age_s and (os.time() - st.mtime.sec) > max_age_s then
		return nil
	end
	local ok, lines = pcall(vim.fn.readfile, path)
	if not ok or type(lines) ~= "table" or not lines[1] then
		return nil
	end
	local listen_on = vim.trim(lines[1])
	if listen_on == "" then
		return nil
	end
	local unix_path = listen_on:match("^unix:(.+)$")
	if unix_path and not vim.uv.fs_stat(unix_path) then
		return nil
	end
	return listen_on
end

local function is_executable_file(path)
	if type(path) ~= "string" or path == "" then
		return false
	end
	local st = vim.uv.fs_stat(path)
	return st ~= nil and st.type == "file" and vim.fn.executable(path) == 1
end

--- Resolve a live executable `herdr` binary, rejecting stale daemon paths such
--- as `/proc/self/exe` "... (deleted)" values inherited from long-lived servers.
---@param preferred string?
---@return string
function M.resolve_herdr_bin(preferred)
	local candidates = {}
	if preferred and preferred ~= "" then
		table.insert(candidates, preferred)
	end
	if vim.env.HERDR_BIN_PATH and vim.env.HERDR_BIN_PATH ~= "" then
		table.insert(candidates, vim.env.HERDR_BIN_PATH)
	end
	local home = vim.env.HOME
	if home and home ~= "" then
		table.insert(candidates, home .. "/.local/bin/herdr")
	end
	for _, candidate in ipairs(candidates) do
		if is_executable_file(candidate) then
			return candidate
		end
	end
	return "herdr"
end

local function focus_kitty_neighbor(kitty_dir, sock)
	local cmd = { "kitten", "@" }
	if sock and sock ~= "" then
		table.insert(cmd, "--to")
		table.insert(cmd, sock)
	end
	table.insert(cmd, "focus-window")
	table.insert(cmd, "--match")
	table.insert(cmd, "neighbor:" .. kitty_dir)
	vim.system(cmd)
end

local function navigate(dir)
	local before = vim.api.nvim_get_current_win()
	vim.cmd(vim.v.count1 .. "wincmd " .. dir.vim)
	if vim.api.nvim_get_current_win() ~= before then
		return
	end

	if env.in_tmux then
		local flags = { h = "-L", j = "-D", k = "-U", l = "-R" }
		vim.system({ "tmux", "select-pane", flags[dir.vim] })
		return
	end

	if env.in_kitty then
		local sock = M.read_fresh_kitty_socket(60) or vim.env.KITTY_LISTEN_ON
		focus_kitty_neighbor(dir.kitty, sock)
		return
	end

	if env.in_herdr then
		local herdr_bin = M.resolve_herdr_bin()
		local cmd = { herdr_bin, "pane", "focus" }
		local pane_id = vim.env.HERDR_PANE_ID
		if pane_id and pane_id ~= "" then
			table.insert(cmd, "--pane")
			table.insert(cmd, pane_id)
		end
		table.insert(cmd, "--direction")
		table.insert(cmd, dir.herdr)
		vim.system(cmd, { text = true }, function(res)
			if res.code ~= 0 then
				return
			end
			if (res.stdout or ""):find('"changed"%s*:%s*false') then
				vim.schedule(function()
					-- Only bounce out to local Kitty when this keypress arrived from
					-- local Kitty's dotfiles_bridge.py within the last 2 seconds.
					local sock = M.read_fresh_kitty_socket(2)
					if sock then
						focus_kitty_neighbor(dir.kitty, sock)
					end
				end)
			end
		end)
	end
end

function M.setup()
	if
		env.scrollback_pager or not (env.in_tmux or env.in_herdr or env.in_kitty)
	then
		return
	end

	if env.in_tmux then
		vim.keymap.set("n", "<C-\\>", function()
			vim.system({ "tmux", "select-pane", "-l" })
		end, { silent = true, desc = "Navigate to previous pane" })
	end

	for _, dir in ipairs(DIRECTIONS) do
		vim.keymap.set("n", dir.lhs, function()
			navigate(dir)
		end, { silent = true, desc = dir.desc })
	end
end

return M
