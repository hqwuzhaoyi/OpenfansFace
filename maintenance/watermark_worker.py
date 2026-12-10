"""Read-only video OCR worker. Shares FACES_BASE and MEDIA2_ROOT with the web app."""
import argparse
import datetime as dt
import fcntl
import hashlib
import json
import math
import os
from pathlib import Path
import re
import subprocess
import tempfile
import threading
import time
import unicodedata

PIPELINE = 'paddleocr-3.3.2-ppocrv5-mobile-watermark-v3'
DOMAIN_HANDLE_SUFFIXES = ('.com', '.net', '.org', '.cn', '.jp', '.club', '.vip', '.tv', '.io')


def now():
    return dt.datetime.now(dt.timezone.utc).isoformat()


def read_json(path, fallback):
    try:
        return json.loads(path.read_text())
    except FileNotFoundError:
        return fallback


def native_results_owned():
    return True  # Production ownership is permanent; env toggles cannot revive old publication.


def publish(path, data):
    if path.name == 'results.json' and path.parent.name == 'watermarks' and native_results_owned():
        raise RuntimeError('共享水印结果由原生协调器管理；请使用自动处理队列')
    path.parent.mkdir(parents=True, exist_ok=True)
    fd, tmp = tempfile.mkstemp(prefix='.' + path.name, dir=path.parent)
    try:
        with os.fdopen(fd, 'w') as out:
            json.dump(data, out, ensure_ascii=False, allow_nan=False)
            out.flush()
            os.fsync(out.fileno())
        os.chmod(tmp, 0o644)
        os.replace(tmp, path)
    finally:
        if os.path.exists(tmp):
            os.unlink(tmp)


def fingerprint(file):
    stat = file.stat()
    return dict(path=str(file), size=stat.st_size, mtime_ns=str(stat.st_mtime_ns))


def same_file(record, source):
    return all(record.get(k) == source.get(k) for k in ('path', 'size', 'mtime_ns'))


def validate_source(item, root):
    file = Path(item['path'])
    resolved = file.resolve(strict=True)
    if not resolved.is_relative_to(root.resolve()) or resolved.is_relative_to((root / 'pikpak/creators').resolve()):
        raise ValueError('视频已归档或不在媒体目录中')
    if not file.is_file() or not same_file(item, fingerprint(file)) or not item['size']:
        raise ValueError('视频文件已变化，请刷新列表后重试')
    return file


def sample_times(duration, count=8):
    if not math.isfinite(duration) or duration <= 0:
        raise ValueError('无法取得有效视频时长')
    end = max(0, duration - min(.1, duration / 10))
    return sorted(set(round(min(end, duration * (.02 + .94 * i / (count - 1))), 3) for i in range(count)))


def text_identity(text):
    """Preserve punctuation and unknown-platform case; never fuzzy-merge accounts."""
    text = unicodedata.normalize('NFKC', text).strip()
    text = re.sub(r'\s+', ' ', text)
    if len(text) < 3 or len(text) > 100 or not re.search(r'[\w\u4e00-\u9fff]', text):
        return None
    if re.fullmatch(r'[\d\s:./%-]+', text):
        return None
    platform, token, kind = 'unknown', text, 'text'
    # Platform URLs and TG-prefixed handles are common in real video watermarks.
    # Recognizing an account never establishes that it is the person in the video.
    link = re.search(r'(?<![\w.])(onlyfans\.com|fansly\.com|twitter\.com|x\.com|t\.me|patreon\.com|instagram\.com|myfans\.jp|candfans\.jp)/([A-Za-z0-9_][A-Za-z0-9_.-]{2,63})(?![\w.-])', text, re.I)
    telegram = re.search(r'(?<!\w)(?:TG|Telegram|电报)\s*[:：]?\s*@([A-Za-z0-9_]{3,64})', text, re.I)
    prefixed = re.search(r'(?<!\w)(OnlyFans|Fansly|Twitter|X|Instagram|IG|推特|推)\s*[:：=]?\s*@\s*([A-Za-z0-9_][A-Za-z0-9_.-]{2,63})', text, re.I)
    match = re.search(r'(抖音号|快手号|小红书号|小红书ID|TikTok)\s*[:：]?\s*@?([\w.-]{3,64})', text, re.I)
    if link:
        platform = {'onlyfans.com': 'OnlyFans', 'fansly.com': 'Fansly', 'twitter.com': 'X', 'x.com': 'X', 't.me': 'Telegram', 'patreon.com': 'Patreon', 'instagram.com': 'Instagram', 'myfans.jp': 'MyFans', 'candfans.jp': 'CandFans'}[link[1].lower()]
        token, kind = link[2], 'account'
    elif telegram:
        platform, token, kind = 'Telegram', telegram[1], 'account'
    elif prefixed:
        platform = {'onlyfans': 'OnlyFans', 'fansly': 'Fansly', 'twitter': 'X', 'x': 'X', '推特': 'X', '推': 'X', 'instagram': 'Instagram', 'ig': 'Instagram'}[prefixed[1].lower()]
        token, kind = prefixed[2], 'account'
    elif match:
        platform = {'抖音号': '抖音', '快手号': '快手', '小红书号': '小红书', '小红书id': '小红书', 'tiktok': 'TikTok'}[match[1].lower()]
        token, kind = match[2], 'account'
    else:
        match = re.fullmatch(r'@\s*([\w.-]{3,64})', text)
        if match:
            token, kind = '@' + match[1], 'account'
        else:
            embedded = re.search(r'(?<![\w.])@\s*([A-Za-z0-9_][A-Za-z0-9_.-]{2,63})(?![\w.-])', text)
            if embedded and not embedded[1].lower().endswith(DOMAIN_HANDLE_SUFFIXES):
                token, kind = '@' + embedded[1], 'account'
    key = hashlib.sha256((platform + '\0' + token).encode()).hexdigest()
    return dict(key=key, text=text, token=token, platform=platform, kind=kind)


def aggregate(observations):
    groups = {}
    for observation in observations:
        identity = text_identity(observation['text'])
        score = float(observation['score'])
        if not identity or not math.isfinite(score) or score < .50:
            continue
        group_key = (identity['platform'], identity['token'].lower())
        entry = groups.setdefault(group_key, dict(identity=identity, seen=set(), times=set(), best=observation))
        entry['seen'].add(observation['frame'])
        entry['times'].add(observation['timestamp'])
        if score > float(entry['best']['score']):
            entry['best'] = observation
            entry['identity'] = identity
    # Multiple crops from one frame are one vote, not independent evidence.
    candidates = []
    for entry in groups.values():
        frames = len(entry['seen'])
        best = entry['best']
        best_score = float(best['score'])
        if frames < 2 or (best_score < .60 and frames < 3):
            continue
        identity = entry['identity']
        timestamps = sorted(entry['times'])
        candidates.append(dict(identity, frames=frames, score=round(best_score, 4),
                               timestamp=best['timestamp'], evidence=best['evidence'], timestamps=timestamps,
                               box=best.get('source_box', []), frame_size=best.get('frame_size', [])))
    return sorted(candidates, key=lambda c: (c['kind'] != 'account', -c['frames'], -c['score']))[:24]


def prepare_paddlex_cache_home(scratch_root=None, candidate_dirs=None):
    """Ensure PaddleX writes temp files to a writable scratch directory and reuses preloaded models."""
    tmp_roots = (
        Path(tempfile.gettempdir()).resolve(strict=False),
        Path('/tmp').resolve(strict=False),
        Path('/private/tmp').resolve(strict=False),
    )
    current = os.environ.get('PADDLE_PDX_CACHE_HOME', '').strip()
    if scratch_root is None and current:
        cur_path = Path(current).resolve(strict=False)
        if any(cur_path == r or cur_path.is_relative_to(r) for r in tmp_roots):
            try:
                temp_dir = cur_path / 'temp'
                temp_dir.mkdir(parents=True, exist_ok=True)
                probe = temp_dir / f'.probe-{os.getpid()}'
                probe.write_text('ok')
                probe.unlink()
                os.environ.setdefault('PADDLE_PDX_DISABLE_MODEL_SOURCE_CHECK', 'True')
                return cur_path
            except OSError:
                pass

    target = Path(scratch_root) if scratch_root is not None else Path(tempfile.gettempdir()) / f'paddlex-cache-{os.getuid()}'
    (target / 'temp').mkdir(parents=True, exist_ok=True)

    if candidate_dirs is None:
        candidate_dirs = []
        if current:
            candidate_dirs.append(Path(current))
        home_env = os.environ.get('HOME', '').strip()
        if home_env:
            candidate_dirs.append(Path(home_env) / '.paddlex')
        candidate_dirs.extend([Path('/home/prajna/.paddlex'), Path('/root/.paddlex')])

    target_models = (target / 'official_models').resolve(strict=False)
    for cand in candidate_dirs:
        try:
            src_models = Path(cand) / 'official_models'
            if src_models.is_dir() and src_models.resolve(strict=False) != target_models:
                link = target / 'official_models'
                if not os.path.lexists(link):
                    try:
                        os.symlink(src_models, link)
                    except FileExistsError:
                        pass
                break
        except OSError:
            continue

    os.environ['PADDLE_PDX_CACHE_HOME'] = str(target)
    os.environ.setdefault('PADDLE_PDX_DISABLE_MODEL_SOURCE_CHECK', 'True')
    return target


class PaddleEngine:
    def __init__(self):
        prepare_paddlex_cache_home()
        from paddleocr import PaddleOCR
        self.ocr = PaddleOCR(
            text_detection_model_name='PP-OCRv5_mobile_det',
            text_recognition_model_name='PP-OCRv5_mobile_rec',
            use_doc_orientation_classify=False, use_doc_unwarping=False,
            use_textline_orientation=False, device='cpu', enable_mkldnn=False,
            cpu_threads=max(1, int(os.environ.get('WATERMARK_CPU_THREADS', '2'))),
        )

    def recognize(self, image):
        import numpy as np
        for result in self.ocr.predict(np.asarray(image)[:, :, ::-1].copy()):
            data = result.json['res']
            for text, score, box in zip(data['rec_texts'], data['rec_scores'], data['rec_boxes']):
                yield dict(text=text, score=float(score), box=[int(v) for v in box])


def scan_video(item, root, directory, engine, job_id, progress=None):
    from PIL import Image, ImageFilter, ImageOps
    file = validate_source(item, root)
    probe = subprocess.run(['ffprobe', '-v', 'error', '-show_entries', 'format=duration', '-of', 'json', str(file)],
                           capture_output=True, text=True, timeout=30, check=True)
    duration = float(json.loads(probe.stdout)['format']['duration'])
    observations, successes, best_scores = [], 0, {}
    fallback_frames = []
    evidence_dir = directory / 'evidence'
    evidence_dir.mkdir(exist_ok=True)
    prefix = hashlib.sha256((item['vid'] + job_id).encode()).hexdigest()

    def scan_crop(original_img, region, index, timestamp, enhance=False):
        if region[2] <= region[0] or region[3] <= region[1]:
            return
        crop = original_img.crop(region)
        is_subregion = region != (0, 0, original_img.width, original_img.height)
        scale = min(2 if is_subregion else 1, 1600 / max(1, max(crop.size)))
        crop = crop.resize((max(1, round(crop.width * scale)), max(1, round(crop.height * scale))))
        if enhance:
            crop = ImageOps.autocontrast(crop, cutoff=0).filter(ImageFilter.SHARPEN)
        for result in engine.recognize(crop):
            identity = text_identity(result['text'])
            if not identity or result['score'] < .50:
                continue
            key = identity['key']
            filename = f'{prefix}-{key}.jpg'
            if result['score'] > best_scores.get(key, 0):
                x1, y1, x2, y2 = result['box']
                box = (max(0, x1 - 18), max(0, y1 - 18), min(crop.width, x2 + 18), min(crop.height, y2 + 18))
                if box[2] <= box[0] or box[3] <= box[1]:
                    continue
                evidence = crop.crop(box)
                evidence.thumbnail((800, 400))
                evidence.save(evidence_dir / filename, quality=90)
                best_scores[key] = result['score']
            x1, y1, x2, y2 = result['box']
            source_box = [round(region[0] + x1 / scale), round(region[1] + y1 / scale),
                          round(region[0] + x2 / scale), round(region[1] + y2 / scale)]
            observations.append(dict(result, frame=index, timestamp=timestamp, evidence=filename,
                                     source_box=source_box, frame_size=[original_img.width, original_img.height]))

    def regions_for(width, height):
        regions = [(0, 0, width, height)]
        # Full-frame detection covers central/moving marks; enlarged corners and centered bands recover small edge text.
        regions += [(x, y, x + width // 2, y + height // 3)
                    for x in (0, width - width // 2) for y in (0, height - height // 3)]
        regions += [
            (width // 4, 0, width - width // 4, height // 3),
            (width // 4, height - height // 3, width - width // 4, height),
        ]
        return regions

    with tempfile.TemporaryDirectory(prefix='face-watermark-') as temp:
        times = sample_times(duration)
        for index, timestamp in enumerate(times):
            if progress:
                progress.update(stage="识别视频帧", done=index, total=len(times), unit="帧")
            frame = Path(temp) / 'frame.png'
            # ffmpeg can exit successfully without producing a frame near EOF.
            # Never count the previous timestamp's image as fresh evidence.
            frame.unlink(missing_ok=True)
            try:
                subprocess.run(['ffmpeg', '-nostdin', '-v', 'error', '-y', '-ss', str(timestamp), '-i', str(file),
                                '-frames:v', '1', '-vf', r'scale=w=min(1920\,iw):h=-2', str(frame)],
                               capture_output=True, timeout=40, check=True)
                with Image.open(frame) as opened:
                    original = opened.convert('RGB')
            except (subprocess.SubprocessError, OSError):
                continue
            successes += 1
            for region in regions_for(original.width, original.height):
                scan_crop(original, region, index, timestamp, enhance=False)
            if (index in (0, 2, 5, 7) or len(fallback_frames) < 2) and len(fallback_frames) < 4:
                fallback_frames.append((index, timestamp, original.copy()))
    if successes >= 2 and not aggregate(observations) and fallback_frames:
        if progress:
            progress.update(stage="对比度增强复查", done=len(times), total=len(times), unit="帧")
        for index, timestamp, original in fallback_frames:
            for region in regions_for(original.width, original.height)[1:]:
                scan_crop(original, region, index, timestamp, enhance=True)
    if progress:
        progress.update(stage="汇总文字线索", done=len(times), total=len(times), unit="帧")
    if successes < 2:
        raise ValueError('有效视频帧不足，无法核对重复水印')
    validate_source(item, root)
    candidates = aggregate(observations)
    retained = {c['evidence'] for c in candidates}
    for evidence in evidence_dir.glob(prefix + '-*.jpg'):
        if evidence.name not in retained:
            evidence.unlink()
    return dict(candidates=candidates, sampled_frames=successes)


def process_job(*args, **kwargs):
    raise RuntimeError('独立水印发布已退役；使用 processing_worker.py 的原生结果发布')


def main():
    raise SystemExit('独立水印写入 worker 已退役；使用 processing_worker.py')


if __name__ == '__main__':
    raise SystemExit(main())
