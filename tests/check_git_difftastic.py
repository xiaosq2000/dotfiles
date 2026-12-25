#!/usr/bin/env python3
"""Check managed ~/.config/git/config defaults, native diff, git dft, and local overrides."""

import os
from pathlib import Path
import shutil
import subprocess
import tempfile

ROOT = Path(__file__).resolve().parents[1]
git = shutil.which("git")
assert git, "git is required"
git_config_src = ROOT / "private_dot_config/git/config"

with tempfile.TemporaryDirectory(prefix="git-config-check-") as directory:
    home = Path(directory)
    xdg_git = home / ".config/git"
    xdg_git.mkdir(parents=True)
    shutil.copyfile(git_config_src, xdg_git / "config")
    shutil.copyfile(ROOT / "private_dot_config/git/ignore", xdg_git / "ignore")

    binaries = home / "bin"
    binaries.mkdir()
    (binaries / "git").symlink_to(git)
    difft = binaries / "difft"
    difft.write_text(
        '#!/bin/sh\nprintf "%s\\n" "$DFT_BACKGROUND" "$@" > "$HOME/difft.args"\n'
        'printf "difft-fixture\\n"\n'
    )
    difft.chmod(0o755)

    env = {key: value for key, value in os.environ.items() if not key.startswith("GIT_")}
    env.update(
        HOME=str(home),
        XDG_CONFIG_HOME=str(home / ".config"),
        PATH=f"{binaries}{os.pathsep}{os.environ['PATH']}",
        GIT_CONFIG_NOSYSTEM="1",
    )

    def git_cmd(*args, cwd=home, check=True):
        return subprocess.run(
            [git, *args], cwd=cwd, env=env, text=True, capture_output=True, check=check
        )

    assert git_cmd("config", "--get", "diff.algorithm").stdout.strip() == "histogram"
    assert git_cmd("config", "--get", "merge.conflictStyle").stdout.strip() == "zdiff3"
    assert git_cmd("config", "--get", "pull.rebase").stdout.strip() == "true"
    assert git_cmd("config", "--get", "fetch.prune").stdout.strip() == "true"
    assert git_cmd("config", "--get", "push.autoSetupRemote").stdout.strip() == "true"
    assert git_cmd("config", "--get", "diff.external", check=False).returncode != 0

    # Native `git diff` stays unified; `git dft` invokes difft.
    old, new = home / "old.txt", home / "new.txt"
    old.write_text("old\n")
    new.write_text("new\n")
    native = git_cmd("--no-pager", "diff", "--no-index", str(old), str(new), check=False)
    assert native.returncode == 1 and "@@" in native.stdout, native
    ext = git_cmd("--no-pager", "dft", "--no-index", str(old), str(new), check=False)
    assert ext.stdout == "difft-fixture\n", ext
    trace = home / "difft.args"
    assert trace.read_text().splitlines()[0] == "dark"

    # Exercise Git's own external-diff dispatch with pathspecs and a live background.
    appearance = home / ".config/dotfiles/themes/current/appearance"
    appearance.parent.mkdir(parents=True)
    appearance.write_text("light\n")
    repo = home / "test repo"
    git_cmd("init", str(repo))
    subdir = repo / "a dir"
    subdir.mkdir()
    path = subdir / "a file"
    path.write_text("before\n")
    git_cmd("add", "--", path.name, cwd=subdir)
    git_cmd("-c", "user.name=Test", "-c", "user.email=test@example.invalid", "commit", "-m", "fixture", cwd=repo)
    path.write_text("after\n")
    renderer = subprocess.check_output([
        "chezmoi", "--source", str(ROOT), "execute-template",
        '{{ (first (include "private_dot_config/lazygit/config.yml" | fromYaml).git.diffRenderers).command }}',
    ], env=env, text=True).strip().replace("{{diffContext}}", "5")
    for args in (("dft",), ("-c", f"diff.external={renderer}", "diff"), ("difftool", "-t", "difftastic"),
                 ("dfts",), ("dlog",), ("dshow",)):
        if args == ("dfts",):
            git_cmd("add", "--", path.name, cwd=subdir)
        trace.unlink()
        git_cmd(*args, "--", path.name, cwd=subdir)
        background, *params = trace.read_text().splitlines()
        assert background == "light", args
        if args[0] == "-c":
            assert params[:2] == ["--color=always", "--context=5"]
            params = params[2:]
        assert len(params) == 7 and params[0] == str(path.relative_to(repo)), (args, params)

    # ~/.gitconfig overrides ~/.config/git/config (Git XDG precedence).
    gitconfig = home / ".gitconfig"
    git_cmd("config", "--file", str(gitconfig), "pull.rebase", "false")
    assert git_cmd("config", "--get", "pull.rebase").stdout.strip() == "false"

    # Managed GitHub credential helper resolves `gh` from mise shims without hardcoded
    # versioned paths, and exits 0 silently when `gh` is absent.
    shims = home / ".local/share/mise/shims"
    shims.mkdir(parents=True)
    fake_gh = shims / "gh"
    fake_gh.write_text(
        "#!/bin/sh\n"
        "printf 'protocol=https\\nhost=github.com\\nusername=stub-user\\npassword=stub-token\\n'\n"
    )
    fake_gh.chmod(0o755)
    cred_env = {**env, "PATH": str(binaries), "GIT_TERMINAL_PROMPT": "0"}
    with_gh = subprocess.run(
        [git, "credential", "fill"],
        input="protocol=https\nhost=github.com\n\n",
        cwd=home,
        env=cred_env,
        text=True,
        capture_output=True,
        check=True,
    )
    assert "username=stub-user" in with_gh.stdout and "password=stub-token" in with_gh.stdout, with_gh

    fake_gh.unlink()
    without_gh = subprocess.run(
        [git, "credential", "fill"],
        input="protocol=https\nhost=github.com\n\n",
        cwd=home,
        env=cred_env,
        text=True,
        capture_output=True,
        check=False,
    )
    assert "not found" not in without_gh.stderr, without_gh

print("ok       Git config: XDG defaults, native diff, themed Difftastic aliases and LazyGit, credential helper, and local override")
