"""Local synthetic worker benchmark. Build the debug Rust binary first.

Run with PYTHONPATH=maintenance:tests:. python3 tests/benchmark_processing_slots.py
"""
from concurrent.futures import ThreadPoolExecutor
import importlib.util
import json
import math
import os
from pathlib import Path
import shutil
import sqlite3
import statistics
import threading
import time

import psutil
from test_processing_slots import inference_fixture, worker

spec = importlib.util.spec_from_file_location('fixture', Path(__file__).with_name('http-rust-file-operations.py'))
fixture = importlib.util.module_from_spec(spec)
spec.loader.exec_module(fixture)


def prepare(x, capacity, size):
    os.environ.update(FILE_OPERATIONS_RUST_URL=x.url,
                      FILE_OPERATIONS_RUST_TOKEN=x.env['FILE_OPERATIONS_RUST_TOKEN'],
                      PROCESSING_MAX_CONCURRENCY=str(capacity))
    db = x.base / 'processing/processing.db'
    with sqlite3.connect(db) as conn:
        conn.execute('DROP TABLE tasks')
    worker.native('processing-init', {})
    worker.recover(None)
    worker.send_heartbeat()
    worker.native('processing-concurrency', {'concurrency': capacity})
    worker.RESIDENT_POOL.resize(worker.send_heartbeat()['concurrency'])
    folder = x.media / 'pikpak' / 'synthetic'
    folder.mkdir(parents=True)
    items = []
    for i in range(size):
        clip = folder / f'fixture-{i}.mp4'
        clip.write_bytes(f'synthetic video {i}'.encode())
        items.append(dict(vid=clip.stem, path=str(clip), name=clip.name,
                          size=clip.stat().st_size, mtime_ns=str(clip.stat().st_mtime_ns)))
    worker.native('processing-reconcile', {'items': items, 'batch_id': 'marked', 'bootstrapped': True})
    return db


def measure(capacity, size=20):
    with inference_fixture(.12) as records:
        x = fixture.Fixture()
        try:
            db = prepare(x, capacity, size)
            rss = []
            stop = threading.Event()

            def sample():
                process = psutil.Process()
                while not stop.is_set():
                    total = process.memory_info().rss
                    for child in process.children(recursive=True):
                        try:
                            total += child.memory_info().rss
                        except psutil.NoSuchProcess:
                            pass
                    rss.append(total)
                    stop.wait(.02)

            monitor = threading.Thread(target=sample, daemon=True)
            monitor.start()
            begin = time.monotonic()

            def work():
                return worker.process_one(x.base, x.media, capacity=capacity)

            try:
                with ThreadPoolExecutor(capacity) as pool:
                    for _ in range(2 * size // capacity):
                        futures = [pool.submit(work) for _ in range(capacity)]
                        if not all(f.result() for f in futures):
                            break
                elapsed = time.monotonic() - begin
            finally:
                stop.set()
                monitor.join()
            with sqlite3.connect(db) as conn:
                stages = conn.execute('SELECT stage,count(*) FROM tasks GROUP BY stage').fetchall()
                errors = conn.execute('SELECT DISTINCT error FROM tasks WHERE error IS NOT NULL').fetchall()
                assert stages == [('review', size)], (stages, errors)
                runs = conn.execute('SELECT id,vid,stage,started_at,finished_at,status FROM processing_runs').fetchall()
                accepted = {key: json.loads(data) for key, data in conn.execute(
                    'SELECT id,result FROM _face_admin_processing_results')}
                receipts = len(accepted)
                retries = conn.execute("SELECT count(*) FROM processing_runs WHERE status='retry'").fetchone()[0]
                failures = sum(r[5] != 'done' for r in runs)
                assert all(row['accepted'] and row['run_id'] == key for key, row in accepted.items())
                assert not any(row['data'].get('face', {}).get('cache_reused') for row in accepted.values())
            ids = {r['run'] for r in records}
            assert len(records) == len(ids) == receipts == len(runs) == 2 * size
            assert {r[0] for r in runs} == ids == accepted.keys()
            latencies = []
            for vid in {r[1] for r in runs}:
                pair = sorted((r for r in runs if r[1] == vid), key=lambda r: r[3])
                assert [r[2] for r in pair] == ['text', 'face']
                assert all(r[5] == 'done' for r in pair), pair
                latencies.append(pair[-1][4] - pair[0][3])
            assert len(latencies) == size
            assert len({r['pid'] for r in records}) == capacity
            assert all(r['end'] > r['execution'] >= r['start'] for r in records)

            def overlap(key):
                return sum(max(0, min(a['end'], b['end']) - max(a[key], b[key]))
                           for i, a in enumerate(records) for b in records[:i])

            return dict(videos_min=60 * size / elapsed, p95_ms=sorted(latencies)[math.ceil(.95 * size) - 1] * 1000,
                        request_overlap_ms=overlap('start') * 1000,
                        execution_overlap_ms=overlap('execution') * 1000,
                        peak_rss_mib=max(rss) / 2**20, failures=failures, retries=retries,
                        unique=size, receipts=receipts, elapsed=elapsed), records
        finally:
            x.stop()
            if (x.root / '.fileops-fixture').read_text() == 'person file operations':
                shutil.rmtree(x.root)


if __name__ == '__main__':
    samples = {1: [], 2: []}
    for i in range(5):
        for capacity in samples:
            metrics, records = measure(capacity)
            samples[capacity].append(metrics)
            print(json.dumps(dict(round=i + 1, capacity=capacity, metrics=metrics, records=records)), flush=True)
    for capacity, observations in samples.items():
        print(json.dumps(dict(capacity=capacity, summary={
            key: [fn([row[key] for row in observations]) for fn in (min, statistics.median, max)]
            for key in observations[0]})))
