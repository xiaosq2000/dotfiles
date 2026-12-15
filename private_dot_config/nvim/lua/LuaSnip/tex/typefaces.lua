local ls = require("luasnip")
local s = ls.snippet
local sn = ls.snippet_node
local t = ls.text_node
local i = ls.insert_node
local f = ls.function_node
local d = ls.dynamic_node
local fmt = require("luasnip.extras.fmt").fmt
local fmta = require("luasnip.extras.fmt").fmta
local rep = require("luasnip.extras").rep

return {
	s(
		{ trig = "typefaces" },
		fmta(
			[[
\usepackage{fontawesome5}
\usepackage[no-math]{fontspec}
    \setmainfont{Source Serif 4}
    \setsansfont{Source Sans 3}
    \setmonofont[
        Extension=.otf,
        UprightFont=*-Regular, BoldFont=*-Bold,
        ItalicFont=*-RegularIt, BoldItalicFont=*-BoldIt
    ]{SourceCodePro}
    % \setmainfont{TeX Gyre Pagella}
    % \setsansfont{TeX Gyre Heros}
    % \setmonofont{Fira Code}
\usepackage{xeCJK}
    \setCJKmainfont{Source Han Serif CN}
    \setCJKsansfont{Source Han Sans SC}
    \setCJKmonofont{Source Han Sans SC}
    ]],
			{}
		)
	),
}
