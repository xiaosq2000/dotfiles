-- Modern labeled jump and selection motions (active in both normal editing and
-- scrollback pagers).
require("flash").setup({
	modes = {
		-- Keep native f/F/t/T untouched so scrollback pager `f`/`F` hints
		-- and classic single-line motions stay predictable.
		char = {
			enabled = false,
		},
	},
})

for _, key in ipairs({
	{
		"s",
		mode = { "n", "x", "o" },
		function()
			require("flash").jump()
		end,
		desc = "Flash jump",
	},
	{
		"S",
		mode = { "n", "x", "o" },
		function()
			if require("core.env").scrollback_pager then
				require("flash").jump()
			else
				require("flash").treesitter()
			end
		end,
		desc = "Flash Treesitter",
	},
	{
		"r",
		mode = "o",
		function()
			require("flash").remote()
		end,
		desc = "Remote Flash",
	},
	{
		"R",
		mode = { "o", "x" },
		function()
			require("flash").treesitter_search()
		end,
		desc = "Treesitter Search",
	},
	{
		"<c-s>",
		mode = { "c" },
		function()
			require("flash").toggle()
		end,
		desc = "Toggle Flash Search",
	},
}) do
	vim.keymap.set(
		key.mode or "n",
		key[1],
		key[2],
		{ desc = key.desc, silent = true }
	)
end
