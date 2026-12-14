"""Load the applied upgrade catalog and resolve target filters."""

from __future__ import annotations

import difflib
import json
from pathlib import Path
import sys
import tomllib

from .model import ALL_LAYERS, TargetCatalog, TargetEntry, UpgradeFilter
from .runner import xdg_config_home, xdg_data_home


def _load_toml(path: Path) -> dict:
    if not path.is_file():
        return {}
    try:
        return tomllib.loads(path.read_text(encoding="utf-8"))
    except (OSError, tomllib.TOMLDecodeError):
        return {}


def _load_sheldon_dirs(env: dict[str, str]) -> dict[str, Path]:
    """Read local plugin checkout directories from sheldon's `plugins.lock` (honors XDG_DATA_HOME)."""
    lock_path = xdg_data_home(env) / "sheldon" / "plugins.lock"
    data = _load_toml(lock_path)
    out: dict[str, Path] = {}
    for entry in data.get("plugins") or []:
        if not isinstance(entry, dict):
            continue
        name = entry.get("name")
        dir_str = entry.get("dir")
        if isinstance(name, str) and name and isinstance(dir_str, str) and dir_str:
            out[name] = Path(dir_str)
    return out


def load_catalog(env: dict[str, str]) -> TargetCatalog:
    """Only deployed targets are managed. Local installs never expand this scope."""
    path = xdg_config_home(env) / "dotfiles/reconcile.json"
    try:
        raw = json.loads(path.read_text(encoding="utf-8"))
    except (OSError, ValueError) as exc:
        raise ValueError(f"cannot read upgrade catalog: {exc}") from exc

    uc = raw.get("upgrade_catalog") if isinstance(raw, dict) else None
    if not isinstance(uc, dict) or uc.get("schema_version") != 1:
        raise ValueError("missing or unsupported upgrade catalog")
    if not isinstance(uc.get("targets"), list) or not isinstance(uc.get("groups"), dict):
        raise ValueError("invalid upgrade catalog targets or groups")

    catalog = TargetCatalog(
        mise_release_age=str(uc.get("mise_release_age") or "1d"),
        sheldon_dirs=_load_sheldon_dirs(env),
        source=str(path),
    )
    for item in uc["targets"]:
        if not isinstance(item, dict):
            raise ValueError("invalid upgrade catalog entry")
        layer, tid, backend_id = (item.get(k) for k in ("layer", "id", "backend_id"))
        if (
            layer not in ALL_LAYERS
            or not all(isinstance(x, str) and x.strip() and not x.startswith("-") for x in (tid, backend_id))
            or (layer, tid) in catalog.entries
            or item.get("policy") not in ("latest", "track", "exact", "rolling")
        ):
            raise ValueError("invalid or duplicate upgrade catalog target")
        aliases = item.get("aliases", [])
        channels = item.get("channels", ["conda-forge"])
        if not all(isinstance(seq, list) and all(isinstance(x, str) for x in seq) for seq in (aliases, channels)):
            raise ValueError(f"invalid aliases or channels for {layer}:{tid}")
        entry = TargetEntry(
            layer=layer,
            id=tid,
            backend_id=backend_id,
            kind=str(item.get("kind") or ""),
            policy=item["policy"],
            requested=str(item.get("requested") or "latest"),
            aliases=tuple(aliases),
            channels=tuple(channels),
            is_git=bool(item.get("git", False)),
            description=str(item.get("description") or ""),
        )
        catalog.entries[(layer, tid)] = entry
        if layer == "mise":
            catalog.mise_friendly[backend_id] = tid

    for name, group in uc["groups"].items():
        if not isinstance(group, dict) or not isinstance(group.get("members"), list):
            raise ValueError(f"invalid upgrade group @{name}")
        members = set()
        for key in group["members"]:
            if not isinstance(key, str) or ":" not in key:
                raise ValueError(f"invalid member of @{name}")
            layer, tid = key.split(":", 1)
            if (layer, tid) in catalog.entries:
                members.add((layer, tid))
        catalog.groups[name] = (str(group.get("description") or name), members)
    return catalog


def _resolve_single_token(
    token: str,
    catalog: TargetCatalog,
    allowed_layers: list[str],
    notices: list[str],
) -> set[tuple[str, str]]:
    tok = token.strip()
    if not tok:
        return set()

    # 1. @group
    if tok.startswith("@"):
        gname = tok[1:]
        if gname not in catalog.groups:
            suggestions = difflib.get_close_matches(gname, sorted(catalog.groups), n=3, cutoff=0.5)
            hint = f" (did you mean {', '.join('@' + s for s in suggestions)}?)" if suggestions else ""
            raise ValueError(f"unknown group {tok!r}{hint}; run `dotfiles upgrade --list-targets`")
        _desc, members = catalog.groups[gname]
        scoped = {(l, i) for (l, i) in members if l in allowed_layers}
        if not scoped:
            if members:
                raise ValueError(f"group {tok!r} has no members inside --only {','.join(allowed_layers)}")
            raise ValueError(f"group {tok!r} has no active targets on this machine")
        return scoped

    # 2. Explicit layer:id (note: mise backends also contain ':', like `aqua:cli/cli`)
    if ":" in tok:
        prefix, rest = tok.split(":", 1)
        if prefix in ALL_LAYERS:
            if prefix not in allowed_layers:
                raise ValueError(f"target {tok!r} is outside --only {','.join(allowed_layers)}")
            if (prefix, rest) in catalog.entries:
                return {(prefix, rest)}
            # Match by backend_id or alias within that layer
            matches = [
                (e.layer, e.id)
                for e in catalog.entries.values()
                if e.layer == prefix and (e.backend_id == rest or rest in e.aliases)
            ]
            if len(matches) == 1:
                return set(matches)
            if len(matches) > 1:
                opts = ", ".join(f"{l}:{i}" for l, i in sorted(matches))
                raise ValueError(f"ambiguous target {tok!r}; specify one of: {opts}")
            candidates = sorted(e.id for e in catalog.entries.values() if e.layer == prefix)
            suggestions = difflib.get_close_matches(rest, candidates, n=3, cutoff=0.55)
            hint = f" (did you mean {', '.join(prefix + ':' + s for s in suggestions)}?)" if suggestions else ""
            raise ValueError(f"unknown target {tok!r}{hint}")

    # 3. Exact ID match across allowed layers (takes precedence over aliases & layer names)
    exact = [(e.layer, e.id) for e in catalog.entries.values() if e.layer in allowed_layers and e.id == tok]
    if len(exact) == 1:
        matched = exact[0]
        if tok in ALL_LAYERS and matched[0] != tok:
            notices.append(f"note: '{tok}' matched {matched[0]}:{matched[1]} (use @{tok} for the whole {tok} layer)")
        return {matched}
    if len(exact) > 1:
        opts = ", ".join(f"{l}:{i}" for l, i in sorted(exact))
        raise ValueError(f"ambiguous target {tok!r} matches multiple layers; specify one of: {opts}")

    # 4. Exact backend_id or alias match across allowed layers
    alias_hits = sorted(
        {
            (e.layer, e.id)
            for e in catalog.entries.values()
            if e.layer in allowed_layers and (e.backend_id == tok or tok in e.aliases)
        }
    )
    if len(alias_hits) == 1:
        return set(alias_hits)
    if len(alias_hits) > 1:
        opts = ", ".join(f"{l}:{i}" for l, i in alias_hits)
        raise ValueError(f"ambiguous alias {tok!r}; specify one of: {opts}")

    # 5. Bare layer name fallback if no item shares that name (e.g. `pixi` or `fetch`)
    if tok in ALL_LAYERS and tok in allowed_layers:
        _desc, members = catalog.groups.get(tok, ("", set()))
        if members:
            notices.append(f"note: '{tok}' matched layer @{tok}")
            return set(members)

    # 6. Unknown target -> helpful fuzzy suggestions
    pool: list[str] = []
    for e in catalog.entries.values():
        if e.layer in allowed_layers:
            pool.append(e.id)
            pool.extend(e.aliases)
    for g in catalog.groups:
        pool.append(f"@{g}")
    suggestions = difflib.get_close_matches(tok, sorted(set(pool)), n=3, cutoff=0.55)
    hint = f" (did you mean {', '.join(suggestions)}?)" if suggestions else ""
    raise ValueError(f"unknown target {tok!r}{hint}; run `dotfiles upgrade --list-targets`")


def resolve_filters(
    targets: list[str],
    excludes: list[str],
    only_layers: list[str] | None,
    catalog: TargetCatalog,
) -> UpgradeFilter:
    """Resolve positional targets, `-x/--exclude`, and `--only` into an UpgradeFilter."""
    if only_layers:
        seen: list[str] = []
        for raw in only_layers:
            for part in raw.split(","):
                name = part.strip()
                if not name:
                    continue
                if name not in ALL_LAYERS:
                    raise ValueError(f"unknown layer {name!r}; expected one of {', '.join(ALL_LAYERS)}")
                if name not in seen:
                    seen.append(name)
        allowed_layers = seen
    else:
        allowed_layers = list(ALL_LAYERS)

    notices: list[str] = []
    include_map: dict[str, set[str] | None] = {layer: None for layer in allowed_layers}
    exclude_map: dict[str, set[str]] = {layer: set() for layer in allowed_layers}

    if targets:
        selected_pairs: set[tuple[str, str]] = set()
        for tok in targets:
            selected_pairs |= _resolve_single_token(tok, catalog, allowed_layers, notices)
        active_layers = [l for l in allowed_layers if any(pl == l for pl, _ in selected_pairs)]
        include_map = {
            l: {i for pl, i in selected_pairs if pl == l}
            for l in active_layers
        }
        allowed_layers = active_layers

    if excludes:
        for raw in excludes:
            for part in raw.split(","):
                tok = part.strip()
                if not tok:
                    continue
                # Excludes may reference items outside currently included layers gracefully if group/layer
                if tok.startswith("@") and tok[1:] in catalog.groups:
                    _, members = catalog.groups[tok[1:]]
                    for pl, pi in members:
                        if pl in exclude_map:
                            exclude_map[pl].add(pi)
                    continue
                try:
                    pairs = _resolve_single_token(tok, catalog, list(ALL_LAYERS), [])
                except ValueError as exc:
                    raise ValueError(f"invalid --exclude {tok!r}: {exc}") from None
                for pl, pi in pairs:
                    if pl in exclude_map:
                        exclude_map[pl].add(pi)

    # Prune any layer where every included item was excluded (or absent from authoritative catalog)
    final_layers: list[str] = []
    for layer in allowed_layers:
        inc = include_map.get(layer)
        exc = exclude_map.get(layer, set())
        if inc is not None:
            remaining = inc - exc
            if not remaining:
                continue
            include_map[layer] = remaining
        else:
            layer_ids = catalog.active_ids(layer)
            if not layer_ids:
                continue
            if layer_ids and layer_ids <= exc:
                continue
        final_layers.append(layer)

    if not final_layers:
        if not catalog.entries and not targets and not excludes:
            return UpgradeFilter(
                layers=[],
                include={},
                exclude={},
                raw_targets=[],
                raw_excludes=[],
                notices=notices,
            )
        raise ValueError("all targets were excluded; nothing left to check")

    return UpgradeFilter(
        layers=final_layers,
        include={l: include_map[l] for l in final_layers},
        exclude={l: exclude_map.get(l, set()) for l in final_layers},
        raw_targets=list(targets),
        raw_excludes=list(excludes),
        notices=notices,
    )


def format_target_list_json(catalog: TargetCatalog) -> dict:
    groups_out = {}
    for gname in sorted(catalog.groups):
        desc, members = catalog.groups[gname]
        groups_out[gname] = {
            "description": desc,
            "members": sorted(f"{l}:{i}" for l, i in members),
        }
    targets_out = {}
    for layer in ALL_LAYERS:
        entries = catalog.by_layer(layer)
        targets_out[layer] = [
            {
                "id": e.id,
                "backend_id": e.backend_id,
                "kind": e.kind,
                "policy": e.policy,
                "requested": e.requested,
                "aliases": list(e.aliases),
                "description": e.description,
            }
            for e in entries
        ]
    return {
        "schema_version": 2,
        "catalog_source": catalog.source,
        "mise_release_age": catalog.mise_release_age,
        "groups": groups_out,
        "targets": targets_out,
    }


def print_target_list(catalog: TargetCatalog, stream=None) -> None:
    out = sys.stdout if stream is None else stream
    out.write("Groups (@group):\n")
    for gname in sorted(catalog.groups):
        desc, members = catalog.groups[gname]
        if not members:
            continue
        out.write(f"  @{gname:<14} {len(members):>3} items  {desc}\n")
    out.write("\nTargets by layer:\n")
    for layer in ALL_LAYERS:
        entries = catalog.by_layer(layer)
        if not entries:
            continue
        out.write(f"  {layer} ({len(entries)}):\n")
        for e in entries:
            pin = f" [pinned:{e.requested}]" if e.policy == "exact" else (f" [{e.requested}]" if e.policy == "track" else "")
            aliases = f"  aliases: {', '.join(e.aliases[:3])}" if e.aliases else ""
            out.write(f"    {e.id:<30} {e.kind:<8}{pin}{aliases}\n")
