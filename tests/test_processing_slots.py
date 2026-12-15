"""Real resident processes, loopback inference, no production models or media."""
from concurrent.futures import Future, ThreadPoolExecutor
from contextlib import contextmanager, nullcontext
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
import os
from pathlib import Path
import sqlite3
import subprocess
import sys
import tempfile
import threading
import time
import unittest
from unittest.mock import Mock, patch
import urllib.request
import uuid

sys.path.insert(0, str(Path(__file__).resolve().parents[1] / 'maintenance'))
import processing_compute as compute
import processing_faces as faces
import processing_worker as worker
from processing_publication import PublicationError, recover_publications


def mock_daemon():
    import numpy as np

    def infer(task):
        payload = json.dumps([task['run_id'], task['stage'], os.getpid()]).encode()
        url = 'http://127.0.0.1:' + os.environ['FIXTURE_PORT']
        with urllib.request.urlopen(url, data=payload, timeout=10) as response:
            assert response.read() == b'ok'

    def extract(task, *args):
        infer(task)
        return dict(embeddings=np.empty((0, 512)), thumbs=[], timestamps=[]), False, 1

    def scan(task, *args, **kwargs):
        infer(task)
        return dict(candidates=[], sampled_frames=1)

    faces.extract_features = extract
    worker.scan_video = scan
    worker.PaddleEngine = object
    compute.main()


@contextmanager
def inference_fixture(delay=0.1):
    records = []
    ocr = threading.Lock()

    class Handler(BaseHTTPRequestHandler):
        def log_message(self, *args):
            pass

        def do_POST(self):
            run, stage, pid = json.loads(self.rfile.read(int(self.headers['Content-Length'])))
            row = dict(run=run, stage=stage, pid=pid, start=time.monotonic())
            records.append(row)
            # One OCR execution lane, two possible face lanes.
            with ocr if stage == 'text' else nullcontext():
                row['execution'] = time.monotonic()
                time.sleep(delay)
                row['end'] = time.monotonic()
            try:
                self.send_response(200)
                self.end_headers()
                self.wfile.write(b'ok')
            except BrokenPipeError:
                pass

    popen = subprocess.Popen

    def launch(cmd, **kwargs):
        if '--serve' in cmd and cmd[1] == str(Path(compute.__file__).resolve()):
            cmd = [cmd[0], str(Path(__file__).resolve()), *cmd[2:]]
        return popen(cmd, **kwargs)

    with ThreadingHTTPServer(('127.0.0.1', 0), Handler) as server:
        thread = threading.Thread(target=server.serve_forever, daemon=True)
        thread.start()
        env = {k: v for k, v in os.environ.items()
               if not k.startswith(('PROCESSING_', 'FILE_OPERATIONS_', 'FACES_BASE', 'MEDIA2_ROOT'))}
        with patch.dict(os.environ, dict(env, FIXTURE_PORT=str(server.server_port)), clear=True), \
                patch.object(subprocess, 'Popen', launch):
            compute.RESIDENT_POOL.resize(2)
            try:
                yield records
            finally:
                compute.RESIDENT_POOL.resize(0)
                compute.RESIDENT_POOL.resize(1)
                server.shutdown()
                thread.join()


class SlotTests(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory(prefix='marked-processing-slots-')
        self.addCleanup(tmp.cleanup)
        self.base = Path(tmp.name)
        self.root = self.base / 'media'
        self.root.mkdir()
        (self.base / 'processing/tmp').mkdir(parents=True)
        with sqlite3.connect(self.base / 'faces.db') as db:
            db.execute('CREATE TABLE videos(vid TEXT,path TEXT)')
        self.rebuild()

    def rebuild(self):
        with patch('processing_faces.native', return_value={'version': 'a' * 64}):
            return faces.build_references(self.base, self.root)

    def task(self, stage):
        run = str(uuid.uuid4())
        path = self.root / (run + '.mp4')
        path.write_bytes(b'fixture')
        return dict(stage=stage, vid=run, name=path.name, run_id=run, batch_id='fixture',
                    path=str(path), size=7, mtime_ns=str(path.stat().st_mtime_ns))

    def test_overlap(self):
        with inference_fixture() as records, ThreadPoolExecutor(2) as pool:
            # Measure overlap of resident requests independently of cold interpreter startup.
            with compute.RESIDENT_POOL.slot() as first, compute.RESIDENT_POOL.slot() as second:
                first.ensure_alive()
                second.ensure_alive()
            for pair in [('face', 'face'), ('face', 'text'), ('text', 'text')]:
                with self.subTest(pair=pair):
                    records.clear()
                    tasks = list(map(self.task, pair))
                    list(pool.map(lambda t: worker.stage_subprocess(t, self.base, self.root), tasks))
                    self.assertEqual({r['run'] for r in records}, {t['run_id'] for t in tasks})
                    self.assertLess(max(r['start'] for r in records), min(r['end'] for r in records))
                    self.assertEqual(len({r['pid'] for r in records}), 2)

    def test_timeout_does_not_kill_peer(self):
        with inference_fixture(.45) as records, ThreadPoolExecutor(2) as pool:
            ready = threading.Barrier(2, timeout=10)

            def work(timeout):
                with compute.RESIDENT_POOL.slot() as client:
                    check(client, timeout)

            def check(client, timeout):
                pid = client.ensure_alive()['pid']
                ready.wait()
                if timeout:
                    with self.assertRaises(TimeoutError):
                        client.run_stage(self.task('face'), self.base, self.root, timeout=.15)
                    self.assertNotEqual(pid, client.ensure_alive()['pid'])
                else:
                    result = client.run_stage(self.task('text'), self.base, self.root, timeout=4)
                    self.assertEqual(result['status'], 'done')
                    self.assertEqual(pid, client.health()['pid'])

            list(pool.map(work, [True, False]))
            self.assertEqual(len(records), 2)

    def test_reference_rebuilds_and_reads_are_atomic(self):
        def rebuild(_):
            faces.build_references(self.base, self.root)
            import numpy as np
            with np.load(self.base / 'processing/references.npz') as data:
                self.assertEqual(str(data['input_version']), 'a' * 64)
                self.assertEqual(data['embeddings'].shape, (0, 512))

        def state(command, body):
            self.assertEqual(command, 'analysis-state')
            return {'version': 'a' * 64}

        with inference_fixture(), patch('processing_faces.native', state), \
                ThreadPoolExecutor(2) as pool:
            list(pool.map(rebuild, range(8)))
        self.assertFalse(list((self.base / 'processing/tmp').glob('references-*')))

    def test_unknown_receipt_drains_before_recovery_and_refill(self):
        executor, stop = Mock(), Mock()
        unknown, peer = Future(), Future()
        state = dict(desired=2, paused=False, active=0)
        executor.submit.side_effect = [unknown, peer]
        stopped = threading.Event()
        stop.is_set.side_effect = stopped.is_set
        steps = []

        def tick(_):
            if not unknown.done():
                unknown.set_exception(PublicationError('lost response', uncertain=True))
            elif not peer.done():
                self.assertEqual(executor.submit.call_count, 2)
                steps.append('peer finished')
                peer.set_result(True)
                state['paused'] = True
            else:
                stopped.set()

        stop.wait.side_effect = tick
        with patch.object(worker, 'recover_publications', side_effect=lambda _: steps.append('replay')), \
                patch.object(worker, 'recover', side_effect=lambda _: steps.append('recover')):
            worker.run_slots(executor, stop, state, self.base, self.root)
        self.assertEqual(steps, ['peer finished', 'replay', 'recover'])
        self.assertEqual(executor.submit.call_count, 2)

    def test_shrinking_pool_drains_surplus_without_interrupting_peer(self):
        with inference_fixture():
            pool = compute.RESIDENT_POOL
            with pool.slot() as first, pool.slot() as second:
                pids = [c.ensure_alive()['pid'] for c in (first, second)]
                pool.resize(1)
                self.assertEqual([c.health()['pid'] for c in (first, second)], pids)
            with pool.slot() as remaining:
                self.assertIn(remaining.health()['pid'], pids)
                self.assertEqual(sum(c._process is not None for c in (first, second)), 1)

    def test_shutdown_closes_outstanding_discovery_slot(self):
        with inference_fixture():
            pool = compute.RESIDENT_POOL
            with pool.slot() as client:
                client.ensure_alive()
                process = client._process
                pool.resize(0)
                self.assertIsNotNone(process.poll())
                with self.assertRaises(RuntimeError):
                    client.ensure_alive()

    def test_replay_writer_busy_preserves_pending_request(self):
        attempt = self.base / 'processing/attempts' / str(uuid.uuid4())
        attempt.mkdir(parents=True)
        (attempt / 'publication.json').write_text(json.dumps({'operation_id': attempt.name}))
        busy = PublicationError('busy', 409, code='writer_busy')
        with patch('processing_publication.native', side_effect=[busy, {'ok': True}]) as send:
            with self.assertRaises(PublicationError):
                recover_publications(self.base)
            self.assertFalse((attempt / 'receipt.json').exists())
            recover_publications(self.base)
            self.assertEqual(send.call_args_list[0], send.call_args_list[1])
            self.assertTrue(json.loads((attempt / 'receipt.json').read_text())['ok'])


if __name__ == '__main__':
    if '--serve' in sys.argv:
        mock_daemon()
    else:
        unittest.main()
