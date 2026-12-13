"""Contract, loopback HTTP, and worker integration tests for stateless POST /v1/ocr."""
import hashlib
import http.client
import io
import json
import os
import pathlib
import sys
import tempfile
import threading
import unittest
from types import SimpleNamespace
from unittest.mock import patch

from PIL import Image

sys.path.insert(0, str(pathlib.Path(__file__).resolve().parents[1]))
sys.path.insert(0, str(pathlib.Path(__file__).resolve().parents[1] / 'maintenance'))

from services.gpu_inference.broker import Broker
from services.gpu_inference.client import Client
from services.gpu_inference.ocr import OcrBroker
from services.gpu_inference.protocol import (
    Binding, Fingerprint, MAX_BODY_BYTES, OcrRequest, OcrResult,
    ProtocolError, Request, canonical, now_ms,
)
from services.gpu_inference.server import Server
from processing_compute import RUNTIME
from processing_worker import text_stage
from watermark_worker import OcrClient, configured_ocr_urls, fingerprint, scan_video

TOKEN = 'isolated-ocr-test-token-' + 'y' * 32
HASH = 'a' * 64


def jpeg_bytes(width=320, height=180, color=(20, 40, 60)) -> bytes:
    buf = io.BytesIO()
    Image.new('RGB', (width, height), color).save(buf, format='JPEG', quality=90)
    return buf.getvalue()


def make_ocr_request(width=320, height=180, **overrides) -> OcrRequest:
    data = jpeg_bytes(width, height)
    params = {
        'request_id': 'ocr-req-1',
        'deadline_ms': now_ms() + 30_000,
        'image_sha256': hashlib.sha256(data).hexdigest(),
        'width': width,
        'height': height,
        'image': data,
    }
    params.update(overrides)
    return OcrRequest(**params)


class FakeResources:
    busy = False

    def sample(self, timeout=3):
        return {'available': True, 'busy': self.busy, 'memory_free_mib': 8192}


class FakeDetector:
    model_sha256 = HASH
    preprocess_version = 'scrfd-640-bgr8-det0.5-nms0.4-v1'
    execution = {
        'stage': 'detection', 'model_sha256': HASH, 'preprocess_version': preprocess_version,
        'runtime_version': 'fixture', 'provider_proof': 'startup_profile',
        'providers': ['CUDAExecutionProvider', 'CPUExecutionProvider'],
        'cuda_kernel_events': 1, 'cpu_kernel_events': 1,
    }

    def __init__(self):
        self.calls = 0

    def infer(self, req):
        self.calls += 1
        return []


class FakeOcrModel:
    execution = {'stage': 'ocr', 'engine': 'paddleocr', 'device': 'cpu'}

    def __init__(self, items=None):
        self.calls = 0
        self.requests = []
        self.items = items if items is not None else [
            {'text': 'myfans.jp/demo_star', 'confidence': 0.94, 'box': [10, 12, 180, 38]},
        ]

    def infer(self, req: OcrRequest):
        self.calls += 1
        self.requests.append(req)
        return list(self.items)


class OcrContractTests(unittest.TestCase):
    def test_landscape_image_allowed_and_oversized_pixels_rejected(self):
        req = make_ocr_request(1600, 900)
        parsed = OcrRequest.parse(req.wire())
        self.assertEqual((parsed.width, parsed.height), (1600, 900))
        self.assertEqual(parsed.request_hash, req.request_hash)

        too_many_pixels = req.wire()
        too_many_pixels['image']['width'] = 3000
        too_many_pixels['image']['height'] = 2000
        with self.assertRaises(ProtocolError) as exc:
            OcrRequest.parse(too_many_pixels)
        self.assertEqual((exc.exception.status, exc.exception.code), (413, 'image_too_large'))

        bad_hash = req.wire()
        bad_hash['image']['sha256'] = '0' * 64
        with self.assertRaisesRegex(ProtocolError, 'image_hash_mismatch'):
            OcrRequest.parse(bad_hash)

    def test_ocr_result_parse_and_tuples(self):
        req = make_ocr_request()
        raw = {
            'schema_version': 1,
            'stage': 'ocr',
            'request_id': req.request_id,
            'request_hash': req.request_hash,
            'service_instance': 'inst-1',
            'execution': {'stage': 'ocr', 'engine': 'paddleocr', 'device': 'cpu'},
            'items': [{'text': '@creator_1', 'confidence': 0.88, 'box': [1, 2, 30, 18]}],
            'timing': {'queue_ms': 0.5, 'inference_ms': 12.4, 'total_ms': 13.0},
        }
        res = OcrResult.parse(raw, req)
        self.assertEqual(res.tuples(), [('@creator_1', 0.88, [1, 2, 30, 18])])

        with self.assertRaisesRegex(ProtocolError, 'response_context_mismatch'):
            OcrResult.parse({**raw, 'request_id': 'other'}, req)


class OcrHttpServerTests(unittest.TestCase):
    def setUp(self):
        self.resources = FakeResources()
        self.ocr_model = FakeOcrModel()
        self.ocr_broker = OcrBroker(self.ocr_model, self.resources)
        self.server = Server(('127.0.0.1', 0), None, TOKEN, ocr_broker=self.ocr_broker)
        self.thread = threading.Thread(target=self.server.serve_forever, kwargs={'poll_interval': 0.01}, daemon=True)
        self.thread.start()
        self.port = self.server.server_address[1]
        self.client = Client(f'http://127.0.0.1:{self.port}', TOKEN)

    def tearDown(self):
        self.server.shutdown()
        self.server.server_close()
        self.ocr_broker.close()
        self.thread.join(1)

    def raw(self, method, path, body=b'', headers=None):
        conn = http.client.HTTPConnection('127.0.0.1', self.port, timeout=2)
        try:
            conn.request(method, path, body=body, headers=headers or {})
            resp = conn.getresponse()
            return resp.status, resp.read()
        finally:
            conn.close()

    def test_authenticated_ocr_roundtrip_health_and_drain(self):
        live = self.client._call('/health/live')
        self.assertTrue(live['live'])
        ready = self.client.ready()
        self.assertTrue(ready['accepting'])
        self.assertTrue(ready['ocr']['enabled'])

        req = make_ocr_request(1600, 900)
        res = self.client.ocr(req)
        self.assertEqual(res.tuples(), [('myfans.jp/demo_star', 0.94, [10, 12, 180, 38])])
        self.assertEqual(self.ocr_model.calls, 1)

        drain = self.client.drain()
        self.assertTrue(drain['draining'])
        self.assertTrue(drain['drained'])
        with self.assertRaisesRegex(ProtocolError, 'service_draining'):
            self.client.ocr(make_ocr_request())

    def test_auth_401_403_and_payload_size_guard(self):
        for headers in ({}, {'Authorization': 'Bearer wrong-token'}):
            status, body = self.raw('POST', '/v1/ocr', body=b'{}', headers=headers)
            self.assertEqual(status, 401)
            self.assertNotIn(TOKEN.encode(), body)

        status, _ = self.raw(
            'POST', '/v1/ocr',
            headers={
                'Authorization': 'Bearer ' + TOKEN,
                'Content-Type': 'application/json',
                'Content-Length': str(MAX_BODY_BYTES + 1),
            },
        )
        self.assertEqual(status, 413)
        self.assertEqual(self.ocr_model.calls, 0)

        # 403 must never be retried by Client.ocr
        with patch.object(self.client, '_call', side_effect=ProtocolError('forbidden', 403, True)) as mocked:
            with self.assertRaises(ProtocolError) as exc:
                self.client.ocr(make_ocr_request())
            self.assertEqual(exc.exception.status, 403)
            self.assertEqual(mocked.call_count, 1)

    def test_cuda_only_mode_requires_no_ocr_deps_and_returns_404_for_ocr(self):
        from services.gpu_inference import server as gpu_server

        face_detector = FakeDetector()
        face_broker = Broker(face_detector, FakeResources())
        cuda_only_server = Server(('127.0.0.1', 0), face_broker, TOKEN)
        cuda_thread = threading.Thread(target=cuda_only_server.serve_forever, kwargs={'poll_interval': 0.01}, daemon=True)
        cuda_thread.start()
        try:
            cuda_client = Client(f'http://127.0.0.1:{cuda_only_server.server_address[1]}', TOKEN)
            with self.assertRaises(ProtocolError) as exc:
                cuda_client.ocr(make_ocr_request())
            self.assertEqual((exc.exception.status, exc.exception.code), (404, 'ocr_not_enabled'))
            self.assertTrue(cuda_client.ready()['accepting'])
            face_req = Request(
                'face-1',
                Binding('t', 'v', 'b', 'a', 'l', 'g', now_ms() + 60_000, Fingerprint(8, '1', HASH), HASH, 'p'),
                HASH, 'scrfd-640-bgr8-det0.5-nms0.4-v1', now_ms() + 30_000,
                0, 0, hashlib.sha256(b'\x89PNG').hexdigest(), 8, 8, b'\x89PNG',
            )
            self.assertEqual(len(cuda_client.detect(face_req).faces), 0)
        finally:
            cuda_only_server.shutdown()
            cuda_only_server.server_close()
            face_broker.close()
            cuda_thread.join(1)

        # Verify CUDA-only main() starts without paddleocr installed
        with tempfile.TemporaryDirectory() as tmp:
            root = pathlib.Path(tmp)
            tok = root / 'tok'
            tok.write_text(TOKEN)
            tok.chmod(0o600)
            model = root / 'det_10g.onnx'
            model.write_bytes(b'det')

            class FakeServer:
                def __init__(self, addr, broker, auth_token, **kwargs):
                    self.broker = broker
                    self.ocr_broker = kwargs.get('ocr_broker')

                def serve_forever(self, poll_interval=0.2):
                    return

                def server_close(self):
                    return

            with patch.dict(sys.modules, {'paddleocr': None}), \
                 patch.object(sys, 'argv', [
                     'server', '--model', str(model), '--model-sha256', HASH,
                     '--token-file', str(tok), '--host', '127.0.0.1', '--port', '0',
                 ]), \
                 patch.object(gpu_server, 'ResourcePolicy') as pol, \
                 patch.object(gpu_server, 'Detector', return_value=FakeDetector()), \
                 patch.object(gpu_server, 'Server', FakeServer), \
                 patch.object(gpu_server.signal, 'signal'):
                pol.return_value.sample.return_value = {'available': True, 'busy': False, 'memory_free_mib': 2000}
                gpu_server.main()


class RemoteOcrWorkerIntegrationTests(unittest.TestCase):
    def setUp(self):
        RUNTIME.reset()
        self.resources = FakeResources()
        self.ocr_model = FakeOcrModel()
        self.ocr_broker = OcrBroker(self.ocr_model, self.resources)
        self.server = Server(('127.0.0.1', 0), None, TOKEN, ocr_broker=self.ocr_broker)
        self.thread = threading.Thread(target=self.server.serve_forever, kwargs={'poll_interval': 0.01}, daemon=True)
        self.thread.start()
        self.url = f'http://127.0.0.1:{self.server.server_address[1]}'

    def tearDown(self):
        RUNTIME.reset()
        self.server.shutdown()
        self.server.server_close()
        self.ocr_broker.close()
        self.thread.join(1)

    def test_configured_ocr_urls_and_failover(self):
        self.assertEqual(configured_ocr_urls({}), [])
        self.assertEqual(configured_ocr_urls({'PROCESSING_OCR_URL': 'http://127.0.0.1:8921/'}), ['http://127.0.0.1:8921'])
        self.assertEqual(
            configured_ocr_urls({'PROCESSING_OCR_URLS': 'http://127.0.0.1:8921/, http://192.168.2.45:8921'}),
            ['http://127.0.0.1:8921', 'http://192.168.2.45:8921'],
        )

        # Primary drained (503 service_draining) -> fails over to healthy secondary
        draining_broker = OcrBroker(FakeOcrModel(), FakeResources())
        draining_broker.begin_drain()
        draining_server = Server(('127.0.0.1', 0), None, TOKEN, ocr_broker=draining_broker)
        t2 = threading.Thread(target=draining_server.serve_forever, kwargs={'poll_interval': 0.01}, daemon=True)
        t2.start()
        try:
            draining_url = f'http://127.0.0.1:{draining_server.server_address[1]}'
            client = OcrClient([draining_url, self.url], [TOKEN], allow_private_http=True)
            tuples = client.recognize_tuples(Image.new('RGB', (200, 100)))
            self.assertEqual(tuples, [('myfans.jp/demo_star', 0.94, [10, 12, 180, 38])])

            # 401 auth failure must NOT silently fail over to next endpoint
            bad_client = OcrClient([self.url, draining_url], ['wrong-' + TOKEN], allow_private_http=True)
            with self.assertRaises(ProtocolError) as auth_err:
                bad_client.recognize_tuples(Image.new('RGB', (200, 100)))
            self.assertEqual(auth_err.exception.status, 401)
            self.assertFalse(draining_broker.draining is False)

            # Large image (> OCR_MAX_DIMENSION) shrinks and rescales returned boxes
            big_tuples = client.recognize_tuples(Image.new('RGB', (8192, 512)))
            self.assertEqual(big_tuples, [('myfans.jp/demo_star', 0.94, [20, 24, 360, 76])])
        finally:
            draining_server.shutdown()
            draining_server.server_close()
            draining_broker.close()
            t2.join(1)

    def test_scan_video_uses_remote_ocr_without_leaking_paths(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = pathlib.Path(tmp)
            video = root / 'private-secret-clip.mp4'
            video.write_bytes(b'video-bytes')

            def fake_subproc(cmd, **kwargs):
                if cmd[0] == 'ffprobe':
                    return SimpleNamespace(stdout='{"format":{"duration":10}}')
                Image.new('RGB', (640, 360), (40, 40, 40)).save(cmd[-1])
                return SimpleNamespace(returncode=0)

            with patch.dict(os.environ, {
                'PROCESSING_OCR_URL': self.url,
                'PROCESSING_OCR_TOKEN': TOKEN,
                'PROCESSING_OCR_PRIVATE_HTTP': '1',
            }):
                engine = OcrClient()
                with patch('watermark_worker.subprocess.run', side_effect=fake_subproc):
                    result = scan_video(dict(fingerprint(video), vid='vid-secret'), root, root, engine, 'job-ocr')

            self.assertEqual(result['sampled_frames'], 8)
            self.assertEqual(len(result['candidates']), 1)
            self.assertEqual((result['candidates'][0]['platform'], result['candidates'][0]['token']), ('MyFans', 'demo_star'))
            self.assertGreater(self.ocr_model.calls, 0)
            for req in self.ocr_model.requests:
                wire_text = canonical(req.wire()).decode()
                self.assertNotIn('private-secret-clip', wire_text)
                self.assertNotIn(str(root), wire_text)

    def test_text_stage_selects_remote_ocr_or_local_paddle(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = pathlib.Path(tmp)
            base = root / 'base'
            media = root / 'media'
            run1 = '11111111-1111-4111-8111-111111111111'
            run2 = '22222222-2222-4222-8222-222222222222'
            (base / 'processing/attempts' / run1 / 'watermarks').mkdir(parents=True)
            (base / 'processing/attempts' / run2 / 'watermarks').mkdir(parents=True)
            (base / 'watermarks').mkdir(parents=True)
            (media / 'pikpak/unsorted').mkdir(parents=True)
            clip = media / 'pikpak/unsorted/clip.mp4'
            clip.write_bytes(b'clip')
            task = {
                'vid': 'vid-1',
                'path': str(clip),
                'size': clip.stat().st_size,
                'mtime_ns': str(clip.stat().st_mtime_ns),
                'stage': 'text',
                'run_id': run1,
                'batch_id': 'batch-1',
                'data': '{}',
            }

            with patch.dict(os.environ, {'PROCESSING_OCR_URL': self.url, 'PROCESSING_OCR_TOKEN': TOKEN}), \
                 patch('processing_worker.scan_video', return_value={'candidates': [], 'sampled_frames': 8}):
                out_remote = text_stage(task, base, media)
            self.assertEqual(out_remote['execution']['backend'], 'remote-ocr')
            self.assertIsInstance(RUNTIME.ocr_engine, OcrClient)

            RUNTIME.reset()
            task['run_id'] = run2
            with patch.dict(os.environ, {}, clear=False):
                os.environ.pop('PROCESSING_OCR_URL', None)
                os.environ.pop('PROCESSING_OCR_URLS', None)
                with patch('processing_worker.PaddleEngine', lambda: SimpleNamespace(recognize=lambda img: [])), \
                     patch('processing_worker.scan_video', return_value={'candidates': [], 'sampled_frames': 8}):
                    out_local = text_stage(task, base, media)
            self.assertEqual(out_local['execution']['backend'], 'cpu')


if __name__ == '__main__':
    unittest.main()
