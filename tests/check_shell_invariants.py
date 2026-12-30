#!/usr/bin/env python3
"""Offline behavioral invariants for env.sh, dot_zshenv, and dot_zshrc.

Replaces shell-caveat prose with executable checks covering non-interactive
zero-output safety, deterministic PATH precedence, fpath completion caching,
unanchored matchers, and kitty SSH wrapper boundaries.
"""

from __future__ import annotations

import os
import re
import shutil
import subprocess
import tempfile
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
ENV_SH = ROOT / "private_dot_config/dotfiles/env.sh"
ZSHENV = ROOT / "dot_zshenv"
ZSHRC = ROOT / "dot_zshrc"


def _top_block(text: str, start_line: str, end_line: str) -> str:
    """Slice a column-0 shell block from `start_line` through `end_line`."""
    start = text.index(f"\n{start_line}\n") + 1
    end = text.index(f"\n{end_line}\n", start) + len(end_line) + 2
    return text[start:end]


AGENTS = ("claude", "codex", "agy", "pi")


def agent_wrappers(shell: str) -> str:
    text = (ROOT / f"dot_{shell}rc").read_text(encoding="utf-8")
    # Keep the whole registration block: a conditional around the functions
    # must not silently disable the wrappers on a fresh installation.
    start = text.index("\nunjail() {\n")
    last = '\npi() { _dotfiles_run_jailed pi "$@"; }\n'
    block = text[start:text.index(last, start) + len(last)]
    for agent in AGENTS:
        assert f'\n{agent}() {{ _dotfiles_run_jailed {agent} "$@"; }}\n' in block
    assert "return 126" in block and '"$_df" jail --wrap "$_agent" -- "$@"' in block
    # Never invoke a host-wide engine when testing an empty installation.
    return block.replace("/usr/local/bin/dotfiles", '"$HOME/system-bin/dotfiles"')


def check_agent_wrappers() -> None:
    with tempfile.TemporaryDirectory(prefix="dotfiles-wrappers-") as tmp:
        home = Path(tmp)
        for agent in AGENTS:
            raw = home / agent
            raw.write_text(f'#!/bin/sh\necho "raw:{agent}:$*"\n')
            raw.chmod(0o755)
        for shell in ("bash", "zsh"):
            block = agent_wrappers(shell)
            if not (binary := shutil.which(shell)):
                continue
            for agent in AGENTS:
                for prefix in ("", "unjail ", "DOTFILES_NO_JAIL=1 "):
                    result = subprocess.run(
                        [binary, "-f", "-c", block + f"{prefix}{agent} --version"],
                        env={"HOME": tmp, "PATH": tmp}, capture_output=True, text=True, check=False,
                    )
                    if prefix:
                        assert result.returncode == 0 and result.stdout == f"raw:{agent}:--version\n", result
                    else:
                        assert result.returncode == 126 and not result.stdout, result
                        assert f"refusing to run {agent}" in result.stderr, result


def check_env_sh() -> None:
    text = ENV_SH.read_text(encoding="utf-8")
    assert ".zshrc" not in text, "env.sh must never reference or source .zshrc"
    subprocess.run(["sh", "-n", str(ENV_SH)], check=True)
    if shutil.which("shellcheck"):
        subprocess.run(["shellcheck", "--severity=warning", str(ENV_SH)], check=True)

    with tempfile.TemporaryDirectory(prefix="dotfiles-envsh-") as tmp:
        home = Path(tmp) / "home"
        for sub in (".local/opt/dotfiles/bin", ".local/share/mise/shims", ".pixi/bin", ".local/bin", ".cargo/bin"):
            (home / sub).mkdir(parents=True)
        venv_bin = Path(tmp) / "active-venv/bin"
        venv_bin.mkdir(parents=True)

        # 1. Pure POSIX sh sourcing must emit zero stdout and zero stderr.
        base_env = {"HOME": str(home), "PATH": "/usr/bin:/bin"}
        silent = subprocess.run(
            ["sh", "-c", f'. "{ENV_SH}"'],
            env=base_env,
            text=True,
            capture_output=True,
            check=True,
        )
        assert silent.stdout == "", f"env.sh emitted stdout: {silent.stdout!r}"
        assert silent.stderr == "", f"env.sh emitted stderr: {silent.stderr!r}"

        # 2. Deterministic PATH order.
        path_res = subprocess.run(
            ["sh", "-c", f'. "{ENV_SH}" && printf "%s" "$PATH"'],
            env=base_env,
            text=True,
            capture_output=True,
            check=True,
        )
        entries = path_res.stdout.split(":")
        expected_order = [
            str(home / ".local/opt/dotfiles/bin"),
            str(home / ".local/share/mise/shims"),
            str(home / ".pixi/bin"),
            str(home / ".local/bin"),
            "/usr/bin",
            str(home / ".cargo/bin"),
        ]
        positions = [entries.index(p) for p in expected_order]
        assert positions == sorted(positions), f"unexpected PATH precedence: {entries}"

        # 3. Re-sourcing after activating a venv keeps the venv ahead of managed bins.
        venv_path = f"{venv_bin}:{path_res.stdout}"
        resourced = subprocess.run(
            ["sh", "-c", f'. "{ENV_SH}" && printf "%s" "$PATH"'],
            env={"HOME": str(home), "PATH": venv_path},
            text=True,
            capture_output=True,
            check=True,
        )
        assert resourced.stdout.split(":")[0] == str(venv_bin), (
            f"re-sourcing env.sh displaced active venv from PATH head: {resourced.stdout}"
        )

        # 4. Default EDITOR/GIT_EDITOR/SUDO_EDITOR exported silently for non-interactive shells,
        #    while respecting an explicit caller-provided EDITOR.
        fake_nvim = home / ".local/bin/nvim"
        fake_nvim.write_text("#!/bin/sh\nexit 0\n")
        fake_nvim.chmod(0o755)
        ed_res = subprocess.run(
            ["sh", "-c", f'. "{ENV_SH}" && printf "%s|%s|%s" "${{EDITOR:-}}" "${{GIT_EDITOR:-}}" "${{SUDO_EDITOR:-}}"'],
            env=base_env,
            text=True,
            capture_output=True,
            check=True,
        )
        assert ed_res.stdout == "nvim|nvim|nvim", ed_res.stdout
        keep_res = subprocess.run(
            ["sh", "-c", f'. "{ENV_SH}" && printf "%s|%s" "${{EDITOR:-}}" "${{GIT_EDITOR:-}}"'],
            env={**base_env, "EDITOR": "custom-ed"},
            text=True,
            capture_output=True,
            check=True,
        )
        assert keep_res.stdout == "custom-ed|custom-ed", keep_res.stdout


def check_zshenv_non_interactive_silent() -> None:
    zsh = shutil.which("zsh")
    assert zsh, "zsh is required"
    with tempfile.TemporaryDirectory(prefix="dotfiles-zshenv-") as tmp:
        home = Path(tmp) / "home"
        cfg = home / ".config/dotfiles"
        cfg.mkdir(parents=True)
        shutil.copyfile(ENV_SH, cfg / "env.sh")
        shutil.copyfile(ZSHENV, home / ".zshenv")

        res = subprocess.run(
            [zsh, "-o", "noglobalrcs", "-c", ":"],
            env={"HOME": str(home), "ZDOTDIR": str(home), "PATH": "/usr/bin:/bin"},
            text=True,
            capture_output=True,
            check=True,
        )
        assert res.stdout == "", f"non-interactive zshenv emitted stdout: {res.stdout!r}"
        assert res.stderr == "", f"non-interactive zshenv emitted stderr: {res.stderr!r}"


def check_zshrc_invariants() -> None:
    zsh = shutil.which("zsh")
    assert zsh, "zsh is required"
    text = ZSHRC.read_text(encoding="utf-8")

    # 1. Completions cached on fpath before compinit, never eval'd at startup.
    assert not re.search(r'eval\s+"\$\((?:pixi|codex|uv|dotfiles)\s+(?:completion|generate-shell-completion)', text), (
        "dot_zshrc must cache tool completions on fpath instead of eval'ing them at startup"
    )
    fpath_idx = text.index('fpath=("$_zcompcache" $fpath)')
    compinit_idx = text.index("autoload -Uz compinit")
    assert fpath_idx < compinit_idx, "_zcompcache must join fpath before compinit"

    # 2. Matcher list must stay unanchored so kitty/kitten completion works.
    matchers = re.findall(r"zstyle\s+':completion:\*'\s+matcher-list\s+(.+)", text)
    assert matchers, "matcher-list zstyle missing from dot_zshrc"
    for m in matchers:
        assert "r:|=*" not in m and "l:|=*" not in m, f"anchored completion matcher breaks kitty completion: {m}"

    config = "${XDG_CONFIG_HOME:-$HOME/.config}"
    current = f"{config}/dotfiles/themes/current"
    for rc in (text, (ROOT / "dot_bashrc").read_text()):
        for variable, path in {
            "STARSHIP_CONFIG": f"{current}/starship.toml",
            "FZF_DEFAULT_OPTS_FILE": f"{current}/fzf.opts",
            "LG_CONFIG_FILE": f"{config}/lazygit/config.yml,{current}/lazygit.yml",
            "EZA_CONFIG_DIR": f"{current}/eza",
        }.items():
            assert f'export {variable}="{path}"' in rc, variable
        assert "current-theme.zsh" not in rc
    assert 'alias starshipconfig="chezmoi edit ~/.config/starship/base.toml"' in text

    # Let the active theme set fzf-tab foreground colors.
    fzf_flags = re.findall(r"^\s*zstyle\s+':fzf-tab:\*'\s+fzf-flags\s+(.+)", text, re.MULTILINE)
    assert fzf_flags, "fzf-tab fzf-flags missing from dot_zshrc"
    for flags in fzf_flags:
        assert "--color=fg:1,fg+:2" not in flags, f"fzf-tab overrides theme colors: {flags}"

    # 3. Kitty ssh wrapper behavioral checks:
    #    - Never an alias (`alias ssh=`).
    #    - Guarded on KITTY_WINDOW_ID and KITTY_PID (not TERM alone).
    #    - Falls back to `command ssh` when stdin or stdout is not a terminal.
    assert not re.search(r"^\s*alias\s+ssh=", text, re.MULTILINE), "ssh must be a function, never an alias"

    kitty_block = _top_block(text, 'if [ "$TERM" = "xterm-kitty" ] && has kitten; then', "fi")

    with tempfile.TemporaryDirectory(prefix="dotfiles-kittyssh-") as tmp:
        stub_bin = Path(tmp) / "bin"
        stub_bin.mkdir()
        for name, tag in (("kitten", "KITTEN"), ("ssh", "PLAIN_SSH")):
            stub = stub_bin / name
            stub.write_text(f'#!/bin/sh\nprintf "{tag}:%s\\n" "$*"\n', encoding="utf-8")
            stub.chmod(0o755)

        preamble = (
            'has() { command -v "$1" >/dev/null 2>&1; }\n'
            'warning() { :; }\n'
            + kitty_block
            + "\n"
        )
        base_env = {
            "HOME": tmp,
            "PATH": f"{stub_bin}:/usr/bin:/bin",
            "TERM": "xterm-kitty",
        }

        # Case A: TERM=xterm-kitty without KITTY_WINDOW_ID/KITTY_PID (e.g. remote second hop)
        # must NOT define an ssh function or alias.
        remote_res = subprocess.run(
            [zsh, "-o", "noglobalrcs", "-c", preamble + "whence -w ssh"],
            env=base_env,
            stdin=subprocess.DEVNULL,
            text=True,
            capture_output=True,
            check=True,
        )
        assert "function" not in remote_res.stdout and "alias" not in remote_res.stdout, (
            f"ssh wrapper leaked without KITTY_WINDOW_ID/KITTY_PID: {remote_res.stdout!r}"
        )

        # Case B: Local kitty window defines ssh as a function (not alias), and non-TTY stdin
        # (such as agent shells or pipes) invokes plain `command ssh`, not `kitten ssh`.
        local_env = {**base_env, "KITTY_WINDOW_ID": "1", "KITTY_PID": "12345"}
        local_res = subprocess.run(
            [zsh, "-o", "noglobalrcs", "-c", preamble + "whence -w ssh; ssh demo-host"],
            env=local_env,
            stdin=subprocess.DEVNULL,
            text=True,
            capture_output=True,
            check=True,
        )
        lines = local_res.stdout.strip().splitlines()
        assert lines[0].endswith("function"), f"expected ssh to be a function, got: {lines[0]!r}"
        assert lines[1] == "PLAIN_SSH:demo-host", f"non-TTY ssh must bypass kitten, got: {lines[1]!r}"

        # Case C: ^X^E stays on native edit-command-line everywhere (no kitty-scrollback
        # override and no IN_HERDR OSC 1337 wrapper in dot_zshrc).
        assert "kitty_scrollback_edit_command_line" not in text, "kitty-scrollback zsh hook must be removed"
        assert "IN_HERDR" not in text, "IN_HERDR shell wrapper hack must be removed"
        herdr_env = {**local_env, "HERDR_ENV": "1"}
        herdr_res = subprocess.run(
            [zsh, "-o", "noglobalrcs", "-c", "autoload -Uz edit-command-line; zle -N edit-command-line; bindkey '^x^e' edit-command-line\n" + preamble + "bindkey '^x^e'"],
            env=herdr_env,
            stdin=subprocess.DEVNULL,
            text=True,
            capture_output=True,
            check=True,
        )
        assert "edit-command-line" in herdr_res.stdout and "kitty_scrollback" not in herdr_res.stdout, (
            f"^X^E must stay on native edit-command-line: {herdr_res.stdout!r}"
        )

        # Case D: Inside Herdr (HERDR_ENV=1), fzf Ctrl-Y must emit OSC 52 even when
        # DISPLAY / WAYLAND_DISPLAY / KITTY_WINDOW_ID are present on a desktop host.
        fzf_block = _top_block(text, "setup_fzf() {", "}")
        fzf_stub = stub_bin / "fzf"
        fzf_stub.write_text("#!/bin/sh\nexit 0\n", encoding="utf-8")
        fzf_stub.chmod(0o755)
        fzf_res = subprocess.run(
            [zsh, "-o", "noglobalrcs", "-c", 'has() { command -v "$1" >/dev/null 2>&1; }\n' + fzf_block + '\nsetup_fzf\nprintf "%s\\n" "$FZF_CTRL_R_OPTS"'],
            env={**local_env, "HERDR_ENV": "1", "DISPLAY": ":0", "WAYLAND_DISPLAY": "wayland-0"},
            stdin=subprocess.DEVNULL,
            text=True,
            capture_output=True,
            check=True,
        )
        assert "]52;c;" in fzf_res.stdout and "wl-copy" not in fzf_res.stdout and "kitten clipboard" not in fzf_res.stdout, (
            f"HERDR_ENV=1 fzf Ctrl-Y must use OSC 52: {fzf_res.stdout!r}"
        )

    # 4. `dotfiles` wrapper self-upgrade resolution:
    #    - When PATH inherited a pinned `mise/installs/github-xiaosq2000-dotfiles/<old>`
    #      directory (e.g. from herdr/tmux/nvim shims), `dotfiles sync --update && dotfiles ...`
    #      must immediately invoke the updated `global` binary in the same `&&` chain.
    #    - Explicit PATH overrides outside `mise/installs/...` must still win.
    dotfiles_fn = _top_block(text, "dotfiles() {", "}")

    with tempfile.TemporaryDirectory(prefix="dotfiles-selfupgrade-") as tmp:
        root = Path(tmp)
        home = root / "home"
        xdg_data = home / ".local/share"
        pkg = xdg_data / "mise/installs/example-provider-dotfiles"
        old_dir = pkg / "0.7.2"
        new_dir = pkg / "0.8.0"
        dev_dir = root / "dev"
        for d in (old_dir, new_dir, dev_dir):
            d.mkdir(parents=True)

        old_bin = old_dir / "dotfiles"
        old_bin.write_text(
            "#!/bin/sh\n"
            'printf "0.7.2:%s\\n" "$*"\n'
            'if [ "${1:-}" = "sync" ] || [ "${1:-}" = "update" ]; then\n'
            f'    ln -sfn ./0.8.0 "{pkg}/global"\n'
            "fi\n",
            encoding="utf-8",
        )
        old_bin.chmod(0o755)

        new_bin = new_dir / "dotfiles"
        new_bin.write_text('#!/bin/sh\nprintf "0.8.0:%s\\n" "$*"\n', encoding="utf-8")
        new_bin.chmod(0o755)

        dev_bin = dev_dir / "dotfiles"
        dev_bin.write_text('#!/bin/sh\nprintf "DEV:%s\\n" "$*"\n', encoding="utf-8")
        dev_bin.chmod(0o755)

        (pkg / "global").symlink_to("./0.7.2")

        upgrade_env = {
            "HOME": str(home),
            "XDG_DATA_HOME": str(xdg_data),
            "PATH": f"{old_dir}:/usr/bin:/bin",
        }
        chain_res = subprocess.run(
            [zsh, "-o", "noglobalrcs", "-c", dotfiles_fn + "\ndotfiles sync --update && dotfiles network wg bootstrap\n"],
            env=upgrade_env,
            stdin=subprocess.DEVNULL,
            text=True,
            capture_output=True,
            check=True,
        )
        assert chain_res.stdout.strip().splitlines() == [
            "0.7.2:sync --update",
            "0.8.0:network wg bootstrap",
        ], f"same-chain self-upgrade stayed on stale binary: {chain_res.stdout!r}"

        (pkg / "global").unlink()
        (pkg / "global").symlink_to("./0.7.2")
        update_chain_res = subprocess.run(
            [zsh, "-o", "noglobalrcs", "-c", dotfiles_fn + "\ndotfiles update && dotfiles network wg bootstrap\n"],
            env=upgrade_env,
            stdin=subprocess.DEVNULL,
            text=True,
            capture_output=True,
            check=True,
        )
        assert update_chain_res.stdout.strip().splitlines() == [
            "0.7.2:update",
            "0.8.0:network wg bootstrap",
        ], f"same-chain `dotfiles update` self-upgrade stayed on stale binary: {update_chain_res.stdout!r}"

        # Verify `dotfiles update` triggers `rehash` so newly installed tools are visible immediately.
        rehash_bin = root / "rehash-bin"
        rehash_bin.mkdir()
        (rehash_bin / "dotfiles").write_text(
            "#!/bin/sh\n"
            'if [ "${1:-}" = "update" ]; then\n'
            f'    printf "#!/bin/sh\\necho NEW_TOOL\\n" > "{rehash_bin}/fresh-tool"\n'
            f'    chmod 0755 "{rehash_bin}/fresh-tool"\n'
            "fi\n",
            encoding="utf-8",
        )
        (rehash_bin / "dotfiles").chmod(0o755)
        rehash_env = {
            "HOME": str(home),
            "XDG_DATA_HOME": str(xdg_data),
            "PATH": f"{rehash_bin}:/usr/bin:/bin",
        }
        rehash_res = subprocess.run(
            [
                zsh,
                "-o",
                "noglobalrcs",
                "-c",
                dotfiles_fn
                + "\n(( ${+commands[fresh-tool]} )) && echo UNEXPECTED\n"
                + "dotfiles update && (( ${+commands[fresh-tool]} )) && fresh-tool\n",
            ],
            env=rehash_env,
            stdin=subprocess.DEVNULL,
            text=True,
            capture_output=True,
            check=True,
        )
        assert rehash_res.stdout.strip() == "NEW_TOOL", (
            f"`dotfiles update` must refresh zsh command hash via rehash: {rehash_res.stdout!r}"
        )

        override_env = {
            **upgrade_env,
            "PATH": f"{dev_dir}:{old_dir}:/usr/bin:/bin",
        }
        override_res = subprocess.run(
            [zsh, "-o", "noglobalrcs", "-c", dotfiles_fn + "\ndotfiles doctor\n"],
            env=override_env,
            stdin=subprocess.DEVNULL,
            text=True,
            capture_output=True,
            check=True,
        )
        assert override_res.stdout.strip() == "DEV:doctor", (
            f"explicit PATH override was shadowed by mise global link: {override_res.stdout!r}"
        )


def check_mosh_wrapper_invariants() -> None:
    zsh = shutil.which("zsh")
    if not zsh:
        return
    with tempfile.TemporaryDirectory(prefix="dotfiles-mosh-wrap-") as td:
        bin_dir = Path(td) / "bin"
        bin_dir.mkdir()
        stub_mosh = bin_dir / "mosh"
        stub_mosh.write_text(
            "#!/bin/sh\nfor a in \"$@\"; do printf '%s\\n' \"$a\"; done\n",
            encoding="utf-8",
        )
        stub_mosh.chmod(0o755)
        zshrc_text = (ROOT / "dot_zshrc").read_text(encoding="utf-8")
        snippet = _top_block(zshrc_text, "if has mosh; then", "fi")

        config = Path(td) / "config"
        (config / "dotfiles").mkdir(parents=True)
        (config / "dotfiles/mosh-pixi-hosts").write_text("lab-node\n")

        def run_mosh(cmd: str, extra_env: dict[str, str] | None = None) -> list[str]:
            env = {**os.environ, "PATH": f"{bin_dir}{os.pathsep}{os.environ.get('PATH', '')}"}
            env.pop("DOTFILES_MOSH_PIXI_HOSTS", None)
            env["XDG_CONFIG_HOME"] = str(config)
            if extra_env:
                env.update(extra_env)
            res = subprocess.run(
                [zsh, "-fc", f"has() {{ (( $+commands[$1] )); }}\n{snippet}\n{cmd}"],
                env=env,
                text=True,
                capture_output=True,
                check=True,
            )
            return res.stdout.splitlines()

        ws = run_mosh("mosh host-a")
        assert ws == [
            "--ssh=ssh -o ControlMaster=no -o ControlPath=none",
            "--server=env MOSH_SERVER_NETWORK_TMOUT=259200 mosh-server",
            "host-a",
        ], ws

        custom = run_mosh("mosh user@dev", {"DOTFILES_MOSH_PIXI_HOSTS": "gpu dev"})
        assert custom[-3:] == ["--", "zsh", "-l"] and ".pixi/bin/mosh-server" in custom[1]
        for target in ("lab-node-mesh", "user@lab-node-mesh", "lab-node-campus", "user@lab-node-campus"):
            assert ".pixi/bin/mosh-server" in run_mosh(f"mosh {target}")[1]
        for hosts in ("dev", "dev-mesh"):
            assert ".pixi/bin/mosh-server" in run_mosh("mosh user@dev-mesh", {"DOTFILES_MOSH_PIXI_HOSTS": hosts})[1]
        assert ".pixi/" not in run_mosh("mosh lab-node-other")[1]
        lab_node_port = run_mosh("mosh -p 60001 lab-node")
        assert lab_node_port == [
            "--ssh=ssh -o ControlMaster=no -o ControlPath=none",
            "--server=env MOSH_SERVER_NETWORK_TMOUT=259200 $HOME/.pixi/bin/mosh-server",
            "-p",
            "60001",
            "lab-node",
            "--",
            "zsh",
            "-l",
        ], lab_node_port

        lab_node_ssh = run_mosh("mosh --ssh ssh lab-node")
        assert lab_node_ssh == [
            "--server=env MOSH_SERVER_NETWORK_TMOUT=259200 $HOME/.pixi/bin/mosh-server",
            "--ssh",
            "ssh",
            "lab-node",
            "--",
            "zsh",
            "-l",
        ], lab_node_ssh

        injected = run_mosh("mosh host-a", {"MOSH_SERVER_NETWORK_TMOUT": "10; id"})
        assert "--server=env MOSH_SERVER_NETWORK_TMOUT=259200 mosh-server" in injected, injected


def check_shell_extensions() -> None:
    with tempfile.TemporaryDirectory() as td:
        home = Path(td)
        config = home / "config"
        extensions = config / "dotfiles/shell.d"
        extensions.mkdir(parents=True)
        env = {"HOME": td, "XDG_CONFIG_HOME": str(config), "PATH": os.environ["PATH"]}
        for shell in ("bash", "zsh"):
            rc = f"{shell}rc"
            body = (ROOT / f"dot_{rc}").read_text().split("# Optional machine-local", 1)[1]
            snippet = body.split("\n", 1)[1].split("\n\n", 1)[0].split("unset -f _has")[0]
            flags = ["--norc", "-c"] if shell == "bash" else ["-fc"]
            command = [shell, *flags, snippet + '\necho "${loaded:-empty}"']
            assert subprocess.check_output(command, env=env, text=True).strip() == "empty"
            for name in ("20", "10"):
                (extensions / f"{name}.{shell}").write_text(f'loaded="${{loaded:-}}{name}"\n')
            (home / f".{rc}.local").write_text('loaded="${loaded}local"\n')
            assert subprocess.check_output(command, env=env, text=True).strip() == "1020local"


def main() -> int:
    check_shell_extensions()
    check_env_sh()
    check_zshenv_non_interactive_silent()
    check_zshrc_invariants()
    check_agent_wrappers()
    check_mosh_wrapper_invariants()
    print("Shell behavioral invariants (env.sh, zshenv, completions, kitty ssh, mosh wrapper, dotfiles wrapper) passed.")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
