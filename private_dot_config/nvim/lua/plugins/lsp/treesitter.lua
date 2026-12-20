-- parser engine
local ensure_installed = {
	"bash",
	"c",
	"cmake",
	"cpp",
	"dockerfile",
	"git_config",
	"git_rebase",
	"gitcommit",
	"gitignore",
	"html",
	"jinja",
	"jinja_inline",
	"json",
	"lua",
	"markdown",
	"markdown_inline",
	"python",
	"rust",
	"toml",
	"yaml",
}

-- Languages that must never get a tree-sitter session, even if the parser is
-- installed as a dependency of another one. `latex` is handled by vimtex, whose
-- syntax, indent and folding clash with tree-sitter's.
local disabled = {
	latex = true,
	tex = true,
}

local treesitter = require("nvim-treesitter")
local parser_configs = require("nvim-treesitter.parsers")
local ts_indentexpr = "v:lua.require'nvim-treesitter'.indentexpr()"
local group =
	vim.api.nvim_create_augroup("nvim-treesitter-start", { clear = true })

local installing = {}
local function start(buf, only)
	if vim.bo[buf].buftype ~= "" then
		return
	end

	local filetype = vim.bo[buf].filetype
	if filetype == "" then
		return
	end

	local lang = vim.treesitter.language.get_lang(filetype)
	if disabled[lang] then
		vim.treesitter.stop(buf)
		if vim.bo[buf].indentexpr == ts_indentexpr then
			vim.bo[buf].indentexpr = ""
		end
		return
	end
	if not lang or (only and not only[lang]) then
		return
	end

	local parser = parser_configs[lang]
	if not vim.treesitter.language.add(lang) then
		if not installing[lang] and parser and parser.tier ~= 4 then
			vim.notify_once(
				("Tree-sitter parser '%s' is available for '%s'. Run :TSInstall %s"):format(
					lang,
					filetype,
					lang
				),
				vim.log.levels.INFO,
				{ title = "nvim-treesitter" }
			)
		end
		return
	end

	vim.treesitter.stop(buf)
	vim.treesitter.start(buf, lang)

	if vim.treesitter.query.get(lang, "indents") then
		vim.bo[buf].indentexpr = ts_indentexpr
	elseif vim.bo[buf].indentexpr == ts_indentexpr then
		vim.bo[buf].indentexpr = ""
	end
end

vim.api.nvim_create_autocmd("FileType", {
	group = group,
	callback = function(args)
		start(args.buf)
	end,
})

if not require("core.env").can_mutate_runtime then
	return
end

local config = require("nvim-treesitter.config")
local parsers = config.get_installed("parsers")
local queries = config.get_installed("queries")
local missing, broken = {}, {}
for _, lang in ipairs(ensure_installed) do
	local parser = vim.tbl_contains(parsers, lang)
	local query = vim.tbl_contains(queries, lang)
	if not (parser and query) then
		table.insert((parser or query) and broken or missing, lang)
		installing[lang] = true
	end
end
if
	not next(installing)
	or vim.fn.executable("tree-sitter") ~= 1
	or vim.fn.executable("curl") ~= 1
then
	installing = {}
	return
end

local function on_complete()
	local requested = installing
	installing = {}
	pcall(vim.treesitter.query.get.clear, vim.treesitter.query.get)
	for _, buf in ipairs(vim.api.nvim_list_bufs()) do
		if vim.api.nvim_buf_is_loaded(buf) then
			pcall(start, buf, requested)
		end
	end
end

vim.schedule(function()
	local remaining = (#missing > 0 and 1 or 0) + (#broken > 0 and 1 or 0)
	local function done(err, ok)
		remaining = remaining - 1
		if remaining == 0 then
			on_complete()
		end
		if err or ok == false then
			vim.notify(
				"Tree-sitter install failed: " .. tostring(err or "check :messages"),
				vim.log.levels.WARN
			)
		end
	end
	local function install(langs, opts)
		if #langs == 0 then
			return
		end
		local ok, err = pcall(function()
			treesitter.install(langs, opts):await(vim.schedule_wrap(done))
		end)
		if not ok then
			done(err)
		end
	end
	install(missing)
	install(broken, { force = true })
end)
