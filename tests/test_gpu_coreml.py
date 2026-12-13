"""Unit tests for macOS CoreML provider selection and darwin memory telemetry."""
import hashlib
import json
import pathlib
import subprocess
import sys
import tempfile
import types
import unittest
from unittest.mock import patch

import numpy  # Preload before patch.dict(sys.modules) snapshots module state.

sys.path.insert(0, str(pathlib.Path(__file__).resolve().parents[1]))
from services.gpu_inference.deploy.control import verify_release_health
from services.gpu_inference.model import Detector, RECOGNIZER_SHA256, ResourcePolicy, parse_darwin_memory
from services.gpu_inference.protocol import Binding, Fingerprint, ProtocolError, Request, Result, canonical, now_ms
from services.gpu_inference.release import create_manifest, health_release, verify_manifest

VM_STAT_HEALTHY = """\
Mach Virtual Memory Statistics: (page size of 16384 bytes)
Pages free:                                   346350.
Pages active:                                1677938.
Pages inactive:                              1758608.
Pages speculative:                            107414.
Pages wired down:                             247571.
"""

VM_STAT_LOW = """\
Mach Virtual Memory Statistics: (page size of 16384 bytes)
Pages free:                                    10000.
Pages active:                                1900000.
Pages inactive:                                 5000.
Pages speculative:                              1000.
Pages wired down:                             150000.
"""


def _fake_ort_modules(
    *,
    available_providers,
    session_providers,
    profile_events,
    rec_session_providers=None,
):
    calls = {'preload': 0, 'prepare_ctx': [], 'rec_prepare_ctx': [], 'disable_fallback': 0}

    class FakeSession:
        def __init__(self, model_file, sess_options=None, providers=None):
            self.model_file = model_file
            self.sess_options = sess_options
            self.requested_providers = providers
            self._is_rec = model_file.endswith('w600k_r50.onnx')
            self._providers = list(
                rec_session_providers if (self._is_rec and rec_session_providers is not None) else session_providers
            )

        def disable_fallback(self):
            calls['disable_fallback'] += 1

        def get_providers(self):
            return list(self._providers)

        def end_profiling(self):
            profile_path = pathlib.Path(self.sess_options.profile_file_prefix + '.json')
            profile_path.write_text(json.dumps(profile_events))
            return str(profile_path)

    class FakeSessionOptions:
        def __init__(self):
            self.intra_op_num_threads = 0
            self.inter_op_num_threads = 0
            self.enable_profiling = False
            self.log_severity_level = 0
            self.profile_file_prefix = ''

    def preload_dlls(directory=''):
        calls['preload'] += 1

    ort = types.ModuleType('onnxruntime')
    ort.__version__ = '1.23.2'
    ort.SessionOptions = FakeSessionOptions
    ort.InferenceSession = FakeSession
    ort.preload_dlls = preload_dlls
    ort.get_available_providers = lambda: list(available_providers)

    class FakeSCRFD:
        def __init__(self, model_file=None, session=None, static_shape_sessions=True):
            self.session = session

        def prepare(self, ctx_id=0, input_size=(640, 640), det_thresh=0.5, nms_thresh=0.4):
            calls['prepare_ctx'].append(ctx_id)

        def detect(self, image):
            return [], None

    class FakeArcFace:
        def __init__(self, model_file=None, session=None):
            self.session = session

        def prepare(self, ctx_id=0):
            calls['rec_prepare_ctx'].append(ctx_id)

        def get(self, image, face):
            return face

    class FakeFace:
        def __init__(self, bbox=None, kps=None, det_score=0.0):
            self.bbox = bbox
            self.kps = kps
            self.det_score = det_score

    insightface = types.ModuleType('insightface')
    model_zoo = types.ModuleType('insightface.model_zoo')
    scrfd_mod = types.ModuleType('insightface.model_zoo.scrfd')
    scrfd_mod.SCRFD = FakeSCRFD
    arcface_mod = types.ModuleType('insightface.model_zoo.arcface_onnx')
    arcface_mod.ArcFaceONNX = FakeArcFace
    app_mod = types.ModuleType('insightface.app')
    common_mod = types.ModuleType('insightface.app.common')
    common_mod.Face = FakeFace

    modules = {
        'onnxruntime': ort,
        'insightface': insightface,
        'insightface.model_zoo': model_zoo,
        'insightface.model_zoo.scrfd': scrfd_mod,
        'insightface.model_zoo.arcface_onnx': arcface_mod,
        'insightface.app': app_mod,
        'insightface.app.common': common_mod,
    }
    return modules, calls


class DarwinTelemetryTests(unittest.TestCase):
    def test_parse_darwin_memory_calculates_expected_mib(self):
        total = 64 * 1024 * 1024 * 1024  # Matches 64 GiB vm_stat fixture
        parsed = parse_darwin_memory(VM_STAT_HEALTHY, total)
        expected_free = (346350 + 1758608 + 107414) * 16384 // (1024 * 1024)
        self.assertEqual(parsed['memory_total_mib'], 65536)
        self.assertEqual(parsed['memory_free_mib'], expected_free)
        self.assertEqual(parsed['memory_used_mib'], 65536 - expected_free)

    def test_resource_policy_darwin_avoids_nvidia_smi_and_detects_low_memory(self):
        calls = []

        def fake_run(cmd, **kwargs):
            calls.append(cmd[0])
            if cmd[0] == 'vm_stat':
                return subprocess.CompletedProcess(cmd, 0, stdout=VM_STAT_HEALTHY)
            if cmd[:3] == ['sysctl', '-n', 'hw.memsize']:
                return subprocess.CompletedProcess(cmd, 0, stdout=str(32 * 1024**3) + '\n')
            raise AssertionError(f'unexpected command: {cmd}')

        with patch('services.gpu_inference.model.sys.platform', 'darwin'), \
             patch('services.gpu_inference.model.subprocess.run', side_effect=fake_run):
            sample = ResourcePolicy(min_free_mib=600).sample()
        self.assertNotIn('nvidia-smi', calls)
        self.assertTrue(sample['available'])
        self.assertFalse(sample['busy'])
        self.assertIsNone(sample['utilization_pct'])
        self.assertIsNone(sample['reason'])
        self.assertEqual(sample['platform'], 'darwin')

        def fake_low(cmd, **kwargs):
            if cmd[0] == 'vm_stat':
                return subprocess.CompletedProcess(cmd, 0, stdout=VM_STAT_LOW)
            return subprocess.CompletedProcess(cmd, 0, stdout=str(8 * 1024**3))

        with patch('services.gpu_inference.model.sys.platform', 'darwin'), \
             patch('services.gpu_inference.model.subprocess.run', side_effect=fake_low):
            low = ResourcePolicy(min_free_mib=600).sample()
        self.assertTrue(low['available'])
        self.assertTrue(low['busy'])
        self.assertEqual(low['reason'], 'memory_low')
        self.assertLess(low['memory_free_mib'], 600)

    def test_resource_policy_darwin_falls_back_to_hw_pagesize_and_handles_errors(self):
        vm_no_header = 'Pages free: 20000.\nPages inactive: 30000.\n'

        def fake_run(cmd, **kwargs):
            if cmd[0] == 'vm_stat':
                return subprocess.CompletedProcess(cmd, 0, stdout=vm_no_header)
            if cmd[:3] == ['sysctl', '-n', 'hw.memsize']:
                return subprocess.CompletedProcess(cmd, 0, stdout=str(16 * 1024**3))
            if cmd[:3] == ['sysctl', '-n', 'hw.pagesize']:
                return subprocess.CompletedProcess(cmd, 0, stdout='16384')
            raise AssertionError(cmd)

        with patch('services.gpu_inference.model.sys.platform', 'darwin'), \
             patch('services.gpu_inference.model.subprocess.run', side_effect=fake_run):
            sample = ResourcePolicy(min_free_mib=600).sample()
        self.assertTrue(sample['available'])
        self.assertEqual(sample['memory_free_mib'], 50000 * 16384 // (1024 * 1024))

        with patch('services.gpu_inference.model.sys.platform', 'darwin'), \
             patch('services.gpu_inference.model.subprocess.run', side_effect=OSError('sysctl failed')):
            failed = ResourcePolicy().sample()
        self.assertEqual(failed, {'available': False, 'busy': True, 'reason': 'telemetry_unavailable'})

    def test_resource_policy_linux_cuda_path_unchanged(self):
        def fake_run(cmd, **kwargs):
            self.assertEqual(cmd[0], 'nvidia-smi')
            return subprocess.CompletedProcess(cmd, 0, stdout='9000, 2990, 12\n')

        with patch('services.gpu_inference.model.sys.platform', 'linux'), \
             patch('services.gpu_inference.model.subprocess.run', side_effect=fake_run):
            sample = ResourcePolicy(min_free_mib=600, max_utilization_pct=85).sample()
        self.assertEqual(sample, {
            'available': True,
            'memory_used_mib': 9000,
            'memory_free_mib': 2990,
            'utilization_pct': 12,
            'busy': False,
            'reason': None,
        })


class CoreMLProviderTests(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory(prefix='coreml-detector-test-')
        self.root = pathlib.Path(self.tmp.name)
        det_bytes = b'fake-det-onnx'
        self.det_sha = hashlib.sha256(det_bytes).hexdigest()
        det_dir = self.root / self.det_sha
        det_dir.mkdir(parents=True)
        self.det_path = det_dir / 'det_10g.onnx'
        self.det_path.write_bytes(det_bytes)

        rec_bytes = b'fake-rec-onnx'
        self.rec_path = self.root / 'w600k_r50.onnx'
        self.rec_path.write_bytes(rec_bytes)
        self.rec_sha = hashlib.sha256(rec_bytes).hexdigest()

    def tearDown(self):
        self.tmp.cleanup()

    def test_coreml_provider_skips_preload_and_records_proof(self):
        events = [
            {'cat': 'Node', 'args': {'provider': 'CoreMLExecutionProvider'}},
            {'cat': 'Node', 'args': {'provider': 'CoreMLExecutionProvider'}},
            {'cat': 'Node', 'args': {'provider': 'CPUExecutionProvider'}},
        ]
        modules, calls = _fake_ort_modules(
            available_providers=['CoreMLExecutionProvider', 'CPUExecutionProvider'],
            session_providers=['CoreMLExecutionProvider', 'CPUExecutionProvider'],
            profile_events=events,
        )
        with patch.dict(sys.modules, modules), \
             patch('services.gpu_inference.model.RECOGNIZER_SHA256', self.rec_sha):
            det = Detector(str(self.det_path), self.det_sha, recognizer_path=str(self.rec_path), provider='coreml')
        self.assertEqual(calls['preload'], 0)
        self.assertEqual(calls['prepare_ctx'], [0])
        self.assertEqual(calls['rec_prepare_ctx'], [0])
        self.assertEqual(calls['disable_fallback'], 2)
        self.assertIsNotNone(det.recognizer)
        self.assertEqual(det.execution['providers'], ['CoreMLExecutionProvider', 'CPUExecutionProvider'])
        self.assertEqual(det.execution['coreml_kernel_events'], 2)
        self.assertEqual(det.execution['cuda_kernel_events'], 0)
        self.assertEqual(det.execution['cpu_kernel_events'], 1)

        # Result.parse accepts CoreML execution proof and rejects CPU-only or spoofed CUDA counters
        image = b'\x89PNG\r\n\x1a\n'
        req = Request(
            str(self.det_sha[:8]),
            Binding('t', 'v', 'b', 'a', 'l', 'g', now_ms() + 60_000, Fingerprint(8, '1', self.det_sha), self.det_sha, 'p'),
            self.det_sha, 'scrfd-640-bgr8-det0.5-nms0.4-v1', now_ms() + 30_000,
            0, 0, hashlib.sha256(image).hexdigest(), 8, 8, image,
        )
        ok_resp = {
            'schema_version': 1, 'context': req.context(), 'request_hash': req.request_hash,
            'service_instance': 'inst-1', 'execution': det.execution, 'faces': [],
            'timing': {'queue_ms': 1.0, 'inference_ms': 2.0, 'total_ms': 3.0},
        }
        parsed = Result.parse(ok_resp, req)
        self.assertIn('CoreMLExecutionProvider', parsed.execution['providers'])

        bad_spoof = {**ok_resp, 'execution': {**det.execution, 'cuda_kernel_events': 1}}
        with self.assertRaisesRegex(ProtocolError, 'invalid_integer|unexpected_execution'):
            Result.parse(bad_spoof, req)

    def test_coreml_fails_closed_without_provider_or_kernel_events(self):
        # 1. CoreML missing from available providers
        modules, _ = _fake_ort_modules(
            available_providers=['CPUExecutionProvider'],
            session_providers=['CPUExecutionProvider'],
            profile_events=[],
        )
        with patch.dict(sys.modules, modules):
            with self.assertRaisesRegex(ProtocolError, 'coreml_unavailable'):
                Detector(str(self.det_path), self.det_sha, provider='coreml')

        # 2. CoreML available, but session dropped it
        modules, _ = _fake_ort_modules(
            available_providers=['CoreMLExecutionProvider', 'CPUExecutionProvider'],
            session_providers=['CPUExecutionProvider'],
            profile_events=[{'cat': 'Node', 'args': {'provider': 'CPUExecutionProvider'}}],
        )
        with patch.dict(sys.modules, modules):
            with self.assertRaisesRegex(ProtocolError, 'coreml_unavailable'):
                Detector(str(self.det_path), self.det_sha, provider='coreml')

        # 3. Session lists CoreML, but profiler recorded 0 CoreML nodes
        modules, _ = _fake_ort_modules(
            available_providers=['CoreMLExecutionProvider', 'CPUExecutionProvider'],
            session_providers=['CoreMLExecutionProvider', 'CPUExecutionProvider'],
            profile_events=[{'cat': 'Node', 'args': {'provider': 'CPUExecutionProvider'}}],
        )
        with patch.dict(sys.modules, modules):
            with self.assertRaisesRegex(ProtocolError, 'coreml_execution_not_proven'):
                Detector(str(self.det_path), self.det_sha, provider='coreml')

        # 4. Unknown provider rejected immediately
        with patch.dict(sys.modules, modules):
            with self.assertRaisesRegex(ValueError, 'unsupported execution provider'):
                Detector(str(self.det_path), self.det_sha, provider='cpu')

    def test_cuda_provider_retains_preload_and_legacy_execution_shape(self):
        events = [
            {'cat': 'Node', 'args': {'provider': 'CUDAExecutionProvider'}},
            {'cat': 'Node', 'args': {'provider': 'CPUExecutionProvider'}},
        ]
        modules, calls = _fake_ort_modules(
            available_providers=['CUDAExecutionProvider', 'CPUExecutionProvider'],
            session_providers=['CUDAExecutionProvider', 'CPUExecutionProvider'],
            profile_events=events,
        )
        with patch.dict(sys.modules, modules):
            det = Detector(str(self.det_path), self.det_sha, provider='cuda')
        self.assertEqual(calls['preload'], 1)
        self.assertEqual(set(det.execution), {
            'stage', 'model_sha256', 'preprocess_version', 'runtime_version',
            'provider_proof', 'providers', 'cuda_kernel_events', 'cpu_kernel_events',
        })
        self.assertEqual(det.execution['cuda_kernel_events'], 1)

    def test_darwin_arm64_manifest_and_control_health_validation(self):
        manifest = create_manifest(
            'mac-release-1', 'a' * 40, self.det_sha,
            platform_tag='darwin-arm64', provider='coreml',
        )
        with tempfile.TemporaryDirectory() as folder:
            mpath = pathlib.Path(folder) / 'release.json'
            mpath.write_bytes(canonical(manifest))
            verified = verify_manifest(mpath)
        self.assertEqual(verified['platform'], 'darwin-arm64')
        self.assertEqual(verified['provider'], 'coreml')

        with self.assertRaisesRegex(ValueError, 'unsupported_platform_provider_pair'):
            create_manifest('bad', 'a' * 40, self.det_sha, platform_tag='darwin-arm64', provider='cuda')

        health = {
            'release': health_release(verified),
            'model_ready': True,
            'execution': {
                'stage': 'detection',
                'model_sha256': self.det_sha,
                'preprocess_version': 'scrfd-640-bgr8-det0.5-nms0.4-v1',
                'runtime_version': '1.23.2',
                'provider_proof': 'startup_profile',
                'providers': ['CoreMLExecutionProvider', 'CPUExecutionProvider'],
                'cuda_kernel_events': 0,
                'coreml_kernel_events': 12,
                'cpu_kernel_events': 2,
            },
        }
        verify_release_health(health, verified)
        spoofed_cuda = {**health, 'execution': {**health['execution'], 'cuda_kernel_events': 1}}
        with self.assertRaisesRegex(RuntimeError, 'remote_model_readiness_mismatch'):
            verify_release_health(spoofed_cuda, verified)

    def test_server_cli_passes_explicit_provider_to_detector(self):
        from services.gpu_inference import server as gpu_server

        token_file = self.root / 'token'
        token_file.write_text('t' * 40)
        token_file.chmod(0o600)

        captured = {}

        class FakeDetector:
            def __init__(self, model_path, model_sha256, size, arena_mib, *, provider='cuda'):
                captured['provider'] = provider
                self.model_sha256 = model_sha256
                self.preprocess_version = 'scrfd-640-bgr8-det0.5-nms0.4-v1'
                self.execution = {
                    'stage': 'detection', 'model_sha256': model_sha256,
                    'preprocess_version': self.preprocess_version, 'runtime_version': '1.23.2',
                    'provider_proof': 'startup_profile',
                    'providers': ['CoreMLExecutionProvider', 'CPUExecutionProvider'],
                    'cuda_kernel_events': 0, 'coreml_kernel_events': 3, 'cpu_kernel_events': 1,
                }

        class FakeServer:
            def __init__(self, addr, broker, auth_token, **kwargs):
                captured['addr'] = addr
                self.broker = broker

            def serve_forever(self, poll_interval=0.2):
                return

            def server_close(self):
                return

        with patch.object(sys, 'argv', [
            'server', '--host', '127.0.0.1', '--port', '0',
            '--model', str(self.det_path), '--model-sha256', self.det_sha,
            '--token-file', str(token_file), '--provider', 'coreml',
        ]), \
             patch.object(gpu_server, 'ResourcePolicy') as policy_cls, \
             patch.object(gpu_server, 'Detector', FakeDetector), \
             patch.object(gpu_server, 'Server', FakeServer), \
             patch.object(gpu_server.signal, 'signal'):
            policy_cls.return_value.sample.return_value = {'available': True, 'busy': False, 'memory_free_mib': 8192}
            gpu_server.main()

        self.assertEqual(captured['provider'], 'coreml')


if __name__ == '__main__':
    unittest.main()
