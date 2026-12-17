local env = require("core.env")

local function implementation()
	if env.can_mutate_runtime then
		return "prefer_rust"
	end
	local dir = vim.fn.stdpath("data")
		.. "/site/pack/core/opt/blink.cmp/target/release/"
	for _, ext in ipairs({ "so", "dylib", "dll" }) do
		if vim.uv.fs_stat(dir .. "libblink_cmp_fuzzy." .. ext) then
			return "prefer_rust"
		end
	end
	return vim.uv.fs_stat(dir .. "blink_cmp_fuzzy.dll") and "prefer_rust" or "lua"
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
