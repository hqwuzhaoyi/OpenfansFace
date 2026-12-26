"""Backfill review-only static overlays without starting OCR or face analysis."""
import argparse
import hashlib
import json
import os
from pathlib import Path
import sqlite3
import tempfile
import uuid

if __package__:
    from .processing_publication import native
    from .watermark_worker import extract_frames, sample_times, save_static_overlay, validate_source, video_duration
else:
    from processing_publication import native
    from watermark_worker import extract_frames, sample_times, save_static_overlay, validate_source, video_duration


def targets(base, vid, include_manual, limit):
    db = (base / 'processing/processing.db').resolve(strict=True)
    con = sqlite3.connect(db.as_uri() + '?mode=ro', uri=True)
    con.row_factory = sqlite3.Row
    try:
        return [dict(row) for row in con.execute("""
            SELECT vid,path,size,mtime_ns FROM tasks
            WHERE stage='review' AND json_extract(data,'$.kind')='none'
              AND json_extract(data,'$.watermark.status')='done'
              AND json_extract(data,'$.watermark.static_overlay') IS NULL
              AND (manual=0 OR ?) AND (? IS NULL OR vid=?)
            ORDER BY deferred DESC, manual, vid LIMIT ?
        """, (include_manual, vid, vid, limit))]
    finally:
        con.close()


def backfill(item, base, root, include_manual=False, dry_run=False):
    file = validate_source(item, root)
    if dry_run:
        return 'dry_run'
    vid = item['vid']
    attempt = str(uuid.uuid4())
    prefix = hashlib.sha256((vid + attempt).encode()).hexdigest()
    attempts = base.resolve() / 'processing/attempts'
    if attempts.resolve() != attempts:
        raise ValueError('invalid attempts directory')
    directory = attempts / attempt / 'watermarks/evidence'
    name = prefix + '-01.jpg'
    with tempfile.TemporaryDirectory(prefix='overlay-') as temp:
        frames = ((t, image.convert('L')) for _, t, image in extract_frames(file, sample_times(video_duration(file)), temp))
        jpeg = Path(temp) / name
        overlay = save_static_overlay(frames, jpeg)
        if not overlay:
            return 'insufficient_frames'
        validate_source(item, root)
        directory.mkdir(parents=True, exist_ok=False)
        with (directory / name).open('xb') as output:
            output.write(jpeg.read_bytes())
    # An interrupted HTTP response may have committed. Never unlink an uncertain attempt.
    result = native('processing-static-overlay', {
        'vid': vid, 'attempt_id': attempt, 'static_overlay': overlay,
        'include_manual': include_manual,
        'source': {k: item[k] for k in ('path', 'size', 'mtime_ns')},
    })
    if result.get('ok') is not True or result.get('attempt_id') != attempt:
        raise RuntimeError('invalid publication receipt')
    return 'generated'


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--dry-run', action='store_true')
    parser.add_argument('--vid')
    parser.add_argument('--limit', type=int, default=1)
    parser.add_argument('--include-manual', action='store_true')
    args = parser.parse_args(argv)
    if args.limit < 1:
        parser.error('--limit must be positive')
    base = Path(os.environ.get('FACES_BASE', '/data/base'))
    root = Path(os.environ.get('MEDIA2_ROOT', '/mnt/media2'))
    if not args.dry_run and not os.environ.get('FILE_OPERATIONS_RUST_URL'):
        parser.error('FILE_OPERATIONS_RUST_URL is required')
    rows = targets(base, args.vid, args.include_manual, args.limit)
    if not rows:
        print(json.dumps(dict(vid=args.vid, status='skipped', reason='no eligible task')))
    for item in rows:
        try:
            status = backfill(item, base, root, args.include_manual, args.dry_run)
            print(json.dumps(dict(vid=item['vid'], status=status)), flush=True)
        except Exception as exc:
            print(json.dumps(dict(vid=item['vid'], status='error', error=str(exc))), flush=True)
            return 1
    return 0


if __name__ == '__main__':
    raise SystemExit(main())
