"""Secrets domain: optional Bitwarden age identity bootstrap on vault hosts."""

from __future__ import annotations

import contextlib
import os
from pathlib import Path
import tempfile

from .common import DomainOutcome, ReconcileContext, resolve_tool, run_cmd


def reconcile_secrets(ctx: ReconcileContext) -> DomainOutcome:
    """Fetch age identity via rbw on vault-enabled hosts; fail-open otherwise."""
    secrets = ctx.config.get("secrets") or {}
    recipient = str(secrets.get("ageRecipient") or "").strip()
    identity_rel = str(secrets.get("ageIdentity") or ".config/chezmoi/key.txt").strip()
    item = str(secrets.get("bitwardenItem") or "chezmoi age identity").strip()
    field = str(secrets.get("bitwardenField") or "").strip()

    if not recipient or not ctx.has_bundle("secrets"):
        return DomainOutcome("secrets", status="ok", summary="not required on this host")

    identity = ctx.home / identity_rel
    if identity.is_file() and identity.stat().st_size > 0:
        return DomainOutcome("secrets", status="ok", summary="age identity present")

    if not ctx.has_bundle("vault"):
        copy_hint = (
            f'Copy ~/{identity_rel} once from a personal vault host (workstation/laptop): '
            f'key="$(rbw get "{item}")" && printf "%s\\n" "$key" | grep -q "^AGE-SECRET-KEY-" && '
            f'printf "%s\\n" "$key" | ssh <this-host> '
            f"'umask 077 && mkdir -p ~/.config/chezmoi && tmp=$(mktemp ~/.config/chezmoi/key.txt.XXXXXX) "
            f'&& cat > "$tmp" && chmod 600 "$tmp" && mv -f "$tmp" ~/.config/chezmoi/key.txt\''
        )
        ctx.warn(
            "age-identity: this host does not include the personal vault bundle "
            "(no full Bitwarden client)."
        )
        ctx.warn(f"age-identity: {copy_hint}")
        return DomainOutcome(
            "secrets",
            status="deferred",
            summary="age identity absent (no vault bundle)",
            reason="no_vault_bundle",
            retry_hint=copy_hint,
        )

    rbw = resolve_tool("rbw", ctx.env, ctx.home)
    if not rbw:
        msg = "rbw not found; it comes from the vault bundle in .chezmoidata/tools.toml"
        ctx.warn(f"age-identity: {msg}")
        return DomainOutcome(
            "secrets",
            status="deferred",
            summary="rbw not installed yet",
            reason="rbw_missing",
            retry_hint="Run `dotfiles sync` after pixi installs rbw",
        )

    unlocked = run_cmd([rbw, "unlocked"], env=ctx.env, timeout=15)
    if unlocked.returncode != 0:
        ctx.warn("age-identity: the Bitwarden vault is locked; run `rbw unlock && dotfiles sync`")
        return DomainOutcome(
            "secrets",
            status="deferred",
            summary="Bitwarden vault locked",
            reason="vault_locked",
            retry_hint="Run `rbw unlock && dotfiles sync`",
        )

    if ctx.dry_run:
        return DomainOutcome(
            "secrets",
            status="ok",
            summary=f"would fetch {identity_rel} from Bitwarden",
            actions=[f"fetch {item} -> ~/{identity_rel}"],
        )

    cmd = [rbw, "get"]
    if field:
        cmd.extend(["--field", field])
    cmd.append(item)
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
        return DomainOutcome(
            "secrets",
            status="error",
            summary=msg,
            reason="invalid_age_key",
            issues=[msg],
        )

    identity.parent.mkdir(parents=True, exist_ok=True)
    fd, tmp_name = tempfile.mkstemp(dir=str(identity.parent), prefix=".key.txt.")
    try:
        with os.fdopen(fd, "w", encoding="utf-8") as fh:
            os.fchmod(fh.fileno(), 0o600)
            fh.write(content)
            fh.flush()
            os.fsync(fh.fileno())
        age_keygen = resolve_tool("age-keygen", ctx.env, ctx.home)
        if age_keygen:
            pub = run_cmd([age_keygen, "-y", tmp_name], env=ctx.env, timeout=15)
            got = pub.stdout.strip() if pub.returncode == 0 else ""
            if not got:
                msg = f"the key in '{item}' could not be parsed by age-keygen"
                ctx.warn(f"age-identity: {msg}")
                return DomainOutcome(
                    "secrets",
                    status="error",
                    summary=msg,
                    reason="age_keygen_parse_failed",
                    issues=[msg],
                )
            if got != recipient:
                msg = f"the key in '{item}' is for {got}, expected {recipient}"
                ctx.warn(f"age-identity: {msg}")
                return DomainOutcome(
                    "secrets",
                    status="error",
                    summary=msg,
                    reason="recipient_mismatch",
                    issues=[msg],
                )
        os.chmod(tmp_name, 0o600)
        os.replace(tmp_name, identity)
    except BaseException:
        with contextlib.suppress(OSError):
            os.unlink(tmp_name)
        raise
    else:
        if Path(tmp_name).exists():
            with contextlib.suppress(OSError):
                os.unlink(tmp_name)

    ctx.log(f"age-identity: installed {identity}")
    return DomainOutcome(
        "secrets",
        status="ok",
        summary="age identity installed",
        actions=[f"installed ~/{identity_rel}"],
    )
