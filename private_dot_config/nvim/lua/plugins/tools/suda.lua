-- Read and write root-owned files over sudo.
return {
	"lambdalisue/vim-suda",
	cond = require("core.env").can_elevate_privs,
	event = { "BufReadPre", "BufNewFile" },
	cmd = { "SudaRead", "SudaWrite" },
	init = function()
		vim.g.suda_smart_edit = 1
	end,
}
