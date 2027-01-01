#!/usr/bin/env python3
"""Render every profile and theme without downloads or installation, then check shell syntax."""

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
profiles = tomllib.loads((ROOT / ".chezmoidata/profiles.toml").read_text())["profiles"]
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
        command + ["init", "--promptString", "profile=container",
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

    baseline = effective_policy(ROOT)
    for section, fields in overlay["z"].items():
        for field, extra in fields.items():
            if field != "masked_dirs":
                assert merged[section][field] == list(dict.fromkeys(baseline[section][field] + extra))

    for prof in profiles:
        print(f"Rendering profile={prof}", flush=True)
        rendered = subprocess.check_output(
            command + ["--override-data", json.dumps({"profile": prof, "host": ""}),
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
        assert context["schema_version"] == 2 and context["profile"] == prof and context["host"] == ""
        assert len(context["generation"]) == 64 and isinstance(context["effective_pixi"], dict)
        assert context["profiles"] == profiles and context["hosts"] == {}
        assert context["themes"] == themes and "vpns" not in context and "wireguard" not in context
        fleet = json.loads(entries[".config/dotfiles/fleet.json"]["contents"])
        assert set(fleet) == {"schema_version", "generation", "host", "profile", "profiles", "hosts", "network", "vpns"}
        assert fleet["schema_version"] == 2 and fleet["generation"] == context["generation"]
        assert fleet["profile"] == prof and fleet["host"] == ""
        assert fleet["profiles"] == profiles and fleet["hosts"] == {} and not fleet["vpns"]
        assert context["source_dir"] == str(ROOT) and context["working_tree"]
        assert context["theme"] in themes and context["bundles"]
        assert set(context["secrets"]) == {"ageIdentity"}
        policy = json.loads(entries[".config/dotfiles/policy.json"]["contents"])
        policy["jail"].pop("machine_rw_dirs")
        assert policy == effective_policy(ROOT)
        assert {".secrets", ".config/rbw", ".local/share/dotfiles/vpn",
                ".local/share/dotfiles/wg", ".config/dotfiles/wireguard", ".local/share/dotfiles/alma",
                ".config/dotfiles/alma", ".local/state/dotfiles/overlay"} <= set(policy["secrets"]["masked_dirs"])
        assert ".config/chezmoi/key.txt" in policy["secrets"]["masked_files"]
        assert {23001, 23004} <= set(policy["jail"]["blocked_tcp_ports"])
        assert "/run/dbus" in policy["jail"]["hide_system_dirs"]
        rec_cfg = json.loads(entries[".config/dotfiles/reconcile.json"]["contents"])
        assert not rec_cfg["mesh"] and "easytier" not in rec_cfg["selection"]["downloads"]
        assert not rec_cfg["alma_always_on"] and "wg" not in rec_cfg and "wg_unit" not in rec_cfg["digests"]
        assert not entries.get(".config/dotfiles/mosh-pixi-hosts", {}).get("contents", "").strip()
        assert rec_cfg["digests"]["vpns_config"] == ""
        assert rec_cfg["schema_version"] == 3 and not rec_cfg["overlay_attached"]
        assert rec_cfg["trust"] == "public" and rec_cfg["kind"] == "profile"
        assert rec_cfg["target"] == prof and "sudo" not in rec_cfg
        assert rec_cfg["manage_system"] == (prof == "desktop")
        downloads = json.loads(entries[".config/dotfiles/downloads.json"]["contents"])
        assert all("tags" not in spec for spec in downloads["resources"].values())
        assert all("tags" not in spec for spec in rec_cfg["system_packages"].values())
        replacements = downloads["system_replacements"]
        assert replacements.keys().isdisjoint(downloads["resources"]), prof
        desktop = ".local/share/applications/zotero.desktop"
        legacy = ".local/share/applications/dotfiles-zotero.desktop"
        if prof == "desktop":
            assert {old: new["package"] for old, new in replacements.items()} == {
                "tex-gyre-pagella": "fonts-texgyre", "source-sans": "fonts-adobe-sourcesans3",
                "noto-color-emoji": "fonts-noto-color-emoji", "inter": "fonts-inter",
                "jetbrains-mono": "fonts-jetbrains-mono", "noto-sans-math": "fonts-noto-core",
                "zotero": "zotero",
            }, prof
            assert replacements["zotero"]["path"] == "/usr/bin/zotero"
            groups = rec_cfg["upgrade_catalog"]["groups"]
            assert groups["zotero"]["members"] == ["mise:zotero-mcp-server"]
            assert "plugins" not in groups and len(groups["fonts"]["members"]) == 9
            assert "fetch:allo" in groups["fonts"]["members"]
            assert len(downloads["resources"]) == len(groups["fetch"]["members"]) == 10
            assert not {"better-bibtex", "extra-meta", "arxiv-workflow"} & downloads["resources"].keys()
            assert set(rec_cfg["zotero_plugins"]) == {
                "better-bibtex@iris-advies.com", "extra-meta@dotfiles.local", "arxiv@allanchain.github.com",
            }
        else:
            assert not replacements and not rec_cfg["zotero_plugins"], prof
        assert desktop not in entries and legacy not in entries and ".local/libexec/dotfiles/zotero-launch" not in entries
        if ".config/mise/config.toml" in entries:
            mise_cfg = tomllib.loads(entries[".config/mise/config.toml"]["contents"])
            tools_tbl = mise_cfg.get("tools", {})
            assert ("gh" in rec_cfg["selection"]["mise"]) == (prof in {"server", "desktop"}), prof
            if "rust" in tools_tbl:
                rust = tools_tbl["rust"]
                assert isinstance(rust, dict) and {"rust-analyzer", "rust-src"} <= set(rust["components"]), prof
            assert tools_tbl[app_backend]["version"] == rec_cfg["dotfiles_version"] == app_version, prof
            app_targets = [t for t in rec_cfg["upgrade_catalog"]["targets"] if t["backend_id"] == app_backend]
            assert [(t["id"], t["requested"], t["policy"]) for t in app_targets] == [
                ("dotfiles", app_version, "exact")
            ], prof
            for hook_tool, mise_key in (
                ("dotfiles", app_backend),
                ("pnpm", "pnpm"),
                ("zotero-mcp-server", "pipx:zotero-mcp-server"),
                ("herdr", "github:herdrdev/herdr"),
            ):
                if mise_key in tools_tbl:
                    spec = tools_tbl[mise_key]
                    assert isinstance(spec, dict) and f"--tool {hook_tool}" in spec.get("postinstall", ""), (
                        prof,
                        hook_tool,
                        spec,
                    )
                    assert '[ "$(id -u)" -ne 0 ] || exit 0;' in spec["postinstall"], (prof, hook_tool, spec)
        else:
            assert prof == "container", f"unexpected missing mise config on {prof}"
        script_entries = [p for p, e in entries.items() if e["type"] == "script"]
        assert len(script_entries) <= 2, f"{prof}: unexpected script count {script_entries}"

    # Render every theme variant on the fullest profile and check modify_*.tmpl scripts.
    for theme in sorted(themes):
        print(f"Rendering theme={theme}", flush=True)
        override = json.dumps({"profile": "desktop", "host": "", "theme": theme})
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
agent_instructions = "Literal {{ .profile }}"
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
    subprocess.run(command + ["init", "--promptString", "profile=minimal", "--promptDefaults"], env=environment, check=True)
    data = tomllib.loads(config.read_text())["data"]
    assert data["local"]["apps"] == {"editor": "demo"}
    assert render("private_dot_agents/AGENTS.md.tmpl") == base_agents + b"\nLast\n\nLiteral {{ .profile }}\n"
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
host = "ignored"
profile = "ignored"
theme = "ignored"
[hosts.demo-box]
profile = "minimal"
description = "First"
extra_mise = ["uv"]
[hosts.demo-box.pixi]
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
[hosts.demo-box]
description = "Second"
claude_profile = "strict"
[agents.overlays.a]
instructions = "First"
[local.apps]
editor = "other"
[local.pixi]
cacheDir = "/other"
""")
    (private / "hosts.toml").write_text("""
[hosts.anchor]
profile = "minimal"
trust = "personal"
manageSystem = true
extra_bundles = ["mesh"]
[hosts.relay]
profile = "minimal"
trust = "public"
[hosts.demo-box]
herdrServer = false
""")
    vpn = private / "network.toml"
    vpn.write_text("""
[network.mesh]
name = "Example Mesh"
relays = ["relay"]
[network.mesh.proxies]
anchor = ["demo-box"]
[network.tunnels]
demo-box = ["relay"]
[vpns.example]
name = "Demo"
provider = "ivanti-nc"
portal = "https://vpn.example.edu"
campus_ssh_host = "demo-box"
campus_probe_endpoint = "192.0.2.1:22"
clients = ["demo-box"]
""")
    config.unlink()
    subprocess.run(command + ["init", "--promptString", "host=demo-box", "--promptDefaults"], env=environment, check=True)
    cfg = tomllib.loads(config.read_text())
    assert cfg["age"]["identity"] == str(home / ".config/chezmoi/other.key")
    assert cfg["data"]["host"] == "demo-box" and cfg["data"]["theme"] == "rose-pine"
    assert "profile" not in cfg["data"]
    assert cfg["data"]["local"]["apps"] == {"editor": "demo"}
    assert "# Currently: Second" in config.read_text()
    merged = json.loads(subprocess.check_output(command + ["data"], env=environment))
    assert merged["hosts"]["demo-box"]["profile"] == "minimal"
    assert merged["hosts"]["demo-box"]["description"] == "Second"
    assert merged["network"]["mesh"]["name"] == "Example Mesh"
    assert json.loads(render(web_search)) == {
        **defaults, "summaryModel": "local", "queryRewriteModel": "shared",
        "pdf": {"enabled": False, "provider": "custom"}, "custom": {"enabled": True},
    }
    assert settings("private_dot_claude/modify_private_settings.json.tmpl")["env"]["DISABLE_TELEMETRY"] == "1"
    assert settings("private_dot_pi/private_agent/modify_private_settings.json.tmpl")["enabledModels"] == ["local"]
    assert render("private_dot_agents/AGENTS.md.tmpl") == (
        base_agents + b"\nFirst\n\nPersonal {{ .theme }}\n\nLast\n\nLiteral {{ .profile }}\n"
    )
    rec = json.loads(render("private_dot_config/dotfiles/reconcile.json.tmpl"))
    assert rec["schema_version"] == 3 and rec["overlay_attached"]
    assert rec["target"] == "demo-box" and rec["kind"] == "host" and rec["profile"] == "minimal"
    assert rec["bundles"] == profiles["minimal"]["bundles"]
    masked = json.loads(render("private_dot_config/dotfiles/policy.json.tmpl"))["secrets"]["masked_files"]
    assert masked.count(".config/chezmoi/other.key") == masked.count(".config/custom/personal.key") == 1
    context = json.loads(render("private_dot_config/dotfiles/context.json.tmpl"))
    assert context["hosts"]["demo-box"]["herdrServer"] is False
    assert not {"network", "vpns", "wireguard"}.intersection(context)
    assert "wg" not in context["hosts"]["demo-box"] and "wg" not in rec
    assert rec["vpns"] == ["example"] and rec["tunnels"] == ["relay"]
    canonical = json.dumps(merged["vpns"], sort_keys=True, separators=(",", ":")).encode()
    assert rec["digests"]["vpns_config"] == "json:" + hashlib.sha256(canonical).hexdigest()
    for key in ("networkTier", "networkOrder", "vpns", "tunnels", "herdrMachines"):
        bad = private / "legacy.toml"
        bad.write_text(f"hosts.relay.{key} = []")
        result = subprocess.run(command + ["init", "--promptDefaults"], env=environment, capture_output=True, text=True)
        assert result.returncode and "data/network.toml" in result.stderr, result
        bad.unlink()
    for file, entry, error in (
        ("legacy.toml", "hosts.relay.wg = false", "wg is retired in Phase 3B"),
        ("legacy.toml", "[wireguard]", "[wireguard] is retired in Phase 3B"),
        ("vpns.toml", "", "private overlay data/vpns.toml is retired"),
        ("zz-bad.toml", 'network.order = ["192.0.2.1"]', "network.order"),
        ("zz-bad.toml", 'network.order = ["relay", "relay"]', "network.order: duplicate host ID"),
        ("zz-bad.toml", 'network.mesh.name = ""', "network.mesh.name"),
        ("zz-bad.toml", 'network.mesh.name = "  "', "network.mesh.name"),
        ("zz-bad.toml", "network.mesh.name = 42", "network.mesh.name"),
        ("zz-bad.toml", 'network.mesh.relays = ["relay", "relay"]', "network.mesh.relays: duplicate host ID"),
        ("zz-bad.toml", 'network.mesh.proxies.anchor = ["relay", "relay"]', "network.mesh.proxies.anchor: duplicate host ID"),
        ("zz-bad.toml", 'network.tunnels.anchor = ["relay", "relay"]', "network.tunnels.anchor: duplicate host ID"),
        ("zz-bad.toml", 'network.herdr.required.anchor = ["relay", "relay"]', "network.herdr.required.anchor: duplicate host ID"),
        ("zz-bad.toml", 'vpns.example.clients = ["anchor", "anchor"]', "vpns.example.clients: duplicate host ID"),
        ("zz-bad.toml", 'network.herdr.required.anchor = ["relay:22"]', "network.herdr.required"),
        ("zz-bad.toml", 'network.tunnels.anchor = "relay"', "network.tunnels"),
        ("zz-bad.toml", 'network.mesh.proxies.relay = ["demo-box"]', "anchor must select mesh"),
        ("zz-bad.toml", 'network.mesh.proxies.anchor = ["anchor"]', "must not select mesh"),
        ("zz-bad.toml", 'network.mesh.relays = ["anchor"]', "public trust"),
        ("zz-bad.toml", 'network.mesh.relays = ["unknown"]', "symbolic host ID"),
        ("zz-bad.toml", 'vpns.bad.name = "missing"', "vpns.bad"),
    ):
        bad = private / file
        bad.write_text(entry)
        result = subprocess.run(command + ["init", "--promptDefaults"], env=environment, capture_output=True, text=True)
        assert result.returncode and error in result.stderr, result
        bad.unlink()
    vpn.rename(private / "offline")
    environment["DOTFILES_OVERLAY_OFFLINE"] = "1"
    frozen = json.loads(render("private_dot_config/dotfiles/reconcile.json.tmpl"))
    del environment["DOTFILES_OVERLAY_OFFLINE"]
    assert frozen["vpns"] == rec["vpns"] and frozen["tunnels"] == rec["tunnels"]
    assert frozen["digests"]["vpns_config"] == rec["digests"]["vpns_config"]
    assert "uv" in rec["selection"]["mise"] and "herdr" in rec["selection"]["mise"]
    assert rec["pixi"] == {"cacheDir": "", "detachedEnvironments": "/envs", "repodataDir": "/index"}
    policy = json.loads(render("private_dot_config/dotfiles/policy.json.tmpl"))
    # Strictly monotonic: host-declared repodataDir stays in machine_rw_dirs, while local.pixi
    # overrides (/envs) cannot grant automatic writable sandbox mounts.
    assert policy["jail"]["machine_rw_dirs"] == ["/index"], policy["jail"]["machine_rw_dirs"]
    pixi = tomllib.loads(render("private_dot_config/pixi/config.toml.tmpl").decode())
    assert pixi["detached-environments"] == "/envs" and pixi["cache"]["repodata"].startswith("/index-")

    (private / "30-host.toml").write_text('[hosts.zz-sample]\nhostnamePattern = ".*"\nbundles = []\n')
    config.unlink()
    subprocess.run(command + ["init", "--promptDefaults"], env=environment, check=True)
    assert tomllib.loads(config.read_text())["data"]["host"] == "zz-sample"

    # P1-2: Re-prompting switches targets on an existing config cleanly (both host -> profile and profile -> profile).
    subprocess.run(
        command + ["init", "--prompt", "--promptString", "host=", "--promptString", "profile=desktop", "--promptDefaults"],
        env=environment, check=True,
    )
    switched = tomllib.loads(config.read_text())["data"]
    assert switched["host"] == "" and switched["profile"] == "desktop", switched

    # P0-1 / P1-1: Legacy M6 config (`machine = "desktop"`) fails closed on `--promptDefaults`
    # instead of silently downgrading to `minimal`, while explicit `--promptString` migrates cleanly.
    (private / "30-host.toml").unlink()
    config.write_text('[data]\nmachine = "desktop"\ntheme = "rose-pine"\n')
    migr_fail = subprocess.run(command + ["init", "--promptDefaults"], env=environment, capture_output=True, text=True)
    assert migr_fail.returncode != 0 and "legacy M6 config" in migr_fail.stderr, migr_fail.stderr
    subprocess.run(
        command + ["init", "--promptString", "host=demo-box", "--promptDefaults"],
        env=environment, check=True,
    )
    assert tomllib.loads(config.read_text())["data"]["host"] == "demo-box"

    # P1-6 + R2-P1: local.toml cannot expand sandbox read/write access directly OR via local.pixi.
    saved_local = local.read_text()
    for bad_local in (
        '[policy.overlays.local.jail]\nhome_ro_dirs = [".config/dotfiles"]\n',
        '[policy.overlays.local.jail]\ncommon_rw_dirs = ["Documents"]\n',
    ):
        local.write_text(bad_local)
        bad_res = subprocess.run(command + ["init", "--promptDefaults"], env=environment, capture_output=True, text=True)
        assert bad_res.returncode != 0 and "monotonic tightening" in bad_res.stderr, (bad_local, bad_res.stderr)
    local.write_text(f'[local.pixi]\ncacheDir = "{home}/.config/systemd/user"\n')
    subprocess.run(command + ["init", "--promptDefaults"], env=environment, check=True)
    pol_after_pixi = json.loads(render("private_dot_config/dotfiles/policy.json.tmpl"))
    assert f"{home}/.config/systemd/user" not in pol_after_pixi["jail"]["machine_rw_dirs"], pol_after_pixi["jail"]
    local.write_text(saved_local)
    subprocess.run(command + ["init", "--promptDefaults"], env=environment, check=True)

    # R2-P1: Existing M7 host must NOT silently downgrade to public `minimal` when private
    # host inventory disappears; explicit `--promptString host= --promptString profile=<name>` is required.
    saved_toml_files = {p.name: p.read_bytes() for p in private.glob("*.toml")}
    for p in private.glob("*.toml"):
        p.unlink()
    missing_inv = subprocess.run(command + ["init", "--promptDefaults"], env=environment, capture_output=True, text=True)
    assert missing_inv.returncode != 0 and "cannot be resolved" in missing_inv.stderr, missing_inv.stderr
    assert tomllib.loads(config.read_text())["data"]["host"] == "demo-box"
    cleared_no_prof = subprocess.run(
        command + ["init", "--prompt", "--promptString", "host=", "--promptDefaults"],
        env=environment, capture_output=True, text=True,
    )
    assert cleared_no_prof.returncode != 0 and "explicit public profile" in cleared_no_prof.stderr, cleared_no_prof.stderr
    subprocess.run(
        command + ["init", "--prompt", "--promptString", "host=", "--promptString", "profile=desktop", "--promptDefaults"],
        env=environment, check=True,
    )
    assert tomllib.loads(config.read_text())["data"]["profile"] == "desktop"
    for name, raw in saved_toml_files.items():
        (private / name).write_bytes(raw)
    subprocess.run(command + ["init", "--prompt", "--promptString", "host=demo-box", "--promptDefaults"], env=environment, check=True)

    # P0-3 / P2-2 / P2-5: Non-boolean manageSystem or host-only fields on profiles fail closed (direct & inherited).
    for bad_override in (
        {"profile": "bad", "host": "", "profiles": {"bad": {"bundles": ["core"], "manageSystem": "false"}}},
        {"host": "box", "profile": "", "profiles": {"bad": {"bundles": ["core"], "manageSystem": "false"}}, "hosts": {"box": {"profile": "bad", "trust": "personal", "extra_bundles": ["alma"]}}},
        {"profile": "bad", "host": "", "profiles": {"bad": {"bundles": ["core"], "vpns": ["priv"]}}},
        {"host": "box", "profile": "", "profiles": {"bad": {"description": "no bundles"}}, "hosts": {"box": {"profile": "bad"}}},
    ):
        bad_tpl = subprocess.run(
            command + ["--override-data", json.dumps(bad_override), "execute-template", "{{ includeTemplate \"effective-host\" . }}"],
            env=environment, capture_output=True, text=True,
        )
        assert bad_tpl.returncode != 0, (bad_override, bad_tpl.stdout)

    mesh_spec = {"profile": "minimal", "extra_bundles": ["mesh"], "trust": "personal", "manageSystem": True}
    mesh_override = {"host": "box", "profile": "", "hosts": {"box": mesh_spec}}
    mesh_rec = json.loads(subprocess.check_output(
        command + ["--override-data", json.dumps(mesh_override), "execute-template", "-f",
                   str(ROOT / "private_dot_config/dotfiles/reconcile.json.tmpl")],
        env=environment, text=True,
    ))
    assert mesh_rec["mesh"] and "easytier" in mesh_rec["selection"]["downloads"]
    assert mesh_rec["upgrade_catalog"]["groups"]["mesh"]["members"] == ["fetch:easytier"]
    assert mesh_rec["digests"]["system_tree"]
    relay = {"profile": "minimal", "trust": "shared", "manageSystem": False, "extra_bundles": ["mesh-relay"]}
    relay_override = {"validate": True, "host": "relay-b", "profile": "", "hosts": {"relay-b": relay},
                      "network": {"mesh": {"relays": ["relay-b"]}}}
    relay_cmd = command + ["--override-data", json.dumps(relay_override)]
    rec = json.loads(subprocess.check_output(
        relay_cmd + ["execute-template", "-f", str(ROOT / "private_dot_config/dotfiles/reconcile.json.tmpl")],
        env=environment, text=True,
    ))
    assert not rec["manage_system"] and not rec["mesh"] and "mesh_relay" not in rec
    assert "mesh-relay" in rec["bundles"] and "easytier" in rec["selection"]["downloads"]
    assert rec["digests"]["mesh_relay_unit"] and not rec["digests"]["system_tree"]
    managed = subprocess.check_output(relay_cmd + ["managed"], env=environment, text=True).splitlines()
    assert ".config/systemd/user/dotfiles-mesh-relay.service" in managed
    subprocess.run(relay_cmd + ["execute-template", '{{ includeTemplate "effective-network" . }}'],
                   env=environment, capture_output=True, check=True)
    bad_relay = {**relay_override, "hosts": {"relay-b": {**relay, "extra_bundles": []}}}
    invalid = subprocess.run(command + ["--override-data", json.dumps(bad_relay), "execute-template",
                                        '{{ includeTemplate "effective-network" . }}'],
                             env=environment, text=True, capture_output=True)
    assert invalid.returncode and "public trust" in invalid.stderr, invalid
    collision = {"host": "mesh", "profile": "", "hosts": {"mesh": {"bundles": [], "manageSystem": True}}}
    no_mesh = json.loads(subprocess.check_output(
        command + ["--override-data", json.dumps(collision), "execute-template", "-f",
                   str(ROOT / "private_dot_config/dotfiles/reconcile.json.tmpl")],
        env=environment, text=True,
    ))
    assert not no_mesh["mesh"] and not no_mesh["digests"]["system_tree"]
    for override in (
        {"profile": "bad", "host": "", "profiles": {"bad": {"bundles": ["mesh"]}}},
        {**mesh_override, "profiles": {"minimal": {"bundles": ["mesh"]}}},
        {"profile": "bad", "host": "", "profiles": {"bad": {"bundles": ["mesh-relay"]}}},
        {**mesh_override, "profiles": {"minimal": {"bundles": ["mesh-relay"]}}},
        {**mesh_override, "hosts": {"box": {**mesh_spec, "extra_bundles": ["mesh", "mesh-relay"]}}},
        {**relay_override, "local": {"exclude_downloads": ["easytier"]}},
        {**relay_override, "hosts": {"relay-b": {**relay, "exclude_downloads": ["easytier"]}}},
        {**mesh_override, "local": {"exclude_downloads": ["easytier"]}},
        *({**mesh_override, "hosts": {"box": {**mesh_spec, **patch}}} for patch in (
            {"trust": "shared"}, {"manageSystem": False}, {"mesh": False}, {"exclude_downloads": ["easytier"]},
        )),
    ):
        invalid = subprocess.run(
            command + ["--override-data", json.dumps(override), "execute-template", '{{ includeTemplate "software-selection" . }}'],
            env=environment, capture_output=True, text=True,
        )
        assert invalid.returncode != 0 and "mesh" in invalid.stderr, (override, invalid)

    # P2-6: hardware_providers preserves bundle declaration order (not alphabetical sort).
    hw_override = {
        "host": "hw-box", "profile": "",
        "hosts": {"hw-box": {"bundles": ["core", "custom-hw"]}},
        "bundles": {"custom-hw": {"hardware_providers": ["keymap", "dgpu", "battery"]}},
    }
    hw_sel = json.loads(subprocess.check_output(
        command + ["--override-data", json.dumps(hw_override), "execute-template", "{{ includeTemplate \"software-selection\" . }}"],
        env=environment, text=True,
    ))
    assert hw_sel["hardware_providers"] == ["keymap", "dgpu", "battery"], hw_sel["hardware_providers"]

    # R3-P1: Profiles omitting optional `manageSystem` and profiles with `&` (`R&D`) render cleanly
    # with identical context.json and fleet.json generations.
    rd_override = {
        "host": "", "profile": "R&D", "theme": "rose-pine",
        "profiles": {"R&D": {"description": "Research & Dev", "bundles": ["core"]}},
        "hosts": {},
    }
    rd_ctx = json.loads(subprocess.check_output(
        command + ["--override-data", json.dumps(rd_override), "execute-template", "-f", str(ROOT / "private_dot_config/dotfiles/context.json.tmpl")],
        env=environment, text=True,
    ))
    rd_fleet = json.loads(subprocess.check_output(
        command + ["--override-data", json.dumps(rd_override), "execute-template", "-f", str(ROOT / "private_dot_config/dotfiles/private_fleet.json.tmpl")],
        env=environment, text=True,
    ))
    assert len(rd_ctx["generation"]) == 64 and rd_ctx["generation"] == rd_fleet["generation"], (rd_ctx, rd_fleet)

print(
    f"All {len(profiles)} public profiles, {len(themes)} themes, "
    f"and {len(modify_templates)} modify templates rendered and passed shell checks."
)
