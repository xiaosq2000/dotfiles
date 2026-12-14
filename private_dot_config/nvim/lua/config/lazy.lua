-- Bootstrap lazy.nvim
local env = require("core.env")
local lazypath = vim.fn.stdpath("data") .. "/lazy/lazy.nvim"
if not vim.uv.fs_stat(lazypath) then
	-- Skip cloning in read-only sandboxes or scrollback pagers instead of
	-- failing and blocking on getchar().
	if not env.can_mutate_runtime then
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

require("lazy").setup({
	-- `import` does not recurse: every plugins/ subdirectory needs its own entry.
	spec = {
		{ import = "plugins.ui" },
		{ import = "plugins.editor" },
		{ import = "plugins.lsp" },
		{ import = "plugins.lang" },
		{ import = "plugins.tools" },
	},
	-- Never clone missing plugins, fetch updates, or watch config when runtime
	-- mutation is disabled (agent-jail or scrollback pager).
	install = { missing = env.can_mutate_runtime },
	checker = { enabled = env.can_mutate_runtime, notify = false },
	change_detection = { enabled = env.can_mutate_runtime, notify = false },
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
