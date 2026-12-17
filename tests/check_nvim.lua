-- Run via UnitChecks.test_nvim_native, with a fresh, isolated XDG tree.
local api = vim.api
vim.opt.rtp:prepend(vim.fn.getcwd() .. "/private_dot_config/nvim")
local root = vim.fn.stdpath("data") .. "/site/pack/core/opt/"
assert(root:find("dotfiles-nvim-", 1, true) and not vim.uv.fs_stat(root))

local function changed(name, kind)
	api.nvim_exec_autocmds("PackChanged", {
		data = { spec = { name = name }, path = root .. name, kind = kind },
	})
end

local function check_pack()
	local blink = { name = "blink.cmp", build = "blink", src = "file:///blink" }
	local ts = {
		name = "nvim-treesitter",
		build = "treesitter",
		src = "file:///treesitter",
	}
	package.loaded["config.pack_specs"] = { plugins = { blink, ts } }
	local pack = require("config.pack")
	local downloads = 0
	local binaries = { download = false }
	package.loaded["blink.cmp.config"] =
		{ fuzzy = { prebuilt_binaries = binaries } }
	package.loaded["blink.cmp.fuzzy.download"] = {
		ensure_downloaded = function(cb)
			assert(binaries.download)
			vim.schedule(function()
				downloads = downloads + 1
				cb(nil, "rust")
			end)
		end,
	}

	-- Simulate a fresh checkout without adding anything to runtimepath.
	-- Tree-sitter must be discoverable even without a prior install hook.
	vim.pack.get = function()
		return {}
	end
	vim.pack.add = function(specs, opts)
		assert(#specs == 2 and not opts.load and not opts.confirm)
		vim.fs.mkdir(root .. blink.name, { parents = true })
		local dir = root .. ts.name .. "/lua/nvim-treesitter"
		vim.fs.mkdir(dir, { parents = true })
		vim.fn.writefile({ "return {}" }, dir .. "/parsers.lua")
		vim.fn.writefile({
			"local M = {}",
			"local function task(key) return {wait = function(_, ms)",
			"  assert(ms == 300000); M[key] = true; return true",
			"end} end",
			"function M.install() return task('installed') end",
			"function M.update() return task('updated') end",
			"return M",
		}, dir .. "/init.lua")
		changed(blink.name, "install")
		assert(downloads == 1 and not binaries.download)
	end
	pack.reconcile({ no_externals = true })
	assert(downloads == 0 and not vim.uv.fs_stat(root))
	-- A prior interrupted clone leaving only .git must be removed and re-cloned.
	vim.fs.mkdir(root .. blink.name .. "/.git", { parents = true })
	pack.reconcile({})
	assert(require("nvim-treesitter").installed)
	changed(ts.name, "update")
	assert(require("nvim-treesitter").updated)
	changed(blink.name, "update")
	assert(downloads == 2 and not binaries.download)
	-- Missing build artifact on an already-cloned checkout must be recovered.
	vim.fs.mkdir(root .. blink.name .. "/.git", { parents = true })
	vim.fs.mkdir(root .. blink.name .. "/lua", { parents = true })
	vim.pack.add = function() end
	local orig_system = vim.system
	vim.system = function(cmd)
		if cmd[1] == "git" and cmd[2] == "rev-parse" then
			return {
				wait = function()
					return { code = 0, stdout = string.rep("a", 40), stderr = "" }
				end,
			}
		end
		return orig_system(cmd)
	end
	vim.fs.mkdir(root .. ts.name .. "/.git", { parents = true })
	pack.reconcile({})
	vim.system = orig_system
	assert(downloads == 3 and not binaries.download)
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
check_redraw()
