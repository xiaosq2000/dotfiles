-- On slow links the first 21 installs share a 120s timeout; reopen nvim to retry.
local M = {}
local env = require("core.env")
local theme = require("config.theme")
local root = vim.fn.stdpath("data") .. "/site/pack/core/opt/"
vim.o.packlockfile = vim.fn.stdpath("state") .. "/nvim-pack-lock.json"

local function plugin(repo, version)
	return {
		name = repo:match("[^/]+$"),
		src = "https://github.com/" .. repo,
		version = version,
	}
end

local specs = vim.list_extend(vim.list_slice(theme.plugins), {
	plugin("L3MON4D3/LuaSnip", vim.version.range("v2.*")),
	plugin("saghen/blink.cmp", vim.version.range("1.*")),
	plugin("saghen/blink.compat", vim.version.range("*")),
	plugin("micangl/cmp-vimtex"),
	plugin("esmuellert/codediff.nvim", vim.version.range("*")),
	plugin("stevearc/conform.nvim"),
	plugin("atiladefreitas/dooing"),
	plugin("folke/flash.nvim"),
	plugin("rafamadriz/friendly-snippets"),
	plugin("ibhagwan/fzf-lua"),
	plugin("OXY2DEV/markview.nvim"),
	plugin("nvim-mini/mini.pairs", vim.version.range("*")),
	plugin("neovim/nvim-lspconfig"),
	plugin("nvim-treesitter/nvim-treesitter", "main"),
	plugin("nvim-tree/nvim-web-devicons"),
	plugin("stevearc/quicker.nvim"),
	plugin("lambdalisue/vim-suda"),
	plugin("lervag/vimtex"),
	plugin("folke/which-key.nvim"),
})

local function warn(message)
	vim.notify(tostring(message), vim.log.levels.WARN)
end

local function built(result)
	if result.code ~= 0 then
		warn("LuaSnip jsregexp build failed: " .. (result.stderr or result.code))
	end
end

vim.api.nvim_create_autocmd("PackChanged", {
	group = vim.api.nvim_create_augroup("user.pack", { clear = true }),
	callback = vim.schedule_wrap(function(ev)
		local data = ev.data
		if not env.can_mutate_runtime then
			return
		end
		local name, kind = data.spec.name, data.kind
		if name == "LuaSnip" and (kind == "install" or kind == "update") then
			local cmd = { "make", "install_jsregexp" }
			local ok, err =
				pcall(vim.system, cmd, { cwd = data.path }, vim.schedule_wrap(built))
			if not ok then
				warn(err)
			end
		elseif name == "nvim-treesitter" and kind == "update" then
			if not data.active then
				vim.cmd.packadd({ "nvim-treesitter", bang = true })
			end
			require("nvim-treesitter").update()
		end
	end),
})

local function applicable(name)
	if env.scrollback_pager then
		return name == theme.active.plugin or name == "flash.nvim"
	end
	if name == "dooing" then
		return env.can_persist_global_state
	end
	if name == "vim-suda" then
		return env.can_elevate_privs
	end
	return true
end

function M.setup()
	local host = env.can_mutate_runtime and not env.scrollback_pager
	if not env.can_mutate_runtime then
		vim.env.VSCODE_DIFF_NO_AUTO_INSTALL = "1"
		vim.env.CODEDIFF_WATCHER_NO_AUTO_INSTALL = "1"
	end
	local active_specs = vim.tbl_filter(function(spec)
		return applicable(spec.name)
	end, specs)
	if not env.scrollback_pager then
		if env.can_persist_global_state then
			vim.g.loaded_dooing = 1
		end
		if env.can_elevate_privs then
			require("plugins.tools.suda")
		end
		require("plugins.lang.vimtex")
	end

	local loaded
	if host then
		local ok, err = pcall(vim.pack.add, active_specs)
		if not ok then
			vim.schedule_wrap(warn)(err)
			-- An early install error can leave checkouts off runtimepath.
			loaded = vim.opt.rtp:get()
		end
	end

	local present = {}
	for _, spec in ipairs(active_specs) do
		local name = spec.name
		local path = root .. name
		if
			vim.fn.isdirectory(path) == 0
			or (loaded and not vim.tbl_contains(loaded, path))
		then
			if not host then
				vim.notify_once(
					"Missing Neovim plugins; open nvim interactively once",
					vim.log.levels.WARN
				)
			end
		elseif
			name == "cmp-vimtex"
			and not (present["blink.cmp"] and present["blink.compat"])
		then
			-- Native add may already have queued its after/plugin script.
			if host then
				vim.opt.rtp:remove(path .. "/after")
			end
		else
			if not host then
				vim.cmd.packadd({ name, bang = vim.v.vim_did_init == 0 })
			end
			present[name] = true
		end
	end
	-- Disable automatic pack discovery even for later theme switches.
	if present.catppuccin then
		require("catppuccin").setup({
			term_colors = true,
			auto_integrations = false,
		})
	end
	if present[theme.active.plugin] then
		vim.cmd.colorscheme(theme.active.scheme)
	end
	if present["flash.nvim"] then
		require("plugins.editor.flash")
	end
	if env.scrollback_pager then
		return
	end

	if present.LuaSnip then
		require("plugins.lsp.luasnip")
	end
	if present["blink.cmp"] then
		if present["blink.compat"] then
			require("blink.compat").setup({})
		end
		require("plugins.lsp.blink-cmp")(present)
	end
	for name, module in pairs({
		["conform.nvim"] = "lsp.conform",
		["nvim-lspconfig"] = "lsp.lspconfig",
		["nvim-treesitter"] = "lsp.treesitter",
		["fzf-lua"] = "tools.fzf-lua",
		["mini.pairs"] = "editor.mini-pairs",
		["quicker.nvim"] = "editor.quicker",
		["markview.nvim"] = "ui.markview",
		["which-key.nvim"] = "ui.which-key",
		dooing = "tools.dooing",
	}) do
		if present[name] then
			require("plugins." .. module)
		end
	end
end

return M
