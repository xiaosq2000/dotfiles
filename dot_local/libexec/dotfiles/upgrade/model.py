"""Domain models, version comparators, and formatting primitives for `dotfiles upgrade`."""

from __future__ import annotations

from dataclasses import dataclass, field
import datetime
import os
from pathlib import Path
import re
import sys

ALL_LAYERS: tuple[str, ...] = ("mise", "pixi", "fetch", "sheldon")
LAYER_DESCS: dict[str, str] = {
    "mise": "CLIs, runtimes, LSPs, and agents",
    "pixi": "Global environments",
    "fetch": "Managed apps, fonts, and plugins",
    "sheldon": "Zsh plugins",
    "reconcile": "Reconciling runtime integrations",
    "doctor": "Verifying host state",
}

ANSI_RE = re.compile(r"\x1b(?:\[[0-9;]*[A-Za-z]|\]8;;[^\x1b\x07]*(?:\x1b\\|\x07))")
HEX_SHA_RE = re.compile(r"^[0-9a-fA-F]{7,40}$")
SEMVER_RE = re.compile(
    r"^(?:[A-Za-z][A-Za-z0-9._-]*?[-_]?)?v?(\d+)\.(\d+)(?:\.(\d+))?(?:[-.+]?([0-9A-Za-z.-]+))?$"
)
HUMAN_SIZE_RE = re.compile(r"^\s*([0-9]+(?:\.[0-9]+)?)\s*([KMGTP]?i?B|B)\s*$", re.IGNORECASE)
GITHUB_RELEASE_URL_RE = re.compile(r"^https://github\.com/([^/]+)/([^/]+)/releases/tag/(.+)$")
GITHUB_REMOTE_RE = re.compile(
    r"^(?:https?://github\.com/|git@github\.com:|ssh://git@github\.com/)([^/]+)/([^/]+?)(?:\.git)?/?$"
)
SHELDON_UPDATED_RE = re.compile(r"Updated\s+(\S+)\s+\(([0-9a-fA-F]+)\s+to\s+([0-9a-fA-F]+)\)")


# --------------------------------------------------------------------------
# Data models (strict separation of discovery, eligibility, and authorization)


@dataclass(frozen=True)
class Change:
    """Single realized version change after applying an upgrade."""

    name: str
    old: str | None
    new: str | None
    kind: str = "updated"  # updated | installed | removed | available | pinned
    note: str | None = None


@dataclass(frozen=True)
class TargetEntry:
    """Authoritative catalog entry for one upgradeable item."""

    layer: str
    id: str
    backend_id: str
    kind: str = ""  # cli | env | app | font | plugin | zsh
    policy: str = "latest"  # latest | track | exact
    requested: str = "latest"
    aliases: tuple[str, ...] = ()
    channels: tuple[str, ...] = ("conda-forge",)
    is_git: bool = False
    description: str = ""
    active: bool = True

    @property
    def key(self) -> str:
        return f"{self.layer}:{self.id}"


@dataclass
class TargetCatalog:
    """Unified 4-layer catalog compiled by chezmoi (or live fallback)."""

    entries: dict[tuple[str, str], TargetEntry] = field(default_factory=dict)
    groups: dict[str, tuple[str, set[tuple[str, str]]]] = field(default_factory=dict)
    mise_friendly: dict[str, str] = field(default_factory=dict)
    mise_release_age: str = "1d"
    sheldon_dirs: dict[str, Path] = field(default_factory=dict)
    source: str = "reconcile.json"
    authoritative: bool = False

    def by_layer(self, layer: str, active_only: bool = True) -> list[TargetEntry]:
        return sorted(
            (e for e in self.entries.values() if e.layer == layer and (not active_only or e.active)),
            key=lambda e: e.id,
        )

    def active_ids(self, layer: str) -> set[str]:
        return {e.id for e in self.entries.values() if e.layer == layer and e.active}

    def allows_entry(self, layer: str, item_id: str) -> bool:
        if not self.authoritative:
            return True
        entry = self.entries.get((layer, item_id))
        return bool(entry and entry.active)

    def snapshot_digest(self) -> str:
        """Deterministic SHA-256 digest of the in-memory catalog entries & policies."""
        import hashlib
        import json

        rows = [
            [
                e.layer,
                e.id,
                e.backend_id,
                e.kind,
                e.policy,
                e.requested,
                e.is_git,
                list(e.channels),
                e.active,
            ]
            for _, e in sorted(self.entries.items())
        ]
        blob = json.dumps(
            {
                "authoritative": self.authoritative,
                "mise_release_age": self.mise_release_age,
                "entries": rows,
            },
            separators=(",", ":"),
        ).encode("utf-8")
        return hashlib.sha256(blob).hexdigest()


@dataclass
class UpgradeFilter:
    """Resolved layer/target include & exclude filter."""

    layers: list[str]
    include: dict[str, set[str] | None]  # None => all active items in layer
    exclude: dict[str, set[str]]
    raw_targets: list[str] = field(default_factory=list)
    raw_excludes: list[str] = field(default_factory=list)
    notices: list[str] = field(default_factory=list)

    @property
    def has_target_filter(self) -> bool:
        return bool(self.raw_targets)

    def allows(self, layer: str, item_id: str) -> bool:
        if layer not in self.layers:
            return False
        inc = self.include.get(layer)
        if inc is not None and item_id not in inc:
            return False
        if item_id in self.exclude.get(layer, set()):
            return False
        return True

    def is_layer_unfiltered(self, layer: str) -> bool:
        return self.include.get(layer) is None and not self.exclude.get(layer)

    def signature(self) -> str:
        parts = []
        for layer in self.layers:
            inc = self.include.get(layer)
            inc_s = "*" if inc is None else ",".join(sorted(inc))
            exc_s = ",".join(sorted(self.exclude.get(layer, set())))
            parts.append(f"{layer}:{inc_s}!{exc_s}")
        return "|".join(parts)


@dataclass
class PlanItem:
    """Single item discovered during Phase 1 probing.

    `status` cleanly separates discovery from eligibility:
      - available  : confirmed eligible upgrade
      - estimated  : heuristic upgrade estimate (e.g. pixi search primary package)
      - live_check : probe unavailable; explicit per-item live check required
      - rolling    : untracked direct URL; only checked on opt-in or explicit target
      - cooldown   : held by mise release-age cooldown (requires --now or explicit opt-in)
      - pinned     : held by exact version/tag pin in .chezmoidata/
      - failed     : upstream lookup failed (never counted as up-to-date)
    """

    layer: str
    id: str
    backend_id: str
    old: str | None
    new: str | None
    status: str = "available"
    kind: str = ""
    bump: str = ""
    size_bytes: int | None = None
    published_at: str | None = None
    release_url: str | None = None
    note: str | None = None
    default_selected: bool = True
    planned_ref: str | None = None
    planned_commit: str | None = None

    @property
    def key(self) -> str:
        return f"{self.layer}:{self.id}"

    @property
    def is_eligible(self) -> bool:
        return self.status in ("available", "estimated", "live_check", "rolling")

    @property
    def is_held(self) -> bool:
        return self.status in ("cooldown", "pinned")

    @property
    def is_selectable(self) -> bool:
        return self.status in ("available", "estimated", "live_check", "rolling", "cooldown")

    def to_dict(self) -> dict:
        return {
            "key": self.key,
            "layer": self.layer,
            "id": self.id,
            "backend_id": self.backend_id,
            "old": self.old,
            "new": self.new,
            "status": self.status,
            "kind": self.kind or None,
            "bump": self.bump or None,
            "size_bytes": self.size_bytes,
            "published_at": self.published_at,
            "release_url": self.release_url,
            "note": self.note,
            "default_selected": self.default_selected,
            "planned_ref": self.planned_ref,
            "planned_commit": self.planned_commit,
        }

    @classmethod
    def from_dict(cls, raw: dict) -> PlanItem:
        return cls(
            layer=str(raw["layer"]),
            id=str(raw["id"]),
            backend_id=str(raw["backend_id"]),
            old=raw.get("old"),
            new=raw.get("new"),
            status=str(raw.get("status") or "available"),
            kind=str(raw.get("kind") or ""),
            bump=str(raw.get("bump") or ""),
            size_bytes=raw.get("size_bytes") if isinstance(raw.get("size_bytes"), int) else None,
            published_at=raw.get("published_at") if isinstance(raw.get("published_at"), str) else None,
            release_url=raw.get("release_url") if isinstance(raw.get("release_url"), str) else None,
            note=raw.get("note") if isinstance(raw.get("note"), str) else None,
            default_selected=bool(raw.get("default_selected", True)),
            planned_ref=raw.get("planned_ref") if isinstance(raw.get("planned_ref"), str) else None,
            planned_commit=raw.get("planned_commit") if isinstance(raw.get("planned_commit"), str) else None,
        )


@dataclass(frozen=True)
class ApprovedOp:
    """Immutable authorization token passed to Phase 2 adapters.

    Adapters may narrow or reject an ApprovedOp (e.g. if local state vanished),
    but MUST NEVER broaden execution beyond the exact approved list.
    """

    layer: str
    id: str
    backend_id: str
    planned_version: str | None = None
    allow_cooldown: bool = False
    kind: str = ""
    planned_ref: str | None = None
    planned_commit: str | None = None

    @property
    def key(self) -> str:
        return f"{self.layer}:{self.id}"


@dataclass
class LayerProbe:
    """Read-only probe outcome for one layer with exact accounting."""

    layer: str
    status: str  # ok | warn | error | skipped
    elapsed: float
    items: list[PlanItem] = field(default_factory=list)
    attempted_count: int = 0
    up_to_date_count: int = 0
    failed_count: int = 0
    summary: str | None = None
    notes: list[str] = field(default_factory=list)
    issues: list[tuple[str, str]] = field(default_factory=list)
    error_output: str = ""

    def to_cache_dict(self) -> dict:
        return {
            "layer": self.layer,
            "status": self.status,
            "elapsed": round(self.elapsed, 3),
            "items": [it.to_dict() for it in self.items],
            "attempted_count": self.attempted_count,
            "up_to_date_count": self.up_to_date_count,
            "failed_count": self.failed_count,
            "summary": self.summary,
            "notes": list(self.notes),
            "issues": [[s, m] for s, m in self.issues],
            "error_output": self.error_output,
        }

    @classmethod
    def from_cache_dict(cls, raw: dict) -> LayerProbe:
        return cls(
            layer=str(raw["layer"]),
            status=str(raw.get("status") or "ok"),
            elapsed=float(raw.get("elapsed") or 0.0),
            items=[PlanItem.from_dict(it) for it in (raw.get("items") or []) if isinstance(it, dict)],
            attempted_count=int(raw.get("attempted_count") or 0),
            up_to_date_count=int(raw.get("up_to_date_count") or 0),
            failed_count=int(raw.get("failed_count") or 0),
            summary=raw.get("summary"),
            notes=[str(n) for n in (raw.get("notes") or [])],
            issues=[(str(p[0]), str(p[1])) for p in (raw.get("issues") or []) if isinstance(p, list) and len(p) == 2],
            error_output=str(raw.get("error_output") or ""),
        )


@dataclass
class LayerResult:
    """Outcome of applying approved operations (or postflight) for one layer."""

    layer: str
    status: str  # ok | warn | deferred | error | skipped
    elapsed: float
    changes: list[Change] = field(default_factory=list)
    failed_keys: list[str] = field(default_factory=list)
    diff_available: bool = True
    did_mutate: bool = True
    summary: str | None = None
    notes: list[str] = field(default_factory=list)
    issues: list[tuple[str, str]] = field(default_factory=list)
    error_output: str = ""


# --------------------------------------------------------------------------
# Version comparison, bump classification, size/age/terminal helpers


def strip_ansi(text: str) -> str:
    return ANSI_RE.sub("", text)


def visible_len(text: str) -> int:
    return len(strip_ansi(text))


def format_duration(seconds: float) -> str:
    if seconds < 1.0:
        return f"{int(seconds * 1000)}ms"
    if seconds < 60.0:
        return f"{seconds:.1f}s"
    mins, rem = divmod(int(seconds), 60)
    return f"{mins}m{rem:02d}s"


def format_bytes(num_bytes: int) -> str:
    if num_bytes < 1024:
        return f"{num_bytes} B"
    value = float(num_bytes)
    for unit in ("KB", "MB", "GB", "TB"):
        value /= 1024.0
        if value < 1024.0 or unit == "TB":
            return f"{value:.1f} {unit}"
    return f"{num_bytes} B"


def parse_human_size(text: str | None) -> int | None:
    """Parse human-readable byte sizes such as '67.7 MiB', '14.2 MB', '512 KiB'."""
    if not text:
        return None
    match = HUMAN_SIZE_RE.match(text)
    if not match:
        return None
    val = float(match.group(1))
    unit = match.group(2).lower()
    binary = {
        "b": 1,
        "kib": 1024,
        "mib": 1024**2,
        "gib": 1024**3,
        "tib": 1024**4,
        "kb": 1000,
        "mb": 1000**2,
        "gb": 1000**3,
        "tb": 1000**4,
    }
    mult = binary.get(unit)
    return round(val * mult) if mult is not None else None


def parse_iso_utc(iso_ts: str | None) -> datetime.datetime | None:
    if not iso_ts or not isinstance(iso_ts, str):
        return None
    raw = iso_ts.strip()
    if not raw:
        return None
    if raw.endswith("Z"):
        raw = raw[:-1] + "+00:00"
    try:
        dt = datetime.datetime.fromisoformat(raw)
    except ValueError:
        return None
    if dt.tzinfo is None:
        return dt.replace(tzinfo=datetime.timezone.utc)
    return dt.astimezone(datetime.timezone.utc)


def format_age(iso_ts: str | None, now: datetime.datetime | None = None) -> str | None:
    dt = parse_iso_utc(iso_ts)
    if dt is None:
        return None
    ref = now if now is not None else datetime.datetime.now(datetime.timezone.utc)
    delta = (ref - dt).total_seconds()
    if delta < 0:
        return "just now"
    if delta < 3600:
        mins = max(1, int(delta // 60))
        return f"{mins}m ago"
    if delta < 48 * 3600:
        return f"{int(delta // 3600)}h ago"
    days = int(delta // 86400)
    if days < 60:
        return f"{days}d ago"
    months = max(1, days // 30)
    if months < 24:
        return f"{months}mo ago"
    return f"{days // 365}y ago"


def _version_tokens(ver: str) -> list[tuple[int, int | str]]:
    """Tokenize a semver/conda version into comparable (numeric-vs-str) tuples.

    Handles `1.0.0-rc.10 > 1.0.0-rc.9`, `2026.12.7 > 2026.12.6`, `v0.68.0 > v0.67.0`,
    and Conda `post` / `dev` / `rc` / `a` / `b` suffixes cleanly.
    """
    cleaned = re.sub(r"^(?:[A-Za-z][A-Za-z0-9._-]*?[-_])?v(?=\d)", "", ver.strip())
    parts = re.split(r"[.\-_+~]", cleaned)
    tokens: list[tuple[int, int | str]] = []
    pre_rank = {"dev": -5, "alpha": -4, "a": -4, "beta": -3, "b": -3, "rc": -2, "pre": -2, "post": 1}
    for part in parts:
        if not part:
            continue
        for chunk in re.findall(r"\d+|[A-Za-z]+", part):
            if chunk.isdigit():
                tokens.append((1, int(chunk)))
            else:
                low = chunk.lower()
                if low in pre_rank:
                    tokens.append((0, pre_rank[low]))
                else:
                    tokens.append((0, low))
    return tokens


def compare_versions(a: str | None, b: str | None) -> int | None:
    """Compare two version strings (-1 if a < b, 0 if equal, 1 if a > b, None if incomparable)."""
    if not a or not b:
        return None
    if a == b:
        return 0
    ta = _version_tokens(a)
    tb = _version_tokens(b)
    if not ta or not tb:
        return None
    for xa, xb in zip(ta, tb):
        if xa == xb:
            continue
        if xa[0] != xb[0]:
            # Numeric segment > pre-release tag; post > numeric
            if xa[0] == 0 and isinstance(xa[1], int):
                return 1 if xa[1] > 0 else -1
            if xb[0] == 0 and isinstance(xb[1], int):
                return -1 if xb[1] > 0 else 1
            return 1 if xa[0] > xb[0] else -1
        va, vb = xa[1], xb[1]
        if isinstance(va, int) and isinstance(vb, int):
            return -1 if va < vb else 1
        return -1 if str(va) < str(vb) else 1
    if len(ta) == len(tb):
        return 0
    # Longer version is newer UNLESS the extra token is a pre-release tag (e.g. 1.0.0 > 1.0.0-rc.1)
    extra = tb[len(ta)] if len(tb) > len(ta) else ta[len(tb)]
    extra_is_pre = extra[0] == 0 and isinstance(extra[1], int) and extra[1] < 0
    if len(tb) > len(ta):
        return 1 if extra_is_pre else -1
    return -1 if extra_is_pre else 1


def is_newer_version(old: str | None, new: str | None) -> bool:
    if not new:
        return False
    if not old or old == "-":
        return True
    if old == new:
        return False
    cmp_val = compare_versions(old, new)
    if cmp_val is not None:
        return cmp_val < 0
    return False


def _parse_semver(version: str | None) -> tuple[int, int, int, str] | None:
    if not version:
        return None
    match = SEMVER_RE.match(version.strip())
    if not match:
        return None
    major = int(match.group(1))
    minor = int(match.group(2))
    patch = int(match.group(3) or 0)
    pre = match.group(4) or ""
    return (major, minor, patch, pre)


def classify_bump(old: str | None, new: str | None) -> str:
    """Classify a version transition: major | minor | patch | pre | git | new | update."""
    if not old or old in ("-", "—"):
        return "new"
    if not new or new in ("-", "—"):
        return "update"
    if HEX_SHA_RE.match(old) and HEX_SHA_RE.match(new):
        return "git"
    po = _parse_semver(old)
    pn = _parse_semver(new)
    if po and pn:
        if pn[0] != po[0]:
            return "major"
        if pn[1] != po[1]:
            return "minor"
        if pn[2] != po[2]:
            return "patch"
        if pn[3] != po[3]:
            return "pre"
    return "update"


def short_mise_name(tool_key: str, friendly_map: dict[str, str] | None = None) -> str:
    if friendly_map and tool_key in friendly_map:
        return friendly_map[tool_key]
    name = tool_key
    if ":" in name:
        name = name.split(":", 1)[1]
    if "/" in name:
        name = name.rsplit("/", 1)[1]
    return name


def diff_snapshots(before: dict[str, str] | None, after: dict[str, str] | None) -> list[Change] | None:
    """Return sorted Changes, or None if either snapshot was unavailable."""
    if before is None or after is None:
        return None
    changes: list[Change] = []
    for name in sorted(set(before) | set(after)):
        old_v = before.get(name)
        new_v = after.get(name)
        if old_v == new_v:
            continue
        if old_v is None:
            changes.append(Change(name=name, old=None, new=new_v, kind="installed"))
        elif new_v is None:
            changes.append(Change(name=name, old=old_v, new=None, kind="removed"))
        else:
            changes.append(Change(name=name, old=old_v, new=new_v, kind="updated"))
    return changes


def color_enabled(stream=None) -> bool:
    s = sys.stdout if stream is None else stream
    return (
        s.isatty()
        and not os.environ.get("NO_COLOR")
        and os.environ.get("TERM") not in ("", "dumb")
    )


def hyperlinks_enabled(stream=None) -> bool:
    s = sys.stdout if stream is None else stream
    return color_enabled(s) and os.environ.get("DOTFILES_HYPERLINKS", "1") != "0"


def hyperlink(url: str, label: str, stream=None) -> str:
    if not url or not hyperlinks_enabled(stream):
        return label
    return f"\x1b]8;;{url}\x1b\\{label}\x1b]8;;\x1b\\"
