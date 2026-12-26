import hashlib
import json
import sqlite3
import tempfile
import unittest
from importlib.util import find_spec
from pathlib import Path
from unittest.mock import patch

from maintenance import backfill_static_overlay as job
from maintenance.watermark_worker import fingerprint


class OverlayBackfillTests(unittest.TestCase):
    def setUp(self):
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.root = Path(temp.name)
        (self.root / '.fixture-marker').write_text('overlay-test')
        video = self.root / 'test.mp4'
        video.write_bytes(b'fixture')
        self.item = dict(fingerprint(video), vid='video')

    def test_read_only_selection(self):
        (self.root / 'processing').mkdir()
        db = self.root / 'processing/processing.db'
        con = sqlite3.connect(db)
        con.execute('CREATE TABLE tasks(vid,path,size,mtime_ns,manual,deferred,stage,data)')
        for vid, manual, deferred, stage, kind, done in [
            ('a', 0, 0, 'review', 'none', False), ('b', 0, 1, 'review', 'none', False),
            ('c', 1, 1, 'review', 'none', False), ('d', 0, 0, 'review', 'suggested', False),
            ('e', 0, 0, 'review', 'conflict', False), ('f', 0, 0, 'error', 'none', False),
            ('g', 0, 0, 'excluded', 'none', False), ('h', 0, 0, 'review', 'none', True),
        ]:
            wm = dict(status='done')
            if done:
                wm['static_overlay'] = {}
            con.execute('INSERT INTO tasks VALUES (?,?,?,?,?,?,?,?)',
                        (vid, 'p', 1, '2', manual, deferred, stage, json.dumps(dict(kind=kind, watermark=wm))))
        con.commit()
        con.close()
        before = db.read_bytes()
        self.assertEqual([t['vid'] for t in job.targets(self.root, None, False, 9)], ['b', 'a'])
        self.assertEqual(len(job.targets(self.root, None, True, 1)), 1)
        self.assertEqual(job.targets(self.root, 'c', False, 1), [])
        self.assertEqual(job.targets(self.root, 'c', True, 1)[0]['vid'], 'c')
        self.assertEqual(before, db.read_bytes())

    def test_dry_run_and_stale_source(self):
        with patch.object(job, 'native') as publish, patch.object(job, 'video_duration') as probe:
            self.assertEqual(job.backfill(self.item, self.root, self.root, dry_run=True), 'dry_run')
            with self.assertRaises(ValueError):
                job.backfill(dict(self.item, size=1), self.root, self.root)
            probe.assert_not_called()
            publish.assert_not_called()

    @unittest.skipUnless(all(find_spec(m) for m in ('PIL', 'cv2', 'numpy')), 'overlay dependencies')
    def test_only_publishes_usable_composite(self):
        from PIL import Image

        def frames(count):
            for i in range(count):
                image = Image.new('RGB', (96, 64), (40 + 15*i,) * 3)
                image.paste((220,)*3, (30, 0, 36, 64))
                yield i, i + 1, image

        def accept(command, body):
            self.assertEqual(command, 'processing-static-overlay')
            self.assertEqual(body['source'], {k: self.item[k] for k in ('path', 'size', 'mtime_ns')})
            attempt = body['attempt_id']
            name = hashlib.sha256(('video' + attempt).encode()).hexdigest() + '-01.jpg'
            self.assertEqual(body['static_overlay']['evidence'], name)
            with Image.open(self.root / 'processing/attempts' / attempt / 'watermarks/evidence' / name) as jpeg:
                self.assertEqual((jpeg.format, jpeg.mode), ('JPEG', 'L'))
            return dict(ok=True, attempt_id=attempt)

        with patch.object(job, 'native', side_effect=accept) as publish, \
             patch.object(job, 'video_duration', return_value=10), \
             patch.object(job, 'extract_frames', side_effect=[frames(3), frames(8)]) as decode:
            self.assertEqual(job.backfill(self.item, self.root, self.root), 'insufficient_frames')
            publish.assert_not_called()
            self.assertFalse((self.root / 'processing').exists())
            self.assertEqual(job.backfill(self.item, self.root, self.root), 'generated')
            self.assertEqual(len(decode.call_args.args[1]), 8)
            publish.assert_called_once()
