--- Route system clipboard writes through OSC 52 inside Herdr.
--- Herdr servers on desktop hosts (e.g. workstation) inherit DISPLAY /
--- WAYLAND_DISPLAY even when viewed from a federated remote client (e.g. laptop).
--- Emitting OSC 52 lets Herdr forward every copy to whichever client is active
--- right now (local or remote), while paste reads the unnamed register without
--- blocking on an unanswered OSC 52 read request (use Ctrl+Shift+V to paste
--- from the foreground terminal's clipboard).
local env = require("core.env")

local M = {}

local function unnamed_paste()
	return { vim.split(vim.fn.getreg('"'), "\n", { plain = true }), vim.fn.getregtype('"') }
end

---@param lines string[]
---@return boolean ok
function M.emit_osc52(lines)
	local ok, osc52 = pcall(require, "vim.ui.clipboard.osc52")
	if not ok or not osc52 or not osc52.copy then
		return false
	end
	return pcall(osc52.copy("+"), lines)
end

function M.setup()
	if not (env.in_herdr or env.herdr_scrollback) then
		return false
	end

	local ok, osc52 = pcall(require, "vim.ui.clipboard.osc52")
	if not ok or not osc52 or not osc52.copy then
		return false
	end

	vim.g.clipboard = {
		name = "OSC 52 (Herdr)",
		copy = {
			["+"] = osc52.copy("+"),
			["*"] = osc52.copy("*"),
		},
		paste = {
			["+"] = unnamed_paste,
			["*"] = unnamed_paste,
		},
	}
	return true
end

return M
