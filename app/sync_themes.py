#!/usr/bin/env python3
"""Generate the offline theme pack files owned by this repository, not by consumers."""

import argparse
import hashlib
import json
import os
import re
import shutil
import subprocess
from pathlib import Path
from urllib.request import ProxyHandler, build_opener

try:
    import tomllib
except ModuleNotFoundError:
    import tomli as tomllib

ROOT = Path(__file__).resolve().parents[1]
PACKS = ROOT / "private_dot_config/dotfiles/themes/packs"
MANIFEST = ROOT / "app/themes-upstream.toml"
ASSETS = {
    "kitty": "kitty.conf", "btop": "btop.theme", "yazi": "yazi.toml",
    "lazygit": "lazygit.yml", "eza": "eza/theme.yml",
}
PARTIALS = {
    "starship.toml.tmpl": "starship-theme",
    "fzf.opts.tmpl": "fzf-theme-opts",
    "tmux.conf.tmpl": "tmux-theme-conf",
}


def load_themes():
    schemes, themes = {}, {}
    for path in sorted((ROOT / ".chezmoidata").glob("themes-*.toml")):
        data = tomllib.loads(path.read_text(encoding="utf-8"))
        schemes.update(data["schemes"])
        for slug, theme in data["themes"].items():
            if not re.fullmatch(r"[a-z0-9][a-z0-9-]*", slug) or slug in themes:
                raise ValueError(f"Invalid or duplicate theme slug: {slug}")
            if theme["appearance"] not in ("light", "dark"):
                raise ValueError(f"Invalid appearance for {slug}")
            themes[slug] = theme
    if not themes:
        raise ValueError("No themes found in .chezmoidata")
    return schemes, themes


def boilerplate(slug, theme, schemes):
    metadata = {
        "schema_version": 1, "slug": slug, "scheme": theme["scheme"], "appearance": theme["appearance"],
        "nvim": {"plugin": schemes[theme["scheme"]]["nvimName"], "scheme": theme["nvim"]},
    }
    yield "appearance", (theme["appearance"] + "\n").encode()
    yield "metadata.json", (json.dumps(metadata, indent=2, sort_keys=True) + "\n").encode()
    for filename, partial in PARTIALS.items():
        extra = ' "schemes" .schemes' if partial == "starship-theme" else ""
        template = '''{{- if hasKey .themes "%s" -}}
{{- includeTemplate "%s" (dict "slug" "%s" "theme" (index .themes "%s")%s) -}}
{{- end -}}
''' % (slug, partial, slug, slug, extra)
        yield filename, template.encode()


def load_manifest(themes, update):
    variants = tomllib.loads(MANIFEST.read_text(encoding="utf-8"))["variants"]
    if variants.keys() != themes.keys():
        raise ValueError(f"Manifest/theme mismatch: {sorted(variants.keys() ^ themes.keys())}")
    for slug, tools in variants.items():
        if tools.keys() != ASSETS.keys():
            raise ValueError(f"{slug}: expected upstream tools {sorted(ASSETS)}")
        for tool, ref in tools.items():
            if not (re.fullmatch(r"[\w.-]+/[\w.-]+", ref["repo"])
                    and re.fullmatch(r"[a-f0-9]{12,40}", ref["commit"])
                    and re.fullmatch(r"[\w.-]+(?:/[\w.-]+)*", ref["path"])
                    and ".." not in ref["path"].split("/")):
                raise ValueError(f"{slug}/{tool}: invalid repository, commit or path")
            if not update:
                for key in ("upstream_sha256", "output_sha256"):
                    if not re.fullmatch(r"[a-f0-9]{64}", ref[key]):
                        raise ValueError(f"{slug}/{tool}: invalid {key}")
    return variants


def render_manifest(variants):
    lines = ["# Pin commits here, then run mise run theme:sync -- --update-hashes and review the diff.",
             "# upstream_sha256 covers raw bytes; output_sha256 includes provenance, transforms and EOF normalization."]
    for slug, tools in variants.items():
        for tool, ref in tools.items():
            lines.extend(("", f"[variants.{slug}.{tool}]"))
            lines.extend(f"{key} = {json.dumps(value)}" for key, value in ref.items())
    return ("\n".join(lines) + "\n").encode()


def fetch(ref):
    repo, path, commit = ref["repo"], ref["path"], ref["commit"]
    if shutil.which("gh"):
        env = {k: v for k, v in os.environ.items() if not k.lower().endswith("_proxy")}
        try:
            return subprocess.check_output([
                "gh", "api", "--hostname", "github.com", "-H", "Accept: application/vnd.github.raw+json",
                f"repos/{repo}/contents/{path}?ref={commit}",
            ], env=env, stderr=subprocess.PIPE, timeout=30)
        except (OSError, subprocess.SubprocessError):
            pass  # Public repositories also work without an authenticated gh session.
    url = f"https://raw.githubusercontent.com/{repo}/{commit}/{path}"
    with build_opener(ProxyHandler({})).open(url, timeout=30) as response:
        return response.read()


def header(ref):
    return f"# Upstream: {ref['repo']}@{ref['commit']} ({ref['path']})\n".encode()


def transform(raw, ref, theme, tool):
    operation = ref.get("transform")
    if operation == "append_tab_bar_background" and tool == "kitty":
        if re.search(rb"(?m)^\s*tab_bar_background\s", raw):
            raise ValueError(f"{ref['path']}: upstream now sets tab_bar_background")
        if not raw.endswith(b"\n"):
            raw += b"\n"
        raw += f"tab_bar_background       {theme['fzf']['bg']}\n".encode()
    elif operation == "clear_yazi_syntect_theme" and tool == "yazi":
        raw, count = re.subn(rb'(?m)^syntect_theme = "~/\.config/yazi/Catppuccin-\w+\.tmTheme"$',
                             b'syntect_theme = ""', raw)
        if count != 1:
            raise ValueError(f"{ref['path']}: expected one Catppuccin syntect_theme path")
    elif operation is not None:
        raise ValueError(f"{ref['path']}: unsupported transform {operation!r}")
    return header(ref) + raw.rstrip(b"\n") + b"\n"


def verify_hash(data, ref, key, update):
    digest = hashlib.sha256(data).hexdigest()
    if update:
        ref[key] = digest
    elif digest != ref[key]:
        raise ValueError(f"{ref['repo']}/{ref['path']}: {key} mismatch (got {digest})")


def run(args):
    schemes, themes = load_themes()
    outputs = {PACKS / slug / name: data for slug, theme in themes.items()
               for name, data in boilerplate(slug, theme, schemes)}
    generated = len(outputs)
    variants = {} if args.boilerplate_only else load_manifest(themes, args.update_hashes)
    for slug, tools in variants.items():
        for tool, ref in tools.items():
            path = PACKS / slug / ASSETS[tool]
            if args.check:
                data = path.read_bytes()
                if not data.startswith(header(ref)):
                    raise ValueError(f"Incorrect provenance: {path.relative_to(ROOT)}")
            else:
                if args.from_dir:
                    name = "eza.yml" if tool == "eza" else ASSETS[tool]
                    raw = (args.from_dir / slug / name).read_bytes()
                else:
                    raw = fetch(ref)
                verify_hash(raw, ref, "upstream_sha256", args.update_hashes)
                data = transform(raw, ref, themes[slug], tool)
                outputs[path] = data
            verify_hash(data, ref, "output_sha256", args.update_hashes)

    # Validate the entire snapshot before changing any files, including the pins.
    if args.update_hashes:
        outputs[MANIFEST] = render_manifest(variants)
    for path, expected in outputs.items():
        if path.is_file() and path.read_bytes() == expected:
            continue
        if args.check:
            raise ValueError(f"Stale {path.relative_to(ROOT)}; run sync_themes.py --boilerplate-only")
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_bytes(expected)
        if path.read_bytes() != expected:
            raise OSError(f"Write verification failed: {path.relative_to(ROOT)}")
    action = "Verified" if args.check else "Generated"
    print(f"{action} {generated} boilerplate files and {len(variants) * len(ASSETS)} upstream assets.")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    mode = parser.add_mutually_exclusive_group(required=True)
    mode.add_argument("--check", action="store_true", help="verify checked-in files offline")
    mode.add_argument("--boilerplate-only", action="store_true", help="regenerate only local theme metadata and templates")
    mode.add_argument("--sync", action="store_true", help="regenerate packs from the pinned upstream sources")
    parser.add_argument("--from-dir", type=Path, help="read <slug>/<asset> from a local snapshot instead of GitHub")
    parser.add_argument("--update-hashes", action="store_true", help="replace manifest hashes after changing pinned commits")
    args = parser.parse_args()
    if not args.sync and (args.from_dir or args.update_hashes):
        parser.error("--from-dir and --update-hashes require --sync")
    try:
        run(args)
    except (OSError, KeyError, ValueError) as exc:
        parser.exit(1, f"theme sync: {exc}\n")


if __name__ == "__main__":
    main()
