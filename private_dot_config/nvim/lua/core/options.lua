-- Leader keys must be set before lazy.nvim evaluates any spec, since `keys =`
-- entries resolve <leader> at spec time.
vim.g.mapleader = " "
-- Free again now that mapleader has moved to <space>, and it is what vimtex's
-- documentation assumes.
vim.g.maplocalleader = "\\"

-- Yazi owns directory browsing.
vim.g.loaded_netrw = 1
vim.g.loaded_netrwPlugin = 1

--------------------------------------------------------------------------------
------------------------------------- ui ---------------------------------------
--------------------------------------------------------------------------------
local scrollback_pager = require("core.env").scrollback_pager
vim.o.cmdheight = 0
vim.o.winborder = "rounded"
vim.o.termguicolors = true
vim.o.updatetime = 300
if scrollback_pager then
	-- Apply frozen-screen pager defaults before VimEnter to avoid a 1-frame
	-- flash of line numbers, global statusline, or `~` end-of-buffer markers.
	vim.o.number = false
	vim.o.relativenumber = false
	vim.o.signcolumn = "no"
	vim.o.foldcolumn = "0"
	vim.o.laststatus = 0
	vim.o.showmode = false
	vim.o.ruler = false
	vim.o.wrap = false
	vim.o.scrolloff = 0
	vim.opt.fillchars:append({ eob = " " })
	vim.opt.shortmess:append("AI")
else
	vim.o.number = true
	vim.o.relativenumber = true
	-- views can only be fully collapsed with the global statusline
	vim.o.laststatus = 3
end

--------------------------------------------------------------------------------
------------------------------------ indent ------------------------------------
--------------------------------------------------------------------------------
local tab_width = scrollback_pager and 8 or 4
vim.o.tabstop = tab_width
vim.o.softtabstop = tab_width
vim.o.shiftwidth = 4
vim.o.expandtab = true
vim.o.smartindent = true

--------------------------------------------------------------------------------
------------------------------------- undo -------------------------------------
--------------------------------------------------------------------------------
vim.o.undofile = true

--------------------------------------------------------------------------------
------------------------------------ search ------------------------------------
--------------------------------------------------------------------------------
vim.o.inccommand = "split"

-- 'hlsearch' stays on because the ui2 message UI below stops :s///c from
-- drawing its current match with IncSearch, which leaves CurSearch as the only
-- highlight. That is so on 0.12.5 and fixed on 0.13 nightly (checked on
-- 2026-09-27). So that matches do not linger, any normal-mode key other than a
-- search motion clears them.
vim.o.hlsearch = true
local search_keys = { n = true, N = true, ["*"] = true, ["#"] = true }
vim.on_key(function(_, typed)
	if typed == "" or vim.v.hlsearch == 0 or vim.fn.mode() ~= "n" then
		return
	end
	if not search_keys[vim.fn.keytrans(typed)] then
		vim.schedule(vim.cmd.nohlsearch)
	end
end, vim.api.nvim_create_namespace("user.auto_nohlsearch"))

--------------------------------------------------------------------------------
--------------------------------- diagnostics ----------------------------------
--------------------------------------------------------------------------------
-- Everything else is the default, and 'winborder' draws the float's border.
-- Only the cursor line gets inline text, so the rest of the buffer stays quiet.
vim.diagnostic.config({
	virtual_text = { current_line = true },
	float = { source = "if_many" },
})

--------------------------------------------------------------------------------
---------------------------------- message ui ----------------------------------
--------------------------------------------------------------------------------
-- Experimental message UI, not available before nvim 0.12.
-- Guard the 0.12 vs 0.13 option schema so upgrades never break startup.
local ok, ui2 = pcall(require, "vim._core.ui2")
if ok then
	local targets = {
		list_cmd = "pager",
		shell_out = "pager",
		shell_err = "pager",
		verbose = "pager",
		lua_error = "pager",
		rpc_error = "pager",
	}
	if vim.fn.has("nvim-0.13") == 1 then
		targets.default = "msg"
		if vim.fn.exists("+messagesopt") == 1 then
			pcall(function()
				vim.opt.messagesopt:append({ "timeout:2500", "maxheight:0.35" })
			end)
		end
		pcall(ui2.enable, {
			msg = {
				targets = targets,
				msg = { height = 0.25 },
				dialog = { height = 0.45 },
				pager = { height = 0.7 },
			},
		})
	else
		pcall(ui2.enable, {
			msg = {
				-- Every kind not listed in `targets` goes to the message window.
				-- With 'cmdheight' 0, a message left in the cmdline hides the next
				-- :s///c prompt (neovim/neovim#42116).
				target = "msg",
				targets = targets,
				msg = { height = 0.25, timeout = 2500 },
				cmd = { height = 0.35 },
				dialog = { height = 0.45 },
				pager = { height = 0.7 },
			},
		})
	end
end
