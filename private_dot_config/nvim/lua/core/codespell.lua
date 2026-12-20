local ns = vim.api.nvim_create_namespace("user.codespell")
local group = vim.api.nvim_create_augroup("user.codespell", { clear = true })
local prose = { gitcommit = true, markdown = true, tex = true, text = true }
local pending, running, gen = {}, {}, {}

-- charclass separates punctuation (1) and emoji (3) from word scripts.
local function word(line, i)
	if i < 1 or i > #line then
		return false
	end
	i = i + vim.str_utf_start(line, i)
	local char = line:sub(i, i + vim.str_utf_end(line, i))
	local class = vim.fn.charclass(char)
	return class == 2
		or class > 3
		or char == "_"
		or char == "-"
		or char == "'"
		or char == "’"
end

local function locate(line, typo, from)
	while true do
		local first, last = line:find(typo, from, true)
		if not first then
			return
		end
		if not word(line, first - 1) and not word(line, last + 1) then
			return first, last
		end
		from = last + 1
	end
end

local function parse(output, lines)
	local diagnostics, cursors, folded = {}, {}, {}
	for item in output:gmatch("[^\n]+") do
		local n, typo, fix = item:match("^(%d+): (%S+) ==> (.+)")
		local row = tonumber(n)
		local line = lines[row]
		if line then
			folded[row] = folded[row] or line:lower()
			local first, last = locate(folded[row], typo:lower(), cursors[row] or 1)
			if first then
				cursors[row] = last + 1
				table.insert(diagnostics, {
					lnum = row - 1,
					col = first - 1,
					end_col = last,
					source = "codespell",
					severity = vim.diagnostic.severity.WARN,
					message = typo .. " → " .. fix,
				})
			end
		end
	end
	return diagnostics
end

if vim.fn.executable("codespell") == 0 then
	return { parse = parse }
end

local function eligible(buf)
	local count = vim.api.nvim_buf_line_count(buf)
	return prose[vim.bo[buf].filetype]
		and vim.bo[buf].buftype == ""
		and count <= 5000
		and vim.api.nvim_buf_get_offset(buf, count) <= 512 * 1024
end

local function check(buf)
	if not vim.api.nvim_buf_is_loaded(buf) then
		return
	end
	if not eligible(buf) then
		vim.diagnostic.reset(ns, buf)
		return
	end
	local tick = vim.api.nvim_buf_get_changedtick(buf)
	local lines = vim.api.nvim_buf_get_lines(buf, 0, -1, false)
	local opts = { stdin = table.concat(lines, "\n") .. "\n", text = true }
	local path = vim.api.nvim_buf_get_name(buf)
	if path ~= "" and not path:match("^%a[%w+.-]*://") then
		local dir = vim.fs.dirname(path)
		if dir and vim.fn.isdirectory(dir) == 1 then
			opts.cwd = dir
		end
	end
	local ok, proc
	ok, proc = pcall(
		vim.system,
		{ "codespell", "-d", "--stdin-single-line", "-" },
		opts,
		vim.schedule_wrap(function(result)
			if running[buf] ~= proc then
				return
			end
			running[buf] = nil
			if
				not vim.api.nvim_buf_is_loaded(buf)
				or vim.api.nvim_buf_get_changedtick(buf) ~= tick
			then
				return
			end
			if result.code ~= 0 and result.code ~= 65 then
				vim.diagnostic.reset(ns, buf)
			else
				vim.diagnostic.set(ns, buf, parse(result.stdout or "", lines))
			end
		end)
	)
	if ok then
		running[buf] = proc
	else
		vim.diagnostic.reset(ns, buf)
	end
end

vim.api.nvim_create_autocmd({
	"FileType",
	"TextChanged",
	"TextChangedI",
	"BufWritePost",
	"BufUnload",
	"BufWipeout",
}, {
	group = group,
	callback = function(ev)
		local buf = ev.buf
		local expected = (gen[buf] or 0) + 1
		gen[buf] = expected
		if pending[buf] then
			if not pending[buf]:is_closing() then
				pending[buf]:close()
			end
			pending[buf] = nil
		end
		local proc = running[buf]
		if proc then
			running[buf] = nil
			pcall(proc.kill, proc, 15)
		end
		if ev.event == "BufWipeout" then
			gen[buf] = nil
			return
		end
		if ev.event == "BufUnload" then
			return
		end
		if not eligible(buf) then
			vim.diagnostic.reset(ns, buf)
			return
		end
		pending[buf] = vim.defer_fn(function()
			if gen[buf] ~= expected then
				return
			end
			pending[buf] = nil
			check(buf)
		end, 350)
	end,
})
return { parse = parse }
