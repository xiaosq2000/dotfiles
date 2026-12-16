#!/usr/bin/env python3
"""Render every machine and theme without downloads or installation, then check shell syntax."""

import json
import os
from pathlib import Path
import subprocess
import tempfile
import tomllib

ROOT = Path(__file__).resolve().parents[1]
machines = tomllib.loads((ROOT / ".chezmoidata/machines.toml").read_text())["machines"]
app_version = tomllib.loads((ROOT / "app/Cargo.toml").read_text())["package"]["version"]
app_backend = tomllib.loads((ROOT / ".chezmoidata/mise.toml").read_text())["mise"]["dotfiles"]["tool"]
themes = {}
for theme_file in sorted((ROOT / ".chezmoidata").glob("themes-*.toml")):
    themes.update(tomllib.loads(theme_file.read_text())["themes"])
modify_templates = sorted(
    path.relative_to(ROOT)
    for path in ROOT.rglob("modify_*.tmpl")
    if ".git" not in path.parts
)

with tempfile.TemporaryDirectory(prefix="dotfiles-render-") as temporary:
    home = Path(temporary)
    config = home / "chezmoi.toml"
    # An isolated home keeps the user's identity and configuration out of the test.
    environment = {"HOME": str(home), "PATH": os.environ["PATH"]}
    command = [
        "chezmoi", "--source", str(ROOT), "--destination", str(home),
        "--config", str(config), "--no-tty",
    ]
    subprocess.run(
        command + ["init", "--promptString", "machine=container",
                   "--promptString", "theme=rose-pine"],
        env=environment, check=True,
    )

    for machine in machines:
        print(f"Rendering machine={machine}", flush=True)
        rendered = subprocess.check_output(
            command + ["--override-data", json.dumps({"machine": machine}),
                       "dump", "--exclude", "externals", "--format", "json"],
            env=environment, text=True,
        )
        entries = json.loads(rendered)
        for _path, entry in entries.items():
            if entry["type"] == "script" and entry["contents"].strip():
                subprocess.run(["bash", "-n"], input=entry["contents"], text=True, check=True)
                subprocess.run(
                    ["shellcheck", "--severity=warning", "-"],
                    input=entry["contents"], text=True, check=True,
                )
        for name, shell in (
            (".bashrc", "bash"),
            (".zshenv", "zsh"),
            (".zshrc", "zsh"),
            (".config/dotfiles/env.sh", "sh"),
        ):
            subprocess.run(
                [shell, "-n"], input=entries[name]["contents"],
                text=True, check=True,
            )
        starship_cfg = tomllib.loads(entries[".config/starship.toml"]["contents"])
        for removed in ("c", "golang", "nodejs", "rust", "time"):
            assert removed not in starship_cfg, f"unexpected starship [{removed}] section"
        assert "substitutions" not in starship_cfg.get("directory", {}), "unexpected directory.substitutions"
        assert starship_cfg.get("pixi", {}).get("detect_files") == [], starship_cfg.get("pixi")
        assert starship_cfg.get("python", {}).get("detect_files") == [], starship_cfg.get("python")
        assert starship_cfg.get("python", {}).get("detect_extensions") == [], starship_cfg.get("python")
        json.loads(entries[".config/dotfiles/policy.json"]["contents"])
        rec_cfg = json.loads(entries[".config/dotfiles/reconcile.json"]["contents"])
        assert rec_cfg["machine"] == machine, f"reconcile.json machine mismatch on {machine}"
        downloads = json.loads(entries[".config/dotfiles/downloads.json"]["contents"])
        replacements = downloads["system_replacements"]
        assert replacements.keys().isdisjoint(downloads["resources"]), machine
        desktop = ".local/share/applications/zotero.desktop"
        legacy = ".local/share/applications/dotfiles-zotero.desktop"
        if machine in {"workstation", "laptop"}:
            assert {old: new["package"] for old, new in replacements.items()} == {
                "tex-gyre-pagella": "fonts-texgyre", "source-sans": "fonts-adobe-sourcesans3",
                "noto-color-emoji": "fonts-noto-color-emoji", "inter": "fonts-inter",
                "jetbrains-mono": "fonts-jetbrains-mono", "noto-sans-math": "fonts-noto-core",
                "zotero": "zotero",
            }, machine
            assert replacements["zotero"]["path"] == "/usr/bin/zotero"
            groups = rec_cfg["upgrade_catalog"]["groups"]
            assert groups["zotero"]["members"] == ["mise:zotero-mcp-server"]
            assert "plugins" not in groups and len(groups["fonts"]["members"]) == 8
            assert len(downloads["resources"]) == len(groups["fetch"]["members"]) == 10
            assert not {"better-bibtex", "extra-meta", "arxiv-workflow"} & downloads["resources"].keys()
            assert set(rec_cfg["zotero_plugins"]) == {
                "better-bibtex@iris-advies.com", "extra-meta@dotfiles.local", "arxiv@allanchain.github.com",
            }
        else:
            assert not replacements and not rec_cfg["zotero_plugins"], machine
        assert desktop not in entries and legacy not in entries and ".local/libexec/dotfiles/zotero-launch" not in entries
        if ".config/mise/config.toml" in entries:
            mise_cfg = tomllib.loads(entries[".config/mise/config.toml"]["contents"])
            tools_tbl = mise_cfg.get("tools", {})
            if "rust" in tools_tbl:
                rust = tools_tbl["rust"]
                assert isinstance(rust, dict) and {"rust-analyzer", "rust-src"} <= set(rust["components"]), machine
            assert tools_tbl[app_backend]["version"] == rec_cfg["dotfiles_version"] == app_version, machine
            app_targets = [t for t in rec_cfg["upgrade_catalog"]["targets"] if t["backend_id"] == app_backend]
            assert [(t["id"], t["requested"], t["policy"]) for t in app_targets] == [
                ("dotfiles", app_version, "exact")
            ], machine
            assert "github:rtk-ai/rtk" not in tools_tbl, machine
            for hook_tool, mise_key in (
                ("dotfiles", app_backend),
                ("pnpm", "pnpm"),
                ("zotero-mcp-server", "pipx:zotero-mcp-server"),
                ("herdr", "github:herdrdev/herdr"),
            ):
                if mise_key in tools_tbl:
                    spec = tools_tbl[mise_key]
                    assert isinstance(spec, dict) and f"--tool {hook_tool}" in spec.get("postinstall", ""), (
                        machine,
                        hook_tool,
                        spec,
                    )
        else:
            assert machine == "container", f"unexpected missing mise config on {machine}"
        script_entries = [p for p, e in entries.items() if e["type"] == "script"]
        assert len(script_entries) <= 2, f"{machine}: unexpected script count {script_entries}"

    # Render every theme variant on the fullest machine and check modify_*.tmpl scripts.
    for theme in sorted(themes):
        print(f"Rendering theme={theme}", flush=True)
        override = json.dumps({"machine": "laptop", "theme": theme})
        subprocess.check_output(
            command + ["--override-data", override,
                       "dump", "--exclude", "externals", "--format", "json"],
            env=environment, text=True,
        )
        for template in modify_templates:
            rendered_script = subprocess.check_output(
                command + ["--override-data", override,
                           "execute-template", "--file", str(ROOT / template)],
                env=environment, text=True,
            )
            subprocess.run(["sh", "-n"], input=rendered_script, text=True, check=True)
            subprocess.run(
                ["shellcheck", "--severity=warning", "-"],
                input=rendered_script, text=True, check=True,
            )

print(
    f"All {len(machines)} machine profiles, {len(themes)} themes, "
    f"and {len(modify_templates)} modify templates rendered and passed shell checks."
)
