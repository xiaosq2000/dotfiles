use super::catalog::{ThemeCatalog, load_catalog};
use super::locked_catalog;
use super::publish::{Options, ThemePlan, apply_locked, ensure_locked};
use super::state::{ThemePrefs, selection};
use crate::infra::{home_dir, which};
use anyhow::{Context, Result, bail};
use clap::Parser;
use std::io::{self, IsTerminal, Write};
use std::path::Path;
use std::process::{Command, Stdio};

#[derive(Parser)]
#[command(
    name = "dotfiles theme",
    about = "Switch a local theme, or pick one interactively"
)]
struct Args {
    /// Installed variant to activate
    slug: Option<String>,
    /// Preview changes without locking, writing or reloading
    #[arg(short = 'n', long)]
    dry_run: bool,
    /// Repair the active selection and managed config without switching variants
    #[arg(long, conflicts_with = "slug")]
    ensure: bool,
    /// Sync the desktop color scheme this time
    #[arg(long, conflicts_with = "no_desktop")]
    desktop: bool,
    /// Skip desktop sync this time
    #[arg(long)]
    no_desktop: bool,
    /// Remember the desktop sync preference
    #[arg(long, value_parser = ["on", "off"])]
    desktop_sync: Option<String>,
    #[arg(long, hide = true)]
    no_externals: bool,
}

fn listing(cat: &ThemeCatalog, active: Option<&str>, picker: bool) -> String {
    let mut out = String::new();
    for scheme in &cat.schemes {
        if !picker {
            out.push_str(&format!("{}: {}\n", scheme.slug, scheme.description));
        }
        for (slug, v) in &cat.themes {
            if v.scheme != scheme.slug {
                continue;
            }
            let mark = if active == Some(slug) { '*' } else { ' ' };
            if picker {
                // The first field remains a validated slug for fzf's {1} placeholder.
                out.push_str(&format!(
                    "{slug}\t{mark} {} · {slug}  {}\n",
                    scheme.slug, v.description
                ));
            } else {
                out.push_str(&format!("  {mark} {slug:<22} {}\n", v.description));
            }
        }
    }
    if !picker {
        out.push_str(&format!(
            "Targets: {}\n",
            cat.targets.keys().cloned().collect::<Vec<_>>().join(", ")
        ));
    }
    out
}

fn pick(home: &Path, cat: &ThemeCatalog, opts: Options) -> Result<Option<String>> {
    let active = selection(home, cat, None);
    let Some(fzf) =
        which("fzf").filter(|_| io::stdin().is_terminal() && io::stdout().is_terminal())
    else {
        print!("{}", listing(cat, active.as_deref(), false));
        return Ok(None);
    };
    let flag = match opts.desktop_override {
        Some(true) => " --desktop",
        Some(false) => " --no-desktop",
        None => "",
    };
    let preview = format!(
        r#"--bind=ctrl-d:execute:"$DOTFILES_THEME_EXE" theme --dry-run{flag} {{1}} 2>&1 | ${{PAGER:-less -R}}"#
    );
    let mut child = Command::new(fzf)
        .args([
            "--height=~60%",
            "--layout=reverse",
            "--no-multi",
            "--delimiter=\t",
            "--with-nth=2..",
            "--header=Enter: select · Ctrl-D: preview · Esc: cancel",
            "--with-shell=sh -c",
        ])
        .env("DOTFILES_THEME_EXE", std::env::current_exe()?)
        .arg(preview)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()?;
    let input = child
        .stdin
        .take()
        .context("missing fzf input")?
        .write_all(listing(cat, active.as_deref(), true).as_bytes());
    let result = child.wait_with_output()?;
    match result.status.code() {
        Some(0) => {
            input?;
            let slug = String::from_utf8(result.stdout)?
                .split_whitespace()
                .next()
                .context("empty fzf choice")?
                .to_owned();
            Ok(Some(slug))
        }
        Some(1 | 130) => Ok(None),
        _ => bail!("fzf exited with {}", result.status),
    }
}

pub fn cmd_theme(args: &[String]) -> Result<i32> {
    let home = home_dir();
    let Some(cat) = load_catalog(&home)? else {
        if args.iter().any(|s| s == "--ensure") {
            return Ok(0);
        }
        return crate::cli::commands::exec_helper("theme", args);
    };
    let mut parsed = match Args::try_parse_from(
        std::iter::once("dotfiles theme").chain(args.iter().map(String::as_str)),
    ) {
        Ok(parsed) => parsed,
        Err(err) => {
            err.print()?;
            return Ok(err.exit_code());
        }
    };
    let preference = parsed.desktop_sync.as_deref().map(|s| s == "on");
    let opts = Options {
        desktop_override: if parsed.desktop {
            Some(true)
        } else if parsed.no_desktop {
            Some(false)
        } else {
            preference
        },
    };
    if parsed.slug.is_none() && !parsed.ensure && preference.is_none() {
        parsed.slug = pick(&home, &cat, opts)?;
        if parsed.slug.is_none() {
            return Ok(0);
        }
    }
    if parsed.dry_run {
        if let Some(slug) = parsed.slug {
            print!("{}", ThemePlan::apply(&home, &cat, &slug, opts)?.preview());
        } else if parsed.ensure {
            print!("{}", ThemePlan::ensure(&home, &cat, None, opts)?.preview());
        }
        if let Some(value) = parsed.desktop_sync {
            println!("desktop sync: {value} (dry-run)");
        }
        return Ok(0);
    }

    let (gate, cat) = locked_catalog(&home)?;
    if let Some(slug) = parsed.slug {
        println!(
            "{}",
            apply_locked(&home, &cat, &slug, opts, &gate)?.summary()
        );
    } else if parsed.ensure {
        let report = if opts.desktop_override.is_some() {
            ThemePlan::ensure(&home, &cat, None, opts)?.commit(&home, &gate)?
        } else {
            ensure_locked(&home, &cat, None, &gate)?
        };
        if report.changed() || parsed.desktop {
            println!("{}", report.summary());
        }
    }
    if let Some(enabled) = preference {
        ThemePrefs::save(&home, enabled, &gate)?;
        println!("desktop sync: {}", if enabled { "on" } else { "off" });
    }
    Ok(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn desktop_flags_and_hidden_compatibility_switch() {
        let args =
            Args::try_parse_from(["theme", "two", "-n", "--desktop", "--no-externals"]).unwrap();
        assert!(args.desktop && args.dry_run && !args.no_desktop);
        let args = Args::try_parse_from(["theme", "--no-desktop", "--ensure"]).unwrap();
        assert!(args.no_desktop && args.ensure && !args.desktop);
        for flags in [
            ["--desktop", "--no-desktop"],
            ["--desktop-sync", "maybe"],
            ["--ensure", "two"],
        ] {
            assert!(Args::try_parse_from(["theme", flags[0], flags[1]]).is_err());
        }
        let help = Args::try_parse_from(["theme", "--help"])
            .err()
            .unwrap()
            .to_string();
        assert!(help.contains("--desktop-sync") && !help.contains("--no-externals"));
    }
}
