"""Tests for multi-endpoint PROCESSING_GPU_URLS pool, failover, and macOS LaunchAgent template."""
import hashlib
import os
import pathlib
import plistlib
import struct
import sys
import threading
import time
import unittest
import uuid
import zlib
from unittest.mock import patch

sys.path.insert(0, str(pathlib.Path(__file__).resolve().parents[1]))
sys.path.insert(0, str(pathlib.Path(__file__).resolve().parents[1] / 'maintenance'))

import processing_gpu
from processing_gpu import Detector, EndpointPool, inference_status, parse_endpoint_specs
from services.gpu_inference.broker import Broker
from services.gpu_inference.client import Client
from services.gpu_inference.protocol import Binding, Fingerprint, ProtocolError, Request, now_ms
from services.gpu_inference.server import Server

HASH = 'a' * 64
TOKEN_A = 'pool-token-alpha-' + 'a' * 32
TOKEN_B = 'pool-token-bravo-' + 'b' * 32


def png(width=8, height=8):
    def chunk(kind, payload):
        return struct.pack('!I', len(payload)) + kind + payload + struct.pack('!I', zlib.crc32(kind + payload))
    return (
        b'\x89PNG\r\n\x1a\n'
        + chunk(b'IHDR', struct.pack('!IIBBBBB', width, height, 8, 2, 0, 0, 0))
        + chunk(b'IDAT', zlib.compress(b''.join(b'\x00' + bytes(width * 3) for _ in range(height))))
        + chunk(b'IEND', b'')
    )


def make_detect_request():
    image = png()
    return Request(
        str(uuid.uuid4()),
        Binding(
            'task-1', 'video-1', 'batch-1', 'attempt-1', 'lease-1', 'gen-1',
            now_ms() + 60_000, Fingerprint(100, '123', HASH), HASH, 'pipeline-1',
        ),
        HASH,
        'scrfd-640-bgr8-det0.5-nms0.4-v1',
        now_ms() + 30_000,
        0,
        0,
        hashlib.sha256(image).hexdigest(),
        8,
        8,
        image,
    )


class FakeResources:
    busy = False

    def sample(self, timeout=3):
        return {'available': True, 'busy': self.busy, 'memory_free_mib': 4096}


class FakeModel:
    model_sha256 = HASH
    preprocess_version = 'scrfd-640-bgr8-det0.5-nms0.4-v1'

    def __init__(self, provider='CUDAExecutionProvider', faces=None):
        self.calls = 0
        self.faces = faces if faces is not None else []
        if provider == 'CoreMLExecutionProvider':
            self.execution = {
                'stage': 'detection', 'model_sha256': HASH, 'preprocess_version': self.preprocess_version,
                'runtime_version': '1.23.2', 'provider_proof': 'startup_profile',
                'providers': ['CoreMLExecutionProvider', 'CPUExecutionProvider'],
                'cuda_kernel_events': 0, 'coreml_kernel_events': 8, 'cpu_kernel_events': 1,
            }
        else:
            self.execution = {
                'stage': 'detection', 'model_sha256': HASH, 'preprocess_version': self.preprocess_version,
                'runtime_version': '1.23.2', 'provider_proof': 'startup_profile',
                'providers': ['CUDAExecutionProvider', 'CPUExecutionProvider'],
                'cuda_kernel_events': 12, 'cpu_kernel_events': 1,
            }

    def infer(self, request):
        self.calls += 1
        return list(self.faces)


class EndpointSpecTests(unittest.TestCase):
    def test_single_url_and_multi_url_parsing(self):
        self.assertEqual(
            parse_endpoint_specs({'PROCESSING_GPU_URL': 'http://127.0.0.1:8921/', 'PROCESSING_GPU_TOKEN': TOKEN_A}),
            [('http://127.0.0.1:8921', TOKEN_A)],
        )
        self.assertEqual(
            parse_endpoint_specs({
                'PROCESSING_GPU_URLS': 'http://127.0.0.1:8921/, http://192.168.2.45:8921',
                'PROCESSING_GPU_TOKEN': TOKEN_A,
            }),
            [('http://127.0.0.1:8921', TOKEN_A), ('http://192.168.2.45:8921', TOKEN_A)],
        )
        self.assertEqual(
            parse_endpoint_specs({
                'PROCESSING_GPU_URLS': 'http://127.0.0.1:8921,http://192.168.2.45:8921',
                'PROCESSING_GPU_TOKENS': f'{TOKEN_A}, {TOKEN_B}',
            }),
            [('http://127.0.0.1:8921', TOKEN_A), ('http://192.168.2.45:8921', TOKEN_B)],
        )
        with self.assertRaises(ValueError) as exc:
            parse_endpoint_specs({
                'PROCESSING_GPU_URLS': 'http://127.0.0.1:8921,http://192.168.2.45:8921',
                'PROCESSING_GPU_TOKENS': f'{TOKEN_A},{TOKEN_B},extra-secret-token',
            })
        self.assertNotIn(TOKEN_A, str(exc.exception))
        self.assertNotIn(TOKEN_B, str(exc.exception))
        self.assertNotIn('extra-secret-token', str(exc.exception))


class MultiEndpointPoolHttpTests(unittest.TestCase):
    def setUp(self):
        self.model_a = FakeModel('CUDAExecutionProvider')
        self.model_b = FakeModel('CoreMLExecutionProvider')
        self.broker_a = Broker(self.model_a, FakeResources())
        self.broker_b = Broker(self.model_b, FakeResources())
        self.server_a = Server(('127.0.0.1', 0), self.broker_a, TOKEN_A)
        self.server_b = Server(('127.0.0.1', 0), self.broker_b, TOKEN_B)
        self.thread_a = threading.Thread(target=self.server_a.serve_forever, kwargs={'poll_interval': 0.01}, daemon=True)
        self.thread_b = threading.Thread(target=self.server_b.serve_forever, kwargs={'poll_interval': 0.01}, daemon=True)
        self.thread_a.start()
        self.thread_b.start()
        self.url_a = f'http://127.0.0.1:{self.server_a.server_address[1]}'
        self.url_b = f'http://127.0.0.1:{self.server_b.server_address[1]}'

    def tearDown(self):
        for srv in (self.server_a, self.server_b):
            srv.shutdown()
            srv.server_close()
        for brk in (self.broker_a, self.broker_b):
            brk.close()
        self.thread_a.join(1)
        self.thread_b.join(1)

    def test_single_url_remains_backward_compatible_client(self):
        with patch.dict(os.environ, {'PROCESSING_GPU_URL': self.url_a, 'PROCESSING_GPU_TOKEN': TOKEN_A}, clear=False):
            os.environ.pop('PROCESSING_GPU_URLS', None)
            os.environ.pop('PROCESSING_GPU_TOKENS', None)
            single = processing_gpu.client()
            self.assertIsInstance(single, Client)
            res = single.detect(make_detect_request())
            self.assertEqual(res.service_instance, self.broker_a.instance)

    def test_round_robin_distribution_across_two_endpoints(self):
        with patch.dict(os.environ, {
            'PROCESSING_FACE_BACKEND': 'gpu-detection',
            'PROCESSING_GPU_URLS': f'{self.url_a},{self.url_b}',
            'PROCESSING_GPU_TOKENS': f'{TOKEN_A},{TOKEN_B}',
        }):
            pool = processing_gpu.client()
            self.assertIsInstance(pool, EndpointPool)
            seen_instances = []
            for _ in range(4):
                seen_instances.append(pool.detect(make_detect_request()).service_instance)
            self.assertEqual(self.model_a.calls, 2)
            self.assertEqual(self.model_b.calls, 2)
            self.assertEqual(set(seen_instances), {self.broker_a.instance, self.broker_b.instance})

            status = inference_status()
            self.assertTrue(status['available'])
            self.assertEqual(status['health']['healthy_count'], 2)
            self.assertEqual(status['health']['total_count'], 2)

    def test_failover_when_endpoint_not_accepting_or_unreachable(self):
        pool = EndpointPool([Client(self.url_a, TOKEN_A), Client(self.url_b, TOKEN_B)], start_index=0)
        # Drain server A -> /health/ready returns 503 with accepting=false
        self.broker_a.begin_drain()
        for _ in range(3):
            res = pool.detect(make_detect_request())
            self.assertEqual(res.service_instance, self.broker_b.instance)
        self.assertEqual(self.model_a.calls, 0)
        self.assertEqual(self.model_b.calls, 3)

        # Now shut down server A completely -> connection error failover to B
        self.server_a.shutdown()
        self.server_a.server_close()
        res = pool.detect(make_detect_request())
        self.assertEqual(res.service_instance, self.broker_b.instance)
        self.assertEqual(self.model_b.calls, 4)

        status = pool.ready()
        self.assertTrue(status['accepting'])
        self.assertEqual(status['healthy_count'], 1)

    def test_auth_error_is_not_masked_by_failover(self):
        pool = EndpointPool([Client(self.url_a, 'bad-' + TOKEN_A), Client(self.url_b, TOKEN_B)], start_index=0)
        with self.assertRaises(ProtocolError) as exc:
            pool.detect(make_detect_request())
        self.assertEqual(exc.exception.status, 401)
        self.assertEqual(self.model_b.calls, 0)

    def test_detector_records_coreml_and_cuda_provider_provenance(self):
        class Image:
            shape = (8, 8, 3)

        task = {
            'vid': 'vid-1', 'batch_id': 'batch-1', 'run_id': 'run-1',
            'coordinator_generation': 'gen-1', 'lease_expires_at': time.time() + 600,
            'size': 100, 'mtime_ns': '123', '_material': {'version': HASH},
        }
        self.model_b.faces = [{
            'bbox': [1.0, 1.0, 5.0, 5.0],
            'score': 0.95,
            'keypoints': [[2.0, 2.0]] * 5,
            'embedding': [0.1] * 512,
        }]
        pool = EndpointPool([Client(self.url_b, TOKEN_B)], start_index=0)
        det = Detector(task, transport=pool)
        with patch.dict(os.environ, {'PROCESSING_GPU_MODEL_SHA256': HASH}):
            faces = det.detect(Image(), png(), 0, 1.0)
        self.assertEqual(len(faces), 1)
        self.assertEqual(det.execution['detection_provider'], 'CoreMLExecutionProvider')
        self.assertEqual(det.execution['recognition_provider'], 'CoreMLExecutionProvider')

        self.model_b.faces = [{
            'bbox': [1.0, 1.0, 5.0, 5.0],
            'score': 0.95,
            'keypoints': [[2.0, 2.0]] * 5,
        }]
        with patch.dict(os.environ, {'PROCESSING_GPU_MODEL_SHA256': HASH}):
            det.detect(Image(), png(), 0, 1.0)
        self.assertEqual(det.execution['detection_provider'], 'CoreMLExecutionProvider')
        self.assertEqual(det.execution['recognition_provider'], 'CPUExecutionProvider')


class LaunchAgentTemplateTests(unittest.TestCase):
    def test_macos_launchagent_plist_structure_and_isolation(self):
        plist_path = pathlib.Path(__file__).resolve().parents[1] / 'services/gpu_inference/deploy/com.openfans.face-inference.plist'
        data = plistlib.loads(plist_path.read_bytes())
        self.assertEqual(data['Label'], 'com.openfans.face-inference')
        self.assertTrue(data['RunAtLoad'])
        self.assertEqual(data['KeepAlive'], {'SuccessfulExit': False})
        self.assertEqual(data['ThrottleInterval'], 10)
        self.assertEqual(data['Umask'], 63)
        args = data['ProgramArguments']
        self.assertEqual(args[args.index('--host') + 1], '192.168.2.45')
        self.assertEqual(args[args.index('--port') + 1], '8921')
        self.assertEqual(args[args.index('--provider') + 1], 'coreml')
        self.assertIn('--enable-ocr', args)
        self.assertIn('/Users/momoko/.openfans/models/5838f7fe053675b1c7a08b633df49e7af5495cee0493c7dcf6697200b85b5b91/det_10g.onnx', args)
        self.assertEqual(args[args.index('--token-file') + 1], '/Users/momoko/.openfans/inference-token')
        raw_text = plist_path.read_text()
        self.assertNotIn('/mnt/media', raw_text)
        self.assertNotIn('/data/base', raw_text)
        self.assertNotIn('.sqlite', raw_text)


if __name__ == '__main__':
    unittest.main()
