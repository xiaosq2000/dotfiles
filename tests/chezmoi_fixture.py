"""Run a full container deployment without giving Reconcile the caller's Git repo."""

import json
import os
import shutil
import subprocess
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]


def copy_source(source: Path) -> None:
    # Include local edits and new files, but not .git or ignored build artifacts.
    names = subprocess.check_output(
        ["git", "-c", f"safe.directory={ROOT}", "ls-files", "-z", "--cached", "--others", "--exclude-standard"],
        cwd=ROOT, env={k: v for k, v in os.environ.items() if not k.startswith("GIT_")},
    )
    for name in os.fsdecode(names).removesuffix("\0").split("\0"):
        path = ROOT / name
        if path.is_file() or path.is_symlink():
            dest = source / name
            dest.parent.mkdir(parents=True, exist_ok=True)
            shutil.copy2(path, dest, follow_symlinks=False)


def apply_container(home: Path) -> tuple[list[str], dict[str, str]]:
    # The source-repo integration updates Git configuration and hooks even when
    # the destination is a temporary HOME. Give chezmoi its own repository too.
    env = {k: v for k, v in os.environ.items() if not k.startswith("GIT_")}
    env.update(
        HOME=str(home),
        XDG_CONFIG_HOME=str(home / ".config"),
        XDG_STATE_HOME=str(home / ".local/state"),
        XDG_DATA_HOME=str(home / ".local/share"),
        XDG_CACHE_HOME=str(home / ".cache"),
        GIT_CONFIG_NOSYSTEM="1",
    )
    for key in ("DOTFILES_SYNC_MANAGED", "DOTFILES_HOST", "DOTFILES_MACHINE", "HERDR_ENV", "HERDR_BIN_PATH"):
        env.pop(key, None)

    source = home / ".local/share/chezmoi"
    copy_source(source)

    chezmoi = shutil.which("chezmoi")
    assert chezmoi
    base = [
        chezmoi, "--source", str(source), "--destination", str(home), "--no-tty",
        "--config", str(home / ".config/chezmoi/chezmoi.toml"),
        "--persistent-state", str(home / "state.boltdb"),
    ]
    subprocess.run(
        base + ["init", "--apply", "--exclude", "externals",
                "--promptString", "profile=container", "--promptString", "theme=rose-pine"],
        env=env, check=True, stdout=subprocess.DEVNULL,
    )
    config = json.loads((home / ".config/dotfiles/reconcile.json").read_text())
    assert Path(config["working_tree"]).samefile(source)
    assert (home / ".local/state/dotfiles/reconcile-state.json").is_file()
    return base, env
