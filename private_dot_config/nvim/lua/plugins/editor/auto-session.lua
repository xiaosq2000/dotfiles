local env = require("core.env")

return {
	"rmagatti/auto-session",
	cond = env.can_persist_global_state,
	lazy = false,
	---enables autocomplete for opts
	---@module "auto-session"
	---@type AutoSession.Config
	opts = {
		allowed_dirs = { "~/Projects/*" },
		lazy_support = true,
		-- log_level = "debug",
	},
	init = function()
		vim.o.sessionoptions =
			"blank,buffers,curdir,folds,help,tabpages,winsize,winpos,terminal,localoptions"
	end,
}
