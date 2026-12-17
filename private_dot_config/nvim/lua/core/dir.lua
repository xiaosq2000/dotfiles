local api = vim.api
local group = api.nvim_create_augroup("user.dir", { clear = true })
-- Global `-` is mapped to <C-x>, which makes dir.lua skip its default `-` map.
-- Restore dir.lua's built-in `-` locally inside directory buffers.
api.nvim_create_autocmd("FileType", {
	group = group,
	pattern = "directory",
	callback = function(ev)
		vim.keymap.set(
			"n",
			"-",
			"<Plug>(nvim-dir-up)",
			{ buffer = ev.buf, desc = "Open parent directory" }
		)
	end,
})

-- Cache only visible entries, invalidating them when dir.lua refreshes.
local ns = api.nvim_create_namespace("user.directory")
local listings = {}
api.nvim_create_autocmd("BufWipeout", {
	group = group,
	callback = function(ev)
		listings[ev.buf] = nil
	end,
})
local function marker(path)
	local stat = vim.uv.fs_lstat(path)
	if stat and stat.type == "link" then
		return " -> " .. (vim.uv.fs_readlink(path) or "?")
	elseif stat and stat.type == "file" and vim.uv.fs_access(path, "X") then
		return "*"
	end
	return false
end
api.nvim_set_decoration_provider(ns, {
	on_win = function(_, _, buf)
		if vim.bo[buf].filetype ~= "directory" then
			return false
		end
		local tick = api.nvim_buf_get_changedtick(buf)
		if not listings[buf] or listings[buf].tick ~= tick then
			listings[buf] = { tick = tick, dir = api.nvim_buf_get_name(buf) }
		end
	end,
	on_range = function(_, _, buf, first, _, last, end_col)
		local cache = listings[buf]
		-- The end position is exclusive; column zero excludes the last row.
		local stop = last + (end_col > 0 and 1 or 0)
		for i, line in ipairs(api.nvim_buf_get_lines(buf, first, stop, false)) do
			local row = first + i - 1
			if cache[row] == nil then
				local raw = line:gsub("%z", "\n")
				local name = raw:gsub("/$", "")
				cache[row] = marker(vim.fs.joinpath(cache.dir, name))
			end
			if cache[row] then
				api.nvim_buf_set_extmark(
					buf,
					ns,
					row,
					0,
					{ ephemeral = true, virt_text = { { cache[row], "Dimmed" } } }
				)
			end
		end
	end,
})
