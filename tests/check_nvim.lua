-- Run via UnitChecks.test_nvim_native, with a fresh, isolated XDG tree.
local api = vim.api
vim.opt.rtp:prepend(vim.fn.getcwd() .. "/private_dot_config/nvim")
local root = vim.fn.stdpath("data") .. "/site/pack/core/opt/"
assert(root:find("dotfiles-nvim-", 1, true) and not vim.uv.fs_stat(root))

local function check_theme()
	local config = vim.env.XDG_CONFIG_HOME
	local themes = config .. "/dotfiles/themes/"
	vim.fn.mkdir(themes, "p")
	local rendered = vim.system({
		"chezmoi", "--source", vim.fn.getcwd(), "--destination", config,
		"--config", config .. "/chezmoi.toml", "execute-template", "--file",
		"private_dot_config/nvim/lua/config/theme.lua.tmpl",
	}, { env = { HOME = config }, text = true }):wait()
	assert(rendered.code == 0, rendered.stderr)
	local theme = assert(loadstring(rendered.stdout))()
	assert(theme.active.scheme == "rose-pine-main" and theme.active.plugin == "rose-pine")
	assert(vim.fn.exists(":ThemeReload") == 2)
	local function switch(slug, scheme)
		local pack = "packs/" .. slug
		vim.fn.mkdir(themes .. pack, "p")
		local metadata = { nvim = { plugin = "rose-pine", scheme = scheme } }
		vim.fn.writefile({ vim.json.encode(metadata) }, themes .. pack .. "/metadata.json")
		assert(vim.uv.fs_symlink(pack, themes .. ".new"))
		assert(vim.uv.fs_rename(themes .. ".new", themes .. "current"))
	end
	-- Use bundled schemes so the real :colorscheme command runs offline.
	switch("one", "desert")
	assert(theme.read_active().scheme == "desert")
	theme.apply(false)
	assert(vim.g.colors_name ~= "desert")
	package.loaded["rose-pine"] = {}
	theme.apply(false)
	assert(vim.g.colors_name == "desert")
	switch("two", "slate")
	theme.apply(false)
	assert(vim.g.colors_name == "slate")
	vim.cmd.colorscheme("default")
	switch("one", "desert")
	theme.apply(false)
	assert(vim.g.colors_name == "default")
	vim.cmd.ThemeReload()
	assert(vim.g.colors_name == "desert")
	-- Explicitly exercise the interactive watcher in this isolated process.
	theme.watch()
	switch("two", "slate")
	assert(vim.wait(1500, function() return vim.g.colors_name == "slate" end))
	vim.cmd.colorscheme("default")
	package.loaded["rose-pine"] = nil
end

local function check_native_install()
	local base = vim.fn.stdpath("data")
	local repo = base .. "/fixture.git"
	local function git(...)
		local result = vim.system({ "git", "-C", base, ... }):wait()
		assert(result.code == 0, result.stderr)
	end
	vim.fn.mkdir(base, "p")
	git("init", "--bare", repo)
	git("init", "seed")
	vim.fn.writefile({ "installed" }, base .. "/seed/README")
	git("-C", "seed", "add", "README")
	git(
		"-C",
		"seed",
		"-c",
		"user.name=Test",
		"-c",
		"user.email=test@example.invalid",
		"commit",
		"--no-gpg-sign",
		"-m",
		"fixture"
	)
	git("-C", "seed", "push", repo, "HEAD")

	local lock = vim.fn.stdpath("state") .. "/nvim-pack-install.lock"
	vim.fn.mkdir(vim.fn.stdpath("state"), "p")
	local partial = root .. "partial"
	vim.fn.mkdir(partial .. "/.git", "p")
	vim.fn.writefile({ "stale" }, partial .. "/.git/sentinel")
	package.loaded["config.theme"] = {
		active = { plugin = "unused" },
		apply = function() end,
		plugins = {
			{ name = "fresh", src = "file://" .. repo },
			{ name = "partial", src = "file://" .. repo },
		},
	}
	local pack = require("config.pack")
	local add, notify = vim.pack.add, vim.notify
	local calls, warnings = 0, {}
	vim.notify = function(msg, level)
		if level == vim.log.levels.WARN then
			table.insert(warnings, msg)
		end
	end
	-- Keep the real installer and lockfile, but give it only local sources.
	vim.pack.add = function(specs)
		calls = calls + 1
		assert(tonumber(vim.fn.readfile(lock)[1]) == vim.fn.getpid())
		assert(not vim.uv.fs_stat(partial))
		local echo = api.nvim_echo
		api.nvim_echo = function(chunks, history, opts)
			if not opts or opts.source ~= "vim.pack" then
				return echo(chunks, history, opts)
			end
		end
		add({ specs[1], specs[2] }, { confirm = false })
		vim.schedule(function()
			api.nvim_echo = echo
		end)
	end
	vim.fn.writefile({ tostring(vim.fn.getpid()) }, lock)
	pack.setup()
	assert(vim.wait(200, function()
		return #warnings > 0
	end))
	assert(
		warnings[1] == "Another nvim instance is installing plugins" and calls == 0
	)
	assert(vim.uv.fs_stat(partial .. "/.git/sentinel") and vim.uv.fs_stat(lock))
	assert(not vim.o.rtp:find(partial, 1, true))
	vim.fn.writefile({ "2147483647" }, lock)
	pack.setup()
	assert(calls == 1 and not vim.uv.fs_stat(lock))
	for _, name in ipairs({ "fresh", "partial" }) do
		assert(vim.uv.fs_stat(root .. name .. "/README"), vim.inspect(warnings))
		assert(vim.uv.fs_stat(root .. name .. "/.git/HEAD"))
	end
	vim.pack.add, vim.notify = add, notify
	package.loaded["config.pack"] = nil
end

local function check_pack()
	local env = require("core.env")
	local original = { vim.pack, vim.cmd.packadd, vim.system, vim.notify }
	local warnings, added, loaded = {}, {}, {}
	vim.env.VSCODE_DIFF_NO_AUTO_INSTALL = nil
	vim.env.CODEDIFF_WATCHER_NO_AUTO_INSTALL = nil
	vim.notify = function(msg, level)
		assert(level == vim.log.levels.WARN)
		table.insert(warnings, msg)
	end
	vim.cmd.packadd = function(opts)
		table.insert(loaded, opts[1])
		if opts[1] == "nvim-treesitter" then
			assert(opts.bang)
		end
	end
	package.loaded["config.theme"] = {
		active = { plugin = "rose-pine", scheme = "default" },
		apply = function() end,
		plugins = { { name = "rose-pine" }, { name = "catppuccin" } },
	}
	local blink
	package.loaded["plugins.lsp.blink-cmp"] = function(present)
		blink = present
	end
	package.loaded["blink.compat"] = { setup = function() end }
	local mode = "cancel"
	vim.pack = {
		add = function(specs)
			assert(
				api.nvim_get_autocmds({ event = "PackChanged", group = "user.pack" })[1]
			)
			assert(vim.g.loaded_dooing == 1 and package.loaded["plugins.tools.suda"])
			table.insert(added, specs)
			if mode == "fail" then
				error("clone failed")
			end
			if mode == "install" then
				for _, name in ipairs({ "blink.cmp", "blink.compat", "cmp-vimtex" }) do
					vim.fn.mkdir(root .. name, "p")
					vim.fn.writefile({ "fixture" }, root .. name .. "/README")
				end
			end
		end,
	}
	local pack = require("config.pack")
	pack.setup()
	assert(#added == 1 and #added[1] == 21 and not blink)
	assert(
		vim.o.packlockfile == vim.fn.stdpath("state") .. "/nvim-pack-lock.json"
	)
	assert(
		not vim.env.VSCODE_DIFF_NO_AUTO_INSTALL
			and not vim.env.CODEDIFF_WATCHER_NO_AUTO_INSTALL
	)
	local positions = {}
	for i, spec in ipairs(added[1]) do
		positions[spec.name] = i
	end
	assert(positions["blink.cmp"] < positions["cmp-vimtex"])
	assert(positions["blink.compat"] < positions["cmp-vimtex"])
	assert(
		tostring(added[1][positions["codediff.nvim"]].version)
			== tostring(vim.version.range("*"))
	)
	mode = "install"
	pack.setup()
	assert(blink["cmp-vimtex"] and not blink.LuaSnip and #loaded == 0)
	blink, mode = nil, "fail"
	pack.setup()
	assert(vim.wait(200, function()
		return #warnings == 1
	end))
	assert(warnings[1]:find("clone failed") and not blink and #added == 3)

	local builds, updates = 0, 0
	vim.system = function(cmd, opts, done)
		assert(vim.deep_equal(cmd, { "make", "install_jsregexp" }))
		assert(opts.cwd == root .. "LuaSnip")
		builds = builds + 1
		done({ code = 1, stderr = "build failed" })
	end
	package.loaded["nvim-treesitter"] = {
		update = function()
			assert(loaded[1] == "nvim-treesitter")
			updates = updates + 1
		end,
	}
	local function changed(name, kind, active)
		api.nvim_exec_autocmds("PackChanged", {
			data = {
				spec = { name = name },
				path = root .. name,
				kind = kind,
				active = active,
			},
		})
	end
	changed("LuaSnip", "install")
	assert(vim.wait(200, function()
		return #warnings == 2
	end))
	changed("LuaSnip", "update")
	changed("nvim-treesitter", "install", false)
	assert(builds == 1 and updates == 0)
	assert(vim.wait(200, function()
		return #warnings == 3
	end))
	assert(
		builds == 2
			and warnings[3]:find("build failed")
			and updates == 0
			and #loaded == 0
	)
	changed("nvim-treesitter", "update", false)
	changed("nvim-treesitter", "update", true)
	assert(vim.wait(200, function()
		return updates == 2
	end))
	assert(#loaded == 1)

	env.can_mutate_runtime = false
	assert(vim.uv.fs_unlink(root .. "blink.compat/README"))
	assert(vim.uv.fs_rmdir(root .. "blink.compat"))
	loaded = {}
	pack.setup()
	changed("LuaSnip", "install")
	changed("nvim-treesitter", "update", false)
	vim.wait(20)
	assert(#added == 3 and builds == 2 and updates == 2)
	assert(vim.deep_equal(loaded, { "blink.cmp" }) and not blink["cmp-vimtex"])
	assert(
		vim.env.VSCODE_DIFF_NO_AUTO_INSTALL == "1"
			and vim.env.CODEDIFF_WATCHER_NO_AUTO_INSTALL == "1"
	)
	assert(warnings[4] == "Missing Neovim plugins; open nvim interactively once")
	env.can_mutate_runtime = true
	mode = "cancel"
	package.loaded["plugins.lsp.luasnip"] = true
	vim.fn.mkdir(root .. "LuaSnip", "p")
	vim.fn.writefile({ "fixture" }, root .. "LuaSnip/README")
	pack.setup()
	assert(vim.wait(200, function()
		return #warnings == 5
	end) and builds == 3)
	vim.pack, vim.cmd.packadd, vim.system, vim.notify = unpack(original)
end

local function check_codespell()
	local executable, system, defer = vim.fn.executable, vim.system, vim.defer_fn
	vim.fn.executable = function()
		return 1
	end
	local parse = require("core.codespell").parse
	vim.fn.executable = executable
	local lines = {
		"Tehran has teh best teh",
		"foo-teh teh",
		"你好teh teh",
		"teh's teh",
		"teh。",
	}
	local output = {}
	for _, row in ipairs({ 1, 1, 2, 3, 4, 5 }) do
		table.insert(output, row .. ": teh ==> the")
	end
	local diagnostics = parse(table.concat(output, "\n"), lines)
	assert(#diagnostics == 6)
	for i, col in ipairs({ 11, 20, 8, 10, 6, 0 }) do
		local d = diagnostics[i]
		assert(
			d.lnum == math.max(i - 2, 0) and d.col == col and d.end_col == col + 3,
			vim.inspect(d)
		)
	end
	local timer, calls = nil, 0
	vim.defer_fn = function(cb)
		timer = cb
		return {
			close = function() end,
			is_closing = function()
				return false
			end,
		}
	end
	vim.system = function()
		calls = calls + 1
		error("spawn failed")
	end
	vim.bo.filetype = "markdown"
	local cancelled = timer
	vim.bo.filetype = "lua"
	cancelled()
	vim.bo.filetype = "text"
	cancelled()
	assert(calls == 0)
	timer()
	assert(calls == 1)
	vim.bo.filetype = ""
	vim.system, vim.defer_fn = system, defer
end

local function check_treesitter()
	local ts = vim.treesitter
	local get, stop, add = ts.query.get, ts.stop, ts.language.add
	local notify, once, exec = vim.notify, vim.notify_once, vim.fn.executable
	local cleared, stopped, warnings, missing = 0, 0, 0, 0
	local forced, finish
	vim.fn.executable = function()
		return 1
	end
	vim.notify = function(_, level)
		if level == vim.log.levels.WARN then
			warnings = warnings + 1
		end
	end
	vim.notify_once = function()
		missing = missing + 1
	end
	ts.query.get = {
		clear = function()
			cleared = cleared + 1
		end,
	}
	ts.stop = function()
		stopped = stopped + 1
	end
	ts.language.add = function()
		return false
	end
	package.loaded["nvim-treesitter.parsers"] = { python = { tier = 1 } }
	package.loaded["nvim-treesitter.config"] = {
		get_installed = function(kind)
			return kind == "queries" and { "python" } or {}
		end,
	}
	package.loaded["nvim-treesitter"] = {
		install = function(langs, opts)
			if not opts then
				error("synchronous failure")
			end
			forced = opts.force and vim.deep_equal(langs, { "python" })
			return {
				await = function(_, cb)
					finish = cb
				end,
			}
		end,
	}
	require("plugins.lsp.treesitter")
	vim.bo.filetype = "python"
	assert(vim.wait(200, function()
		return finish ~= nil
	end))
	assert(forced and warnings == 1 and cleared == 0 and missing == 0)
	finish(nil, false)
	assert(vim.wait(200, function()
		return cleared == 1
	end))
	assert(missing == 1 and warnings == 2)
	vim.bo.indentexpr = "v:lua.require'nvim-treesitter'.indentexpr()"
	vim.bo.filetype = "tex"
	assert(stopped == 1 and vim.bo.indentexpr == "")
	vim.bo.filetype = ""
	api.nvim_del_augroup_by_name("nvim-treesitter-start")
	ts.query.get, ts.stop, ts.language.add = get, stop, add
	vim.notify, vim.notify_once, vim.fn.executable = notify, once, exec
end

local function check_statusline()
	local status = require("core.statusline")
	local redraw, count = vim.cmd.redrawstatus, 0
	vim.cmd.redrawstatus = function()
		count = count + 1
	end
	for _ = 1, 5 do
		api.nvim_exec_autocmds("DiagnosticChanged", { group = "user.statusline" })
	end
	assert(count == 0)
	vim.wait(20)
	assert(count == 1)
	vim.cmd.redrawstatus = redraw

	local searchcount = vim.fn.searchcount
	vim.fn.searchcount = function()
		return { current = 1, total = 2 }
	end
	vim.fn.setreg("/", "%\1" .. string.rep("界", 40))
	vim.v.hlsearch = 1
	local line = status.render()
	assert(line:find("%%^A" .. string.rep("界", 29) .. "[1/2]", 1, true), line)
	vim.v.hlsearch = 0
	vim.fn.searchcount = searchcount
end

local function check_redraw()
	require("core.keymaps")
	local status = require("core.statusline")
	local steps =
		{ { "Q", true }, { "Q", false }, { "Q", true }, { "<Esc>", false } }
	local index = 1
	local redraw = vim.cmd.redrawstatus
	-- Observe scheduled redraws, not just the return value of render().
	vim.cmd.redrawstatus = function()
		redraw()
		local line = status.render()
		assert(not line:match("%s$"))
		local active = line:find("MC:1", 1, true) ~= nil
		if active ~= steps[index][2] then
			return
		end
		index = index + 1
		if not steps[index] then
			vim.cmd("qa!")
		else
			api.nvim_input(steps[index][1])
		end
	end
	api.nvim_input(steps[index][1])
end

vim.defer_fn(function()
	vim.cmd("cquit")
end, 6000)
check_theme()
check_native_install()
check_pack()
check_codespell()
check_treesitter()
check_statusline()
check_redraw()
