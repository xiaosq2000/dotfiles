//! Local, offline theme activation shared by the CLI, sync and dashboard.
pub mod catalog;
pub mod cli;
pub mod publish;
mod reload;
pub mod state;

use crate::infra::home_dir;
use crate::upgrade::state::{WriterGate, try_lock};
use anyhow::{Context, Result};
use catalog::{ThemeCatalog, load_catalog};
use publish::{Options, apply_locked};
use std::path::Path;

const MISSING_CATALOG: &str = "theme catalog not deployed; run dotfiles sync first";

fn locked_catalog(home: &Path) -> Result<(WriterGate, ThemeCatalog)> {
    let gate =
        try_lock()?.context("another sync, upgrade or theme change is running; retry shortly")?;
    let cat = load_catalog(home)?.context(MISSING_CATALOG)?;
    Ok((gate, cat))
}

pub fn apply_from_tui(slug: &str) -> Result<String> {
    let home = home_dir();
    let (gate, cat) = locked_catalog(&home)?;
    let report = apply_locked(&home, &cat, slug, Options::default(), &gate)?;
    Ok(report.summary())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::upgrade::state::try_lock_in;
    use publish::{ThemePlan, ensure_locked};
    use serde_json::{Value, json};
    use state::{
        ThemePrefs, current_link_path, read_active_slug, resolve_active_theme, themes_dir,
    };
    use std::fs;
    use std::os::unix::fs::{MetadataExt, PermissionsExt, symlink};
    use std::os::unix::net::UnixListener;
    use std::path::PathBuf;
    use std::process::Command;
    use std::time::{SystemTime, UNIX_EPOCH};

    // Spawn the current case with isolated XDG paths. Never mutate process env
    // in a threaded test runner, or use the host writer gate or live reloads.
    fn fixture() -> Option<PathBuf> {
        fixture_with(|_, _| {})
    }

    fn fixture_with(setup: impl FnOnce(&mut Command, &Path)) -> Option<PathBuf> {
        let thread = std::thread::current();
        let name = thread.name().unwrap();
        if std::env::var("DOTFILES_THEME_TEST").as_deref() == Ok(name) {
            let home = home_dir();
            assert!(
                home.file_name()
                    .unwrap()
                    .to_string_lossy()
                    .starts_with("dotfiles-theme-test-")
            );
            assert_eq!(themes_dir(&home), home.join(".config/dotfiles/themes"));
            return Some(home);
        }
        let stamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let home = std::env::temp_dir().join(format!(
            "dotfiles-theme-test-{}-{stamp}",
            std::process::id()
        ));
        fs::create_dir(&home).unwrap();
        let mut child = Command::new(std::env::current_exe().unwrap());
        child
            .args(["--exact", name, "--nocapture"])
            .env("DOTFILES_THEME_TEST", name)
            .env("HOME", &home)
            .env_remove("XDG_CONFIG_HOME")
            .env_remove("XDG_STATE_HOME")
            .env_remove("XDG_DATA_HOME")
            .env_remove("DISPLAY")
            .env_remove("WAYLAND_DISPLAY");
        setup(&mut child, &home);
        let output = child.output().unwrap();
        fs::remove_dir_all(home).unwrap();
        assert!(
            output.status.success() && String::from_utf8_lossy(&output.stdout).contains("1 passed"),
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        None
    }

    fn sample() -> Value {
        let mut catalog = json!({
            "schema_version": 1, "default_theme": "one",
            "schemes": [{"slug": "sample", "description": "Sample"}],
            "targets": {"starship":{"pack_file":"starship.toml"}, "fzf":{"pack_file":"fzf.opts"}},
            "themes": {}
        });
        for slug in ["one", "two"] {
            catalog["themes"][slug] = json!({
                "scheme":"sample", "description":slug, "appearance": if slug == "one" {"dark"} else {"light"},
                "pack_dir":format!("packs/{slug}"), "nvim":{"plugin":"sample", "scheme":slug}
            });
        }
        catalog
    }

    fn deploy(home: &Path, herdr: bool) -> ThemeCatalog {
        let mut cat = sample();
        if herdr {
            cat["targets"]["herdr"] =
                json!({"pack_file":"herdr-theme.toml", "config_path":".config/herdr/config.toml"});
        }
        let root = themes_dir(home);
        for slug in ["one", "two"] {
            let dir = root.join("packs").join(slug);
            fs::create_dir_all(&dir).unwrap();
            for file in ["starship.toml", "fzf.opts"] {
                fs::write(dir.join(file), slug).unwrap();
            }
            if herdr {
                fs::write(
                    dir.join("herdr-theme.toml"),
                    format!("[theme]\nname = '{slug}'\n[theme.custom]\npanel_bg = 'reset'\n"),
                )
                .unwrap();
            }
        }
        fs::write(root.join("catalog.json"), cat.to_string()).unwrap();
        load_catalog(home).unwrap().unwrap()
    }

    #[test]
    fn selected_targets_only_and_fail_open_reload_commands() {
        let Some(home) = fixture_with(|child, home| {
            child
                .env("PATH", home.join("bin"))
                .env("XDG_RUNTIME_DIR", home)
                .env("DISPLAY", ":1")
                .env("KITTY_WINDOW_ID", "1")
                .env("KITTY_LISTEN_ON", format!("unix:{}/window", home.display()))
                .env_remove("SSH_CONNECTION")
                .env_remove("SSH_TTY");
        }) else {
            return;
        };
        let _window = UnixListener::bind(home.join("window")).unwrap();
        let _other = UnixListener::bind(home.join("other")).unwrap();
        fs::write(
            home.join("dotfiles-kitty-socket"),
            format!("unix:{}/other\n", home.display()),
        )
        .unwrap();
        let bin = home.join("bin");
        assert_eq!(std::env::var_os("PATH").unwrap(), bin);
        fs::create_dir(&bin).unwrap();
        for tool in ["kitten", "tmux", "herdr", "gsettings"] {
            let path = bin.join(tool);
            let script = r#"#!/bin/sh
printf '%s:%s\n' "${0##*/}" "$*" >> "$HOME/reloads"
[ "${0##*/}" != herdr ]
"#;
            fs::write(&path, script).unwrap();
            fs::set_permissions(path, fs::Permissions::from_mode(0o700)).unwrap();
        }
        deploy(&home, true);
        let root = themes_dir(&home);
        let path = root.join("catalog.json");
        let mut cat: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        cat["targets"]["herdr"]["reload"] = json!("herdr");
        for tool in ["tmux", "kitty"] {
            let file = format!("{tool}.conf");
            cat["targets"][tool] = json!({"pack_file":file, "reload":tool});
            fs::write(root.join("packs/two").join(file), "").unwrap();
        }
        fs::write(path, cat.to_string()).unwrap();
        let cat = load_catalog(&home).unwrap().unwrap();
        let gate = try_lock_in(&home.join("lock")).unwrap().unwrap();
        let opts = Options {
            desktop_override: Some(true),
        };
        let log = home.join("reloads");
        assert!(apply_locked(&home, &cat, "one", opts, &gate).is_err());
        assert!(!log.exists() && !current_link_path(&home).is_symlink());
        let report = apply_locked(&home, &cat, "two", opts, &gate).unwrap();
        assert!(report.summary().contains("herdr failed"));
        assert_eq!(read_active_slug(&home, &cat).as_deref(), Some("two"));
        let calls = fs::read_to_string(&log).unwrap();
        let current = current_link_path(&home);
        let current = current.display();
        assert_eq!(
            calls,
            format!(
                "herdr:server reload-config\nkitten:@ --to unix:{}/window set-colors --all --configured {current}/kitty.conf\ntmux:list-sessions\ntmux:source-file {current}/tmux.conf\ngsettings:set org.gnome.desktop.interface color-scheme prefer-light\n",
                home.display()
            )
        );
        ensure_locked(&home, &cat, None, &gate).unwrap();
        assert_eq!(fs::read_to_string(&log).unwrap(), calls);
        fs::write(
            home.join(".config/herdr/config.toml"),
            "[theme]\nname='old'\n",
        )
        .unwrap();
        ensure_locked(&home, &cat, None, &gate).unwrap();
        assert_eq!(
            fs::read_to_string(log).unwrap(),
            format!("{calls}herdr:server reload-config\n")
        );
    }

    #[test]
    fn kitty_stale_socket_does_not_mask_live_socket() {
        let Some(home) = fixture_with(|child, home| {
            child
                .env("PATH", home.join("bin"))
                .env("XDG_RUNTIME_DIR", home)
                .env(
                    "KITTY_LISTEN_ON",
                    format!("unix:{}/a-stale", home.display()),
                )
                .env_remove("KITTY_WINDOW_ID")
                .env_remove("SSH_CONNECTION")
                .env_remove("SSH_TTY");
        }) else {
            return;
        };
        drop(UnixListener::bind(home.join("a-stale")).unwrap());
        let _live = UnixListener::bind(home.join("b-live")).unwrap();
        fs::write(
            home.join("dotfiles-kitty-socket"),
            format!("unix:{}/b-live\n", home.display()),
        )
        .unwrap();
        let bin = home.join("bin");
        fs::create_dir(&bin).unwrap();
        let kitten = bin.join("kitten");
        fs::write(
            &kitten,
            r#"#!/bin/sh
case "$3" in
    "unix:$HOME/a-stale") echo stale >> "$HOME/calls"; exit 1 ;;
    "unix:$HOME/b-live") echo live >> "$HOME/calls"; exit 0 ;;
    *) exit 1 ;;
esac
"#,
        )
        .unwrap();
        fs::set_permissions(kitten, fs::Permissions::from_mode(0o700)).unwrap();
        deploy(&home, false);
        fs::write(themes_dir(&home).join("packs/one/kitty.conf"), "").unwrap();
        symlink("packs/one", current_link_path(&home)).unwrap();
        assert_eq!(
            reload::Reload::Kitty.notify(&home),
            reload::ReloadOutcome::Done
        );
        assert_eq!(
            fs::read_to_string(home.join("calls")).unwrap(),
            "stale\nlive\n"
        );
    }

    #[test]
    fn catalog_rejects_unsafe_inputs_and_redirection() {
        let Some(home) = fixture() else { return };
        assert!(load_catalog(&home).unwrap().is_none());
        deploy(&home, true);
        let root = themes_dir(&home);
        let reject = |cat: Value| {
            fs::write(root.join("catalog.json"), cat.to_string()).unwrap();
            assert!(load_catalog(&home).is_err(), "accepted {cat}");
        };
        for path in ["", "../file", "a/../file", "/file", "a\0b", "a/./b"] {
            let mut cat = sample();
            cat["targets"]["fzf"]["pack_file"] = json!(path);
            reject(cat);
        }
        for (pointer, value) in [
            ("/schema_version", json!(2)),
            ("/themes/one/pack_dir", json!("packs/two")),
            ("/schemes/0/slug", json!("Bad.slug")),
            ("/default_theme", json!("-flag")),
        ] {
            let mut cat = sample();
            *cat.pointer_mut(pointer).unwrap() = value;
            reject(cat);
        }
        let mut cat = sample();
        cat["targets"]["herdr"] =
            json!({"pack_file":"herdr-theme.toml", "config_path":".config/other"});
        reject(cat);
        let mut cat = sample();
        cat["themes"]["A/slug"] = cat["themes"]["one"].clone();
        cat["themes"]["A/slug"]["pack_dir"] = json!("packs/A/slug");
        reject(cat);
        deploy(&home, false);
        fs::rename(&root, home.join("real")).unwrap();
        symlink(home.join("real"), root).unwrap();
        assert!(load_catalog(&home).is_err());
    }

    #[test]
    fn clean_sample_preserves_active_choice_and_gate_across_ensure() {
        let Some(home) = fixture() else { return };
        let cat = deploy(&home, false);
        let lock = home.join("gate");
        let gate = try_lock_in(&lock).unwrap().unwrap();
        let current = current_link_path(&home);
        let report = ensure_locked(&home, &cat, Some("two"), &gate).unwrap();
        assert_eq!(report.summary(), "theme: one · current updated");
        assert_eq!(fs::read_link(&current).unwrap(), Path::new("packs/one"));
        let report = apply_locked(&home, &cat, "two", Options::default(), &gate).unwrap();
        assert_eq!(report.summary(), "theme: two · current updated");
        assert_eq!(read_active_slug(&home, &cat).as_deref(), Some("two"));
        let context = home.join(".config/dotfiles/context.json");
        let seed = r#"{"schema_version":2,"theme":"one","host":"dev","profile":"","hosts":{"dev":{"bundles":[]}},"source_dir":"src","working_tree":"work"}"#;
        fs::write(&context, seed).unwrap();
        fs::set_permissions(&context, fs::Permissions::from_mode(0o644)).unwrap();
        assert_eq!(
            resolve_active_theme(&home, Some("one")).as_deref(),
            Some("two")
        );
        assert_eq!(
            crate::infra::deployed_context_strict(&home).unwrap().1.theme,
            "two"
        );
        assert_eq!(crate::infra::deployed_context(&home).1.theme, "two");
        let inode = current.symlink_metadata().unwrap().ino();
        let report = ensure_locked(&home, &cat, Some("one"), &gate).unwrap();
        assert!(!report.changed());
        assert_eq!(report.summary(), "theme: two");
        assert_eq!(current.symlink_metadata().unwrap().ino(), inode);
        assert_eq!(fs::read_to_string(context).unwrap(), seed);
        for tool in ["kitty", "tmux", "herdr", "zathura"] {
            assert!(!home.join(".config").join(tool).exists());
        }
        assert!(try_lock_in(&lock).unwrap().is_none());
        let available = || {
            Command::new("python3").args(["-c", "import fcntl, sys\nf = open(sys.argv[1], 'r+')\ntry: fcntl.lockf(f, fcntl.LOCK_EX | fcntl.LOCK_NB)\nexcept BlockingIOError: sys.exit(1)"])
            .arg(lock.join("upgrade.lock")).status().unwrap().success()
        };
        assert!(!available());
        drop(gate);
        assert!(available());
    }

    #[test]
    fn missing_default_uses_a_valid_seed_without_rewriting_it() {
        let Some(home) = fixture() else { return };
        assert_eq!(cli::cmd_theme(&["--ensure".into()]).unwrap(), 0);
        let mut cat = deploy(&home, false);
        cat.default_theme = "removed".into();
        let context = home.join(".config/dotfiles/context.json");
        let seed = r#"{"schema_version":1,"theme":"two"}"#;
        fs::write(&context, seed).unwrap();
        assert_eq!(
            state::selection(&home, &cat, Some("one")).as_deref(),
            Some("one")
        );
        let gate = try_lock_in(&home.join("lock")).unwrap().unwrap();
        ensure_locked(&home, &cat, None, &gate).unwrap();
        assert_eq!(read_active_slug(&home, &cat).as_deref(), Some("two"));
        assert_eq!(fs::read_to_string(context).unwrap(), seed);
    }

    #[test]
    fn ensure_repairs_stale_links_but_never_clobbers_files_or_follows_packs() {
        let Some(home) = fixture() else { return };
        let cat = deploy(&home, false);
        let gate = try_lock_in(&home.join("lock")).unwrap().unwrap();
        let current = current_link_path(&home);
        for target in [
            "packs/unknown",
            "packs//two",
            "packs/two/",
            "/packs/two",
            "packs/../two",
        ] {
            symlink(target, &current).unwrap();
            assert!(read_active_slug(&home, &cat).is_none());
            assert!(
                ensure_locked(&home, &cat, None, &gate)
                    .unwrap()
                    .link_changed
            );
            assert_eq!(fs::read_link(&current).unwrap(), Path::new("packs/one"));
            fs::remove_file(&current).unwrap();
        }
        fs::write(&current, "keep").unwrap();
        assert!(ensure_locked(&home, &cat, None, &gate).is_err());
        assert_eq!(fs::read_to_string(&current).unwrap(), "keep");
        fs::remove_file(&current).unwrap();
        let pack = themes_dir(&home).join("packs/one");
        fs::rename(&pack, home.join("elsewhere")).unwrap();
        symlink(home.join("elsewhere"), pack).unwrap();
        assert!(ensure_locked(&home, &cat, None, &gate).is_err());
        assert!(!current.is_symlink());
    }

    #[test]
    fn herdr_preview_is_read_only_and_merge_preserves_other_statements() {
        let Some(home) = fixture() else { return };
        let cat = deploy(&home, true);
        let config = home.join(".config/herdr/config.toml");
        fs::create_dir_all(config.parent().unwrap()).unwrap();
        let before = r#"# user preferences
onboarding = true
[keys]
quit = "q"
[[keys.command]]
name = "local"
command = """echo 'start'
[theme]
# not a header
"""
[theme]
name = 'old'
[theme.custom]
panel_bg = 'old'

# display settings
[ui]
notes = '''a
[theme.custom]
b'''
"#;
        fs::write(&config, before).unwrap();
        let plan = ThemePlan::apply(&home, &cat, "two", Options::default()).unwrap();
        let preview = plan.preview();
        assert!(preview.contains("(missing) -> packs/two"));
        assert!(
            preview.contains("@@ -")
                && preview.contains("-name = 'old'")
                && preview.contains("+name = 'two'")
        );
        assert!(!preview.contains("command ="));
        assert_eq!(
            cli::cmd_theme(&["--dry-run".into(), "two".into(), "--no-externals".into()]).unwrap(),
            0
        );
        assert_eq!(fs::read_to_string(&config).unwrap(), before);
        assert!(!current_link_path(&home).is_symlink());
        let gate = try_lock_in(&home.join("lock")).unwrap().unwrap();
        assert!(
            apply_locked(&home, &cat, "two", Options::default(), &gate)
                .unwrap()
                .herdr_changed
        );
        let after = fs::read_to_string(&config).unwrap();
        assert!(after.starts_with(before.split("[theme]\nname").next().unwrap()));
        assert!(
            after.contains("\n\n# display settings\n[ui]\nnotes = '''a\n[theme.custom]\nb'''\n")
        );
        assert!(after.ends_with("[theme]\nname = 'two'\n[theme.custom]\npanel_bg = 'reset'\n"));
        let ino = config.metadata().unwrap().ino();
        assert_eq!(
            ensure_locked(&home, &cat, None, &gate).unwrap().summary(),
            "theme: two"
        );
        assert_eq!(config.metadata().unwrap().ino(), ino);
        fs::write(&config, "# drift\n[theme]\nname='old'\n").unwrap();
        let report = ensure_locked(&home, &cat, None, &gate).unwrap();
        assert!(report.herdr_changed && !report.link_changed);
        fs::remove_file(&config).unwrap();
        assert!(
            ensure_locked(&home, &cat, None, &gate)
                .unwrap()
                .herdr_changed
        );
        assert_eq!(
            fs::read_to_string(config).unwrap(),
            fs::read_to_string(current_link_path(&home).join("herdr-theme.toml")).unwrap()
        );
    }

    #[test]
    fn herdr_replaces_root_inline_and_dotted_themes_but_keeps_nested_keys() {
        let Some(home) = fixture() else { return };
        let cat = deploy(&home, true);
        let gate = try_lock_in(&home.join("lock")).unwrap().unwrap();
        let config = home.join(".config/herdr/config.toml");
        fs::create_dir_all(config.parent().unwrap()).unwrap();
        let block =
            fs::read_to_string(themes_dir(&home).join("packs/one/herdr-theme.toml")).unwrap();
        let other = "onboarding = true\n[ui]\ntheme = 'local'\n";
        for root in [
            "theme = { name = 'old' }",
            "theme.name = 'old'\ntheme.custom.panel_bg = 'old'",
        ] {
            fs::write(&config, format!("# preferences\n{root}\n{other}")).unwrap();
            assert!(
                ensure_locked(&home, &cat, None, &gate)
                    .unwrap()
                    .herdr_changed
            );
            assert_eq!(
                fs::read_to_string(&config).unwrap(),
                format!("# preferences\n{other}{block}")
            );
            assert!(!ensure_locked(&home, &cat, None, &gate).unwrap().changed());
        }
    }

    #[test]
    fn unsafe_herdr_is_rejected_before_switching() {
        let Some(home) = fixture() else { return };
        let cat = deploy(&home, true);
        let gate = try_lock_in(&home.join("lock")).unwrap().unwrap();
        let config = home.join(".config/herdr/config.toml");
        let dir = config.parent().unwrap();
        let apply = || apply_locked(&home, &cat, "two", Options::default(), &gate);
        symlink(&home, dir).unwrap();
        assert!(apply().is_err());
        fs::remove_file(dir).unwrap();
        fs::create_dir(dir).unwrap();
        symlink(home.join("victim"), &config).unwrap();
        assert!(apply().is_err());
        fs::remove_file(&config).unwrap();
        for broken in [
            "[keys\n",
            "theme = 'inline'\n",
            "[theme]\nname = 'unterminated",
        ] {
            fs::write(&config, broken).unwrap();
            assert!(apply().is_err());
            assert_eq!(fs::read_to_string(&config).unwrap(), broken);
        }
        fs::write(&config, "[ui]\n").unwrap();
        fs::write(
            themes_dir(&home).join("packs/two/herdr-theme.toml"),
            "[theme]\n[ui]\n",
        )
        .unwrap();
        assert!(apply().is_err());
        assert_eq!(fs::read_to_string(config).unwrap(), "[ui]\n");
        assert!(!current_link_path(&home).is_symlink());
    }

    #[test]
    fn desktop_sync_is_opt_in_and_dry_run_never_writes_preferences() {
        let Some(home) = fixture() else { return };
        let cat = deploy(&home, false);
        let preview = |desktop_override| {
            ThemePlan::apply(&home, &cat, "two", Options { desktop_override })
                .unwrap()
                .preview()
        };
        assert!(!preview(None).contains("GNOME"));
        assert!(preview(Some(true)).contains("prefer-light"));
        let path = home.join(".local/state/dotfiles/theme-prefs.json");
        cli::cmd_theme(&["--desktop-sync".into(), "on".into(), "-n".into()]).unwrap();
        assert!(!path.exists());
        let gate = try_lock_in(&home.join("lock")).unwrap().unwrap();
        ThemePrefs::save(&home, true, &gate).unwrap();
        assert_eq!(path.metadata().unwrap().mode() & 0o777, 0o600);
        assert!(preview(None).contains("prefer-light"));
        assert!(!preview(Some(false)).contains("GNOME"));
        ensure_locked(&home, &cat, None, &gate).unwrap();
        assert_eq!(
            ensure_locked(&home, &cat, None, &gate).unwrap().summary(),
            "theme: one"
        );
        ThemePrefs::save(&home, false, &gate).unwrap();
        assert!(!preview(None).contains("GNOME"));
    }
}
