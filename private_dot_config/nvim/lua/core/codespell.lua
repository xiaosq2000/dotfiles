if vim.fn.executable("codespell") == 0 then
	return
end

local ns = vim.api.nvim_create_namespace("user.codespell")
local group = vim.api.nvim_create_augroup("user.codespell", { clear = true })
local prose = { gitcommit = true, markdown = true, tex = true, text = true }
local pending, running = {}, {}

local function parse(output, lines)
	local diagnostics, cursors, folded = {}, {}, {}
	for item in output:gmatch("[^\n]+") do
		local n, typo, fix = item:match("^(%d+): (%S+) ==> (.+)")
		local row = tonumber(n)
		local line = lines[row]
		if line then
			local pattern = "%f[%w_]" .. vim.pesc(typo:lower()) .. "%f[^%w_]"
			folded[row] = folded[row] or line:lower()
			local first, last = folded[row]:find(pattern, cursors[row] or 1)
			if not first then
				first, last = folded[row]:find(typo:lower(), cursors[row] or 1, true)
			end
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

local function check(buf)
	if not vim.api.nvim_buf_is_loaded(buf) then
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
	local proc
	proc = vim.system(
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
	running[buf] = proc
end

vim.api.nvim_create_autocmd(
	{ "FileType", "TextChanged", "TextChangedI", "BufWritePost", "BufUnload" },
	{
		group = group,
		callback = function(ev)
			local buf = ev.buf
			if pending[buf] then
				pending[buf]:close()
				pending[buf] = nil
			end
			local proc = running[buf]
			if proc then
				running[buf] = nil
				pcall(proc.kill, proc, 15)
			end
			if ev.event == "BufUnload" then
				return
			end
			if not prose[vim.bo[buf].filetype] or vim.bo[buf].buftype ~= "" then
				if ev.event == "FileType" then
					vim.diagnostic.reset(ns, buf)
				end
				return
			end
			local count = vim.api.nvim_buf_line_count(buf)
			if
				count > 5000 or vim.api.nvim_buf_get_offset(buf, count) > 512 * 1024
			then
				vim.diagnostic.reset(ns, buf)
				return
			end
			pending[buf] = vim.defer_fn(function()
				pending[buf] = nil
				check(buf)
			end, 350)
		end,
	}
)
