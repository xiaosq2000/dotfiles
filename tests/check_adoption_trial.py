#!/usr/bin/env python3
"""Disposable rootless onboarding trial exercising the AI_ADOPT.md public workflow.

Runs inside a Bubblewrap (--unshare-net, caller $HOME hidden) sandbox when available,
falling back to an isolated temporary $HOME in restricted CI environments.
Verifies fresh adoption of `minimal`, `server`, and `desktop` profiles plus
`~/.config/dotfiles/local.toml` customization without network, Age keys, sudo, or forks.
"""

from __future__ import annotations

import json
import os
import shutil
import subprocess
import sys
import tempfile
from pathlib import Path

from app_binary import find_app
from check_release import VERSION
from chezmoi_fixture import copy_source

ROOT = Path(__file__).resolve().parents[1]

EXPECTED_PROFILES = {
    "minimal": {
        "bundles": ["core"],
        "manage_system": False,
    },
    "server": {
        "bundles": ["core", "dev", "agents", "research"],
        "manage_system": False,
    },
    "desktop": {
        "bundles": ["core", "dev", "agents", "research", "desktop", "cjk"],
        "manage_system": True,
    },
}


def _bwrap_available() -> str | None:
    bwrap = shutil.which("bwrap")
    if not bwrap:
        return None
    probe = subprocess.run(
        [bwrap, "--ro-bind", "/", "/", "--dev", "/dev", "--proc", "/proc", "--tmpfs", "/tmp",
         "--unshare-net", "--die-with-parent", "--", "/bin/true"],
        capture_output=True,
        check=False,
    )
    return bwrap if probe.returncode == 0 else None


def _run_in_sandbox(
    argv: list[str],
    *,
    bwrap: str | None,
    sandbox_root: Path,
    home: Path,
    bin_dir: Path,
    cwd: Path,
    check: bool = True,
) -> subprocess.CompletedProcess[str]:
    env = {
        "HOME": str(home),
        "USER": "adopter",
        "LOGNAME": "adopter",
        "LANG": "C.UTF-8",
        "LC_ALL": "C.UTF-8",
        "PATH": f"{bin_dir}:/usr/local/bin:/usr/bin:/bin",
        "XDG_CONFIG_HOME": str(home / ".config"),
        "XDG_DATA_HOME": str(home / ".local/share"),
        "XDG_STATE_HOME": str(home / ".local/state"),
        "XDG_CACHE_HOME": str(home / ".cache"),
        "TMPDIR": str(sandbox_root / "tmp"),
    }
    if bwrap:
        real_home = str(Path.home())
        cmd = [
            bwrap,
            "--ro-bind", "/", "/",
            "--dev", "/dev",
            "--proc", "/proc",
            "--tmpfs", "/tmp",
            "--tmpfs", real_home,
            "--bind", str(sandbox_root), str(sandbox_root),
            "--chdir", str(cwd),
            "--unshare-net",
            "--die-with-parent",
            "--",
            *argv,
        ]
    else:
        cmd = argv
    return subprocess.run(
        cmd,
        cwd=None if bwrap else cwd,
        env=env,
        stdin=subprocess.DEVNULL,
        capture_output=True,
        text=True,
        check=check,
    )


def main() -> int:
    chezmoi_path = shutil.which("chezmoi")
    assert chezmoi_path, "chezmoi is required"
    app_bin = Path(find_app()).resolve()
    bwrap = _bwrap_available()
    if os.environ.get("DOTFILES_REQUIRE_BWRAP") == "1" and not bwrap:
        raise SystemExit("adopt-trial: DOTFILES_REQUIRE_BWRAP=1 but bwrap --unshare-net is unavailable")

    with tempfile.TemporaryDirectory(prefix="dotfiles-adopt-trial-") as td:
        sandbox = Path(td).resolve()
        (sandbox / "tmp").mkdir()
        bin_dir = sandbox / "bin"
        libexec = bin_dir / "libexec/dotfiles"
        bin_dir.mkdir(parents=True)
        shutil.copy2(Path(chezmoi_path).resolve(), bin_dir / "chezmoi")
        shutil.copy2(app_bin, bin_dir / "dotfiles")
        shutil.copytree(ROOT / "app/runtime", libexec)
        (libexec / "RUNTIME_VERSION").write_text(f"{VERSION}\n", encoding="utf-8")
        # Strip group/world write bits (matching release archive permissions enforced by runtime trust checks).
        for p in [sandbox, bin_dir, bin_dir / "libexec", *bin_dir.rglob("*")]:
            p.chmod(p.stat().st_mode & ~0o022)

        public_src = sandbox / "public-source"
        copy_source(public_src)

        def run_for(home: Path, argv: list[str], *, check: bool = True) -> subprocess.CompletedProcess[str]:
            return _run_in_sandbox(
                argv,
                bwrap=bwrap,
                sandbox_root=sandbox,
                home=home,
                bin_dir=bin_dir,
                cwd=home,
                check=check,
            )

        for profile, exp in EXPECTED_PROFILES.items():
            home = sandbox / f"home-{profile}"
            (home / ".local/share").mkdir(parents=True)
            # Each disposable trial gets its own unmodified public checkout.
            checkout = home / ".local/share/chezmoi"
            shutil.copytree(public_src, checkout, symlinks=True)

            # Follow AI_ADOPT.md: non-interactive init + apply with zero private overlay/keys/sudo.
            run_for(
                home,
                [
                    "chezmoi", "--no-tty", "init",
                    "--promptString", f"profile={profile}",
                    "--promptString", "theme=rose-pine",
                ],
            )
            run_for(home, ["chezmoi", "--no-tty", "apply", "--exclude", "scripts,externals", "--force"])

            assert not (home / "AI_ADOPT.md").exists(), "AI_ADOPT.md must stay ignored from ~"
            assert not (home / "README.md").exists(), "README.md must stay ignored from ~"

            ctx = json.loads((home / ".config/dotfiles/context.json").read_text(encoding="utf-8"))
            assert ctx["schema_version"] == 2, ctx
            assert ctx["profile"] == profile and ctx["host"] == "", ctx

            rec = json.loads((home / ".config/dotfiles/reconcile.json").read_text(encoding="utf-8"))
            assert rec["schema_version"] == 3, rec
            assert rec["target"] == profile and rec["kind"] == "profile", rec
            assert rec["trust"] == "public", rec
            assert rec["overlay_attached"] is False, rec
            assert rec["manage_system"] is exp["manage_system"], rec
            assert rec["bundles"] == exp["bundles"], (profile, rec["bundles"])

            # Verify dotfiles doctor --json and sync --dry-run --no-externals --no-sudo.
            doc = run_for(home, ["dotfiles", "doctor", "--json"], check=False)
            assert doc.stdout.strip(), doc.stderr
            doc_json = json.loads(doc.stdout)
            cz = doc_json["checks"]["chezmoi"]
            assert cz["machine"] == profile, (profile, cz)
            assert cz["manage_system"] is exp["manage_system"], (profile, cz)
            assert cz["bundles"] == exp["bundles"], (profile, cz)

            sync = run_for(home, ["dotfiles", "sync", "--dry-run", "--no-externals", "--no-sudo"], check=False)
            assert sync.returncode == 0, sync.stdout + sync.stderr

            # Exercise local.toml customization on `server` without modifying the public checkout.
            if profile == "server":
                local_toml = home / ".config/dotfiles/local.toml"
                local_toml.write_text(
                    '[local]\n'
                    'extra_packages = ["htop"]\n'
                    'exclude_mise = ["lazydocker"]\n'
                    'agent_instructions = "- Prefer `uv run pytest` in Python repositories."\n',
                    encoding="utf-8",
                )
                run_for(home, ["chezmoi", "--no-tty", "init", "--promptDefaults"])
                run_for(home, ["chezmoi", "--no-tty", "apply", "--exclude", "scripts,externals", "--force"])
                rec2 = json.loads((home / ".config/dotfiles/reconcile.json").read_text(encoding="utf-8"))
                assert "htop" in rec2["selection"]["packages"], rec2["selection"]["packages"]
                assert "lazydocker" not in rec2["selection"]["mise"], rec2["selection"]["mise"]
                agents_md = (home / ".agents/AGENTS.md").read_text(encoding="utf-8")
                assert "Prefer `uv run pytest`" in agents_md, agents_md

            mode = "bwrap+unshare-net" if bwrap else "isolated-home"
            print(f"ok       adopt-trial ({profile}, {mode}, bundles={len(rec['bundles'])})")

    print("Disposable onboarding trial passed.")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
