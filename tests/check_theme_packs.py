#!/usr/bin/env python3
"""Check rendered offline packs; optionally compare with a local --upstream snapshot."""

import argparse
import json
import os
import re
import shutil
import subprocess
import sys
import tempfile
from pathlib import Path

from check_repo_invariants import PERSONAL_NAME_RE

try:
    import tomllib
except ModuleNotFoundError:
    import tomli as tomllib

ROOT = Path(__file__).resolve().parents[1]
SOURCE = Path("private_dot_config/dotfiles/themes")
DEST = ".config/dotfiles/themes"
FILES = {
    "kitty": "kitty.conf", "tmux": "tmux.conf", "herdr": "herdr-theme.toml",
    "starship": "starship.toml", "fzf": "fzf.opts", "nvim": "metadata.json",
    "btop": "btop.theme", "zathura": "zathura", "lazygit": "lazygit.yml",
    "yazi": "yazi.toml", "eza": "eza/theme.yml", "difftastic": "appearance",
}
CONFIG = {"kitty": ".config/kitty", "herdr": ".config/herdr/config.toml", "zathura": ".config/zathura"}
UPSTREAM = {"kitty", "btop", "lazygit", "yazi", "eza"}


def check_generator(dest, snapshot):
    command = [sys.executable, "app/sync_themes.py"]
    subprocess.run(command + ["--check"], cwd=ROOT, check=True)
    # Copy only the generator and its inputs, including the hand-tuned files it must leave alone.
    (dest / "app").mkdir(parents=True)
    (dest / ".chezmoidata").mkdir()
    for path in (ROOT / ".chezmoidata").glob("themes-*.toml"):
        shutil.copyfile(path, dest / ".chezmoidata" / path.name)
    for name in ("sync_themes.py", "themes-upstream.toml"):
        shutil.copyfile(ROOT / "app" / name, dest / "app" / name)
    shutil.copytree(ROOT / SOURCE, dest / SOURCE)

    def contents():
        return {p.relative_to(dest): p.read_bytes() for p in dest.rglob("*") if p.is_file()}

    expected = contents()
    modes = [["--boilerplate-only"]]
    if snapshot:
        refs = json.loads((snapshot / "MANIFEST.json").read_text())["variants"]
        pins = tomllib.loads((dest / "app/themes-upstream.toml").read_text())["variants"]
        assert refs.keys() == pins.keys()
        for slug, tools in refs.items():
            assert tools.keys() == UPSTREAM
            for tool, ref in tools.items():
                pin = pins[slug][tool]
                assert all(pin[k] == ref[k] for k in ("repo", "commit", "path")), (slug, tool)
                assert pin["upstream_sha256"] == ref["sha256"], (slug, tool)
        sync = ["--sync", "--from-dir", str(snapshot.resolve())]
        modes.append(sync)
        # A pin mismatch must abort the entire sync unless a hash update was requested.
        manifest = dest / "app/themes-upstream.toml"
        digest = pins["rose-pine"]["kitty"]["upstream_sha256"]
        manifest.write_text(manifest.read_text().replace(digest, "0" * 64))
        before = contents()
        failed = subprocess.run(command + sync, cwd=dest, capture_output=True, text=True)
        assert failed.returncode and "upstream_sha256 mismatch" in failed.stderr
        assert contents() == before
        subprocess.run(command + sync + ["--update-hashes"], cwd=dest, check=True, stdout=subprocess.DEVNULL)
        assert contents() == expected

    for mode in modes:
        # Force reconstruction, then repeat on the resulting clean tree.
        pack = dest / SOURCE / "packs/rose-pine"
        (pack / "metadata.json").write_text("stale\n")
        if mode[0] == "--sync":
            (pack / "kitty.conf").write_text("stale\n")
        failed = subprocess.run(command + ["--check"], cwd=dest, capture_output=True, text=True)
        assert failed.returncode and ("provenance" if mode[0] == "--sync" else "metadata.json") in failed.stderr
        for _ in range(2):
            subprocess.run(command + mode, cwd=dest, check=True, stdout=subprocess.DEVNULL)
            assert contents() == expected, mode
    print("Offline generator round trips passed: " + ", ".join(mode[0] for mode in modes))


def clean_source(dest):
    shutil.copytree(ROOT / "tests/fixtures/clean_sample", dest / ".chezmoidata")
    for rel in (".chezmoi.toml.tmpl", ".chezmoiignore", ".chezmoidata/themes-rose-pine.toml",
                ".chezmoitemplates/effective-host", ".chezmoitemplates/effective-network", ".chezmoitemplates/software-selection", ".chezmoitemplates/theme-targets",
                ".chezmoitemplates/starship-theme",
                ".chezmoitemplates/fzf-theme-opts", ".chezmoitemplates/tmux-theme-conf",
                "private_dot_config/starship/base.toml"):
        (dest / rel).parent.mkdir(parents=True, exist_ok=True)
        shutil.copyfile(ROOT / rel, dest / rel)
    # Include all packs and a stray source link: selection and ownership must filter them out.
    shutil.copytree(ROOT / SOURCE, dest / SOURCE)
    (dest / SOURCE / "symlink_current").write_text("packs/rose-pine\n")


def expected_targets(machine, bundles):
    selected = [bundles[b] for b in machine["bundles"]]
    mise = {tool for b in selected for tool in b.get("mise", [])}
    config = {path for b in selected for path in b.get("config", [])}
    if not selected:
        mise.update(("starship", "fzf"))
    targets = {}
    for tool, filename in FILES.items():
        if tool in CONFIG:
            if CONFIG[tool] not in config:
                continue
        elif ("neovim" if tool == "nvim" else tool) not in mise:
            continue
        targets[tool] = {"pack_file": filename}
        if tool in ("kitty", "tmux", "herdr"):
            targets[tool]["reload"] = tool
        if tool == "herdr":
            targets[tool]["config_path"] = CONFIG[tool]
    return targets


def check_yaml(entries, cmd, env):
    # Use chezmoi's parser so CI needs no separate Python YAML package.
    yamls = {k: v["contents"] for k, v in entries.items() if k.endswith(".yml")}
    probe = ('{{ $d := dict }}{{ range $k, $v := .yamls }}'
             '{{ $_ := set $d $k ($v | fromYaml) }}{{ end }}{{ $d | toJson }}')
    args = ["--override-data", json.dumps({"yamls": yamls}), "execute-template", probe]
    parsed = json.loads(subprocess.check_output(cmd + args, env=env))
    for path in yamls:
        if path.endswith("lazygit.yml"):
            assert parsed[path]["gui"]["theme"], path
        else:
            assert parsed[path]["filekinds"], path


def check_pack(slug, theme, files, env):
    for tool in UPSTREAM:
        assert re.match(r"# Upstream: [\w-]+/[\w-]+@[a-f0-9]{12,40} \(.+\)\n", files[FILES[tool]]), (slug, tool)
    assert "theme[main_bg]" in files["btop.theme"]
    assert re.search(r"(?m)^tab_bar_background\s+#[0-9a-fA-F]{6}$", files["kitty.conf"]), slug
    assert not re.search(r'(?mi)^\s*set\s+recolor\s+"?true', files["zathura"]), slug
    assert tomllib.loads(files["yazi.toml"])["mgr"]["syntect_theme"] == ""

    ss = tomllib.loads(files["starship.toml"])
    assert ss["format"] == ("$directory$git_branch$git_status$container$pixi$conda$python"
                            "$fill$cmd_duration$hostname$line_break$character")
    assert not {"c", "golang", "nodejs", "rust", "time"}.intersection(ss)
    assert "substitutions" not in ss["directory"]
    assert ss["pixi"]["detect_files"] == ss["python"]["detect_files"] == ss["python"]["detect_extensions"] == []
    assert ss["palette"] == slug and ss["git_branch"]["style"] == "fg:branch"
    palette = ss["palettes"][slug]
    for role in ("error", "warn", "accent", "lang", "vcs", "primary"):
        assert palette[role] == theme["starship"][role]
    assert palette["branch"] == palette["lang" if theme["appearance"] == "light" else "vcs"]

    tmux = files["tmux.conf"]
    assert "set -g status-style" in tmux
    style = r'set -gw? (?:[a-z-]+-(?:style|colour)|status-left|status-right) ".*#[a-f0-9]{6}.*"'
    for line in tmux.splitlines():
        if line.strip() and not line.startswith("#"):
            assert re.fullmatch(style, line), line

    opts = files["fzf.opts"]
    colors = {}
    for line in opts.splitlines():
        if line == "--highlight-line":
            continue
        assert line.startswith("--color="), line
        for pair in line.removeprefix("--color=").split(","):
            token, value = pair.split(":")
            assert re.fullmatch(r"#[a-f0-9]{6}", value), pair
            colors[token] = value
    for key, value in theme["fzf"].items():
        assert colors[key.replace("Plus", "+")] == value
    assert {"separator", "scrollbar", "label", "query", "preview-border"} <= colors.keys()
    home = Path(env["HOME"])
    if shutil.which("fzf"):
        path = home / "fzf.opts"
        path.write_text(opts)
        subprocess.run(["fzf", "--filter=probe"], input="probe\n", text=True, check=True,
                       env={**env, "FZF_DEFAULT_OPTS_FILE": str(path)}, stdout=subprocess.DEVNULL)

    herdr = tomllib.loads(files["herdr-theme.toml"])
    custom = herdr["theme"].pop("custom")
    assert herdr == {"theme": {"name": theme["herdr"], "auto_switch": False}}
    assert custom.pop("panel_bg") == "reset"
    assert custom.keys() == {"sidebar_bg", "active_row_bg", "selection_bg", "surface_dim", "accent",
                             "mauve", "green", "yellow", "red", "peach"}
    assert all(re.fullmatch(r"#[a-f0-9]{6}", color) for color in custom.values())
    assert custom["accent"] == custom["mauve"] == palette["primary"]
    assert custom["yellow"] == palette["warn"] and custom["red"] == palette["error"]
    if shutil.which("herdr"):
        config = home / ".config/herdr/config.toml"
        config.parent.mkdir(parents=True, exist_ok=True)
        config.write_text(files["herdr-theme.toml"])
        subprocess.run(["herdr", "config", "check"], env=env, check=True, stdout=subprocess.DEVNULL)


def check_source(source, home):
    home.mkdir()
    env = {"HOME": str(home), "PATH": os.environ["PATH"], "TMPDIR": str(home)}
    cmd = ["chezmoi", "--source", str(source), "--destination", str(home), "--no-tty",
           "--config", str(home / "chezmoi.toml")]
    data = source / ".chezmoidata"
    profiles = tomllib.loads((data / "profiles.toml").read_text())["profiles"]
    bundles = tomllib.loads((data / "tools.toml").read_text())["bundles"]
    themes, schemes = {}, {}
    for path in data.glob("themes-*.toml"):
        spec = tomllib.loads(path.read_text())
        themes.update(spec["themes"])
        schemes.update(spec["schemes"])
    clean = source != ROOT
    assert len(themes) == (3 if clean else 7)
    default = "rose-pine" if clean else "catppuccin-latte"
    subprocess.run(cmd + ["init", "--promptString", f"profile={next(iter(profiles))}",
                          "--promptString", f"theme={default}"], env=env, check=True)
    variants = {}
    for slug, theme in themes.items():
        assert re.fullmatch(r"[a-z0-9][a-z0-9-]*", slug)
        variants[slug] = {
            "scheme": theme["scheme"], "description": theme["description"], "appearance": theme["appearance"],
            "pack_dir": f"packs/{slug}", "nvim": {"plugin": schemes[theme["scheme"]]["nvimName"], "scheme": theme["nvim"]},
        }
    checked_packs = False
    for name, prof_spec in profiles.items():
        profile = cmd + ["--override-data", json.dumps({"profile": name, "host": ""})]
        output = subprocess.check_output(
            profile + ["dump", "--exclude", "externals", "--format", "json", str(home / DEST)], env=env, text=True,
        )
        entries = json.loads(output)
        targets = expected_targets(prof_spec, bundles)
        ignore = subprocess.check_output(
            profile + ["execute-template", "--file", str(source / ".chezmoiignore")], env=env, text=True,
        ).splitlines()
        for tool, directory in (("starship", ".config/starship"), ("btop", ".config/btop/themes"), ("yazi", ".config/yazi")):
            for pattern in (directory, f"{directory}/**"):
                assert ignore.count(pattern) == (0 if tool in targets else 1), (name, pattern)
        check_contents = not checked_packs and targets.keys() == FILES.keys()
        if clean:
            assert not PERSONAL_NAME_RE.search(output)
            assert targets.keys() == {"starship", "fzf"}
        catalog = json.loads(entries[f"{DEST}/catalog.json"]["contents"])
        assert catalog == {
            "schema_version": 1, "default_theme": default, "themes": variants, "targets": targets,
            "schemes": [{"slug": k, "description": v["description"]} for k, v in sorted(schemes.items())],
        }, name
        expected = {DEST, f"{DEST}/catalog.json", f"{DEST}/packs"}
        filenames = {v["pack_file"] for v in targets.values()} | {"appearance", "metadata.json"}
        for slug, variant in variants.items():
            base = f"{DEST}/{variant['pack_dir']}"
            expected.add(base)
            if "eza" in targets:
                expected.add(f"{base}/eza")
            expected.update(f"{base}/{f}" for f in filenames)
            files = {f: entries[f"{base}/{f}"]["contents"] for f in filenames}
            assert files["appearance"] == variant["appearance"] + "\n"
            assert json.loads(files["metadata.json"]) == {
                "schema_version": 1, "slug": slug, "scheme": variant["scheme"],
                "appearance": variant["appearance"], "nvim": variant["nvim"],
            }
            if check_contents:
                check_pack(slug, themes[slug], files, env)
        assert entries.keys() == expected, (name, entries.keys() ^ expected)
        if check_contents:
            check_yaml(entries, cmd, env)
            checked_packs = True
        print(f"{name}: {len(variants)} packs, {len(targets)} targets")
    assert checked_packs or clean


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--upstream", type=Path, help="offline upstream directory containing MANIFEST.json")
    args = parser.parse_args()
    with tempfile.TemporaryDirectory(prefix="dotfiles-theme-packs-") as tmp:
        root = Path(tmp)
        check_generator(root / "generator", args.upstream)
        check_source(ROOT, root / "home")
        clean_source(root / "clean")
        check_source(root / "clean", root / "clean-home")
    print("Offline theme packs and catalogs passed.")
