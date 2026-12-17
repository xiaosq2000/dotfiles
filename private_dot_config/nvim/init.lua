if vim.fn.has("nvim-0.13") == 0 then
	vim.notify(
		"Neovim >= 0.13 required; run `dotfiles upgrade neovim`",
		vim.log.levels.ERROR
	)
	return
end

pcall(vim.loader.enable)
require("core.options")
require("core.keymaps")
require("core.autocmds")
require("core.folding")
require("core.undotree")
require("core.dir")
require("core.statusline")
require("config.pack").setup()
require("core.herdr_clipboard").setup()
require("core.nav").setup()
require("core.scrollback").setup()
