#!/usr/bin/env python3
"""Render every machine and theme without downloads or installation, then check shell syntax."""

import hashlib
import json
import os
import subprocess
import tempfile
from pathlib import Path

from policy_data import effective_policy

try:
    import tomllib
except ModuleNotFoundError:
    import tomli as tomllib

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

for script in sorted(ROOT.rglob("modify_*")):
    if script.is_file() and script.suffix != ".tmpl" and ".git" not in script.parts:
        subprocess.run(["sh", "-n", script], check=True)
        subprocess.run(["shellcheck", "--severity=warning", script], check=True)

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

    fixture = tomllib.loads((ROOT / "tests/fixtures/selection.toml").read_text())
    expected = fixture.pop("expected")
    selection = json.loads(subprocess.check_output(
        command + ["--override-data", json.dumps(fixture), "execute-template",
                   '{{ includeTemplate "software-selection" . }}'], env=environment,
    ))
    assert {key: selection[key] for key in expected} == expected
    base_agents = (ROOT / "private_dot_agents/AGENTS.md.tmpl").read_bytes().split(b"{{-", 1)[0]
    assert subprocess.check_output(command + ["execute-template", "--file", "private_dot_agents/AGENTS.md.tmpl"],
                                   cwd=ROOT, env=environment) == base_agents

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
    probe = '{{ $_ := set .policy "overlays" (fromJson `' + json.dumps(overlay) + '`) }}'
    probe += (ROOT / "private_dot_config/dotfiles/policy.json.tmpl").read_text()
    merged = json.loads(subprocess.check_output(command + ["execute-template", probe], env=environment))
    masks = merged["secrets"]["masked_dirs"]
    assert masks.index(".config/dotfiles/alma") < masks.index("first") < masks.index("last")
    assert len(masks) == len(set(masks)) and ".secrets" in masks and ".config/rbw" in masks

    # An explicit opt-out must not fall back to bundle hardware providers.
    probe = '{{ $_ := set (index .machines .machine) "hardware_providers" (list) }}'
    probe += (ROOT / "private_dot_config/dotfiles/context.json.tmpl").read_text()
    projected = json.loads(subprocess.check_output(command + ["execute-template", probe], env=environment))
    assert projected["machines"]["container"]["hardware_providers"] == []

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
        for entry in entries.values():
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
        assert ".config/starship.toml" not in entries
        catalog = json.loads(entries[".config/dotfiles/themes/catalog.json"]["contents"])
        for slug in themes:
            key = f".config/dotfiles/themes/packs/{slug}/starship.toml"
            assert (key in entries) == ("starship" in catalog["targets"])
            if key not in entries:
                continue
            starship_cfg = tomllib.loads(entries[key]["contents"])
            assert starship_cfg["palette"] == slug
            for removed in ("c", "golang", "nodejs", "rust", "time"):
                assert removed not in starship_cfg, f"unexpected starship [{removed}] section"
            assert "substitutions" not in starship_cfg.get("directory", {}), "unexpected directory.substitutions"
            assert starship_cfg.get("pixi", {}).get("detect_files") == [], starship_cfg.get("pixi")
            assert starship_cfg.get("python", {}).get("detect_files") == [], starship_cfg.get("python")
            assert starship_cfg.get("python", {}).get("detect_extensions") == [], starship_cfg.get("python")
        context = json.loads(entries[".config/dotfiles/context.json"]["contents"])
        assert context["schema_version"] == 1 and context["machine"] == machine
        fields = {
            "description", "trust", "bundles", "hardware_providers", "sudo", "manageSystem", "pixi", "docs",
            "extra_packages", "exclude_packages", "extra_mise", "exclude_mise", "extra_downloads", "exclude_downloads",
        }
        assert context["machines"] == {machine: {k: v for k, v in machines[machine].items() if k in fields}}
        assert context["themes"] == themes and "vpns" not in context and "wireguard" not in context
        fleet = json.loads(entries[".config/dotfiles/fleet.json"]["contents"])
        assert set(fleet) == {"schema_version", "machine", "machines", "vpns", "wireguard"}
        assert fleet["schema_version"] == 1 and fleet["machine"] == machine
        assert fleet["machines"] == machines and not fleet["vpns"]
        assert context["source_dir"] == str(ROOT) and context["working_tree"]
        assert context["theme"] in themes and context["bundles"]
        assert set(context["secrets"]) == {"ageIdentity"}
        policy = json.loads(entries[".config/dotfiles/policy.json"]["contents"])
        policy["jail"].pop("machine_rw_dirs")
        assert policy == effective_policy(ROOT)
        assert {".secrets", ".config/rbw", ".local/share/dotfiles/vpn",
                ".local/share/dotfiles/wg", ".local/share/dotfiles/alma",
                ".config/dotfiles/alma", ".local/state/dotfiles/overlay"} <= set(policy["secrets"]["masked_dirs"])
        assert ".config/chezmoi/key.txt" in policy["secrets"]["masked_files"]
        assert 23001 in policy["jail"]["blocked_tcp_ports"]
        rec_cfg = json.loads(entries[".config/dotfiles/reconcile.json"]["contents"])
        assert not rec_cfg["alma_always_on"] and not fleet["wireguard"]
        assert not entries.get(".config/dotfiles/mosh-pixi-hosts", {}).get("contents", "").strip()
        assert rec_cfg["digests"]["vpns_config"] == hashlib.sha256((ROOT / ".chezmoidata/vpns.toml").read_bytes()).hexdigest()
        assert rec_cfg["schema_version"] == 1 and not rec_cfg["overlay_attached"]
        assert rec_cfg["trust"] == ("personal" if "vault" in rec_cfg["bundles"] else "shared" if "secrets" in rec_cfg["bundles"] else "public")
        assert rec_cfg["machine"] == machine, f"reconcile.json machine mismatch on {machine}"
        downloads = json.loads(entries[".config/dotfiles/downloads.json"]["contents"])
        assert all("tags" not in spec for spec in downloads["resources"].values())
        assert all("tags" not in spec for spec in rec_cfg["system_packages"].values())
        replacements = downloads["system_replacements"]
        assert replacements.keys().isdisjoint(downloads["resources"]), machine
        desktop = ".local/share/applications/zotero.desktop"
        legacy = ".local/share/applications/dotfiles-zotero.desktop"
        if machine == "desktop":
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
            assert len(downloads["resources"]) == len(groups["fetch"]["members"]) == 9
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
            assert ("gh" in rec_cfg["selection"]["mise"]) == (machine in {"server", "desktop"}), machine
            if "rust" in tools_tbl:
                rust = tools_tbl["rust"]
                assert isinstance(rust, dict) and {"rust-analyzer", "rust-src"} <= set(rust["components"]), machine
            assert tools_tbl[app_backend]["version"] == rec_cfg["dotfiles_version"] == app_version, machine
            app_targets = [t for t in rec_cfg["upgrade_catalog"]["targets"] if t["backend_id"] == app_backend]
            assert [(t["id"], t["requested"], t["policy"]) for t in app_targets] == [
                ("dotfiles", app_version, "exact")
            ], machine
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
                    assert '[ "$(id -u)" -ne 0 ] || exit 0;' in spec["postinstall"], (machine, hook_tool, spec)
        else:
            assert machine == "container", f"unexpected missing mise config on {machine}"
        script_entries = [p for p, e in entries.items() if e["type"] == "script"]
        assert len(script_entries) <= 2, f"{machine}: unexpected script count {script_entries}"

    # Render every theme variant on the fullest machine and check modify_*.tmpl scripts.
    for theme in sorted(themes):
        print(f"Rendering theme={theme}", flush=True)
        override = json.dumps({"machine": "desktop", "theme": theme})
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

    # Read both overlay sources through init, not --override-data.
    environment.update(XDG_CONFIG_HOME=str(home / "config"), XDG_DATA_HOME=str(home / "data"))
    local = home / "config/dotfiles/local.toml"
    local.parent.mkdir(parents=True)
    local.write_text("""
[local]
extra_packages = ["curl", "tool.v2"]
exclude_packages = ["sqlite"]
extra_mise = ["herdr"]
exclude_mise = ["ripgrep"]
extra_downloads = ["kitty", "fira"]
exclude_downloads = ["kitty"]
agent_instructions = "Literal {{ .machine }}"
[local.pixi]
cacheDir = ""
detachedEnvironments = "/envs"
[local.apps]
editor = "demo"
[agents.overlays.local]
instructions = "Last"
[agents.overlays.local.privacy]
claude_profile_default = "remote-control"
[agents.overlays.local.pi]
enabledModels = ["local"]
[agents.overlays.local.pi.web_search]
summaryModel = "local"
[agents.overlays.local.pi.web_search.pdf]
enabled = false
[policy.overlays.local.secrets]
masked_dirs = [".extra-mask"]
""")

    def render(path):
        return subprocess.check_output(command + ["execute-template", "--file", str(ROOT / path)], env=environment)

    def settings(path):
        return json.loads(subprocess.check_output(["sh", "-c", render(path)], env=environment, input=b""))

    web_search = "private_dot_pi/private_agent/web-search.json.tmpl"
    defaults = json.loads(render(web_search))
    assert defaults["summaryModel"] == defaults["queryRewriteModel"] == "current"
    assert defaults["pdf"] == {"enabled": True, "provider": "unpdf"}
    assert defaults["searchRouting"]["providers"] == defaults["webSearch"]["allowedProviders"] == ["openai", "exa"]
    assert not any(defaults[key]["enabled"] for key in ("githubClone", "video", "youtube"))

    config.unlink()
    subprocess.run(command + ["init", "--promptString", "machine=minimal", "--promptDefaults"], env=environment, check=True)
    data = tomllib.loads(config.read_text())["data"]
    assert data["local"]["apps"] == {"editor": "demo"}
    assert render("private_dot_agents/AGENTS.md.tmpl") == base_agents + b"\nLast\n\nLiteral {{ .machine }}\n"
    rec = json.loads(render("private_dot_config/dotfiles/reconcile.json.tmpl"))
    selected = rec["selection"]
    assert "curl" in selected["packages"] and "sqlite" not in selected["packages"]
    assert "herdr" in selected["mise"] and "ripgrep" not in selected["mise"]
    assert selected["downloads"] == ["fira"]
    assert set(tomllib.loads(render("dot_pixi/manifests/pixi-global.toml.tmpl").decode())["envs"]) == set(selected["packages"])
    context = json.loads(render("private_dot_config/dotfiles/context.json.tmpl"))
    assert context["local"] == {k: v for k, v in data["local"].items() if k.startswith(("extra_", "exclude_"))}
    policy = json.loads(render("private_dot_config/dotfiles/policy.json.tmpl"))
    assert policy["secrets"]["masked_dirs"] == [*baseline["secrets"]["masked_dirs"], ".extra-mask"]
    assert settings("private_dot_claude/modify_private_settings.json.tmpl")["env"]["DISABLE_AUTOUPDATER"] == "1"

    private = home / "data/dotfiles-private/data"
    private.mkdir(parents=True)
    (private / "10-base.toml").write_text("""
machine = "ignored"
theme = "ignored"
[machines.minimal]
description = "First"
extra_mise = ["uv"]
[machines.minimal.pixi]
cacheDir = "/cache"
detachedEnvironments = "/old"
repodataDir = "/index"
[secrets]
ageRecipient = "age1demo"
ageIdentity = ".config/chezmoi/other.key"
[secrets.personal]
ageIdentity = ".config/custom/personal.key"
[agents.overlays.personal]
instructions = "Personal {{ .theme }}"
[agents.pi.web_search]
queryRewriteModel = "shared"
[agents.overlays.personal.pi]
enabledModels = ["personal"]
[agents.overlays.personal.pi.web_search]
summaryModel = "personal"
[agents.overlays.personal.pi.web_search.pdf]
provider = "custom"
[agents.overlays.personal.pi.web_search.custom]
enabled = true
""")
    (private / "20-extra.toml").write_text("""
[machines.minimal]
description = "Second"
claude_profile = "strict"
[agents.overlays.a]
instructions = "First"
[local.apps]
editor = "other"
[local.pixi]
cacheDir = "/other"
""")
    vpn = private / "vpns.toml"
    vpn.write_bytes(b"# Raw bytes matter\r\n[vpns.example]\r\nname = 'Demo'  \r\n")
    subprocess.run(command + ["init", "--promptDefaults"], env=environment, check=True)
    cfg = tomllib.loads(config.read_text())
    assert cfg["age"]["identity"] == str(home / ".config/chezmoi/other.key")
    assert cfg["data"]["machine"] == "minimal" and cfg["data"]["theme"] == "rose-pine"
    assert cfg["data"]["local"]["apps"] == {"editor": "demo"}
    assert "# Currently: Second" in config.read_text()
    merged = json.loads(subprocess.check_output(command + ["data"], env=environment))
    assert merged["machines"]["minimal"]["bundles"] == machines["minimal"]["bundles"]
    assert merged["machines"]["minimal"]["description"] == "Second"
    assert json.loads(render(web_search)) == {
        **defaults, "summaryModel": "local", "queryRewriteModel": "shared",
        "pdf": {"enabled": False, "provider": "custom"}, "custom": {"enabled": True},
    }
    assert settings("private_dot_claude/modify_private_settings.json.tmpl")["env"]["DISABLE_TELEMETRY"] == "1"
    assert settings("private_dot_pi/private_agent/modify_private_settings.json.tmpl")["enabledModels"] == ["local"]
    assert render("private_dot_agents/AGENTS.md.tmpl") == (
        base_agents + b"\nFirst\n\nPersonal {{ .theme }}\n\nLast\n\nLiteral {{ .machine }}\n"
    )
    rec = json.loads(render("private_dot_config/dotfiles/reconcile.json.tmpl"))
    assert rec["schema_version"] == 2 and rec["overlay_attached"]
    masked = json.loads(render("private_dot_config/dotfiles/policy.json.tmpl"))["secrets"]["masked_files"]
    assert masked.count(".config/chezmoi/other.key") == masked.count(".config/custom/personal.key") == 1
    assert rec["digests"]["vpns_config"] == hashlib.sha256(vpn.read_bytes()).hexdigest()
    vpn.rename(private / "offline")
    frozen = json.loads(render("private_dot_config/dotfiles/reconcile.json.tmpl"))
    assert frozen["digests"]["vpns_config"] == rec["digests"]["vpns_config"]
    assert "uv" in rec["selection"]["mise"] and "herdr" in rec["selection"]["mise"]
    assert rec["pixi"] == {"cacheDir": "", "detachedEnvironments": "/envs", "repodataDir": "/index"}
    policy = json.loads(render("private_dot_config/dotfiles/policy.json.tmpl"))
    assert policy["jail"]["machine_rw_dirs"] == ["/envs", "/index"]
    pixi = tomllib.loads(render("private_dot_config/pixi/config.toml.tmpl").decode())
    assert pixi["detached-environments"] == "/envs" and pixi["cache"]["repodata"].startswith("/index-")

    (private / "30-machine.toml").write_text('[machines.zz-sample]\nhostnamePattern = ".*"\nbundles = []\n')
    config.unlink()
    subprocess.run(command + ["init", "--promptDefaults"], env=environment, check=True)
    assert tomllib.loads(config.read_text())["data"]["machine"] == "zz-sample"

print(
    f"All {len(machines)} machine profiles, {len(themes)} themes, "
    f"and {len(modify_templates)} modify templates rendered and passed shell checks."
)
