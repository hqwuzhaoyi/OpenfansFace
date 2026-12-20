"""Item 133 Phase 1 end-to-end smoke test on port 8922 (isolated /tmp fixture).

Verifies:
- /integration redirects to /operations?tab=tasks&view=archive when queue is empty
- /integration?legacy=1 renders legacy queue page (200) for fallback/migration
- /operations?tab=tasks&view=archive renders 200
- /api/review/confirm-archive enforces real review_session + review_tokens + source=review
- Consecutive person + channel (missing channels/ root) + keep-both confirmations via
  /api/review/confirm-archive bypass integration-queue.json (queue stays 0)
- Duplicate op_id replays idempotently
- /api/processing/archive shows history and zero dead letters
- archive-unarchive restores and re-confirm re-archives
- Real subprocess SIGKILL crash window (ledger_committed_unrecorded) recovers cleanly on restart
  with zero duplicate entity/asset_entity rows and operations.sqlite3 user_version == 11
- maintenance/reconcile_archive_ledger.py reports zero disk-to-ledger drift
"""
from __future__ import annotations

import hashlib
import json
import os
from pathlib import Path
import shutil
import signal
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

        faces = sqlite3.connect(base / "faces.db")
        faces.execute("CREATE TABLE videos(vid TEXT PRIMARY KEY, path TEXT, name TEXT, collection TEXT)")
        faces.execute("CREATE TABLE faces(vid TEXT, thumb TEXT, score REAL)")
        faces.commit()
        faces.close()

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

        wm_key = hashlib.sha256(b"alice-wm").hexdigest()
        samples = [
            ("v-person", "alpha.mp4", b"video-alpha-bytes", wm_key),
            ("v-channel", "beta.mp4", b"video-beta-bytes", ""),
            ("v-collide", "alpha.mp4", b"video-collide-different", ""),
            ("v-sigkill", "crash.mp4", b"video-sigkill-bytes", ""),
        ]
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

        def start_rust():
            log = (root / "rust.log").open("ab")
            proc = subprocess.Popen(
                [str(RUST_BIN)],
                cwd=REPO,
                env=rust_env,
                stdout=log,
                stderr=log,
            )
            for _ in range(150):
                if proc.poll() is not None:
                    raise RuntimeError((root / "rust.log").read_text())
                try:
                    st, _ = http_json(f"{rust_url}/health")
                    if st == 200:
                        return proc
                except OSError:
                    time.sleep(0.1)
            raise RuntimeError("Rust service failed to start")

        rust_proc = start_rust()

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
            "NEXT_PUBLIC_DIRECT_ARCHIVE": "1",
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

        # 1. Verify /integration redirects when queue empty and ?legacy=1 renders 200
        opener = urllib.request.build_opener(NoRedirect())
        try:
            resp = opener.open(f"{next_url}/integration", timeout=15)
            raise AssertionError(f"Expected redirect from /integration, got {resp.status}")
        except urllib.error.HTTPError as redir:
            assert redir.code in (307, 308), f"Expected 307/308, got {redir.code}"
            loc = redir.headers.get("Location", "")
            assert "/operations?tab=tasks&view=archive" in loc, f"Unexpected Location: {loc}"

        with urllib.request.urlopen(f"{next_url}/integration?legacy=1", timeout=30) as r:
            assert r.status == 200

        with urllib.request.urlopen(f"{next_url}/operations?tab=tasks&view=archive", timeout=30) as r:
            assert r.status == 200

        # 2. Fetch real review sessions and tokens across both folder groups
        def get_review_tokens() -> tuple[str, dict[str, str], dict]:
            st_r, page1 = http_json(f"{next_url}/api/review?view=all&limit=50")
            assert st_r == 200, (st_r, page1)
            session = page1["session"]
            tokens = {}
            groups = {}
            for g in page1.get("groups", []):
                st_g, pg = http_json(
                    f"{next_url}/api/review?session={urllib.parse.quote(session)}&view=all&group={urllib.parse.quote(g['key'])}&limit=50"
                )
                assert st_g == 200, (st_g, pg)
                for row in pg.get("rows", []):
                    tokens[row["vid"]] = row["review_token"]
                    groups[row["vid"]] = {"key": pg["group"]["key"], "deferred": False}
            return session, tokens, groups

        session, tokens, groups = get_review_tokens()
        assert set(tokens.keys()) >= {"v-person", "v-channel", "v-collide", "v-sigkill"}, tokens

        # Verify invalid target_kind and missing review_tokens are rejected
        st_bad_tk, _ = http_json(
            f"{next_url}/api/review/confirm-archive",
            {
                "operation_id": str(uuid.uuid4()),
                "vids": ["v-person"],
                "creator": "Alice",
                "target_kind": "bogus",
                "review_session": session,
                "review_tokens": {"v-person": tokens["v-person"]},
                "review_group": groups["v-person"],
                "fingerprints": {"v-person": fps["v-person"]},
            },
        )
        assert st_bad_tk == 400, st_bad_tk

        st_bad_tok, _ = http_json(
            f"{next_url}/api/review/confirm-archive",
            {
                "operation_id": str(uuid.uuid4()),
                "vids": ["v-person"],
                "creator": "Alice",
                "target_kind": "creator",
                "review_session": session,
                "review_tokens": {"v-person": str(uuid.uuid4())},
                "review_group": groups["v-person"],
                "fingerprints": {"v-person": fps["v-person"]},
            },
        )
        assert st_bad_tok == 409, st_bad_tok

        # 3. Direct confirm-archive: person (Alice) + watermark rule
        op1 = str(uuid.uuid4())
        st1, res1 = http_json(
            f"{next_url}/api/review/confirm-archive",
            {
                "operation_id": op1,
                "vids": ["v-person"],
                "creator": "Alice",
                "target_kind": "creator",
                "review_session": session,
                "review_tokens": {"v-person": tokens["v-person"]},
                "review_group": groups["v-person"],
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
                "review_session": session,
                "review_tokens": {"v-person": tokens["v-person"]},
                "review_group": groups["v-person"],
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
                "review_session": session,
                "review_tokens": {"v-channel": tokens["v-channel"]},
                "review_group": groups["v-channel"],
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
                "review_session": session,
                "review_tokens": {"v-collide": tokens["v-collide"]},
                "review_group": groups["v-collide"],
                "fingerprints": {"v-collide": fps["v-collide"]},
            },
        )
        assert st3 == 200 and res3["ok"] is True and res3["keep_both"] == 1, (st3, res3)

        # 6. Verify integration-queue.json stays empty (0)
        qfile = base / "integration-queue.json"
        if qfile.exists():
            qdata = json.loads(qfile.read_text())
            assert len(qdata) == 0, f"integration-queue.json must be empty, got {qdata}"

        # 7. Real subprocess SIGKILL window test: pause at ledger_committed_unrecorded, SIGKILL, restart, verify convergence!
        fault_file = root / "rust-fault.json"
        reached_file = root / "rust-fault-reached.json"
        fault_file.write_text(json.dumps({"phase": "ledger_committed_unrecorded", "mode": "pause", "milliseconds": 10000}))
        op4 = str(uuid.uuid4())
        import threading
        def fire_sigkill_confirm():
            try:
                http_json(
                    f"{next_url}/api/review/confirm-archive",
                    {
                        "operation_id": op4,
                        "vids": ["v-sigkill"],
                        "creator": "Alice",
                        "target_kind": "creator",
                        "review_session": session,
                        "review_tokens": {"v-sigkill": tokens["v-sigkill"]},
                        "review_group": groups["v-sigkill"],
                        "fingerprints": {"v-sigkill": fps["v-sigkill"]},
                    },
                )
            except Exception:
                pass
        t = threading.Thread(target=fire_sigkill_confirm, daemon=True)
        t.start()
        for _ in range(100):
            if reached_file.exists():
                break
            time.sleep(0.05)
        assert reached_file.exists(), "Fault checkpoint ledger_committed_unrecorded was not reached"
        os.kill(rust_proc.pid, signal.SIGKILL)
        rust_proc.wait(timeout=5)
        t.join(timeout=5)
        fault_file.unlink()
        reached_file.unlink()

        # Restart Rust service and verify recovery converges op4 to done without duplicate entity/links
        rust_proc = start_rust()
        st_prog, prog4 = http_json(f"{next_url}/api/plan/progress?id={op4}")
        assert st_prog == 200 and prog4["job"]["status"] == "complete", (st_prog, prog4)
        assert prog4["saga_state"] == "done", prog4
        assert (media / "pikpak/creators/Alice/crash.mp4").exists()

        # Check operations.sqlite3 stays at SCHEMA_VERSION == 11
        ops_db = sqlite3.connect(base / "file-operations-rust/operations.sqlite3")
        uv = ops_db.execute("PRAGMA user_version").fetchone()[0]
        assert uv == 11, f"Expected user_version=11, got {uv}"
        ops_db.close()

        # Check ledger.db has no duplicate entities or asset_entity links after SIGKILL recovery
        ldb = sqlite3.connect(ledger)
        alice_entities = ldb.execute("SELECT count(*) FROM entity WHERE kind='creator' AND canonical_name='Alice'").fetchone()[0]
        assert alice_entities == 1, f"Expected 1 Alice entity, got {alice_entities}"
        sigkill_links = ldb.execute(
            "SELECT count(*) FROM asset_entity ae JOIN asset a ON a.id=ae.asset_id WHERE a.path LIKE '%crash.mp4'"
        ).fetchone()[0]
        assert sigkill_links == 1, f"Expected 1 asset_entity link for crash.mp4, got {sigkill_links}"
        ldb.close()

        # 8. Unarchive v-channel then re-confirm-archive with fresh review token
        st_un, res_un = http_json(
            f"{next_url}/api/plan/unarchive",
            {"vid": "v-channel", "op_id": op2},
        )
        assert st_un == 200 and res_un["ok"] is True and res_un["auto_opt_out"] is True, (st_un, res_un)
        assert (inbox / "beta.mp4").exists()

        s2, t2, g2 = get_review_tokens()
        assert "v-channel" in t2, t2
        st2b, res2b = http_json(
            f"{next_url}/api/review/confirm-archive",
            {
                "operation_id": str(uuid.uuid4()),
                "vids": ["v-channel"],
                "creator": "StudioX",
                "target_kind": "channel",
                "review_session": s2,
                "review_tokens": {"v-channel": t2["v-channel"]},
                "review_group": g2["v-channel"],
                "fingerprints": {"v-channel": fps["v-channel"]},
            },
        )
        assert st2b == 200 and res2b["ok"] is True, (st2b, res2b)

        # 9. Verify /api/processing/archive lists history and 0 dead letters
        st_rec, recs = http_json(f"{next_url}/api/processing/archive")
        assert st_rec == 200 and recs["ok"] is True, (st_rec, recs)
        assert recs["counts"]["dead_letters"] == 0, recs
        assert recs["counts"]["history"] == 5, recs
        assert recs["legacy_queue_count"] == 0, recs

        # 10. Run maintenance/reconcile_archive_ledger.py -> zero drift!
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
        assert report["disk_videos"]["total"] == 4, report
        assert report["disk_videos"]["by_collection"] == {"creators": 3, "channels": 1}, report
        assert report["matched"] == 4, report
        print("PASS Item 133 8922 E2E smoke + SIGKILL recovery + reconciler zero drift")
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
