--- Lightweight unified scrollback pager for Herdr and Kitty overlays.
--- Renders terminal-exact visual rows (nowrap, tabstop=8) onto a read-only
--- scratch buffer with transparent background and ANSI extmarks so entering
--- scrollback freezes the screen 1:1 with zero wrap drift, while tracking
--- soft-wrap boundaries so visual copy, yy/Y, hints, and `gw` preserve intact
--- logical lines.
local env = require("core.env")
local herdr_clipboard = require("core.herdr_clipboard")
local nav = require("core.nav")

local M = {}

local NS = vim.api.nvim_create_namespace("user.dotfiles_scrollback")
local BADGE_NS = vim.api.nvim_create_namespace("user.dotfiles_scrollback_badge")
local HELP_NS = vim.api.nvim_create_namespace("user.dotfiles_scrollback_help")
local MAX_HL_GROUPS = 1024
M.MAX_HL_GROUPS = MAX_HL_GROUPS

-- Neutral ANSI-16 fallbacks used only when neither Kitty's live ColorProfile
-- nor the active Neovim colorscheme defines g:terminal_color_0..15.
local FALLBACK_16_DARK = {
	[0] = "#2a2a2e",
	[1] = "#e06c75",
	[2] = "#98c379",
	[3] = "#e5c07b",
	[4] = "#61afef",
	[5] = "#c678dd",
	[6] = "#56b6c2",
	[7] = "#dcdfe4",
	[8] = "#6c7086",
	[9] = "#e06c75",
	[10] = "#98c379",
	[11] = "#e5c07b",
	[12] = "#61afef",
	[13] = "#c678dd",
	[14] = "#56b6c2",
	[15] = "#ffffff",
}

local FALLBACK_16_LIGHT = {
	[0] = "#5c5f77",
	[1] = "#d20f39",
	[2] = "#40a02b",
	[3] = "#df8e1d",
	[4] = "#1e66f5",
	[5] = "#8839ef",
	[6] = "#179299",
	[7] = "#4c4f69",
	[8] = "#8c8fa1",
	[9] = "#d20f39",
	[10] = "#40a02b",
	[11] = "#df8e1d",
	[12] = "#1e66f5",
	[13] = "#8839ef",
	[14] = "#179299",
	[15] = "#303446",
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

local function is_hex_color(val)
	return type(val) == "string" and val:match("^#%x%x%x%x%x%x$") ~= nil
end

local function hex_is_light(hex)
	if not is_hex_color(hex) then
		return vim.o.background == "light"
	end
	local r = tonumber(hex:sub(2, 3), 16) or 0
	local g = tonumber(hex:sub(4, 5), 16) or 0
	local b = tonumber(hex:sub(6, 7), 16) or 0
	return (0.299 * r + 0.587 * g + 0.114 * b) > 140
end

local function hl_hex(group, attr)
	local ok, h = pcall(vim.api.nvim_get_hl, 0, { name = group, link = false })
	if not ok or type(h) ~= "table" or type(h[attr]) ~= "number" then
		return nil
	end
	return string.format("#%06x", h[attr])
end

local function parse_json_env(var_name)
	local raw = vim.env[var_name]
	if not raw or raw == "" then
		return nil
	end
	local ok, decoded = pcall(vim.json.decode, raw)
	if ok and type(decoded) == "table" then
		return decoded
	end
	return nil
end

--- Resolve the active scrollback palette:
--- 1. Live Kitty ColorProfile from DOTFILES_SCROLLBACK_COLORS (if present)
--- 2. Active Neovim colorscheme's g:terminal_color_0..15
--- 3. Light/dark neutral fallback derived from background polarity
---@return table
function M.resolve_palette()
	local kitty_colors = parse_json_env("DOTFILES_SCROLLBACK_COLORS") or {}
	local bg = is_hex_color(kitty_colors.bg) and kitty_colors.bg or hl_hex("Normal", "bg")
	local is_light = is_hex_color(kitty_colors.bg) and hex_is_light(kitty_colors.bg) or (vim.o.background == "light")
	local fallback = is_light and FALLBACK_16_LIGHT or FALLBACK_16_DARK

	local ansi = {}
	for idx = 0, 15 do
		local kc = kitty_colors["c" .. idx]
		local tc = vim.g["terminal_color_" .. idx]
		if is_hex_color(kc) then
			ansi[idx] = kc
		elseif is_hex_color(tc) then
			ansi[idx] = tc
		else
			ansi[idx] = fallback[idx]
		end
	end

	local fg = is_hex_color(kitty_colors.fg) and kitty_colors.fg
		or hl_hex("Normal", "fg")
		or (is_light and "#4c4f69" or "#dcdfe4")
	local sel_bg = is_hex_color(kitty_colors.sel_bg) and kitty_colors.sel_bg or nil
	local sel_fg = is_hex_color(kitty_colors.sel_fg) and kitty_colors.sel_fg or nil
	local dim_fg = hl_hex("Comment", "fg") or ansi[8]

	return {
		is_light = is_light,
		bg = bg,
		fg = fg,
		sel_bg = sel_bg,
		sel_fg = sel_fg,
		dim_fg = dim_fg,
		ansi = ansi,
	}
end

local active_palette = nil

local function get_palette()
	if not active_palette then
		active_palette = M.resolve_palette()
	end
	return active_palette
end

local function color_from_16(idx, palette)
	local pal = palette or get_palette()
	return pal.ansi[idx] or (pal.is_light and FALLBACK_16_LIGHT[idx] or FALLBACK_16_DARK[idx])
end

local function color_from_256(n, palette)
	if n < 0 or n > 255 then
		return nil
	end
	if n < 16 then
		return color_from_16(n, palette)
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

local function apply_extended_color(params, idx, target_is_fg, state, palette)
	local mode = params[idx + 1]
	if mode == 5 and params[idx + 2] then
		local hex = color_from_256(params[idx + 2], palette)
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

local function apply_sgr(param_str, state, palette)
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
				apply_extended_color(sub, 1, code == 38, state, palette)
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
				state.fg = color_from_16(code - 30, palette)
			elseif code == 38 or code == 48 then
				local nums = {}
				for j = i, math.min(#tokens, i + 4) do
					table.insert(nums, tonumber(tokens[j]) or -1)
				end
				local consumed = apply_extended_color(nums, 1, code == 38, state, palette) - 1
				i = i + consumed
				goto next_tok
			elseif code == 39 then
				state.fg = nil
			elseif code >= 40 and code <= 47 then
				state.bg = color_from_16(code - 40, palette)
			elseif code == 49 then
				state.bg = nil
			elseif code >= 90 and code <= 97 then
				state.fg = color_from_16(code - 90 + 8, palette)
			elseif code >= 100 and code <= 107 then
				state.bg = color_from_16(code - 100 + 8, palette)
			end
			i = i + 1
		end
		::next_tok::
	end
end

local hl_cache = {}
local hl_counter = 0

local function reset_hl_cache()
	hl_cache = {}
	hl_counter = 0
end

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

--- Split Kitty's `window.as_text(add_wrap_markers=True)` byte stream into
--- visual rows and per-row soft-wrap flags.
--- Kitty marks hard breaks with `\r\n`, soft-wrapped continuations with bare
--- `\r`, and ends the final screen row with a trailing `\r`.
---@param raw_bytes string
---@return string[] visual_raw, boolean[] soft_wraps
function M.split_kitty_wrapped(raw_bytes)
	if not raw_bytes or raw_bytes == "" then
		return { "" }, { false }
	end
	local s = raw_bytes
	if s:sub(-1) == "\r" then
		s = s:sub(1, -2)
	end

	local visual_raw = {}
	local soft_wraps = {}
	local logical_records = vim.split(s, "\r\n", { plain = true })
	for _, record in ipairs(logical_records) do
		local segs = vim.split(record, "\r", { plain = true })
		for j, seg in ipairs(segs) do
			table.insert(visual_raw, seg)
			table.insert(soft_wraps, j < #segs)
		end
	end

	if #visual_raw == 0 then
		return { "" }, { false }
	end
	return visual_raw, soft_wraps
end

--- Align visual rows (`herdr pane read --source recent`) against plain logical
--- lines (`--source recent-unwrapped`) from the bottom up to recover exact
--- soft-wrap boundaries even across `--lines` top truncation or a brief tail
--- race between the two reads.
---@param visual_plain string[]
---@param unwrapped_plain string[]
---@return boolean[] soft_wraps, table<integer, boolean> soft_wrap_trim
function M.detect_soft_wraps(visual_plain, unwrapped_plain)
	local v_count = #visual_plain
	local u_count = #unwrapped_plain
	local soft_wraps = {}
	local soft_wrap_trim = {}
	for i = 1, v_count do
		soft_wraps[i] = false
	end
	if v_count == 0 or u_count == 0 then
		return soft_wraps, soft_wrap_trim
	end

	local function ends_with(haystack, suffix)
		local slen = #suffix
		if slen == 0 then
			return true
		end
		if slen > #haystack then
			return false
		end
		return haystack:sub(#haystack - slen + 1) == suffix
	end

	local function try_match_logical(v_end, target)
		local cur = visual_plain[v_end]
		if cur == target then
			return v_end, nil
		end
		if not ends_with(target, cur) then
			return nil, nil
		end
		local acc = cur
		local k = v_end - 1
		local trimmed_rows = nil
		while k >= 1 and #acc < #target do
			local prev = visual_plain[k]
			local cand = prev .. acc
			if #cand <= #target and ends_with(target, cand) then
				acc = cand
				if #acc == #target then
					return k, trimmed_rows
				end
				k = k - 1
			elseif prev:sub(-1) == " " then
				-- Wide CJK glyphs at column W can leave a padding space in `recent`
				-- that `recent-unwrapped` omits when rejoining.
				local trimmed = prev:sub(1, -2) .. acc
				if #trimmed <= #target and ends_with(target, trimmed) then
					trimmed_rows = trimmed_rows or {}
					table.insert(trimmed_rows, k)
					acc = trimmed
					if #acc == #target then
						return k, trimmed_rows
					end
					k = k - 1
				else
					return nil, nil
				end
			else
				return nil, nil
			end
		end
		return nil, nil
	end

	local v = v_count
	local u = u_count

	-- Anchor near the bottom if one or two lines printed between the two reads.
	if not try_match_logical(v, unwrapped_plain[u]) then
		local best_cost, best_v, best_u = nil, nil, nil
		local max_shift = 8
		for dv = 0, math.min(max_shift, v_count - 1) do
			for du = 0, math.min(max_shift, u_count - 1) do
				local cost = dv + du
				if not best_cost or cost < best_cost then
					local tv, tu = v_count - dv, u_count - du
					if visual_plain[tv] ~= "" and try_match_logical(tv, unwrapped_plain[tu]) then
						best_cost, best_v, best_u = cost, tv, tu
					end
				end
			end
		end
		if best_v then
			v, u = best_v, best_u
		end
	end

	while v >= 1 and u >= 1 do
		local start_v, trimmed_rows = try_match_logical(v, unwrapped_plain[u])
		if start_v then
			for r = start_v, v - 1 do
				soft_wraps[r] = true
			end
			if trimmed_rows then
				for _, r in ipairs(trimmed_rows) do
					soft_wrap_trim[r] = true
				end
			end
			v = start_v - 1
			u = u - 1
		else
			-- Resync within a small window if a line drifted; never corrupt history.
			local resynced = false
			for shift = 1, 6 do
				if u - shift >= 1 and try_match_logical(v, unwrapped_plain[u - shift]) then
					u = u - shift
					resynced = true
					break
				end
				if v - shift >= 1 and try_match_logical(v - shift, unwrapped_plain[u]) then
					v = v - shift
					resynced = true
					break
				end
			end
			if not resynced then
				v = v - 1
				u = u - 1
			end
		end
	end

	return soft_wraps, soft_wrap_trim
end

local function advance_escape(line, esc)
	local next_ch = line:sub(esc + 1, esc + 1)
	if next_ch == "[" then
		local s, e, params, _, final = line:find("^%[([%d;:<=>?]*)([ -/]*)([@-~])", esc + 1)
		if s then
			if final == "m" and not params:find("[<=>?]") then
				return e + 1, params
			end
			return e + 1, nil
		end
		return esc + 2, nil
	elseif next_ch == "]" then
		local bel = line:find("\7", esc + 2, true)
		local st = line:find("\27\\", esc + 2, true)
		if bel and (not st or bel < st) then
			return bel + 1, nil
		elseif st then
			return st + 2, nil
		end
		return #line + 1, nil
	elseif next_ch == "P" or next_ch == "_" or next_ch == "^" or next_ch == "X" then
		local st = line:find("\27\\", esc + 2, true)
		if st then
			return st + 2, nil
		end
		return #line + 1, nil
	elseif next_ch:match("[%(%)%*%+%-%./]") then
		return esc + 3, nil
	end
	return esc + 2, nil
end

--- Strip ANSI/VT escape sequences and non-printable C0 controls from raw lines
--- without allocating highlight groups (used for `--source recent-unwrapped --ansi`
--- companion files so byte content matches `M.parse_ansi_lines`).
---@param raw_lines string[]
---@return string[]
function M.strip_ansi_lines(raw_lines)
	local plain_lines = {}
	for row_idx, raw in ipairs(raw_lines) do
		local line = raw:gsub("\r", "")
		local len = #line
		local pos = 1
		local chunks = {}

		while pos <= len do
			local esc = line:find("\27", pos, true)
			local seg_end = esc and (esc - 1) or len
			if seg_end >= pos then
				local chunk = line:sub(pos, seg_end):gsub("[%z\1-\8\11-\31\127]", "")
				if chunk ~= "" then
					table.insert(chunks, chunk)
				end
			end

			if not esc then
				break
			end
			pos = advance_escape(line, esc)
		end

		plain_lines[row_idx] = table.concat(chunks)
	end
	return plain_lines
end

--- Parse a list of raw ANSI lines into plain text lines and extmark spans.
---@param raw_lines string[]
---@param opts? { trim_trailing?: boolean, palette?: table }
---@return string[], table[]
function M.parse_ansi_lines(raw_lines, opts)
	opts = opts or {}
	local palette = opts.palette or M.resolve_palette()
	active_palette = palette
	local dim_fallback = palette.dim_fg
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
				local chunk = line:sub(pos, seg_end):gsub("[%z\1-\8\11-\31\127]", "")
				if chunk ~= "" then
					table.insert(chunks, chunk)
					local hl = hl_group_for(state, dim_fallback)
					if hl then
						table.insert(row_spans, { col, col + #chunk, hl })
					end
					col = col + #chunk
				end
			end

			if not esc then
				break
			end

			local next_pos, sgr_params = advance_escape(line, esc)
			if sgr_params ~= nil then
				apply_sgr(sgr_params, state, palette)
			end
			pos = next_pos
		end

		plain_lines[row_idx] = table.concat(chunks)
		all_spans[row_idx] = row_spans
	end

	if opts.trim_trailing ~= false then
		while #plain_lines > 1 and plain_lines[#plain_lines]:match("^%s*$") do
			table.remove(plain_lines)
			table.remove(all_spans)
		end
	end

	return plain_lines, all_spans
end

--- Build logical unwrapped lines, merged extmark spans, and bidirectional
--- visual <-> logical line maps from visual rows and soft_wraps flags.
---@param visual_lines string[]
---@param visual_spans table[]
---@param soft_wraps boolean[]
---@return table
function M.build_logical_index(visual_lines, visual_spans, soft_wraps, soft_wrap_trim)
	local unwrapped_lines = {}
	local unwrapped_spans = {}
	local visual_to_logical = {}
	local visual_byte_offset = {}
	local logical_to_visual = {}

	local row = 1
	local total = #visual_lines
	while row <= total do
		local log_idx = #unwrapped_lines + 1
		logical_to_visual[log_idx] = row
		local parts = {}
		local merged_spans = {}
		local offset = 0

		while row <= total do
			local line = visual_lines[row]
			local wrapped = soft_wraps[row] == true
			local piece = line
			if wrapped and soft_wrap_trim and soft_wrap_trim[row] and piece:sub(-1) == " " then
				piece = piece:sub(1, -2)
			end
			table.insert(parts, piece)
			visual_to_logical[row] = log_idx
			visual_byte_offset[row] = offset
			local piece_len = #piece
			for _, span in ipairs(visual_spans[row] or {}) do
				local s = span[1]
				local e = math.min(span[2], piece_len)
				if s < e then
					table.insert(merged_spans, { s + offset, e + offset, span[3] })
				end
			end
			offset = offset + piece_len
			row = row + 1
			if not wrapped then
				break
			end
		end

		unwrapped_lines[log_idx] = table.concat(parts)
		unwrapped_spans[log_idx] = merged_spans
	end

	if #unwrapped_lines == 0 then
		unwrapped_lines[1] = ""
		unwrapped_spans[1] = {}
		visual_to_logical[1] = 1
		visual_byte_offset[1] = 0
		logical_to_visual[1] = 1
	end

	return {
		unwrapped_lines = unwrapped_lines,
		unwrapped_spans = unwrapped_spans,
		visual_to_logical = visual_to_logical,
		visual_byte_offset = visual_byte_offset,
		logical_to_visual = logical_to_visual,
	}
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

	local herdr_bin = nav.resolve_herdr_bin(vim.env.HERDR_SCROLLBACK_BIN)
	local res = vim.system({ herdr_bin, "pane", "send-text", pane_id, text }):wait(3000)
	if res.code ~= 0 then
		vim.notify("Herdr send-text failed: " .. vim.trim(res.stderr or ""), vim.log.levels.ERROR)
		return false
	end
	return true
end

--- Join soft-wrapped newlines inside a yanked multi-row slice while preserving
--- hard breaks (and leaving Visual-Block selections untouched).
---@param text string
---@param srow integer 1-based start row in visual buffer
---@param erow integer 1-based end row in visual buffer
---@param soft_wraps boolean[]
---@param regtype string
---@param soft_wrap_trim? table<integer, boolean>
---@return string
function M.join_soft_wrapped_selection(text, srow, erow, soft_wraps, regtype, soft_wrap_trim)
	if not soft_wraps or srow >= erow or regtype:sub(1, 1) == "\22" then
		return text
	end
	local parts = vim.split(text, "\n", { plain = true })
	if #parts ~= (erow - srow + 1) then
		return text
	end
	local out = { parts[1] }
	for i = 1, #parts - 1 do
		local row = srow + i - 1
		if soft_wraps[row] then
			if soft_wrap_trim and soft_wrap_trim[row] and out[#out]:sub(-1) == " " then
				out[#out] = out[#out]:sub(1, -2)
			end
		else
			table.insert(out, "\n")
		end
		table.insert(out, parts[i + 1])
	end
	return table.concat(out)
end

local function visual_selection_text(pager)
	local p1 = vim.fn.getpos("v")
	local p2 = vim.fn.getpos(".")
	local srow = math.min(p1[2], p2[2])
	local erow = math.max(p1[2], p2[2])

	-- Delegate extraction to Vim's native visual yank so `$` (MAXCOL) in
	-- Visual-Block (<C-v>) mode and multibyte endpoints in charwise mode work
	-- identically to stock Neovim.
	local saved = vim.fn.getreginfo("z")
	vim.cmd('noautocmd silent normal! "zy')
	local text = vim.fn.getreg("z")
	local regtype = vim.fn.getregtype("z")
	vim.fn.setreg("z", saved)
	if regtype == "V" and text:sub(-1) == "\n" then
		text = text:sub(1, -2)
	end
	if pager and pager.view_mode == "visual" then
		text = M.join_soft_wrapped_selection(text, srow, erow, pager.soft_wraps, regtype, pager.soft_wrap_trim)
	end
	return text
end

local function logical_line_at_cursor(pager)
	local row = vim.api.nvim_win_get_cursor(0)[1]
	if not pager or pager.view_mode ~= "visual" then
		return vim.api.nvim_get_current_line()
	end
	local log_idx = pager.logical.visual_to_logical[row]
	if log_idx and pager.logical.unwrapped_lines[log_idx] ~= nil then
		return pager.logical.unwrapped_lines[log_idx]
	end
	return vim.api.nvim_get_current_line()
end

function M.extract_flash_match(buf, match, pager)
	local srow_1 = match.pos[1]
	local scol = match.pos[2]
	local erow_1 = match.end_pos[1]
	local ecol = match.end_pos[2]

	-- In 1:1 visual mode, expand matches that touch a soft-wrap boundary onto
	-- the joined logical line so wrapped URLs and long paths copy intact.
	if pager and pager.view_mode == "visual" and pager.logical then
		local touches_wrap = pager.soft_wraps[erow_1] == true or (srow_1 > 1 and pager.soft_wraps[srow_1 - 1] == true)
		if touches_wrap then
			local log_idx = pager.logical.visual_to_logical[srow_1]
			local log_line = log_idx and pager.logical.unwrapped_lines[log_idx]
			local byte_off = pager.logical.visual_byte_offset[srow_1] or 0
			if log_line and log_line ~= "" then
				local target_col = byte_off + scol
				local pos = 0
				while true do
					local m = vim.fn.matchstrpos(log_line, HINTS_PATTERN, pos)
					if m[2] == -1 then
						break
					end
					if m[2] <= target_col and target_col < m[3] then
						return M.clean_hint_text(m[1])
					end
					pos = math.max(m[3], pos + 1)
				end
			end
		end
	end

	local srow = srow_1 - 1
	local erow = erow_1 - 1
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

local function hints_pick(buf, pager, action_kind)
	local ok, flash = pcall(require, "flash")
	if not ok then
		vim.notify(
			"flash.nvim is not installed yet (open nvim interactively once)",
			vim.log.levels.WARN
		)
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
			local text = M.extract_flash_match(buf, match, pager)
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

local function apply_ui_highlights(palette)
	-- Transparent canvas lets Kitty/Herdr's live background shine through with
	-- zero colour seam across theme variants and live reloads.
	local normal_spec = { bg = "NONE" }
	if palette.fg then
		normal_spec.fg = palette.fg
	end
	vim.api.nvim_set_hl(0, "Normal", normal_spec)
	vim.api.nvim_set_hl(0, "NormalNC", normal_spec)
	vim.api.nvim_set_hl(0, "EndOfBuffer", { fg = "NONE", bg = "NONE" })
	vim.api.nvim_set_hl(0, "SignColumn", { bg = "NONE" })

	-- Visual highlight: prefer live Kitty selection colours when provided,
	-- otherwise keep the active colorscheme's Visual group.
	if palette.sel_bg then
		local vis_spec = { bg = palette.sel_bg }
		if palette.sel_fg then
			vis_spec.fg = palette.sel_fg
		end
		vim.api.nvim_set_hl(0, "DotfilesScrollbackVisual", vis_spec)
	else
		local vis = vim.api.nvim_get_hl(0, { name = "Visual", link = false })
		if type(vis) == "table" and (vis.bg or vis.reverse) then
			vim.api.nvim_set_hl(0, "DotfilesScrollbackVisual", vis)
		else
			vim.api.nvim_set_hl(0, "DotfilesScrollbackVisual", { reverse = true })
		end
	end

	-- Badge & help popup highlights derived from the active colorscheme so
	-- light and dark variants always stay legible.
	local pill_bg = hl_hex("CursorLine", "bg")
		or hl_hex("StatusLine", "bg")
		or hl_hex("Pmenu", "bg")
		or (palette.is_light and "#e6e9ef" or "#26233a")
	local pill_fg = hl_hex("Normal", "fg") or palette.fg
	local dim_fg = hl_hex("Comment", "fg") or palette.dim_fg
	local accent_normal = hl_hex("Function", "fg") or palette.ansi[4]
	local accent_visual = hl_hex("DiagnosticError", "fg") or palette.ansi[1]
	local accent_warn = hl_hex("DiagnosticWarn", "fg") or palette.ansi[3]
	local float_bg = hl_hex("NormalFloat", "bg") or pill_bg
	local border_fg = hl_hex("FloatBorder", "fg") or dim_fg

	vim.api.nvim_set_hl(0, "DotfilesScrollbackBadge", { fg = pill_fg, bg = pill_bg })
	vim.api.nvim_set_hl(0, "DotfilesScrollbackBadgeDim", { fg = dim_fg, bg = pill_bg })
	vim.api.nvim_set_hl(0, "DotfilesScrollbackBadgeNormal", { fg = accent_normal, bg = pill_bg, bold = true })
	vim.api.nvim_set_hl(0, "DotfilesScrollbackBadgeVisual", { fg = accent_visual, bg = pill_bg, bold = true })
	vim.api.nvim_set_hl(0, "DotfilesScrollbackBadgeWarn", { fg = accent_warn, bg = pill_bg, bold = true })
	vim.api.nvim_set_hl(0, "DotfilesScrollbackHelpNormal", { fg = pill_fg, bg = float_bg })
	vim.api.nvim_set_hl(0, "DotfilesScrollbackHelpBorder", { fg = border_fg, bg = float_bg })
	vim.api.nvim_set_hl(0, "DotfilesScrollbackHelpKey", { fg = accent_normal, bg = float_bg, bold = true })
	vim.api.nvim_set_hl(0, "DotfilesScrollbackHelpDim", { fg = dim_fg, bg = float_bg })
end

local function compute_scroll_pct(win)
	if not win or not vim.api.nvim_win_is_valid(win) then
		return nil
	end
	local top, bot, total = 1, 1, 1
	vim.api.nvim_win_call(win, function()
		top = vim.fn.line("w0")
		bot = vim.fn.line("w$")
		total = vim.fn.line("$")
	end)
	if total <= 1 or (top <= 1 and bot >= total) then
		return nil
	end
	if top <= 1 then
		return "TOP"
	end
	if bot >= total then
		return "BOTTOM"
	end
	local span = math.max(1, total - (bot - top + 1))
	local pct = math.floor(((top - 1) * 100 / span) + 0.5)
	return string.format("%d%%", math.max(1, math.min(99, pct)))
end

local function current_search_badge()
	if vim.v.hlsearch == 0 then
		return nil
	end
	local pat = vim.fn.getreg("/")
	if not pat or pat == "" then
		return nil
	end
	local ok, sc = pcall(vim.fn.searchcount, { maxcount = 9999, timeout = 20 })
	if not ok or type(sc) ~= "table" or (sc.total or 0) <= 0 then
		return nil
	end
	if sc.incomplete == 1 then
		return "[?/?]"
	end
	local total_str = (sc.incomplete == 2 and (sc.total > sc.maxcount)) and (">" .. sc.maxcount) or tostring(sc.total)
	return string.format("[%d/%s]", sc.current or 0, total_str)
end

local function mode_badge_info(pager)
	local m = vim.api.nvim_get_mode().mode
	local head = m:sub(1, 1)
	if head == "v" then
		return "VISUAL", "DotfilesScrollbackBadgeVisual"
	elseif head == "V" then
		return "V-LINE", "DotfilesScrollbackBadgeVisual"
	elseif head == "\22" then
		return "V-BLOCK", "DotfilesScrollbackBadgeVisual"
	elseif head == "c" then
		return "SEARCH", "DotfilesScrollbackBadgeWarn"
	end
	if pager.view_mode == "unwrapped" then
		return " UNWRAPPED", "DotfilesScrollbackBadgeWarn"
	end
	return " SCROLLBACK", "DotfilesScrollbackBadgeNormal"
end

local function close_badge(pager)
	if pager.badge_win and vim.api.nvim_win_is_valid(pager.badge_win) then
		pcall(vim.api.nvim_win_close, pager.badge_win, true)
	end
	pager.badge_win = nil
	if pager.badge_buf and vim.api.nvim_buf_is_valid(pager.badge_buf) then
		pcall(vim.api.nvim_buf_delete, pager.badge_buf, { force = true })
	end
	pager.badge_buf = nil
end

local function update_badge(pager)
	if not pager or not pager.main_win or not vim.api.nvim_win_is_valid(pager.main_win) then
		return
	end
	if vim.o.columns < 20 or vim.o.lines < 3 then
		close_badge(pager)
		return
	end

	local mode_label, mode_hl = mode_badge_info(pager)
	local search_info = current_search_badge()
	local pct = compute_scroll_pct(pager.main_win)

	local chunks = {
		{ " ", "DotfilesScrollbackBadge" },
		{ mode_label, mode_hl },
	}
	if search_info then
		table.insert(chunks, { " · ", "DotfilesScrollbackBadgeDim" })
		table.insert(chunks, { search_info, "DotfilesScrollbackBadgeWarn" })
	end
	if pct then
		table.insert(chunks, { " · ", "DotfilesScrollbackBadgeDim" })
		table.insert(chunks, { pct, "DotfilesScrollbackBadgeDim" })
	end
	if vim.o.columns >= 36 then
		table.insert(chunks, { " · ", "DotfilesScrollbackBadgeDim" })
		table.insert(chunks, { "g?", "DotfilesScrollbackBadge" })
		table.insert(chunks, { " help", "DotfilesScrollbackBadgeDim" })
	end
	table.insert(chunks, { " ", "DotfilesScrollbackBadge" })

	local text_parts = {}
	for _, chunk in ipairs(chunks) do
		table.insert(text_parts, chunk[1])
	end
	local text = table.concat(text_parts)
	local width = math.min(vim.o.columns, math.max(1, vim.fn.strdisplaywidth(text)))

	-- Dodge to bottom-right if the cursor approaches the top-right badge cells.
	local row = 0
	local winline, wincol = 0, 0
	local ok_pos = pcall(vim.api.nvim_win_call, pager.main_win, function()
		winline = vim.fn.winline()
		wincol = vim.fn.wincol()
	end)
	if ok_pos and winline == 1 and wincol >= (vim.o.columns - width - 2) then
		row = math.max(0, vim.o.lines - 1)
	end

	if not pager.badge_buf or not vim.api.nvim_buf_is_valid(pager.badge_buf) then
		pager.badge_buf = vim.api.nvim_create_buf(false, true)
		vim.bo[pager.badge_buf].buftype = "nofile"
		vim.bo[pager.badge_buf].bufhidden = "wipe"
		vim.bo[pager.badge_buf].swapfile = false
	end

	vim.bo[pager.badge_buf].modifiable = true
	vim.api.nvim_buf_set_lines(pager.badge_buf, 0, -1, false, { text })
	vim.api.nvim_buf_clear_namespace(pager.badge_buf, BADGE_NS, 0, -1)
	local byte_col = 0
	for _, chunk in ipairs(chunks) do
		local next_col = byte_col + #chunk[1]
		vim.api.nvim_buf_set_extmark(pager.badge_buf, BADGE_NS, 0, byte_col, {
			end_col = next_col,
			hl_group = chunk[2],
		})
		byte_col = next_col
	end
	vim.bo[pager.badge_buf].modifiable = false

	local win_cfg = {
		relative = "editor",
		anchor = "NE",
		row = row,
		col = vim.o.columns,
		width = width,
		height = 1,
		style = "minimal",
		border = "none",
		focusable = false,
		zindex = 40,
		noautocmd = true,
	}

	if pager.badge_win and vim.api.nvim_win_is_valid(pager.badge_win) then
		pcall(vim.api.nvim_win_set_config, pager.badge_win, win_cfg)
	else
		local ok_win, w = pcall(vim.api.nvim_open_win, pager.badge_buf, false, win_cfg)
		if ok_win then
			pager.badge_win = w
			vim.wo[w].winhighlight = "Normal:DotfilesScrollbackBadge"
			vim.wo[w].wrap = false
			vim.wo[w].cursorline = false
		end
	end
end

local function close_help(pager)
	if pager.help_win and vim.api.nvim_win_is_valid(pager.help_win) then
		pcall(vim.api.nvim_win_close, pager.help_win, true)
	end
	pager.help_win = nil
end

local function toggle_help(pager)
	if pager.help_win and vim.api.nvim_win_is_valid(pager.help_win) then
		close_help(pager)
		return
	end

	local entries = {
		{ "y / <CR>", "Copy visual selection & quit (joins soft wraps)" },
		{ "<C-v> y", "Visual-block copy & quit (keeps rectangular lines)" },
		{ "yy / Y", "Copy full logical line & quit" },
		{ "p", "Paste single-line visual selection to source & quit" },
		{ "s / S", "Flash jump" },
		{ "f / <leader>u", "Hints: copy URL, path, SHA, or IP" },
		{ "F", "Hints: paste URL, path, SHA, or IP to source" },
		{ "/ / ?", "Search forward / backward (n / N next / prev)" },
		{ "gw", "Toggle 1:1 visual rows / unwrapped logical view" },
	}
	if pager.backend == "herdr" then
		table.insert(entries, { "R", "Deep plain-text reload (idle full-screen agents)" })
	end
	table.insert(entries, { "g?", "Toggle this keymap help" })
	table.insert(entries, { "q / <Esc>", "Close scrollback pager" })

	local lines = {}
	local max_width = 0
	for _, item in ipairs(entries) do
		local line = string.format(" %-14s  %s ", item[1], item[2])
		table.insert(lines, line)
		max_width = math.max(max_width, vim.fn.strdisplaywidth(line))
	end

	local width = math.min(math.max(30, max_width), math.max(20, vim.o.columns - 4))
	local height = math.min(#lines, math.max(5, vim.o.lines - 4))
	local hbuf = vim.api.nvim_create_buf(false, true)
	vim.bo[hbuf].buftype = "nofile"
	vim.bo[hbuf].bufhidden = "wipe"
	vim.bo[hbuf].swapfile = false
	vim.api.nvim_buf_set_lines(hbuf, 0, -1, false, lines)
	for i, item in ipairs(entries) do
		vim.api.nvim_buf_set_extmark(hbuf, HELP_NS, i - 1, 1, {
			end_col = 1 + #item[1],
			hl_group = "DotfilesScrollbackHelpKey",
		})
	end
	vim.bo[hbuf].modifiable = false

	local ok_win, hwin = pcall(vim.api.nvim_open_win, hbuf, true, {
		relative = "editor",
		row = math.max(0, math.floor((vim.o.lines - height) / 2) - 1),
		col = math.max(0, math.floor((vim.o.columns - width) / 2)),
		width = width,
		height = height,
		style = "minimal",
		border = "rounded",
		title = " Scrollback Keys ",
		title_pos = "center",
		zindex = 60,
	})
	if not ok_win then
		return
	end
	pager.help_win = hwin
	vim.wo[hwin].winhighlight =
		"Normal:DotfilesScrollbackHelpNormal,FloatBorder:DotfilesScrollbackHelpBorder,FloatTitle:DotfilesScrollbackHelpKey"
	vim.wo[hwin].cursorline = false
	vim.wo[hwin].wrap = false

	local function close_fn()
		close_help(pager)
	end
	for _, key in ipairs({ "g?", "q", "<Esc>", "<CR>" }) do
		vim.keymap.set("n", key, close_fn, { buffer = hbuf, silent = true })
	end
	vim.api.nvim_create_autocmd("BufLeave", {
		buffer = hbuf,
		once = true,
		callback = close_fn,
	})
end

local function render_lines_to_buffer(buf, lines, spans)
	vim.bo[buf].modifiable = true
	vim.api.nvim_buf_clear_namespace(buf, NS, 0, -1)
	vim.api.nvim_buf_set_lines(buf, 0, -1, false, lines)
	for row_idx, row_spans in ipairs(spans) do
		local row = row_idx - 1
		for _, span in ipairs(row_spans) do
			vim.api.nvim_buf_set_extmark(buf, NS, row, span[1], {
				end_col = span[2],
				hl_group = span[3],
				priority = 50,
			})
		end
	end
	vim.bo[buf].modifiable = false
	vim.bo[buf].modified = false
end

local function display_col_to_byte(line, target_cell)
	if not line or line == "" or not target_cell or target_cell <= 0 then
		return 0
	end
	local chars = vim.fn.strchars(line)
	local width = 0
	local byte_idx = 0
	for i = 0, chars - 1 do
		local ch = vim.fn.strcharpart(line, i, 1)
		local cw = vim.fn.strdisplaywidth(ch)
		if width + cw > target_cell then
			break
		end
		width = width + cw
		byte_idx = byte_idx + #ch
	end
	return math.min(byte_idx, math.max(0, #line - 1))
end

local function position_initial_viewport(pager, viewport)
	local lines = pager.visual_lines
	local total = math.max(1, #lines)
	local win = pager.main_win
	local win_h = (win and vim.api.nvim_win_is_valid(win)) and vim.api.nvim_win_get_height(win) or vim.o.lines

	local top_row, cur_row, cur_col
	if type(viewport) == "table" and type(viewport.lines) == "number" then
		local scrolled_by = math.max(0, viewport.scrolled_by or 0)
		local bot_row = math.max(1, total - scrolled_by)
		top_row = math.max(1, bot_row - win_h + 1)
		local cy = type(viewport.cursor_y) == "number" and viewport.cursor_y or (win_h - 1)
		cur_row = math.max(top_row, math.min(bot_row, top_row + cy))
		cur_col = display_col_to_byte(lines[cur_row], viewport.cursor_x or 0)
	else
		top_row = math.max(1, total - win_h + 1)
		local last_nonempty = total
		for i = total, 1, -1 do
			if not lines[i]:match("^%s*$") then
				last_nonempty = i
				break
			end
		end
		cur_row = math.max(top_row, math.min(total, last_nonempty))
		cur_col = 0
	end

	pcall(vim.fn.winrestview, {
		topline = top_row,
		lnum = cur_row,
		col = cur_col,
		leftcol = 0,
	})
end

local function read_raw_file(path)
	if not path or path == "" then
		return nil
	end
	local fh = io.open(path, "rb")
	if not fh then
		return nil
	end
	local data = fh:read("*a")
	fh:close()
	return data
end

local function load_snapshot(pager, raw_visual_lines, soft_wraps, unwrapped_plain, viewport)
	local palette = M.resolve_palette()
	reset_hl_cache()
	apply_ui_highlights(palette)

	local plain_lines, spans
	if vim.env.HERDR_SCROLLBACK_PLAIN == "1" then
		plain_lines = M.strip_ansi_lines(raw_visual_lines)
		spans = {}
		for i = 1, #plain_lines do
			spans[i] = {}
		end
	else
		plain_lines, spans = M.parse_ansi_lines(raw_visual_lines, {
			trim_trailing = false,
			palette = palette,
		})
	end
	local soft_wrap_trim = {}
	if #plain_lines == 0 then
		plain_lines = { "" }
		spans = { {} }
		soft_wraps = { false }
	elseif unwrapped_plain and #unwrapped_plain > 0 then
		soft_wraps, soft_wrap_trim = M.detect_soft_wraps(plain_lines, unwrapped_plain)
	elseif not soft_wraps or #soft_wraps ~= #plain_lines then
		soft_wraps = {}
		for i = 1, #plain_lines do
			soft_wraps[i] = false
		end
	end

	pager.raw_visual_lines = raw_visual_lines
	pager.visual_lines = plain_lines
	pager.visual_spans = spans
	pager.soft_wraps = soft_wraps
	pager.soft_wrap_trim = soft_wrap_trim
	pager.logical = M.build_logical_index(plain_lines, spans, soft_wraps, soft_wrap_trim)
	pager.view_mode = "visual"

	vim.wo[pager.main_win].wrap = false
	vim.wo[pager.main_win].winhighlight = "Visual:DotfilesScrollbackVisual"
	render_lines_to_buffer(pager.buf, pager.visual_lines, pager.visual_spans)
	position_initial_viewport(pager, viewport)
	update_badge(pager)
end

local function toggle_view_mode(pager)
	if not pager or not pager.logical then
		return
	end
	local cur_row = vim.api.nvim_win_get_cursor(pager.main_win)[1]
	if pager.view_mode == "visual" then
		pager.view_mode = "unwrapped"
		local target_row = pager.logical.visual_to_logical[cur_row] or 1
		vim.wo[pager.main_win].wrap = true
		vim.wo[pager.main_win].linebreak = false
		render_lines_to_buffer(pager.buf, pager.logical.unwrapped_lines, pager.logical.unwrapped_spans)
		pcall(vim.api.nvim_win_set_cursor, pager.main_win, {
			math.max(1, math.min(#pager.logical.unwrapped_lines, target_row)),
			0,
		})
	else
		pager.view_mode = "visual"
		local target_row = pager.logical.logical_to_visual[cur_row] or 1
		vim.wo[pager.main_win].wrap = false
		render_lines_to_buffer(pager.buf, pager.visual_lines, pager.visual_spans)
		pcall(vim.api.nvim_win_set_cursor, pager.main_win, {
			math.max(1, math.min(#pager.visual_lines, target_row)),
			0,
		})
	end
	update_badge(pager)
end

local function deep_reload(pager)
	local pane_id = vim.env.HERDR_SCROLLBACK_PANE_ID or vim.env.HERDR_ACTIVE_PANE_ID
	if not pane_id or pane_id == "" then
		return
	end
	local herdr_bin = nav.resolve_herdr_bin(vim.env.HERDR_SCROLLBACK_BIN)
	local lines = vim.env.HERDR_SCROLLBACK_LINES or "50000"
	local res = vim.system({
		herdr_bin,
		"pane",
		"read",
		pane_id,
		"--source",
		"recent",
		"--lines",
		lines,
	}):wait(10000)
	if res.code ~= 0 then
		vim.notify("Deep reload failed: " .. vim.trim(res.stderr or ""), vim.log.levels.WARN)
		return
	end
	local raw_visual = vim.split((res.stdout or ""):gsub("\r\n", "\n"):gsub("\n$", ""), "\n", { plain = true })
	local unwrapped_plain = nil
	-- Pass `--ansi` on the companion read so Herdr does not trigger a second
	-- active alternate-screen wheel harvest after the plain-text read above.
	local unwrap_res = vim.system({
		herdr_bin,
		"pane",
		"read",
		pane_id,
		"--source",
		"recent-unwrapped",
		"--ansi",
		"--lines",
		lines,
	}):wait(5000)
	if unwrap_res.code == 0 and unwrap_res.stdout and unwrap_res.stdout ~= "" then
		local unwrapped_raw = vim.split(unwrap_res.stdout:gsub("\r\n", "\n"):gsub("\n$", ""), "\n", { plain = true })
		unwrapped_plain = M.strip_ansi_lines(unwrapped_raw)
	end

	load_snapshot(pager, raw_visual, nil, unwrapped_plain, nil)
end

function M.open()
	if M._active_pager then
		close_badge(M._active_pager)
		close_help(M._active_pager)
	end

	local backend = active_backend()
	local file = vim.env.DOTFILES_SCROLLBACK_FILE or vim.env.HERDR_SCROLLBACK_FILE
	local raw_bytes = read_raw_file(file)
	local raw_visual_lines = { "" }
	local soft_wraps = nil
	local unwrapped_plain = nil

	if raw_bytes and raw_bytes ~= "" then
		if vim.env.DOTFILES_SCROLLBACK_WRAP_MARKERS == "1" then
			raw_visual_lines, soft_wraps = M.split_kitty_wrapped(raw_bytes)
		else
			local normalized = raw_bytes:gsub("\r\n", "\n")
			if normalized:sub(-1) == "\n" then
				normalized = normalized:sub(1, -2)
			end
			raw_visual_lines = vim.split(normalized, "\n", { plain = true })
			local unwrapped_file = vim.env.HERDR_SCROLLBACK_UNWRAPPED_FILE
			local unwrapped_bytes = read_raw_file(unwrapped_file)
			if unwrapped_bytes and unwrapped_bytes ~= "" then
				local u_norm = unwrapped_bytes:gsub("\r\n", "\n")
				if u_norm:sub(-1) == "\n" then
					u_norm = u_norm:sub(1, -2)
				end
				unwrapped_plain = M.strip_ansi_lines(vim.split(u_norm, "\n", { plain = true }))
			end
		end
	end

	local buf = vim.api.nvim_get_current_buf()
	local win = vim.api.nvim_get_current_win()
	vim.bo[buf].buftype = "nofile"
	vim.bo[buf].bufhidden = "wipe"
	vim.bo[buf].swapfile = false
	vim.bo[buf].undolevels = -1
	vim.bo[buf].tabstop = 8
	vim.bo[buf].softtabstop = 8
	vim.bo[buf].filetype = "dotfiles_scrollback"

	if backend == "kitty" then
		local win_id = vim.env.DOTFILES_SCROLLBACK_KITTY_WINDOW_ID or ""
		pcall(vim.api.nvim_buf_set_name, buf, "kitty://scrollback/" .. win_id)
	else
		local pane_id = vim.env.HERDR_SCROLLBACK_PANE_ID or ""
		pcall(vim.api.nvim_buf_set_name, buf, "herdr://scrollback/" .. pane_id)
	end

	vim.o.laststatus = 0
	vim.o.showmode = false
	vim.o.ruler = false
	vim.o.ignorecase = true
	vim.o.smartcase = true
	vim.opt.fillchars:append({ eob = " " })

	vim.wo[win].number = false
	vim.wo[win].relativenumber = false
	vim.wo[win].signcolumn = "no"
	vim.wo[win].foldcolumn = "0"
	vim.wo[win].foldenable = false
	vim.wo[win].wrap = false
	vim.wo[win].linebreak = false
	vim.wo[win].cursorline = false
	vim.wo[win].scrolloff = 0
	vim.wo[win].winbar = ""

	local pager = {
		backend = backend,
		buf = buf,
		main_win = win,
		view_mode = "visual",
		badge_buf = nil,
		badge_win = nil,
		help_win = nil,
	}
	M._active_pager = pager

	local viewport = parse_json_env("DOTFILES_SCROLLBACK_VIEWPORT")
	load_snapshot(pager, raw_visual_lines, soft_wraps, unwrapped_plain, viewport)

	local ui_group = vim.api.nvim_create_augroup("user.dotfiles_scrollback_ui", { clear = true })
	vim.api.nvim_create_autocmd({ "ModeChanged", "CursorMoved", "WinScrolled", "VimResized", "CmdlineLeave" }, {
		group = ui_group,
		callback = function()
			vim.schedule(function()
				update_badge(pager)
			end)
		end,
		desc = "Update scrollback corner badge",
	})

	vim.api.nvim_create_autocmd("ColorScheme", {
		group = ui_group,
		callback = function()
			local palette = M.resolve_palette()
			reset_hl_cache()
			apply_ui_highlights(palette)
			if pager.raw_visual_lines and vim.api.nvim_buf_is_valid(pager.buf) then
				local plain, spans = M.parse_ansi_lines(pager.raw_visual_lines, {
					trim_trailing = false,
					palette = palette,
				})
				pager.visual_lines = plain
				pager.visual_spans = spans
				pager.logical = M.build_logical_index(plain, spans, pager.soft_wraps, pager.soft_wrap_trim)
				if pager.view_mode == "unwrapped" then
					render_lines_to_buffer(pager.buf, pager.logical.unwrapped_lines, pager.logical.unwrapped_spans)
				else
					render_lines_to_buffer(pager.buf, pager.visual_lines, pager.visual_spans)
				end
			end
			update_badge(pager)
		end,
		desc = "Re-theme scrollback pager on runtime colorscheme change",
	})

	local function bmap(mode, lhs, rhs, desc)
		vim.keymap.set(mode, lhs, rhs, { buffer = buf, silent = true, desc = desc })
	end

	bmap("x", "y", function()
		copy_and_close(visual_selection_text(pager))
	end, "Copy selection and close pager")

	bmap("x", "<CR>", function()
		copy_and_close(visual_selection_text(pager))
	end, "Copy selection and close pager")

	bmap("x", "p", function()
		local text = visual_selection_text(pager)
		if text ~= "" and M.send_to_active_pane(text) then
			vim.cmd("qa!")
		end
	end, "Paste single-line selection into source terminal and close")

	bmap("n", "yy", function()
		copy_and_close(logical_line_at_cursor(pager))
	end, "Copy full logical line and close pager")

	bmap("n", "Y", function()
		copy_and_close(logical_line_at_cursor(pager))
	end, "Copy full logical line and close pager")

	bmap("n", "q", "<cmd>qa!<cr>", "Close scrollback pager")
	bmap("n", "<Esc>", "<cmd>qa!<cr>", "Close scrollback pager")

	bmap("n", "gw", function()
		toggle_view_mode(pager)
	end, "Toggle 1:1 visual rows vs unwrapped logical lines")

	bmap("n", "g?", function()
		toggle_help(pager)
	end, "Toggle scrollback keymap cheatsheet")

	bmap("n", "f", function()
		hints_pick(buf, pager, "copy")
	end, "Flash hints: copy URL, path, or commit hash")

	bmap("n", "<leader>u", function()
		hints_pick(buf, pager, "copy")
	end, "Flash hints: copy URL, path, or commit hash")

	bmap("n", "F", function()
		hints_pick(buf, pager, "paste")
	end, "Flash hints: paste URL, path, or commit hash to terminal")

	if backend == "herdr" then
		bmap("n", "R", function()
			deep_reload(pager)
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
