"""Short-TTL read-only probe cache for `dotfiles upgrade`."""

from __future__ import annotations

import contextlib
import json
import os
from pathlib import Path
import tempfile
import time

from .model import LayerProbe
from .runner import pixi_home, xdg_cache_home, xdg_config_home, xdg_data_home, xdg_state_home

DEFAULT_TTL_SECONDS = 300


def cache_path(env: dict[str, str]) -> Path:
    return xdg_cache_home(env) / "dotfiles" / "upgrade-probe.json"


def epoch_path(env: dict[str, str]) -> Path:
    return xdg_cache_home(env) / "dotfiles" / "upgrade-probe.epoch"


def _read_epoch(env: dict[str, str]) -> int:
    path = epoch_path(env)
    if not path.is_file() or path.is_symlink():
        return 0
    try:
        return int(path.read_text(encoding="utf-8").strip())
    except (OSError, ValueError):
        return 0


def state_fingerprint(env: dict[str, str]) -> dict[str, int]:
    """Compute a cheap mtime_ns + invalidation-epoch fingerprint across local manifest/lock files."""
    watched = {
        "reconcile": xdg_config_home(env) / "dotfiles/reconcile.json",
        "mise_cfg": xdg_config_home(env) / "mise/config.toml",
        "pixi_manifest": pixi_home(env) / "manifests/pixi-global.toml",
        "fetch_manifest": xdg_config_home(env) / "dotfiles/downloads.json",
        "fetch_lock": xdg_state_home(env) / "dotfiles/downloads.lock.json",
        "sheldon_cfg": xdg_config_home(env) / "sheldon/plugins.toml",
        "sheldon_lock": xdg_data_home(env) / "sheldon/plugins.lock",
    }
    fp: dict[str, int] = {"invalidation_epoch": _read_epoch(env)}
    for key, path in watched.items():
        try:
            fp[key] = path.stat().st_mtime_ns
        except OSError:
            fp[key] = 0
    return fp


def load_cached_probes(
    env: dict[str, str],
    *,
    filter_sig: str,
    catalog_digest: str,
    now_flag: bool,
    check_rolling: bool,
) -> tuple[dict[str, LayerProbe], float] | None:
    """Return `(probes_by_layer, age_seconds)` if a fresh matching cache entry exists."""
    ttl = _ttl_seconds(env)
    if ttl <= 0:
        return None
    path = cache_path(env)
    if not path.is_file() or path.is_symlink():
        return None
    try:
        raw = json.loads(path.read_text(encoding="utf-8"))
    except (OSError, json.JSONDecodeError):
        return None
    if not isinstance(raw, dict) or raw.get("schema_version") != 2:
        return None
    created = raw.get("created_epoch")
    if not isinstance(created, (int, float)):
        return None
    age = time.time() - float(created)
    if age < 0 or age > ttl:
        return None
    if (
        raw.get("filter_sig") != filter_sig
        or raw.get("catalog_digest") != catalog_digest
        or raw.get("now_flag") != now_flag
        or raw.get("check_rolling") != check_rolling
    ):
        return None
    if raw.get("fingerprint") != state_fingerprint(env):
        return None
    probes_raw = raw.get("probes")
    if not isinstance(probes_raw, dict):
        return None
    probes: dict[str, LayerProbe] = {}
    for layer, pdata in probes_raw.items():
        if isinstance(pdata, dict):
            probes[str(layer)] = LayerProbe.from_cache_dict(pdata)
    return probes, age


def _ttl_seconds(env: dict[str, str]) -> int:
    raw = env.get("DOTFILES_UPGRADE_CACHE_TTL")
    if raw is None:
        return DEFAULT_TTL_SECONDS
    try:
        return max(0, int(raw))
    except ValueError:
        return DEFAULT_TTL_SECONDS


def save_cached_probes(
    env: dict[str, str],
    probes: dict[str, LayerProbe],
    *,
    filter_sig: str,
    catalog_digest: str,
    now_flag: bool,
    check_rolling: bool,
    expected_fingerprint: dict[str, int] | None = None,
) -> None:
    """Persist probe results if none of the layers errored and state did not change mid-probe."""
    ttl = _ttl_seconds(env)
    if ttl <= 0:
        return
    if any(p.status == "error" or p.failed_count > 0 for p in probes.values()):
        return
    current_fp = state_fingerprint(env)
    if expected_fingerprint is not None and current_fp != expected_fingerprint:
        # Local manifests/locks or invalidation epoch changed while probing — refuse to cache stale data.
        return
    path = cache_path(env)
    if path.parent.is_symlink():
        return
    payload = {
        "schema_version": 2,
        "created_epoch": time.time(),
        "filter_sig": filter_sig,
        "catalog_digest": catalog_digest,
        "now_flag": now_flag,
        "check_rolling": check_rolling,
        "fingerprint": current_fp,
        "probes": {layer: probe.to_cache_dict() for layer, probe in probes.items()},
    }
    try:
        path.parent.mkdir(parents=True, exist_ok=True)
        fd, tmp_name = tempfile.mkstemp(dir=str(path.parent), prefix=".upgrade-probe.tmp.")
        try:
            with os.fdopen(fd, "w", encoding="utf-8") as fh:
                fh.write(json.dumps(payload, indent=2) + "\n")
                fh.flush()
                os.fchmod(fh.fileno(), 0o600)
            os.replace(tmp_name, path)
        except BaseException:
            with contextlib.suppress(OSError):
                os.unlink(tmp_name)
            raise
    except OSError:
        pass


def invalidate_cache(env: dict[str, str]) -> None:
    """Remove probe cache and bump monotonic invalidation epoch so concurrent probes cannot repopulate it."""
    ep = epoch_path(env)
    if not ep.parent.is_symlink():
        with contextlib.suppress(OSError):
            ep.parent.mkdir(parents=True, exist_ok=True)
            next_val = max(time.time_ns(), _read_epoch(env) + 1)
            fd, tmp_name = tempfile.mkstemp(dir=str(ep.parent), prefix=".upgrade-epoch.tmp.")
            try:
                with os.fdopen(fd, "w", encoding="utf-8") as fh:
                    fh.write(f"{next_val}\n")
                    fh.flush()
                    os.fchmod(fh.fileno(), 0o600)
                os.replace(tmp_name, ep)
            except BaseException:
                with contextlib.suppress(OSError):
                    os.unlink(tmp_name)
                raise
    path = cache_path(env)
    if path.exists() or path.is_symlink():
        with contextlib.suppress(OSError):
            path.unlink()
