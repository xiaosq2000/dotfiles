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
	if not lang or disabled[lang] or (only and not only[lang]) then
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

local installed = require("nvim-treesitter.config").get_installed("parsers")
local missing = vim.tbl_filter(function(lang)
	return not vim.tbl_contains(installed, lang)
end, ensure_installed)
if
	#missing == 0
	or vim.fn.executable("tree-sitter") ~= 1
	or vim.fn.executable("curl") ~= 1
then
	return
end

for _, lang in ipairs(missing) do
	installing[lang] = true
end
local function on_complete()
	local requested = installing
	installing = {}
	for _, buf in ipairs(vim.api.nvim_list_bufs()) do
		if vim.api.nvim_buf_is_loaded(buf) then
			start(buf, requested)
		end
	end
end
vim.schedule(function()
	treesitter.install(missing):await(vim.schedule_wrap(on_complete))
end)
