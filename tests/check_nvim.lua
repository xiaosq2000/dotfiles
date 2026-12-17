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

local function read_raw(path)
	local fh = io.open(path, "rb")
	if not fh then
		return nil
	end
	local data = fh:read("*a")
	fh:close()
	return data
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
	local seen_versions = {}
	local sha1, sha2 = string.rep("a", 40), string.rep("b", 40)
	local current_sha = sha1
	local blink_dir = root .. blink.name
	local blink_ver = blink_dir .. "/target/release/version"
	local blink_so = blink_dir .. "/target/release/libblink_cmp_fuzzy.so"
	local binaries = { download = false }
	local orig_system = vim.system
	vim.system = function(cmd)
		if cmd[1] == "git" and cmd[2] == "rev-parse" then
			return {
				wait = function()
					return { code = 0, stdout = current_sha .. "\n", stderr = "" }
				end,
			}
		end
		return orig_system(cmd)
	end
	package.loaded["blink.cmp.config"] =
		{ fuzzy = { prebuilt_binaries = binaries } }
	package.loaded["blink.cmp.fuzzy.download"] = {
		ensure_downloaded = function(cb)
			assert(binaries.download)
			table.insert(seen_versions, read_raw(blink_ver) or "<missing>")
			vim.schedule(function()
				vim.fs.mkdir(blink_dir .. "/target/release", { parents = true })
				vim.fn.writefile({ "so" }, blink_so, "b")
				vim.fn.writefile({ "v1.10.2" }, blink_ver, "b")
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
		vim.fs.mkdir(blink_dir, { parents = true })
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
		assert(seen_versions[1] == "<missing>")
		assert(read_raw(blink_ver) == sha1)
	end
	pack.reconcile({ no_externals = true })
	assert(downloads == 0 and not vim.uv.fs_stat(root))
	-- A prior interrupted clone leaving only .git must be removed and re-cloned.
	vim.fs.mkdir(blink_dir .. "/.git", { parents = true })
	pack.reconcile({})
	assert(require("nvim-treesitter").installed)
	changed(ts.name, "update")
	assert(require("nvim-treesitter").updated)
	-- Updating to a new revision resets the old 40-char SHA to sentinel v0.0.0
	-- before downloading, then stamps the new 40-char SHA.
	current_sha = sha2
	changed(blink.name, "update")
	assert(downloads == 2 and not binaries.download)
	assert(seen_versions[2] == "v0.0.0")
	assert(read_raw(blink_ver) == sha2)
	-- Already-stamped binary must not trigger redundant reconcile downloads.
	vim.fs.mkdir(blink_dir .. "/.git", { parents = true })
	vim.fs.mkdir(blink_dir .. "/lua", { parents = true })
	vim.fs.mkdir(root .. ts.name .. "/.git", { parents = true })
	vim.pack.add = function() end
	pack.reconcile({})
	assert(downloads == 2)
	-- Tag-stamped binary (pre-fix install) must be upgraded to 40-char SHA
	-- while keeping the tag intact for blink.cmp's checksum verification path.
	vim.fn.writefile({ "v1.10.2" }, blink_ver, "b")
	pack.reconcile({})
	assert(downloads == 3 and not binaries.download)
	assert(seen_versions[3] == "v1.10.2")
	assert(read_raw(blink_ver) == sha2)
	-- Missing .so with matching 40-char SHA must reset to v0.0.0 and recover.
	os.remove(blink_so)
	pack.reconcile({})
	vim.system = orig_system
	assert(downloads == 4 and not binaries.download)
	assert(seen_versions[4] == "v0.0.0")
	assert(read_raw(blink_ver) == sha2)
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
