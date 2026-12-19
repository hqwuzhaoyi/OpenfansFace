"""Item 133 Phase 1 end-to-end smoke test on port 8922 (isolated /tmp fixture).

Verifies:
- /integration redirects to /operations?tab=tasks&view=archive
- /operations?tab=tasks&view=archive renders 200
- Consecutive person + channel (missing channels/ root) + keep-both confirmations via
  /api/review/confirm-archive bypass integration-queue.json (queue stays 0)
- Duplicate op_id replays idempotently
- /api/processing/archive shows history and zero dead letters
- archive-unarchive restores and re-confirm re-archives
- maintenance/reconcile_archive_ledger.py reports zero disk-to-ledger drift
"""
from __future__ import annotations

import hashlib
import json
import os
from pathlib import Path
import shutil
import socket
import sqlite3
import subprocess
import sys
import tempfile
import time
import urllib.error
import urllib.parse
import urllib.request
import uuid

REPO = Path(__file__).resolve().parents[1]
RUST_BIN = REPO / "services/file-operations/target/debug/face-file-operations"
RECONCILER = REPO / "maintenance/reconcile_archive_ledger.py"


def free_port() -> int:
    with socket.socket() as s:
        s.bind(("127.0.0.1", 0))
        return int(s.getsockname()[1])


def http_json(url: str, body: dict | None = None, method: str | None = None) -> tuple[int, dict]:
    data = None if body is None else json.dumps(body).encode("utf-8")
    req = urllib.request.Request(
        url,
        data=data,
        method=method or ("POST" if body is not None else "GET"),
        headers={"Content-Type": "application/json"},
    )
    try:
        with urllib.request.urlopen(req, timeout=60) as resp:
            return resp.status, json.load(resp)
    except urllib.error.HTTPError as err:
        raw = err.read().decode("utf-8", errors="replace")
        try:
            parsed = json.loads(raw)
        except Exception:
            parsed = {"raw": raw}
        return err.code, parsed


class NoRedirect(urllib.request.HTTPRedirectHandler):
    def redirect_request(self, req, fp, code, msg, headers, newurl):
        return None


def main() -> None:
    assert RUST_BIN.exists(), f"Missing Rust binary at {RUST_BIN}; run cargo build first"
    tmp_base = Path("/tmp").resolve()
    root = Path(tempfile.mkdtemp(prefix="face-admin-person-fileops-item133-", dir=tmp_base))
    rust_proc = None
    next_proc = None
    try:
        (root / ".fileops-fixture").write_text("person file operations", encoding="utf-8")
        base = root / "base"
        media = root / "media"
        ledger = root / "ledger.db"
        (base / "processing").mkdir(parents=True)
        (base / "watermarks").mkdir(parents=True)
        inbox = media / "pikpak/My Telegram/sub"
        inbox.mkdir(parents=True)
        (media / "pikpak/creators").mkdir(parents=True)
        # Deliberately omit media/pikpak/channels to exercise #37 missing root creation.

        # Seed faces.db
        faces = sqlite3.connect(base / "faces.db")
        faces.execute("CREATE TABLE videos(vid TEXT PRIMARY KEY, path TEXT, name TEXT, collection TEXT)")
        faces.execute("CREATE TABLE faces(vid TEXT, thumb TEXT, score REAL)")
        faces.commit()
        faces.close()

        # Seed processing.db (matches processing_scheduler schema)
        proc_db = sqlite3.connect(base / "processing/processing.db")
        proc_db.executescript(
            """
            CREATE TABLE settings (key TEXT PRIMARY KEY, value TEXT NOT NULL);
            CREATE TABLE tasks (
                vid TEXT PRIMARY KEY,
                path TEXT NOT NULL UNIQUE,
                name TEXT NOT NULL,
                size INTEGER NOT NULL,
                mtime_ns TEXT NOT NULL,
                duration REAL,
                stage TEXT NOT NULL,
                retry_stage TEXT,
                text_attempts INTEGER NOT NULL DEFAULT 0,
                face_attempts INTEGER NOT NULL DEFAULT 0,
                next_retry REAL,
                priority INTEGER NOT NULL DEFAULT 0,
                is_new INTEGER NOT NULL DEFAULT 1,
                batch_id TEXT,
                created_at REAL NOT NULL,
                updated_at REAL NOT NULL,
                error TEXT,
                manual INTEGER NOT NULL DEFAULT 0,
                deferred INTEGER NOT NULL DEFAULT 0,
                note TEXT,
                data TEXT NOT NULL DEFAULT '{}',
                run_id TEXT,
                video_path TEXT,
                assigned_node_id TEXT,
                attempt_id TEXT,
                lease_expires_at REAL,
                coordinator_generation INTEGER NOT NULL DEFAULT 1,
                auto_opt_out INTEGER NOT NULL DEFAULT 0
            );
            CREATE TABLE events (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                at REAL NOT NULL,
                vid TEXT,
                kind TEXT NOT NULL,
                message TEXT NOT NULL
            );
            """
        )
        proc_db.commit()
        proc_db.close()

        # Seed Peach ledger.db
        ldb = sqlite3.connect(ledger)
        ldb.executescript(
            """
            CREATE TABLE asset (
                id INTEGER PRIMARY KEY,
                location TEXT DEFAULT 'R',
                path TEXT,
                name TEXT,
                medium TEXT DEFAULT 'video',
                size INTEGER,
                disposal TEXT
            );
            CREATE TABLE entity (
                id INTEGER PRIMARY KEY,
                kind TEXT,
                canonical_name TEXT,
                normalized_name TEXT,
                metadata_json TEXT,
                created_at TEXT,
                updated_at TEXT
            );
            CREATE TABLE entity_alias (
                entity_id INTEGER,
                alias TEXT,
                PRIMARY KEY(entity_id, alias)
            );
            CREATE TABLE asset_entity (
                asset_id INTEGER,
                entity_id INTEGER,
                role TEXT,
                source TEXT,
                confidence REAL,
                metadata_json TEXT,
                first_seen_at TEXT,
                last_seen_at TEXT,
                PRIMARY KEY(asset_id, entity_id, role)
            );
            """
        )
        ldb.commit()
        ldb.close()

        # Seed 3 videos + existing creator target for keep-both collision
        wm_key = hashlib.sha256(b"alice-wm").hexdigest()
        samples = [
            ("v-person", "alpha.mp4", b"video-alpha-bytes", wm_key),
            ("v-channel", "beta.mp4", b"video-beta-bytes", ""),
            ("v-collide", "alpha.mp4", b"video-collide-different", ""),
        ]
        # Place v-collide in a subfolder so its filename collides in creators/Alice/alpha.mp4
        collide_dir = media / "pikpak/My Telegram/sub2"
        collide_dir.mkdir(parents=True)

        faces = sqlite3.connect(base / "faces.db")
        proc_db = sqlite3.connect(base / "processing/processing.db")
        ldb = sqlite3.connect(ledger)
        fps: dict[str, dict] = {}
        for idx, (vid, name, payload, wk) in enumerate(samples):
            p = (collide_dir if vid == "v-collide" else inbox) / name
            p.write_bytes(payload)
            st = p.stat()
            mtime_ns = str(st.st_mtime_ns)
            path_str = str(p)
            rel = p.relative_to(media)
            win_path = "R:\\media\\" + str(rel).replace("/", "\\")
            cands = (
                [
                    {
                        "key": wk,
                        "kind": "account",
                        "platform": "onlyfans",
                        "token": "@alice",
                        "text": "onlyfans.com/alice",
                        "frames": 5,
                    }
                ]
                if wk
                else []
            )
            data = {
                "kind": "none",
                "ready": True,
                "text_complete": True,
                "face_complete": True,
                "watermark": {"status": "done", "candidates": cands},
                "face": {"matches": []},
                "candidates": [],
            }
            faces.execute(
                "INSERT INTO videos(vid, path, name, collection) VALUES(?, ?, ?, ?)",
                (vid, path_str, name, "My Telegram"),
            )
            proc_db.execute(
                "INSERT INTO tasks(vid, path, name, size, mtime_ns, stage, retry_stage, batch_id, created_at, updated_at, manual, deferred, note, data) "
                "VALUES(?, ?, ?, ?, ?, 'review', '', 'b1', ?, ?, 0, 0, '', ?)",
                (vid, path_str, name, st.st_size, mtime_ns, 100.0 + idx, 100.0 + idx, json.dumps(data)),
            )
            ldb.execute(
                "INSERT INTO asset(path, name, size) VALUES(?, ?, ?)",
                (win_path, name, st.st_size),
            )
            fps[vid] = {"path": path_str, "size": st.st_size, "mtime_ns": mtime_ns}
        faces.commit()
        proc_db.commit()
        ldb.commit()
        faces.close()
        proc_db.close()
        ldb.close()

        rust_port = free_port()
        rust_url = f"http://127.0.0.1:{rust_port}"
        rust_env = {
            **os.environ,
            "FACES_BASE": str(base),
            "MEDIA2_ROOT": str(media),
            "PEACH_LEDGER_PATH": str(ledger),
            "FILE_OPERATIONS_BIND": f"127.0.0.1:{rust_port}",
            "FILE_OPERATIONS_FIXTURE_ROOT": str(root),
        }
        rust_log = (root / "rust.log").open("wb")
        rust_proc = subprocess.Popen(
            [str(RUST_BIN)],
            cwd=REPO,
            env=rust_env,
            stdout=rust_log,
            stderr=rust_log,
        )
        for _ in range(150):
            if rust_proc.poll() is not None:
                raise RuntimeError((root / "rust.log").read_text())
            try:
                st, _ = http_json(f"{rust_url}/health")
                if st == 200:
                    break
            except OSError:
                time.sleep(0.1)
        else:
            raise RuntimeError("Rust service failed to start")

        next_port = 8922
        next_url = f"http://127.0.0.1:{next_port}"
        next_env = {
            **os.environ,
            "FACES_BASE": str(base),
            "MEDIA2_ROOT": str(media),
            "PEACH_LEDGER_PATH": str(ledger),
            "FILE_OPERATIONS_BACKEND": "rust",
            "FILE_OPERATIONS_ENABLE_RUST": "1",
            "FILE_OPERATIONS_RUST_URL": rust_url,
            "NEXT_TELEMETRY_DISABLED": "1",
        }
        next_log = (root / "next.log").open("wb")
        next_proc = subprocess.Popen(
            [
                "node",
                "node_modules/next/dist/bin/next",
                "dev",
                "--hostname",
                "127.0.0.1",
                "--port",
                str(next_port),
            ],
            cwd=REPO,
            env=next_env,
            stdout=next_log,
            stderr=next_log,
        )
        for _ in range(600):
            if next_proc.poll() is not None:
                raise RuntimeError((root / "next.log").read_text())
            try:
                st, _ = http_json(f"{next_url}/api/processing/archive")
                if st == 200:
                    break
            except OSError:
                time.sleep(0.2)
        else:
            raise RuntimeError("Next.js on 8922 failed to start:\n" + (root / "next.log").read_text())

        # 1. Verify /integration redirects to /operations?tab=tasks&view=archive
        opener = urllib.request.build_opener(NoRedirect())
        try:
            resp = opener.open(f"{next_url}/integration", timeout=15)
            raise AssertionError(f"Expected redirect from /integration, got {resp.status}")
        except urllib.error.HTTPError as redir:
            assert redir.code in (307, 308), f"Expected 307/308, got {redir.code}"
            loc = redir.headers.get("Location", "")
            assert "/operations?tab=tasks&view=archive" in loc, f"Unexpected Location: {loc}"

        # 2. Verify /operations?tab=tasks&view=archive renders 200
        with urllib.request.urlopen(f"{next_url}/operations?tab=tasks&view=archive", timeout=30) as r:
            assert r.status == 200

        # 3. Direct confirm-archive: person (Alice) + watermark rule
        op1 = str(uuid.uuid4())
        st1, res1 = http_json(
            f"{next_url}/api/review/confirm-archive",
            {
                "operation_id": op1,
                "vids": ["v-person"],
                "creator": "Alice",
                "target_kind": "creator",
                "source": "review",
                "watermark_keys": [wm_key],
                "fingerprints": {"v-person": fps["v-person"]},
            },
        )
        assert st1 == 200 and res1["ok"] is True and res1["moved"] == 1, (st1, res1)
        assert "rule_warning" not in res1, res1
        assert (media / "pikpak/creators/Alice/alpha.mp4").exists()

        # Idempotent replay of op1
        st1_rep, res1_rep = http_json(
            f"{next_url}/api/review/confirm-archive",
            {
                "operation_id": op1,
                "vids": ["v-person"],
                "creator": "Alice",
                "target_kind": "creator",
                "source": "review",
                "watermark_keys": [wm_key],
                "fingerprints": {"v-person": fps["v-person"]},
            },
        )
        assert st1_rep == 200 and res1_rep == res1

        # 4. Direct confirm-archive: channel (StudioX) creating missing channels/ root
        op2 = str(uuid.uuid4())
        st2, res2 = http_json(
            f"{next_url}/api/review/confirm-archive",
            {
                "operation_id": op2,
                "vids": ["v-channel"],
                "creator": "StudioX",
                "target_kind": "channel",
                "source": "review",
                "fingerprints": {"v-channel": fps["v-channel"]},
            },
        )
        assert st2 == 200 and res2["ok"] is True and res2["moved"] == 1, (st2, res2)
        assert (media / "pikpak/channels/StudioX/beta.mp4").exists()

        # 5. Direct confirm-archive: keep-both collision on Alice/alpha.mp4
        op3 = str(uuid.uuid4())
        st3, res3 = http_json(
            f"{next_url}/api/review/confirm-archive",
            {
                "operation_id": op3,
                "vids": ["v-collide"],
                "creator": "Alice",
                "target_kind": "creator",
                "source": "review",
                "fingerprints": {"v-collide": fps["v-collide"]},
            },
        )
        assert st3 == 200 and res3["ok"] is True and res3["keep_both"] == 1, (st3, res3)

        # 6. Verify integration-queue.json stays empty (0)
        qfile = base / "integration-queue.json"
        if qfile.exists():
            qdata = json.loads(qfile.read_text())
            assert len(qdata) == 0, f"integration-queue.json must be empty, got {qdata}"

        # 7. Verify /api/processing/archive lists history and 0 dead letters
        st_rec, recs = http_json(f"{next_url}/api/processing/archive")
        assert st_rec == 200 and recs["ok"] is True, (st_rec, recs)
        assert recs["counts"]["dead_letters"] == 0, recs
        assert recs["counts"]["history"] == 3, recs

        # 8. Unarchive v-channel then re-confirm-archive
        st_un, res_un = http_json(
            f"{next_url}/api/plan/unarchive",
            {"vid": "v-channel", "op_id": op2},
        )
        assert st_un == 200 and res_un["ok"] is True and res_un["auto_opt_out"] is True, (st_un, res_un)
        assert (inbox / "beta.mp4").exists()
        st2b, res2b = http_json(
            f"{next_url}/api/review/confirm-archive",
            {
                "operation_id": str(uuid.uuid4()),
                "vids": ["v-channel"],
                "creator": "StudioX",
                "target_kind": "channel",
                "source": "review",
                "fingerprints": {"v-channel": fps["v-channel"]},
            },
        )
        assert st2b == 200 and res2b["ok"] is True, (st2b, res2b)

        # 9. Run maintenance/reconcile_archive_ledger.py -> zero drift!
        rec_out = subprocess.run(
            [
                sys.executable,
                str(RECONCILER),
                "--media-root",
                str(media),
                "--ledger",
                str(ledger),
                "--fail-on-drift",
                "--json",
            ],
            capture_output=True,
            text=True,
            check=True,
        )
        report = json.loads(rec_out.stdout)
        print("RECONCILE_REPORT:", json.dumps(report, ensure_ascii=False))
        assert report["ok"] is True and report["drift_total"] == 0, report
        assert report["disk_videos"]["total"] == 3, report
        assert report["disk_videos"]["by_collection"] == {"creators": 2, "channels": 1}, report
        assert report["matched"] == 3, report
        print("PASS Item 133 8922 E2E smoke + reconciler zero drift")
    finally:
        for p in (next_proc, rust_proc):
            if p and p.poll() is None:
                p.terminate()
                try:
                    p.wait(timeout=5)
                except subprocess.TimeoutExpired:
                    p.kill()
        shutil.rmtree(root, ignore_errors=True)


if __name__ == "__main__":
    main()
