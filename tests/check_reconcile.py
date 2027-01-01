#!/usr/bin/env python3
"""Offline tests for the Plane-3 dotfiles-reconcile engine."""

from __future__ import annotations

import hashlib
import json
import os
import pwd
import shutil
import subprocess
import sys
import tempfile
import time
import unittest
from pathlib import Path
from typing import Any

if __package__:
    from .chezmoi_fixture import apply_container
else:
    from chezmoi_fixture import apply_container

ROOT = Path(__file__).resolve().parents[1]
LIBEXEC = ROOT / "app/runtime"
RECONCILE = LIBEXEC / "dotfiles-reconcile"
ENGINE = Path(os.environ.get("DOTFILES_APP_BIN") or ROOT / "app/target/debug/dotfiles").resolve()
SKIP_ENGINE = os.environ.get("DOTFILES_SKIP_RUST_ENGINE") == "1"
HAS_ENGINE = not SKIP_ENGINE and ENGINE.is_file() and os.access(ENGINE, os.X_OK)
if not SKIP_ENGINE and os.environ.get("DOTFILES_APP_BIN"):
    assert HAS_ENGINE, f"DOTFILES_APP_BIN is not an executable file: {ENGINE}"

if str(LIBEXEC) not in sys.path:
    sys.path.insert(0, str(LIBEXEC))


_LOCK_SHIM = (
    "import functools, runpy, sys\n"
    "from pathlib import Path\n"
    "lb, exe = Path(sys.argv[1]), sys.argv[2]\n"
    "sys.argv = sys.argv[2:]\n"
    "p = str(Path(exe).resolve().parent)\n"
    "sys.path.insert(0, p)\n"
    "import reconcile.common as rc\n"
    "rc.node_lock = functools.partial(rc.node_lock, _tmp_base=lb)\n"
    "runpy.run_path(exe, run_name='__main__')\n"
)


def run_rec(
    args: list[str],
    env: dict[str, str],
    check: bool = True,
    cwd: Path | None = None,
    executable: Path = RECONCILE,
    *,
    lock_base: Path,
) -> subprocess.CompletedProcess[str]:
    cmd = [sys.executable, "-B", "-c", _LOCK_SHIM, str(lock_base), str(executable), *args]
    return subprocess.run(
        cmd,
        env=env,
        cwd=str(cwd) if cwd else None,
        text=True,
        capture_output=True,
        check=check,
    )


class ReconcileEnv:
    """Isolated temporary HOME/XDG/stubs harness for reconcile tests."""

    def __init__(self, prefix: str = "dotfiles-rec-") -> None:
        self._tmp = tempfile.TemporaryDirectory(prefix=prefix)
        self.home = Path(self._tmp.name)
        self.reconcile = RECONCILE
        self.stubs = self.home / "stubs"
        self.stubs.mkdir()
        self.cfg_path = self.home / ".config/dotfiles/reconcile.json"
        self.state_path = self.home / ".local/state/dotfiles/reconcile-state.json"
        self.lock_base = self.home / ".lock-base"
        self.lock_base.mkdir(mode=0o700)

    def __enter__(self) -> ReconcileEnv:  # noqa: PYI034
        return self

    def __exit__(self, *_exc: object) -> None:
        self._tmp.cleanup()

    def env(self, *, path_prefix: list[str] | None = None, include_sys_path: bool = True, **extra: str) -> dict[str, str]:
        parts = [*(path_prefix or []), str(self.stubs)]
        if include_sys_path:
            parts.extend(("/usr/bin", "/bin"))
        base = {
            "HOME": str(self.home),
            "XDG_CONFIG_HOME": str(self.home / ".config"),
            "XDG_STATE_HOME": str(self.home / ".local/state"),
            "XDG_DATA_HOME": str(self.home / ".local/share"),
            "DOTFILES_SYSTEM_ENGINE_BIN": str(self.home / "system-bin/dotfiles"),
            "PATH": os.pathsep.join(parts),
        }
        if HAS_ENGINE and not (self.stubs / "dotfiles").exists() and not (self.home / ".local/share/mise/shims/dotfiles").exists():
            base["DOTFILES_ENGINE_BIN"] = str(ENGINE)
        base.update(extra)
        return base

    def write_cfg(self, data: dict[str, Any], path: Path | None = None) -> Path:
        target = path or self.cfg_path
        target.parent.mkdir(parents=True, exist_ok=True)
        payload: dict[str, Any] = {
            "schema_version": 3,
            "target": "host",
            "kind": "host",
            "host": "host",
            "bundles": ["core"],
            **data,
        }
        if "alma" in payload.get("bundles", []):
            payload.setdefault("trust", "personal")
            payload.setdefault("manage_system", True)
        target.write_text(json.dumps(payload), encoding="utf-8")
        return target

    def write_state(self, domains: dict[str, Any]) -> Path:
        self.state_path.parent.mkdir(parents=True, exist_ok=True)
        self.state_path.write_text(json.dumps({"schema_version": 1, "domains": domains}), encoding="utf-8")
        return self.state_path

    def read_state(self) -> dict[str, Any]:
        return json.loads(self.state_path.read_text(encoding="utf-8"))

    def stub_cmd(self, name: str, body: str, *, shebang: str = "#!/bin/sh", directory: Path | None = None) -> Path:
        dest = (directory or self.stubs) / name
        dest.parent.mkdir(parents=True, exist_ok=True)
        dest.write_text(f"{shebang}\n{body.rstrip()}\n", encoding="utf-8")
        dest.chmod(0o755)
        return dest

    def stub_fetch(self, body: str, *, runtime: Path | None = None) -> Path:
        # toolchain.py resolves fetch relative to its own real path.
        runtime = runtime or self.home / "runtime"
        shutil.copytree(LIBEXEC / "reconcile", runtime / "reconcile", ignore=shutil.ignore_patterns("__pycache__"))
        self.reconcile = runtime / RECONCILE.name
        shutil.copy2(RECONCILE, self.reconcile)
        return self.stub_cmd("dotfiles-fetch", body, shebang="#!/usr/bin/env python3", directory=runtime)

    def stub_systemctl(
        self,
        *,
        log: Path | None = None,
        mode_file: Path | None = None,
        list_units: tuple[str, ...] = (),
        active_units: tuple[str, ...] = (),
        body: str | None = None,
    ) -> Path:
        if body is not None:
            return self.stub_cmd("systemctl", body)
        lines: list[str] = []
        if log is not None:
            lines.append(f'printf "%s\\n" "$*" >> "{log}"')
        if mode_file is not None:
            lines.append(f'mode=$(cat "{mode_file}")')
        lines.append('if [ "$2" = "show-environment" ]; then exit 0; fi')
        if list_units:
            echoes = "\n".join(f'  echo "{u} loaded active running {u}"' for u in list_units)
            lines.append(f'if [ "$2" = "list-units" ]; then\n{echoes}\n  exit 0\nfi')
        if active_units:
            cases = "|".join(active_units)
            lines.append(f'if [ "$2" = "is-active" ]; then case "$4" in {cases}) exit 0 ;; *) exit 3 ;; esac; fi')
        else:
            lines.append('if [ "$2" = "is-active" ]; then exit 3; fi')
        lines.append("exit 0")
        return self.stub_cmd("systemctl", "\n".join(lines))

    def stub_dotfiles(self, *, version: str = "0.18.0", log: Path | None = None, body: str | None = None) -> Path:
        if body is not None:
            return self.stub_cmd("dotfiles", body)
        lines = [
            'if [ "$1" = "__runtime-check" ]; then exit 0; fi',
            f'if [ "$1" = "--version" ]; then echo "dotfiles {version}"; exit 0; fi',
        ]
        if log is not None:
            lines.append(f'printf "%s\\n" "$*" >> "{log}"')
        lines.append("exit 0")
        return self.stub_cmd("dotfiles", "\n".join(lines))

    def stub_mise(self, *, which_map: dict[str, Path] | None = None, body: str | None = None) -> Path:
        if body is not None:
            return self.stub_cmd("mise", body)
        lines = []
        for tool, path in (which_map or {}).items():
            lines.append(f'if [ "$1" = "which" ] && [ "$2" = "{tool}" ]; then echo "{path}"; exit 0; fi')
        lines.append("exit 1")
        return self.stub_cmd("mise", "\n".join(lines))

    def stub_rbw(self, *, key: str = "AGE-SECRET-KEY-1TEST", state_file: Path | None = None, unlocked: bool = True) -> Path:
        if state_file is not None:
            body = (
                f'state=$(cat "{state_file}")\n'
                'if [ "$1" = "unlocked" ]; then [ "$state" = "unlocked" ] && exit 0 || exit 1; fi\n'
                f'if [ "$1" = "get" ] && [ "$state" = "unlocked" ]; then printf "{key}\\n"; exit 0; fi\n'
                "exit 1"
            )
        else:
            rc = 0 if unlocked else 1
            body = (
                f'if [ "$1" = "unlocked" ]; then exit {rc}; fi\n'
                f'if [ "$1" = "get" ]; then printf "{key}\\n"; exit 0; fi\n'
                "exit 1"
            )
        return self.stub_cmd("rbw", body)

    def stub_age_keygen(self, recipient: str = "age1expectedrecipient", *, extra_sh: str = "") -> Path:
        return self.stub_cmd("age-keygen", f'{extra_sh}\nprintf "{recipient}\\n"\nexit 0')

    def install_alma_bin(self, version: str = "v1") -> Path:
        alma_bin = self.home / f".local/opt/dotfiles/alma-server/{version}/bin/alma-server"
        alma_bin.parent.mkdir(parents=True, exist_ok=True)
        alma_bin.write_text("#!/bin/sh\nexit 0\n", encoding="utf-8")
        alma_bin.chmod(0o755)
        cur = self.home / ".local/opt/dotfiles/alma-server/current"
        if cur.is_symlink() or cur.exists():
            cur.unlink()
        cur.symlink_to(version)
        return alma_bin

    def make_reconcile_d(self) -> Path:
        cur = self.home
        for comp in (".local", "libexec", "dotfiles", "reconcile.d"):
            cur = cur / comp
            cur.mkdir(exist_ok=True)
            cur.chmod(0o755)
        return cur

    def run(
        self,
        args: list[str],
        *,
        check: bool = True,
        env: dict[str, str] | None = None,
        cwd: Path | None = None,
        with_cfg: bool = True,
    ) -> subprocess.CompletedProcess[str]:
        argv = list(args)
        if with_cfg and "--config" not in argv and (not argv or argv[0] != "skills"):
            argv.extend(("--config", str(self.cfg_path)))
        return run_rec(
            argv,
            env=self.env() if env is None else env,
            check=check,
            cwd=cwd,
            executable=self.reconcile,
            lock_base=self.lock_base,
        )

    def run_json(
        self,
        args: list[str],
        *,
        check: bool = True,
        env: dict[str, str] | None = None,
        cwd: Path | None = None,
        with_cfg: bool = True,
    ) -> tuple[subprocess.CompletedProcess[str], dict[str, Any]]:
        argv = [*args, "--json"] if "--json" not in args else list(args)
        res = self.run(argv, check=check, env=env, cwd=cwd, with_cfg=with_cfg)
        return res, json.loads(res.stdout)


def _write_sudo_stub(
    stubs: Path,
    fake_root: Path,
    *,
    log: Path | None = None,
    mv_count: Path | None = None,
    fail_mv_n: int = 0,
    fail_tee: bool = False,
    fail_chown: bool = False,
    fail_chmod: bool = False,
    routed_cmds: tuple[str, ...] = ("systemctl", "sysctl", "udevadm", "update-initramfs", "dracut"),
) -> Path:
    """Create a Python sudo stub mapping /etc/... writes into fake_root."""
    body = f"""import os, shutil, subprocess, sys, tempfile
from pathlib import Path
root = Path({str(fake_root)!r})
stubs = Path({str(stubs)!r})
log = Path({str(log)!r}) if {log is not None!r} else None
mv_count = Path({str(mv_count)!r}) if {mv_count is not None!r} else None
fail_mv_n = {fail_mv_n!r}
fail_tee = {fail_tee!r}
fail_chown = {fail_chown!r}
fail_chmod = {fail_chmod!r}
routed = {set(routed_cmds)!r}
args = sys.argv[1:]
if args and args[0] == "-n":
    args = args[1:]
if args == ["true"]:
    sys.exit(0)
if log is not None:
    with log.open("a", encoding="utf-8") as fh:
        fh.write(" ".join(args) + "\\n")
def map_p(p):
    return root / p.lstrip("/") if p.startswith(("/etc/", "/usr/")) else Path(p)
cmd = args[0]
if cmd == "install":
    if "-d" in args:
        map_p(args[-1]).mkdir(parents=True, exist_ok=True)
        sys.exit(0)
    mode = int(args[args.index("-m") + 1], 8)
    dst = map_p(args[-1])
    dst.parent.mkdir(parents=True, exist_ok=True)
    shutil.copyfile(Path(args[-2]), dst)
    os.chmod(dst, mode)
    sys.exit(0)
if cmd == "mktemp":
    template = Path(args[1])
    p = map_p(str(template.parent))
    p.mkdir(parents=True, exist_ok=True)
    fd, name = tempfile.mkstemp(dir=str(p), prefix=template.name.removesuffix("XXXXXX"))
    os.close(fd)
    print(template.parent / Path(name).name)
    sys.exit(0)
if cmd == "tee":
    if fail_tee:
        print("tee fail", file=sys.stderr)
        sys.exit(1)
    dst = map_p(args[-1])
    sys.exit(subprocess.call(["tee", str(dst)]))
if cmd == "chown":
    if fail_chown:
        print("chown fail", file=sys.stderr)
        sys.exit(1)
    sys.exit(0)
if cmd == "chmod":
    if fail_chmod:
        print("chmod fail", file=sys.stderr)
        sys.exit(1)
    os.chmod(map_p(args[-1]), int(args[1], 8))
    sys.exit(0)
if cmd == "mv":
    if mv_count is not None:
        n = int(mv_count.read_text(encoding="utf-8").strip() or "0") + 1
        mv_count.write_text(str(n), encoding="utf-8")
        if n == fail_mv_n:
            print("mv fail", file=sys.stderr)
            sys.exit(1)
    os.replace(map_p(args[-2]), map_p(args[-1]))
    sys.exit(0)
if cmd == "rm":
    target = map_p(args[-1])
    if target.exists() or target.is_symlink():
        target.unlink()
    sys.exit(0)
if cmd == "rmdir":
    target = map_p(args[-1])
    try:
        target.rmdir()
    except OSError:
        pass
    sys.exit(0)
if cmd in routed and (stubs / cmd).is_file():
    sys.exit(subprocess.call([str(stubs / cmd), *args[1:]]))
sys.exit(0)
"""
    dest = stubs / "sudo"
    dest.write_text("#!/usr/bin/env python3\n" + body, encoding="utf-8")
    dest.chmod(0o755)
    return dest


# --- 1. CLI, Trigger Scoping, Mutual Exclusion & Fail-Closed Config -----------------------------


def test_cli_scoping_and_fail_closed() -> None:
    with ReconcileEnv() as env:
        relay = {"bundles": ["mesh-relay"], "trust": "shared", "manage_system": False}
        env.write_cfg(relay)
        (env.home / ".config").chmod(0o755)
        env.cfg_path.parent.chmod(0o700)
        args = ["--domain", "user-services"]
        assert env.run_json(args)[1]["domains"]["user-services"]["reason"] == "mesh_relay_binary_missing"
        for invalid in (
            {**relay, "kind": "profile", "host": "", "trust": "public"},
            {"trust": "personal", "manage_system": True, "bundles": ["mesh", "mesh-relay"]},
            {**relay, "selection": {"downloads": []}},
        ):
            env.write_cfg(invalid)
            res = env.run(args, check=False)
            assert res.returncode != 0 and "mesh-relay" in res.stderr, res

    with ReconcileEnv("dotfiles-rec-scope-") as env:
        env.write_cfg({"target": "desktop", "kind": "profile", "host": "", "profile": "desktop", "bundles": ["core", "dev", "agents", "desktop"]})

        # Re-entrancy & upgrade batch short-circuit (<1ms no-op, writes no state).
        for trigger in ("mise", "fetch"):
            for guard in ("DOTFILES_RECONCILE_ACTIVE", "DOTFILES_UPGRADE_BATCH"):
                res = env.run(["--trigger", trigger, "--tool", "herdr"], env=env.env(**{guard: "1"}))
                assert res.returncode == 0 and res.stdout == "", (trigger, guard, res)
        assert not env.state_path.exists()

        # --trigger and --from-chezmoi are mutually exclusive (exit 2).
        mutex = env.run(["--trigger", "fetch", "--from-chezmoi", "--domain", "system"], check=False, with_cfg=False)
        assert mutex.returncode == 2 and "not allowed with argument" in mutex.stderr, mutex

        # mise hook scoping: zotero-mcp-server only runs skills.
        (env.home / ".agents/skills/demo").mkdir(parents=True)
        (env.home / ".agents/skills/demo/SKILL.md").write_text("---\nname: demo\ndescription: demo\n---\n")
        _, p_zot = env.run_json(["--trigger", "mise", "--tool", "zotero-mcp-server"])
        assert list(p_zot["domains"]) == ["skills"], p_zot

        # fetch & upgrade layer scoping.
        _, p_fetch = env.run_json(["--trigger", "fetch", "--dry-run"])
        assert list(p_fetch["domains"]) == ["user-services"], p_fetch
        _, p_up_f = env.run_json(["--trigger", "upgrade", "--layers", "fetch", "--dry-run"])
        assert list(p_up_f["domains"]) == ["user-services"], p_up_f
        _, p_up_s = env.run_json(["--trigger", "upgrade", "--layers", "sheldon", "--dry-run"])
        assert p_up_s == {"status": "ok", "trigger": "upgrade", "domains": {}, "actions": []}, p_up_s

        # effective_scope = allowed ∩ requested: --domain cannot widen hooks, unknown --tool is a no-op JSON.
        for argv, want_trigger in (
            (["--trigger", "fetch", "--domain", "toolchain"], "fetch"),
            (["--trigger", "mise", "--tool", "unknown", "--domain", "system"], "mise"),
            (["--trigger", "mise", "--tool", "unknown"], "mise"),
            (["--trigger", "fetch", "--tool", "unknown-app"], "fetch"),
            (["--trigger", "mise", "--tool", "herdr", "--domain", "skills"], "mise"),
        ):
            _, noop = env.run_json(argv)
            assert noop == {"status": "ok", "trigger": want_trigger, "domains": {}, "actions": []}, (argv, noop)

        # Multi-value --tool (comma-separated and repeatable) unions known routes.
        _, p_multi = env.run_json(["--trigger", "mise", "--tool", "herdr,unknown", "--tool", "dotfiles", "--dry-run"])
        assert list(p_multi["domains"]) == ["integrations", "user-services"], p_multi

    # Missing/corrupt reconcile.json fails closed (never deletes wants/), hooks stay fail-open (exit 0).
    with ReconcileEnv("dotfiles-rec-fc-") as env:
        wants = env.home / ".config/systemd/user/default.target.wants"
        wants.mkdir(parents=True)
        link = wants / "ssh-tunnel@demo.service"
        link.symlink_to("../ssh-tunnel@.service")

        assert env.run(["--domain", "user-services"], check=False, with_cfg=False).returncode == 1
        assert link.is_symlink()
        env.cfg_path.parent.mkdir(parents=True, exist_ok=True)
        env.cfg_path.write_text("{not valid json", encoding="utf-8")
        res_bad, p_bad = env.run_json(["--domain", "user-services"], check=False, with_cfg=False)
        assert res_bad.returncode == 1 and p_bad["status"] == "error" and link.is_symlink()
        assert env.run(["--trigger", "fetch"], check=False, with_cfg=False).returncode == 0 and link.is_symlink()

        # Missing source_dir/system fails closed with zero prune actions.
        fake_root = env.home / "fake-root"
        (fake_root / "etc/sysctl.d").mkdir(parents=True)
        (fake_root / "etc/sysctl.d/90-dotfiles-network.conf").write_text("net.core.rmem_max=1\n")
        manifest = env.home / "managed-system-files"
        manifest.write_text("# Managed\n/etc/sysctl.d/90-dotfiles-network.conf\n", encoding="utf-8")
        sys_cfg = env.write_cfg(
            {
                "manage_system": True,
                "source_dir": str(env.home / "nonexistent-checkout"),
                "system_policy": {"manifest_path": str(manifest), "allowed_prune_prefixes": ["/etc/sysctl.d/"], "test_root_prefix": str(fake_root)},
            },
            path=env.home / "sys-missing.json",
        )
        r_sys, p_sys = env.run_json(["--domain", "system", "--config", str(sys_cfg), "--dry-run"], check=False)
        assert r_sys.returncode == 1 and p_sys["status"] == "error" and p_sys["actions"] == [], p_sys

    # Rendered reconcile.json.tmpl invariants (isolated HOME/XDG so host private overlay cannot mask public bugs).
    if shutil.which("chezmoi"):
        tmpl = ROOT / "private_dot_config/dotfiles/reconcile.json.tmpl"
        with tempfile.TemporaryDirectory(prefix="dotfiles-tmpl-iso-") as iso_td:
            iso_home = Path(iso_td)
            iso_env = {
                "HOME": str(iso_home),
                "XDG_CONFIG_HOME": str(iso_home / ".config"),
                "XDG_DATA_HOME": str(iso_home / ".local/share"),
                "PATH": os.environ.get("PATH", "/usr/bin:/bin"),
            }
            for prof, expect_nonempty in (("server", False), ("desktop", True), ("container", False)):
                raw = subprocess.check_output(
                    ["chezmoi", "--source", str(ROOT), "--no-tty", "--override-data", json.dumps({"profile": prof, "host": ""}), "execute-template", "--file", str(tmpl)],
                    env=iso_env, text=True,
                )
                parsed = json.loads(raw)
                assert parsed["refresh_service"] is False
                assert parsed["companions"] == []
                layers = {"mise", "pixi", "fetch", "sheldon"}
                assert layers <= parsed["upgrade_catalog"]["groups"].keys()
                assert {t["layer"] for t in parsed["upgrade_catalog"]["targets"]} <= layers
                sys_digest = parsed["digests"]["system_tree"]
                assert (len(sys_digest) == 64) if expect_nonempty else (sys_digest == ""), (prof, sys_digest)


# --- 2. Secrets Domain --------------------------------------------------------------------------


def test_overlay() -> None:
    with ReconcileEnv() as env:
        private = env.home / ".local/share/dotfiles-private"
        shared, personal, public = private / "shared", private / "personal", env.home / ".local/share/chezmoi"
        for root in (public, shared, personal):
            root.mkdir(parents=True)
        (public / "dot_public").write_text("base")
        (shared / "dot_shared.tmpl").write_text("{{ .target }} {{ .trust }}")
        (personal / "dot_personal").write_text("private")
        chezmoi = shutil.which("chezmoi")
        if chezmoi:
            (env.stubs / "chezmoi").symlink_to(chezmoi)
        cfg = {"schema_version": 3, "target": "host", "kind": "host", "host": "host",
               "source_dir": str(public), "trust": "personal", "bundles": ["core"],
               "secrets": {"ageRecipient": "age1shared", "personal": {"ageRecipient": "age1personal"}}}
        args = ["--domain", "overlay"]
        for patch in ({"schema_version": 2}, {"trust": "unknown"}, {"kind": "profile", "trust": "personal"},
                      {"kind": "host", "target": "host", "host": "other"},
                      {"kind": "profile", "target": "minimal", "host": "bad"},
                      {"manage_system": "false"},
                      {"sudo": True}, {"virtual": True}, {"hardware_providers": ["keymap"]},
                      {"bundles": ["core"], "alma": True, "trust": "personal", "manage_system": True},
                      {"bundles": ["alma"], "trust": "shared", "manage_system": True},
                      {"mesh": "true"}, {"mesh": True}, {"mesh": False, "bundles": ["mesh"], "manage_system": True},
                      {"bundles": ["mesh"], "trust": "shared", "manage_system": True},
                      {"bundles": ["mesh"], "manage_system": False},
                      {"kind": "profile", "host": "", "trust": "public", "bundles": ["mesh"], "manage_system": True},
                      {"secrets": {"ageRecipient": "same", "personal": {"ageRecipient": "same"}}}):
            env.write_cfg({**cfg, **patch})
            assert env.run(args, check=False).returncode == 1, patch
        env.write_cfg({**cfg, "secrets": {"ageRecipient": "shared", "ageIdentity": "../a",
                                         "personal": {"ageRecipient": "personal", "ageIdentity": "../b"}}})
        result, report = env.run_json(["--domain", "secrets"], check=False)
        assert result.returncode and len(report["domains"]["secrets"]["issues"]) == 2
        env.write_cfg(cfg)
        assert env.run_json([*args, "--trigger", "chezmoi"])[1]["domains"]["overlay"]["reason"] == "sync_required"
        env.stub_cmd("rbw", 'echo "$*" >> "$HOME/log"; [ "$1" = unlocked ] || echo "AGE-SECRET-KEY-$2"')
        env.stub_cmd("age-keygen", 'case "$(cat "$2")" in *personal*) echo age1personal;; *) echo age1shared;; esac')
        env.run(["--domain", "secrets"])
        keys = env.home / ".config/chezmoi"
        assert set(p.name for p in keys.iterdir()) == {"key.txt", "personal.key"}
        assert (env.home / "log").read_text().splitlines() == [
            "unlocked", "get chezmoi age identity", "unlocked", "get chezmoi personal age identity"]
        state = env.state_path.parent / "overlay"
        (keys / "key.txt").chmod(0o644)
        result, report = env.run_json(args, check=False)
        assert result.returncode == 1 and "unsafe shared identity permissions" in report["domains"]["overlay"]["summary"]
        (keys / "key.txt").chmod(0o600)
        if chezmoi:
            # Personal-tier deployment requires a valid deployed policy.json (fail-closed).
            pol_path = env.home / ".config/dotfiles/policy.json"
            pol_path.parent.mkdir(parents=True, exist_ok=True)
            res_nopol, rep_nopol = env.run_json(args, check=False)
            assert res_nopol.returncode == 1 and "policy.json" in rep_nopol["domains"]["overlay"]["summary"], rep_nopol
            pol_path.write_text("{bad json")
            res_badpol, rep_badpol = env.run_json(args, check=False)
            assert res_badpol.returncode == 1 and "policy.json" in rep_badpol["domains"]["overlay"]["summary"], rep_badpol
            pol_path.write_text(json.dumps({"secrets": {}, "jail": {"home_ro_dirs": "not-a-list"}}))
            res_badtype, rep_badtype = env.run_json(args, check=False)
            assert res_badtype.returncode == 1 and "home_ro_dirs" in rep_badtype["domains"]["overlay"]["summary"], rep_badtype
            real_pixi = env.home / "real-pixi-dest"
            real_pixi.mkdir(parents=True, exist_ok=True)
            link_pixi = env.home / "pixi-link"
            link_pixi.symlink_to(real_pixi)
            pol_path.write_text(json.dumps({
                "secrets": {"masked_dirs": [".local/share/dotfiles/personal"], "masked_files": [".codex/auth.json"]},
                "jail": {
                    "gh_agent_dir": ".config/gh-agent",
                    "home_ro_dirs": [".config/dotfiles/shell.d"],
                    "machine_rw_dirs": [str(env.home / "relocated-pixi"), str(link_pixi)],
                    "agents": {"codex": {"rw_dirs": [".codex"], "own_auth_files": [".codex/auth.json"]}},
                },
            }))
            for bad in ("dot_shared", "dot_public/child", "dot_agents/doc", "dot_config/chezmoi/key.txt",
                        ".chezmoiscripts/run_test", "exact_dot_dir/file", "remove_dot_file", ".chezmoiremove",
                        "encrypted_run_once_pwn.sh.age", "modify_dot_bashrc", ".chezmoiremove.tmpl",
                        "external_exact_dir/.chezmoiignore", "create_private_readonly_empty_executable_modify_dot_rc",
                        "dot_agents/sub/.chezmoiignore", "dot_config/chezmoi/.chezmoiignore",
                        "dot_local/share/dotfiles/personal/.chezmoiignore", "dot_local/share/dotfiles/wg/private.key",
                        "dot_config/dotfiles/wireguard/topology.toml", "dot_config/rbw/config.json"):
                root = shared if bad.startswith("dot_local/") else personal
                path = root / bad
                path.parent.mkdir(exist_ok=True, parents=True)
                path.write_text(".shared")
                result, report = env.run_json(args, check=False)
                assert result.returncode == 1 and report["domains"]["overlay"]["status"] == "error", (bad, report)
                assert not (env.home / ".shared").exists() and not state.exists()
                path.unlink()
                if path.parent != root:
                    shutil.rmtree(root / bad.split("/")[0])
            env.run([*args, "--dry-run"])
            assert not (env.home / ".shared").exists() and not state.exists()
            env.run(args)
            assert (env.home / ".shared").read_text() == "host personal"
            assert (env.home / ".personal").read_text() == "private"
            assert state.stat().st_mode & 0o777 == 0o700
            assert all((state / f"{tier}.{ext}").stat().st_mode & 0o777 == 0o600 for tier in ("shared", "personal") for ext in ("toml", "boltdb"))
            assert "personal.key" in (state / "personal.toml").read_text()
            (keys / "personal.key").unlink()
            (personal / "dot_personal").write_text("changed")
            (shared / "dot_second").write_text("ok")
            collision = personal / "dot_second"
            collision.write_text("conflict")
            result, report = env.run_json(args, check=False)
            assert result.returncode and "conflicting personal target" in report["domains"]["overlay"]["summary"]
            assert not (env.home / ".second").exists()
            collision.unlink()
            assert env.run_json(args)[1]["domains"]["overlay"]["reason"] == "personal_key_missing"
            assert (env.home / ".personal").read_text() == "private" and (env.home / ".second").read_text() == "ok"
            env.write_cfg({**cfg, "trust": "shared", "bundles": ["core"]})
            assert env.run_json(args)[1]["status"] == "ok"
        else:
            state.mkdir(parents=True, exist_ok=True)
        (state / "state.json").write_text("bad")
        assert env.run(args, check=False).returncode == 1
        (state / "state.json").write_text('{"schema_version":1,"attached":true}')
        (state / "state.json").chmod(0o600)
        private.rename(private.with_name("offline"))
        for _ in range(2):
            assert env.run_json(args)[1]["domains"]["overlay"]["reason"] == "overlay_unavailable"
            private.mkdir(exist_ok=True)
        # Carbon-1 + R2-P1: personal/ targets exposed via policy.json, gh-agent, ssh public dirs,
        # agent own_auth_files, or machine_rw_dirs must all fail closed.
        private.with_name("offline").rename(private)
        if chezmoi:
            for exposed_rel in (
                "private_dot_config/dotfiles/shell.d/20-personal.zsh",
                "private_dot_config/gh-agent/hosts.yml",
                "private_dot_ssh/config.d/99-personal.conf",
                "private_dot_ssh/demo.pub",
                "private_dot_codex/auth.json",
                "relocated-pixi/secret.txt",
                "real-pixi-dest/secret.txt",
            ):
                bad_personal = personal / exposed_rel
                bad_personal.parent.mkdir(parents=True, exist_ok=True)
                bad_personal.write_text("# secret personal data\n")
                res_leak, rep_leak = env.run_json(args, check=False)
                assert res_leak.returncode == 1 and "exposed to agent-jail" in rep_leak["domains"]["overlay"]["summary"], (exposed_rel, rep_leak)
                top = exposed_rel.split("/")[0]
                shutil.rmtree(personal / top)
            # R3-P1 + R4-P1: Omitting home_ro_dirs inherits full Rust defaults (.config/nvim),
            # symlinked home_ro_dirs destinations are rejected, and whitespace-padded masked_files
            # are NOT stripped into false masks.
            saved_pol = pol_path.read_text()
            pol_path.write_text(json.dumps({"secrets": {"masked_dirs": [".local/share/dotfiles/personal"]}, "jail": {}}))
            bad_nvim = personal / "private_dot_config/nvim/secret.lua"
            bad_nvim.parent.mkdir(parents=True, exist_ok=True)
            bad_nvim.write_text("-- secret\n")
            res_nvim, rep_nvim = env.run_json(args, check=False)
            assert res_nvim.returncode == 1 and "exposed to agent-jail" in rep_nvim["domains"]["overlay"]["summary"], rep_nvim
            shutil.rmtree(personal / "private_dot_config")
            real_ro = env.home / "real-ro-dest"
            real_ro.mkdir(parents=True, exist_ok=True)
            (env.home / ".config/link-ro").symlink_to(real_ro)
            (env.home / ".ssh").mkdir(parents=True, exist_ok=True)
            ssh_pub_dest = env.home / "ssh-pub-dest.txt"
            (env.home / ".ssh/alias.pub").symlink_to(ssh_pub_dest)
            (env.home / ".ssh/netrc-leak.pub").symlink_to(env.home / ".netrc")
            pol_path.write_text(json.dumps({
                "secrets": {"masked_files": [" .config/dotfiles/shell.d/20-personal.zsh ", ".netrc"]},
                "jail": {"home_ro_dirs": [".config/link-ro", ".config/dotfiles/shell.d"]},
            }))
            for extra_exposed in ("real-ro-dest/secret.txt", "private_dot_config/dotfiles/shell.d/20-personal.zsh", "ssh-pub-dest.txt", "dot_netrc"):
                bp = personal / extra_exposed
                bp.parent.mkdir(parents=True, exist_ok=True)
                bp.write_text("# secret\n")
                res_ex, rep_ex = env.run_json(args, check=False)
                assert res_ex.returncode == 1 and "exposed to agent-jail" in rep_ex["domains"]["overlay"]["summary"], (extra_exposed, rep_ex)
                top_p = personal / extra_exposed.split("/")[0]
                if top_p.is_dir():
                    shutil.rmtree(top_p)
                else:
                    top_p.unlink()
            (env.home / ".ssh/alias.pub").unlink()
            (env.home / ".ssh/netrc-leak.pub").unlink()
            pol_path.write_text(saved_pol)
            safe_personal = personal / "dot_local/share/dotfiles/private_personal/shell.d/20-personal.zsh"
            safe_personal.parent.mkdir(parents=True, exist_ok=True)
            safe_personal.write_text("# isolated personal hook\n")
            assert env.run_json(args)[1]["domains"]["overlay"]["status"] == "ok"


def test_private_system() -> None:
    with ReconcileEnv() as env:
        public, private = env.home / "source/system", env.home / ".local/share/dotfiles-private/system"
        manifest, dest, log = env.home / "manifest", env.home / "dest", env.home / "sudo.log"
        _write_sudo_stub(env.stubs, dest, log=log)
        env.write_cfg({"target": "host", "kind": "host", "host": "host", "bundles": ["core", "host"], "manage_system": True,
                       "source_dir": str(public.parent), "system_policy": {"manifest_path": str(manifest), "test_root_prefix": str(dest)}})
        args = ["--domain", "system"]
        private.mkdir(parents=True)
        for i, root in enumerate((public / "core", public / "host", private / "bundles/core",
                                  private / "bundles/host", private / "hosts/host")):
            (root / "etc").mkdir(parents=True)
            (root / "etc/demo").write_text(str(i))
            env.run(args)
            assert (dest / "etc/demo").read_text() == str(i)
            assert manifest.read_text().splitlines()[1:] == ["# system-roots: public,private", "/etc/demo"]
        before = manifest.read_bytes(), log.read_bytes()
        marker = env.state_path.parent / "overlay/state.json"
        marker.parent.mkdir()
        marker.write_text("bad")
        marker.chmod(0o600)
        assert env.run_json(args, check=False)[1]["domains"]["system"]["status"] == "error"
        marker.unlink()
        manifest.chmod(0)
        assert env.run_json(args, check=False)[1]["domains"]["system"]["status"] == "error"
        manifest.chmod(0o644)

        def frozen():
            assert env.run_json(args)[1]["domains"]["system"]["reason"] == "private_system_unavailable"
            assert before == (manifest.read_bytes(), log.read_bytes())

        (public / "host/etc/demo").chmod(0)
        frozen()
        (public / "host/etc/demo").chmod(0o600)
        # P0-2: legacy private system/machines/ directory must fail closed with zero pruning or SSH stops.
        legacy_ssh_dir = private / "machines/host/etc/ssh/sshd_config.d"
        legacy_ssh_dir.mkdir(parents=True)
        (legacy_ssh_dir / "10-dotfiles-loopback.conf").write_text("ListenAddress 127.0.0.1\n")
        before_legacy = manifest.read_bytes(), log.read_bytes()
        leg_res, leg_rep = env.run_json(args, check=False)
        assert leg_res.returncode == 1, leg_rep
        assert leg_rep["domains"]["system"]["reason"] == "legacy_system_layout", leg_rep
        assert leg_rep["actions"] == [] and before_legacy == (manifest.read_bytes(), log.read_bytes())
        shutil.rmtree(private / "machines")
        private.rename(private.with_name("other"))
        frozen()
        private.parent.rename(env.home / "offline")
        frozen()


def test_secrets_bootstrap_and_hardening() -> None:
    secret_cfg = {
        "target": "vault-host",
        "kind": "host",
        "host": "vault-host",
        "trust": "personal",
        "bundles": ["core", "crypto", "keyring"],
        "secrets": {
            "ageRecipient": "age1expectedrecipient",
            "ageIdentity": ".config/chezmoi/key.txt",
            "bitwardenItem": "chezmoi age identity",
        },
    }

    # 1. Recipient mismatch fails closed, leaves no final key, and cleans up plaintext temp key.
    with ReconcileEnv("dotfiles-sec-mismatch-") as env:
        env.write_cfg(secret_cfg)
        env.stub_rbw()
        env.stub_age_keygen("age1wrongrecipient")
        res, _ = env.run_json(["--domain", "secrets"], check=False)
        assert res.returncode == 1
        chez_dir = env.home / ".config/chezmoi"
        assert not (chez_dir / "key.txt").exists()
        assert not (chez_dir.is_dir() and list(chez_dir.glob(".key.txt.*")))

    # 2. rbw missing -> deferred/rbw_missing with unlock hint.
    with ReconcileEnv("dotfiles-sec-norbw-") as env:
        env.write_cfg(secret_cfg)
        _, p = env.run_json(["--domain", "secrets"], env=env.env(include_sys_path=False))
        assert p["domains"]["secrets"]["reason"] == "rbw_missing", p
        assert p["domains"]["secrets"]["retry_hint"] == "Run `rbw unlock && dotfiles sync` after mise installs rbw"

    # 3. Symlinked parent directory & symlinked target file rejected fail-closed without writing outside $HOME.
    with ReconcileEnv("dotfiles-sec-sym-") as env:
        env.write_cfg(secret_cfg)
        env.stub_rbw()
        env.stub_age_keygen()
        outside_dir = env.home / "outside-dir"
        outside_dir.mkdir()
        (env.home / ".config/chezmoi").symlink_to(outside_dir)
        r_par, p_par = env.run_json(["--domain", "secrets"], check=False)
        assert r_par.returncode == 1 and p_par["domains"]["secrets"]["reason"] == "unsafe_identity_path"
        assert list(outside_dir.iterdir()) == []

        (env.home / ".config/chezmoi").unlink()
        (env.home / ".config/chezmoi").mkdir(parents=True)
        outside_key = env.home / "outside-key.txt"
        outside_key.write_text("AGE-SECRET-KEY-1OUTSIDE\n", encoding="utf-8")
        (env.home / ".config/chezmoi/key.txt").symlink_to(outside_key)
        r_file, p_file = env.run_json(["--domain", "secrets"], check=False)
        assert r_file.returncode == 1 and p_file["domains"]["secrets"]["reason"] == "unsafe_identity_path"

    # 4. Missing age-keygen defers fail-closed before invoking `rbw get` (never installs unverified key).
    with ReconcileEnv("dotfiles-sec-nokg-") as env:
        env.write_cfg(secret_cfg)
        rbw_log = env.home / "rbw.log"
        env.stub_cmd(
            "rbw",
            f'printf "%s\\n" "$*" >> "{rbw_log}"\n'
            'if [ "$1" = "unlocked" ]; then exit 0; fi\n'
            'if [ "$1" = "get" ]; then printf "AGE-SECRET-KEY-1TEST\\n"; exit 0; fi\nexit 1',
        )
        _, p = env.run_json(["--domain", "secrets"], env=env.env(include_sys_path=False))
        assert p["status"] == "deferred" and p["domains"]["secrets"]["reason"] == "age_keygen_missing", p
        assert not (env.home / ".config/chezmoi/key.txt").exists()
        assert rbw_log.read_text(encoding="utf-8").splitlines() == ["unlocked"]

    # 5. DOTFILES_SYNC_KEYLESS=1 under --trigger sync tightens existing 0775 parent to 0700,
    #    forwards bitwardenField to `rbw get --field`, replaces 0-byte key with 0600 key, & defers apply.
    with ReconcileEnv("dotfiles-sec-keyless-") as env:
        field_cfg = {
            **secret_cfg,
            "secrets": {**secret_cfg["secrets"], "bitwardenField": "private_key"},
        }
        env.write_cfg(field_cfg)
        rbw_log = env.home / "rbw-field.log"
        env.stub_cmd(
            "rbw",
            f'printf "%s\\n" "$*" >> "{rbw_log}"\n'
            'if [ "$1" = "unlocked" ]; then exit 0; fi\n'
            'if [ "$1" = "get" ]; then printf "AGE-SECRET-KEY-1TEST\\n"; exit 0; fi\nexit 1',
        )
        env.stub_age_keygen()
        chez_dir = env.home / ".config/chezmoi"
        chez_dir.mkdir(parents=True, exist_ok=True)
        chez_dir.chmod(0o775)
        key_path = chez_dir / "key.txt"
        key_path.write_bytes(b"")
        _, p = env.run_json(["--trigger", "sync", "--domain", "secrets"], env=env.env(DOTFILES_SYNC_KEYLESS="1"))
        assert p["status"] == "deferred" and p["domains"]["secrets"]["reason"] == "key_installed_apply_pending", p
        assert (chez_dir.stat().st_mode & 0o777) == 0o700, oct(chez_dir.stat().st_mode)
        assert key_path.is_file() and (key_path.stat().st_mode & 0o777) == 0o600
        assert "AGE-SECRET-KEY-1TEST" in key_path.read_text(encoding="utf-8")
        assert rbw_log.read_text(encoding="utf-8").splitlines() == [
            "unlocked",
            "get --field private_key chezmoi age identity",
        ]

    # 6. Concurrent key installation no-clobber race preserves winner without leaking temp files.
    with ReconcileEnv("dotfiles-sec-race-") as env:
        env.write_cfg(secret_cfg)
        env.stub_rbw(key="AGE-SECRET-KEY-1LOSER")
        k6 = env.home / ".config/chezmoi/key.txt"
        env.stub_age_keygen(extra_sh=f'printf "AGE-SECRET-KEY-1CONCURRENT-WINNER\\n" > "{k6}"\nchmod 600 "{k6}"')
        _, p = env.run_json(["--domain", "secrets"])
        assert p["status"] == "ok" and k6.read_text(encoding="utf-8") == "AGE-SECRET-KEY-1CONCURRENT-WINNER\n"
        assert not list((env.home / ".config/chezmoi").glob(".key.txt.*"))


# --- 3. Toolchain, Pixi/Mise Handoff & Shadow Cleanup -------------------------------------------


def _setup_pixi_fixture(env: ReconcileEnv, mise_bins: dict[str, str], *, packages: list[str] | None = None) -> dict[str, str]:
    pixi = env.home / ".pixi"
    (pixi / "bin").mkdir(parents=True, exist_ok=True)
    (pixi / "manifests").mkdir(exist_ok=True)
    (pixi / "manifests/pixi-global.toml").write_text("[envs.mise]\n", encoding="utf-8")
    (env.home / ".local/share/mise/shims").mkdir(parents=True, exist_ok=True)
    env.write_cfg({
        "selection": {"packages": ["mise"] if packages is None else packages, "mise": list(mise_bins), "downloads": []},
        "mise_bins": mise_bins,
        "digests": {"mise_config": "new", "pixi_global": "new"},
    })
    env.stub_cmd(
        "pixi",
        'echo "pixi $*" >> "$HOME/calls"\n'
        'if [ -f "$HOME/bootstrap" ]; then /bin/ln -s "$HOME/bootstrap" "$HOME/.pixi/bin/mise"; fi',
        directory=pixi / "bin",
    )
    return {"HOME": str(env.home), "PATH": f"{pixi}/bin:{env.home}/other"}


def test_pixi_cache() -> None:
    with ReconcileEnv() as env:
        link = env.home / ".cache/rattler"
        cache = env.home / "custom cache"
        for path in ("relative", "/tmp/../cache", "/", "/./", "/tmp/\x00cache", 123, False):
            env.write_cfg({"pixi": {"cacheDir": path}})
            result, report = env.run_json(["--domain", "toolchain"], check=False)
            assert result.returncode and "pixi.cacheDir" in report["domains"]["toolchain"]["issues"][0]
        env.write_cfg({"pixi": {"cacheDir": ""}})
        env.run_json(["--domain", "toolchain"])
        assert not link.is_symlink()
        env.write_cfg({"pixi": {"cacheDir": str(cache)}})
        env.run_json(["--domain", "toolchain"])
        assert link.readlink() == cache and cache.is_dir()
        _, result = env.run_json(["--domain", "toolchain"])
        assert not result["actions"]


def test_toolchain_pixi_mise_order_and_guards() -> None:
    # 1. Fresh vs existing mise ordering, chezmoi handoff, idempotency.
    for fresh in (False, True):
        with ReconcileEnv("dotfiles-tc-order-") as env:
            run_env = _setup_pixi_fixture(env, {"chezmoi": "chezmoi"})
            pixi = env.home / ".pixi"
            mise = env.home / "bootstrap" if fresh else pixi / "envs/mise/bin/mise"
            env.stub_cmd(
                mise.name,
                'if [ "$1" = which ] && [ "$2" = chezmoi ]; then\n'
                '  if [ -x "$HOME/.local/share/mise/installs/chezmoi/bin/chezmoi" ]; then echo "$HOME/.local/share/mise/installs/chezmoi/bin/chezmoi"; exit 0; fi\n'
                "  exit 1\nfi\n"
                'echo "mise $*" >> "$HOME/calls"\n'
                'if [ "$1" = reshim ]; then\n'
                '  /bin/mkdir -p "$HOME/.local/share/mise/installs/chezmoi/bin"\n'
                '  /bin/cp "$0" "$HOME/.local/share/mise/installs/chezmoi/bin/chezmoi"\n'
                '  /bin/chmod +x "$HOME/.local/share/mise/installs/chezmoi/bin/chezmoi"\n'
                '  /bin/ln -s "$0" "$HOME/.local/share/mise/shims/chezmoi"\nfi',
                directory=mise.parent,
            )
            if not fresh:
                (pixi / "bin/mise").symlink_to(mise)
                (pixi / "bin/chezmoi").symlink_to(pixi / "bin/pixi")
            env.run_json(["--domain", "toolchain"], env=run_env, with_cfg=False)
            calls = (env.home / "calls").read_text().splitlines()
            assert (env.home / ".local/share/mise/shims/chezmoi").is_file() and calls.count("pixi global sync") == 1, calls
            assert (calls[0:2] == ["pixi global sync", "mise install"]) if fresh else (calls[0] == "mise install" and calls[-2:] == ["mise reshim", "pixi global sync"]), calls

            state = env.read_state()
            expected = dict(state["domains"]["toolchain"]["state"]["digests"])
            env.run_json(["--domain", "toolchain"], env=run_env, with_cfg=False)
            assert env.read_state()["domains"]["toolchain"]["state"]["digests"] == expected
            assert (env.home / "calls").read_text().splitlines() == calls

    # 2. Failed mise, failed reshim, stale shim, and missing pixi/bin/mise all defer pixi migration.
    with ReconcileEnv("dotfiles-tc-defer-") as env:
        run_env = _setup_pixi_fixture(env, {"codespell": "codespell", "huggingface-hub": "hf"})
        pixi = env.home / ".pixi"
        (pixi / "bin/codespell").symlink_to(pixi / "bin/pixi")
        (pixi / "envs/huggingface_hub").mkdir(parents=True)

        # Missing pixi/bin/mise still blocks pixi global sync while migrated tools lack mise shims.
        r_nomise, _ = env.run_json(["--domain", "toolchain"], env=run_env, check=False, with_cfg=False)
        assert r_nomise.returncode == 1 and not (env.home / "calls").exists()

        # Failing mise & failing reshim defer pixi sync.
        env.stub_cmd("mise", "exit 1", directory=pixi / "bin")
        r_fail, p_fail = env.run_json(["--domain", "toolchain"], env=run_env, check=False, with_cfg=False)
        assert r_fail.returncode == 1 and "codespell, huggingface-hub" in r_fail.stdout and not (env.home / "calls").exists()
        assert "pixi_global" not in p_fail["domains"]["toolchain"]["state"]["digests"]

        env.stub_cmd("mise", 'if [ "$1" = reshim ]; then exit 1; fi\nexit 0', directory=pixi / "bin")
        _, p_dry = env.run_json(["--domain", "toolchain", "--dry-run"], env=run_env, with_cfg=False)
        assert "pixi global sync" in p_dry["actions"]
        assert env.run(["--domain", "toolchain", "--json"], env=run_env, check=False, with_cfg=False).returncode == 1
        assert not (env.home / "calls").exists()

        # Stale shim without live `mise which` still blocks pixi sync.
        env.stub_cmd("mise", "exit 1", directory=pixi / "bin")
        for name in ("codespell", "hf"):
            (env.home / ".local/share/mise/shims" / name).symlink_to(pixi / "bin/mise")
        assert env.run(["--domain", "toolchain", "--json"], env=run_env, check=False, with_cfg=False).returncode == 1
        assert not (env.home / "calls").exists()

        # Once `mise which` resolves real binaries, pixi runs even if unrelated mise install fails.
        inst_bin = env.home / ".local/share/mise/installs/bin"
        inst_bin.mkdir(parents=True)
        for name in ("codespell", "hf"):
            env.stub_cmd(name, "exit 0", directory=inst_bin)
        env.stub_cmd(
            "mise",
            'if [ "$1" = which ] && [ -x "$HOME/.local/share/mise/installs/bin/$2" ]; then echo "$HOME/.local/share/mise/installs/bin/$2"; exit 0; fi\nexit 1',
            directory=pixi / "bin",
        )
        r_done = env.run(["--domain", "toolchain", "--json"], env=run_env, check=False, with_cfg=False)
        assert r_done.returncode == 1 and (env.home / "calls").read_text() == "pixi global sync\n"

    # 3. Pixi refuses to drop [envs.chezmoi] without an independent chezmoi replacement.
    with ReconcileEnv("dotfiles-tc-chezmoi-") as env:
        run_env = _setup_pixi_fixture(env, {})
        pixi_bin = env.home / ".pixi/bin"
        (pixi_bin / "chezmoi").symlink_to(pixi_bin / "pixi")
        (env.home / ".local/bin").mkdir(parents=True)
        (env.home / ".local/bin/chezmoi").symlink_to(pixi_bin / "chezmoi")
        other = env.home / "other/chezmoi"
        other.parent.mkdir()
        other.write_text("#!/bin/sh\n")
        r1 = env.run(["--domain", "toolchain", "--json"], env=run_env, check=False, with_cfg=False)
        assert r1.returncode == 1 and "refusing pixi global sync" in r1.stdout and not (env.home / "calls").exists()

        # Shim into pixi's mise env cannot stand in if [envs.mise] is also dropped.
        mise_real = env.stub_cmd("mise", "exit 0", directory=env.home / ".pixi/envs/mise/bin")
        shim = env.home / ".local/share/mise/shims/chezmoi"
        shim.symlink_to(mise_real)
        manifest = env.home / ".pixi/manifests/pixi-global.toml"
        manifest.write_text("[envs.git]\n", encoding="utf-8")
        r2 = env.run(["--domain", "toolchain", "--json"], env=run_env, check=False, with_cfg=False)
        assert r2.returncode == 1 and "refusing pixi global sync" in r2.stdout

        manifest.write_text("[envs.mise]\n", encoding="utf-8")
        shim.unlink()
        other.chmod(0o755)
        env.run(["--domain", "toolchain", "--json"], env=run_env, with_cfg=False)
        assert (env.home / "calls").read_text() == "pixi global sync\n"

    # 4. Pixi self-heals missing pixi_home/bin/mise (even with converged receipt & broken PATH mise);
    #    --verbose reshim failure has no AttributeError and persists mise.ok=False; mise ls error fails domain.
    with ReconcileEnv("dotfiles-tc-heal-") as env:
        pixi = env.home / ".pixi"
        (pixi / "bin").mkdir(parents=True)
        (pixi / "manifests").mkdir()
        (pixi / "manifests/pixi-global.toml").write_text("[envs.mise]\n", encoding="utf-8")
        (env.home / ".local/share/mise/shims").mkdir(parents=True)
        calls_log = env.home / "calls.log"
        mise_mode = env.home / "mise.mode"
        mise_mode.write_text("ok", encoding="utf-8")
        good_mise = env.stub_cmd(
            "good-mise",
            f'echo "good-mise $*" >> "{calls_log}"\n'
            f'mode=$(cat "{mise_mode}")\n'
            'if [ "$1" = "ls" ] && [ "$mode" = "ls-fail" ]; then echo "ls broken" >&2; exit 2; fi\n'
            'if [ "$1" = "reshim" ] && [ "$mode" = "reshim-fail" ]; then echo "reshim broken" >&2; exit 1; fi\n'
            'if [ "$1" = "reshim" ]; then printf "#!/bin/sh\\nexit 0\\n" > "$HOME/.local/share/mise/shims/rg"; chmod +x "$HOME/.local/share/mise/shims/rg"; fi\n'
            "exit 0",
            directory=env.home,
        )
        env.stub_cmd("pixi", f'echo "pixi $*" >> "{calls_log}"\ncp "{good_mise}" "$HOME/.pixi/bin/mise"\nchmod +x "$HOME/.pixi/bin/mise"\nexit 0', directory=pixi / "bin")
        bad_path = env.home / "bad-path"
        env.stub_cmd("mise", "echo broken-path-mise >&2\nexit 1", directory=bad_path)
        env.write_cfg({
            "selection": {"packages": ["mise"], "mise": ["ripgrep"], "downloads": []},
            "mise_bins": {"ripgrep": "rg"},
            "digests": {"pixi_global": "p1", "mise_config": "m1"},
        })
        tc_env = env.env(path_prefix=[str(pixi / "bin"), str(bad_path)])

        _, r1 = env.run_json(["--domain", "toolchain"], env=tc_env)
        assert r1["status"] == "ok" and (pixi / "bin/mise").is_file()

        # Delete ~/.pixi/bin/mise with broken mise on PATH -> Pixi self-heals despite ok receipt.
        (pixi / "bin/mise").unlink()
        calls_log.write_text("", encoding="utf-8")
        _, r2 = env.run_json(["--domain", "toolchain"], env=tc_env)
        assert r2["status"] == "ok" and (pixi / "bin/mise").is_file()
        assert calls_log.read_text(encoding="utf-8").splitlines()[0] == "pixi global sync"

        # --verbose failing reshim: no Traceback/AttributeError, persists mise.ok=False, retries next run.
        env.write_cfg({
            "selection": {"packages": ["mise"], "mise": ["ripgrep"], "downloads": []},
            "mise_bins": {"ripgrep": "rg"},
            "digests": {"pixi_global": "p1", "mise_config": "m2"},
        })
        mise_mode.write_text("reshim-fail", encoding="utf-8")
        r_v = env.run(["--domain", "toolchain", "--verbose"], env=tc_env, check=False)
        assert r_v.returncode == 1 and "Traceback" not in r_v.stderr and "AttributeError" not in r_v.stderr
        assert env.read_state()["domains"]["toolchain"]["state"]["items"]["mise"]["ok"] is False

        mise_mode.write_text("ok", encoding="utf-8")
        calls_log.write_text("", encoding="utf-8")
        _, r_retry = env.run_json(["--domain", "toolchain"], env=tc_env)
        assert r_retry["status"] == "ok" and "good-mise install" in calls_log.read_text(encoding="utf-8").splitlines()

        # mise ls --missing failure returns error.
        env.write_cfg({
            "selection": {"packages": ["mise"], "mise": ["ripgrep"], "downloads": []},
            "mise_bins": {"ripgrep": "rg"},
            "digests": {"pixi_global": "p1", "mise_config": "m3"},
        })
        mise_mode.write_text("ls-fail", encoding="utf-8")
        r_ls, p_ls = env.run_json(["--domain", "toolchain"], env=tc_env, check=False)
        assert r_ls.returncode == 1 and any("mise ls --missing failed" in i for i in p_ls["domains"]["toolchain"]["issues"])


def test_mise_self_upgrade_prune() -> None:
    for target in ("0.20.0", "0.19.0"):
        with ReconcileEnv() as env:
            runtime = env.home / ".local/share/mise/installs/github-xiaosq2000-dotfiles/0.19.0/libexec/dotfiles"
            env.stub_fetch(
                'import sys\nfrom pathlib import Path\n'
                'with (Path.home() / "calls").open("a") as log:\n    print("fetch", *sys.argv[1:], file=log)',
                runtime=runtime,
            )
            (runtime / "RUNTIME_VERSION").write_text("0.19.0\n")
            env.stub_mise(body='[ "$(umask)" = 0022 ] || exit 1\necho "mise $*" >> "$HOME/calls"')
            env.write_cfg({
                "dotfiles_version": target,
                "selection": {"mise": ["dotfiles"], "downloads": ["example"]},
                "digests": {"mise_config": "m1", "downloads": "d1"},
            })
            previous = os.umask(0o002)
            try:
                env.run_json(["--domain", "toolchain"])
            finally:
                os.umask(previous)
            calls = (env.home / "calls").read_text().splitlines()
            expected = ["mise install"]
            if target == "0.19.0":
                expected.append("mise prune --yes")
            assert calls == [*expected, "mise ls --global --missing --no-header", "mise reshim", "fetch sync"], calls


def test_toolchain_fetch_handoff_shadow_and_no_externals() -> None:
    # 1. Shadow fetch cleanup, fail-closed missing mise, traversal protection, and Fetch handoff guard.
    with ReconcileEnv("dotfiles-tc-shadow-") as env:
        fetch_bin = env.home / ".local/opt/dotfiles/bin"
        fetch_bin.mkdir(parents=True)
        agy_shadow = fetch_bin / "agy"
        agy_shadow.symlink_to("../agy/current/antigravity")
        manual_df = env.stub_cmd("dotfiles", "exit 0", directory=fetch_bin)

        state_dir = env.home / ".local/state/dotfiles"
        state_dir.mkdir(parents=True)

        env.write_cfg({"bundles": ["core", "dev"], "selection": {"packages": [], "mise": [], "downloads": []}, "mise_bins": {"agy": "agy", "dotfiles": "dotfiles"}, "pixi": {}})
        (env.home / ".agents/skills").mkdir(parents=True)

        # Kept before shim exists AND kept when shim exists without live mise (fail-closed).
        env.run(["--trigger", "manual", "--no-sudo"])
        assert agy_shadow.is_symlink()
        shims = env.home / ".local/share/mise/shims"
        env.stub_cmd("agy", "exit 0", directory=shims)
        env.run(["--trigger", "manual", "--no-sudo"])
        assert agy_shadow.is_symlink()

        # Removed once live mise which resolves independent binary; manual file kept.
        real_agy = env.stub_cmd("agy", "exit 0", directory=env.home / ".local/share/mise/installs/agy/bin")
        env.stub_mise(which_map={"agy": real_agy})
        env.run(["--trigger", "manual", "--no-sudo"])
        assert not agy_shadow.is_symlink() and manual_df.is_file() and env.state_path.is_file()

        # Escaping / non-fetch shadow symlinks are NEVER removed even with live mise.
        for target_dir, rel in (
            (env.home / ".local/opt/manual", "../../manual/agy"),
            (env.home / ".local/opt/dotfiles/manual", "../manual/agy"),
            (env.home / ".local/opt/dotfiles/selected/current", "../old/../selected/current/agy"),
        ):
            env.stub_cmd("agy", "exit 0", directory=target_dir)
            agy_shadow.symlink_to(rel)
            env.run_json(["--domain", "toolchain"])
            assert agy_shadow.is_symlink() and os.readlink(agy_shadow) == rel
            agy_shadow.unlink()

        # Fetch handoff guard: reshim failure, mise exit 0 without shim, stale shim, and failed fetch all protect shadow.
        agy_shadow.symlink_to("../agy/current/antigravity")
        (shims / "agy").unlink()
        (state_dir / "downloads.lock.json").write_text(json.dumps({"resources": {"agy": {"version": "1.5.28"}}}))
        fetch_marker = env.home / "fetch-ran"
        fake_fetch = env.stub_fetch(f'from pathlib import Path\nPath({str(fetch_marker)!r}).touch()')
        env.write_cfg({"bundles": ["core", "dev"], "selection": {"packages": [], "mise": ["agy"], "downloads": []}, "mise_bins": {"agy": "agy"}, "digests": {"mise_config": "m1", "downloads": "d1"}})

        for mise_body, create_shim in (
            ('if [ "$1" = "reshim" ]; then echo "reshim boom" >&2; exit 1; fi\nexit 0', False),
            ("exit 0", False),
            ('if [ "$1" = "which" ]; then exit 1; fi\nexit 0', True),
        ):
            if create_shim:
                env.stub_cmd("agy", "exit 0", directory=shims)
            env.stub_mise(body=mise_body)
            r, p = env.run_json(["--domain", "toolchain"], check=False)
            assert r.returncode == 1 and any("deferred fetch sync" in i for i in p["domains"]["toolchain"]["issues"]), p
            assert not fetch_marker.exists() and agy_shadow.is_symlink()

        # Failed dotfiles-fetch sync itself preserves shadow symlink even when `mise which` succeeds.
        env.stub_mise(body=f'if [ "$1" = "which" ] && [ "$2" = "agy" ]; then echo "{real_agy}"; exit 0; fi\nexit 0')
        fake_fetch.write_text('#!/usr/bin/env python3\nimport sys\nprint("fetch boom", file=sys.stderr)\nsys.exit(1)\n')
        assert env.run(["--domain", "toolchain", "--json"], check=False).returncode == 1
        assert agy_shadow.is_symlink()

    # 2. --no-externals per-item receipts: converged pixi/mise/sheldon do not re-run across consecutive calls.
    with ReconcileEnv("dotfiles-tc-noext-") as env:
        calls_log = env.home / "calls.log"
        (env.home / ".pixi/manifests").mkdir(parents=True)
        (env.home / ".pixi/manifests/pixi-global.toml").write_text("[envs.git]\n", encoding="utf-8")
        env.stub_cmd("pixi", f'echo "pixi $*" >> "{calls_log}"\nmkdir -p "$HOME/.pixi/envs/git"\nexit 0')
        env.stub_cmd(
            "mise",
            f'echo "mise $*" >> "{calls_log}"\n'
            'if [ "$1" = "install" ]; then\n'
            '  mkdir -p "$HOME/.local/share/mise/shims"\n'
            f'  printf "#!/bin/sh\\nexec \\"{env.stubs}/sheldon\\" \\"\\$@\\"\\n" > "$HOME/.local/share/mise/shims/sheldon"\n'
            '  printf "#!/bin/sh\\nexit 0\\n" > "$HOME/.local/share/mise/shims/rg"\n'
            '  chmod +x "$HOME/.local/share/mise/shims/sheldon" "$HOME/.local/share/mise/shims/rg"\nfi\nexit 0',
        )
        env.stub_cmd("sheldon", f'echo "sheldon $*" >> "{calls_log}"\nmkdir -p "$XDG_DATA_HOME/sheldon"\nprintf "plugins = []\\n" > "$XDG_DATA_HOME/sheldon/plugins.lock"\nexit 0')
        env.stub_fetch(
            f'import sys\nwith open({str(calls_log)!r}, "a", encoding="utf-8") as fh: fh.write("fetch " + " ".join(sys.argv[1:]) + "\\n")'
        )
        env.write_cfg({
            "selection": {"packages": ["git"], "mise": ["sheldon", "ripgrep"], "downloads": ["kitty"]},
            "mise_bins": {"sheldon": "sheldon", "ripgrep": "rg"},
            "digests": {"pixi_global": "p1", "mise_config": "m1", "sheldon_plugins": "s1", "downloads": "d1"},
        })

        _, r1 = env.run_json(["--domain", "toolchain", "--no-externals"])
        assert r1["status"] == "deferred" and r1["domains"]["toolchain"]["reason"] == "externals_disabled"
        items1 = r1["domains"]["toolchain"]["state"]["items"]
        assert items1["pixi"]["ok"] and items1["mise"]["ok"] and items1["sheldon"]["ok"] and items1["fetch"]["status"] == "deferred"

        calls_log.write_text("", encoding="utf-8")
        _, r2 = env.run_json(["--domain", "toolchain", "--no-externals"])
        assert r2["status"] == "deferred" and r2["actions"] == [] and calls_log.read_text().strip() == ""

        _, r3 = env.run_json(["--domain", "toolchain"])
        assert r3["status"] == "ok" and calls_log.read_text().splitlines() == ["fetch sync"]

        calls_log.write_text("", encoding="utf-8")
        _, r4 = env.run_json(["--domain", "toolchain", "--no-externals"])
        assert r4["status"] == "ok" and calls_log.read_text().strip() == ""


# --- 4. Handoff Contracts & APT Consumer Continuity ---------------------------------------------


def test_handoff_apt_and_direct_contracts() -> None:
    from reconcile.handoff import (
        HandoffDecision,
        RemovalIntent,
        evaluate_service_handoff,
        verify_apt_replacement,
        verify_independent_replacement,
    )
    from reconcile.system import INITRAMFS_PREFIXES

    assert INITRAMFS_PREFIXES == ("/etc/udev/rules.d/", "/etc/modprobe.d/", "/etc/dracut.conf.d/", "/etc/initramfs-tools/")
    assert evaluate_service_handoff("example.service", selected=False, previously_managed=True, companion_owner="net") == HandoffDecision(False, RemovalIntent.TRANSFER, "companion_owned", "net")
    assert evaluate_service_handoff("example.service", selected=False, previously_managed=True, companion_owner=None) == HandoffDecision(True, RemovalIntent.DESELECT, "deselected")
    assert evaluate_service_handoff("example.service", selected=False, previously_managed=False, companion_owner=None) == HandoffDecision(False, RemovalIntent.DESELECT, "not_retirable")
    assert evaluate_service_handoff("example.service", selected=True, previously_managed=True, companion_owner=None) == HandoffDecision(False, RemovalIntent.DESELECT, "not_retirable")

    # End-to-end real dotfiles-fetch + APT handoff (unpacked retry, extra_paths continuity, & Fetch->Mise proof).
    with ReconcileEnv("dotfiles-apt-handoff-") as env:
        (env.home / "system").mkdir()
        manifest = env.home / "managed-system-files"
        manifest.write_text("# Managed by dotfiles (chezmoi system/)\n# system-roots: public\n", encoding="utf-8")
        manifest.chmod(0o644)
        config, state, store, fonts = (
            env.home / ".config/dotfiles",
            env.home / ".local/state/dotfiles",
            env.home / ".local/opt/dotfiles",
            env.home / ".local/share/fonts/dotfiles",
        )
        fetch = RECONCILE.with_name("dotfiles-fetch")
        for p in (config, state, store / "zotero/current", store / "bin", fonts / "inter"):
            p.mkdir(parents=True, exist_ok=True)
        old_zot = store / "zotero/current/zotero"
        old_zot.write_text("old-zotero")
        (store / "bin/zotero").symlink_to("../zotero/current/zotero")
        (fonts / "inter/Inter.otf").write_text("old-font")
        other_font = fonts / "unmanaged.ttf"
        other_font.write_text("manual")
        lock = state / "downloads.lock.json"
        lock.write_text(json.dumps({"resources": {"inter": {"version": "1"}, "zotero": {"version": "1", "bin": ["zotero"]}}}))

        zot_bin, zot_desktop, inter_font = env.home / "usr/bin/zotero", env.home / "usr/share/applications/zotero.desktop", env.home / "usr/share/fonts/Inter.otf"
        replacements = {
            "inter": {"package": "fonts-inter", "path": str(inter_font)},
            "zotero": {"package": "zotero", "path": str(zot_bin), "extra_paths": [str(zot_desktop)]},
        }
        (config / "downloads.json").write_text(json.dumps({"platform": "linux-amd64", "resources": {}, "system_replacements": replacements}))
        packages = {
            "fonts-inter": {"probe": [str(inter_font)], "apt": ["fonts-inter"], "replaces_download": "inter"},
            "zotero": {"probe": [str(zot_bin)], "apt": ["zotero"], "replaces_download": "zotero"},
        }
        env.write_cfg({
            "target": "test",
            "kind": "host",
            "host": "test",
            "bundles": [],
            "source_dir": str(env.home),
            "manage_system": True,
            "system_policy": {"manifest_path": str(manifest)},
            "selection": {"system_packages": list(packages)},
            "system_packages": packages,
            "digests": {"downloads": "unchanged"},
        })
        env.stub_cmd("fc-cache", "exit 0")
        env.stub_cmd(
            "sudo",
            'case "$*" in\n  "-n true") exit 0;;\n  "-n env DEBIAN_FRONTEND=noninteractive apt-get "*) shift 4; exec "$HOME/stubs/apt-get" "$@";;\n  *) exit 99;;\nesac',
        )
        env.stub_cmd(
            "dpkg-query",
            'format=$2; shift 2\nfor pkg do\n  [ -f "$HOME/$pkg.status" ] || continue\n  case "$format" in *Package*) printf "%s\\t" "$pkg";; esac\n  cat "$HOME/$pkg.status"\ndone',
        )
        env.stub_cmd(
            "apt-get",
            '[ "$1" = update ] && exit 0\nfor pkg do :; done\ncase "$pkg" in\n'
            '  fonts-inter) mkdir -p "$HOME/usr/share/fonts"; touch "$HOME/usr/share/fonts/Inter.otf";;\n'
            '  zotero) mkdir -p "$HOME/usr/bin"; touch "$HOME/usr/bin/zotero"; chmod +x "$HOME/usr/bin/zotero"; if [ ! -e "$HOME/retry" ]; then echo unpacked > "$HOME/zotero.status"; exit 1; fi;;\n'
            '  *) exit 99;;\nesac\necho installed > "$HOME/$pkg.status"',
        )
        args = ["--domain", "system", "--domain", "toolchain"]
        _, skipped = env.run_json([*args, "--no-sudo"])
        assert skipped["status"] == "deferred" and old_zot.exists() and (fonts / "inter").exists()

        # Unpacked zotero fails & stays even when ALL replacement paths exist; fonts-inter completes & cleans up.
        zot_desktop.parent.mkdir(parents=True, exist_ok=True)
        zot_desktop.write_text("[Desktop Entry]\nExec=/usr/bin/zotero\n")
        r_fail, _ = env.run_json(args, check=False)
        assert r_fail.returncode == 1 and old_zot.exists() and (store / "bin/zotero").is_symlink() and not (fonts / "inter").exists()
        assert set(json.loads(lock.read_text())["resources"]) == {"zotero"}
        assert "waiting for system package" in subprocess.check_output([sys.executable, str(fetch), "status"], text=True, env=env.env())

        # Installed zotero WITHOUT zotero.desktop (extra_paths) still keeps Fetch copy, bin symlink, and lock entry.
        zot_desktop.unlink()
        (env.home / "retry").touch()
        _, r_no_desktop = env.run_json(args)
        assert r_no_desktop["status"] == "ok" and old_zot.is_file() and (store / "bin/zotero").is_symlink()
        assert set(json.loads(lock.read_text())["resources"]) == {"zotero"}

        # Adding zotero.desktop retires Fetch copy cleanly (even with unchanged downloads digest), keeping unmanaged font.
        zot_desktop.write_text("[Desktop Entry]\nExec=/usr/bin/zotero\n")
        _, r_done = env.run_json(args)
        assert r_done["status"] == "ok" and not (store / "zotero").exists() and not (store / "bin/zotero").is_symlink()
        assert json.loads(lock.read_text())["resources"] == {} and other_font.read_text() == "manual"
        _, r_noop = env.run_json(args)
        assert not r_noop["actions"]

        # Fetch->Mise proof: dependent symlink, non-executable shim, and absent mise all block prune; live mise allows it.
        shims = env.home / ".local/share/mise/shims"
        shims.mkdir(parents=True)
        demo_old = env.stub_cmd("demo", "exit 0", directory=store / "demo/current")
        (store / "bin/demo").symlink_to("../demo/current/demo")
        lock.write_text(json.dumps({"resources": {"demo": {"version": "1", "bin": ["demo"]}}}))
        env.write_cfg({"bundles": [], "selection": {"packages": [], "mise": [], "downloads": []}, "mise_bins": {"demo": "demo"}, "digests": {"downloads": "d2"}})
        (shims / "demo").symlink_to(demo_old)
        assert env.run(["--domain", "toolchain", "--json"], check=False).returncode == 1 and demo_old.is_file()
        (shims / "demo").unlink()
        (shims / "demo").write_text("#!/bin/sh\nexit 0\n")
        (shims / "demo").chmod(0o644)
        assert env.run(["--domain", "toolchain", "--json"], check=False).returncode == 1
        (shims / "demo").chmod(0o755)
        assert env.run(["--domain", "toolchain", "--json"], check=False).returncode == 1
        real_demo = env.stub_cmd("demo", "exit 0", directory=env.home / ".local/share/mise/installs/demo/bin")
        env.stub_mise(which_map={"demo": real_demo})
        env.run_json(["--domain", "toolchain"])
        assert not (store / "demo").exists() and not (store / "bin/demo").is_symlink()

    # Direct unit tests: verify_apt_replacement forbidden symlinks & verify_independent_replacement allowed_roots.
    with ReconcileEnv("dotfiles-handoff-unit-") as env:
        env.stub_cmd("dpkg-query", "echo installed")
        fetch_zot = env.stub_cmd("zotero", "exit 0", directory=env.home / ".local/opt/dotfiles/zotero/current")
        bad_bin = env.home / "usr/bin/zotero"
        bad_bin.parent.mkdir(parents=True)
        bad_bin.symlink_to(fetch_zot)
        ok_sym, reason_sym = verify_apt_replacement("zotero", bad_bin, executable=True, env=env.env())
        assert not ok_sym and "forbidden" in reason_sym

        real_bin = env.stub_cmd("zotero-real", "exit 0", directory=env.home / "usr/bin")
        fetch_desk = env.home / ".local/opt/dotfiles/zotero/current/zotero.desktop"
        fetch_desk.write_text("[Desktop Entry]\n")
        bad_desk = env.home / "usr/share/applications/zotero.desktop"
        bad_desk.parent.mkdir(parents=True)
        bad_desk.symlink_to(fetch_desk)
        ok_ex, reason_ex = verify_apt_replacement("zotero", real_bin, executable=True, extra_paths=(bad_desk,), env=env.env())
        assert not ok_ex and "forbidden" in reason_ex

        old_f = env.home / ".local/share/fonts/dotfiles/inter/Inter.ttf"
        old_f.parent.mkdir(parents=True)
        old_f.write_bytes(b"TTF")
        bad_f = env.home / "usr/share/fonts/Inter.ttf"
        bad_f.parent.mkdir(parents=True)
        bad_f.symlink_to(old_f)
        ok_f, reason_f = verify_apt_replacement("fonts-inter", bad_f, executable=False, env=env.env())
        assert not ok_f and "forbidden" in reason_f

        good_desk = env.home / "good.desktop"
        assert not verify_apt_replacement("zotero", real_bin, executable=True, extra_paths=(good_desk,), env=env.env())[0]
        good_desk.write_text("[Desktop Entry]\n")
        assert verify_apt_replacement("zotero", real_bin, executable=True, extra_paths=(good_desk,), env=env.env()) == (True, "installed")
        real_bin.chmod(0o644)
        assert not verify_apt_replacement("zotero", real_bin, executable=True, extra_paths=(good_desk,), env=env.env())[0]

        forbidden = env.home / "old-root"
        allowed = forbidden / "envs/mise"
        mise_b = env.stub_cmd("mise", "exit 0", directory=allowed / "bin")
        ext_b = env.stub_cmd("tool", "exit 0", directory=env.home / "other")
        link_in_old = forbidden / "bin/link-out"
        link_in_old.parent.mkdir(parents=True)
        link_in_old.symlink_to(ext_b)
        assert not verify_independent_replacement(link_in_old, (forbidden,))
        shim = env.home / "shims/tool"
        shim.parent.mkdir(parents=True)
        shim.symlink_to(mise_b)
        assert not verify_independent_replacement(shim, (forbidden,))
        assert verify_independent_replacement(shim, (forbidden,), allowed_roots=(allowed,))

    if chezmoi := shutil.which("chezmoi"):
        with ReconcileEnv() as env:
            rendered_dl = subprocess.check_output(
                [chezmoi, "--source", str(ROOT), "--no-tty", "--override-data", json.dumps({"profile": "desktop", "host": ""}),
                 "execute-template", "--file", str(ROOT / "private_dot_config/dotfiles/downloads.json.tmpl")],
                env=env.env(), text=True,
            )
        dl_obj = json.loads(rendered_dl)
        assert dl_obj["system_replacements"]["zotero"]["extra_paths"] == ["/usr/share/applications/zotero.desktop"]
        assert dl_obj["mise_replacements"].get("agy") == "agy" and dl_obj["mise_replacements"].get("ripgrep") == "rg"


# --- 5. Skills Domain ---------------------------------------------------------------------------


def test_skills_sync_and_cli() -> None:
    with ReconcileEnv("dotfiles-rec-skills-") as env:
        skills_root = env.home / ".agents/skills"
        (skills_root / "alpha").mkdir(parents=True)
        (skills_root / "alpha/SKILL.md").write_text("---\nname: alpha\ndescription: alpha\n---\n")

        # Real minimal venv so `python -I` resolves zotero_mcp while blocking untrusted caller-CWD imports.
        venv = env.home / ".local/share/mise/installs/pypi-zotero-mcp-server/0.18.0/zotero-mcp-server"
        site_pkg = venv / f"lib/python{sys.version_info.major}.{sys.version_info.minor}/site-packages"
        pkg_skill = site_pkg / "zotero_mcp/skills/zotero-cli"
        pkg_skill.mkdir(parents=True)
        (site_pkg / "zotero_mcp/__init__.py").write_text("")
        (pkg_skill / "SKILL.md").write_text("---\nname: zotero-cli\ndescription: v0.18.0\n---\n")
        (venv / "pyvenv.cfg").write_text(f"home = {Path(sys.executable).parent}\ninclude-system-site-packages = false\n")
        (venv / "bin").mkdir(parents=True)
        fake_py = venv / "bin/python"
        fake_py.symlink_to(sys.executable)
        fake_zot = env.stub_cmd("zotero-mcp", "", shebang=f"#!{fake_py}", directory=venv / "bin")
        env.stub_mise(which_map={"zotero-mcp": fake_zot})

        untrusted_cwd = env.home / "untrusted-project"
        untrusted_cwd.mkdir()
        pwn_marker = env.home / "pwned.txt"
        (untrusted_cwd / "zotero_mcp.py").write_text(f"from pathlib import Path\nPath({str(pwn_marker)!r}).write_text('pwned')\n")

        claude_conflict = env.home / ".claude/skills/alpha"
        claude_conflict.mkdir(parents=True)
        (claude_conflict / "LOCAL.txt").write_text("keep me\n")
        codex_dangling = env.home / ".codex/skills/stale"
        codex_dangling.parent.mkdir(parents=True)
        codex_dangling.symlink_to("../../.agents/skills/removed-skill")
        env.write_cfg({"bundles": ["core", "agents", "desktop"]})

        dry = env.run(["skills", "--dry-run", "--prune"], check=False, cwd=untrusted_cwd)
        assert dry.returncode == 1 and "1 conflict" in dry.stderr and not pwn_marker.exists()
        assert not (skills_root / "zotero-cli").exists() and codex_dangling.is_symlink()

        res = env.run(["skills", "--prune", "--verbose"], check=False, cwd=untrusted_cwd)
        assert res.returncode == 1 and not pwn_marker.exists()
        assert "v0.18.0" in (skills_root / "zotero-cli/SKILL.md").read_text()
        assert (env.home / ".codex/skills/zotero-cli").is_symlink() and (env.home / ".gemini/config/skills/zotero-cli").is_symlink()
        assert not (env.home / ".pi/agent/skills").exists() and (claude_conflict / "LOCAL.txt").read_text() == "keep me\n"
        assert not codex_dangling.is_symlink()

        shutil.rmtree(claude_conflict)
        assert env.run(["skills", "--prune"]).returncode == 0 and (env.home / ".claude/skills/alpha").is_symlink()

        (pkg_skill / "SKILL.md").write_text("---\nname: zotero-cli\ndescription: v0.19.0\n---\n")
        _, p2 = env.run_json(["--trigger", "mise", "--tool", "zotero-mcp-server"])
        assert p2["status"] == "ok" and "v0.19.0" in (skills_root / "zotero-cli/SKILL.md").read_text()

    # Absent ~/.agents/skills succeeds on agents host; dangling symlink or regular file fails closed.
    with ReconcileEnv("dotfiles-rec-skills-miss-") as env:
        env.write_cfg({"bundles": ["core", "agents"]})
        _, ok = env.run_json(["--domain", "skills"])
        assert ok["status"] == "ok"
        bad = env.home / ".agents/skills"
        bad.parent.mkdir(parents=True)
        bad.symlink_to(env.home / "does-not-exist")
        assert env.run(["--domain", "skills", "--json"], check=False).returncode == 1
        bad.unlink()
        bad.write_text("not a dir\n")
        assert env.run(["--domain", "skills", "--json"], check=False).returncode == 1


# --- 6. Integrations Domain ---------------------------------------------------------------------


def test_integrations_pnpm_herdr_git_and_zotero_isolation() -> None:
    git_bin = shutil.which("git")
    with ReconcileEnv("dotfiles-rec-int-") as env:
        active_log, pnpm_mode, herdr_mode = env.home / "active.log", env.home / "pnpm.mode", env.home / "herdr.mode"
        pnpm_mode.write_text("ok")
        herdr_mode.write_text("ok")
        pnpm_root = env.home / ".local/share/pnpm/global/5"
        env.stub_cmd(
            "pnpm",
            f'echo "$DOTFILES_RECONCILE_ACTIVE" >> "{active_log}"\n'
            f'm=$(cat "{pnpm_mode}")\n'
            'if [ "$m" = "root17" ] && [ "$1" = "root" ] && [ "$2" = "--global" ]; then echo "root failed" >&2; exit 17; fi\n'
            'if [ "$m" = "fail" ]; then echo "pnpm broken" >&2; exit 1; fi\n'
            f'if [ "$1" = "root" ]; then echo "{pnpm_root}"; fi\nexit 0',
        )
        env.stub_cmd("herdr", f'if [ "$(cat "{herdr_mode}")" = "fail" ]; then echo "herdr broken" >&2; exit 1; fi\nexit 0')
        plug = env.home / ".local/libexec/dotfiles/herdr-nav-plugin/herdr-plugin.toml"
        plug.parent.mkdir(parents=True)
        plug.write_text('id = "nav"\nversion = "1"\n')

        env.write_cfg({
            "bundles": ["core", "dev", "desktop"],
            "selection": {"mise": ["pnpm", "herdr"]},
            "herdr_plugin_manifest": {"id": "nav", "version": "1", "actions": [], "panes": []},
        })

        # 1. Full run configures pnpm hoisted store, propagates DOTFILES_RECONCILE_ACTIVE=1, defers missing Zotero.
        _, r_full = env.run_json(["--domain", "integrations"])
        assert r_full["status"] == "deferred" and r_full["domains"]["integrations"]["reason"] == "zotero_profile_missing"
        assert (pnpm_root / "pnpm-workspace.yaml").read_text() == "nodeLinker: hoisted\n"
        assert set(active_log.read_text().splitlines()) == {"1"}

        # 2. Scoped upgrade returns ok in stdout while preserving Zotero deferral on disk; error->fix restores Zotero deferral.
        _, r_up = env.run_json(["--trigger", "upgrade", "--layers", "mise"])
        assert r_up["status"] == "ok" and env.read_state()["domains"]["integrations"]["reason"] == "zotero_profile_missing"

        pnpm_mode.write_text("root17")
        r_17, p_17 = env.run_json(["--trigger", "upgrade", "--layers", "mise", "--domain", "integrations"], check=False)
        assert r_17.returncode == 1 and "pnpm root --global" in "\n".join(p_17["domains"]["integrations"]["issues"])
        assert "17" in "\n".join(p_17["domains"]["integrations"]["issues"])
        assert env.read_state()["domains"]["integrations"]["status"] == "error"

        pnpm_mode.write_text("ok")
        _, r_rec = env.run_json(["--trigger", "upgrade", "--layers", "mise"])
        assert r_rec["status"] == "ok"
        restored = env.read_state()["domains"]["integrations"]
        assert restored["status"] == "deferred" and restored["reason"] == "zotero_profile_missing"
        assert restored["retry_hint"] == "Open Zotero once, close it, then run `dotfiles sync`"

        # 3. Fatal herdr failure blocks scoped upgrade ack.
        herdr_mode.write_text("fail")
        r_hf, p_hf = env.run_json(["--trigger", "upgrade", "--layers", "mise"], check=False)
        assert r_hf.returncode == 1 and p_hf["domains"]["integrations"]["status"] == "error"

        # 4. Strict selection.mise gating: unselected broken pnpm ignored on Herdr-only host;
        #    empty herdr_plugin_manifest ignores stale herdr-plugin.toml; missing selected herdr on non-dev errors.
        pnpm_mode.write_text("fail")
        herdr_mode.write_text("ok")
        env.write_cfg({"bundles": ["core", "dev"], "selection": {"mise": ["herdr"]}, "herdr_plugin_manifest": {}})
        _, r_ho = env.run_json(["--domain", "integrations"])
        assert r_ho["status"] == "ok"
        (env.stubs / "herdr").unlink()
        env.write_cfg({"bundles": ["core"], "selection": {"mise": ["herdr"]}})
        assert env.run(["--domain", "integrations", "--json"], check=False).returncode == 1

        # 5. Uncaught exception in scoped integrations persists error while retaining prior Zotero item.
        env.write_state({
            "integrations": {
                "status": "deferred",
                "summary": "Zotero profile unavailable",
                "reason": "zotero_profile_missing",
                "state": {"items": {"zotero": {"status": "deferred", "reason": "zotero_profile_missing", "summary": "Zotero profile unavailable"}}},
            }
        })
        env.write_cfg({"bundles": ["core", "dev", "desktop"], "selection": {"mise": ["pnpm"]}})
        crash_script = (
            "import subprocess, sys\nfrom unittest.mock import patch\n"
            f"sys.path.insert(0, {str(LIBEXEC)!r})\nfrom reconcile import cli\n"
            "with patch.object(cli, 'reconcile_integrations', side_effect=subprocess.TimeoutExpired(['pnpm'], 10)):\n"
            f"    raise SystemExit(cli.main(['--trigger', 'upgrade', '--layers', 'mise', '--domain', 'integrations', '--config', {str(env.cfg_path)!r}, '--json']))\n"
        )
        r_cr = subprocess.run([sys.executable, "-B", "-c", crash_script], env=env.env(), text=True, capture_output=True, check=False)
        assert r_cr.returncode == 1 and json.loads(r_cr.stdout)["status"] == "error"
        saved_cr = env.read_state()["domains"]["integrations"]
        assert saved_cr["status"] == "error" and saved_cr["reason"] == "unhandled_exception"
        assert saved_cr["state"]["items"]["zotero"]["reason"] == "zotero_profile_missing"

        # 5b. Unresolved domain-level errors (both legacy without state.items and crashes retaining prior ok items)
        #     are preserved idempotently across repeated scoped runs.
        env.write_cfg({"bundles": ["core", "dev"], "selection": {"mise": []}})
        env.write_state({"integrations": {"status": "error", "summary": "legacy failure", "issues": ["legacy failure"]}})
        for _ in range(2):
            env.run_json(["--trigger", "mise", "--tool", "pnpm"])
            persisted = env.read_state()["domains"]["integrations"]
            assert persisted["status"] == "error" and persisted["issues"] == ["legacy failure"], persisted

        pnpm_mode.write_text("ok")
        env.write_cfg({"bundles": ["core", "dev"], "selection": {"mise": ["pnpm"]}})
        env.write_state({
            "integrations": {
                "status": "error",
                "summary": "unhandled domain crash",
                "reason": "unhandled_exception",
                "issues": ["unhandled domain crash"],
                "state": {"items": {"zotero": {"status": "ok"}}},
            }
        })
        for _ in range(2):
            env.run_json(["--trigger", "mise", "--tool", "pnpm"])
            persisted_crash = env.read_state()["domains"]["integrations"]
            assert persisted_crash["status"] == "error" and persisted_crash["reason"] == "unhandled_exception", persisted_crash

        # 5c. Zotero --dry-run --no-externals still validates symlinked extensions/ safety.
        shared_zot = env.home / ".config/dotfiles/zotero-user.js"
        shared_zot.parent.mkdir(parents=True, exist_ok=True)
        shared_zot.write_text("// shared zotero prefs\n")
        zot_profile = env.home / ".zotero/zotero/abc.default"
        zot_profile.mkdir(parents=True)
        (env.home / ".zotero/zotero/profiles.ini").write_text("[Profile0]\nName=default\nIsRelative=1\nPath=abc.default\nDefault=1\n")
        (zot_profile / "prefs.js").write_text("// prefs\n")
        ext_target = env.home / "outside-ext"
        ext_target.mkdir()
        (zot_profile / "extensions").symlink_to(ext_target)
        env.write_cfg({
            "bundles": ["core", "desktop"],
            "selection": {"mise": []},
            "zotero_plugins": {"demo@example.org": {"name": "Demo", "repo": "o/r", "asset": "*.xpi"}},
        })
        _, r_zot_dry = env.run_json(["--domain", "integrations", "--dry-run", "--no-externals"])
        assert r_zot_dry["status"] == "deferred" and any("symlinked extensions" in i for i in r_zot_dry["domains"]["integrations"]["issues"]), r_zot_dry

    # 6. Source repo: live chezmoi textconv, global gitconfig --local safety, optional pre-commit, & --unset failure.
    if git_bin:
        with ReconcileEnv("dotfiles-rec-git-") as env:
            repo = env.home / "repo"
            subprocess.run([git_bin, "init", "-q", str(repo)], check=True)
            subprocess.run([git_bin, "-C", str(repo), "config", "diff.age.textconv", "/deleted/chezmoi decrypt"], check=True)
            key = env.home / ".config/chezmoi/key.txt"
            key.parent.mkdir(parents=True)
            key.write_text("AGE-SECRET-KEY-1TEST\n")
            shim = env.stub_cmd("chezmoi", "exit 0", directory=env.home / ".local/share/mise/shims")
            pc_log = env.home / "pre-commit.log"
            env.stub_cmd("pre-commit", f'printf "%s\\n" "$*" >> "{pc_log}"\nexit 0')
            real_git_dir = env.home / "real-git-bin"
            real_git_dir.mkdir()
            (real_git_dir / "git").symlink_to(git_bin)
            env.write_cfg({"working_tree": str(repo), "secrets": {"ageIdentity": ".config/chezmoi/key.txt"}})
            git_env = env.env(path_prefix=[str(real_git_dir)], include_sys_path=False)

            env.run(["--domain", "integrations"], env=git_env)
            assert subprocess.check_output([git_bin, "-C", str(repo), "config", "--get", "diff.age.textconv"], text=True).strip() == f"{shim} decrypt"
            assert not pc_log.exists(), "pre-commit should not run without .pre-commit-config.yaml"

            (repo / ".pre-commit-config.yaml").write_text("repos: []\n")
            # Carbon-4: attached private overlay Git repo also receives pre-push secret hook and pre-commit install.
            priv_repo = env.home / ".local/share/dotfiles-private"
            priv_repo.mkdir(parents=True)
            subprocess.run([git_bin, "init", "-q", str(priv_repo)], check=True)
            priv_hook_src = priv_repo / ".github/scripts/check-secrets.py"
            priv_hook_src.parent.mkdir(parents=True)
            priv_hook_src.write_text("#!/usr/bin/env python3\n")
            priv_hook_src.chmod(0o755)
            env.run(["--domain", "integrations"], env=git_env)
            assert pc_log.read_text().strip() == "install"
            priv_pp = priv_repo / ".git/hooks/pre-push"
            assert priv_pp.is_symlink() and os.readlink(priv_pp) == str(priv_hook_src), priv_pp

            # Global diff.age.textconv does not break --local --unset when identity absent.
            key.unlink()
            subprocess.run([git_bin, "-C", str(repo), "config", "--local", "--unset", "diff.age.textconv"], check=True)
            global_git = env.home / "global.gitconfig"
            global_git.write_text('[diff "age"]\n\ttextconv = chezmoi decrypt\n')
            _, r_gl = env.run_json(["--domain", "integrations"], env={**git_env, "GIT_CONFIG_GLOBAL": str(global_git), "GIT_CONFIG_NOSYSTEM": "1"})
            assert r_gl["status"] == "ok"

            # git config --unset failure returns error.
            env.stub_cmd(
                "git",
                'repo=""\n'
                'prev=""\n'
                'for a in "$@"; do\n'
                '  if [ "$prev" = "-C" ]; then repo="$a"; fi\n'
                '  prev="$a"\n'
                '  if [ "$a" = "--show-toplevel" ]; then echo "$repo"; exit 0; fi\n'
                '  if [ "$a" = "--git-common-dir" ]; then echo "$repo/.git"; exit 0; fi\n'
                '  if [ "$a" = "rev-parse" ]; then rev=1; fi\n'
                '  if [ "$a" = "--get" ]; then echo "chezmoi decrypt"; exit 0; fi\n'
                '  if [ "$a" = "--unset" ]; then echo "cannot lock" >&2; exit 2; fi\n'
                'done\n'
                '[ "${rev:-0}" = "1" ] && echo ".git"\n'
                "exit 0",
            )
            r_un, p_un = env.run_json(["--domain", "integrations"], check=False)
            assert r_un.returncode == 1 and any("unset diff.age.textconv" in i for i in p_un["domains"]["integrations"]["issues"])


# --- 7. User-Services Domain --------------------------------------------------------------------


class NetworkDigestTests(unittest.TestCase):
    def test_vpn_migration_ignores_subscription_order(self) -> None:
        with ReconcileEnv() as env:
            log = env.home / "systemctl.log"
            units = ("vpn@z.service", "vpn@a.service")
            env.stub_systemctl(log=log, list_units=units, active_units=units)
            env.stub_dotfiles()
            env.write_state({"user-services": {"status": "ok", "state": {
                "vpns": ["z", "a"], "digests": {"vpn-unit": "v1", "vpns-config": "a" * 64},
            }}})
            env.write_cfg({"vpns": ["a", "z"], "digests": {"vpn_unit": "v1", "vpns_config": "json:" + "b" * 64}})
            _, result = env.run_json(["--domain", "user-services"])
            assert result["status"] == "ok", result
            assert "restart --no-block vpn@" not in log.read_text()
            assert env.read_state()["domains"]["user-services"]["state"]["vpns"] == ["a", "z"]

    def test_vpn_catalog_restart_boundary(self) -> None:
        with ReconcileEnv() as env:
            log = env.home / "systemctl.log"
            units = ("vpn@campus.service",)
            env.stub_systemctl(log=log, list_units=units, active_units=units)
            env.stub_dotfiles()
            config = env.home / "chezmoi.toml"
            config.write_text('[data]\nprofile = "minimal"\ntheme = "rose-pine"\n')
            catalog = {"campus": {
                "name": "Campus", "provider": "ivanti-nc", "portal": "https://vpn.example.edu",
                "campus_ssh_host": "hub", "clients": ["box"],
            }}

            def digest(order: list[str]) -> str:
                if shutil.which("chezmoi") is None:
                    raw = json.dumps(catalog, sort_keys=True, separators=(",", ":")).encode()
                    return "json:" + hashlib.sha256(raw).hexdigest()
                data = {"vpns": catalog, "network": {"order": order}}
                rendered = subprocess.check_output([
                    "chezmoi", "--source", ROOT, "--destination", env.home, "--config", config,
                    "--override-data", json.dumps(data), "execute-template", "--file",
                    ROOT / "private_dot_config/dotfiles/reconcile.json.tmpl",
                ], env=env.env(PATH=os.environ["PATH"]))
                return json.loads(rendered)["digests"]["vpns_config"]

            initial = digest(["box", "hub"])
            assert initial.startswith("json:") and digest(["hub", "box"]) == initial
            old = hashlib.sha256(b"legacy file").hexdigest()
            env.write_state({"user-services": {"status": "ok", "state": {
                "vpns": ["campus"], "digests": {"vpn-unit": "v1", "vpns-config": old},
            }}})
            for changed in (False, True):
                if changed:
                    catalog["campus"]["portal"] = "https://new.example.edu"
                current = digest(["hub", "box"])
                assert (current != initial) == changed
                env.write_cfg({"vpns": ["campus"], "digests": {"vpn_unit": "v1", "vpns_config": current}})
                _, result = env.run_json(["--domain", "user-services"])
                assert result["status"] == "ok", result
                assert ("restart --no-block vpn@campus.service" in log.read_text()) == changed
                stored = env.read_state()["domains"]["user-services"]["state"]["digests"]
                assert stored["vpns-config"] == current


class WgRetirementTests(unittest.TestCase):
    args = ["--trigger", "sync", "--domain", "user-services"]

    def setUp(self) -> None:
        self.env = env = self.enterContext(ReconcileEnv())
        self.log = env.home / "systemctl.log"
        self.addCleanup(os.umask, os.umask(0o022))
        env.stub_systemctl(log=self.log, list_units=("wg.service",))
        env.write_state({"user-services": {"status": "ok", "state": {"wg": True, "digests": {"wg-unit": "old"}}}})
        env.write_cfg({})
        self.unit = env.home / ".config/systemd/user/wg.service"
        self.want = self.unit.parent / "default.target.wants/wg.service"
        self.dropin = env.home / ".ssh/config.d/10-dotfiles-wg.conf"
        self.want.parent.mkdir(parents=True)
        self.unit.write_text("""[Unit]
Description=WireGuard L3 mesh
After=network-online.target
StartLimitIntervalSec=0

[Service]
Type=simple
Environment="PATH=%h/.local/share/mise/shims:%h/.local/opt/dotfiles/bin:%h/.pixi/bin:%h/.local/bin:/usr/local/bin:/usr/bin:/bin"
ExecStart=/usr/bin/env dotfiles network wg run
Restart=on-failure
RestartSec=3s

[Install]
WantedBy=default.target
""")
        self.want.symlink_to("../wg.service")
        self.dropin.parent.mkdir(parents=True)
        self.dropin.write_text("# Managed by `dotfiles network wg` (kernel L3 wg0). Removed automatically on `wg off`.\nHost peer\n")
        self.marker = env.state_path.parent / "wg/enabled"
        self.marker.parent.mkdir()
        self.marker.write_text("1\n")
        self.calls = env.home / "nm.log"
        self.profile = env.home / "profile"
        self.uuid = "11111111-2222-3333-4444-555555555555"
        self.metadata = f"{self.uuid}\ndotfiles-wg\nwireguard\nwg0\nuser:{pwd.getpwuid(os.getuid()).pw_name}:\n100.64.0.2/24\n"
        env.stub_cmd("nmcli", f'''echo "$*" >> "{self.calls}"
case "$*" in
  "-t -f UUID,TYPE,DEVICE,NAME connection show")
    [ ! -e "{self.marker}" ] || exit 1
    [ -e "$HOME/error" ] && exit 8
    [ -f "{self.profile}" ] || exit 0
    awk 'NR == 2 {{print "{self.uuid}:wireguard::" $0}}' "{self.profile}";;
  *"connection show uuid {self.uuid}") cat "{self.profile}";;
  "connection delete uuid {self.uuid}") [ -e "$HOME/retain" ] || rm "{self.profile}";;
  *) exit 1;;
esac''')

    def assert_pending(self) -> None:
        result = self.env.run_json(self.args)[1]
        assert result["status"] == "deferred", result
        state = self.env.read_state()["domains"]["user-services"]["state"]
        assert state["wg"] is True and state["items"]["wg"]["status"] == "deferred"
        assert state["items"]["wg"]["reason"] == "wg_retirement_pending"

    def test_preview_nm_failure_retry_and_one_shot(self) -> None:
        env = self.env
        self.profile.write_text(self.metadata)
        key = env.home / ".local/share/dotfiles/wg/private.key"
        key.parent.mkdir(parents=True)
        key.write_text("keep")
        before = env.state_path.read_bytes()
        assert "retire legacy wg" in env.run_json([*self.args, "--dry-run"])[1]["actions"]
        assert env.state_path.read_bytes() == before and not self.calls.exists()
        assert self.marker.exists() and self.unit.exists() and self.want.is_symlink() and self.dropin.exists()
        assert "stop " not in self.log.read_text() and "disable " not in self.log.read_text()

        error = env.home / "error"
        error.touch()
        self.assert_pending()
        assert self.profile.exists() and "delete" not in self.calls.read_text()
        assert not self.marker.exists()
        error.unlink()
        assert env.run_json(self.args)[1]["status"] == "ok"
        assert "stop wg.service" in self.log.read_text() and "disable wg.service" not in self.log.read_text()
        assert not self.unit.exists() and not self.want.is_symlink() and not self.dropin.exists()
        assert not self.profile.exists() and key.read_text() == "keep"
        state = env.read_state()["domains"]["user-services"]["state"]
        assert state["wg"] is False and "wg" not in state["items"] and not state["digests"]
        calls = self.calls.read_text(), self.log.read_text()
        assert calls[0].count(f"connection delete uuid {self.uuid}") == 1
        assert env.run_json(self.args)[1]["actions"] == []
        assert calls == (self.calls.read_text(), self.log.read_text())
        assert env.read_state()["domains"]["user-services"]["state"]["wg"] is False

    def test_non_nm_hub_needs_no_nmcli_unless_wg0_exists(self) -> None:
        from unittest.mock import patch
        from reconcile.cli import _make_context
        from reconcile.user_services import reconcile_user_services

        env = self.env
        (env.stubs / "nmcli").unlink()
        ctx = _make_context(env.env(include_sys_path=False), {"trust": "shared"}, "sync", quiet=True)
        prev = env.read_state()["domains"]["user-services"]
        interface = env.home / "wg0"
        with patch("reconcile.user_services._WG_INTERFACE", interface):
            interface.touch()
            assert reconcile_user_services(ctx, prev).status == "deferred"
            interface.unlink()
            result = reconcile_user_services(ctx, prev)
            assert result.status == "ok" and result.state and result.state["wg"] is False
            assert not self.marker.exists()

    def test_mise_hook_preserves_legacy_ownership(self) -> None:
        self.env.run_json(["--trigger", "mise", "--tool", "dotfiles"])
        state = self.env.read_state()["domains"]["user-services"]["state"]
        assert state["wg"] is True and state["digests"]["wg-unit"] == "old"
        assert self.marker.exists() and not self.log.exists() and not self.calls.exists()

    def test_only_sync_can_retire_legacy_service(self) -> None:
        for trigger in ("manual", "chezmoi"):
            self.env.run_json(["--trigger", trigger, "--domain", "user-services"])
            assert self.env.read_state()["domains"]["user-services"]["state"]["wg"] is True
            assert self.marker.exists() and not self.log.exists() and not self.calls.exists()

    def test_unmanaged_service_files_block_teardown(self) -> None:
        self.want.unlink()
        self.want.write_text("unmanaged")
        self.assert_pending()
        assert self.want.read_text() == "unmanaged"
        self.want.unlink()
        self.want.symlink_to("../other.service")
        self.assert_pending()
        assert self.want.is_symlink()
        self.want.unlink()
        self.unit.write_text("[Unit]\nDescription=unmanaged\n")
        self.assert_pending()
        assert self.unit.exists() and self.marker.exists() and not self.calls.exists()
        assert "stop " not in self.log.read_text() and "disable " not in self.log.read_text()

    def test_unsafe_marker_blocks_teardown(self) -> None:
        self.marker.unlink()
        self.marker.symlink_to(self.unit)
        self.assert_pending()
        assert self.marker.is_symlink() and self.unit.exists() and not self.calls.exists()

    def test_unit_inventory_and_reload_failures_stay_pending(self) -> None:
        for command in ("list-units", "daemon-reload"):
            self.env.stub_systemctl(body=f'[ "$2" != "{command}" ]')
            self.assert_pending()

    def test_topology_cannot_authorize_custom_profile_removal(self) -> None:
        self.profile.write_text(self.metadata.replace("dotfiles-wg", "Demo Mesh"))
        self.assert_pending()
        assert self.profile.exists() and "delete" not in self.calls.read_text()
        topology = self.env.home / ".config/dotfiles/wireguard/topology.toml"
        topology.parent.mkdir()
        topology.write_text('connection_name = "Demo Mesh"\n')
        self.assert_pending()
        assert topology.exists() and self.profile.exists() and "delete" not in self.calls.read_text()

    def test_unrelated_wireguard_interface_is_untouched(self) -> None:
        self.profile.write_text(self.metadata.replace("dotfiles-wg", "Other").replace("wg0", "wg1"))
        assert self.env.run_json(self.args)[1]["status"] == "ok"
        assert self.profile.exists() and "delete" not in self.calls.read_text()

    def test_exact_managed_headers(self) -> None:
        for command in ("network", "host"):
            for role in ("", "role: responder, ", None):
                header = f"# Managed by dotfiles {command} wg"
                if role is not None:
                    header = f"# Managed by `dotfiles {command} wg` ({role}kernel L3 wg0). Removed automatically on `wg off`."
                self.dropin.write_text(header + "\nHost peer\n")
                self.env.write_state({"user-services": {"status": "ok", "state": {"wg": True}}})
                assert self.env.run_json(self.args)[1]["status"] == "ok", header
                assert not self.dropin.exists()

    def test_false_success_cannot_clear_retirement(self) -> None:
        self.profile.write_text(self.metadata)
        (self.env.home / "retain").touch()
        self.assert_pending()
        assert self.profile.exists() and "connection delete uuid" in self.calls.read_text()

    def test_only_boolean_ownership_authorizes_cleanup(self) -> None:
        for value in (False, 1, "true"):
            self.env.write_state({"user-services": {"status": "ok", "state": {"wg": value}}})
            assert self.env.run_json(self.args)[1]["status"] == "ok"
            assert not self.log.exists() and not self.calls.exists()
            assert self.unit.exists() and self.want.is_symlink() and self.dropin.exists()

    def test_refuses_unsafe_aliases_and_unverified_profiles(self) -> None:
        for header in ("# unmanaged", "# Managed by dotfiles network wg until migration; now manual"):
            self.dropin.write_text(header + "\n")
            self.assert_pending()
            assert self.dropin.is_file()
        self.dropin.unlink()
        self.dropin.symlink_to("missing")
        self.assert_pending()
        assert self.dropin.is_symlink() and not self.calls.exists()
        self.dropin.unlink()
        self.dropin.write_text("# Managed by dotfiles host wg\nHost peer\n")
        for bad in (self.metadata * 2, self.metadata.replace(self.uuid, "aaaaaaaa-2222-3333-4444-555555555555"),
                    self.metadata.replace("user:", "user:other-"),
                    self.metadata.replace("100.64.0.", "100.64.10."), self.metadata.replace("wg0", "wg1")):
            self.profile.write_text(bad)
            self.assert_pending()
            assert self.profile.exists() and "delete" not in self.calls.read_text()
        self.profile.unlink()
        assert self.env.run_json(self.args)[1]["status"] == "ok"
        assert not self.dropin.exists()


def test_network_service_plans() -> None:
    with ReconcileEnv() as env:
        log, df_log = env.home / "systemctl.log", env.home / "dotfiles.log"
        env.stub_dotfiles(log=df_log)
        units = ("vpn@campus.service",)
        env.stub_systemctl(log=log, list_units=units, active_units=units)
        config = {"vpns": ["campus"], "digests": {"vpn_unit": "v1", "vpns_config": "c1"}}
        env.write_cfg(config)
        args = ["--domain", "user-services"]
        _, preview = env.run_json([*args, "--dry-run"])
        assert preview["status"] == "deferred"
        assert not env.state_path.exists() and not df_log.exists()
        for _ in range(2):
            _, result = env.run_json(args)
            assert result["status"] == "deferred"
            items = env.read_state()["domains"]["user-services"]["state"]["items"]
            assert items["vpns"]["reason"] == "missing_service_digests"
            assert "restart" not in log.read_text() and "stop " not in log.read_text()

        env.stub_systemctl(log=log)
        env.state_path.unlink()
        log.write_text("")
        _, cold = env.run_json(args)
        assert cold["status"] == "ok"
        assert not any(action in log.read_text() for action in ("enable ", "start ", "stop ", "disable "))
        digests = env.read_state()["domains"]["user-services"]["state"]["digests"]
        assert digests["vpn-unit"] == "v1" and digests["vpns-config"] == "c1"

        env.stub_systemctl(log=log, list_units=units, active_units=units)
        env.write_cfg({**config, "digests": {"vpn_unit": "v2", "vpns_config": "c1"}})
        _, preview = env.run_json([*args, "--dry-run"])
        for unit in units:
            assert f"restart {unit}" in preview["actions"]
        assert "restart" not in log.read_text()
        _, applied = env.run_json(args)
        assert applied["actions"] == preview["actions"]

        wants = env.home / ".config/systemd/user/default.target.wants"
        wants.mkdir(parents=True)
        for unit in units:
            (wants / unit).symlink_to(f"../{unit}")
        env.write_cfg({"vpns": []})
        _, preview = env.run_json([*args, "--dry-run"])
        assert "vpn off campus" in preview["actions"]
        for unit in units:
            assert {f"stop {unit}", f"disable {unit}"} <= set(preview["actions"])
            assert (wants / unit).is_symlink()
        assert "stop " not in log.read_text() and not df_log.exists()


def test_user_services_scoping_bus_and_errors() -> None:
    # 1. Narrow hooks and missing bus preserve unrelated digests and wants/ links.
    with ReconcileEnv("dotfiles-rec-usvc-") as env:
        sc_mode = env.home / "sc.mode"
        sc_mode.write_text("ok")
        shim = env.home / ".local/share/mise/shims/dotfiles"
        shim.parent.mkdir(parents=True)
        shim.symlink_to(env.stub_dotfiles(version="0.13.0"))
        env.stub_systemctl(
            body=(
                f'mode=$(cat "{sc_mode}")\n'
                'if [ "$2" = "show-environment" ]; then [ "$mode" = "nobus" ] && exit 1 || exit 0; fi\n'
                'if [ "$2" = "is-active" ]; then [ "$mode" = "fail-restart" ] && exit 0 || exit 3; fi\n'
                'if [ "$2" = "restart" ] && [ "$mode" = "fail-restart" ]; then echo "boom" >&2; exit 1; fi\n'
                "exit 0"
            )
        )
        ssh_cfg = env.home / ".ssh/config"
        ssh_cfg.parent.mkdir(parents=True)
        ssh_cfg.write_text("Host demo-v1\n")
        wants = env.home / ".config/systemd/user/default.target.wants"
        wants.mkdir(parents=True)
        old_t_want = wants / "ssh-tunnel@old.service"
        old_t_want.symlink_to("../ssh-tunnel@.service")

        env.write_cfg({
            "bundles": ["core", "alma"],
            "refresh_service": True,
            "alma": True,
            "tunnels": [],
            "vpns": [],
            "digests": {"refresh_unit": "ref-v2", "refresh_helper": "refh-v1", "alma_unit": "au-v1", "alma_policy": "ap-v2"},
        })
        env.write_state({
            "user-services": {
                "status": "ok",
                "summary": "up to date",
                "state": {
                    "items": {"legacy": {"status": "error", "issues": ["retired service"]}},
                    "tunnels": ["old"],
                    "vpns": [],
                    "alma": True,
                    "digests": {
                        "refresh-unit": "ref-v1",
                        "refresh-helper": "refh-v1",
                        "alma-unit": "au-v1",
                        "alma-policy": "ap-v1",
                        "alma-bin": "absent",
                        "alma-enabled": "0",
                    },
                },
            }
        })

        # Narrow dotfiles hook preserves unrelated pending digests.
        env.run_json(["--trigger", "mise", "--tool", "dotfiles"])
        services = env.read_state()["domains"]["user-services"]
        assert services["status"] == "ok" and "legacy" not in services["state"]["items"], services
        saved = services["state"]["digests"]
        assert saved["refresh-unit"] == "ref-v1" and saved["alma-policy"] == "ap-v1"

        # No bus: preserve wants/ symlinks without creating new ones.
        env.install_alma_bin("v1")
        cfg_data = json.loads(env.cfg_path.read_text())
        cfg_data["tunnels"] = ["new"]
        cfg_data["alma_always_on"] = True
        env.cfg_path.write_text(json.dumps(cfg_data))
        ssh_cfg.write_text("Host demo-v2\n")
        sc_mode.write_text("nobus")
        _, p_nobus = env.run_json(["--domain", "user-services"])
        assert p_nobus["status"] == "deferred" and p_nobus["domains"]["user-services"]["reason"] == "no_systemd_bus"
        assert old_t_want.is_symlink() and not os.path.lexists(wants / "ssh-tunnel@new.service")
        assert not os.path.lexists(wants / "alma-server.service")
        saved_nb = env.read_state()["domains"]["user-services"]["state"]["digests"]
        assert saved_nb == saved

        # A restart failure does not advance digests.
        sc_mode.write_text("fail-restart")
        r_fail, p_fail = env.run_json(["--domain", "user-services"], check=False)
        assert r_fail.returncode == 1 and p_fail["status"] == "error"
        assert env.read_state()["domains"]["user-services"]["state"]["digests"] == saved

    # 2. Fetch trigger never touches wg.service; unmanaged units preserved; list-units/stop/is-active/off errors fail closed;
    #    scoped Alma recovery preserves unrelated VPN errors and succeeded ownership.
    with ReconcileEnv("dotfiles-rec-usvc2-") as env:
        sc_log, sc_mode, df_mode, df_log = env.home / "sc.log", env.home / "sc.mode", env.home / "df.mode", env.home / "df.log"
        sc_mode.write_text("ok")
        df_mode.write_text("ok")
        env.stub_systemctl(
            body=(
                f'mode=$(cat "{sc_mode}")\nprintf "%s\\n" "$*" >> "{sc_log}"\n'
                'if [ "$2" = "show-environment" ]; then exit 0; fi\n'
                'if [ "$2" = "list-units" ]; then\n'
                '  if [ "$mode" = "list-fail" ]; then echo "dbus err" >&2; exit 1; fi\n'
                '  echo "alma-server.service loaded active running Alma"\n'
                '  echo "ssh-tunnel@custom.service loaded active running Custom"\n'
                '  echo "vpn@custom.service loaded active running CustomVPN"\n'
                '  echo "vpn@managed.service loaded active running ManagedVPN"\n  exit 0\nfi\n'
                'if [ "$2" = "stop" ] && [ "$mode" = "stop-fail" ]; then echo "stop denied" >&2; exit 1; fi\n'
                'if [ "$2" = "is-active" ]; then\n'
                '  if [ "$mode" = "ia-err" ] && [ "$4" = "alma-server.service" ]; then echo "bus err" >&2; exit 1; fi\n'
                '  if [ "$mode" = "vpn-fail" ] && [ "$4" = "vpn@managed.service" ]; then exit 0; fi\n  exit 3\nfi\n'
                'if [ "$2" = "restart" ] && [ "$mode" = "vpn-fail" ]; then\n'
                '  for a in "$@"; do if [ "$a" = "vpn@managed.service" ]; then echo "vpn fail" >&2; exit 1; fi; done\nfi\nexit 0'
            )
        )
        working_engine = env.stub_dotfiles(
            body=(
                'if [ "$1" = "__runtime-check" ]; then exit 0; fi\n'
                f'mode=$(cat "{df_mode}")\n'
                'if [ "$1" = "--version" ]; then echo "dotfiles 0.18.0"; exit 0; fi\n'
                f'printf "%s\\n" "$*" >> "{df_log}"\n'
                'if [ "$mode" = "off-fail" ] && [ "$3" = "off" ]; then echo "teardown failed" >&2; exit 1; fi\nexit 0'
            )
        )
        unit_dir = env.home / ".config/systemd/user"
        wants = unit_dir / "default.target.wants"
        wants.mkdir(parents=True)
        wg_unit = unit_dir / "wg.service"
        wg_unit.write_text("[Unit]\n")
        wg_want = wants / "wg.service"
        wg_want.symlink_to("../wg.service")
        wg_dropin = env.home / ".ssh/config.d/10-dotfiles-wg.conf"
        wg_dropin.parent.mkdir(parents=True)
        wg_dropin.write_text("# dropin\n")
        alma_unit = unit_dir / "alma-server.service"
        alma_unit.write_text("[Unit]\n")
        alma_want = wants / "alma-server.service"
        alma_want.symlink_to("../alma-server.service")
        vpn_unit = unit_dir / "vpn@.service"
        vpn_unit.write_text("[Unit]\n")
        custom_t = wants / "ssh-tunnel@custom.service"
        custom_t.symlink_to("../ssh-tunnel@.service")
        custom_v = wants / "vpn@custom.service"
        custom_v.symlink_to("../vpn@.service")

        # Without a prior ownership record, never sweep legacy units.
        env.write_cfg({"alma": False, "tunnels": [], "vpns": []})
        env.run_json(["--trigger", "mise", "--tool", "dotfiles"])
        assert wg_unit.is_file() and wg_want.is_symlink() and not sc_log.exists()

        # Absent Alma binary -> deferred/alma_binary_missing.
        env.write_cfg({"bundles": ["core", "alma"], "alma": True, "alma_always_on": True, "tunnels": [], "vpns": [], "digests": {"alma_unit": "a1"}})
        _, p_miss = env.run_json(["--domain", "user-services"])
        assert p_miss["status"] == "deferred" and p_miss["domains"]["user-services"]["reason"] == "alma_binary_missing"

        env.install_alma_bin("v1")
        # A working PATH engine is not a persistent service launcher.
        _, missing = env.run_json(["--trigger", "fetch", "--tool", "alma-server"])
        assert missing["domains"]["user-services"]["reason"] == "alma_runtime_missing", missing
        shim = env.stub_cmd(
            "dotfiles", 'if [ "$1" = "__runtime-check" ]; then exit 1; fi\necho "dotfiles 0.18.0"',
            directory=env.home / ".local/share/mise/shims",
        )
        sc_log.write_text("")
        _, missing = env.run_json(["--trigger", "fetch", "--tool", "alma-server"])
        assert missing["status"] == "deferred" and missing["domains"]["user-services"]["reason"] == "alma_runtime_missing", missing
        assert "start alma-server.service" not in sc_log.read_text()
        shim.unlink()
        shim.symlink_to(working_engine)

        # Fetch trigger ignores invalid non-target vpns=["bad/vpn"], starts Alma, never touches wg.service;
        # full run rejects "bad/vpn" while preserving WG digests.
        env.write_state({"user-services": {"status": "ok", "state": {"tunnels": [], "vpns": [], "wg": True, "alma": False, "digests": {"wg-unit": "keep-wg"}}}})
        env.write_cfg({"bundles": ["core", "alma"], "alma": True, "alma_always_on": True, "tunnels": [], "vpns": ["bad/vpn"], "digests": {"alma_unit": "a1"}})
        sc_log.write_text("")
        _, p_f = env.run_json(["--trigger", "fetch", "--tool", "alma-server"])
        assert p_f["status"] == "ok" and wg_unit.is_file() and wg_want.is_symlink() and wg_dropin.is_file()
        assert "start alma-server.service" in sc_log.read_text() and "wg.service" not in sc_log.read_text() and not df_log.exists()
        saved_f = env.read_state()["domains"]["user-services"]["state"]
        assert saved_f["wg"] is True and saved_f["digests"]["wg-unit"] == "keep-wg"

        assert env.run(["--domain", "user-services", "--json"], check=False).returncode == 1
        saved_f = env.read_state()["domains"]["user-services"]["state"]
        assert saved_f["wg"] is True and saved_f["digests"]["wg-unit"] == "keep-wg"

        # list-units failure, stop failure, & is-active bus error fail closed without unlinking; Alma recovery clears Alma error.
        env.write_state({"user-services": {"status": "ok", "state": {"tunnels": [], "vpns": [], "alma": True, "digests": {}}}})
        env.write_cfg({"alma": False, "tunnels": [], "vpns": []})
        for mode in ("list-fail", "stop-fail"):
            sc_mode.write_text(mode)
            assert env.run(["--domain", "user-services", "--json"], check=False).returncode == 1
            assert alma_unit.is_file() and alma_want.is_symlink()

        env.write_cfg({"bundles": ["core", "alma"], "alma": True, "alma_always_on": True, "tunnels": [], "vpns": [], "digests": {"alma_unit": "a1"}})
        sc_mode.write_text("ia-err")
        assert env.run_json(["--trigger", "fetch", "--tool", "alma-server"], check=False)[1]["status"] == "error"
        assert env.read_state()["domains"]["user-services"]["status"] == "error"
        sc_mode.write_text("ok")
        assert env.run_json(["--trigger", "fetch", "--tool", "alma-server"])[1]["status"] == "ok"
        assert env.read_state()["domains"]["user-services"]["status"] == "ok"

        # Unmanaged custom tunnel/vpn preserved; failed VPN teardown preserves unit files.
        env.write_state({"user-services": {"status": "ok", "state": {"tunnels": ["managed_t"], "vpns": ["managed"], "alma": False, "digests": {}, "items": {}}}})
        env.write_cfg({"tunnels": [], "vpns": [], "alma": False})
        df_mode.write_text("off-fail")
        sc_log.write_text("")
        teardown_env = env.env(DOTFILES_ENGINE_BIN=str(working_engine))
        assert env.run(["--domain", "user-services", "--json"], env=teardown_env, check=False).returncode == 1
        items = env.read_state()["domains"]["user-services"]["state"]["items"]
        assert items["vpns"]["status"] == "error"
        assert wg_unit.is_file() and vpn_unit.is_file() and custom_t.is_symlink() and custom_v.is_symlink()
        assert "stop ssh-tunnel@custom.service" not in sc_log.read_text() and "stop vpn@custom.service" not in sc_log.read_text()

        # Partial failure preserves tunnel ownership; Alma recovery preserves unresolved VPN error.
        ssh_cfg = env.home / ".ssh/config"
        ssh_cfg.parent.mkdir(parents=True, exist_ok=True)
        ssh_cfg.write_text("Host tunnel-dev\n")
        df_mode.write_text("ok")
        sc_mode.write_text("vpn-fail")
        env.write_state({"user-services": {"status": "ok", "state": {"tunnels": [], "vpns": ["managed"], "alma": False, "digests": {"vpn-unit": "old", "vpns-config": "old"}}}})
        env.write_cfg({"tunnels": ["dev"], "vpns": ["managed"], "alma": False, "digests": {"tunnel_unit": "t1", "vpn_unit": "v1"}})
        assert env.run(["--domain", "user-services", "--json"], check=False).returncode == 1
        st_a = env.read_state()["domains"]["user-services"]["state"]
        assert st_a["tunnels"] == ["dev"] and st_a["items"]["vpns"]["status"] == "error"

        sc_mode.write_text("ia-err")
        env.write_cfg({"bundles": ["core", "alma"], "tunnels": [], "vpns": ["managed"], "alma": True, "alma_always_on": True, "digests": {"vpn_unit": "v1", "alma_unit": "a1"}})
        assert env.run(["--domain", "user-services", "--json"], check=False).returncode == 1
        assert env.read_state()["domains"]["user-services"]["state"]["items"]["vpns"]["status"] == "error"

        sc_mode.write_text("ok")
        _, r_c = env.run_json(["--trigger", "fetch"])
        assert r_c["status"] == "ok" and env.read_state()["domains"]["user-services"]["status"] == "error"


def test_alma_rendered_policy_restart() -> None:
    if not (chezmoi := shutil.which("chezmoi")):
        return
    with ReconcileEnv("dotfiles-alma-policy-") as env:
        log = env.home / "systemctl.log"
        env.stub_systemctl(log=log, active_units=("alma-server.service",))
        env.install_alma_bin()
        shim = env.home / ".local/share/mise/shims/dotfiles"
        shim.parent.mkdir(parents=True)
        shim.symlink_to(env.stub_dotfiles())

        def reconcile(overlays: dict, *, restart: bool) -> None:
            data = {"profile": "server", "host": "", "policy": {"overlays": overlays}}
            cmd = [chezmoi, "--source", str(ROOT), "--no-tty", "--override-data",
                   json.dumps(data), "execute-template", "--file"]
            templates = ROOT / "private_dot_config/dotfiles"
            policy = subprocess.check_output([*cmd, templates / "policy.json.tmpl"], env=env.env())
            manifest = subprocess.check_output([*cmd, templates / "reconcile.json.tmpl"], env=env.env())
            digest = json.loads(manifest)["digests"]["alma_policy"]
            assert digest == hashlib.sha256(policy).hexdigest()
            env.write_cfg({"bundles": ["core", "alma"], "alma": True, "alma_always_on": True,
                           "digests": {"alma_policy": digest}})
            log.write_text("")
            _, result = env.run_json(["--domain", "user-services"])
            assert result["status"] == "ok", result
            assert ("restart alma-server.service" in log.read_text()) == restart, log.read_text()

        reconcile({}, restart=True)
        ports = {"local": {"jail": {"blocked_tcp_ports": [23456]}}}
        reconcile(ports, restart=True)
        reconcile(ports, restart=False)
        reconcile({**ports, "shared": {"secrets": {"masked_dirs": ["Projects/private"]}}}, restart=True)


def test_user_services_deployed_digests() -> None:
    with ReconcileEnv("dotfiles-rec-digests-") as env:
        sc_log, df_log = env.home / "sc.log", env.home / "df.log"
        env.stub_systemctl(log=sc_log, list_units=("ssh-tunnel@demo.service",))
        env.stub_dotfiles(log=df_log)
        custom_xdg = env.home / "custom-xdg"
        wants = custom_xdg / "systemd/user/default.target.wants"
        wants.mkdir(parents=True)
        (wants / "ssh-tunnel@demo.service").symlink_to("../ssh-tunnel@.service")

        cfg = env.write_cfg(
            {
                "bundles": ["core", "secrets"],
                "tunnels": ["demo"],
                "vpns": [],
                "alma": False,
                "digests": {"tunnel_unit": "tu-1"},
            },
            path=custom_xdg / "dotfiles/reconcile.json",
        )
        env.write_state({
            "user-services": {
                "status": "ok",
                "state": {"tunnels": ["demo"], "vpns": [], "alma": False, "digests": {"tunnel-unit": "tu-1", "ssh-config": "old-sha"}},
            }
        })
        xdg_env = env.env(XDG_CONFIG_HOME=str(custom_xdg))

        # 1. Missing and 0-byte .ssh/config defer without restarting the running tunnel.
        _, r1 = env.run_json(["--domain", "user-services", "--config", str(cfg)], env=xdg_env)
        assert r1["status"] == "deferred" and r1["domains"]["user-services"]["reason"] == "ssh_config_missing"
        assert not (sc_log.exists() and "restart" in sc_log.read_text()) and not df_log.exists()

        ssh_cfg = env.home / ".ssh/config"
        ssh_cfg.parent.mkdir(parents=True)
        ssh_cfg.write_bytes(b"")
        _, r1b = env.run_json(["--domain", "user-services", "--config", str(cfg)], env=xdg_env)
        assert r1b["status"] == "deferred"
        assert r1b["domains"]["user-services"]["state"]["digests"]["ssh-config"] == "absent"

        # 2. Restoring plaintext restarts the tunnel.
        ssh_cfg.write_text("Host tunnel-demo\n  HostName 10.0.0.1\n")
        want_ssh_sha = hashlib.sha256(ssh_cfg.read_bytes()).hexdigest()

        sc_log.write_text("")
        df_log.write_text("")
        _, r_unlock = env.run_json(["--domain", "user-services", "--config", str(cfg)], env=xdg_env)
        assert r_unlock["status"] == "ok"
        state = r_unlock["domains"]["user-services"]["state"]
        assert state["digests"]["ssh-config"] == want_ssh_sha
        assert "restart --no-block ssh-tunnel@demo.service" in sc_log.read_text()

        sc_log.write_text("")
        _, r_unlock_noop = env.run_json(["--domain", "user-services", "--config", str(cfg)], env=xdg_env)
        assert r_unlock_noop["status"] == "ok" and "restart" not in sc_log.read_text()

        # 3. Changing plaintext .ssh/config restarts the tunnel once.
        ssh_cfg.write_text("Host tunnel-demo\n  HostName 10.0.0.2\n")
        sc_log.write_text("")
        df_log.write_text("")
        _, r3 = env.run_json(["--domain", "user-services", "--config", str(cfg)], env=xdg_env)
        assert r3["status"] == "ok" and "restart --no-block ssh-tunnel@demo.service" in sc_log.read_text()

        sc_log.write_text("")
        df_log.write_text("")
        _, r4 = env.run_json(["--domain", "user-services", "--config", str(cfg)], env=xdg_env)
        assert r4["status"] == "ok" and r4["actions"] == [] and df_log.read_text().strip() == ""

        # 4. Deferred tunnels when prev_tunnels=[] must NOT claim ownership in reconcile-state.json.
        ssh_cfg.unlink()
        env.state_path.unlink()
        _, r5 = env.run_json(["--domain", "user-services", "--config", str(cfg)], env=xdg_env)
        assert r5["status"] == "deferred" and r5["domains"]["user-services"]["state"]["tunnels"] == []


# --- 8. System Domain (initramfs pending + systemctl disable fail-closed) -----------------------


def test_system_initramfs_and_disable_fail_closed() -> None:
    with ReconcileEnv("dotfiles-rec-sys-") as env:
        src_root, fake_root = env.home / "src", env.home / "root"
        mod_src = src_root / "system/demo/etc/modprobe.d/10-gpu.conf"
        mod_src.parent.mkdir(parents=True)
        mod_src.write_text("options nvidia NVreg_DynamicPowerManagement=0x02\n")
        extra_src = src_root / "system/demo/etc/sysctl.d/20-extra.conf"
        extra_src.parent.mkdir(parents=True)
        extra_src.write_text("vm.swappiness=10\n")
        mod_dst = fake_root / "etc/modprobe.d/10-gpu.conf"
        mod_dst.parent.mkdir(parents=True)
        mod_dst.write_text("# drifted\n")

        mod_sha = hashlib.sha256(f"/etc/modprobe.d/10-gpu.conf={hashlib.sha256(mod_src.read_bytes()).hexdigest()}".encode()).hexdigest()
        manifest = env.home / "managed-system-files"
        manifest.write_text(f"# Managed by dotfiles (chezmoi system/)\n# initramfs-sha256: {mod_sha}\n/etc/modprobe.d/10-gpu.conf\n")
        manifest.chmod(0o644)

        mv_count, initrd_log = env.home / "mv.count", env.home / "initrd.log"
        mv_count.write_text("0")
        _write_sudo_stub(env.stubs, fake_root, mv_count=mv_count, fail_mv_n=2)
        env.stub_cmd("update-initramfs", f'printf "%s\\n" "$*" >> "{initrd_log}"\nexit 0')
        env.write_cfg({
            "target": "demo",
            "kind": "host",
            "host": "demo",
            "bundles": ["demo"],
            "manage_system": True,
            "source_dir": str(src_root),
            "system_policy": {
                "manifest_path": str(manifest),
                "allowed_prune_prefixes": ["/etc/modprobe.d/", "/etc/systemd/system/"],
                "test_root_prefix": str(fake_root),
            },
        })

        # Pre-mutation `# initramfs-sha256: pending` is persisted BEFORE mutating file, surviving post-install manifest failure.
        r1, _ = env.run_json(["--domain", "system"], check=False)
        assert r1.returncode == 1 and "# initramfs-sha256: pending\n" in manifest.read_text() and not initrd_log.exists()

        # Next sync rebuilds initramfs and records real sha256.
        mv_count.write_text("10")
        _, p2 = env.run_json(["--domain", "system"])
        assert p2["status"] == "ok" and "rebuilt initramfs" in p2["actions"]
        assert f"# initramfs-sha256: {mod_sha}\n" in manifest.read_text() and len(initrd_log.read_text().splitlines()) == 1

        # Failing `systemctl disable --now` refuses to unlink pruned unit and retains it in manifest.
        old_unit = fake_root / "etc/systemd/system/old-demo.service"
        old_unit.parent.mkdir(parents=True, exist_ok=True)
        old_unit.write_text("[Unit]\n")
        manifest.write_text(f"# Managed by dotfiles (chezmoi system/)\n# initramfs-sha256: {mod_sha}\n/etc/modprobe.d/10-gpu.conf\n/etc/systemd/system/old-demo.service\n")
        env.stub_cmd("systemctl", 'if [ "$1" = "disable" ] && [ "$2" = "--now" ]; then echo "disable failed" >&2; exit 1; fi\nexit 0')
        r3, p3 = env.run_json(["--domain", "system"], check=False)
        assert r3.returncode == 1 and old_unit.is_file() and "/etc/systemd/system/old-demo.service\n" in manifest.read_text()
        assert any("systemctl disable --now old-demo.service" in i for i in p3["domains"]["system"]["issues"])


# --- 9. Companions Domain & Service Transfer ----------------------------------------------------


def test_companion_execution() -> None:
    from reconcile.common import node_lock

    with ReconcileEnv() as env:
        directory = env.make_reconcile_d()
        args = ["--domain", "companions"]
        domain = "companion:demo"
        env.write_cfg({"companions": [{"id": "demo"}]})
        if not HAS_ENGINE:
            env.stub_dotfiles(body='''[ "$*" = "__companion demo --dry-run --no-sudo --no-externals" ] || exit 1
echo '{"domain":"companion:demo","status":"ok","summary":"preview","actions":[],"issues":[]}' ''')
        env.stub_cmd("demo", '''set -eu
[ "$*" = "reconcile --dry-run --no-sudo --no-externals" ]
[ -z "${GH_TOKEN-}${GITHUB_TOKEN-}${AWS_SECRET_ACCESS_KEY-}" ]
[ "$DOTFILES_RECONCILE_ACTIVE$DOTFILES_UPGRADE_BATCH$DOTFILES_NO_SUDO$DOTFILES_NO_EXTERNALS" = 1111 ]
echo '{"schema_version":1,"status":"ok","summary":"preview"}' ''', directory=directory)
        secrets = env.env(GH_TOKEN="test", GITHUB_TOKEN="test", AWS_SECRET_ACCESS_KEY="test")
        with node_lock(env.env(), _tmp_base=env.lock_base):
            dry = subprocess.run(
                [sys.executable, "-B", "-c", _LOCK_SHIM, str(env.lock_base), str(RECONCILE),
                 *args, "--dry-run", "--no-sudo", "--no-externals", "--json"],
                env=secrets, text=True, capture_output=True, check=True, timeout=5,
            )
        assert json.loads(dry.stdout)["domains"][domain]["summary"] == "preview" and not env.state_path.exists()

        for status in ("ok", "deferred", "skipped", "error"):
            report = {"status": status, "summary": "result", "reason": "detail",
                      "retry_hint": "retry", "actions": ["planned"], "issues": ["diagnostic"]}
            if HAS_ENGINE:
                provider = {"schema_version": 1, **report}
                code = 3 if status == "error" else 0
                env.stub_cmd("demo", f"echo '{json.dumps(provider)}'\nexit {code}", directory=directory)
            else:
                reply = {"domain": domain, **report}
                env.stub_dotfiles(body=f'''[ "$*" = "__companion demo" ] || exit 1
echo '{json.dumps(reply)}' ''')
            res, data = env.run_json(args, check=False)
            assert res.returncode == int(status == "error") and data["actions"] == ["planned"]
            receipt = {k: v for k, v in report.items() if k != "actions"}
            assert data["domains"][domain] == receipt == env.read_state()["domains"][domain]

        env.run_json(["--domain", "skills"])
        assert env.read_state()["domains"][domain] == receipt
        ran = env.home / "ran"
        if not HAS_ENGINE:
            env.stub_dotfiles(body=f'touch "{ran}"')
        for cid in ("demo", "other", "sibling"):
            env.stub_cmd(cid, f'touch "{ran}"', directory=directory)
        env.write_cfg({"companions": [{"id": "other"}, {"id": "a" * 65}]})
        _, invalid = env.run_json(args, check=False)
        assert list(invalid["domains"]) == ["companions"] and not ran.exists()
        assert env.read_state()["domains"][domain] == receipt
        template, instance = "service:vpn@.service", "service:vpn@demo.service"
        for claims in ([[template], [instance]], [[instance], [template]], [[template, instance], []]):
            env.write_cfg({"companions": [{"id": "demo", "owns": claims[0]}, {"id": "other", "owns": claims[1]}, {"id": "sibling"}]})
            _, invalid = env.run_json(args, check=False)
            assert invalid["domains"][domain]["reason"] == "invalid_companion_config" and not ran.exists()

        env.write_cfg({"companions": [{"id": "demo"}]})
        old = env.stub_dotfiles(body='[ "$1" = __companion ] && exit 2\nexit 1')
        for engine in (old, env.home / "absent"):
            _, data = env.run_json(args, env=env.env(DOTFILES_ENGINE_BIN=str(engine)))
            assert data["domains"][domain]["reason"] == "companion_executor_unavailable" and not ran.exists()
        for body in ("exit 1", "echo '{}'", "echo garbage"):
            env.stub_dotfiles(body=body)
            _, data = env.run_json(args, env=env.env(DOTFILES_ENGINE_BIN=""), check=False)
            assert data["domains"][domain]["reason"] == "companion_exec_failed"

        if not HAS_ENGINE:
            return  # Provider output validation, size limits and timeouts belong to Rust.
        (env.stubs / "dotfiles").unlink(missing_ok=True)

        valid = {"schema_version": 1, "status": "ok", "summary": "done"}
        for patch in ({"schema_version": 2}, {"status": "unknown"}, {"actions": [1]}, {"issues": None}, {"summary": False}, {}):
            env.stub_cmd("demo", f"echo '{json.dumps({**valid, **patch})}'\nexit {0 if patch else 1}", directory=directory)
            assert env.run_json(args, check=False)[1]["domains"][domain]["reason"] == "companion_exec_failed"
        for body in ("echo invalid", "head -c 65537 /dev/zero"):
            env.stub_cmd("demo", body, directory=directory)
            assert env.run_json(args, check=False)[1]["domains"][domain]["reason"] == "companion_exec_failed"

        pid_file = env.home / "pid"
        env.stub_cmd("demo", f'sleep 10 &\necho $! > "{pid_file}"\nwait', directory=directory)
        start = time.monotonic()
        res, data = env.run_json(args, env=env.env(DOTFILES_COMPANION_TIMEOUT_MS="100"), check=False)
        assert time.monotonic() - start < 2 and res.returncode == 1
        assert "timed out" in data["domains"][domain]["summary"]
        assert env.read_state()["domains"][domain]["reason"] == "companion_exec_failed"
        stat = Path(f"/proc/{int(pid_file.read_text())}/stat")
        for _ in range(30):
            try:
                if stat.read_text().split()[2] == "Z":
                    break
            except FileNotFoundError:
                break
            time.sleep(0.01)
        else:
            raise AssertionError("grandchild survived companion timeout")


def test_companions_boundary_and_transfer() -> None:
    from reconcile.handoff import parse_companion_ownership

    with ReconcileEnv("dotfiles-rec-comp-") as env:
        sc_log, df_log = env.home / "sc.log", env.home / "df.log"
        env.stub_systemctl(log=sc_log, list_units=("wg.service", "alma-server.service", "ssh-tunnel@foo.service", "vpn@corp.service"), active_units=("wg.service", "alma-server.service", "ssh-tunnel@foo.service", "vpn@corp.service"))
        reconcile_d = env.make_reconcile_d()
        if HAS_ENGINE:
            env.stub_dotfiles(body=f'if [ "$1" = __companion ]; then exec "{ENGINE}" "$@"; fi\necho "$*" >> "{df_log}"\nexit 0')
        else:
            env.stub_dotfiles(body=f'''if [ "$1" != __companion ]; then
    echo "$*" >> "{df_log}"
    exit 0
fi
[ "$2" = example-net ] || exit 1
if [ -x "{reconcile_d}/example-net" ]; then
    "{reconcile_d}/example-net" >/dev/null || exit 1
    echo '{{"domain":"companion:example-net","status":"ok","summary":"ready","actions":[],"issues":[]}}'
    exit 0
fi
echo '{{"domain":"companion:example-net","status":"deferred","summary":"missing","reason":"companion_not_installed","actions":[],"issues":[]}}' ''')
        rogue_ran = env.home / "rogue-ran"
        env.stub_cmd("rogue-companion", f'touch "{rogue_ran}"\nexit 0', directory=reconcile_d)

        # 1. Empty companions ignores undeclared executable and never invokes it.
        env.write_cfg({"companions": []})
        _, p_empty = env.run_json(["--domain", "companions"])
        assert p_empty == {"status": "ok", "trigger": "manual", "domains": {}, "actions": []} and not rogue_ran.exists()

        # Seed built-in managed services on disk and in state.
        unit_dir = env.home / ".config/systemd/user"
        wants = unit_dir / "default.target.wants"
        wants.mkdir(parents=True)
        seeded: list[Path] = []
        for fname in ("wg.service", "alma-server.service", "ssh-tunnel@.service", "vpn@.service"):
            p = unit_dir / fname
            p.write_text("[Unit]\n")
            seeded.append(p)
        for link_name, target in (
            ("wg.service", "../wg.service"),
            ("alma-server.service", "../alma-server.service"),
            ("ssh-tunnel@foo.service", "../ssh-tunnel@.service"),
            ("vpn@corp.service", "../vpn@.service"),
        ):
            lp = wants / link_name
            lp.symlink_to(target)
            seeded.append(lp)
        wg_dropin = env.home / ".ssh/config.d/10-dotfiles-wg.conf"
        wg_dropin.parent.mkdir(parents=True)
        wg_dropin.write_text("# dropin\n")
        seeded.append(wg_dropin)
        prev_usvc = {"status": "ok", "state": {"tunnels": ["foo"], "vpns": ["corp"], "wg": True, "alma": True, "digests": {}}}
        env.write_state({"user-services": prev_usvc})

        # 2. Declared-but-missing companion reports deferred/companion_not_installed; hook triggers ignore companions;
        #    built-in user-services preserves all companion-owned units untouched.
        comp_cfg = {
            "alma": False,
            "tunnels": [],
            "vpns": [],
            "companions": [{
                "id": "example-net",
                "owns": ["service:wg.service", "service:alma-server.service", "service:ssh-tunnel@foo.service", "service:vpn@corp.service"],
                "required": False,
            }],
        }
        env.write_cfg(comp_cfg)
        _, p_comp = env.run_json(["--domain", "companions"])
        assert list(p_comp["domains"]) == ["companion:example-net"]
        assert p_comp["domains"]["companion:example-net"]["status"] == "deferred"
        assert p_comp["domains"]["companion:example-net"]["reason"] == "companion_not_installed"
        assert not sc_log.exists()
        assert env.run_json(["--trigger", "fetch", "--domain", "companions"])[1]["domains"] == {}

        assert env.run_json(["--domain", "user-services"])[1]["status"] == "ok"
        assert not sc_log.exists() and not df_log.exists() and all(p.exists() or p.is_symlink() for p in seeded)

        # 3. Only declared companions execute; transferred units remain untouched.
        env.write_state({"user-services": prev_usvc})
        comp_ran = env.home / "comp-ran"
        body = f'touch "{comp_ran}"\n' + '''echo '{"schema_version":1,"status":"ok","summary":"ready"}' '''
        comp_bin = env.stub_cmd("example-net", body, directory=reconcile_d)
        _, p_tr = env.run_json(["--trigger", "manual", "--no-sudo"])
        assert p_tr["domains"]["companion:example-net"]["summary"] == "ready"
        assert comp_ran.exists() and not rogue_ran.exists() and "companion:rogue-companion" not in p_tr["domains"]
        comp_ran.unlink()
        assert not sc_log.exists() and not df_log.exists() and all(p.exists() or p.is_symlink() for p in seeded)

        # 4. Unsafe reconcile.d (0775 / symlink) and unsafe leaf (symlink / 0644 / 0775) fail closed as unsafe_companion_path.
        if HAS_ENGINE:
            env.write_state({"user-services": prev_usvc})
            reconcile_d.chmod(0o775)
            r_gw, p_gw = env.run_json(["--domain", "companions", "--domain", "user-services"], check=False)
            assert r_gw.returncode == 1 and p_gw["domains"]["companion:example-net"]["reason"] == "unsafe_companion_path" and not sc_log.exists()
            reconcile_d.chmod(0o755)

            real_t = env.stub_cmd("real-comp", body, directory=reconcile_d)
            comp_bin.unlink()
            comp_bin.symlink_to(real_t)
            assert env.run_json(["--domain", "companions"], check=False)[1]["domains"]["companion:example-net"]["reason"] == "unsafe_companion_path"
            comp_bin.unlink()
            comp_bin.write_text(f"#!/bin/sh\n{body}\n")
            for bad_mode in (0o644, 0o775):
                comp_bin.chmod(bad_mode)
                assert env.run_json(["--domain", "companions"], check=False)[1]["domains"]["companion:example-net"]["reason"] == "unsafe_companion_path"
            comp_bin.chmod(0o755)

            # Symlinked reconcile.d itself fails closed as unsafe_companion_path.
            alt_d = env.home / "alt-reconcile-d"
            shutil.move(str(reconcile_d), str(alt_d))
            reconcile_d.symlink_to(alt_d)
            assert env.run_json(["--domain", "companions"], check=False)[1]["domains"]["companion:example-net"]["reason"] == "unsafe_companion_path"
            reconcile_d.unlink()
            shutil.move(str(alt_d), str(reconcile_d))
            assert not comp_ran.exists()

        # 5. Invalid companion configs (duplicate resource, duplicate ID, bad ID, AND leading whitespace in owns)
        #    fail closed consistently in BOTH parse_companion_ownership AND reconcile_companions & user-services!
        _ow, ws_errs = parse_companion_ownership([{"id": "net", "owns": [" service:wg.service"]}])
        assert ws_errs, "parse_companion_ownership must reject leading whitespace"

        env.write_cfg({"companions": [{"id": "net", "owns": [" service:wg.service"]}, {"id": "rogue-companion"}]})
        r_ws, p_ws = env.run_json(["--domain", "companions"], check=False)
        assert r_ws.returncode == 1 and p_ws["domains"]["companion:net"]["reason"] == "invalid_companion_config", p_ws
        assert p_ws["domains"]["companion:rogue-companion"]["reason"] == "invalid_companion_config" and not rogue_ran.exists(), p_ws

        env.write_state({"user-services": prev_usvc})
        env.write_cfg({"companions": [{"id": "Bad-ID", "owns": ["service:wg.service"]}]})
        r_bad, p_bad = env.run_json(["--domain", "user-services"], check=False)
        assert r_bad.returncode == 1 and p_bad["domains"]["user-services"]["reason"] == "invalid_companion_config"
        assert not sc_log.exists() and env.read_state()["domains"]["user-services"]["state"]["wg"] is True

        env.write_cfg({"companions": [{"id": "comp-a", "owns": ["service:wg.service"]}, {"id": "comp-b", "owns": ["service:wg.service"]}]})
        _, p_dup = env.run_json(["--domain", "companions"], check=False)
        assert p_dup["domains"]["companion:comp-a"]["reason"] == "invalid_companion_config"
        assert p_dup["domains"]["companion:comp-b"]["reason"] == "invalid_companion_config"

        env.write_cfg({"companions": [{"id": "comp-a", "owns": ["service:wg.service"]}, {"id": "comp-a", "owns": ["service:alma-server.service"]}]})
        assert env.run_json(["--domain", "companions"], check=False)[1]["domains"]["companion:comp-a"]["reason"] == "invalid_companion_config"

        # 6. Clearing companions prunes stale companion:* entries from reconcile-state.json.
        env.write_cfg({"companions": []})
        env.run_json(["--domain", "companions"])
        assert not any(k == "companions" or k.startswith("companion:") for k in env.read_state()["domains"])


# --- 10. First-Boot Matrix, Lock Hardening & Chezmoi Integration --------------------------------


def test_first_boot_matrix() -> None:
    # 1. Fresh vault host without rbw -> secrets deferred/rbw_missing, mise installs rbw & ordinary domains succeed.
    with ReconcileEnv("dotfiles-fb-norbw-") as env:
        env.stub_mise(
            body=(
                'if [ "$1" = "install" ]; then\n  mkdir -p "$HOME/.local/share/mise/shims"\n'
                '  printf "#!/bin/sh\\nexit 0\\n" > "$HOME/.local/share/mise/shims/rg"\n'
                '  printf "#!/bin/sh\\nexit 1\\n" > "$HOME/.local/share/mise/shims/rbw"\n'
                '  chmod +x "$HOME/.local/share/mise/shims/rg" "$HOME/.local/share/mise/shims/rbw"\nfi\nexit 0'
            )
        )
        (env.home / ".agents/skills/demo").mkdir(parents=True)
        (env.home / ".agents/skills/demo/SKILL.md").write_text("---\nname: demo\ndescription: demo\n---\n")
        env.write_cfg({
            "target": "vault-fresh",
            "kind": "host",
            "host": "vault-fresh",
            "trust": "personal",
            "bundles": ["core", "crypto", "keyring", "agents"],
            "manage_system": False,
            "secrets": {"ageRecipient": "age1testrecipient", "ageIdentity": ".config/chezmoi/key.txt", "bitwardenItem": "chezmoi age identity"},
            "selection": {"packages": [], "mise": ["ripgrep", "rbw"], "downloads": []},
            "mise_bins": {"ripgrep": "rg", "rbw": "rbw"},
            "digests": {"mise_config": "m1"},
        })
        _, p1 = env.run_json(["--trigger", "sync"])
        assert p1["status"] == "deferred" and p1["domains"]["secrets"]["reason"] == "rbw_missing"
        assert (env.home / ".local/share/mise/shims/rbw").is_file()
        assert all(p1["domains"][d]["status"] == "ok" for d in ("toolchain", "skills", "integrations"))

    # 2. Locked vault host -> unlock -> second run converges without re-running unchanged toolchain/system.
    with ReconcileEnv("dotfiles-fb-unlock-") as env:
        tc_log, sudo_log, rbw_state = env.home / "tc.log", env.home / "sudo.log", env.home / "rbw.state"
        rbw_state.write_text("locked")
        src_root, fake_root, manifest = env.home / "source", env.home / "fake-root", env.home / "managed-system-files"
        fake_root.mkdir()
        sys_file = src_root / "system/core/etc/sysctl.d/90-test.conf"
        sys_file.parent.mkdir(parents=True)
        sys_file.write_text("net.ipv4.ip_forward=0\n")

        env.stub_rbw(key="AGE-SECRET-KEY-1UNLOCKED", state_file=rbw_state)
        env.stub_age_keygen("age1matchedrecipient")
        env.stub_mise(
            body=(
                f'echo "mise $*" >> "{tc_log}"\n'
                'if [ "$1" = "install" ]; then mkdir -p "$HOME/.local/share/mise/shims"; printf "#!/bin/sh\\nexit 0\\n" > "$HOME/.local/share/mise/shims/rg"; chmod +x "$HOME/.local/share/mise/shims/rg"; fi\nexit 0'
            )
        )
        env.stub_systemctl()
        _write_sudo_stub(env.stubs, fake_root, log=sudo_log, routed_cmds=())
        env.write_cfg({
            "target": "vault-host",
            "kind": "host",
            "host": "vault-host",
            "trust": "personal",
            "bundles": ["core", "crypto", "keyring"],
            "manage_system": True,
            "tunnels": ["demo"],
            "source_dir": str(src_root),
            "system_policy": {"manifest_path": str(manifest), "allowed_prune_prefixes": ["/etc/sysctl.d/"], "test_root_prefix": str(fake_root)},
            "secrets": {"ageRecipient": "age1matchedrecipient", "ageIdentity": ".config/chezmoi/key.txt", "bitwardenItem": "chezmoi age identity"},
            "selection": {"packages": [], "mise": ["ripgrep"], "downloads": []},
            "mise_bins": {"ripgrep": "rg"},
            "digests": {"mise_config": "m1", "tunnel_unit": "t1"},
        })

        _, r_lock = env.run_json(["--trigger", "sync"])
        assert r_lock["domains"]["secrets"]["reason"] == "vault_locked" and r_lock["domains"]["user-services"]["reason"] == "ssh_config_missing"
        assert r_lock["domains"]["system"]["status"] == "ok" and r_lock["domains"]["toolchain"]["status"] == "ok"
        assert (fake_root / "etc/sysctl.d/90-test.conf").is_file()

        rbw_state.write_text("unlocked")
        ssh_cfg = env.home / ".ssh/config"
        ssh_cfg.parent.mkdir(parents=True)
        ssh_cfg.write_text("Host demo\n")
        tc_log.write_text("")
        sudo_log.write_text("")

        _, r_unlock = env.run_json(["--trigger", "sync"])
        assert r_unlock["status"] == "ok" and (env.home / ".config/chezmoi/key.txt").stat().st_mode & 0o777 == 0o600
        assert tc_log.read_text().strip() == "" and sudo_log.read_text().strip() == ""

    # 3. Shared host (trust=shared) never invokes rbw; non-system host skips system and never invokes sudo.
    with ReconcileEnv("dotfiles-fb-shared-") as env:
        rbw_called = env.home / "rbw-called"
        env.stub_cmd("rbw", f'touch "{rbw_called}"\nexit 1')
        env.write_cfg({
            "target": "shared-node",
            "kind": "host",
            "host": "shared-node",
            "trust": "shared",
            "bundles": ["core", "crypto", "dev"],
            "manage_system": False,
            "secrets": {"ageRecipient": "age1testrecipient", "ageIdentity": ".config/chezmoi/key.txt", "bitwardenItem": "chezmoi age identity"},
            "selection": {"packages": [], "mise": [], "downloads": []},
        })
        _, p_sh = env.run_json(["--trigger", "sync"])
        assert p_sh["domains"]["secrets"]["reason"] == "non_personal_trust" and not rbw_called.exists()

    with ReconcileEnv("dotfiles-fb-rootless-") as env:
        sudo_called = env.home / "sudo-called"
        env.stub_cmd("sudo", f'touch "{sudo_called}"\nexit 1')
        env.stub_cmd("systemctl", "exit 1")
        env.write_cfg({"target": "rootless-node", "kind": "host", "host": "rootless-node", "manage_system": False, "alma": False, "tunnels": [], "vpns": [], "selection": {"packages": [], "mise": [], "downloads": []}})
        _, p_rl = env.run_json(["--trigger", "sync"])
        assert p_rl["status"] == "ok" and p_rl["domains"]["system"]["status"] == "skipped" and p_rl["domains"]["system"]["reason"] == "not_selected"
        assert not sudo_called.exists()


def test_node_lock_hardening() -> None:
    from reconcile.common import node_lock

    uid = os.getuid()
    with tempfile.TemporaryDirectory(prefix="dotfiles-lock-hard-") as tmp:
        base = Path(tmp)

        # Normal acquire creates 0700 dir + 0600 file, blocks concurrent nonblocking contender, tightens 0755 -> 0700.
        b_ok = base / "ok"
        b_ok.mkdir()
        with node_lock({}, nonblocking=False, _tmp_base=b_ok) as acq:
            assert acq is True
            assert ((b_ok / f"dotfiles-{uid}").stat().st_mode & 0o777) == 0o700
            assert ((b_ok / f"dotfiles-{uid}/reconcile.lock").stat().st_mode & 0o777) == 0o600
            probe = subprocess.run(
                [sys.executable, "-B", "-c", f"import sys; from pathlib import Path; sys.path.insert(0, {str(LIBEXEC)!r}); from reconcile.common import node_lock\nwith node_lock({{}}, nonblocking=True, _tmp_base=Path({str(b_ok)!r})) as a: raise SystemExit(0 if a is False else 2)"],
                check=False,
            )
            assert probe.returncode == 0
        os.chmod(b_ok / f"dotfiles-{uid}", 0o755)
        with node_lock({}, nonblocking=True, _tmp_base=b_ok) as acq2:
            assert acq2 is True and ((b_ok / f"dotfiles-{uid}").stat().st_mode & 0o777) == 0o700

        # Fixture run_rec locks isolate per env without cross-env contention.
        fetch_cmd = ["--trigger", "fetch", "--json"]
        with (
            ReconcileEnv("dotfiles-lock-a-") as env_a,
            ReconcileEnv("dotfiles-lock-b-") as env_b,
        ):
            with node_lock(env_a.env(), _tmp_base=env_a.lock_base) as acq_a:
                assert acq_a is True
                out_held = json.loads(env_a.run(fetch_cmd, with_cfg=False).stdout)
                assert not out_held.get("error")
                out_other = json.loads(env_b.run(fetch_cmd, with_cfg=False).stdout)
                assert out_other.get("error")
            out_after = json.loads(env_a.run(fetch_cmd, with_cfg=False).stdout)
            assert out_after.get("error")

        def _must_reject(lock_base: Path) -> None:
            try:
                with node_lock({}, nonblocking=True, _tmp_base=lock_base):
                    raise AssertionError(f"expected OSError for {lock_base}")
            except OSError:
                pass

        # Symlinked lock dir, regular file lock dir, symlinked lock file, FIFO, and hardlinked lock file are all refused.
        b_symdir = base / "symdir"
        real_dir = b_symdir / "real"
        real_dir.mkdir(parents=True)
        (b_symdir / f"dotfiles-{uid}").symlink_to(real_dir)
        _must_reject(b_symdir)
        assert not (real_dir / "reconcile.lock").exists()

        b_filedir = base / "filedir"
        b_filedir.mkdir()
        (b_filedir / f"dotfiles-{uid}").write_text("not a dir\n")
        _must_reject(b_filedir)

        b_symfile = base / "symfile"
        (b_symfile / f"dotfiles-{uid}").mkdir(parents=True, mode=0o700)
        sentinel = b_symfile / "sentinel.txt"
        sentinel.write_text("KEEP-ME\n")
        (b_symfile / f"dotfiles-{uid}/reconcile.lock").symlink_to(sentinel)
        _must_reject(b_symfile)
        assert sentinel.read_text() == "KEEP-ME\n"

        b_fifo = base / "fifo"
        (b_fifo / f"dotfiles-{uid}").mkdir(parents=True, mode=0o700)
        os.mkfifo(b_fifo / f"dotfiles-{uid}/reconcile.lock")
        _must_reject(b_fifo)

        b_hard = base / "hardlink"
        (b_hard / f"dotfiles-{uid}").mkdir(parents=True, mode=0o700)
        orig = b_hard / "original.txt"
        orig.write_text("do-not-chmod\n")
        os.chmod(orig, 0o644)
        os.link(orig, b_hard / f"dotfiles-{uid}/reconcile.lock")
        _must_reject(b_hard)
        assert (orig.stat().st_mode & 0o777) == 0o644


def test_chezmoi_hooks_and_single_pass_verify() -> None:
    if not (chezmoi := shutil.which("chezmoi")):
        return

    # 1. run_onchange_after_10-reconcile.sh.tmpl short-circuit guards & flag forwarding.
    with ReconcileEnv("dotfiles-hook-after-") as fixture:
        home = fixture.home
        rendered = subprocess.check_output(
            [chezmoi, "--source", str(ROOT), "--no-tty", "--override-data", json.dumps({"profile": "container", "host": ""}),
             "execute-template", "--file", str(ROOT / ".chezmoiscripts/run_onchange_after_10-reconcile.sh.tmpl")],
            env=fixture.env(), text=True,
        )
        script = home / "10-reconcile.sh"
        # Exercise the full-source fallback without modifying the actual runtime.
        source = f'CHEZMOI_SOURCE_DIR="{ROOT}"'
        assert source in rendered
        script.write_text(rendered.replace(source, f'CHEZMOI_SOURCE_DIR="{home}"'), encoding="utf-8")
        script.chmod(0o755)
        subprocess.run(["bash", "-n", str(script)], check=True)
        if sc := shutil.which("shellcheck"):
            subprocess.run([sc, "--severity=warning", str(script)], check=True)
        argv_log = home / "reconcile-argv.log"
        fake_rec = home / "app/runtime/dotfiles-reconcile"
        fake_rec.parent.mkdir(parents=True)
        fake_rec.write_text(f"#!/usr/bin/env python3\nimport json, sys\nwith open({str(argv_log)!r}, 'a', encoding='utf-8') as fh: fh.write(json.dumps(sys.argv[1:]) + '\\n')\n")
        fake_rec.chmod(0o755)
        base_env = {"HOME": str(home), "PATH": os.environ["PATH"]}

        for guard in ("DOTFILES_SYNC_MANAGED", "DOTFILES_RECONCILE_ACTIVE", "DOTFILES_UPGRADE_BATCH"):
            subprocess.run(["bash", str(script)], env={**base_env, guard: "1"}, check=True)
        assert not argv_log.exists()

        for extra_env, want_argv in (
            ({}, ["--from-chezmoi"]),
            ({"DOTFILES_NO_EXTERNALS": "1"}, ["--from-chezmoi", "--no-externals"]),
            ({"DOTFILES_SKIP_SYSTEM": "1"}, ["--from-chezmoi", "--no-sudo"]),
            ({"DOTFILES_SKIP_INITRAMFS": "1"}, ["--from-chezmoi", "--no-initramfs"]),
            (
                {"DOTFILES_NO_EXTERNALS": "1", "DOTFILES_SKIP_SYSTEM": "1", "DOTFILES_SKIP_INITRAMFS": "1"},
                ["--from-chezmoi", "--no-externals", "--no-sudo", "--no-initramfs"],
            ),
        ):
            argv_log.unlink(missing_ok=True)
            subprocess.run(["bash", str(script)], env={**base_env, **extra_env}, check=True)
            assert json.loads(argv_log.read_text().strip()) == want_argv

    # 2. Single-pass apply + chezmoi verify (WITHOUT --exclude scripts) + empty status.
    with tempfile.TemporaryDirectory(prefix="dotfiles-rec-verify-") as tmp:
        home = Path(tmp)
        base, env = apply_container(home)
        ver = subprocess.run([*base, "verify", "--exclude", "externals"], env=env, text=True, capture_output=True, check=False)
        assert ver.returncode == 0, f"chezmoi verify failed: {ver.stdout}\n{ver.stderr}"
        assert subprocess.check_output([*base, "status", "--exclude", "externals"], env=env, text=True).strip() == ""


def main() -> int:
    test_cli_scoping_and_fail_closed()
    test_secrets_bootstrap_and_hardening()
    test_overlay()
    test_private_system()
    test_pixi_cache()
    test_toolchain_pixi_mise_order_and_guards()
    test_mise_self_upgrade_prune()
    test_toolchain_fetch_handoff_shadow_and_no_externals()
    test_handoff_apt_and_direct_contracts()
    test_skills_sync_and_cli()
    test_integrations_pnpm_herdr_git_and_zotero_isolation()
    NetworkDigestTests("test_vpn_migration_ignores_subscription_order").debug()
    NetworkDigestTests("test_vpn_catalog_restart_boundary").debug()
    unittest.defaultTestLoader.loadTestsFromTestCase(WgRetirementTests).debug()
    test_network_service_plans()
    test_user_services_scoping_bus_and_errors()
    test_alma_rendered_policy_restart()
    test_user_services_deployed_digests()
    test_system_initramfs_and_disable_fail_closed()
    test_companion_execution()
    test_companions_boundary_and_transfer()
    test_first_boot_matrix()
    test_node_lock_hardening()
    test_chezmoi_hooks_and_single_pass_verify()
    print("ok       dotfiles-reconcile: CLI scoping, secrets, toolchain/handoff, skills, integrations, user-services, system, companions, first-boot, lock hardening, and single-pass verify pass")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
