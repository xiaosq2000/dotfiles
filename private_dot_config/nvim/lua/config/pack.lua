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

local building = false
local function built(result)
	building = false
	if result.code ~= 0 then
		warn("LuaSnip jsregexp build failed: " .. (result.stderr or result.code))
	end
end

local function build_luasnip(path)
	if building or vim.fn.executable("make") ~= 1 then
		return
	end
	local ok, err = pcall(
		vim.system,
		{ "make", "install_jsregexp" },
		{ cwd = path },
		vim.schedule_wrap(built)
	)
	building = ok
	if not ok then
		warn(err)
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
			build_luasnip(data.path)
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

local function has_worktree(path)
	if vim.fn.isdirectory(path) == 1 then
		for name in vim.fs.dir(path) do
			if name ~= ".git" then
				return true
			end
		end
	end
	return false
end

local function acquire(path)
	local fd, err, code = vim.uv.fs_open(path, "wx", 384)
	if code ~= "EEXIST" then
		return fd, err
	end
	local busy = "Another nvim instance is installing plugins"
	local reader = vim.uv.fs_open(path, "r", 0)
	if not reader then
		return nil, busy
	end
	local stat = vim.uv.fs_fstat(reader)
	-- The winner may be between exclusive creation and writing its PID.
	if stat and stat.size == 0 then
		vim.uv.sleep(10)
	end
	local value = vim.uv.fs_read(reader, 32, 0)
	vim.uv.fs_close(reader)
	if not value then
		return nil, busy
	end
	local pid = tonumber(value)
	if pid and pid > 0 and pid <= 2147483647 and pid % 1 == 0 then
		local alive, _, reason = vim.uv.kill(pid, 0)
		if alive == 0 or reason == "EPERM" then
			return nil, busy
		end
	end
	-- Don't unlink a replacement lock while reclaiming a stale one.
	local current = vim.uv.fs_stat(path)
	if
		not current
		or not stat
		or current.ino ~= stat.ino
		or not vim.uv.fs_unlink(path)
	then
		return nil, busy
	end
	return vim.uv.fs_open(path, "wx", 384), busy
end

local function add(active_specs)
	local missing = vim.tbl_filter(function(spec)
		return not has_worktree(root .. spec.name)
	end, active_specs)
	if #missing == 0 then
		return pcall(vim.pack.add, active_specs)
	end

	local state = vim.fn.stdpath("state")
	vim.fn.mkdir(state, "p")
	local lock = state .. "/nvim-pack-install.lock"
	local fd, err = acquire(lock)
	if not fd then
		return nil, err
	end
	local ok, failure = pcall(function()
		assert(vim.uv.fs_write(fd, tostring(vim.fn.getpid()), 0))
		for _, spec in ipairs(missing) do
			local path = root .. spec.name
			if vim.fn.isdirectory(path) == 1 and not has_worktree(path) then
				vim.fs.rm(path, { recursive = true, force = true })
			end
		end
		vim.pack.add(active_specs)
	end)
	vim.uv.fs_close(fd)
	vim.uv.fs_unlink(lock)
	return ok, failure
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
	local offline = not host
	if host then
		local ok, err = add(active_specs)
		if not ok then
			vim.schedule_wrap(warn)(err)
			offline = ok == nil
			if not offline then
				loaded = vim.opt.rtp:get()
			end
		end
	end

	local present = {}
	for _, spec in ipairs(active_specs) do
		local name = spec.name
		local path = root .. name
		if
			not has_worktree(path)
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
			if not offline then
				vim.opt.rtp:remove(path .. "/after")
			end
		else
			if offline then
				vim.cmd.packadd({ name, bang = host or vim.v.vim_did_init == 0 })
			end
			present[name] = true
		end
	end
	-- Disable automatic pack discovery even for later theme switches.
	if present.catppuccin then
		require("catppuccin").setup({
			term_colors = true,
			auto_integrations = false,
			integrations = {
				blink_cmp = true,
				flash = true,
				fzf = true,
				markview = true,
				which_key = true,
				treesitter = true,
				native_lsp = {
					enabled = true,
					underlines = {
						errors = { "undercurl" },
						hints = { "undercurl" },
						warnings = { "undercurl" },
						information = { "undercurl" },
					},
				},
			},
		})
	end
	if present["rose-pine"] then
		require("rose-pine").setup({
			enable = { terminal = true },
			styles = { bold = true, italic = true, transparency = false },
		})
	end
	theme.apply(false)
	if not env.scrollback_pager and #vim.api.nvim_list_uis() > 0 then
		theme.watch()
	end
	if present["flash.nvim"] then
		require("plugins.editor.flash")
	end
	if env.scrollback_pager then
		return
	end

	if present.LuaSnip then
		if
			not offline
			and not vim.uv.fs_stat(root .. "LuaSnip/deps/luasnip-jsregexp.so")
		then
			build_luasnip(root .. "LuaSnip")
		end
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
