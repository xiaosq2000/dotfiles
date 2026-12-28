"""Secrets domain: optional Bitwarden age identity bootstrap on personal trust hosts."""

from __future__ import annotations

import contextlib
import errno
import os
import secrets as pysecrets
import stat
from pathlib import Path

from .common import DomainOutcome, ReconcileContext, age_key, resolve_tool, run_cmd


def _unsafe_identity_outcome(ctx: ReconcileContext, detail: str) -> DomainOutcome:
    msg = f"unsafe age identity path: {detail}"
    ctx.warn(f"age-identity: {msg}")
    return DomainOutcome(
        "secrets",
        status="error",
        summary=msg,
        reason="unsafe_identity_path",
        retry_hint="Fix the symlink or non-regular file at the age identity path and run `dotfiles sync`",
        issues=[msg],
    )


def _present_outcome(*, sync_keyless: bool, installed_rel: str | None = None) -> DomainOutcome:
    actions = [f"installed ~/{installed_rel}"] if installed_rel else []
    if sync_keyless:
        return DomainOutcome(
            "secrets",
            status="deferred",
            summary="age identity installed; encrypted targets pending apply",
            reason="key_installed_apply_pending",
            retry_hint="Age identity installed; run `dotfiles sync` to deploy encrypted files",
            actions=actions,
        )
    summary = "age identity installed" if installed_rel else "age identity present"
    return DomainOutcome("secrets", status="ok", summary=summary, actions=actions)


def _parse_relative_identity(identity_rel: str) -> tuple[str, ...] | None:
    if not identity_rel:
        return None
    p = Path(identity_rel)
    if p.is_absolute():
        return None
    parts = tuple(part for part in p.parts if part not in ("", "."))
    if not parts or ".." in parts:
        return None
    return parts


def _inspect_identity_path(ctx: ReconcileContext, rel_parts: tuple[str, ...]) -> tuple[str | None, str]:
    """Validate every ancestor under $HOME and the target path using lstat (no symlinks).

    Returns (error_detail_or_None, state) where state is 'absent' | 'empty' | 'present'.
    """
    cur = ctx.home
    for part in rel_parts[:-1]:
        cur = cur / part
        try:
            st = os.lstat(cur)
        except FileNotFoundError:
            continue
        except OSError as exc:
            return (f"{cur}: {exc}", "error")
        if stat.S_ISLNK(st.st_mode) or not stat.S_ISDIR(st.st_mode):
            return (f"{cur} is a symlink or non-directory", "error")

    identity = ctx.home.joinpath(*rel_parts)
    try:
        st = os.lstat(identity)
    except FileNotFoundError:
        return (None, "absent")
    except OSError as exc:
        return (f"{identity}: {exc}", "error")
    if stat.S_ISLNK(st.st_mode) or not stat.S_ISREG(st.st_mode):
        return (f"{identity} is a symlink or non-regular file", "error")
    return (None, "present" if st.st_size > 0 else "empty")


def _open_safe_parent_dir(ctx: ReconcileContext, rel_parts: tuple[str, ...]) -> tuple[str | None, int]:
    """Create/validate ancestor dirs without following symlinks and return a hardened leaf dir_fd."""
    cur = ctx.home
    parent_parts = rel_parts[:-1]
    for idx, part in enumerate(parent_parts):
        cur = cur / part
        mode = 0o700 if idx == len(parent_parts) - 1 else 0o755
        try:
            os.mkdir(cur, mode)
        except FileExistsError:
            pass
        except OSError as exc:
            return (f"{cur}: {exc}", -1)
        try:
            st = os.lstat(cur)
        except OSError as exc:
            return (f"{cur}: {exc}", -1)
        if stat.S_ISLNK(st.st_mode) or not stat.S_ISDIR(st.st_mode):
            return (f"{cur} is a symlink or non-directory", -1)

    dir_flags = os.O_RDONLY | getattr(os, "O_DIRECTORY", 0) | getattr(os, "O_NOFOLLOW", 0)
    try:
        dir_fd = os.open(str(cur), dir_flags)
    except OSError as exc:
        if exc.errno in (errno.ELOOP, errno.ENOTDIR):
            return (f"{cur} is a symlink or non-directory", -1)
        return (f"{cur}: {exc}", -1)

    ok = False
    try:
        st = os.fstat(dir_fd)
        if not stat.S_ISDIR(st.st_mode):
            return (f"{cur} is not a directory", -1)
        if st.st_uid != os.geteuid():
            return (f"{cur} is owned by uid {st.st_uid}, expected {os.geteuid()}", -1)
        if parent_parts:
            os.fchmod(dir_fd, 0o700)
        elif st.st_mode & 0o022:
            return (f"{cur} is group- or world-writable ({oct(stat.S_IMODE(st.st_mode))})", -1)
        ok = True
    except OSError as exc:
        return (f"{cur}: {exc}", -1)
    finally:
        if not ok:
            os.close(dir_fd)
    return (None, dir_fd)


def _unlink_empty_regular(name: str, identity: Path, *, dir_fd: int) -> str | None:
    """Remove identity ONLY if it is still a 0-byte regular non-symlink file. Returns error detail or None."""
    flags = os.O_RDONLY | os.O_NONBLOCK | getattr(os, "O_NOFOLLOW", 0)
    try:
        fd = os.open(name, flags, dir_fd=dir_fd)
    except FileNotFoundError:
        return None
    except OSError as exc:
        if exc.errno == errno.ELOOP:
            return f"{identity} is a symlink"
        return f"{identity}: {exc}"
    try:
        st = os.fstat(fd)
        if not stat.S_ISREG(st.st_mode):
            return f"{identity} is not a regular file"
        if st.st_size == 0:
            with contextlib.suppress(FileNotFoundError):
                os.unlink(name, dir_fd=dir_fd)
        return None
    finally:
        os.close(fd)


def reconcile_secrets(ctx: ReconcileContext) -> DomainOutcome:
    tiers = {"public": (), "shared": ("shared",), "personal": ("shared", "personal")}[ctx.trust]
    outcomes = [_ensure_identity(ctx, key, tier) for tier in tiers if (key := age_key(ctx.config, tier))["ageRecipient"]]
    if not outcomes:
        return DomainOutcome("secrets", summary="not required on this host", reason="not_selected")
    result = max(outcomes, key=lambda out: ("ok", "deferred", "error").index(out.status))
    result.actions = [action for out in outcomes for action in out.actions]
    result.issues = [issue for out in outcomes for issue in out.issues]
    return result


def _ensure_identity(ctx: ReconcileContext, secrets: dict[str, str], tier: str) -> DomainOutcome:
    recipient = secrets["ageRecipient"]
    identity_rel = secrets["ageIdentity"]
    item = secrets["bitwardenItem"]
    field = secrets["bitwardenField"]

    rel_parts = _parse_relative_identity(identity_rel)
    if rel_parts is None:
        return _unsafe_identity_outcome(ctx, f"invalid relative path {identity_rel!r}")

    identity = ctx.home.joinpath(*rel_parts)
    err_detail, path_state = _inspect_identity_path(ctx, rel_parts)
    if err_detail is not None:
        return _unsafe_identity_outcome(ctx, err_detail)

    sync_keyless = tier == "shared" and ctx.trigger == "sync" and ctx.env.get("DOTFILES_SYNC_KEYLESS") == "1"
    if path_state == "present":
        return _present_outcome(sync_keyless=sync_keyless)

    if ctx.trust != "personal":
        copy_hint = (
            f'Copy ~/{identity_rel} once from a personal host: '
            f'key="$(rbw get "{item}")" && printf "%s\\n" "$key" | grep -q "^AGE-SECRET-KEY-" && '
            f'printf "%s\\n" "$key" | ssh <this-host> '
            f"'umask 077 && mkdir -p ~/.config/chezmoi && tmp=$(mktemp ~/.config/chezmoi/key.txt.XXXXXX) "
            f'&& cat > "$tmp" && chmod 600 "$tmp" && mv -f "$tmp" ~/.config/chezmoi/key.txt\''
        )
        ctx.warn(
            "age-identity: this host does not have trust = personal "
            "(no full Bitwarden bootstrap)."
        )
        ctx.warn(f"age-identity: {copy_hint}")
        return DomainOutcome(
            "secrets",
            status="deferred",
            summary="age identity absent (non-personal trust)",
            reason="non_personal_trust",
            retry_hint=copy_hint,
        )

    rbw = resolve_tool("rbw", ctx.env, ctx.home)
    if not rbw:
        msg = "rbw not found; it comes from the keyring bundle in .chezmoidata/tools.toml"
        ctx.warn(f"age-identity: {msg}")
        return DomainOutcome(
            "secrets",
            status="deferred",
            summary="rbw not installed yet",
            reason="rbw_missing",
            retry_hint="Run `rbw unlock && dotfiles sync` after mise installs rbw",
        )

    if run_cmd([rbw, "unlocked"], env=ctx.env, timeout=15).returncode != 0:
        ctx.warn("age-identity: the Bitwarden vault is locked; run `rbw unlock && dotfiles sync`")
        return DomainOutcome(
            "secrets",
            status="deferred",
            summary="Bitwarden vault locked",
            reason="vault_locked",
            retry_hint="Run `rbw unlock && dotfiles sync`",
        )

    age_keygen = resolve_tool("age-keygen", ctx.env, ctx.home)
    if not age_keygen:
        msg = "age-keygen not found; cannot verify age identity recipient"
        ctx.warn(f"age-identity: {msg}")
        return DomainOutcome(
            "secrets",
            status="deferred",
            summary="age-keygen not installed yet",
            reason="age_keygen_missing",
            retry_hint="Install age and run `dotfiles sync`",
        )

    if ctx.dry_run:
        return DomainOutcome(
            "secrets",
            status="ok",
            summary=f"would fetch {identity_rel} from Bitwarden",
            actions=[f"fetch {item} -> ~/{identity_rel}"],
        )

    cmd = [rbw, "get", *(["--field", field] if field else []), item]
    res = run_cmd(cmd, env=ctx.env, timeout=30)
    if res.returncode != 0 or not res.stdout.strip():
        msg = f"could not read Bitwarden item '{item}'"
        ctx.warn(f"age-identity: {msg}")
        return DomainOutcome(
            "secrets",
            status="deferred",
            summary=msg,
            reason="rbw_get_failed",
            retry_hint="Verify Bitwarden entry and run `dotfiles sync`",
            issues=[msg],
        )

    content = res.stdout
    if not any(line.startswith("AGE-SECRET-KEY-") for line in content.splitlines()):
        msg = f"'{item}' does not contain a line starting with AGE-SECRET-KEY-"
        ctx.warn(f"age-identity: {msg}")
        return DomainOutcome("secrets", status="error", summary=msg, reason="invalid_age_key", issues=[msg])

    parent_err, dir_fd = _open_safe_parent_dir(ctx, rel_parts)
    if parent_err is not None:
        return _unsafe_identity_outcome(ctx, parent_err)

    fd = -1
    tmp_base = ""
    installed_new = False
    try:
        open_flags = os.O_WRONLY | os.O_CREAT | os.O_EXCL | getattr(os, "O_NOFOLLOW", 0)
        for _ in range(16):
            cand = f".key.txt.{os.getpid()}.{pysecrets.token_hex(6)}"
            try:
                fd = os.open(cand, open_flags, 0o600, dir_fd=dir_fd)
                tmp_base = cand
                break
            except FileExistsError:
                continue
        else:
            return _unsafe_identity_outcome(ctx, f"could not allocate unique temp file in {identity.parent}")

        with os.fdopen(fd, "w", encoding="utf-8") as fh:
            fd = -1
            os.fchmod(fh.fileno(), 0o600)
            fh.write(content)
            fh.flush()
            os.fsync(fh.fileno())
            staged_st = os.fstat(fh.fileno())

        pub = run_cmd([age_keygen, "-y", str(identity.parent / tmp_base)], env=ctx.env, timeout=15)
        got = pub.stdout.strip() if pub.returncode == 0 else ""
        if not got:
            msg = f"the key in '{item}' could not be parsed by age-keygen"
            ctx.warn(f"age-identity: {msg}")
            return DomainOutcome("secrets", status="error", summary=msg, reason="age_keygen_parse_failed", issues=[msg])
        if got != recipient:
            msg = f"the key in '{item}' is for {got}, expected {recipient}"
            ctx.warn(f"age-identity: {msg}")
            return DomainOutcome("secrets", status="error", summary=msg, reason="recipient_mismatch", issues=[msg])

        # Verify the staged directory entry still identifies our exact 0600 verified inode.
        cur_st = os.lstat(tmp_base, dir_fd=dir_fd)
        if (
            not stat.S_ISREG(cur_st.st_mode)
            or cur_st.st_dev != staged_st.st_dev
            or cur_st.st_ino != staged_st.st_ino
            or stat.S_IMODE(cur_st.st_mode) != 0o600
        ):
            return _unsafe_identity_outcome(ctx, f"staged key {identity.parent / tmp_base} changed during verification")

        # Re-check target path safely: only remove if it is still a 0-byte regular file.
        empty_err = _unlink_empty_regular(identity.name, identity, dir_fd=dir_fd)
        if empty_err is not None:
            return _unsafe_identity_outcome(ctx, empty_err)

        # Atomic no-clobber install bound to dir_fd: never overwrite a concurrently installed key.
        try:
            os.link(tmp_base, identity.name, src_dir_fd=dir_fd, dst_dir_fd=dir_fd)
            installed_new = True
        except FileExistsError:
            err_after, state_after = _inspect_identity_path(ctx, rel_parts)
            if err_after is not None:
                return _unsafe_identity_outcome(ctx, err_after)
            if state_after != "present":
                return _unsafe_identity_outcome(ctx, f"{identity} changed concurrently to {state_after}")

        if installed_new:
            with contextlib.suppress(OSError):
                os.fsync(dir_fd)
    finally:
        if fd >= 0:
            with contextlib.suppress(OSError):
                os.close(fd)
        if tmp_base:
            with contextlib.suppress(OSError):
                os.unlink(tmp_base, dir_fd=dir_fd)
        os.close(dir_fd)

    if installed_new:
        ctx.log(f"age-identity: installed {identity}")
        return _present_outcome(sync_keyless=sync_keyless, installed_rel=identity_rel)
    return _present_outcome(sync_keyless=sync_keyless)
