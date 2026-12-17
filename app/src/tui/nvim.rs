//! Inspect the deployed dotfiles without starting the user's init.lua or installing plugins.
use crate::infra::{home_dir, which, xdg_config_home, xdg_data_home};
use crate::process::run_probe;
use std::fs;
use std::path::Path;

pub(super) const PAGES: [&str; 4] = ["Overview", "Plugins", "LSP", "Keymaps"];

#[derive(Default, Debug, Clone)]
pub(super) struct Report {
    pub version: String,
    pub config: String,
    pub scheme: String,
    pub plugins: Vec<(String, bool)>,
    pub servers: Vec<(String, Option<String>, bool)>,
    pub mappings: Vec<(String, String)>,
}

pub(super) fn probe() -> Report {
    let home = home_dir();
    let config = xdg_config_home(&home).join("nvim");
    let opt = xdg_data_home(&home).join("nvim/site/pack/core/opt");
    let mut report = inspect(&config, &opt);
    let (status, out, _) = run_probe("nvim", &["--version"]);
    report.version = if status == 0 {
        out.lines().next().unwrap_or("unknown").into()
    } else {
        "unavailable (nvim --version)".into()
    };
    report
}

// Only literal declarations in this repo's Lua layout are reported, not runtime state.
fn literal(s: &str) -> Option<&str> {
    let s = s.trim_start();
    let quote = s.chars().next().filter(|c| matches!(c, '\'' | '"'))?;
    Some(s.strip_prefix(quote)?.split_once(quote)?.0)
}

fn server_cmd(path: &Path) -> Option<String> {
    let text = fs::read_to_string(path).ok()?;
    text.lines().find_map(|line| {
        let cmd = line.trim().strip_prefix("cmd = {")?;
        literal(cmd).map(str::to_owned)
    })
}

fn inspect(config: &Path, opt: &Path) -> Report {
    let lua = |file: &str| fs::read_to_string(config.join("lua").join(file)).unwrap_or_default();
    let theme = lua("config/theme.lua");
    let pack = lua("config/pack.lua");
    let lsp = lua("plugins/lsp/lspconfig.lua");
    let maps = lua("core/keymaps.lua");
    let mut report = Report {
        config: if config.join("init.lua").is_file() {
            "init.lua present"
        } else {
            "init.lua missing"
        }
        .into(),
        scheme: theme
            .lines()
            .find_map(|s| literal(s.trim().strip_prefix("scheme = ")?))
            .unwrap_or("unknown")
            .into(),
        ..Report::default()
    };
    let packages = pack.lines().filter_map(|s| {
        literal(s.trim().strip_prefix("plugin(")?)?
            .rsplit('/')
            .next()
    });
    let colors = theme
        .lines()
        .filter_map(|s| literal(s.trim().strip_prefix("{ name = ")?));
    for name in packages.chain(colors) {
        report.plugins.push((name.into(), opt.join(name).is_dir()));
    }
    for name in lsp
        .lines()
        .map(str::trim)
        .skip_while(|s| *s != "local servers = {")
        .skip(1)
        .take_while(|s| *s != "}")
        .filter_map(literal)
    {
        let file = format!("lsp/{name}.lua");
        let cmd = server_cmd(&config.join("after").join(&file))
            .or_else(|| server_cmd(&opt.join("nvim-lspconfig").join(file)));
        let found = cmd.as_deref().and_then(which).is_some();
        report.servers.push((name.into(), cmd, found));
    }
    let maps = maps.lines().map(str::trim).collect::<Vec<_>>().join("\n");
    for block in maps.split("\nmap(").skip(1) {
        let (mode, rest) = if let Some(modes) = block.trim_start().strip_prefix('{') {
            let Some((modes, rest)) = modes.split_once('}') else {
                continue;
            };
            (modes.replace([' ', '"'], ""), rest)
        } else if let Some(mode) = literal(block) {
            (mode.to_owned(), block)
        } else {
            continue;
        };
        if let Some(key) = rest.split_once(',').and_then(|(_, s)| literal(s))
            && let Some(desc) = block.split_once("desc = ").and_then(|(_, s)| literal(s))
        {
            report.mappings.push((format!("{mode} {key}"), desc.into()));
        }
    }
    report
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_managed_declarations_without_installed_plugins() {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../private_dot_config/nvim");
        let report = inspect(&dir, &dir.join("missing"));
        assert!(report.plugins.contains(&("flash.nvim".into(), false)));
        assert!(
            report.servers.iter().any(
                |(id, cmd, _)| id == "yamlls" && cmd.as_deref() == Some("yaml-language-server")
            )
        );
        assert!(report.mappings.iter().any(|(k, _)| k == "n <leader>ec"));
        assert!(report.mappings.iter().any(|(k, _)| k == "n,v gj"));
    }
}
