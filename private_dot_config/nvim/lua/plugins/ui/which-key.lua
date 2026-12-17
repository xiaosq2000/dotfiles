require("which-key").setup({
	-- One concept per prefix. Keep this in sync when adding mappings, or they
	-- show up in which-key as bare keys with no group.
	spec = {
		{ "<leader>c", group = "code" },
		{ "<leader>e", group = "edit config" },
		{ "<leader>l", group = "lsp" },
		{ "<leader>q", group = "quickfix / lists" },
		{ "<leader>s", group = "search (fzf-lua)" },
		{
			"<leader>t",
			group = "todos (dooing)",
			cond = require("core.env").can_persist_global_state,
		},
		{ "<leader>u", group = "utilities" },
		{ "<leader>w", group = "workspace folders" },
		{ "<leader>y", group = "yank path" },
		{ "<localleader>l", group = "vimtex", mode = { "n", "v" } },
	},
})

for _, key in ipairs({
	{
		"<leader>?",
		function()
			require("which-key").show({ global = false })
		end,
		desc = "Buffer-local keymaps",
	},
}) do
	vim.keymap.set(
		key.mode or "n",
		key[1],
		key[2],
		{ desc = key.desc, silent = true }
	)
end
