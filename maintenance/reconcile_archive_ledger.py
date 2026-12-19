#!/usr/bin/env python3
"""Read-only reconciliation between archived media on disk and Peach ledger.db.

Scans `MEDIA2_ROOT/pikpak/{creators,channels}` and compares against `asset`,
`entity`, and `asset_entity` in `PEACH_LEDGER_PATH` using `mode=ro`. Missing
collection roots (such as an uncreated `channels/` directory) are treated as
empty rather than fatal errors.

Identifiers in output are SHA-256 prefixed digests unless `--show-paths` is
explicitly requested for local operator inspection.
"""
from __future__ import annotations

import argparse
import collections
import hashlib
import json
import os
from pathlib import Path
import sqlite3
import stat
import sys
import time
from typing import Any

VIDEO_EXTENSIONS = frozenset(
    {"mp4", "m4v", "mov", "mkv", "webm", "avi", "wmv", "ts", "mts", "m2ts"}
)
COLLECTION_MAP = (
    ("creators", "creator", "creator"),
    ("channels", "channel", "studio"),
)
MANAGED_SOURCES = frozenset({"face-curation-8919", "ops-face-claim-integration"})
DEFAULT_SAMPLE_LIMIT = 20


def digest_id(value: str) -> str:
    return hashlib.sha256(value.encode("utf-8", errors="replace")).hexdigest()[:12]


def is_video_file(name: str) -> bool:
    ext = Path(name).suffix.lower().lstrip(".")
    return ext in VIDEO_EXTENSIONS


def disk_to_win(media_root: Path, disk_path: Path) -> str:
    rel = disk_path.relative_to(media_root)
    return "R:\\media\\" + str(rel).replace("/", "\\")


def win_to_disk(media_root: Path, win_path: str) -> Path | None:
    norm = win_path.replace("\\", "/")
    if norm.startswith("R:/media/"):
        rel = norm[len("R:/media/") :]
    elif "/media/" in norm:
        rel = norm.split("/media/", 1)[1]
    else:
        return None
    parts = [p for p in rel.split("/") if p]
    if any(p in (".", "..") for p in parts):
        return None
    return media_root.joinpath(*parts)


def scan_collection(
    media_root: Path, collection_dir: str, target_kind: str, expected_role: str
) -> tuple[list[dict[str, Any]], int]:
    root = media_root / "pikpak" / collection_dir
    if not root.exists():
        return [], 0
    if not root.is_dir() or root.is_symlink():
        raise RuntimeError(f"collection root is not a regular directory: {root}")

    files: list[dict[str, Any]] = []
    skipped_non_video = 0
    for owner_entry in sorted(os.scandir(root), key=lambda e: e.name):
        if owner_entry.name.startswith("."):
            continue
        if not owner_entry.is_dir(follow_symlinks=False):
            continue
        owner_name = owner_entry.name
        stack = [Path(owner_entry.path)]
        while stack:
            cur = stack.pop()
            for entry in sorted(os.scandir(cur), key=lambda e: e.name):
                if entry.name.startswith("."):
                    continue
                try:
                    st = os.lstat(entry.path)
                except OSError:
                    continue
                if stat.S_ISLNK(st.st_mode):
                    continue
                if stat.S_ISDIR(st.st_mode):
                    stack.append(Path(entry.path))
                elif stat.S_ISREG(st.st_mode):
                    if not is_video_file(entry.name):
                        skipped_non_video += 1
                        continue
                    p = Path(entry.path)
                    win_path = disk_to_win(media_root, p)
                    files.append(
                        {
                            "collection": collection_dir,
                            "target_kind": target_kind,
                            "expected_role": expected_role,
                            "owner": owner_name,
                            "disk_path": p,
                            "win_path": win_path,
                            "size": st.st_size,
                        }
                    )
    return files, skipped_non_video


def load_ledger(ledger_path: Path) -> dict[str, Any]:
    uri = f"file:{ledger_path}?mode=ro"
    conn = sqlite3.connect(uri, uri=True, timeout=15)
    conn.row_factory = sqlite3.Row
    try:
        assets_exact: dict[str, list[dict[str, Any]]] = collections.defaultdict(list)
        assets_lower: dict[str, list[dict[str, Any]]] = collections.defaultdict(list)
        assets_by_id: dict[int, dict[str, Any]] = {}
        for row in conn.execute("SELECT id, location, path, medium, size, disposal FROM asset"):
            rec = dict(row)
            assets_by_id[rec["id"]] = rec
            assets_exact[rec["path"]].append(rec)
            assets_lower[rec["path"].lower()].append(rec)

        entities_by_id: dict[int, dict[str, Any]] = {}
        for row in conn.execute(
            "SELECT id, kind, canonical_name, normalized_name FROM entity"
        ):
            rec = dict(row)
            entities_by_id[rec["id"]] = rec

        links_by_asset: dict[int, list[dict[str, Any]]] = collections.defaultdict(list)
        managed_links: list[dict[str, Any]] = []
        for row in conn.execute(
            "SELECT asset_id, entity_id, role, source FROM asset_entity"
        ):
            rec = dict(row)
            links_by_asset[rec["asset_id"]].append(rec)
            if rec["source"] in MANAGED_SOURCES:
                managed_links.append(rec)

        return {
            "assets_exact": assets_exact,
            "assets_lower": assets_lower,
            "assets_by_id": assets_by_id,
            "entities_by_id": entities_by_id,
            "links_by_asset": links_by_asset,
            "managed_links": managed_links,
        }
    finally:
        conn.close()


def format_issue(
    kind: str,
    collection: str,
    owner: str | None,
    win_path: str,
    show_paths: bool,
    extra: dict[str, Any] | None = None,
) -> dict[str, Any]:
    item: dict[str, Any] = {
        "kind": kind,
        "collection": collection,
        "path_sha256": digest_id(win_path),
    }
    if owner is not None:
        item["owner_sha256"] = digest_id(owner)
    if show_paths:
        item["win_path"] = win_path
        if owner is not None:
            item["owner"] = owner
    if extra:
        item.update(extra)
    return item


def reconcile(
    media_root: Path,
    ledger_path: Path,
    sample_limit: int = DEFAULT_SAMPLE_LIMIT,
    show_paths: bool = False,
) -> dict[str, Any]:
    started = time.monotonic()
    disk_files: list[dict[str, Any]] = []
    skipped_non_video = 0
    collection_counts: dict[str, int] = {}
    collection_present: dict[str, bool] = {}

    for col_dir, tk, role in COLLECTION_MAP:
        collection_present[col_dir] = (media_root / "pikpak" / col_dir).is_dir()
        rows, skipped = scan_collection(media_root, col_dir, tk, role)
        collection_counts[col_dir] = len(rows)
        skipped_non_video += skipped
        disk_files.extend(rows)

    ledger = load_ledger(ledger_path)
    counts: collections.Counter[str] = collections.Counter()
    samples: dict[str, list[dict[str, Any]]] = collections.defaultdict(list)

    def record_issue(kind: str, payload: dict[str, Any]) -> None:
        counts[kind] += 1
        if len(samples[kind]) < sample_limit:
            samples[kind].append(payload)

    disk_lower_paths: set[str] = {f["win_path"].lower() for f in disk_files}

    for f in disk_files:
        win_path = f["win_path"]
        matches = ledger["assets_exact"].get(win_path)
        case_folded = False
        if not matches:
            matches = ledger["assets_lower"].get(win_path.lower())
            case_folded = bool(matches)
        if not matches:
            record_issue(
                "disk_missing_asset",
                format_issue(
                    "disk_missing_asset",
                    f["collection"],
                    f["owner"],
                    win_path,
                    show_paths,
                    {"disk_size": f["size"]},
                ),
            )
            continue

        active = [a for a in matches if a["disposal"] is None]
        if not active:
            record_issue(
                "disk_disposed_asset",
                format_issue(
                    "disk_disposed_asset",
                    f["collection"],
                    f["owner"],
                    win_path,
                    show_paths,
                    {"disposal": matches[0]["disposal"]},
                ),
            )
            continue

        asset = active[0]
        if case_folded:
            record_issue(
                "disk_path_case_mismatch",
                format_issue(
                    "disk_path_case_mismatch",
                    f["collection"],
                    f["owner"],
                    win_path,
                    show_paths,
                ),
            )

        if asset["size"] is not None and asset["size"] != f["size"]:
            record_issue(
                "disk_size_mismatch",
                format_issue(
                    "disk_size_mismatch",
                    f["collection"],
                    f["owner"],
                    win_path,
                    show_paths,
                    {"disk_size": f["size"], "ledger_size": asset["size"]},
                ),
            )

        expected_role = f["expected_role"]
        expected_norm = f["owner"].lower()
        links = ledger["links_by_asset"].get(asset["id"], [])
        role_links = [lk for lk in links if lk["role"] == expected_role]
        if not role_links:
            record_issue(
                "disk_missing_link",
                format_issue(
                    "disk_missing_link",
                    f["collection"],
                    f["owner"],
                    win_path,
                    show_paths,
                    {"asset_id": asset["id"], "expected_role": expected_role},
                ),
            )
            continue

        matched_owner = False
        linked_names = []
        for lk in role_links:
            ent = ledger["entities_by_id"].get(lk["entity_id"])
            if ent:
                linked_names.append(ent["canonical_name"])
                if (
                    ent["kind"] == expected_role
                    and (
                        ent["normalized_name"] == expected_norm
                        or ent["canonical_name"] == f["owner"]
                    )
                ):
                    matched_owner = True
                    break
        if not matched_owner:
            record_issue(
                "disk_entity_mismatch",
                format_issue(
                    "disk_entity_mismatch",
                    f["collection"],
                    f["owner"],
                    win_path,
                    show_paths,
                    {
                        "asset_id": asset["id"],
                        "linked_count": len(linked_names),
                    },
                ),
            )
        else:
            counts["matched"] += 1

    # Ledger -> Disk check for active archived assets
    archived_prefixes = (
        ("creators", "r:\\media\\pikpak\\creators\\"),
        ("channels", "r:\\media\\pikpak\\channels\\"),
    )
    checked_ledger_archived = 0
    for asset in ledger["assets_by_id"].values():
        if asset["disposal"] is not None:
            continue
        if asset["medium"] != "video" and not is_video_file(asset["path"]):
            continue
        p_lower = asset["path"].lower()
        col_name = None
        for cname, pref in archived_prefixes:
            if p_lower.startswith(pref):
                col_name = cname
                break
        if col_name is None:
            continue
        checked_ledger_archived += 1
        if p_lower in disk_lower_paths:
            continue
        disk_candidate = win_to_disk(media_root, asset["path"])
        exists_regular = False
        if disk_candidate is not None:
            try:
                st = os.lstat(disk_candidate)
                exists_regular = stat.S_ISREG(st.st_mode) and not stat.S_ISLNK(st.st_mode)
            except OSError:
                exists_regular = False
        if not exists_regular:
            record_issue(
                "ledger_missing_on_disk",
                format_issue(
                    "ledger_missing_on_disk",
                    col_name,
                    None,
                    asset["path"],
                    show_paths,
                    {"asset_id": asset["id"]},
                ),
            )

    # Check managed creator/studio links pointing to unorganized paths
    for lk in ledger["managed_links"]:
        if lk["role"] not in ("creator", "studio"):
            continue
        asset = ledger["assets_by_id"].get(lk["asset_id"])
        if not asset or asset["disposal"] is not None:
            continue
        p_lower = asset["path"].lower()
        if not any(p_lower.startswith(pref) for _, pref in archived_prefixes):
            record_issue(
                "ledger_link_unorganized",
                format_issue(
                    "ledger_link_unorganized",
                    "unorganized",
                    None,
                    asset["path"],
                    show_paths,
                    {"asset_id": asset["id"], "role": lk["role"], "source": lk["source"]},
                ),
            )

    drift_keys = (
        "disk_missing_asset",
        "disk_disposed_asset",
        "disk_path_case_mismatch",
        "disk_size_mismatch",
        "disk_missing_link",
        "disk_entity_mismatch",
        "ledger_missing_on_disk",
    )
    drift_total = sum(counts[k] for k in drift_keys)
    elapsed_ms = round((time.monotonic() - started) * 1000, 1)

    return {
        "ok": drift_total == 0,
        "elapsed_ms": elapsed_ms,
        "collections_present": collection_present,
        "disk_videos": {
            "total": len(disk_files),
            "by_collection": collection_counts,
            "skipped_non_video": skipped_non_video,
        },
        "ledger_archived_assets": checked_ledger_archived,
        "matched": counts["matched"],
        "drift_total": drift_total,
        "counts": {k: counts[k] for k in sorted(counts) if k != "matched"},
        "samples": {k: v for k, v in sorted(samples.items())},
    }


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(
        description="Read-only reconciliation between disk archive dirs and Peach ledger.db."
    )
    parser.add_argument(
        "--media-root",
        default=os.environ.get("MEDIA2_ROOT", "/mnt/media2"),
        help="Media root directory containing pikpak/{creators,channels} (default: $MEDIA2_ROOT or /mnt/media2).",
    )
    parser.add_argument(
        "--ledger",
        default=os.environ.get("PEACH_LEDGER_PATH", "/opt/peach/data/database/ledger.db"),
        help="Path to Peach ledger.db (default: $PEACH_LEDGER_PATH or /opt/peach/data/database/ledger.db).",
    )
    parser.add_argument(
        "--sample-limit",
        type=int,
        default=DEFAULT_SAMPLE_LIMIT,
        help="Maximum redacted sample entries per drift category (default: 20).",
    )
    parser.add_argument(
        "--show-paths",
        action="store_true",
        help="Include raw win_path and owner names in sample entries.",
    )
    parser.add_argument(
        "--fail-on-drift",
        action="store_true",
        help="Exit with code 2 if any disk<->ledger drift is detected.",
    )
    parser.add_argument(
        "--json",
        action="store_true",
        help="Print JSON output only.",
    )
    args = parser.parse_args(argv)

    media_root = Path(args.media_root).resolve()
    ledger_path = Path(args.ledger).resolve()
    if not media_root.is_dir():
        print(f"error: media root missing: {media_root}", file=sys.stderr)
        return 1
    if not ledger_path.is_file():
        print(f"error: ledger.db missing: {ledger_path}", file=sys.stderr)
        return 1

    report = reconcile(
        media_root,
        ledger_path,
        sample_limit=max(0, args.sample_limit),
        show_paths=args.show_paths,
    )
    if args.json:
        print(json.dumps(report, ensure_ascii=False, indent=2))
    else:
        print(
            f"reconcile ok={report['ok']} elapsed_ms={report['elapsed_ms']} "
            f"disk_total={report['disk_videos']['total']} "
            f"(creators={report['disk_videos']['by_collection']['creators']}, "
            f"channels={report['disk_videos']['by_collection']['channels']}) "
            f"ledger_archived={report['ledger_archived_assets']} "
            f"matched={report['matched']} drift_total={report['drift_total']}"
        )
        for k, v in report["counts"].items():
            print(f"  {k}: {v}")

    if args.fail_on_drift and not report["ok"]:
        return 2
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
