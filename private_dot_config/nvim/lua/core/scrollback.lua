--- Lightweight unified scrollback pager for Herdr and Kitty overlays.
--- Renders unwrapped ANSI output onto a normal read-only scratch buffer using
--- extmarks so truecolor/256-color styling survives while visual yanks copy
--- intact logical lines without terminal-width truncation.
local env = require("core.env")
local herdr_clipboard = require("core.herdr_clipboard")

local M = {}

local NS = vim.api.nvim_create_namespace("user.dotfiles_scrollback")
local MAX_HL_GROUPS = 1024
M.MAX_HL_GROUPS = MAX_HL_GROUPS

local FALLBACK_16 = {
	[0] = "#1f1d2e",
	[1] = "#eb6f92",
	[2] = "#31748f",
	[3] = "#f6c177",
	[4] = "#9ccfd8",
	[5] = "#c4a7e7",
	[6] = "#ebbcba",
	[7] = "#e0def4",
	[8] = "#6e6a86",
	[9] = "#eb6f92",
	[10] = "#31748f",
	[11] = "#f6c177",
	[12] = "#9ccfd8",
	[13] = "#c4a7e7",
	[14] = "#ebbcba",
	[15] = "#e0def4",
}

local CUBE_STEPS = { 0, 95, 135, 175, 215, 255 }

local HINTS_PATTERN = table.concat({
	[=[https\?://[^[:space:]"'<>]\+]=],
	[=[file://[^[:space:]"'<>]\+]=],
	[=[\%(\~/\|/\|\.\./\|\./\|[[:alnum:]_-]\+/\)[^[:space:]"'<>)\]]\+]=],
	[=[\<[0-9a-f]\{7,40\}\>]=],
	[=[\<\d\{1,3\}\.\d\{1,3\}\.\d\{1,3\}\.\d\{1,3\}\(:\d\+\)\?\>]=],
}, [[\|]])
M.HINTS_PATTERN = HINTS_PATTERN

local CJK_TRAILING_PUNCT = { "。", "，", "；", "：", "！", "？", "）", "】", "》", "」", "』" }

function M.clean_hint_text(text)
	if not text or text == "" then
		return ""
	end
	local s = text
	while #s > 0 do
		local trimmed = s:gsub("[.,;!?]+$", "")
		if trimmed ~= s then
			s = trimmed
		elseif s:sub(-1) == ":" then
			s = s:sub(1, -2)
		elseif s:sub(-1) == ")" then
			local _, opens = s:gsub("%(", "")
			local _, closes = s:gsub("%)", "")
			if closes > opens then
				s = s:sub(1, -2)
			else
				break
			end
		elseif s:sub(-1) == "]" then
			local _, opens = s:gsub("%[", "")
			local _, closes = s:gsub("%]", "")
			if closes > opens then
				s = s:sub(1, -2)
			else
				break
			end
		else
			local cjk_trimmed = s
			for _, punct in ipairs(CJK_TRAILING_PUNCT) do
				if cjk_trimmed:sub(-#punct) == punct then
					cjk_trimmed = cjk_trimmed:sub(1, -(#punct + 1))
					break
				end
			end
			if cjk_trimmed ~= s then
				s = cjk_trimmed
			else
				break
			end
		end
	end
	return s
end

local function color_from_16(idx)
	return vim.g["terminal_color_" .. idx] or FALLBACK_16[idx]
end

local function color_from_256(n)
	if n < 0 or n > 255 then
		return nil
	end
	if n < 16 then
		return color_from_16(n)
	end
	if n < 232 then
		local v = n - 16
		local r = CUBE_STEPS[math.floor(v / 36) + 1]
		local g = CUBE_STEPS[math.floor((v % 36) / 6) + 1]
		local b = CUBE_STEPS[(v % 6) + 1]
		return string.format("#%02x%02x%02x", r, g, b)
	end
	local gray = 8 + (n - 232) * 10
	return string.format("#%02x%02x%02x", gray, gray, gray)
end

local function comment_fg_hex()
	local h = vim.api.nvim_get_hl(0, { name = "Comment", link = false })
	return h.fg and string.format("#%06x", h.fg) or "#6e6a86"
end

local function new_state()
	return {
		fg = nil,
		bg = nil,
		bold = false,
		dim = false,
		italic = false,
		underline = false,
		strikethrough = false,
		reverse = false,
	}
end

local function reset_state(state)
	state.fg = nil
	state.bg = nil
	state.bold = false
	state.dim = false
	state.italic = false
	state.underline = false
	state.strikethrough = false
	state.reverse = false
end

local function apply_extended_color(params, idx, target_is_fg, state)
	local mode = params[idx + 1]
	if mode == 5 and params[idx + 2] then
		local hex = color_from_256(params[idx + 2])
		if target_is_fg then
			state.fg = hex
		else
			state.bg = hex
		end
		return idx + 3
	elseif mode == 2 then
		-- Handle both 38;2;R;G;B and ITU T.416 38:2:CS:R:G:B forms.
		local r, g, b, step
		if params[idx + 4] and params[idx + 5] and params._colon then
			r, g, b, step = params[idx + 3], params[idx + 4], params[idx + 5], 6
		elseif params[idx + 4] then
			r, g, b, step = params[idx + 2], params[idx + 3], params[idx + 4], 5
		end
		if r and g and b then
			local hex = string.format(
				"#%02x%02x%02x",
				math.max(0, math.min(255, r)),
				math.max(0, math.min(255, g)),
				math.max(0, math.min(255, b))
			)
			if target_is_fg then
				state.fg = hex
			else
				state.bg = hex
			end
			return idx + step
		end
	end
	return idx + 1
end

local function apply_sgr(param_str, state)
	if param_str == "" then
		reset_state(state)
		return
	end

	local tokens = {}
	for part in (param_str .. ";"):gmatch("([^;]*);") do
		table.insert(tokens, part)
	end

	local i = 1
	while i <= #tokens do
		local tok = tokens[i]
		if tok:find(":", 1, true) then
			local sub = { _colon = true }
			for p in (tok .. ":"):gmatch("([^:]*):") do
				table.insert(sub, tonumber(p) or 0)
			end
			local code = sub[1]
			if code == 38 or code == 48 then
				apply_extended_color(sub, 1, code == 38, state)
			elseif code == 4 then
				state.underline = (sub[2] or 1) ~= 0
			end
			i = i + 1
		else
			local code = tok == "" and 0 or (tonumber(tok) or 0)
			if code == 0 then
				reset_state(state)
			elseif code == 1 then
				state.bold = true
			elseif code == 2 then
				state.dim = true
			elseif code == 3 then
				state.italic = true
			elseif code == 4 then
				state.underline = true
			elseif code == 7 then
				state.reverse = true
			elseif code == 9 then
				state.strikethrough = true
			elseif code == 22 then
				state.bold = false
				state.dim = false
			elseif code == 23 then
				state.italic = false
			elseif code == 24 then
				state.underline = false
			elseif code == 27 then
				state.reverse = false
			elseif code == 29 then
				state.strikethrough = false
			elseif code >= 30 and code <= 37 then
				state.fg = color_from_16(code - 30)
			elseif code == 38 or code == 48 then
				local nums = {}
				for j = i, math.min(#tokens, i + 4) do
					table.insert(nums, tonumber(tokens[j]) or -1)
				end
				local consumed = apply_extended_color(nums, 1, code == 38, state) - 1
				i = i + consumed
				goto next_tok
			elseif code == 39 then
				state.fg = nil
			elseif code >= 40 and code <= 47 then
				state.bg = color_from_16(code - 40)
			elseif code == 49 then
				state.bg = nil
			elseif code >= 90 and code <= 97 then
				state.fg = color_from_16(code - 90 + 8)
			elseif code >= 100 and code <= 107 then
				state.bg = color_from_16(code - 100 + 8)
			end
			i = i + 1
		end
		::next_tok::
	end
end

local hl_cache = {}
local hl_counter = 0

local function hl_group_for(state, dim_fallback)
	local fg = state.fg
	if not fg and state.dim then
		fg = dim_fallback
	end
	if
		not fg
		and not state.bg
		and not state.bold
		and not state.italic
		and not state.underline
		and not state.strikethrough
		and not state.reverse
	then
		return nil
	end

	local key = table.concat({
		fg or "",
		state.bg or "",
		state.bold and "1" or "0",
		state.italic and "1" or "0",
		state.underline and "1" or "0",
		state.strikethrough and "1" or "0",
		state.reverse and "1" or "0",
	}, "|")
	local existing = hl_cache[key]
	if existing then
		return existing
	end

	-- Cap dynamically created highlight groups so dense truecolor captures never
	-- exhaust Neovim's global highlight table (E849).
	if hl_counter >= MAX_HL_GROUPS then
		return nil
	end

	hl_counter = hl_counter + 1
	local name = "HerdrScrollbackHl" .. hl_counter
	local spec = {}
	if fg then
		spec.fg = fg
	end
	if state.bg then
		spec.bg = state.bg
	end
	if state.bold then
		spec.bold = true
	end
	if state.italic then
		spec.italic = true
	end
	if state.underline then
		spec.underline = true
	end
	if state.strikethrough then
		spec.strikethrough = true
	end
	if state.reverse then
		spec.reverse = true
	end
	vim.api.nvim_set_hl(0, name, spec)
	hl_cache[key] = name
	return name
end

--- Parse a list of raw ANSI lines into plain text lines and extmark spans.
---@param raw_lines string[]
---@return string[], table[]
function M.parse_ansi_lines(raw_lines)
	local dim_fallback = comment_fg_hex()
	local state = new_state()
	local plain_lines = {}
	local all_spans = {}

	for row_idx, raw in ipairs(raw_lines) do
		local line = raw:gsub("\r", "")
		local len = #line
		local pos = 1
		local col = 0
		local chunks = {}
		local row_spans = {}

		while pos <= len do
			local esc = line:find("\27", pos, true)
			local seg_end = esc and (esc - 1) or len
			if seg_end >= pos then
				local chunk = line:sub(pos, seg_end)
				table.insert(chunks, chunk)
				local hl = hl_group_for(state, dim_fallback)
				if hl then
					table.insert(row_spans, { col, col + #chunk, hl })
				end
				col = col + #chunk
			end

			if not esc then
				break
			end

			local next_ch = line:sub(esc + 1, esc + 1)
			if next_ch == "[" then
				local s, e, params, _, final = line:find("^%[([%d;:<=>?]*)([ -/]*)([@-~])", esc + 1)
				if s then
					if final == "m" and not params:find("[<=>?]") then
						apply_sgr(params, state)
					end
					pos = e + 1
				else
					pos = esc + 2
				end
			elseif next_ch == "]" then
				local bel = line:find("\7", esc + 2, true)
				local st = line:find("\27\\", esc + 2, true)
				if bel and (not st or bel < st) then
					pos = bel + 1
				elseif st then
					pos = st + 2
				else
					break
				end
			elseif next_ch == "P" or next_ch == "_" or next_ch == "^" or next_ch == "X" then
				local st = line:find("\27\\", esc + 2, true)
				if st then
					pos = st + 2
				else
					break
				end
			elseif next_ch:match("[%(%)%*%+%-%./]") then
				pos = esc + 3
			else
				pos = esc + 2
			end
		end

		plain_lines[row_idx] = table.concat(chunks)
		all_spans[row_idx] = row_spans
	end

	-- Drop trailing blank padding lines so `G` lands on the last real output.
	while #plain_lines > 1 and plain_lines[#plain_lines]:match("^%s*$") do
		table.remove(plain_lines)
		table.remove(all_spans)
	end

	return plain_lines, all_spans
end

local function active_backend()
	if env.kitty_scrollback or vim.env.DOTFILES_SCROLLBACK_BACKEND == "kitty" then
		return "kitty"
	end
	return "herdr"
end

--- Copy text to the active clipboard transport:
--- - Herdr backend: always OSC 52 (unless HERDR_SCROLLBACK_OSC52=0) so Herdr
---   forwards it to whichever client is currently attached (local or remote).
--- - Kitty backend: local system clipboard first (falling back to OSC 52).
---@param text string
---@return boolean ok, boolean used_osc52
function M.copy_text(text)
	local lines = vim.split(text, "\n", { plain = true })
	pcall(vim.fn.setreg, '"', text, "v")

	local backend = active_backend()
	if backend == "kitty" then
		if vim.fn.has("clipboard") == 1 then
			local ok_call, ret = pcall(vim.fn.setreg, "+", text, "v")
			if ok_call and ret == 0 then
				return true, false
			end
		end
		local sent = herdr_clipboard.emit_osc52(lines)
		return sent, sent
	end

	if vim.env.HERDR_SCROLLBACK_OSC52 == "0" then
		if vim.fn.has("clipboard") == 1 then
			local ok_call, ret = pcall(vim.fn.setreg, "+", text, "v")
			if ok_call and ret == 0 then
				return true, false
			end
		end
		return false, false
	end

	local sent = herdr_clipboard.emit_osc52(lines)
	return sent, sent
end

local function close_after_copy(used_osc52)
	if used_osc52 then
		-- Give OSC 52 bytes a brief tick to flush through Herdr before closing the overlay.
		vim.defer_fn(function()
			vim.cmd("qa!")
		end, 20)
	else
		vim.cmd("qa!")
	end
end

local function has_unsafe_pty_chars(text)
	-- Reject CR, LF, NUL, C0 controls (except TAB \t), and DEL so raw PTY writes
	-- cannot auto-execute shell commands or inject terminal escape sequences.
	return text:find("[%z\1-\8\10-\31\127]") ~= nil
end

local function send_via_socket(sock_path, pane_id, text)
	local pipe = vim.uv.new_pipe(false)
	if not pipe then
		return false, "failed to create Unix socket pipe"
	end

	local done = false
	local ok_resp = false
	local err_msg = "Herdr socket timeout"
	local buf = ""

	local function finish(success, msg)
		if done then
			return
		end
		done = true
		ok_resp = success
		err_msg = msg or ""
		if not pipe:is_closing() then
			pcall(pipe.read_stop, pipe)
			pcall(pipe.close, pipe)
		end
	end

	pipe:connect(sock_path, function(conn_err)
		if conn_err then
			finish(false, tostring(conn_err))
			return
		end
		pipe:read_start(function(read_err, chunk)
			if read_err then
				finish(false, tostring(read_err))
				return
			end
			if not chunk then
				finish(false, "socket closed before response")
				return
			end
			buf = buf .. chunk
			local nl = buf:find("\n", 1, true)
			if not nl then
				return
			end
			local line = buf:sub(1, nl - 1)
			local decoded_ok, decoded = pcall(vim.json.decode, line)
			if not decoded_ok or type(decoded) ~= "table" then
				finish(false, "invalid socket JSON response")
				return
			end
			if decoded.error then
				local msg = type(decoded.error) == "table" and (decoded.error.message or decoded.error.code)
					or tostring(decoded.error)
				finish(false, tostring(msg))
				return
			end
			finish(true, "")
		end)

		local payload = vim.json.encode({
			id = "herdr_scrollback_paste",
			method = "pane.send_text",
			params = { pane_id = pane_id, text = text },
		}) .. "\n"
		pipe:write(payload, function(write_err)
			if write_err then
				finish(false, tostring(write_err))
			end
		end)
	end)

	vim.wait(3000, function()
		return done
	end, 5)
	if not done then
		finish(false, "Herdr socket timeout")
	end
	return ok_resp, err_msg
end

local function send_to_kitty_window(text)
	local win_id = vim.env.DOTFILES_SCROLLBACK_KITTY_WINDOW_ID
	local match = (win_id and win_id ~= "") and ("id:" .. win_id) or "state:overlay_parent"
	local cmd = { "kitten", "@" }
	local sock = vim.env.KITTY_LISTEN_ON
	if sock and sock ~= "" then
		table.insert(cmd, "--to")
		table.insert(cmd, sock)
	end
	table.insert(cmd, "send-text")
	table.insert(cmd, "--match")
	table.insert(cmd, match)
	table.insert(cmd, "--stdin")
	table.insert(cmd, "--bracketed-paste=auto")
	local res = vim.system(cmd, { stdin = text }):wait(3000)
	if res.code ~= 0 then
		vim.notify("Kitty send-text failed: " .. vim.trim(res.stderr or ""), vim.log.levels.ERROR)
		return false
	end
	return true
end

--- Safely send single-line text back to the source Herdr pane or Kitty window.
--- Multiline or control-containing text is routed to the clipboard instead so raw
--- PTY bytes cannot execute commands at a shell prompt.
---@param text string
---@return boolean sent
function M.send_to_active_pane(text)
	if text == "" then
		return false
	end

	if has_unsafe_pty_chars(text) then
		local copied = M.copy_text(text)
		if copied then
			vim.notify(
				"Multiline/control text copied to clipboard instead of raw PTY paste (use Ctrl+Shift+V to paste safely)",
				vim.log.levels.WARN
			)
		else
			vim.notify(
				"Refused raw PTY paste for multiline/control text, and clipboard copy failed",
				vim.log.levels.ERROR
			)
		end
		return false
	end

	if active_backend() == "kitty" then
		return send_to_kitty_window(text)
	end

	local pane_id = vim.env.HERDR_SCROLLBACK_PANE_ID or vim.env.HERDR_ACTIVE_PANE_ID
	if not pane_id or pane_id == "" then
		vim.notify("Herdr scrollback: missing target pane id", vim.log.levels.ERROR)
		return false
	end

	local sock_path = vim.env.HERDR_SOCKET_PATH
	if sock_path and sock_path ~= "" then
		local ok, err = send_via_socket(sock_path, pane_id, text)
		if not ok then
			vim.notify("Herdr socket paste failed: " .. err, vim.log.levels.ERROR)
		end
		return ok
	end

	-- Fallback when HERDR_SOCKET_PATH is unavailable: avoid argv corruption if
	-- text starts with `-` (Herdr joins args[1..] without stripping `--`).
	if text:sub(1, 1) == "-" then
		M.copy_text(text)
		vim.notify("HERDR_SOCKET_PATH unavailable for flag-like text; copied to clipboard instead", vim.log.levels.WARN)
		return false
	end

	local herdr_bin = vim.env.HERDR_SCROLLBACK_BIN or vim.env.HERDR_BIN_PATH or "herdr"
	local res = vim.system({ herdr_bin, "pane", "send-text", pane_id, text }):wait(3000)
	if res.code ~= 0 then
		vim.notify("Herdr send-text failed: " .. vim.trim(res.stderr or ""), vim.log.levels.ERROR)
		return false
	end
	return true
end

local function visual_selection_text()
	-- Delegate extraction to Vim's native visual yank rather than getregion(),
	-- because getregion() does not honor `$` (MAXCOL) in Visual-Block (<C-v>)
	-- mode and truncates longer lines to the cursor line's column.
	local saved = vim.fn.getreginfo("z")
	vim.cmd('noautocmd silent normal! "zy')
	local text = vim.fn.getreg("z")
	local regtype = vim.fn.getregtype("z")
	vim.fn.setreg("z", saved)
	if regtype == "V" and text:sub(-1) == "\n" then
		text = text:sub(1, -2)
	end
	return text
end

local function extract_flash_match(buf, match)
	local srow = match.pos[1] - 1
	local scol = match.pos[2]
	local erow = match.end_pos[1] - 1
	local ecol = match.end_pos[2]
	local end_line = vim.api.nvim_buf_get_lines(buf, erow, erow + 1, false)[1] or ""
	local ch_len = math.max(1, vim.fn.strlen(vim.fn.strcharpart(end_line:sub(ecol + 1), 0, 1)))
	local ecol_excl = math.min(#end_line, ecol + ch_len)
	local pieces = vim.api.nvim_buf_get_text(buf, srow, scol, erow, ecol_excl, {})
	return M.clean_hint_text(table.concat(pieces, "\n"))
end

local function copy_and_close(text)
	local ok, used_osc52 = M.copy_text(text)
	if ok then
		close_after_copy(used_osc52)
	else
		vim.notify("Failed to copy selection to clipboard", vim.log.levels.ERROR)
	end
end

local function hints_pick(buf, action_kind)
	local ok, flash = pcall(require, "flash")
	if not ok then
		vim.notify("flash.nvim is not installed yet (run :Lazy sync)", vim.log.levels.WARN)
		return
	end
	flash.jump({
		pattern = HINTS_PATTERN,
		search = {
			mode = "search",
			max_length = 0,
			incremental = false,
		},
		label = {
			after = { 0, 0 },
			uppercase = false,
		},
		action = function(match)
			local text = extract_flash_match(buf, match)
			if text == "" then
				return
			end
			if action_kind == "paste" then
				if M.send_to_active_pane(text) then
					vim.cmd("qa!")
				end
			else
				copy_and_close(text)
			end
		end,
	})
end

local function populate_buffer(buf, raw_lines)
	local plain_lines, all_spans = M.parse_ansi_lines(raw_lines)
	vim.bo[buf].modifiable = true
	vim.api.nvim_buf_clear_namespace(buf, NS, 0, -1)
	vim.api.nvim_buf_set_lines(buf, 0, -1, false, plain_lines)
	for row_idx, spans in ipairs(all_spans) do
		local row = row_idx - 1
		for _, span in ipairs(spans) do
			vim.api.nvim_buf_set_extmark(buf, NS, row, span[1], {
				end_col = span[2],
				hl_group = span[3],
				priority = 50,
			})
		end
	end
	vim.bo[buf].modifiable = false
	vim.bo[buf].modified = false

	local last_line = math.max(1, vim.api.nvim_buf_line_count(buf))
	pcall(vim.api.nvim_win_set_cursor, 0, { last_line, 0 })
	vim.cmd("normal! zb")
end

local function deep_reload(buf)
	local pane_id = vim.env.HERDR_SCROLLBACK_PANE_ID or vim.env.HERDR_ACTIVE_PANE_ID
	if not pane_id or pane_id == "" then
		return
	end
	local herdr_bin = vim.env.HERDR_SCROLLBACK_BIN or vim.env.HERDR_BIN_PATH or "herdr"
	local lines = vim.env.HERDR_SCROLLBACK_LINES or "50000"
	local res = vim.system({
		herdr_bin,
		"pane",
		"read",
		pane_id,
		"--source",
		"recent-unwrapped",
		"--lines",
		lines,
	}):wait(10000)
	if res.code ~= 0 then
		vim.notify("Deep reload failed: " .. vim.trim(res.stderr or ""), vim.log.levels.WARN)
		return
	end
	local raw = vim.split(res.stdout or "", "\n", { plain = true })
	populate_buffer(buf, raw)
end

function M.open()
	local backend = active_backend()
	local file = vim.env.DOTFILES_SCROLLBACK_FILE or vim.env.HERDR_SCROLLBACK_FILE
	local raw_lines = {}
	if file and file ~= "" and vim.uv.fs_stat(file) then
		raw_lines = vim.fn.readfile(file)
	end

	local buf = vim.api.nvim_get_current_buf()
	vim.bo[buf].buftype = "nofile"
	vim.bo[buf].bufhidden = "wipe"
	vim.bo[buf].swapfile = false
	vim.bo[buf].undolevels = -1
	vim.bo[buf].filetype = "dotfiles_scrollback"

	if backend == "kitty" then
		local win_id = vim.env.DOTFILES_SCROLLBACK_KITTY_WINDOW_ID or ""
		pcall(vim.api.nvim_buf_set_name, buf, "kitty://scrollback/" .. win_id)
	else
		local pane_id = vim.env.HERDR_SCROLLBACK_PANE_ID or ""
		pcall(vim.api.nvim_buf_set_name, buf, "herdr://scrollback/" .. pane_id)
	end

	vim.wo.number = false
	vim.wo.relativenumber = false
	vim.wo.signcolumn = "no"
	vim.wo.foldcolumn = "0"
	vim.wo.foldenable = false
	vim.wo.wrap = true
	vim.wo.linebreak = false
	vim.wo.cursorline = false
	vim.wo.scrolloff = 2
	vim.o.ignorecase = true
	vim.o.smartcase = true
	if backend == "kitty" then
		vim.wo.winbar =
			"%#Comment# y/<CR>: copy & quit  ·  p: paste to window  ·  s: flash  ·  f/F: hints copy/paste  ·  q: quit %*"
	else
		vim.wo.winbar =
			"%#Comment# y/<CR>: copy & quit  ·  p: paste to pane  ·  s: flash  ·  f/F: hints copy/paste  ·  R: deep reload  ·  q: quit %*"
	end

	populate_buffer(buf, raw_lines)

	local function bmap(mode, lhs, rhs, desc)
		vim.keymap.set(mode, lhs, rhs, { buffer = buf, silent = true, desc = desc })
	end

	bmap("x", "y", function()
		copy_and_close(visual_selection_text())
	end, "Copy selection and close pager")

	bmap("x", "<CR>", function()
		copy_and_close(visual_selection_text())
	end, "Copy selection and close pager")

	bmap("x", "p", function()
		local text = visual_selection_text()
		if text ~= "" and M.send_to_active_pane(text) then
			vim.cmd("qa!")
		end
	end, "Paste single-line selection into source terminal and close")

	bmap("n", "yy", function()
		copy_and_close(vim.api.nvim_get_current_line())
	end, "Copy current line and close pager")

	bmap("n", "Y", function()
		copy_and_close(vim.api.nvim_get_current_line())
	end, "Copy current line and close pager")

	bmap("n", "q", "<cmd>qa!<cr>", "Close scrollback pager")
	bmap("n", "<Esc>", "<cmd>qa!<cr>", "Close scrollback pager")

	bmap("n", "f", function()
		hints_pick(buf, "copy")
	end, "Flash hints: copy URL, path, or commit hash")

	bmap("n", "<leader>u", function()
		hints_pick(buf, "copy")
	end, "Flash hints: copy URL, path, or commit hash")

	bmap("n", "F", function()
		hints_pick(buf, "paste")
	end, "Flash hints: paste URL, path, or commit hash to terminal")

	if backend == "herdr" then
		bmap("n", "R", function()
			deep_reload(buf)
		end, "Deep plain-text reload (scrolls idle full-screen agents)")
	end

	if vim.env.DOTFILES_SCROLLBACK_SEARCH == "1" or vim.env.HERDR_SCROLLBACK_SEARCH == "1" then
		vim.schedule(function()
			vim.api.nvim_feedkeys("?", "n", false)
		end)
	end
end

function M.setup()
	if not env.scrollback_pager then
		return
	end

	-- Ensure manual `+` / `*` yanks inside Herdr overlays route via OSC 52 even
	-- if setup() is called standalone (no-op for bare Kitty overlays).
	herdr_clipboard.setup()

	vim.api.nvim_create_autocmd("VimEnter", {
		group = vim.api.nvim_create_augroup("user.dotfiles_scrollback", { clear = true }),
		once = true,
		callback = function()
			M.open()
		end,
		desc = "Open unified terminal scrollback pager",
	})
end

return M
