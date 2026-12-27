"""Real Rust HTTP service, bound to loopback with a disposable marked fixture."""
import json
import os
from pathlib import Path
import socket
import sqlite3
import subprocess
import tempfile
import time
import unittest
from urllib.error import HTTPError, URLError
from urllib.request import Request, urlopen
from uuid import uuid4

ROOT = Path(__file__).resolve().parents[1]
BINARY = ROOT / "services/file-operations/target/debug/face-file-operations"


@unittest.skipUnless(BINARY.is_file(), "build the Rust service first")
class ImagePackHTTP(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory(prefix="face-admin-person-fileops-packs-", dir="/tmp")
        self.addCleanup(tmp.cleanup)
        root = Path(tmp.name).resolve()
        (root / ".fileops-fixture").write_text("person file operations")
        (root / "base/processing").mkdir(parents=True)
        self.inbox = root / "media/pikpak/inbox"
        for i in range(25):
            directory = self.inbox / f"set-{i:02}"
            directory.mkdir(parents=True)
            (directory / "sample.jpg").write_bytes(b"fixture")
        (self.inbox / "loose.jpg").write_bytes(b"unrelated")
        (self.inbox / "link").symlink_to(self.inbox / "set-00")
        db = sqlite3.connect(root / "ledger.db")
        db.executescript((ROOT / "tests/fixtures/peach-contract-schema.sql").read_text())
        db.close()
        with socket.socket() as sock:
            sock.bind(("127.0.0.1", 0))
            addr = f"127.0.0.1:{sock.getsockname()[1]}"
        self.url = "http://" + addr
        proc = subprocess.Popen([BINARY], stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL,
            env=dict(PATH=os.environ["PATH"], FILE_OPERATIONS_FIXTURE_ROOT=str(root),
                     MEDIA2_ROOT=str(root / "media"), FACES_BASE=str(root / "base"),
                     PEACH_LEDGER_PATH=str(root / "ledger.db"), FILE_OPERATIONS_BIND=addr))
        self.addCleanup(proc.wait, 10)
        self.addCleanup(proc.terminate)
        for _ in range(100):
            try:
                self.page = self.call("/v1/image-packs")
                return
            except URLError:
                time.sleep(.05)
        self.fail("isolated service failed to start")

    def call(self, route, data=None):
        req = Request(self.url + route, data=json.dumps(data).encode() if data else None,
                      headers={"Content-Type": "application/json"})
        with urlopen(req, timeout=5) as response:
            return json.load(response)

    def test_paging_search_reject_symlink_and_stale_preview(self):
        self.assertEqual(self.page["total"], 25)
        self.assertEqual(len(self.page["items"]), 24)
        self.assertEqual(len(self.call("/v1/image-packs?offset=24")["items"]), 1)
        self.assertEqual(self.call("/v1/image-packs?q=SET-00")["total"], 1)
        with self.assertRaises(HTTPError):
            self.call("/v1/image-packs?sample=inbox/link/sample.jpg")
        item = self.page["items"][0]
        request = dict(id=str(uuid4()), action="image-pack", person="",
                       payload=dict(kind="stage", dir=item["dir"], version=item["version"]))
        preview = self.call("/v1/person-files", dict(mode="preview", request=request))
        (self.inbox / "set-00/late.mp4").write_bytes(b"new")
        with self.assertRaises(HTTPError) as err:
            self.call("/v1/person-files", dict(mode="apply", request=request, version=preview["version"]))
        self.assertEqual(err.exception.code, 409)
        self.assertTrue((self.inbox / "set-00/sample.jpg").exists())

    def test_flat_root_only_strict_stems_follow_video(self):
        root = self.inbox.parents[2]
        video = self.inbox / "mixed.mp4"
        video.write_bytes(b"fixture")
        for name in ("mixed.JPG", "mixed.nfo", "mixed.srt", "mixed.txt", "mixed-cover.jpg"):
            (self.inbox / name).write_bytes(b"attachment")
        with sqlite3.connect(root / "base/faces.db") as db:
            db.execute("CREATE TABLE IF NOT EXISTS videos(vid TEXT PRIMARY KEY,path TEXT,name TEXT,collection TEXT)")
            db.execute("INSERT INTO videos VALUES(?,?,?,?)", ("mixed-vid", str(video), video.name, "inbox"))
        with sqlite3.connect(root / "base/processing/processing.db") as db:
            db.execute("""INSERT INTO tasks(vid, path, name, size, mtime_ns, stage, retry_stage,
              batch_id, created_at, updated_at, manual, deferred, note, data)
              VALUES(?, ?, ?, ?, ?, 'review', '', 'b1', 1, 1, 0, 0, '', ?)""",
              ("mixed-vid", str(video), video.name, 7, str(video.stat().st_mtime_ns),
               json.dumps(dict(ready=True, kind="none", text_complete=True, face_complete=True))))
        page = self.call("/v1/archive", dict(command="review-page", body=dict(view="all")))
        row = page["rows"][0]
        body = dict(operation_id=str(uuid4()), vids=["mixed-vid"], creator="MixedTest",
                    source="review", target_kind="creator", review_session=page["session"],
                    review_tokens={"mixed-vid": row["review_token"]},
                    review_group=dict(key=page["group"]["key"], deferred=False),
                    fingerprints={"mixed-vid": {k: row[k] for k in ("path", "size", "mtime_ns")}})
        receipt = self.call("/v1/archive", dict(command="review-confirm-archive", body=body))
        self.assertEqual(receipt["companions"]["moved"], 4)
        for name in ("mixed.JPG", "mixed.nfo", "mixed.srt", "mixed.txt"):
            self.assertEqual((self.inbox.parent / "creators/MixedTest" / name).read_bytes(), b"attachment")
        self.assertTrue((self.inbox / "loose.jpg").exists())
        self.assertTrue((self.inbox / "mixed-cover.jpg").exists())
