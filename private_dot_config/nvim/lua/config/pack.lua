assert(
	vim.fn.has("nvim-0.13") == 1,
	"Neovim >= 0.13 required; run `dotfiles upgrade neovim` then `dotfiles sync`"
)

local M = {}
local env = require("core.env")
local catalog = require("config.pack_specs")
local theme = catalog.active_theme
local root = vim.fn.stdpath("data") .. "/site/pack/core/opt/"
vim.o.packlockfile = vim.fn.stdpath("state") .. "/nvim-pack-lock.json"

local declared = {}
for _, spec in ipairs(catalog.plugins) do
	declared[spec.name] = spec
end

local function native_spec(spec)
	local version = spec.version
	if spec.version_kind == "semver" then
		version = assert(vim.version.range(version))
	end
	return { name = spec.name, src = spec.src, version = version }
end

local built_this_run = {}

local function git(path, ...)
	local result = vim.system({ "git", ... }, { cwd = path, text = true }):wait()
	assert(result.code == 0, path .. ": " .. result.stderr)
	return vim.trim(result.stdout)
end

local function has_worktree(path)
	for entry in vim.fs.dir(path) do
		if entry ~= ".git" then
			return true
		end
	end
	return false
end

local function has_blink_so(path)
	local dir = path .. "/target/release/"
	for _, name in ipairs({
		"libblink_cmp_fuzzy.so",
		"libblink_cmp_fuzzy.dylib",
		"blink_cmp_fuzzy.dll",
	}) do
		if vim.uv.fs_stat(dir .. name) then
			return true
		end
	end
	return false
end

local function read_blink_version(path)
	local file = io.open(path .. "/target/release/version", "rb")
	if not file then
		return nil
	end
	local content = file:read("*a")
	file:close()
	return content
end

local function write_blink_version(path, version)
	local dir = path .. "/target/release"
	vim.fs.mkdir(dir, { parents = true })
	local dest = dir .. "/version"
	local tmp = dest .. "." .. vim.fn.getpid()
	-- Binary mode omits the trailing newline; blink.cmp requires #version == 40
	-- to accept a pre-populated binary when prebuilt_binaries.download = false.
	assert(vim.fn.writefile({ version }, tmp, "b") == 0)
	assert(vim.uv.fs_rename(tmp, dest))
end

local function has_blink_binary(path)
	if not has_blink_so(path) then
		return false
	end
	local sha = git(path, "rev-parse", "HEAD")
	return #sha == 40 and read_blink_version(path) == sha
end

local function build_luasnip(path)
	local result = vim
		.system({ "make", "install_jsregexp" }, { cwd = path })
		:wait()
	assert(result.code == 0, result.stderr)
end

local function build_blink(path)
	vim.cmd.packadd("blink.cmp")
	local sha = git(path, "rev-parse", "HEAD")
	assert(#sha == 40, "Invalid blink.cmp HEAD SHA: " .. sha)
	local current = read_blink_version(path)
	-- A 40-char SHA makes blink.cmp treat the binary as locally built: if it is
	-- missing or stale, reset to a sentinel tag so ensure_downloaded fetches
	-- cleanly instead of refusing or warning about an outdated local build.
	if
		current
		and #current == 40
		and (current ~= sha or not has_blink_so(path))
	then
		write_blink_version(path, "v0.0.0")
	end
	-- setup() starts a second download. Use the downloader directly, and
	-- restore the offline startup policy even on errors or timeouts.
	local fuzzy = require("blink.cmp.config").fuzzy
	local download = require("blink.cmp.fuzzy.download")
	local previous = fuzzy.prebuilt_binaries.download
	fuzzy.prebuilt_binaries.download = true
	local done, failure, implementation
	local ok, err = pcall(download.ensure_downloaded, function(reason, backend)
		done, failure, implementation = true, reason, backend
	end)
	local completed = ok and vim.wait(120000, function()
		return done
	end)
	fuzzy.prebuilt_binaries.download = previous
	assert(ok, err)
	assert(completed, "Timed out downloading blink.cmp fuzzy matcher")
	assert(not failure, failure)
	-- prefer_rust can report a successful Lua fallback after a failed fetch.
	assert(implementation ~= "lua", "blink.cmp Rust fuzzy matcher unavailable")
	-- Stamp HEAD's 40-char SHA so offline startup (download = false) validates
	-- the checkout revision without trying to contact GitHub.
	write_blink_version(path, sha)
end

vim.api.nvim_create_autocmd("PackChanged", {
	group = vim.api.nvim_create_augroup("user.pack", { clear = true }),
	callback = function(ev)
		local data = ev.data
		if
			not env.can_mutate_runtime
			or (data.kind ~= "install" and data.kind ~= "update")
		then
			return
		end
		local spec = declared[data.spec.name]
		if spec and spec.build == "luasnip" then
			build_luasnip(data.path)
			built_this_run[data.spec.name] = true
		elseif spec and spec.build == "blink" then
			build_blink(data.path)
			built_this_run[data.spec.name] = true
		elseif spec and spec.build == "treesitter" then
			vim.cmd.packadd("nvim-treesitter")
			assert(
				require("nvim-treesitter").update():wait(300000),
				"Tree-sitter parser update failed"
			)
			built_this_run[data.spec.name] = true
		end
	end,
})

local function applicable(name)
	if env.scrollback_pager then
		return name == theme.plugin or name == "flash.nvim"
	end
	if name == "dooing" then
		return env.can_persist_global_state
	end
	if name == "vim-suda" then
		return env.can_elevate_privs
	end
	return true
end

local function codediff()
	vim.api.nvim_create_user_command("CodeDiff", function(args)
		vim.api.nvim_del_user_command("CodeDiff")
		vim.cmd.packadd("codediff.nvim")
		vim.cmd.CodeDiff({ args = args.fargs, mods = args.smods })
	end, { nargs = "*", complete = "file", desc = "Compare revisions or files" })
end

-- Even vim.pack.get() can install absent lock entries on first use. Only
-- :packadd is safe during startup. Let normal startup source plugin/ once.
function M.setup()
	local present, missing = {}, false
	for _, spec in ipairs(catalog.plugins) do
		local name = spec.name
		if applicable(name) then
			if vim.fn.isdirectory(root .. name) == 0 then
				missing = true
			elseif
				name == "cmp-vimtex"
				and not (present["blink.cmp"] and present["blink.compat"])
			then
				-- Its after/plugin script requires the compatibility shim.
				-- The missing dependency is already reported above.
			elseif name == "codediff.nvim" then
				codediff()
			else
				present[name] = true
				if name == "dooing" then
					vim.g.loaded_dooing = 1
				end
				if name == "vim-suda" then
					require("plugins.tools.suda")
				end
				if name == "vimtex" then
					require("plugins.lang.vimtex")
				end
				vim.cmd.packadd({ name, bang = vim.v.vim_did_init == 0 })
			end
		end
	end
	if missing then
		vim.schedule(function()
			vim.notify_once(
				"Missing Neovim plugins; run dotfiles reconcile",
				vim.log.levels.WARN
			)
		end)
	end
	-- Configure before any runtime switch: auto-detection calls vim.pack.get(),
	-- which can clone even when Catppuccin wasn't the startup theme.
	if present.catppuccin then
		require("catppuccin").setup({
			term_colors = true,
			auto_integrations = false,
		})
	end
	if present[theme.plugin] then
		vim.cmd.colorscheme(theme.scheme)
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

-- Seed the 0.13 lock from disk *before* vim.pack reads it. Otherwise stale
-- entries cause implicit clones, and external checkouts retain the old rev.
-- vim.pack.update(offline=true) would also move HEAD to a resolved target.
local function snapshot()
	local plugins = vim.empty_dict()
	for name, kind in vim.fs.dir(root) do
		local path = root .. name
		assert(
			kind == "directory" and vim.uv.fs_stat(path .. "/.git"),
			"Not a plugin checkout: " .. path
		)
		local spec = declared[name]
		local entry = {
			src = spec and spec.src or git(path, "remote", "get-url", "origin"),
			rev = git(path, "rev-parse", "HEAD"),
		}
		if spec and spec.version then
			entry.version = spec.version_kind == "branch"
					and ("'%s'"):format(spec.version)
				or tostring(native_spec(spec).version)
		end
		plugins[name] = entry
	end
	local lock = vim.o.packlockfile
	vim.fs.mkdir(vim.fs.dirname(lock), { parents = true })
	local json = vim.json.encode(
		{ plugins = plugins },
		{ indent = "  ", sort_keys = true }
	)
	local tmp = lock .. "." .. vim.fn.getpid()
	assert(vim.fn.writefile(vim.split(json, "\n"), tmp) == 0)
	assert(vim.uv.fs_rename(tmp, lock))
	return plugins
end

local INSTALL_BATCH_SIZE = 3

function M.reconcile(opts)
	assert(env.can_mutate_runtime)
	built_this_run = {}
	local offline = opts and opts.no_externals
	-- Remove partial checkouts left behind if a previous vim.pack clone hit its
	-- 120s timeout mid-checkout (only .git present, empty working tree).
	if not offline then
		for name, kind in vim.fs.dir(root) do
			local path = root .. name
			if declared[name] and kind == "directory" and not has_worktree(path) then
				vim.fs.rm(path, { recursive = true, force = true })
			end
		end
	end
	local installed = snapshot()
	if not offline then
		local existing, missing = {}, {}
		for _, spec in ipairs(catalog.plugins) do
			table.insert(
				installed[spec.name] and existing or missing,
				native_spec(spec)
			)
		end
		if #existing > 0 then
			vim.pack.add(existing, { confirm = false, load = false })
		end
		-- Neovim's vim.pack.add shares one 120s timeout across all specs in a
		-- single call. Batch missing clones so large repos never starve each other.
		for i = 1, #missing, INSTALL_BATCH_SIZE do
			local batch = {}
			for j = i, math.min(i + INSTALL_BATCH_SIZE - 1, #missing) do
				table.insert(batch, missing[j])
			end
			vim.pack.add(batch, { confirm = false, load = false })
		end
	end
	local stale = {}
	for _, plugin in ipairs(vim.pack.get(nil, { info = false })) do
		if not plugin.active and not declared[plugin.spec.name] then
			table.insert(stale, plugin.spec.name)
		end
	end
	if #stale > 0 then
		vim.pack.del(stale)
	end
	if not offline then
		-- Recover missing build artifacts when a prior install cloned a plugin
		-- before another plugin in the batch timed out prior to PackChanged.
		for _, spec in ipairs(catalog.plugins) do
			local path = root .. spec.name
			if not built_this_run[spec.name] and vim.fn.isdirectory(path) == 1 then
				if
					spec.build == "luasnip"
					and not vim.uv.fs_stat(path .. "/deps/luasnip-jsregexp.so")
				then
					build_luasnip(path)
				elseif spec.build == "blink" and not has_blink_binary(path) then
					build_blink(path)
				end
			end
		end
	end
	if not offline and declared["nvim-treesitter"] then
		vim.cmd.packadd("nvim-treesitter")
		local install = require("plugins.lsp.treesitter")
		assert(install():wait(300000), "Tree-sitter parser installation failed")
	end
end

function M.sync_after_upgrade(updated_names)
	assert(env.can_mutate_runtime)
	local installed = snapshot()
	for _, name in ipairs(updated_names) do
		local spec = assert(declared[name], "Unknown plugin: " .. name)
		assert(installed[name], "Missing plugin: " .. name)
		vim.api.nvim_exec_autocmds("PackChanged", {
			pattern = root .. name,
			data = {
				kind = "update",
				path = root .. name,
				spec = native_spec(spec),
				active = false,
			},
		})
	end
end

return M
