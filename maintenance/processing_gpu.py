"""Remote face detection & recognition pool (CUDA/CoreML); identity references stay on VM."""
import hashlib
import os
from pathlib import Path
import sys
import threading
import uuid

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
from services.gpu_inference.client import Client
from services.gpu_inference.protocol import Binding, Fingerprint, ProtocolError, Request, now_ms

DETECTOR_SHA = '5838f7fe053675b1c7a08b633df49e7af5495cee0493c7dcf6697200b85b5b91'
PREPROCESS = 'scrfd-640-bgr8-det0.5-nms0.4-v1'
_POOL_LOCK = threading.Lock()
_POOL_CURSOR = 0


def backend():
    value = os.environ.get('PROCESSING_FACE_BACKEND', 'cpu')
    if value not in ('cpu', 'gpu-detection'):
        raise ValueError('PROCESSING_FACE_BACKEND 必须为 cpu 或 gpu-detection')
    return value


def parse_endpoint_specs(env=None) -> list[tuple[str, str]]:
    source = os.environ if env is None else env
    raw_urls = source.get('PROCESSING_GPU_URLS', '')
    urls = [item.strip().rstrip('/') for item in raw_urls.split(',') if item.strip()]
    if not urls:
        single_url = source.get('PROCESSING_GPU_URL', '').strip().rstrip('/')
        urls = [single_url] if single_url else []
    if not urls:
        return [('', source.get('PROCESSING_GPU_TOKEN', '').strip())]
    raw_tokens = source.get('PROCESSING_GPU_TOKENS', '')
    if raw_tokens.strip():
        tokens = [item.strip() for item in raw_tokens.split(',') if item.strip()]
        if len(tokens) == 1:
            tokens = tokens * len(urls)
        elif len(tokens) != len(urls):
            raise ValueError('PROCESSING_GPU_TOKENS 数量必须为 1 或与 PROCESSING_GPU_URLS 一致')
    else:
        tokens = [source.get('PROCESSING_GPU_TOKEN', '').strip()] * len(urls)
    return list(zip(urls, tokens))


class EndpointPool:
    """Round-robin multi-endpoint inference pool with /health/ready probing and failover."""

    _FAILOVER_STATUSES = frozenset({429, 502, 503, 504})
    _FAILOVER_CODES = frozenset({
        'transport_unavailable', 'remote_unavailable', 'service_draining',
        'model_not_ready', 'queue_full', 'resource_busy',
        'resource_wait_exhausted', 'inference_failed', 'deadline_exceeded',
        'endpoint_not_accepting',
    })

    def __init__(self, clients, *, start_index: int = 0, probe_ready: bool = True):
        client_list = list(clients)
        if not client_list:
            raise ValueError('至少需要一个推理服务端点')
        self.clients = client_list
        self.probe_ready = probe_ready
        self._lock = threading.Lock()
        self._cursor = start_index % len(client_list)

    def _next_order(self):
        with self._lock:
            start = self._cursor % len(self.clients)
            self._cursor += 1
        return self.clients[start:] + self.clients[:start]

    def _should_failover(self, exc: ProtocolError) -> bool:
        if exc.status in (401, 403):
            return False
        return exc.status in self._FAILOVER_STATUSES or exc.code in self._FAILOVER_CODES

    def detect(self, request: Request, *, cancelled=None):
        last_error = None
        for endpoint in self._next_order():
            if cancelled is not None and cancelled.is_set():
                raise ProtocolError('cancelled', 409)
            if self.probe_ready:
                try:
                    health = endpoint.ready()
                except ProtocolError as exc:
                    if self._should_failover(exc):
                        last_error = exc
                        continue
                    raise
                if health.get('model_ready') is not True or health.get('accepting') is not True:
                    last_error = ProtocolError('endpoint_not_accepting', 503, True)
                    continue
            try:
                return endpoint.detect(request, cancelled=cancelled)
            except ProtocolError as exc:
                if self._should_failover(exc):
                    last_error = exc
                    continue
                raise
        raise last_error or ProtocolError('endpoint_not_accepting', 503, True)

    def ready(self) -> dict:
        endpoints = []
        healthy_health = None
        accepting_any = False
        ready_any = False
        healthy_count = 0
        for endpoint in self.clients:
            entry = {'url': endpoint.base_url}
            try:
                health = endpoint.ready()
                is_ready = health.get('model_ready') is True
                is_accepting = health.get('accepting') is True
                entry.update(model_ready=is_ready, accepting=is_accepting, health=health)
                ready_any = ready_any or is_ready
                accepting_any = accepting_any or (is_ready and is_accepting)
                if is_ready and is_accepting:
                    healthy_count += 1
                    if healthy_health is None:
                        healthy_health = health
            except Exception as exc:
                entry.update(model_ready=False, accepting=False, error=str(exc)[:200])
            endpoints.append(entry)
        summary = {
            'model_ready': ready_any,
            'accepting': accepting_any,
            'healthy_count': healthy_count,
            'total_count': len(self.clients),
            'endpoints': endpoints,
        }
        if healthy_health is not None:
            summary['service_instance'] = healthy_health.get('service_instance')
            summary['execution'] = healthy_health.get('execution')
        return summary


def client(*, on_wait=None):
    global _POOL_CURSOR
    specs = parse_endpoint_specs()
    allow_private = os.environ.get('PROCESSING_GPU_PRIVATE_HTTP') == '1'
    clients = [
        Client(url, tok, timeout=60, allow_private_http=allow_private, on_wait=on_wait)
        for url, tok in specs
    ]
    if len(clients) == 1:
        return clients[0]
    with _POOL_LOCK:
        start_index = _POOL_CURSOR % len(clients)
        _POOL_CURSOR += 1
    return EndpointPool(clients, start_index=start_index)


def inference_status():
    selected = backend()
    if selected == 'cpu':
        return {'backend': 'cpu', 'available': None, 'model_ready': None, 'name': '本机 CPU', 'fallback': False}
    urls = [u for u, _ in parse_endpoint_specs() if u]
    label = '多节点远程 GPU 检测与识别' if len(urls) > 1 else 'WSL RTX 4070 Ti GPU 检测与识别'
    state = {'backend': selected, 'available': False, 'name': label, 'fallback': False}
    try:
        ready = client().ready()
        state.update(available=ready.get('model_ready') is True and ready.get('accepting') is True,
                     health=ready, error=None if ready.get('accepting') is True else 'GPU 暂不可接单，等待资源恢复')
    except Exception as error:
        state['error'] = str(error)[:250]
    return state


def binding(task):
    opaque = hashlib.sha256(task['vid'].encode()).hexdigest()
    return Binding(task_id=opaque, video_id=opaque,
        batch_id=hashlib.sha256(task['batch_id'].encode()).hexdigest(), attempt_id=task['run_id'],
        lease_id=task['run_id'], coordinator_generation=task['coordinator_generation'],
        lease_expires_at_ms=int(task['lease_expires_at'] * 1000),
        fingerprint=Fingerprint(task['size'], task['mtime_ns']),
        material_version=task['_material']['version'], pipeline_version='vm-face-det640-cpu-rec-v1')


class Detector:
    def __init__(self, task, transport=None, progress=None):
        self.task, self.binding = task, binding(task)
        self.progress = progress
        self.client = transport or client(on_wait=self._waiting)
        # Claim lease is 660 seconds; reserve its final minute for fenced publication.
        # The parent additionally supplies the actual 600-second subprocess deadline.
        self.stage_deadline_ms = min(int(task.get('_stage_deadline_ms', self.binding.lease_expires_at_ms - 60_000)),
                                     self.binding.lease_expires_at_ms - 60_000)
        self.execution = None
        self.timings = []

    def _waiting(self, reason, retry, delay):
        if self.progress:
            labels = {'queue_full': 'GPU 队列已满', 'resource_busy': 'GPU 资源繁忙',
                      'request_in_progress': 'GPU 请求处理中', 'transport_unavailable': '核对 GPU 请求结果'}
            self.progress.update(stage=f'{labels[reason]}，等待重试 {retry}')

    def detect(self, image, encoded, index, timestamp):
        if self.progress:
            self.progress.update(stage='等待 GPU 检测（含资源排队）')
        request = Request(str(uuid.uuid4()), self.binding,
            os.environ.get('PROCESSING_GPU_MODEL_SHA256', DETECTOR_SHA),
            os.environ.get('PROCESSING_GPU_PREPROCESS_VERSION', PREPROCESS),
            min(now_ms() + 60_000, self.stage_deadline_ms, self.binding.lease_expires_at_ms), index, round(timestamp * 1000),
            hashlib.sha256(encoded).hexdigest(), image.shape[1], image.shape[0], encoded)
        result = self.client.detect(request)
        result.require_current(self.binding)
        providers = result.execution.get('providers', [])
        det_provider = 'CoreMLExecutionProvider' if 'CoreMLExecutionProvider' in providers else 'CUDAExecutionProvider'
        has_gpu_emb = any('embedding' in f for f in result.faces)
        has_high_score_without_emb = any(f.get('score', 0) >= 0.7 and 'embedding' not in f for f in result.faces)
        rec_provider = det_provider if (has_gpu_emb or not has_high_score_without_emb) else 'CPUExecutionProvider'
        self.execution = {**result.execution, 'backend': 'gpu-detection', 'detection_provider': det_provider,
                          'recognition_provider': rec_provider, 'service_instance': result.service_instance}
        self.timings.append({**result.timing, 'bytes': len(encoded)})
        return result.faces
