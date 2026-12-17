-- Run via UnitChecks.test_nvim_native, with a fresh, isolated XDG tree.
local api = vim.api
vim.opt.rtp:prepend(vim.fn.getcwd() .. "/private_dot_config/nvim")
local root = vim.fn.stdpath("data") .. "/site/pack/core/opt/"
assert(root:find("dotfiles-nvim-", 1, true) and not vim.uv.fs_stat(root))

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
	changed("LuaSnip", "update")
	changed("nvim-treesitter", "install", false)
	assert(builds == 0 and updates == 0)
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
	vim.pack, vim.cmd.packadd, vim.system, vim.notify = unpack(original)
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
end, 3000)
check_pack()
check_statusline()
check_redraw()
