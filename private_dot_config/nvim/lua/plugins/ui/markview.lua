require("markview").setup({
	markdown = {
		list_items = {
			shift_width = 2,
		},
	},
})

for _, key in ipairs({
	{ "<leader>m", "<cmd>Markview<cr>", desc = "Toggle markview previews" },
}) do
	vim.keymap.set(
		key.mode or "n",
		key[1],
		key[2],
		{ desc = key.desc, silent = true }
	)
end
