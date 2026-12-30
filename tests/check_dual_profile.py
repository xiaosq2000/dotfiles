"""Test one build on the full public source, a thin sample and a two-tier private overlay."""

from __future__ import annotations

import hashlib
import json
import os
import platform
import shlex
import shutil
import stat
import subprocess
import sys
import tempfile
from pathlib import Path

from app_binary import find_app
from check_repo_invariants import PERSONAL_NAME_RE
from check_release import VERSION, package_release
from chezmoi_fixture import copy_source

if sys.version_info >= (3, 11):
    import tomllib
else:
    import tomli as tomllib

ROOT = Path(__file__).resolve().parents[1]
CLEAN_FIXTURE_DIR = ROOT / "tests/fixtures/clean_sample"

# Explicit allowlist of non-personal source files assembled into the clean sample.
CLEAN_SOURCE_FILES = (
    ".chezmoi.toml.tmpl",
    ".chezmoiignore",
    ".chezmoiscripts/run_onchange_before_00-masked-dirs.sh.tmpl",
    ".chezmoiscripts/run_onchange_after_10-reconcile.sh.tmpl",
    ".chezmoitemplates/effective-host", ".chezmoitemplates/effective-network",
    ".chezmoitemplates/effective-pixi",
    ".chezmoitemplates/software-selection",
    ".chezmoitemplates/theme-targets",
    "dot_bashrc",
    "dot_zshenv",
    "modify_dot_profile",
    "dot_pixi/manifests/pixi-global.toml.tmpl",
    "private_dot_config/dotfiles/context.json.tmpl",
    "private_dot_config/dotfiles/private_fleet.json.tmpl",
    "private_dot_config/dotfiles/downloads.json.tmpl",
    "private_dot_config/dotfiles/env.sh",
    "private_dot_config/dotfiles/policy.json.tmpl",
    "private_dot_config/dotfiles/reconcile.json.tmpl",
    ".chezmoitemplates/starship-theme",
    ".chezmoitemplates/fzf-theme-opts",
    ".chezmoitemplates/tmux-theme-conf",
    "private_dot_config/dotfiles/themes/catalog.json.tmpl",
    *(
        str(path.relative_to(ROOT))
        for path in sorted((ROOT / "private_dot_config/dotfiles/themes/packs").glob("rose-pine*/**/*"))
        if path.is_file()
    ),
    "private_dot_config/git/config",
    "private_dot_config/git/ignore",
    "private_dot_config/mise/config.toml.tmpl",
    "private_dot_config/pixi/config.toml.tmpl",
    "private_dot_config/starship/base.toml",
)

# Shared non-personal starter metadata reused from .chezmoidata/.
CLEAN_SHARED_DATA = (
    "themes-rose-pine.toml",
    "vocabulary.toml",
    "collections.toml",
)


def _write_exec(path: Path, content: str) -> None:
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(content, encoding="utf-8")
    path.chmod(path.stat().st_mode | stat.S_IXUSR | stat.S_IXGRP | stat.S_IXOTH)


def _run(argv: list[str], *, env: dict[str, str], cwd: Path) -> subprocess.CompletedProcess[str]:
    return subprocess.run(
        argv,
        cwd=cwd,
        env=env,
        stdin=subprocess.DEVNULL,
        check=True,
        capture_output=True,
        text=True,
    )


def _git_init_repo(repo_dir: Path, env: dict[str, str]) -> None:
    git_env = {
        **env,
        "GIT_AUTHOR_NAME": "Dual Profile Test",
        "GIT_AUTHOR_EMAIL": "dual-profile@example.com",
        "GIT_COMMITTER_NAME": "Dual Profile Test",
        "GIT_COMMITTER_EMAIL": "dual-profile@example.com",
    }
    _run(["git", "init", "-b", "main", str(repo_dir)], env=git_env, cwd=repo_dir.parent)
    _run(["git", "-C", str(repo_dir), "add", "-A"], env=git_env, cwd=repo_dir)
    _run(["git", "-C", str(repo_dir), "commit", "-m", "init fixture"], env=git_env, cwd=repo_dir)


def _assemble_clean_source(dest: Path) -> None:
    dest.mkdir(parents=True, exist_ok=True)
    for rel in CLEAN_SOURCE_FILES:
        src = ROOT / rel
        target = dest / rel
        target.parent.mkdir(parents=True, exist_ok=True)
        shutil.copy2(src, target, follow_symlinks=False)

    data_dir = dest / ".chezmoidata"
    data_dir.mkdir(parents=True, exist_ok=True)
    for fixture_toml in sorted(CLEAN_FIXTURE_DIR.glob("*.toml")):
        shutil.copy2(fixture_toml, data_dir / fixture_toml.name)
    # Release commits change Cargo.toml, not the checked-in example pin.
    catalog = data_dir / "mise.toml"
    text = catalog.read_text()
    pin = tomllib.loads(text)["mise"]["dotfiles"]["version"]
    catalog.write_text(text.replace(f'version = "{pin}"', f'version = "{VERSION}"', 1))
    assert tomllib.loads(catalog.read_text())["mise"]["dotfiles"]["version"] == VERSION
    for shared_name in CLEAN_SHARED_DATA:
        shutil.copy2(ROOT / ".chezmoidata" / shared_name, data_dir / shared_name)

    # Unreachable external proves --no-externals genuinely prevents network access.
    (dest / ".chezmoiexternal.toml").write_text(
        '[".config/unreachable-external"]\n'
        'type = "file"\n'
        'url = "http://127.0.0.1:1/unreachable"\n',
        encoding="utf-8",
    )

    # Verify excluded personal and repo-dev paths are completely absent.
    for excluded in (
        "app",
        "tests",
        ".github",
        "system",
        ".pre-commit-config.yaml",
        "private_dot_ssh",
        "private_dot_agents",
        "private_dot_config/systemd",
        "private_dot_config/dotfiles/private_wireguard",
        "dot_local/libexec/dotfiles",
        ".chezmoidata/secrets.toml",
        ".chezmoidata/network.toml",
        ".chezmoidata/system.toml",
        ".chezmoidata/agents.toml",
        ".chezmoidata/downloads.toml",
    ):
        assert not (dest / excluded).exists(), f"excluded path leaked into clean sample: {excluded}"
    assert not list(dest.rglob("*.age")), "encrypted .age files must not exist in clean sample"


def _setup_isolated_env(
    root: Path,
    source: Path,
    home: Path,
    archive: Path,
    real_chezmoi: str,
) -> tuple[dict[str, str], list[str], Path, Path, Path]:
    shim_dir = root / "shims"
    shim_dir.mkdir(parents=True, exist_ok=True)
    tmux_tmp = root / "tmux-tmp"
    tmux_tmp.mkdir(parents=True, exist_ok=True)

    tool_log = root / "tool-invocations.jsonl"
    sudo_log = root / "sudo-invocations.log"
    host_svc_log = root / "host-service-invocations.jsonl"
    pnpm_state = root / "pnpm-state.json"
    mise_payload = root / "mise-payload.py"
    cfg_path = home / ".config/chezmoi/chezmoi.toml"
    state_db = home / "chezmoistate.boltdb"
    py = sys.executable

    chezmoi_base = [
        real_chezmoi,
        "--source",
        str(source),
        "--destination",
        str(home),
        "--config",
        str(cfg_path),
        "--persistent-state",
        str(state_db),
        "--no-tty",
    ]
    _write_exec(
        shim_dir / "chezmoi",
        f"#!/bin/sh\nexec {shlex.join(chezmoi_base)} \"$@\"\n",
    )

    _write_exec(
        shim_dir / "sudo",
        "#!/bin/sh\n"
        f"printf '%s\\n' \"$*\" >> {shlex.quote(str(sudo_log))}\n"
        "echo 'unexpected sudo invocation in isolated rootless/no-sudo test' >&2\n"
        "exit 99\n",
    )

    _write_exec(
        shim_dir / "systemctl",
        "#!/bin/sh\n"
        "echo 'Failed to connect to bus: No medium found' >&2\n"
        "exit 1\n",
    )

    # Intercept host user-service / credential binaries so /usr/bin copies are never called.
    _write_exec(
        shim_dir / "tmux",
        f"#!{py}\n"
        "import json, sys\n"
        "from pathlib import Path\n"
        f"Path({str(host_svc_log)!r}).open('a', encoding='utf-8').write(json.dumps({{'tool': 'tmux', 'args': sys.argv[1:]}}) + '\\n')\n"
        "raise SystemExit(1)\n",
    )
    _write_exec(
        shim_dir / "rbw",
        f"#!{py}\n"
        "import json, sys\n"
        "from pathlib import Path\n"
        f"Path({str(tool_log)!r}).open('a', encoding='utf-8').write(json.dumps({{'tool': 'rbw', 'args': sys.argv[1:]}}) + '\\n')\n"
        "raise SystemExit(1)\n",
    )
    _write_exec(
        shim_dir / "gh",
        f"#!{py}\n"
        "import json, sys\n"
        "from pathlib import Path\n"
        f"Path({str(tool_log)!r}).open('a', encoding='utf-8').write(json.dumps({{'tool': 'gh', 'args': sys.argv[1:]}}) + '\\n')\n"
        "raise SystemExit(1)\n",
    )
    _write_exec(
        shim_dir / "herdr",
        f"#!{py}\n"
        f"import json, os, sys, {tomllib.__name__} as tomllib\n"
        "from pathlib import Path\n"
        f"LOG = Path({str(tool_log)!r})\n"
        f"SVC_LOG = Path({str(host_svc_log)!r})\n"
        "args = sys.argv[1:]\n"
        "LOG.open('a', encoding='utf-8').write(json.dumps({'tool': 'herdr', 'args': args}) + '\\n')\n"
        "if args[:1] == ['server']:\n"
        "    SVC_LOG.open('a', encoding='utf-8').write(json.dumps({'tool': 'herdr', 'args': args}) + '\\n')\n"
        "    raise SystemExit(1)\n"
        "if args[:2] == ['plugin', 'link'] and len(args) >= 3:\n"
        "    pdir = Path(args[2])\n"
        "    mf = pdir / 'herdr-plugin.toml'\n"
        "    data = tomllib.loads(mf.read_text(encoding='utf-8')) if mf.is_file() else {}\n"
        "    xdg_cfg = Path(os.environ.get('XDG_CONFIG_HOME') or (Path(os.environ['HOME']) / '.config'))\n"
        "    reg = xdg_cfg / 'herdr/plugins.json'\n"
        "    reg.parent.mkdir(parents=True, exist_ok=True)\n"
        "    entry = {\n"
        "        'plugin_id': data.get('id', ''),\n"
        "        'plugin_root': str(pdir),\n"
        "        'manifest_path': str(mf),\n"
        "        'version': data.get('version', ''),\n"
        "        'enabled': True,\n"
        "        'actions': data.get('actions', []),\n"
        "        'panes': data.get('panes', []),\n"
        "    }\n"
        "    reg.write_text(json.dumps([entry]), encoding='utf-8')\n"
        "    raise SystemExit(0)\n"
        "raise SystemExit(0)\n",
    )
    _write_exec(
        shim_dir / "pnpm",
        f"#!{py}\n"
        "import json, os, sys\n"
        "from pathlib import Path\n"
        f"LOG = Path({str(tool_log)!r})\n"
        f"STATE = Path({str(pnpm_state)!r})\n"
        "args = sys.argv[1:]\n"
        "LOG.open('a', encoding='utf-8').write(json.dumps({'tool': 'pnpm', 'args': args}) + '\\n')\n"
        "st = json.loads(STATE.read_text(encoding='utf-8')) if STATE.is_file() else {}\n"
        "home = Path(os.environ['HOME'])\n"
        "xdg_data = Path(os.environ.get('XDG_DATA_HOME') or (home / '.local/share'))\n"
        "if args[:3] == ['config', 'get', 'global-bin-dir']:\n"
        "    print(st.get('global-bin-dir', ''))\n"
        "    raise SystemExit(0)\n"
        "if args[:3] == ['config', 'set', 'global-bin-dir'] and len(args) >= 4:\n"
        "    st['global-bin-dir'] = args[3]\n"
        "    STATE.write_text(json.dumps(st), encoding='utf-8')\n"
        "    raise SystemExit(0)\n"
        "if args[:2] == ['root', '--global']:\n"
        "    root_dir = xdg_data / 'pnpm/global/5'\n"
        "    root_dir.mkdir(parents=True, exist_ok=True)\n"
        "    print(root_dir)\n"
        "    raise SystemExit(0)\n"
        "raise SystemExit(0)\n",
    )
    _write_exec(
        shim_dir / "pre-commit",
        f"#!{py}\n"
        "import json, os, stat, sys\n"
        "from pathlib import Path\n"
        f"LOG = Path({str(tool_log)!r})\n"
        "args = sys.argv[1:]\n"
        "LOG.open('a', encoding='utf-8').write(json.dumps({'tool': 'pre-commit', 'args': args}) + '\\n')\n"
        "if args[:1] == ['install']:\n"
        "    hook = Path(os.getcwd()) / '.git/hooks/pre-commit'\n"
        "    hook.parent.mkdir(parents=True, exist_ok=True)\n"
        "    hook.write_text('#!/bin/sh\\nexit 0\\n', encoding='utf-8')\n"
        "    hook.chmod(hook.stat().st_mode | stat.S_IXUSR)\n"
        "raise SystemExit(0)\n",
    )
    _write_exec(
        shim_dir / "sheldon",
        f"#!{py}\n"
        "import json, os, sys\n"
        "from pathlib import Path\n"
        f"LOG = Path({str(tool_log)!r})\n"
        "args = sys.argv[1:]\n"
        "LOG.open('a', encoding='utf-8').write(json.dumps({'tool': 'sheldon', 'args': args}) + '\\n')\n"
        "if 'lock' in args:\n"
        "    xdg_data = Path(os.environ.get('XDG_DATA_HOME') or (Path(os.environ['HOME']) / '.local/share'))\n"
        "    lock = xdg_data / 'sheldon/plugins.lock'\n"
        "    lock.parent.mkdir(parents=True, exist_ok=True)\n"
        "    lock.write_text('plugins = []\\n', encoding='utf-8')\n"
        "raise SystemExit(0)\n",
    )

    # `mise` is NOT preinstalled on PATH: `pixi global sync` bootstraps it into
    # ~/.pixi/bin/mise only when `[envs.mise]` is declared in pixi-global.toml.
    _write_exec(
        mise_payload,
        f"#!{py}\n"
        f"import json, os, stat, sys, tarfile, {tomllib.__name__} as tomllib\n"
        "from pathlib import Path\n"
        f"LOG = Path({str(tool_log)!r})\n"
        f"ARCHIVE = Path({str(archive)!r})\n"
        f"VERSION = {VERSION!r}\n"
        f"SHIM_DIR = Path({str(shim_dir)!r})\n"
        "DELEGATE_TOOLS = {'sheldon', 'herdr', 'pnpm', 'pre-commit', 'rbw', 'gh'}\n"
        "args = sys.argv[1:]\n"
        "with LOG.open('a', encoding='utf-8') as fh:\n"
        "    fh.write(json.dumps({'tool': 'mise', 'args': args}) + '\\n')\n"
        "home = Path(os.environ['HOME'])\n"
        "xdg_cfg = Path(os.environ.get('XDG_CONFIG_HOME') or (home / '.config'))\n"
        "shims = home / '.local/share/mise/shims'\n"
        "rec_path = xdg_cfg / 'dotfiles/reconcile.json'\n"
        "rec = json.loads(rec_path.read_text(encoding='utf-8')) if rec_path.is_file() else {}\n"
        "mise_cfg_path = xdg_cfg / 'mise/config.toml'\n"
        "mise_cfg = tomllib.loads(mise_cfg_path.read_text(encoding='utf-8')) if mise_cfg_path.is_file() else {}\n"
        "if args and args[0] == 'install':\n"
        "    shims.mkdir(parents=True, exist_ok=True)\n"
        "    mise_bins = rec.get('mise_bins') or {}\n"
        "    for tid in (rec.get('selection') or {}).get('mise') or []:\n"
        "        bname = str(mise_bins.get(tid) or tid)\n"
        "        p = shims / bname\n"
        "        if bname == 'dotfiles':\n"
        "            assert mise_cfg['tools']['github:xiaosq2000/dotfiles']['version'] == VERSION\n"
        "            prefix = shims.parent / 'installs/github-xiaosq2000-dotfiles' / VERSION\n"
        "            engine = prefix / 'dotfiles'\n"
        "            if not engine.exists():\n"
        "                prefix.mkdir(parents=True, exist_ok=True)\n"
        "                with tarfile.open(ARCHIVE) as tar:\n"
        "                    tar.extractall(prefix, filter='data')\n"
        "            p.write_text(f'#!/bin/sh\\nexec \"{engine}\" \"$@\"\\n', encoding='utf-8')\n"
        "        elif bname in DELEGATE_TOOLS and (SHIM_DIR / bname).is_file():\n"
        "            p.write_text(f'#!/bin/sh\\nexec \"{SHIM_DIR / bname}\" \"$@\"\\n', encoding='utf-8')\n"
        "        else:\n"
        "            p.write_text('#!/bin/sh\\nexit 0\\n', encoding='utf-8')\n"
        "        p.chmod(p.stat().st_mode | stat.S_IXUSR | stat.S_IXGRP | stat.S_IXOTH)\n"
        "    raise SystemExit(0)\n"
        "if args and args[0] in ('prune', 'reshim'):\n"
        "    raise SystemExit(0)\n"
        "if args and args[0] == 'ls':\n"
        "    if '--missing' in args:\n"
        "        raise SystemExit(0)\n"
        "    if '--json' in args:\n"
        "        out = {}\n"
        "        for backend, spec in (mise_cfg.get('tools') or {}).items():\n"
        "            req = spec.get('version') if isinstance(spec, dict) else str(spec)\n"
        "            ver = '14.0.0' if backend == 'aqua:BurntSushi/ripgrep' else (req if req and req != 'latest' else '1.0.0')\n"
        "            out[backend] = [{'version': ver, 'requested_version': req or 'latest', 'active': True}]\n"
        "        print(json.dumps(out))\n"
        "        raise SystemExit(0)\n"
        "if args and args[0] == 'outdated':\n"
        "    if '--bump' in args:\n"
        "        df_ver = str(rec.get('dotfiles_version') or VERSION)\n"
        "        print(json.dumps({\n"
        "            'github:xiaosq2000/dotfiles': {\n"
        "                'name': 'github:xiaosq2000/dotfiles',\n"
        "                'requested': df_ver,\n"
        "                'current': df_ver,\n"
        "                'latest': '99.0.0',\n"
        "            }\n"
        "        }))\n"
        "    else:\n"
        "        print(json.dumps({\n"
        "            'aqua:BurntSushi/ripgrep': {\n"
        "                'name': 'aqua:BurntSushi/ripgrep',\n"
        "                'requested': 'latest',\n"
        "                'current': '14.0.0',\n"
        "                'latest': '14.1.0',\n"
        "            }\n"
        "        }))\n"
        "    raise SystemExit(0)\n"
        "if args[:1] == ['which'] and len(args) >= 2:\n"
        "    cand = shims / args[1]\n"
        "    if cand.is_file():\n"
        "        print(cand)\n"
        "        raise SystemExit(0)\n"
        "    raise SystemExit(1)\n"
        "raise SystemExit(0)\n",
    )

    _write_exec(
        shim_dir / "pixi",
        f"#!{py}\n"
        f"import json, os, shutil, stat, sys, {tomllib.__name__} as tomllib\n"
        "from pathlib import Path\n"
        f"LOG = Path({str(tool_log)!r})\n"
        f"MISE_PAYLOAD = Path({str(mise_payload)!r})\n"
        "args = sys.argv[1:]\n"
        "with LOG.open('a', encoding='utf-8') as fh:\n"
        "    fh.write(json.dumps({'tool': 'pixi', 'args': args}) + '\\n')\n"
        "pixi_home = Path(os.environ.get('PIXI_HOME') or (Path(os.environ['HOME']) / '.pixi'))\n"
        "envs_dir = pixi_home / 'envs'\n"
        "bin_dir = pixi_home / 'bin'\n"
        "if args[:2] == ['info', '--json']:\n"
        "    print(json.dumps({'platform': 'linux-64', 'version': '0.41.0'}))\n"
        "    raise SystemExit(0)\n"
        "if args[:1] == ['--version']:\n"
        "    print('pixi 0.41.0')\n"
        "    raise SystemExit(0)\n"
        "if args[:2] == ['global', 'sync']:\n"
        "    manifest = pixi_home / 'manifests/pixi-global.toml'\n"
        "    data = tomllib.loads(manifest.read_text(encoding='utf-8')) if manifest.is_file() else {}\n"
        "    for name in (data.get('envs') or {}):\n"
        "        (envs_dir / name / 'conda-meta').mkdir(parents=True, exist_ok=True)\n"
        "        if name == 'mise':\n"
        "            bin_dir.mkdir(parents=True, exist_ok=True)\n"
        "            dst = bin_dir / 'mise'\n"
        "            shutil.copy2(MISE_PAYLOAD, dst)\n"
        "            dst.chmod(dst.stat().st_mode | stat.S_IXUSR | stat.S_IXGRP | stat.S_IXOTH)\n"
        "    raise SystemExit(0)\n"
        "if args[:3] == ['global', 'list', '--json']:\n"
        "    envs = []\n"
        "    if envs_dir.is_dir():\n"
        "        for d in sorted(envs_dir.iterdir()):\n"
        "            if (d / 'conda-meta').is_dir():\n"
        "                envs.append({'name': d.name, 'dependencies': [{'name': d.name, 'version': '2.45.0'}]})\n"
        "    print(json.dumps(envs))\n"
        "    raise SystemExit(0)\n"
        "if args and args[0] == 'search':\n"
        "    print('version  2.45.0\\nsize  5.0 MB\\n')\n"
        "    raise SystemExit(0)\n"
        "raise SystemExit(0)\n",
    )

    path_parts = [str(shim_dir)]
    py_dir = str(Path(py).parent)
    if py_dir not in ("/usr/bin", "/bin"):
        path_parts.append(py_dir)
    path_parts.extend(["/usr/bin", "/bin"])

    env = {
        "HOME": str(home),
        "XDG_CONFIG_HOME": str(home / ".config"),
        "XDG_STATE_HOME": str(home / ".local/state"),
        "XDG_DATA_HOME": str(home / ".local/share"),
        "XDG_CACHE_HOME": str(home / ".cache"),
        "TMUX_TMPDIR": str(tmux_tmp),
        "GIT_CONFIG_NOSYSTEM": "1",
        "DOTFILES_UPGRADE_GITHUB_API": "off",
        "DOTFILES_BOOTSTRAP_ARCHIVE_DIR": str(archive.parent),
        "TMPDIR": str(root),
        "LC_ALL": "C",
        "PATH": os.pathsep.join(path_parts),
        "TERM": "xterm-256color",
    }
    return env, chezmoi_base, tool_log, sudo_log, host_svc_log


def _read_jsonl(log_path: Path) -> list[dict]:
    if not log_path.is_file():
        return []
    return [json.loads(line) for line in log_path.read_text(encoding="utf-8").splitlines() if line.strip()]


def _run_clean_sample(rust_app: str, real_chezmoi: str, archive: Path) -> None:
    with tempfile.TemporaryDirectory(prefix="dotfiles-sample-") as tmp:
        root = Path(tmp)
        source = root / "source"
        home = root / "home"
        home.mkdir()

        _assemble_clean_source(source)
        env, chezmoi_base, tool_log, sudo_log, host_svc_log = _setup_isolated_env(
            root, source, home, archive, real_chezmoi
        )
        _git_init_repo(source, env)

        # 1. Initialize without applying yet; verify clean config has no age/encryption.
        _run(
            chezmoi_base
            + [
                "init",
                "--promptString",
                "profile=lab-server",
                "--promptString",
                "theme=rose-pine",
                "--promptDefaults",
            ],
            env=env,
            cwd=home,
        )
        cfg_file = home / ".config/chezmoi/chezmoi.toml"
        cfg_data = tomllib.loads(cfg_file.read_text(encoding="utf-8"))
        assert "encryption" not in cfg_data and "age" not in cfg_data, cfg_data
        assert cfg_data["data"]["profile"] == "lab-server", cfg_data
        assert cfg_data["data"]["theme"] == "rose-pine", cfg_data

        # 2. Seed an existing conflicting user file and verify dry-run previews leave it untouched.
        bashrc = home / ".bashrc"
        seeded_content = "# pre-existing user bashrc\nexport CUSTOM_RESEARCH_FLAG=1\n"
        bashrc.write_text(seeded_content, encoding="utf-8")

        diff_res = _run(chezmoi_base + ["diff", "--exclude", "externals"], env=env, cwd=home)
        assert "CUSTOM_RESEARCH_FLAG=1" in diff_res.stdout, diff_res.stdout
        assert "starship.toml" in diff_res.stdout, diff_res.stdout

        _run(chezmoi_base + ["apply", "--dry-run", "--exclude", "externals"], env=env, cwd=home)
        assert bashrc.read_text(encoding="utf-8") == seeded_content

        dry_sync = _run([rust_app, "sync", "--dry-run", "--no-externals"], env=env, cwd=home)
        assert bashrc.read_text(encoding="utf-8") == seeded_content, dry_sync.stdout
        themes = home / ".config/dotfiles/themes"
        current = themes / "current"
        assert not themes.exists()
        assert not sudo_log.exists(), "dry-run must never call sudo"
        assert _read_jsonl(tool_log) == [], _read_jsonl(tool_log)
        assert not (home / ".pixi/bin/mise").exists(), "mise must not exist before fresh pixi bootstrap"

        # 3. Direct apply runs the thin-tree hook; managed sync deliberately skips it.
        apply = chezmoi_base + ["apply", "--force", "--exclude", "externals"]
        sums = archive.parent / "SHA256SUMS"
        valid = sums.read_text()
        sums.write_text("0" * 64 + f"  {archive.name}\n")
        rejected = subprocess.run(apply, env=env, cwd=home, capture_output=True, text=True, check=False)
        assert rejected.returncode != 0 and "sha256sum" in rejected.stderr, rejected
        assert not _read_jsonl(tool_log) and not list(root.glob("dotfiles-bootstrap.*"))
        assert not (home / ".local/state/dotfiles/reconcile-state.json").exists()
        sums.write_text(valid)
        _run(apply, env=env, cwd=home)
        assert current.readlink() == Path("packs/rose-pine"), "direct apply did not seed current"
        catalog = json.loads((themes / "catalog.json").read_text())
        assert set(catalog["targets"]) == {"starship", "fzf"}
        assert set(catalog["themes"]) == {"rose-pine", "rose-pine-moon", "rose-pine-dawn"}
        assert not list(root.glob("dotfiles-bootstrap.*"))
        assert not (home / ".local/libexec/dotfiles/dotfiles-reconcile").exists()
        rust_app = str(home / ".local/share/mise/shims/dotfiles")
        _run([rust_app, "__runtime-check"], env=env, cwd=home)
        _run([rust_app, "sync", "--no-externals"], env=env, cwd=home)
        assert bashrc.read_text(encoding="utf-8") != seeded_content
        assert (current / "starship.toml").is_file() and (current / "fzf.opts").is_file()
        assert (home / ".pixi/bin/mise").is_file(), "pixi global sync must bootstrap mise on a fresh host"
        assert not sudo_log.exists(), "rootless server sync must never call sudo"

        _run(["bash", "-n", str(bashrc)], env=env, cwd=home)
        _run(["sh", "-n", str(home / ".config/dotfiles/env.sh")], env=env, cwd=home)

        rec_state = json.loads((home / ".local/state/dotfiles/reconcile-state.json").read_text(encoding="utf-8"))
        assert rec_state["domains"]["system"]["status"] == "skipped", rec_state["domains"]["system"]
        assert "manageSystem=false" in rec_state["domains"]["system"]["summary"], rec_state["domains"]["system"]
        for dom_name, dom in rec_state["domains"].items():
            if dom_name == "system":
                continue
            assert dom["status"] == "ok", f"clean-sample domain {dom_name} not ok: {dom}"

        first_calls = _read_jsonl(tool_log)
        assert any(c["tool"] == "pixi" and c["args"][:2] == ["global", "sync"] for c in first_calls), first_calls
        assert any(c["tool"] == "mise" and c["args"][:1] == ["install"] for c in first_calls), first_calls

        # 4. Inspect health (`dotfiles doctor --json`): zero errors/warnings, zero personal names.
        doc_raw = _run([rust_app, "doctor", "--json"], env=env, cwd=home).stdout
        doc = json.loads(doc_raw)
        assert doc["status"] == "ok", doc
        assert doc["checks"]["chezmoi"]["machine"] == "lab-server", doc
        assert doc["checks"]["chezmoi"]["theme"] == "rose-pine", doc
        assert doc["checks"]["chezmoi"]["bundles"] == ["core", "dev"], doc
        assert doc["checks"]["system"]["skipped"] is True, doc["checks"]["system"]
        fleet = home / ".config/dotfiles/fleet.json"
        assert fleet.stat().st_mode & 0o777 == 0o600
        assert json.loads(fleet.read_text())["profile"] == "lab-server"
        assert doc["checks"]["system"]["skip_reason"] == "personal ~ only (manageSystem=false)", doc["checks"]["system"]
        assert doc["checks"]["agents"]["agent_tools_selected"] is False, doc["checks"]["agents"]
        assert doc["checks"]["agents"]["status"] == "ok", doc["checks"]["agents"]
        assert doc["checks"].get("herdr") is None, doc["checks"].get("herdr")
        assert doc["checks"]["secrets"]["policy_json_valid"] is True, doc["checks"]["secrets"]
        assert doc["checks"]["reconcile"]["status"] == "ok", doc["checks"]["reconcile"]
        expected_mise = ["dotfiles", "fzf", "ripgrep", "ruff", "starship", "uv"]
        assert doc["checks"]["toolchain"]["selected_mise_tools"] == expected_mise, doc["checks"]["toolchain"]
        assert doc["checks"]["toolchain"]["missing_mise_shims"] == [], doc["checks"]["toolchain"]
        assert not PERSONAL_NAME_RE.search(doc_raw)

        # 5. Preview upgrade plan (`dotfiles upgrade --list-targets` & `--dry-run --json`).
        targets_out = _run([rust_app, "upgrade", "--list-targets"], env=env, cwd=home).stdout
        for expected_tok in ("dotfiles", "starship", "ripgrep", "uv", "ruff", "git", "mise", "@python"):
            assert expected_tok in targets_out, targets_out
        for personal_tok in ("herdr", "zotero", "alma-server", "claude-code"):
            assert personal_tok not in targets_out, targets_out

        upg_raw = _run([rust_app, "upgrade", "--dry-run", "--json"], env=env, cwd=home).stdout
        upg = json.loads(upg_raw)
        assert set(upg["probes"]) == {"mise", "pixi"}, upg["probes"]
        assert upg["probes"]["pixi"]["status"] == "ok", upg["probes"]["pixi"]
        items_by_id = {it["id"]: it for it in upg["probes"]["mise"]["items"]}
        assert items_by_id["ripgrep"]["status"] == "available", upg
        assert (items_by_id["ripgrep"]["old"], items_by_id["ripgrep"]["new"]) == ("14.0.0", "14.1.0"), upg
        assert items_by_id["dotfiles"]["status"] == "pinned", upg

        # 6. Verify agent sandbox enforces actual filesystem masking and read-only git hooks.
        ws = home / "workspace"
        (ws / ".git/hooks").mkdir(parents=True)
        (ws / ".git/config").write_text("[core]\n", encoding="utf-8")
        (home / ".netrc").write_text("machine example.invalid login test\n", encoding="utf-8")
        (home / ".secrets").mkdir()
        (home / ".secrets/token").write_text("synthetic\n", encoding="utf-8")
        jail_plan = json.loads(
            _run(
                [rust_app, "jail", "--workspace", str(ws), "--backend", "bwrap", "--dry-run", "--", "codex"],
                env=env,
                cwd=home,
            ).stdout
        )
        assert jail_plan["home_allowlist"] is True, jail_plan
        assert jail_plan["gh_agent_active"] is False, jail_plan
        assert jail_plan["command"][:4] == ["codex", "-s", "danger-full-access", "--no-daemon"], jail_plan
        assert str(home / ".netrc") in jail_plan["masked_files"], jail_plan
        assert str(home / ".secrets") in jail_plan["masked_dirs"], jail_plan
        assert str(ws / ".git/hooks") in jail_plan["ro_overrides"], jail_plan
        assert str(ws / ".git/config") in jail_plan["ro_overrides"], jail_plan
        assert "--unshare-pid" in jail_plan["bwrap_argv"], jail_plan["bwrap_argv"]

        # 7. Change ONLY the theme: must not trigger installs or alter upgrade catalog.
        reconcile_cfg_path = home / ".config/dotfiles/reconcile.json"
        catalog_before_theme = json.loads(reconcile_cfg_path.read_text(encoding="utf-8"))["upgrade_catalog"]
        tool_log.write_text("", encoding="utf-8")
        host_svc_log.unlink(missing_ok=True)

        seed = cfg_file.read_bytes()
        dry_theme = _run([rust_app, "theme", "--dry-run", "rose-pine-moon"], env=env, cwd=home).stdout
        assert "packs/rose-pine -> packs/rose-pine-moon" in dry_theme, dry_theme
        assert cfg_file.read_bytes() == seed and current.readlink() == Path("packs/rose-pine")

        _run([rust_app, "theme", "rose-pine-moon"], env=env, cwd=home)
        assert cfg_file.read_bytes() == seed and current.readlink() == Path("packs/rose-pine-moon")
        assert 'palette = "rose-pine-moon"' in (current / "starship.toml").read_text()
        for tool in ("kitty", "tmux", "herdr", "zathura"):
            assert not (home / ".config" / tool).exists(), tool
        assert {p.name for p in current.iterdir()} == {"appearance", "metadata.json", "starship.toml", "fzf.opts"}
        assert json.loads(reconcile_cfg_path.read_text(encoding="utf-8"))["upgrade_catalog"] == catalog_before_theme
        theme_calls = [
            c
            for c in _read_jsonl(tool_log)
            if (c["tool"] == "pixi" and c["args"][:2] == ["global", "sync"])
            or (c["tool"] == "mise" and c["args"][:1] in (["install"], ["prune"], ["reshim"]))
        ]
        assert theme_calls == [], f"theme change triggered redundant toolchain work: {theme_calls}"
        doc_after_theme = json.loads(_run([rust_app, "doctor", "--json"], env=env, cwd=home).stdout)
        assert doc_after_theme["checks"]["chezmoi"]["theme"] == "rose-pine-moon", doc_after_theme
        assert doc_after_theme["checks"]["chezmoi"]["bundles"] == ["core", "dev"]
        assert doc_after_theme["checks"]["toolchain"]["selected_mise_tools"] == expected_mise

        # 8. Second unchanged sync must perform ZERO additional managed work (both log & ledger).
        tool_log.write_text("", encoding="utf-8")
        inode = current.lstat().st_ino
        _run([rust_app, "sync", "--no-externals"], env=env, cwd=home)
        assert current.lstat().st_ino == inode and current.readlink() == Path("packs/rose-pine-moon")
        assert cfg_file.read_bytes() == seed
        second_calls = _read_jsonl(tool_log)
        mutating_calls = [
            c
            for c in second_calls
            if (c["tool"] == "pixi" and c["args"][:2] == ["global", "sync"])
            or (c["tool"] == "mise" and c["args"][:1] in (["install"], ["prune"], ["reshim"]))
        ]
        assert mutating_calls == [], f"second unchanged clean-sample sync did redundant work: {mutating_calls}"
        rec_state2 = json.loads((home / ".local/state/dotfiles/reconcile-state.json").read_text(encoding="utf-8"))
        assert rec_state2["domains"]["toolchain"]["summary"] == "up to date", rec_state2["domains"]["toolchain"]
        assert rec_state2["domains"]["integrations"]["summary"] == "up to date", rec_state2["domains"]["integrations"]
        assert not sudo_log.exists(), "sudo must never be called on rootless clean sample"

        # 9. Verify `dotfiles hardware` stays empty on clean server and never executes untrusted providers.
        hw_report = json.loads(_run([rust_app, "hardware", "status", "--json"], env=env, cwd=home).stdout)
        assert not hw_report.get("cards"), hw_report

        hw_dir = home / ".local/libexec/dotfiles/hardware.d"
        hw_dir.mkdir(parents=True, exist_ok=True)
        os.chmod(hw_dir, 0o755)
        rogue_marker = root / "rogue-hardware-executed"
        rogue = hw_dir / "rogue"
        rogue.write_text(
            "#!/bin/sh\n"
            f": > {shlex.quote(str(rogue_marker))}\n"
            "exit 0\n",
            encoding="utf-8",
        )
        os.chmod(rogue, 0o755)

        hw_report_after = json.loads(_run([rust_app, "hardware", "status", "--json"], env=env, cwd=home).stdout)
        assert not hw_report_after.get("cards"), hw_report_after
        _run([rust_app, "hardware", "--help"], env=env, cwd=home)
        assert not rogue_marker.exists(), "untrusted hardware.d/rogue must never be executed"

    print("ok       clean-sample dual-profile check passed (lab-server, rootless)")


def _run_public(rust_app: str, real_chezmoi: str, archive: Path) -> None:
    with tempfile.TemporaryDirectory(prefix="dotfiles-public-") as tmp:
        root = Path(tmp)
        source, home = root / "source", root / "home"
        home.mkdir()
        copy_source(source)
        env, base, log, sudo, _ = _setup_isolated_env(root, source, home, archive, real_chezmoi)
        _git_init_repo(source, env)
        _run(base + ["init", "--promptDefaults"], env=env, cwd=home)
        cfg = tomllib.loads((home / ".config/chezmoi/chezmoi.toml").read_text())
        assert cfg["data"]["profile"] == "minimal" and "age" not in cfg
        sync = [rust_app, "sync", "--no-externals"]
        _run(sync, env=env, cwd=home)
        config = home / ".config/dotfiles"
        assert not (home / ".local/share/dotfiles-private").exists()
        assert not (home / ".config/chezmoi/key.txt").exists()
        assert not (home / ".local/libexec/dotfiles/hardware.d").exists()
        report = _run([rust_app, "doctor", "--json"], env=env, cwd=home).stdout
        assert not PERSONAL_NAME_RE.search(report)
        for name in ("context.json", "fleet.json", "reconcile.json", "policy.json"):
            assert not PERSONAL_NAME_RE.search((config / name).read_text()), name
        doc = json.loads(report)
        assert doc["status"] == "ok", doc["checks"]
        assert doc["checks"]["chezmoi"]["bundles"] == ["core"]
        assert doc["checks"]["system"]["skipped"]
        assert not sudo.exists() and not any(c["tool"] == "rbw" for c in _read_jsonl(log))
        _run(sync, env=env, cwd=home)
        assert not sudo.exists()
    print("ok       public source (minimal, rootless)")


def _private_source(home: Path, env: dict[str, str], chezmoi: str) -> dict:
    private = home / ".local/share/dotfiles-private"
    private.mkdir(parents=True, mode=0o700)
    data = private / "data"
    data.mkdir()
    keys = home / ".config/chezmoi"
    keys.mkdir(parents=True, mode=0o700)
    keys.parent.chmod(0o700)
    for parent in (home / ".local", home / ".local/share"):
        parent.chmod(0o755)
    recipients = {}
    for tier, key, target in (
        ("shared", "key.txt", "private_dot_ssh/encrypted_private_config.age"),
        ("personal", "personal.key", "dot_local/share/dotfiles/private_personal/encrypted_private_notes.md.age"),
    ):
        identity = keys / key
        _run([chezmoi, "age-keygen", "-o", str(identity)], env=env, cwd=home)
        identity.chmod(0o600)
        recipients[tier] = next(line.split()[-1] for line in identity.read_text().splitlines()
                                if line.startswith("# public key:"))
        encrypted = private / tier / target
        encrypted.parent.mkdir(parents=True)
        cfg = home / f"{tier}.toml"
        cfg.write_text(f'encryption = "age"\nuseBuiltinAge = true\n[age]\nrecipient = "{recipients[tier]}"\n')
        encrypted.write_bytes(subprocess.check_output(
            [chezmoi, "--config", str(cfg), "encrypt"],
            input=f"# {tier} fixture\n".encode(), env=env, cwd=home,
        ))
    assert recipients["shared"] != recipients["personal"]
    overlay = f"""
[system_policy]
manifest_path = "{home.parent}/system-manifest"
test_root_prefix = "{home.parent}/root"
[secrets]
ageRecipient = "{recipients['shared']}"
[secrets.personal]
ageRecipient = "{recipients['personal']}"
[hosts.lab-desktop]
profile = "desktop"
extra_bundles = ["crypto", "keyring", "peripherals"]
trust = "personal"
[bundles.peripherals]
hardware_providers = ["keymap"]
"""
    (data / "hosts.toml").write_text(overlay)
    for layer, name in (
        ("bundles/desktop", "90-dotfiles-network"),
        ("bundles/peripherals", "91-demo"),
        ("hosts/lab-desktop", "91-demo"),
        ("hosts/lab-desktop", "92-demo"),
    ):
        path = private / "system" / layer / "etc/sysctl.d" / f"{name}.conf"
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(f"# {layer}\n")
    hook = private / "shared/private_dot_config/dotfiles/hooks/executable_network-cost"
    _write_exec(hook, """#!/bin/sh
echo '{"status":"direct","label":"Campus"}'
""")
    hook.chmod(0o755)
    _git_init_repo(private, env)
    return tomllib.loads(overlay)


def _run_private(rust_app: str, real_chezmoi: str, archive: Path) -> None:
    with tempfile.TemporaryDirectory(prefix="dotfiles-private-") as tmp:
        root = Path(tmp)
        source, home = root / "source", root / "home"
        home.mkdir(mode=0o700)
        copy_source(source)
        env, chezmoi_base, tool_log, sudo_log, _ = _setup_isolated_env(
            root, source, home, archive, real_chezmoi
        )
        _git_init_repo(source, env)
        overlay = _private_source(home, env, real_chezmoi)
        baseline_profiles = tomllib.loads((source / ".chezmoidata/profiles.toml").read_text())["profiles"]
        baseline_tools = tomllib.loads((source / ".chezmoidata/tools.toml").read_text())
        baseline_tools["bundles"].update(overlay["bundles"])
        expected_bundles = [
            *baseline_profiles["desktop"]["bundles"],
            *overlay["hosts"]["lab-desktop"]["extra_bundles"],
        ]
        expected_mise = sorted({tid for b in expected_bundles for tid in baseline_tools["bundles"][b].get("mise", [])})

        _run(
            chezmoi_base
            + [
                "init",
                "--promptString",
                "host=lab-desktop",
                "--promptString",
                "theme=rose-pine",
                "--promptDefaults",
            ],
            env=env,
            cwd=home,
        )
        preview = _run([rust_app, "sync", "--dry-run", "--no-externals", "--no-sudo"], env=env, cwd=home)
        assert "sync (dry-run)" in preview.stdout and "lab-desktop" in preview.stdout, preview.stdout
        assert not (home / ".bashrc").exists(), "dry-run must not write managed files"
        assert not sudo_log.exists(), "dry-run must never invoke sudo"

        _run([rust_app, "sync", "--no-externals", "--no-sudo"], env=env, cwd=home)
        assert not sudo_log.exists(), "--no-sudo sync must never invoke sudo"
        assert (home / ".pixi/bin/mise").is_file(), "pixi must bootstrap mise on lab-desktop"
        assert (home / ".local/share/sheldon/plugins.lock").is_file(), "sheldon lock must converge on pass 1"
        assert (source / ".git/hooks/pre-commit").is_file(), "pre-commit hook must converge on pass 1"
        assert (home / ".config/herdr/plugins.json").is_file(), "herdr plugin must register on pass 1"
        current = home / ".config/dotfiles/themes/current"
        assert current.readlink() == Path("packs/rose-pine")
        for rel, asset in (("btop/themes/current.theme", "btop.theme"), ("yazi/theme.toml", "yazi.toml")):
            link = home / ".config" / rel
            assert not link.readlink().is_absolute() and link.samefile(current / asset), link

        # 2. Verify baseline parity via `dotfiles doctor --json`.
        doc = json.loads(_run([rust_app, "doctor", "--json"], env=env, cwd=home).stdout)
        assert doc["checks"]["chezmoi"]["machine"] == "lab-desktop", doc["checks"]["chezmoi"]
        assert doc["checks"]["chezmoi"]["bundles"] == expected_bundles, doc["checks"]["chezmoi"]
        assert doc["checks"]["toolchain"]["selected_mise_tools"] == expected_mise, doc["checks"]["toolchain"]
        assert doc["checks"]["toolchain"]["missing_mise_shims"] == [], doc["checks"]["toolchain"]
        assert doc["checks"]["agents"]["agent_tools_selected"] is True, doc["checks"]["agents"]
        assert doc["checks"]["agents"]["agent_notify"] is True, doc["checks"]["agents"]
        assert doc["checks"].get("herdr") is not None, "herdr doctor check must stay active on lab-desktop"
        assert doc["checks"]["secrets"]["policy_json_valid"] is True, doc["checks"]["secrets"]
        config = home / ".config/dotfiles"
        assert set(json.loads((config / "context.json").read_text())["hosts"]) == {"lab-desktop"}
        assert (config / "fleet.json").stat().st_mode & 0o777 == 0o600
        assert json.loads((config / "fleet.json").read_text())["hosts"] == overlay["hosts"]
        assert doc["checks"]["system"]["skipped"] is False, doc["checks"]["system"]
        # Five desktop files and two distinct private paths, not four extra files.
        assert doc["checks"]["system"]["managed_files"] == 7, doc["checks"]["system"]
        assert doc["checks"]["shell_git"]["network_route"] == "Campus"
        helpers = home / ".local/libexec/dotfiles"
        assert {p.name for p in (helpers / "hardware.d").iterdir()} == {"keymap"}
        assert not (helpers / "refresh-rate-on-power").exists()
        assert not (home / ".config/systemd/user/refresh-rate-on-power.service").exists()
        assert not (home / ".config/systemd/user/graphical-session.target.wants/refresh-rate-on-power.service").exists()
        shared = home / ".ssh/config"
        personal = home / ".local/share/dotfiles/personal/notes.md"
        assert shared.read_text() == "# shared fixture\n"
        assert personal.read_text() == "# personal fixture\n"
        for tier in ("shared", "personal"):
            assert (home / f".local/state/dotfiles/overlay/{tier}.boltdb").is_file()
        deployed = [path.stat().st_mtime_ns for path in (shared, personal)]

        # 3. Verify upgrade catalog preserves all representative layers on existing profile.
        targets_out = _run([rust_app, "upgrade", "--list-targets"], env=env, cwd=home).stdout
        for expected_tok in ("dotfiles", "herdr", "claude-code", "sheldon", "git", "kitty"):
            assert expected_tok in targets_out, targets_out

        # 4. Check sandbox isolation against both private tiers.
        ws = home / "workspace"
        (ws / ".git/hooks").mkdir(parents=True)
        (ws / ".git/config").write_text("[core]\n", encoding="utf-8")
        (home / ".netrc").write_text("machine example.invalid login test\n", encoding="utf-8")
        (home / ".secrets").mkdir()
        (home / ".secrets/token").write_text("synthetic\n", encoding="utf-8")
        (home / ".config/rbw").mkdir(parents=True)
        (home / ".config/rbw/config.json").write_text("{}\n", encoding="utf-8")
        jail_plan = json.loads(
            _run(
                [rust_app, "jail", "--workspace", str(ws), "--backend", "bwrap", "--dry-run", "--", "codex"],
                env=env,
                cwd=home,
            ).stdout
        )
        assert jail_plan["home_allowlist"] is True, jail_plan
        assert jail_plan["gh_agent_active"] is False, jail_plan
        assert jail_plan["command"][:4] == ["codex", "-s", "danger-full-access", "--no-daemon"], jail_plan
        assert jail_plan["blocked_tcp_ports"] == [23001, 23004], jail_plan
        assert str(config / "fleet.json") in jail_plan["masked_files"]
        assert str(personal.parent) in jail_plan["masked_dirs"]
        assert str(home / ".local/share/dotfiles-private") in jail_plan["masked_dirs"]
        for name in ("key.txt", "personal.key"):
            assert str(home / ".config/chezmoi" / name) in jail_plan["masked_files"]
        assert str(config) not in jail_plan["ro_dirs"]
        assert str(config / "context.json") in jail_plan["ro_files"]
        assert str(home / ".netrc") in jail_plan["masked_files"], jail_plan
        assert str(home / ".secrets") in jail_plan["masked_dirs"], jail_plan
        assert str(home / ".config/rbw") in jail_plan["masked_dirs"], jail_plan
        assert str(ws / ".git/hooks") in jail_plan["ro_overrides"], jail_plan
        assert str(ws / ".git/config") in jail_plan["ro_overrides"], jail_plan
        assert "--unshare-pid" in jail_plan["bwrap_argv"], jail_plan["bwrap_argv"]

        # 5. Second unchanged sync must perform ZERO redundant toolchain/integration work (both log & ledger).
        tool_log.write_text("", encoding="utf-8")
        _run([rust_app, "sync", "--no-externals", "--no-sudo"], env=env, cwd=home)
        second_calls = _read_jsonl(tool_log)
        mutating_calls = [
            c
            for c in second_calls
            if (c["tool"] == "pixi" and c["args"][:2] == ["global", "sync"])
            or (c["tool"] == "mise" and c["args"][:1] in (["install"], ["prune"], ["reshim"]))
            or (c["tool"] == "sheldon" and "lock" in c["args"])
            or (c["tool"] == "pre-commit" and c["args"][:1] == ["install"])
            or (c["tool"] == "herdr" and c["args"][:2] == ["plugin", "link"])
            or (c["tool"] == "pnpm" and c["args"][:2] == ["config", "set"])
        ]
        assert mutating_calls == [], f"second unchanged private sync did redundant work: {mutating_calls}"
        rec_state2 = json.loads((home / ".local/state/dotfiles/reconcile-state.json").read_text(encoding="utf-8"))
        assert rec_state2["domains"]["overlay"]["status"] == "ok", rec_state2["domains"]["overlay"]
        assert deployed == [path.stat().st_mtime_ns for path in (shared, personal)]
        tc2 = rec_state2["domains"]["toolchain"]
        assert tc2["status"] == "deferred" and tc2["reason"] == "externals_disabled", tc2
        assert tc2["state"]["items"]["pixi"]["ok"] is True, tc2
        assert tc2["state"]["items"]["mise"]["ok"] is True, tc2
        assert tc2["state"]["items"]["sheldon"]["ok"] is True, tc2
        assert tc2["state"]["items"]["fetch"]["status"] == "deferred", tc2
        assert rec_state2["domains"]["integrations"]["state"]["source_repo_digests"].get("pre_commit_config")
        assert rec_state2["domains"]["integrations"]["status"] in ("ok", "deferred"), rec_state2["domains"]["integrations"]
        assert not sudo_log.exists(), "--no-sudo must never invoke sudo"

    print("ok       private overlay (lab-desktop, shared and personal)")


def main() -> int:
    real_chezmoi = shutil.which("chezmoi")
    assert real_chezmoi, "chezmoi is required"
    rust_app = str(Path(find_app()).resolve())
    arch = {"x86_64": "amd64", "aarch64": "arm64", "arm64": "arm64"}[platform.machine()]
    with tempfile.TemporaryDirectory(prefix="dotfiles-release-") as tmp:
        archive = Path(tmp) / f"dotfiles-v{VERSION}-linux-{arch}.tar.gz"
        package_release.build_archive(Path(rust_app), package_release.RUNTIME, VERSION, archive)
        package_release.verify_archive(archive, f"v{VERSION}", arch)
        digest = hashlib.sha256(archive.read_bytes()).hexdigest()
        (archive.parent / "SHA256SUMS").write_text(f"{digest}  {archive.name}\n")
        _run_public(rust_app, real_chezmoi, archive)
        _run_clean_sample(rust_app, real_chezmoi, archive)
        _run_private(rust_app, real_chezmoi, archive)
    print("Dual-profile acceptance check passed.")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
