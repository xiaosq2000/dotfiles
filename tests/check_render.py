#!/usr/bin/env python3
"""Render every machine and theme without downloads or installation, then check shell syntax."""

import json
import os
from pathlib import Path
import subprocess
import tempfile
import tomllib

from policy_data import effective_policy

ROOT = Path(__file__).resolve().parents[1]
def check_generic_machine_render(
    machine: str,
    entries: dict,
    *,
    source_root: Path,
    machines: dict,
    themes: dict,
    app_version: str,
    app_backend: str,
) -> tuple[dict, dict, dict, dict]:
    """Checks that hold for any machine rendered from a valid dotfiles source tree."""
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

    context = json.loads(entries[".config/dotfiles/context.json"]["contents"])
    assert context["schema_version"] == 1 and context["machine"] == machine
    assert context["machines"] == machines and context["themes"] == themes
    assert context["source_dir"] == str(source_root) and context["working_tree"]
    assert context["theme"] in themes and context["bundles"]
    assert set(context["secrets"]) == {"ageIdentity"}

    policy = json.loads(entries[".config/dotfiles/policy.json"]["contents"])
    policy["jail"].pop("machine_rw_dirs")
    assert policy == effective_policy(source_root)
    assert {".secrets", ".config/rbw"} <= set(policy["secrets"]["masked_dirs"])
    assert ".config/chezmoi/key.txt" in policy["secrets"]["masked_files"]

    rec_cfg = json.loads(entries[".config/dotfiles/reconcile.json"]["contents"])
    assert rec_cfg["machine"] == machine, f"reconcile.json machine mismatch on {machine}"
    downloads = json.loads(entries[".config/dotfiles/downloads.json"]["contents"])
    assert all("tags" not in spec for spec in downloads["resources"].values())
    assert all("tags" not in spec for spec in rec_cfg["system_packages"].values())
    replacements = downloads["system_replacements"]
    assert replacements.keys().isdisjoint(downloads["resources"]), machine
    desktop = ".local/share/applications/zotero.desktop"
    legacy = ".local/share/applications/dotfiles-zotero.desktop"
    assert desktop not in entries and legacy not in entries and ".local/libexec/dotfiles/zotero-launch" not in entries

    if ".config/mise/config.toml" in entries:
        mise_cfg = tomllib.loads(entries[".config/mise/config.toml"]["contents"])
        tools_tbl = mise_cfg.get("tools", {})
        if "rust" in tools_tbl:
            rust = tools_tbl["rust"]
            assert isinstance(rust, dict) and {"rust-analyzer", "rust-src"} <= set(rust["components"]), machine
        if app_backend in tools_tbl:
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

    script_entries = [p for p, e in entries.items() if e["type"] == "script"]
    assert len(script_entries) <= 2, f"{machine}: unexpected script count {script_entries}"
    return context, policy, rec_cfg, downloads


def check_personal_fleet_render(
    machine: str,
    entries: dict,
    context: dict,
    policy: dict,
    rec_cfg: dict,
    downloads: dict,
) -> None:
    """Regression checks specific to the maintainer's personal fleet profiles."""
    assert context["vpns"]
    assert context["wireguard"]["connection_name"] == "IMRL Mesh"
    assert {
        ".local/share/dotfiles/vpn",
        ".local/share/um-vpn",
        ".local/share/dotfiles/wg",
        ".local/share/dotfiles/alma",
        ".config/dotfiles/alma",
    } <= set(policy["secrets"]["masked_dirs"])
    assert 23001 in policy["jail"]["blocked_tcp_ports"]
    assert ".local/share/sbc" in policy["jail"]["home_ro_dirs"]
    assert rec_cfg["alma_always_on"] == (machine == "workstation")
    assert entries[".config/dotfiles/mosh-pixi-hosts"]["contents"].split() == ["sicc"]
    replacements = downloads["system_replacements"]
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
    if ".config/mise/config.toml" not in entries:
        assert machine == "container", f"unexpected missing mise config on {machine}"


def main() -> None:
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

        # Deliberately supply namespaces out of order, including duplicate base masks.
        overlay = {
            "z": {
                "secrets": {"masked_dirs": [".secrets", "last"], "masked_files": [".extra-key"]},
                "jail": {"blocked_tcp_ports": [23001, 23002], "hide_home_dirs": [".hidden"],
                         "home_ro_dirs": [".extra-ro"], "home_ro_files": [".extra-rc"],
                         "common_rw_dirs": [".extra-cache"]},
                "repo": {"unexposed_config_dirs": [".config/extra"]},
            },
            "a": {"secrets": {"masked_dirs": [".config/rbw", "first", "first"]}},
        }
        probe = '{{ $_ := set .policy "overlays" (merge .policy.overlays (fromJson `' + json.dumps(overlay) + '`)) }}'
        probe += (ROOT / "private_dot_config/dotfiles/policy.json.tmpl").read_text()
        merged = json.loads(subprocess.check_output(command + ["execute-template", probe], env=environment))
        masks = merged["secrets"]["masked_dirs"]
        assert masks.index("first") < masks.index(".config/dotfiles/alma") < masks.index("last")
        assert len(masks) == len(set(masks)) and ".secrets" in masks and ".config/rbw" in masks

        baseline = effective_policy(ROOT)
        for section, fields in overlay["z"].items():
            for field, extra in fields.items():
                if field != "masked_dirs":
                    assert merged[section][field] == list(dict.fromkeys(baseline[section][field] + extra))

        for machine in machines:
            print(f"Rendering machine={machine}", flush=True)
            rendered = subprocess.check_output(
                command + ["--override-data", json.dumps({"machine": machine}),
                           "dump", "--exclude", "externals", "--format", "json"],
                env=environment, text=True,
            )
            entries = json.loads(rendered)
            context, policy, rec_cfg, downloads = check_generic_machine_render(
                machine,
                entries,
                source_root=ROOT,
                machines=machines,
                themes=themes,
                app_version=app_version,
                app_backend=app_backend,
            )
            check_personal_fleet_render(machine, entries, context, policy, rec_cfg, downloads)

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


if __name__ == "__main__":
    main()
