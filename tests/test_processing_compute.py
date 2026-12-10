"""Tests for resident pure-calculation model runtime, write boundary enforcement, and daemon auto-restart."""
import hashlib
import json
import os
from pathlib import Path
import signal
import sqlite3
import tempfile
import unittest
from unittest.mock import patch

from processing_compute import (
    RUNTIME,
    ResidentComputeClient,
    _ComputeHttpError,
    compute_write_guard,
)
from processing_faces import FACE_VERSION, MODEL_HASHES, cached_features, extract_features, save_npz
from processing_worker import text_stage
from watermark_worker import prepare_paddlex_cache_home


class _FakeOcrEngine:
    init_count = 0

    def __init__(self):
        type(self).init_count += 1


class ResidentComputeTests(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory(prefix='marked-compute-test-')
        self.root = Path(self.temp.name)
        self.base = self.root / 'base'
        self.media = self.root / 'media'
        (self.base / 'processing/attempts').mkdir(parents=True)
        (self.base / 'processing/tmp').mkdir(parents=True)
        (self.base / 'jobs').mkdir(parents=True)
        (self.base / 'watermarks').mkdir(parents=True)
        (self.media / 'pikpak/unsorted').mkdir(parents=True)
        RUNTIME.reset()
        _FakeOcrEngine.init_count = 0

    def tearDown(self):
        RUNTIME.reset()
        self.temp.cleanup()

    def _make_video(self, name='clip.mp4', content=b'video-content-bytes'):
        video = self.media / 'pikpak/unsorted' / name
        video.write_bytes(content)
        stat = video.stat()
        return {
            'vid': f'vid-{name}',
            'path': str(video),
            'name': name,
            'size': stat.st_size,
            'mtime_ns': str(stat.st_mtime_ns),
            'stage': 'text',
            'run_id': '11111111-1111-4111-8111-111111111111',
            'batch_id': 'batch-1',
            'data': '{}',
        }

    def test_ocr_engine_stays_resident_across_multiple_tasks(self):
        def fake_scan(task, root, directory, engine, attempt_id, progress=None):
            self.assertIsInstance(engine, _FakeOcrEngine)
            return {'candidates': [], 'frames_sampled': 4}

        with patch('processing_worker.PaddleEngine', _FakeOcrEngine), patch(
            'processing_worker.scan_video', side_effect=fake_scan
        ):
            for idx in range(3):
                task = self._make_video(f'v{idx}.mp4', f'bytes-{idx}'.encode())
                task['run_id'] = f'11111111-1111-4111-8111-11111111111{idx}'
                out = text_stage(task, self.base, self.media)
                self.assertEqual(out['execution']['resident_load_count'], 1)
                self.assertEqual(out['execution']['resident_tasks_run'], idx + 1)

        snap = RUNTIME.health_snapshot()
        self.assertTrue(snap['ocr_loaded'])
        self.assertEqual(snap['ocr_load_count'], 1)
        self.assertEqual(snap['ocr_tasks_run'], 3)
        self.assertEqual(_FakeOcrEngine.init_count, 1)

    def test_face_runtime_verifies_model_hashes_and_reuses_loaded_instance(self):
        model_home = self.root / 'insightface/models/buffalo_l'
        model_home.mkdir(parents=True)
        det_bytes = b'fake-det-model'
        rec_bytes = b'fake-rec-model'
        (model_home / 'det_10g.onnx').write_bytes(det_bytes)
        (model_home / 'w600k_r50.onnx').write_bytes(rec_bytes)
        expected = {
            'det_10g.onnx': hashlib.sha256(det_bytes).hexdigest(),
            'w600k_r50.onnx': hashlib.sha256(rec_bytes).hexdigest(),
        }

        class FakeFaceAnalysis:
            loads = 0

            def __init__(self, **kwargs):
                type(self).loads += 1

            def prepare(self, **kwargs):
                pass

        with patch.dict('sys.modules', {
            'onnxruntime': type('ort', (), {'SessionOptions': lambda: type('opt', (), {'intra_op_num_threads': 1, 'inter_op_num_threads': 1})()}),
            'insightface': type('ins', (), {}),
            'insightface.app': type('app', (), {'FaceAnalysis': FakeFaceAnalysis}),
        }):
            r1 = RUNTIME.get_face_runtime('cpu', model_home, expected)
            r2 = RUNTIME.get_face_runtime('cpu', model_home, expected)
            self.assertIs(r1, r2)
            self.assertEqual(FakeFaceAnalysis.loads, 1)
            self.assertEqual(RUNTIME.face_load_count, 1)
            self.assertEqual(RUNTIME.face_tasks_run, 2)

            # Corrupting model hash must fail closed
            (model_home / 'w600k_r50.onnx').write_bytes(b'tampered')
            with self.assertRaises(ValueError):
                RUNTIME.get_face_runtime('cpu', model_home, expected)

    def test_compute_write_guard_allows_only_attempt_tmp_and_blocks_business_truth(self):
        run_id = '22222222-2222-4222-8222-222222222222'
        ro_db = self.base / 'faces.db'
        con = sqlite3.connect(ro_db)
        con.execute('CREATE TABLE videos (vid TEXT PRIMARY KEY, path TEXT)')
        con.commit()
        con.close()

        with compute_write_guard(self.base, self.media, run_id=run_id):
            # Allowed: attempt dir, processing/tmp
            attempt_file = self.base / 'processing/attempts' / run_id / 'features.npz'
            attempt_file.parent.mkdir(parents=True, exist_ok=True)
            attempt_file.write_bytes(b'ok-attempt')
            tmp_file = self.base / 'processing/tmp/staged.npz'
            tmp_file.write_bytes(b'ok-tmp')

            # Allowed: read-only SQLite URI
            ro = sqlite3.connect(f'file:{ro_db}?mode=ro', uri=True)
            ro.execute('SELECT * FROM videos').fetchall()
            ro.close()

            # Forbidden: writing to jobs/, other attempts, processing.db, references.npz, business JSON, media root
            for forbidden in (
                self.base / 'jobs' / f'{run_id}.json',
                self.base / 'processing/attempts/99999999-9999-4999-8999-999999999999/hack.txt',
                self.base / 'processing/references.npz',
                self.base / 'processing/processing.db',
                self.base / 'report.json',
                self.base / 'integration-queue.json',
                self.media / 'pikpak/unsorted/tamper.mp4',
            ):
                with self.assertRaises(PermissionError, msg=f'expected PermissionError for {forbidden}'):
                    forbidden.parent.mkdir(parents=True, exist_ok=True)
                    forbidden.write_text('forbidden')

            # Forbidden: writable SQLite connection
            with self.assertRaises(PermissionError):
                sqlite3.connect(str(ro_db))

    def test_resident_compute_daemon_health_and_crash_auto_restart(self):
        client = ResidentComputeClient()
        try:
            snap1 = client.ensure_alive()
            self.assertTrue(snap1['ok'])
            pid1 = snap1['pid']
            self.assertEqual(client.start_count, 1)
            self.assertEqual(client.restart_count, 0)

            # Second ensure_alive reuses the same resident process
            snap2 = client.ensure_alive()
            self.assertEqual(snap2['pid'], pid1)
            self.assertEqual(client.start_count, 1)

            # Simulate unexpected crash of resident daemon process
            os.kill(pid1, signal.SIGKILL)
            if client._process is not None:
                client._process.wait(timeout=3)

            # Next ensure_alive detects dead daemon and automatically restarts it
            snap3 = client.ensure_alive()
            self.assertTrue(snap3['ok'])
            self.assertNotEqual(snap3['pid'], pid1)
            self.assertEqual(client.start_count, 2)
            self.assertGreaterEqual(client.restart_count, 1)
        finally:
            client.close()

    def test_cached_features_reuses_rust_cache_check_when_task_data_has_no_face_entry(self):
        import numpy as np
        task = self._make_video('reuse.mp4', b'video-reuse')
        task['stage'] = 'face'
        # Simulate task['data'] after a text stage re-run where only watermark is present
        task['data'] = json.dumps({'watermark': {'pipeline': 'p1', 'candidates': []}, 'text_complete': True})
        prev_run = 'aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa'
        feat_file = self.base / 'processing/attempts' / prev_run / 'features.npz'
        save_npz(
            feat_file,
            version=FACE_VERSION,
            model_hashes=json.dumps(MODEL_HASHES, sort_keys=True),
            path=task['path'],
            size=task['size'],
            mtime_ns=str(task['mtime_ns']),
            source_dev=12,
            source_ino=34,
            embeddings=np.ones((2, 512), dtype=np.float32),
            thumbs=np.array(['a.jpg', 'b.jpg']),
            timestamps=np.array([1.0, 2.0], dtype=np.float32),
        )
        feat_sha = hashlib.sha256(feat_file.read_bytes()).hexdigest()
        task['_cache_check'] = {
            'text_valid': True,
            'face_feature_valid': True,
            'feature_cache': str(feat_file),
            'feature_cache_sha256': feat_sha,
            'source_identity': {'dev': 12, 'ino': 34},
        }
        reused = cached_features(self.base, task)
        self.assertIsNotNone(reused)
        self.assertEqual(reused['embeddings'].shape, (2, 512))
        self.assertEqual(task['_feature_cache'], str(feat_file))
        self.assertEqual(task['_feature_cache_sha256'], feat_sha)
        self.assertEqual(task['_source_identity'], {'dev': 12, 'ino': 34})

    def test_prepare_paddlex_cache_home_uses_writable_tmp_and_links_official_models(self):
        readonly_src = self.root / 'readonly_paddlex'
        model_dir = readonly_src / 'official_models' / 'PP-OCRv5_mobile_det'
        model_dir.mkdir(parents=True)
        (model_dir / 'inference.yml').write_text('Global: {}')
        readonly_src.chmod(0o555)
        self.addCleanup(lambda: readonly_src.exists() and readonly_src.chmod(0o755))

        scratch_dir = self.root / 'scratch_paddlex'
        with patch.dict(os.environ, {'PADDLE_PDX_CACHE_HOME': str(readonly_src)}, clear=False):
            os.environ.pop('PADDLE_PDX_DISABLE_MODEL_SOURCE_CHECK', None)
            with compute_write_guard(self.base, self.media, run_id='33333333-3333-4333-8333-333333333333'):
                resolved = prepare_paddlex_cache_home(
                    scratch_root=scratch_dir,
                    candidate_dirs=[readonly_src],
                )
                self.assertEqual(resolved, scratch_dir)
                self.assertEqual(os.environ.get('PADDLE_PDX_CACHE_HOME'), str(scratch_dir))
                self.assertEqual(os.environ.get('PADDLE_PDX_DISABLE_MODEL_SOURCE_CHECK'), 'True')
                probe = scratch_dir / 'temp' / 'write-check.txt'
                probe.write_text('ok')
                self.assertEqual(probe.read_text(), 'ok')
                probe.unlink()
            link = scratch_dir / 'official_models'
            self.assertTrue(link.is_symlink())
            self.assertEqual(link.resolve(), (readonly_src / 'official_models').resolve())

    def test_ocr_init_failure_marks_runtime_poisoned_and_recycles_daemon(self):
        class FailingOcrEngine:
            def __init__(self):
                raise RuntimeError("[Errno 13] Permission denied: '/root/.paddlex/temp'")

        with self.assertRaises(RuntimeError):
            RUNTIME.get_ocr_engine(FailingOcrEngine)
        snap = RUNTIME.health_snapshot()
        self.assertTrue(RUNTIME.ocr_init_poisoned)
        self.assertTrue(snap['ocr_init_poisoned'])
        self.assertFalse(snap['ok'])

        client = ResidentComputeClient()
        try:
            snap1 = client.ensure_alive()
            pid1 = snap1['pid']
            task = self._make_video('poison.mp4', b'video-poison')
            orig_request = client._request

            def fake_post_poisoned(method, path, payload=None, timeout=10.0):
                if method == 'POST':
                    raise _ComputeHttpError('init failed', 500, {'ok': False, 'poisoned': True, 'error': 'init failed'})
                return orig_request(method, path, payload=payload, timeout=timeout)

            with patch.object(client, '_request', side_effect=fake_post_poisoned):
                with self.assertRaises(_ComputeHttpError):
                    client.run_stage(task, self.base, self.media)
            self.assertEqual(client.restart_count, 1)
            self.assertIsNone(client._process)

            snap2 = client.ensure_alive()
            self.assertTrue(snap2['ok'])
            pid2 = snap2['pid']
            self.assertNotEqual(pid2, pid1)

            def fake_post_pdx(method, path, payload=None, timeout=10.0):
                if method == 'POST':
                    raise _ComputeHttpError(
                        'PDX has already been initialized. Reinitialization is not supported.',
                        500,
                        {'ok': False, 'error': 'PDX has already been initialized. Reinitialization is not supported.'},
                    )
                return orig_request(method, path, payload=payload, timeout=timeout)

            with patch.object(client, '_request', side_effect=fake_post_pdx):
                with self.assertRaises(_ComputeHttpError):
                    client.run_stage(task, self.base, self.media)
            self.assertEqual(client.restart_count, 2)
            self.assertIsNone(client._process)

            snap3 = client.ensure_alive()
            self.assertTrue(snap3['ok'])
            self.assertNotEqual(snap3['pid'], pid2)
        finally:
            client.close()


if __name__ == '__main__':
    unittest.main()
