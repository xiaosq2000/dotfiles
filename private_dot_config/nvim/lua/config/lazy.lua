-- Bootstrap lazy.nvim
local env = require("core.env")
local lazypath = vim.fn.stdpath("data") .. "/lazy/lazy.nvim"
if not vim.uv.fs_stat(lazypath) then
	-- Inside agent-jail, stdpath("data") is mounted read-only; skip cloning
	-- instead of failing and blocking on getchar().
	if env.in_agent_jail then
		return
	end
	local lazyrepo = "https://github.com/folke/lazy.nvim.git"
	local out = vim.fn.system({
		"git",
		"clone",
		"--filter=blob:none",
		"--branch=stable",
		lazyrepo,
		lazypath,
	})
	if vim.v.shell_error ~= 0 then
		vim.api.nvim_echo({
			{ "Failed to clone lazy.nvim:\n", "ErrorMsg" },
			{ out, "WarningMsg" },
			{ "\nPress any key to exit..." },
		}, true, {})
		vim.fn.getchar()
		os.exit(1)
	end
end
vim.opt.rtp:prepend(lazypath)

local read_only_env = env.scrollback_pager or env.in_agent_jail

require("lazy").setup({
	-- `import` does not recurse: every plugins/ subdirectory needs its own entry.
	spec = {
		{ import = "plugins.ui" },
		{ import = "plugins.editor" },
		{ import = "plugins.lsp" },
		{ import = "plugins.lang" },
		{ import = "plugins.tools" },
	},
	-- Never clone missing plugins, fetch updates, or watch config in RO sandboxes.
	install = { missing = not env.in_agent_jail },
	checker = { enabled = not read_only_env, notify = false },
	change_detection = { enabled = not read_only_env, notify = false },
	rocks = { enabled = false },
	performance = {
		rtp = {
			disabled_plugins = {
				"gzip",
				"netrwPlugin",
				"tarPlugin",
				"tohtml",
				"tutor",
				"zipPlugin",
			},
		},
	},
})
