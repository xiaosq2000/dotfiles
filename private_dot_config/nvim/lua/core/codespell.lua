if vim.fn.executable("codespell") == 0 then
	return
end

local ns = vim.api.nvim_create_namespace("user.codespell")
local group = vim.api.nvim_create_augroup("user.codespell", { clear = true })
local prose = { gitcommit = true, markdown = true, tex = true, text = true }
local pending = {}

local function parse(output)
	local diagnostics = {}
	local row, line
	for item in output:gmatch("[^\n]+") do
		local n, content = item:match("^(%d+): (.*)")
		if n then
			row, line = tonumber(n) - 1, content
		elseif row then
			local typo, fix = item:match("^%s+(%S+) ==> (.+)")
			if typo then
				local col = (line:lower():find(typo:lower(), 1, true) or 1) - 1
				table.insert(diagnostics, {
					lnum = row,
					col = col,
					end_col = col + #typo,
					source = "codespell",
					severity = vim.diagnostic.severity.WARN,
					message = typo .. " → " .. fix,
				})
			end
		end
	end
	return diagnostics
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
			if ev.event == "BufUnload" then
				return
			end
			if not prose[vim.bo[buf].filetype] or vim.bo[buf].buftype ~= "" then
				if ev.event == "FileType" then
					vim.diagnostic.reset(ns, buf)
				end
				return
			end
			local tick = vim.api.nvim_buf_get_changedtick(buf)
			local function current()
				return vim.api.nvim_buf_is_loaded(buf)
					and vim.api.nvim_buf_get_changedtick(buf) == tick
					and prose[vim.bo[buf].filetype]
			end
			pending[buf] = vim.defer_fn(function()
				pending[buf] = nil
				if not current() then
					return
				end
				local input = table.concat(
					vim.api.nvim_buf_get_lines(buf, 0, -1, false),
					"\n"
				) .. "\n"
				vim.system(
					{ "codespell", "-d", "-" },
					{ stdin = input, text = true },
					vim.schedule_wrap(function(result)
						if current() and (result.code == 0 or result.code == 65) then
							vim.diagnostic.set(ns, buf, parse(result.stdout))
						end
					end)
				)
			end, 350)
		end,
	}
)
