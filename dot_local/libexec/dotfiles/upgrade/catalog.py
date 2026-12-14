"""Unified 4-layer target catalog (compiled reconcile.json SSOT + live fallback) and filter resolution."""

from __future__ import annotations

import difflib
import json
from pathlib import Path
import sys
import tomllib

from .model import ALL_LAYERS, LAYER_DESCS, TargetCatalog, TargetEntry, UpgradeFilter, short_mise_name
from .runner import pixi_home, xdg_config_home, xdg_data_home


def _load_toml(path: Path) -> dict:
    if not path.is_file():
        return {}
    try:
        data = tomllib.loads(path.read_text(encoding="utf-8"))
        return data if isinstance(data, dict) else {}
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


def _add_layer_groups(catalog: TargetCatalog) -> None:
    for layer in ALL_LAYERS:
        if layer not in catalog.groups:
            members = {(e.layer, e.id) for e in catalog.entries.values() if e.layer == layer and e.active}
            catalog.groups[layer] = (f"All {layer} items ({LAYER_DESCS[layer]})", members)


def _load_from_reconcile_json(path: Path, sheldon_dirs: dict[str, Path]) -> TargetCatalog | None:
    if not path.is_file():
        return None
    try:
        raw = json.loads(path.read_text(encoding="utf-8"))
    except (OSError, json.JSONDecodeError):
        return None
    if not isinstance(raw, dict):
        return None
    uc = raw.get("upgrade_catalog")
    if not isinstance(uc, dict) or not isinstance(uc.get("targets"), list):
        return None

    catalog = TargetCatalog(
        mise_release_age=str(uc.get("mise_release_age") or "1d"),
        sheldon_dirs=dict(sheldon_dirs),
        source=str(path),
        authoritative=True,
    )
    for item in uc["targets"]:
        if not isinstance(item, dict):
            continue
        layer = str(item.get("layer") or "")
        tid = str(item.get("id") or "")
        if layer not in ALL_LAYERS or not tid:
            continue
        backend_id = str(item.get("backend_id") or tid)
        aliases = tuple(str(a) for a in (item.get("aliases") or []) if isinstance(a, str) and a)
        channels_raw = item.get("channels")
        channels = (
            tuple(str(c) for c in channels_raw if isinstance(c, str) and c)
            if isinstance(channels_raw, list) and channels_raw
            else ("conda-forge",)
        )
        entry = TargetEntry(
            layer=layer,
            id=tid,
            backend_id=backend_id,
            kind=str(item.get("kind") or ""),
            policy=str(item.get("policy") or "latest"),
            requested=str(item.get("requested") or "latest"),
            aliases=aliases,
            channels=channels,
            is_git=bool(item.get("git", False)),
            description=str(item.get("description") or ""),
            active=True,
        )
        catalog.entries[(layer, tid)] = entry
        if layer == "mise":
            catalog.mise_friendly[backend_id] = tid

    # Compiled catalog is authoritative: do NOT enroll stray lock-only sheldon plugins
    # (catalog.sheldon_dirs already holds checkout paths for catalog-approved plugins).

    raw_groups = uc.get("groups")
    if isinstance(raw_groups, dict):
        for gname, gspec in raw_groups.items():
            if not isinstance(gspec, dict):
                continue
            desc = str(gspec.get("description") or gname)
            members: set[tuple[str, str]] = set()
            for token in gspec.get("members") or []:
                if isinstance(token, str) and ":" in token:
                    l, i = token.split(":", 1)
                    if (l, i) in catalog.entries:
                        members.add((l, i))
            catalog.groups[str(gname)] = (desc, members)

    _add_layer_groups(catalog)
    return catalog


def _classify_version_policy(ver: str) -> str:
    if not ver or ver == "latest":
        return "latest"
    if ver in ("lts", "stable", "nightly") or ver.endswith(".x"):
        return "track"
    return "exact"


def _load_fallback_catalog(
    env: dict[str, str],
    sheldon_dirs: dict[str, Path],
    source_dir: Path | None = None,
) -> TargetCatalog:
    """Fallback loader for environments where `reconcile.json` lacks `upgrade_catalog` yet."""
    catalog = TargetCatalog(sheldon_dirs=dict(sheldon_dirs), source="live-manifests")
    cfg_dir = xdg_config_home(env)

    # Optional enrichment from chezmoi source_dir (.chezmoidata/{mise,tools}.toml) via stdlib tomllib
    chezmoidata_mise: dict[str, dict] = {}
    backend_to_id: dict[str, str] = {}
    chezmoidata_tools: dict = {}
    if source_dir is not None and (source_dir / ".chezmoidata").is_dir():
        raw_m = _load_toml(source_dir / ".chezmoidata/mise.toml").get("mise")
        if isinstance(raw_m, dict):
            for tid, mspec in raw_m.items():
                if isinstance(tid, str) and isinstance(mspec, dict) and isinstance(mspec.get("tool"), str):
                    chezmoidata_mise[tid] = mspec
                    backend_to_id[mspec["tool"]] = tid
        chezmoidata_tools = _load_toml(source_dir / ".chezmoidata/tools.toml")

    # 1. mise (~/.config/mise/config.toml)
    mise_cfg = _load_toml(cfg_dir / "mise/config.toml")
    settings = mise_cfg.get("settings")
    if isinstance(settings, dict) and settings.get("minimum_release_age"):
        catalog.mise_release_age = str(settings["minimum_release_age"])
    mise_tools = mise_cfg.get("tools")
    if isinstance(mise_tools, dict):
        for backend, raw_val in mise_tools.items():
            if not isinstance(backend, str):
                continue
            ver = raw_val if isinstance(raw_val, str) else (
                str(raw_val.get("version") or "latest") if isinstance(raw_val, dict) else "latest"
            )
            tid = backend_to_id.get(backend) or short_mise_name(backend)
            aliases_list: list[str] = []
            spec_m = chezmoidata_mise.get(tid, {})
            bin_name = str(spec_m.get("bin") or "")
            if bin_name and bin_name != tid:
                aliases_list.append(bin_name)
            if backend != tid:
                aliases_list.append(backend)
            short_b = short_mise_name(backend)
            if short_b != tid and short_b not in aliases_list:
                aliases_list.append(short_b)
            catalog.entries[("mise", tid)] = TargetEntry(
                layer="mise",
                id=tid,
                backend_id=backend,
                kind="cli",
                policy=_classify_version_policy(ver),
                requested=ver,
                aliases=tuple(aliases_list),
                description=str(spec_m.get("description") or backend),
                active=True,
            )
            catalog.mise_friendly[backend] = tid

    # 2. pixi (${PIXI_HOME}/manifests/pixi-global.toml)
    pixi_cfg = _load_toml(pixi_home(env) / "manifests/pixi-global.toml")
    envs = pixi_cfg.get("envs")
    if isinstance(envs, dict):
        for env_name, env_spec in envs.items():
            if not isinstance(env_name, str) or not isinstance(env_spec, dict):
                continue
            ch_raw = env_spec.get("channels")
            channels = (
                tuple(str(c) for c in ch_raw if isinstance(c, str) and c)
                if isinstance(ch_raw, list) and ch_raw
                else ("conda-forge",)
            )
            deps = env_spec.get("dependencies") if isinstance(env_spec.get("dependencies"), dict) else {}
            is_git = any(isinstance(v, dict) and "git" in v for v in deps.values())
            exposed = env_spec.get("exposed") if isinstance(env_spec.get("exposed"), dict) else {}
            aliases = tuple(sorted(k for k in exposed if isinstance(k, str) and k != env_name))
            catalog.entries[("pixi", env_name)] = TargetEntry(
                layer="pixi",
                id=env_name,
                backend_id=env_name,
                kind="env",
                policy="latest",
                requested="*",
                aliases=aliases,
                channels=channels,
                is_git=is_git,
                description="pixi global environment",
                active=True,
            )

    # 3. fetch (~/.config/dotfiles/downloads.json)
    fetch_path = cfg_dir / "dotfiles/downloads.json"
    if fetch_path.is_file():
        try:
            fetch_raw = json.loads(fetch_path.read_text(encoding="utf-8"))
        except (OSError, json.JSONDecodeError):
            fetch_raw = {}
        resources = fetch_raw.get("resources") if isinstance(fetch_raw, dict) else None
        if isinstance(resources, dict):
            app_keys: set[tuple[str, str]] = set()
            font_keys: set[tuple[str, str]] = set()
            plugin_keys: set[tuple[str, str]] = set()
            for fid, fspec in resources.items():
                if not isinstance(fid, str) or not isinstance(fspec, dict):
                    continue
                if "fonts" in fspec:
                    kind = "font"
                    font_keys.add(("fetch", fid))
                elif str(fspec.get("filename") or "").endswith(".xpi"):
                    kind = "plugin"
                    plugin_keys.add(("fetch", fid))
                else:
                    kind = "app"
                    app_keys.add(("fetch", fid))
                tag = str(fspec.get("tag") or "")
                catalog.entries[("fetch", fid)] = TargetEntry(
                    layer="fetch",
                    id=fid,
                    backend_id=fid,
                    kind=kind,
                    policy="exact" if tag else "latest",
                    requested=tag or "latest",
                    description=f"fetch {kind}",
                    active=True,
                )
            catalog.groups["apps"] = ("Managed GUI/app downloads", app_keys)
            catalog.groups["fonts"] = ("Managed font families (fetch)", font_keys)
            catalog.groups["plugins"] = ("Managed Zotero plugins (fetch)", plugin_keys)

    # 4. sheldon (plugins.lock + plugins.toml)
    sheldon_cfg = _load_toml(cfg_dir / "sheldon/plugins.toml")
    raw_plugins = sheldon_cfg.get("plugins")
    cfg_plugins = raw_plugins if isinstance(raw_plugins, dict) else {}
    for pname in sorted(set(sheldon_dirs) | {str(k) for k in cfg_plugins}):
        catalog.entries[("sheldon", pname)] = TargetEntry(
            layer="sheldon",
            id=pname,
            backend_id=pname,
            kind="zsh",
            policy="latest",
            requested="HEAD",
            description="sheldon zsh plugin",
            active=True,
        )

    # Optional semantic & bundle groups from .chezmoidata/tools.toml
    raw_ug = chezmoidata_tools.get("upgrade_groups")
    if isinstance(raw_ug, dict):
        sheldon_keys = {k for k in catalog.entries if k[0] == "sheldon"}
        for gname, gspec in raw_ug.items():
            if not isinstance(gname, str) or not isinstance(gspec, dict):
                continue
            members: set[tuple[str, str]] = set()
            for mid in gspec.get("mise") or []:
                if ("mise", str(mid)) in catalog.entries:
                    members.add(("mise", str(mid)))
            for pid in gspec.get("packages") or []:
                if ("pixi", str(pid)) in catalog.entries:
                    members.add(("pixi", str(pid)))
            for did in gspec.get("downloads") or []:
                if ("fetch", str(did)) in catalog.entries:
                    members.add(("fetch", str(did)))
            if gspec.get("sheldon_all"):
                members |= sheldon_keys
            desc = str(gspec.get("description") or gname)
            catalog.groups[gname] = (desc, members)
            for al in gspec.get("aliases") or []:
                if isinstance(al, str) and al:
                    catalog.groups[al] = (desc, set(members))

    _add_layer_groups(catalog)
    return catalog


def load_catalog(env: dict[str, str]) -> TargetCatalog:
    """Load the unified 4-layer catalog (compiled reconcile.json SSOT with live fallback)."""
    sheldon_dirs = _load_sheldon_dirs(env)
    reconcile_path = xdg_config_home(env) / "dotfiles/reconcile.json"
    loaded = _load_from_reconcile_json(reconcile_path, sheldon_dirs)
    if loaded is not None:
        return loaded
    source_dir: Path | None = None
    if reconcile_path.is_file():
        try:
            raw = json.loads(reconcile_path.read_text(encoding="utf-8"))
            if isinstance(raw, dict) and isinstance(raw.get("source_dir"), str) and raw["source_dir"]:
                source_dir = Path(raw["source_dir"])
        except (OSError, json.JSONDecodeError):
            pass
    return _load_fallback_catalog(env, sheldon_dirs, source_dir=source_dir)


# --------------------------------------------------------------------------
# Target / @group / -x resolution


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
            if catalog.authoritative and not layer_ids:
                continue
            if layer_ids and layer_ids <= exc:
                continue
        final_layers.append(layer)

    if not final_layers:
        if catalog.authoritative and not catalog.entries and not targets and not excludes:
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
