"""Stateless image-only OCR runtime and bounded single-lane broker."""
from __future__ import annotations

import io
import math
import os
import threading
import uuid

from .protocol import (
    Clock, OCR_MAX_ITEMS, OCR_MAX_PIXELS, OCR_MAX_TEXT_CHARS,
    OcrRequest, OcrResult, ProtocolError, SCHEMA,
)


class PaddleOcrModel:
    """Stateless PaddleOCR PP-OCRv5 mobile inference on decoded RGB/BGR images."""

    def __init__(self, *, device: str = 'cpu', cpu_threads: int = 4):
        os.environ.setdefault('PADDLE_PDX_DISABLE_MODEL_SOURCE_CHECK', 'True')
        from paddleocr import PaddleOCR

        self.ocr = PaddleOCR(
            text_detection_model_name='PP-OCRv5_mobile_det',
            text_recognition_model_name='PP-OCRv5_mobile_rec',
            use_doc_orientation_classify=False,
            use_doc_unwarping=False,
            use_textline_orientation=False,
            device=device,
            enable_mkldnn=False,
            cpu_threads=max(1, int(cpu_threads)),
        )
        self.execution = {'stage': 'ocr', 'engine': 'paddleocr', 'device': str(device)}

    def infer(self, request: OcrRequest) -> list[dict]:
        import numpy as np
        from PIL import Image, UnidentifiedImageError

        try:
            with Image.open(io.BytesIO(request.image)) as source:
                if source.format not in ('PNG', 'JPEG') or getattr(source, 'n_frames', 1) != 1:
                    raise ProtocolError('unsupported_image')
                if source.size != (request.width, request.height) or source.width * source.height > OCR_MAX_PIXELS:
                    raise ProtocolError('image_dimensions_mismatch')
                source.verify()
            with Image.open(io.BytesIO(request.image)) as opened:
                rgb = opened.convert('RGB')
        except ProtocolError:
            raise
        except (UnidentifiedImageError, OSError, ValueError, SyntaxError, Image.DecompressionBombError) as exc:
            raise ProtocolError('invalid_image') from exc
        if rgb.size != (request.width, request.height):
            raise ProtocolError('invalid_image')

        bgr = np.asarray(rgb)[:, :, ::-1].copy()
        items: list[dict] = []
        for result in self.ocr.predict(bgr):
            data = result.json['res']
            for text, score, box in zip(data['rec_texts'], data['rec_scores'], data['rec_boxes']):
                if len(items) >= OCR_MAX_ITEMS:
                    break
                conf = float(score)
                if not math.isfinite(conf):
                    raise ProtocolError('invalid_model_output', 503)
                conf = min(1.0, max(0.0, conf))
                coords = [int(round(float(v))) for v in box]
                if len(coords) != 4:
                    raise ProtocolError('invalid_model_output', 503)
                items.append({
                    'text': str(text)[:OCR_MAX_TEXT_CHARS],
                    'confidence': conf,
                    'box': coords,
                })
        return items


class OcrBroker:
    """Bounded single-lane execution broker for stateless POST /v1/ocr requests."""

    def __init__(self, model, resources, *, waiting: int = 2, clock=None, instance: str | None = None):
        if not 0 <= waiting <= 3:
            raise ValueError('unverified OCR queue bound')
        self.model = model
        self.resources = resources
        self.clock = clock or Clock()
        self.instance = instance or str(uuid.uuid4())
        self.capacity = waiting + 1
        self.lock = threading.RLock()
        self.changed = threading.Condition(self.lock)
        self.inflight = 0
        self.running = 0
        self.draining = False
        self.closed = False
        self.fault = None
        self.release = {'managed': False}

    def health(self) -> dict:
        resource = self.resources.sample()
        with self.lock:
            ready = not self.closed and self.fault is None and self.model is not None
            resource_ready = resource.get('available') is True and resource.get('busy') is False
            return {
                'enabled': True,
                'model_ready': ready,
                'resource_ready': resource_ready,
                'resources': resource,
                'running': self.running,
                'queued': self.inflight - self.running,
                'capacity': self.capacity,
                'concurrency': 1,
                'draining': self.draining,
                'drained': self.draining and self.inflight == 0,
                'busy': not resource_ready or self.inflight >= self.capacity,
                'accepting': ready and not self.draining and self.inflight < self.capacity,
                'execution': self.model.execution if self.model else None,
                'fault': self.fault,
            }

    def begin_drain(self) -> dict:
        with self.lock:
            self.draining = True
            return {
                'draining': True,
                'drained': self.inflight == 0,
                'running': self.running,
                'queued': self.inflight - self.running,
            }

    def run(self, request: OcrRequest) -> dict:
        submitted = self.clock.monotonic()
        with self.changed:
            if self.draining:
                raise ProtocolError('service_draining', 503, True)
            if self.closed or self.model is None or self.fault:
                raise ProtocolError('model_not_ready', 503, True)
            remaining = (request.deadline_ms - self.clock.now_ms()) / 1000
            if remaining <= 0:
                raise ProtocolError('expired_or_invalid_deadline', 408)
            if self.inflight >= self.capacity:
                raise ProtocolError('queue_full', 429, True, retry_after=2)
            expires = submitted + remaining
            self.inflight += 1
            acquired_run = False
            try:
                while self.running and not self.closed and not self.fault:
                    wait_left = min(expires - self.clock.monotonic(), (request.deadline_ms - self.clock.now_ms()) / 1000)
                    if wait_left <= 0:
                        raise ProtocolError('deadline_exceeded', 504, True)
                    self.changed.wait(timeout=wait_left)
                if self.closed:
                    raise ProtocolError('cancelled', 409)
                if self.fault:
                    raise ProtocolError('model_not_ready', 503, True)
                remaining_now = min(expires - self.clock.monotonic(), (request.deadline_ms - self.clock.now_ms()) / 1000)
                if remaining_now <= 0:
                    raise ProtocolError('deadline_exceeded', 504, True)
                self.running = 1
                acquired_run = True
            except BaseException:
                if not acquired_run:
                    self.inflight -= 1
                    self.changed.notify_all()
                raise

        try:
            resource = self.resources.sample(timeout=min(3, remaining_now))
            if resource.get('available') is not True or resource.get('busy') is True:
                raise ProtocolError('resource_busy', 503, True, retry_after=2)
            started = self.clock.monotonic()
            items = self.model.infer(request)
            elapsed = (self.clock.monotonic() - started) * 1000
            if self.clock.monotonic() >= expires or self.clock.now_ms() >= request.deadline_ms:
                raise ProtocolError('deadline_exceeded', 504, True)
            response = {
                'schema_version': SCHEMA,
                'stage': 'ocr',
                'request_id': request.request_id,
                'request_hash': request.request_hash,
                'service_instance': self.instance,
                'execution': self.model.execution,
                'items': items,
                'timing': {
                    'queue_ms': (started - submitted) * 1000,
                    'inference_ms': elapsed,
                    'total_ms': (self.clock.monotonic() - submitted) * 1000,
                },
            }
            OcrResult.parse(response, request)
            return response
        except ProtocolError:
            raise
        except Exception:
            with self.lock:
                self.fault = 'inference_failed'
            raise ProtocolError('inference_failed', 503, True) from None
        finally:
            with self.changed:
                self.running = 0
                self.inflight -= 1
                self.changed.notify_all()

    def close(self):
        with self.changed:
            self.closed = True
            self.changed.notify_all()
