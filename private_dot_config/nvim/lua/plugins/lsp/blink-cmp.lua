local env = require("core.env")

local function read(path)
	local file = io.open(path, "rb")
	if not file then
		return
	end
	local value = file:read("*a")
	file:close()
	return value
end

local function output(cmd)
	local ok, proc = pcall(vim.system, cmd)
	if ok then
		local result = proc:wait()
		if result.code == 0 then
			return result.stdout:match("^[^\n]+")
		end
	end
end

local function implementation()
	local plugin = vim.fn.stdpath("data") .. "/site/pack/core/opt/blink.cmp"
	local dir = plugin .. "/target/release/"
	local lib
	for _, name in ipairs({
		"libblink_cmp_fuzzy.so",
		"libblink_cmp_fuzzy.dylib",
		"libblink_cmp_fuzzy.dll",
		"blink_cmp_fuzzy.dll",
	}) do
		local stat = vim.uv.fs_stat(dir .. name)
		if stat and stat.type == "file" then
			lib = dir .. name
			break
		end
	end
	local marker = dir .. "version"
	if env.can_mutate_runtime then
		if not lib and #(read(marker) or "") == 40 then
			pcall(vim.uv.fs_unlink, marker)
		end
		return "prefer_rust"
	end
	if not lib then
		return "lua"
	end

	-- Only enter blink's downloader when it can reuse the local binary.
	local version = read(marker)
	if not version then
		local _, _, code = vim.uv.fs_stat(marker)
		return code == "ENOENT" and "prefer_rust" or "lua"
	end
	if #version == 40 then
		return version == output({ "git", "-C", plugin, "rev-parse", "HEAD" })
				and "prefer_rust"
			or "lua"
	end
	local checksum = read(lib .. ".sha256")
	if
		not checksum
		or version
			~= output({ "git", "-C", plugin, "describe", "--tags", "--exact-match" })
	then
		return "lua"
	end
	if vim.fn.executable("sha256sum") == 1 then
		local actual = output({ "sha256sum", lib })
		if not actual or actual:match("^%S+") ~= checksum:match("^%S+") then
			return "lua"
		end
	end
	return "prefer_rust"
end

return function(present)
	local tex = present.vimtex
		and present["cmp-vimtex"]
		and present["blink.compat"]
	require("blink.cmp").setup({
		fuzzy = {
			implementation = implementation(),

			frecency = { enabled = env.can_persist_global_state },
		},
		keymap = {
			preset = "default",
		},
		cmdline = {
			keymap = {
				preset = "cmdline",
			},
			completion = {
				menu = {
					auto_show = true,
				},
			},
		},
		term = {
			keymap = {
				preset = "enter",
			},
		},

		completion = {
			list = { selection = { preselect = false, auto_insert = true } },
			trigger = { show_in_snippet = false },
		},

		appearance = {
			-- Set to 'mono' for 'Nerd Font Mono' or 'normal' for 'Nerd Font'
			-- Adjusts spacing to ensure icons are aligned
			nerd_font_variant = "mono",
		},

		snippets = {
			preset = present.LuaSnip and "luasnip" or "default",
		},
		sources = {
			default = { "lsp", "path", "snippets", "buffer" },
			per_filetype = tex and {
				tex = { inherit_defaults = true, "vimtex" },
				plaintex = { inherit_defaults = true, "vimtex" },
			} or {},
			providers = {
				path = {
					opts = {
						show_hidden_files_by_default = true,
					},
				},
				vimtex = {
					name = "vimtex",
					module = "blink.compat.source",
					score_offset = 100,
				},
			},
		},
	})
end
