if require("core.env").scrollback_pager then
	return
end
local api = vim.api
local group = api.nvim_create_augroup("user.statusline", { clear = true })
local ns = api.nvim_create_namespace("nvim.multicursor")
local modes = {
	n = "Normal",
	i = "Insert",
	v = "Visual",
	V = "Visual",
	["\22"] = "Visual",
	s = "Select",
	S = "Select",
	["\19"] = "Select",
	R = "Replace",
	c = "Command",
	t = "Terminal",
}
local function colors()
	local function hl(name)
		return api.nvim_get_hl(0, { name = name, link = false })
	end
	local bg = hl("CursorLine").bg or hl("StatusLine").bg
	for name, source in pairs({
		Normal = "Function",
		Insert = "Keyword",
		Visual = "DiagnosticError",
		Select = "DiagnosticError",
		Replace = "DiagnosticHint",
		Command = "DiagnosticWarn",
		Terminal = "String",
		Error = "DiagnosticError",
		Warn = "DiagnosticWarn",
		Text = "Normal",
	}) do
		api.nvim_set_hl(
			0,
			"UserStatus" .. name,
			{ fg = hl(source).fg, bg = bg, bold = name ~= "Text" }
		)
	end
end
colors()
api.nvim_create_autocmd("ColorScheme", { group = group, callback = colors })
local redraw_pending = false
api.nvim_create_autocmd({
	"Progress",
	"RecordingEnter",
	"RecordingLeave",
	"ModeChanged",
	"CmdAtom",
	"DiagnosticChanged",
}, {
	group = group,
	callback = function()
		if redraw_pending then
			return
		end
		redraw_pending = true
		vim.schedule(function()
			redraw_pending = false
			vim.cmd.redrawstatus()
		end)
	end,
})

local function literal(s)
	return (s:gsub("%%", "%%%%"))
end
local function render()
	local win = tonumber(vim.g.statusline_winid) or 0
	if win ~= 0 and win ~= api.nvim_get_current_win() then
		return "%f %y %m"
	end
	local mode = modes[vim.fn.mode():sub(1, 1)] or "Normal"
	local reg = vim.fn.reg_recording()
	local parts = {
		"%#UserStatus" .. mode .. "#",
		reg ~= "" and "Recording @" .. reg or mode:upper(),
	}
	if vim.bo.modified then
		table.insert(parts, "+")
	elseif vim.bo.readonly or not vim.bo.modifiable then
		table.insert(parts, "-")
	end
	local cursors = #api.nvim_buf_get_extmarks(0, ns, 0, -1, {})
	if cursors > 0 then
		table.insert(parts, "MC:" .. cursors)
	end
	local counts = vim.diagnostic.count(0)
	for _, name in ipairs({ "Error", "Warn" }) do
		local n = counts[vim.diagnostic.severity[name:upper()]]
		if n and n > 0 then
			table.insert(parts, "%#UserStatus" .. name .. "#" .. name:sub(1, 1) .. n)
		end
	end
	table.insert(parts, "%#UserStatusText#%w%r%q")
	local progress = vim.ui.progress_status()
	if progress ~= "" then
		table.insert(parts, literal(progress))
	end
	table.insert(parts, "%=%p%%(%l/%L), %c %<%f")
	if vim.v.hlsearch == 1 then
		local ok, count =
			pcall(vim.fn.searchcount, { maxcount = 9999, timeout = 20 })
		if ok and count.total and count.total > 0 then
			table.insert(
				parts,
				literal(vim.fn.strcharpart(vim.fn.strtrans(vim.fn.getreg("/")), 0, 32))
					.. ("[%d/%d]"):format(count.current, count.total)
			)
		end
	end
	if vim.bo.filetype ~= "" then
		table.insert(parts, literal(vim.bo.filetype))
	end
	return table.concat(parts, " ")
end
vim.o.statusline = "%!v:lua.require'core.statusline'.render()"
return { render = render }
