#!/usr/bin/env python3
"""Tests for maintenance/reconcile_archive_ledger.py."""
from __future__ import annotations

import json
from pathlib import Path
import shutil
import sqlite3
import subprocess
import sys
import tempfile
import unittest

REPO_ROOT = Path(__file__).resolve().parent.parent
sys.path.insert(0, str(REPO_ROOT / "maintenance"))

import reconcile_archive_ledger as rec  # noqa: E402

PEACH_SCHEMA = (REPO_ROOT / "tests/fixtures/peach-contract-schema.sql").read_text()
SCRIPT = REPO_ROOT / "maintenance/reconcile_archive_ledger.py"


class ReconcileArchiveLedgerTests(unittest.TestCase):
    def setUp(self) -> None:
        self.tmp = Path(tempfile.mkdtemp(prefix="reconcile-ledger-test-"))
        self.media = self.tmp / "media"
        (self.media / "pikpak/creators/Alice").mkdir(parents=True)
        # Deliberately omit channels/ initially in some tests; create helper
        self.ledger = self.tmp / "ledger.db"
        conn = sqlite3.connect(str(self.ledger))
        conn.executescript(PEACH_SCHEMA)
        conn.commit()
        conn.close()

    def tearDown(self) -> None:
        shutil.rmtree(self.tmp, ignore_errors=True)

    def _seed_asset(
        self,
        asset_id: int,
        rel_win_path: str,
        size: int,
        disposal: str | None = None,
        medium: str = "video",
    ) -> None:
        conn = sqlite3.connect(str(self.ledger))
        conn.execute(
            "INSERT INTO asset(id, location, path, name, medium, size, disposal) "
            "VALUES(?, 'local', ?, ?, ?, ?, ?)",
            (asset_id, f"R:\\media\\pikpak\\{rel_win_path}", Path(rel_win_path).name, medium, size, disposal),
        )
        conn.commit()
        conn.close()

    def _seed_entity_and_link(
        self,
        entity_id: int,
        kind: str,
        name: str,
        asset_id: int,
        role: str,
        source: str = "face-curation-8919",
    ) -> None:
        conn = sqlite3.connect(str(self.ledger))
        conn.execute(
            "INSERT OR IGNORE INTO entity(id, kind, canonical_name, normalized_name, created_at, updated_at) "
            "VALUES(?, ?, ?, ?, '2026-12-20T00:00:00Z', '2026-12-20T00:00:00Z')",
            (entity_id, kind, name, name.lower()),
        )
        conn.execute(
            "INSERT INTO asset_entity(asset_id, entity_id, role, source) VALUES(?, ?, ?, ?)",
            (asset_id, entity_id, role, source),
        )
        conn.commit()
        conn.close()

    def test_clean_creators_and_channels_including_keep_both_and_missing_root(self) -> None:
        # Missing channels/ root must not error
        f1 = self.media / "pikpak/creators/Alice/clip1.mp4"
        f2 = self.media / "pikpak/creators/Alice/clip1 (保留两份-deadbeef).mp4"
        f1.write_bytes(b"video-one")
        f2.write_bytes(b"video-two")
        (self.media / "pikpak/creators/Alice/notes.txt").write_text("ignore")

        self._seed_asset(1, "creators\\Alice\\clip1.mp4", len(b"video-one"))
        self._seed_asset(2, "creators\\Alice\\clip1 (保留两份-deadbeef).mp4", len(b"video-two"))
        self._seed_entity_and_link(10, "creator", "Alice", 1, "creator")
        self._seed_entity_and_link(10, "creator", "Alice", 2, "creator")

        report = rec.reconcile(self.media, self.ledger)
        self.assertTrue(report["ok"], report)
        self.assertEqual(report["matched"], 2)
        self.assertEqual(report["drift_total"], 0)
        self.assertEqual(report["disk_videos"]["skipped_non_video"], 1)
        self.assertFalse(report["collections_present"]["channels"])

        # Add channels/<studio> and verify studio role match
        (self.media / "pikpak/channels/StudioA").mkdir(parents=True)
        f3 = self.media / "pikpak/channels/StudioA/ep1.mkv"
        f3.write_bytes(b"studio-vid")
        self._seed_asset(3, "channels\\StudioA\\ep1.mkv", len(b"studio-vid"))
        self._seed_entity_and_link(20, "studio", "StudioA", 3, "studio")

        report2 = rec.reconcile(self.media, self.ledger)
        self.assertTrue(report2["ok"], report2)
        self.assertEqual(report2["matched"], 3)
        self.assertTrue(report2["collections_present"]["channels"])

    def test_detects_all_drift_categories_and_redacts_by_default(self) -> None:
        # 1. disk_missing_asset
        (self.media / "pikpak/creators/Alice/missing_in_db.mp4").write_bytes(b"123")
        # 2. disk_missing_link
        (self.media / "pikpak/creators/Alice/no_link.mp4").write_bytes(b"1234")
        self._seed_asset(11, "creators\\Alice\\no_link.mp4", 4)
        # 3. disk_entity_mismatch
        (self.media / "pikpak/creators/Alice/wrong_owner.mp4").write_bytes(b"12345")
        self._seed_asset(12, "creators\\Alice\\wrong_owner.mp4", 5)
        self._seed_entity_and_link(30, "creator", "Bob", 12, "creator")
        # 4. disk_size_mismatch
        (self.media / "pikpak/creators/Alice/bad_size.mp4").write_bytes(b"123456")
        self._seed_asset(13, "creators\\Alice\\bad_size.mp4", 999)
        self._seed_entity_and_link(31, "creator", "Alice", 13, "creator")
        # 5. ledger_missing_on_disk
        self._seed_asset(14, "creators\\Alice\\ghost_on_disk.mp4", 10)
        # 6. ledger_link_unorganized (informational, not in drift_total)
        self._seed_asset(15, "My Telegram\\pack\\unorg.mp4", 10)
        self._seed_entity_and_link(31, "creator", "Alice", 15, "creator")
        # 7. non-video image asset missing on disk must not count as video drift
        self._seed_asset(16, "creators\\Alice\\thumb.jpg", 10, medium="image")

        report = rec.reconcile(self.media, self.ledger, show_paths=False)
        self.assertFalse(report["ok"])
        self.assertEqual(report["counts"]["disk_missing_asset"], 1)
        self.assertEqual(report["counts"]["disk_missing_link"], 1)
        self.assertEqual(report["counts"]["disk_entity_mismatch"], 1)
        self.assertEqual(report["counts"]["disk_size_mismatch"], 1)
        self.assertEqual(report["counts"]["ledger_missing_on_disk"], 1)
        self.assertEqual(report["counts"]["ledger_link_unorganized"], 1)
        self.assertEqual(report["drift_total"], 5)

        serialized = json.dumps(report, ensure_ascii=False)
        self.assertNotIn("Alice", serialized)
        self.assertNotIn("missing_in_db.mp4", serialized)

        # CLI --fail-on-drift exits with 2
        proc = subprocess.run(
            [
                sys.executable,
                str(SCRIPT),
                "--media-root",
                str(self.media),
                "--ledger",
                str(self.ledger),
                "--json",
                "--fail-on-drift",
            ],
            capture_output=True,
            text=True,
        )
        self.assertEqual(proc.returncode, 2, proc.stderr)
        parsed = json.loads(proc.stdout)
        self.assertEqual(parsed["drift_total"], 5)


if __name__ == "__main__":
    unittest.main()
