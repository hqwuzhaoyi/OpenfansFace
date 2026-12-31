"""Read-only video OCR worker. Shares FACES_BASE and MEDIA2_ROOT with the web app."""
import argparse
import datetime as dt
import fcntl
import hashlib
import io
import json
import math
import os
from pathlib import Path
import re
import subprocess
import sys
import tempfile
import threading
import time
import unicodedata
import uuid

PIPELINE = 'paddleocr-3.3.2-ppocrv5-mobile-watermark-v5'
DOMAIN_HANDLE_SUFFIXES = ('.com', '.net', '.org', '.cn', '.jp', '.club', '.vip', '.tv', '.io', '.me', '.cc')
NO_AT_HANDLE_STOPWORDS = frozenset({
    'twitter', 'onlyfans', 'fansly', 'instagram', 'telegram',
    'com', 'net', 'org', 'the', 'and', 'for', 'vip', 'sex', 'xxx', 'live', 'video',
})
URL_IDENTITY_RULES = (
    (re.compile(r'(?<![\w.])onlyfans[\s:.,]?com/([A-Za-z0-9_][A-Za-z0-9_.-]{2,63})(?![\w.-])', re.I), 'OnlyFans'),
    (re.compile(r'(?<![\w.])fansly[\s:.,]?com/([A-Za-z0-9_][A-Za-z0-9_.-]{2,63})(?![\w.-])', re.I), 'Fansly'),
    (re.compile(r'(?<![\w.])(?:twitter|x)\.com/([A-Za-z0-9_][A-Za-z0-9_.-]{2,63})(?![\w.-])', re.I), 'X'),
    (re.compile(r'(?<![\w.])t\.me/([A-Za-z0-9_][A-Za-z0-9_.-]{2,63})(?![\w.-])', re.I), 'Telegram'),
    (re.compile(r'(?<![\w.])patreon\.com/([A-Za-z0-9_][A-Za-z0-9_.-]{2,63})(?![\w.-])', re.I), 'Patreon'),
    (re.compile(r'(?<![\w.])instagram\.com/([A-Za-z0-9_][A-Za-z0-9_.-]{2,63})(?![\w.-])', re.I), 'Instagram'),
    (re.compile(r'(?<![\w.])myfans[\s:.,]?jp/([A-Za-z0-9_][A-Za-z0-9_.-]{2,63})(?![\w.-])', re.I), 'MyFans'),
    (re.compile(r'(?<![\w.])candfans[\s:.,]?jp/([A-Za-z0-9_][A-Za-z0-9_.-]{2,63})(?![\w.-])', re.I), 'CandFans'),
    (re.compile(r'(?<![\w.])umate\.me/([A-Za-z0-9_][A-Za-z0-9_.-]{2,63})(?![\w.-])', re.I), 'Umate'),
    (re.compile(r'(?:^|(?<![A-Za-z0-9_]))(?:sly|nsly|ansly)\.com/([A-Za-z0-9_][A-Za-z0-9_.-]{2,63})(?![\w.-])', re.I), 'Fansly'),
    (re.compile(r'(?:^|(?<![A-Za-z0-9_]))(?:nlyfans|lyfans|yfans|fans|ns)\.com/([A-Za-z0-9_][A-Za-z0-9_.-]{2,63})(?![\w.-])', re.I), 'OnlyFans'),
    (re.compile(r'(?<![\w.])linktr[\s:.,]?ee/([A-Za-z0-9_][A-Za-z0-9_.-]{2,63})(?![\w.-])', re.I), 'Linktree'),
    (re.compile(r'(?:^|(?<![A-Za-z0-9_]))inktr[\s:.,]?ee/([A-Za-z0-9_][A-Za-z0-9_.-]{2,63})(?![\w.-])', re.I), 'Linktree'),
    (re.compile(r'(?:^|(?<![A-Za-z0-9_]))(?:[Ff]ansly|[Nn]sly|[Ss]ly)\.com([A-Z][A-Za-z0-9_.-]{2,63})(?![\w.-])'), 'Fansly'),
    (re.compile(r'^com/([A-Za-z0-9_][A-Za-z0-9_.-]{2,63})$', re.I), 'unknown'),
)
PREFIX_AT_PLATFORM_MAP = {
    'onlyfans': 'OnlyFans',
    'fansly': 'Fansly',
    'twitter': 'X',
    'twi': 'X',
    'tw': 'X',
    'x': 'X',
    '推特': 'X',
    '推': 'X',
    'instagram': 'Instagram',
    'ins': 'Instagram',
    'ig': 'Instagram',
}
_MULTI_PLATFORM_TOKEN = r'(?:onlyfans|of|fansly|umate|myfans|candfans|patreon|twitter|twi|tw|x|instagram|ins|ig|推特|推)'
MULTI_PLATFORM_COLON_RE = re.compile(
    rf'(?:^|(?<![A-Za-z0-9_/])){_MULTI_PLATFORM_TOKEN}(?:\s*/\s*{_MULTI_PLATFORM_TOKEN}){{1,4}}\s*[:：]@?([A-Za-z0-9_\u4e00-\u9fff][A-Za-z0-9_.\-\u4e00-\u9fff]{{2,63}})(?![\w.-])',
    re.I,
)
TELEGRAM_CONTEXT_RE = re.compile(r'(?<![A-Za-z0-9_])(?:tg|telegram|电报|電報)(?![A-Za-z0-9_])|(?<![A-Za-z0-9_])t\.?me(?:[/\\]|(?=[flj][A-Za-z0-9_]{3,}))', re.I)
VIDEO_EXTENSIONS = frozenset({'.mp4', '.mkv', '.mov', '.m4v', '.avi', '.webm', '.wmv', '.ts', '.mts', '.m2ts'})
IMAGE_EXTENSIONS = frozenset({'.jpg', '.jpeg', '.png'})
JAV_GENERIC_DIRS = frozenset({'my telegram', 'pikpak', 'my pack'})
JAV_KNOWN_LONG_PREFIXES = frozenset({
    'STARS', 'START', 'FSDSS', 'DLDSS', 'HUNTC', 'HUNTB', 'HUNTA', 'HUNBL',
    'NHDTB', 'NHDTA', 'SVDVD', 'MTALL', 'SHIND', 'KMHRS', 'VANDR', 'VSPDS',
    'URVRSP', 'ORETD', 'PRBYB', 'S2MBD', 'REBDB', 'MXSPS', 'SVSHA', 'PRESTIGE',
})
JAV_CODE_PREFIX_DENYLIST = frozenset({
    'IMG', 'VID', 'MOV', 'VIDEO', 'DSC', 'PXL', 'REC', 'DOC', 'MSG', 'RAW', 'TMP',
    'MP4', 'MKV', 'AVI', 'WMV', 'WEBM', 'H264', 'H265', 'X264', 'X265', 'HEVC',
    'AAC', 'FPS', 'UHD', 'FHD', 'HD', 'SD', 'HTTP', 'HTTPS', 'WWW', 'COM', 'NET',
    'ORG', 'VIP', 'SVIP', 'LIVE', 'SHOW', 'CHAT', 'FILE', 'PART', 'CLIP', 'DATA',
    'FROM', 'AGAD', 'AQAD', 'PHOTO', 'AUDIO', 'TRACK', 'SCENE', 'FRAME', 'STAGE',
    'MODEL', 'LEVEL', 'VERSION', 'VER', 'REV', 'DAY', 'MON', 'TUE', 'WED', 'THU',
    'FRI', 'SAT', 'SUN', 'JAN', 'FEB', 'MAR', 'APR', 'MAY', 'JUN', 'JUL', 'AUG',
    'SEP', 'OCT', 'NOV', 'DEC', 'YAYA', 'BELLA', 'XMYAO', 'MMM', 'MM', 'TX',
    'MD', 'MDL', 'MC', 'MJ', 'PPV',
})
JAV_MARKER_PATTERNS = (
    ('IPPA', re.compile(r'(?<![A-Z0-9])IPPA(?![A-Z0-9])')),
    ('NO.1STYLE', re.compile(r'NO\.?\s*1\s*STYLE')),
    ('MOODYZ', re.compile(r'(?<![A-Z0-9])MOODYZ(?![A-Z0-9])')),
    ('IDEAPOCKET', re.compile(r'(?<![A-Z0-9])IDEAPOCKET(?![A-Z0-9])|アイポケ')),
    ('MADONNA', re.compile(r'(?<![A-Z0-9])MADONNA(?![A-Z0-9])')),
    ('FALENO', re.compile(r'(?<![A-Z0-9])FALENO(?![A-Z0-9])')),
    ('PRESTIGE', re.compile(r'(?<![A-Z0-9])PRESTIGE(?![A-Z0-9])')),
    ('ATTACKERS', re.compile(r'(?<![A-Z0-9])ATTACKERS(?![A-Z0-9])')),
    ('Jable.tv', re.compile(r'JABLE\.TV')),
    ('98T.LA', re.compile(r'98T\.LA')),
    ('98堂', re.compile(r'98堂|色花堂')),
    ('SOD CREATE', re.compile(r'(?<![A-Z0-9])SOD\s*CREATE(?![A-Z0-9])')),
    ('JavPlayer', re.compile(r'JAV\s*PLAYER|MODIFIED\s+WITH\s+JAV')),
)
JAV_SUBTITLE_RE = re.compile(r'98T\.LA|98堂|色花堂|中文字幕|中文硬字幕', re.I)
JAV_UNCENSORED_RE = re.compile(r'JAV\s*PLAYER|MODIFIED\s+WITH\s+JAV|无码|無碼|破解版|流出', re.I)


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
    if (
        not resolved.is_relative_to(root.resolve())
        or resolved.is_relative_to((root / 'pikpak/creators').resolve())
        or resolved.is_relative_to((root / 'pikpak/channels').resolve())
    ):
        raise ValueError('视频已归档或不在媒体目录中')
    if not file.is_file() or not same_file(item, fingerprint(file)) or not item['size']:
        raise ValueError('视频文件已变化，请刷新列表后重试')
    return file


def sample_times(duration, count=8):
    if not math.isfinite(duration) or duration <= 0:
        raise ValueError('无法取得有效视频时长')
    end = max(0, duration - min(.1, duration / 10))
    return sorted(set(round(min(end, duration * (.02 + .94 * i / (count - 1))), 3) for i in range(count)))


def _valid_no_at_handle(handle):
    handle = handle.rstrip('.')
    if len(handle) < 3 or len(handle) > 64 or handle.lower().endswith(DOMAIN_HANDLE_SUFFIXES):
        return None
    cjk_count = len(re.findall(r'[\u4e00-\u9fff]', handle))
    if cjk_count:
        return handle if cjk_count >= 2 else None
    if len(handle) >= 4 and re.search(r'[A-Za-z]', handle) and handle.lower() not in NO_AT_HANDLE_STOPWORDS:
        return handle
    return None


def text_identity(text, diagnostics=None):
    """Preserve punctuation and unknown-platform case; never fuzzy-merge accounts."""
    text = unicodedata.normalize('NFKC', text).strip()
    text = re.sub(r'\s+', ' ', text)
    reason = None
    if len(text) < 3:
        reason = 'short' if text else 'empty'
    elif len(text) > 100 or not re.search(r'[\w\u4e00-\u9fff]', text):
        reason = 'other_format'
    elif re.fullmatch(r'[\d\s:./%-]+', text):
        reason = 'numeric'
    if reason:
        if diagnostics is not None:
            diagnostics[reason] += 1
        return None
    platform, token, kind = 'unknown', text, 'text'
    # Telegram watermarks and OCR-corrupted t.me/ variants are source tags, never creator handles.
    if TELEGRAM_CONTEXT_RE.search(text):
        tg_match = (
            re.search(r'(?<![\w.])t\.me/([A-Za-z0-9_][A-Za-z0-9_.-]{2,63})(?![\w.-])', text, re.I)
            or re.search(r'(?<![A-Za-z0-9_])(?:TG|Telegram|电报|電報)\s*[:：号號]?\s*(?:@|t\.?me[/\\]?|tme[/\\]?)?\s*([A-Za-z0-9_][A-Za-z0-9_.-]{2,63})(?![\w.-])', text, re.I)
            or re.search(r'(?<![A-Za-z0-9_])t\.me[flj]?([A-Za-z0-9_][A-Za-z0-9_.-]{3,63})(?![\w.-])', text, re.I)
        )
        if tg_match and not tg_match[1].lower().endswith(DOMAIN_HANDLE_SUFFIXES):
            platform, token, kind = 'Telegram', tg_match[1].rstrip('.'), 'account'
        else:
            platform = 'Telegram'
        key = hashlib.sha256((platform + '\0' + token).encode()).hexdigest()
        return dict(key=key, text=text, token=token, platform=platform, kind=kind)

    for pattern, url_platform in URL_IDENTITY_RULES:
        link = pattern.search(text)
        if link:
            candidate = link[1].rstrip('.')
            if len(candidate) >= 3 and not candidate.lower().endswith(DOMAIN_HANDLE_SUFFIXES):
                platform, token, kind = url_platform, candidate, 'account'
                break

    if kind != 'account':
        prefixed = re.search(r'(?<![A-Za-z0-9_])(OnlyFans|Fansly|Twitter|Twi|Tw|X|Instagram|INS|IG|推特|推)\s*[:：=·.]?\s*@\s*([A-Za-z0-9_][A-Za-z0-9_.-]{2,63})(?![\w.-])', text, re.I)
        social = re.search(r'(抖音号|快手号|小红书号|小红书ID|TikTok)\s*[:：]?\s*@?([\w.-]{3,64})', text, re.I)
        if prefixed:
            candidate = prefixed[2].rstrip('.')
            if len(candidate) >= 3 and not candidate.lower().endswith(DOMAIN_HANDLE_SUFFIXES):
                platform, token, kind = PREFIX_AT_PLATFORM_MAP[prefixed[1].lower()], candidate, 'account'
        elif social:
            platform = {'抖音号': '抖音', '快手号': '快手', '小红书号': '小红书', '小红书id': '小红书', 'tiktok': 'TikTok'}[social[1].lower()]
            token, kind = social[2], 'account'
        else:
            match = re.fullmatch(r'@\s*([\w.-]{3,64})', text)
            if match:
                token, kind = '@' + match[1], 'account'
            else:
                embedded = re.search(r'(?<![\w.])@\s*([A-Za-z0-9_][A-Za-z0-9_.-]{2,63})(?![\w.-])', text)
                if embedded and not embedded[1].lower().endswith(DOMAIN_HANDLE_SUFFIXES):
                    token, kind = '@' + embedded[1].rstrip('.'), 'account'
                else:
                    no_at = (
                        re.search(r'(?:^|(?<![A-Za-z0-9_]))(X|Twitter|推特)\s*[:：·]([A-Za-z0-9_\u4e00-\u9fff][A-Za-z0-9_.\-\u4e00-\u9fff]{2,63})(?![\w.-])', text)
                        or re.match(r'^X\.([A-Za-z0-9_][A-Za-z0-9_.-]{3,63})$', text)
                    )
                    if no_at:
                        valid = _valid_no_at_handle(no_at.group(no_at.lastindex))
                        if valid:
                            platform, token, kind = 'X', valid, 'account'
                    if kind != 'account':
                        multi = MULTI_PLATFORM_COLON_RE.search(text)
                        if multi:
                            valid = _valid_no_at_handle(multi.group(1))
                            if valid:
                                platform, token, kind = 'unknown', valid, 'account'
    key = hashlib.sha256((platform + '\0' + token).encode()).hexdigest()
    return dict(key=key, text=text, token=token, platform=platform, kind=kind)


def aggregate(observations, diagnostics=None):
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
            if diagnostics is not None:
                diagnostics['single_groups' if frames < 2 else 'weak_groups'] += 1
            continue
        identity = entry['identity']
        timestamps = sorted(entry['times'])
        candidates.append(dict(identity, frames=frames, score=round(best_score, 4),
                               timestamp=best['timestamp'], evidence=best['evidence'], timestamps=timestamps,
                               box=best.get('source_box', []), frame_size=best.get('frame_size', [])))
    if diagnostics is not None:
        diagnostics['passed_groups'] = len(candidates)
    return sorted(candidates, key=lambda c: (c['kind'] != 'account', -c['frames'], -c['score']))[:24]


def extract_jav_codes(text, *, require_separator=False):
    normalized = unicodedata.normalize('NFKC', str(text or '')).upper()
    if not normalized:
        return []
    codes = []
    seen = set()

    def add_code(code):
        if code not in seen:
            seen.add(code)
            codes.append(code)

    def mask_fc2(match):
        add_code(f'FC2-PPV-{match.group(1)}')
        return ' ' * (match.end() - match.start())

    masked = re.sub(r'(?<![A-Z0-9@])FC2[-_\s]?PPV[-_\s]?(\d{5,7})(?![A-Z0-9])', mask_fc2, normalized)
    pattern = (
        r'(?<![A-Z0-9@])([A-Z]{2,6})[-_](\d{3,5})(?![A-Z0-9])'
        if require_separator
        else r'(?<![A-Z0-9@])([A-Z]{2,5})[-_\s]?(\d{3,5})(?![A-Z0-9])'
    )
    for match in re.finditer(pattern, masked):
        prefix, digits = match.group(1), match.group(2)
        if prefix in JAV_CODE_PREFIX_DENYLIST:
            continue
        if len(digits) == 4 and digits[:2] in ('19', '20') and len(prefix) not in (3, 4):
            continue
        if require_separator and len(prefix) >= 5 and prefix not in JAV_KNOWN_LONG_PREFIXES:
            stripped = digits.lstrip('0') or '0'
            if re.search(rf'(?<![A-Z0-9]){re.escape(prefix)}{re.escape(stripped)}(?![A-Z0-9])', normalized):
                continue
        add_code(f'{prefix}-{digits}')
    return codes


def detect_jav_markers(texts):
    markers = []
    seen = set()
    normalized_texts = [unicodedata.normalize('NFKC', str(t or '')).upper() for t in texts if t]
    for label, pattern in JAV_MARKER_PATTERNS:
        if any(pattern.search(t) for t in normalized_texts):
            if label not in seen:
                seen.add(label)
                markers.append(label)
    if 'IPPA' in seen:
        for t in normalized_texts:
            compact = re.sub(r'\s+', '', t)
            for m in re.finditer(r'(?<!\d)(0\d{5})(?!\d)', compact):
                val = m.group(1)
                if val not in seen:
                    seen.add(val)
                    markers.append(val)
    return markers


def detect_jav_subtitle_hint(observations, frame_height=None, file_name='', extra_texts=()):
    all_texts = [unicodedata.normalize('NFKC', str(obs.get('text') or '')) for obs in observations]
    all_texts.extend(unicodedata.normalize('NFKC', str(t or '')) for t in extra_texts if t)
    fn = unicodedata.normalize('NFKC', str(file_name or ''))
    stem = Path(fn).stem if fn else ''

    has_c = any(JAV_SUBTITLE_RE.search(t) for t in all_texts)
    if not has_c and fn:
        has_c = bool(JAV_SUBTITLE_RE.search(fn) or re.search(r'(?:^|[-_\s])U?C(?:$|[-_\s.])', stem, re.I))
    if not has_c:
        for obs in observations:
            text = unicodedata.normalize('NFKC', str(obs.get('text') or ''))
            if not text:
                continue
            height = frame_height
            if height is None:
                fs = obs.get('frame_size') or []
                if len(fs) >= 2:
                    height = fs[1]
            box = obs.get('source_box') or obs.get('box') or []
            if not height or len(box) < 2:
                continue
            if float(box[1]) >= 0.80 * float(height):
                cjk_count = len(re.findall(r'[\u4e00-\u9fff]', text))
                kana_count = len(re.findall(r'[\u3040-\u30ff]', text))
                if cjk_count >= 4 and kana_count == 0:
                    has_c = True
                    break

    has_u = any(JAV_UNCENSORED_RE.search(t) for t in all_texts)
    if not has_u and fn:
        has_u = bool(JAV_UNCENSORED_RE.search(fn) or re.search(r'(?:^|[-_\s])UC?(?:$|[-_\s.])', stem, re.I))

    if has_u and has_c:
        return 'UC'
    if has_u:
        return 'U'
    if has_c:
        return 'C'
    return None


def delayed_title_times(duration):
    if duration <= 20:
        return []
    limit = max(0.0, duration - 2.0)
    dense_end = min(limit, 150.0)
    times = []
    t = 18.0
    while t <= dense_end + 1e-6:
        times.append(round(t, 3))
        t += 6.0
    sparse_end = min(limit, 234.0)
    t = 162.0
    while t <= sparse_end + 1e-6:
        times.append(round(t, 3))
        t += 12.0
    return times


def _is_title_card_like(image):
    try:
        small = image.convert('L').resize((64, 36))
        raw = small.tobytes()
        if not raw:
            return True
        dark = sum(1 for px in raw if px < 36)
        return (dark / len(raw)) >= 0.35
    except Exception:
        return True


def should_scan_jav_intro(file_path, duration, candidates):
    texts = [c.get('text', '') for c in candidates if isinstance(c, dict)]
    if detect_jav_markers(texts):
        return True
    if extract_jav_codes(Path(file_path).name, require_separator=True):
        return True
    if duration >= 3000 and not any(
        isinstance(c, dict) and c.get('kind') == 'account' and c.get('platform') != 'Telegram'
        for c in candidates
    ):
        return True
    return False


def scan_jav_intro(file, duration, engine, temp_dir, evidence_dir, prefix, main_candidates):
    from PIL import Image
    file = Path(file)
    if duration <= 0:
        return None
    intro_times = [t for t in (1.0, 2.5, 5.0, 9.0) if t < duration]
    if not intro_times:
        intro_times = [round(duration * 0.25, 3)]

    intro_obs = []
    intro_images = {}
    for idx, timestamp in enumerate(intro_times):
        frame = Path(temp_dir) / f'jav-intro-{idx}.png'
        frame.unlink(missing_ok=True)
        try:
            subprocess.run(
                ['ffmpeg', '-nostdin', '-v', 'error', '-y', '-ss', str(timestamp), '-i', str(file),
                 '-frames:v', '1', '-vf', r'scale=w=min(1920\,iw):h=-2', str(frame)],
                capture_output=True, timeout=40, check=True,
            )
            with Image.open(frame) as opened:
                original = opened.convert('RGB')
        except (subprocess.SubprocessError, OSError):
            continue
        intro_images[idx] = original
        for res in engine.recognize(original):
            score = float(res.get('score', 0))
            if score < 0.50:
                continue
            intro_obs.append(dict(
                res,
                frame=idx,
                timestamp=timestamp,
                frame_size=[original.width, original.height],
            ))

    fn_codes = extract_jav_codes(file.name, require_separator=True)

    # Optional sibling cover OCR (strictly anti-contaminated when multiple videos share a folder)
    cover_codes = []
    cover_texts = []
    video_count = 0
    try:
        parent = file.parent
        if parent.is_dir() and parent.name.lower() not in JAV_GENERIC_DIRS:
            image_paths = []
            for entry in sorted(parent.iterdir(), key=lambda p: p.name):
                if entry.name.startswith('.') or entry.is_symlink():
                    continue
                if not entry.is_file():
                    continue
                ext = entry.suffix.lower()
                if ext in VIDEO_EXTENSIONS:
                    video_count += 1
                elif ext in IMAGE_EXTENSIONS and entry.stat().st_size < 5 * 1024 * 1024:
                    image_paths.append(entry)
            if 1 <= len(image_paths) <= 4:
                seen_cover = {}
                for img_path in image_paths:
                    try:
                        with Image.open(img_path) as opened:
                            cover_img = opened.convert('RGB')
                    except OSError:
                        continue
                    for res in engine.recognize(cover_img):
                        txt = res.get('text', '')
                        score = float(res.get('score', 0))
                        if score < 0.60 or not txt:
                            continue
                        cover_texts.append(txt)
                        for c in extract_jav_codes(txt, require_separator=False):
                            if score > seen_cover.get(c, 0):
                                seen_cover[c] = score
                cover_codes = [k for k, _ in sorted(seen_cover.items(), key=lambda kv: (-kv[1], kv[0]))]
    except OSError:
        pass

    main_texts = [c.get('text', '') for c in main_candidates if isinstance(c, dict)]
    markers = detect_jav_markers(main_texts + [o.get('text', '') for o in intro_obs] + cover_texts)

    # Group codes observed in video intro frames
    code_groups = {}

    def record_intro_obs(obs_list):
        for obs in obs_list:
            score = float(obs.get('score', 0))
            for code in extract_jav_codes(obs.get('text', ''), require_separator=False):
                entry = code_groups.setdefault(code, dict(frames=set(), best_score=0.0, best_obs=None))
                entry['frames'].add(obs['frame'])
                if score > entry['best_score']:
                    entry['best_score'] = score
                    entry['best_obs'] = obs

    def build_confirmed_intro(cur_markers):
        items = []
        for code, entry in code_groups.items():
            nframes = len(entry['frames'])
            bscore = entry['best_score']
            corroborated = bool(cur_markers) or (code in fn_codes) or (code in cover_codes)
            if (nframes >= 2 and bscore >= 0.75) or (nframes >= 1 and bscore >= 0.85 and corroborated):
                items.append((nframes, bscore, code, entry['best_obs']))
        items.sort(key=lambda x: (-x[0], -x[1], x[2]))
        return items

    record_intro_obs(intro_obs)
    confirmed_intro = build_confirmed_intro(markers)

    # Phase 2: delayed title-card search (18s..234s) when strong JAV marker or long video missed t=1..9s
    if not confirmed_intro and not fn_codes and (markers or duration >= 3000):
        non_dark_fallbacks = []
        phase2_times = delayed_title_times(duration)
        for idx2, timestamp in enumerate(phase2_times):
            frame_id = 100 + idx2
            frame = Path(temp_dir) / f'jav-title-{idx2}.png'
            frame.unlink(missing_ok=True)
            try:
                subprocess.run(
                    ['ffmpeg', '-nostdin', '-v', 'error', '-y', '-ss', str(timestamp), '-i', str(file),
                     '-frames:v', '1', '-vf', r'scale=w=min(1280\,iw):h=-2', str(frame)],
                    capture_output=True, timeout=25, check=True,
                )
                with Image.open(frame) as opened:
                    title_img = opened.convert('RGB')
            except (subprocess.SubprocessError, OSError):
                continue
            if not _is_title_card_like(title_img):
                non_dark_fallbacks.append((frame_id, timestamp, title_img))
                continue
            intro_images[frame_id] = title_img
            new_obs = []
            for res in engine.recognize(title_img):
                score = float(res.get('score', 0))
                if score < 0.50:
                    continue
                new_obs.append(dict(
                    res,
                    frame=frame_id,
                    timestamp=timestamp,
                    frame_size=[title_img.width, title_img.height],
                ))
            if new_obs:
                intro_obs.extend(new_obs)
                record_intro_obs(new_obs)
                markers = detect_jav_markers(main_texts + [o.get('text', '') for o in intro_obs] + cover_texts)
                confirmed_intro = build_confirmed_intro(markers)
                if confirmed_intro:
                    break

        if not confirmed_intro and non_dark_fallbacks:
            step = max(1, len(non_dark_fallbacks) // 6)
            for frame_id, timestamp, title_img in non_dark_fallbacks[::step][:6]:
                intro_images[frame_id] = title_img
                new_obs = []
                for res in engine.recognize(title_img):
                    score = float(res.get('score', 0))
                    if score < 0.50:
                        continue
                    new_obs.append(dict(
                        res,
                        frame=frame_id,
                        timestamp=timestamp,
                        frame_size=[title_img.width, title_img.height],
                    ))
                if new_obs:
                    intro_obs.extend(new_obs)
                    record_intro_obs(new_obs)
                    markers = detect_jav_markers(main_texts + [o.get('text', '') for o in intro_obs] + cover_texts)
                    confirmed_intro = build_confirmed_intro(markers)
                    if confirmed_intro:
                        break

    best_code = None
    best_obs = None
    sources = []
    if confirmed_intro:
        _, _, best_code, best_obs = confirmed_intro[0]
        sources.append('intro_ocr')
        if best_code in fn_codes:
            sources.append('filename')
        if best_code in cover_codes:
            sources.append('cover')
    elif fn_codes:
        best_code = fn_codes[0]
        prefix_part = best_code.split('-', 1)[0]
        if (
            not best_code.startswith('FC2-PPV-')
            and not markers
            and not cover_codes
            and len(prefix_part) >= 5
            and prefix_part not in JAV_KNOWN_LONG_PREFIXES
            and duration < 1800
        ):
            return None
        sources.append('filename')
        if best_code in code_groups:
            best_obs = code_groups[best_code]['best_obs']
            sources.append('intro_ocr')
        if best_code in cover_codes:
            sources.append('cover')
    elif video_count == 1 and cover_codes:
        best_code = cover_codes[0]
        sources.append('cover')

    if markers:
        sources.append('watermark')

    if not best_code and not markers:
        return None

    # Save evidence crop from intro frame when available
    evidence_name = None
    if best_obs is not None and best_obs.get('frame') in intro_images:
        img = intro_images[best_obs['frame']]
        x1, y1, x2, y2 = best_obs.get('box') or [0, 0, img.width, img.height]
        box = (max(0, int(x1) - 18), max(0, int(y1) - 18), min(img.width, int(x2) + 18), min(img.height, int(y2) + 18))
        if box[2] > box[0] and box[3] > box[1]:
            jav_key = hashlib.sha256(('jav\0' + (best_code or 'marker')).encode()).hexdigest()
            evidence_name = f'{prefix}-{jav_key}.jpg'
            crop = img.crop(box)
            crop.thumbnail((800, 400))
            crop.save(evidence_dir / evidence_name, quality=90)

    sub_hint = detect_jav_subtitle_hint(intro_obs, file_name=file.name, extra_texts=main_texts + cover_texts)

    return {
        'detected': True,
        'code': best_code,
        'subtitle_hint': sub_hint,
        'markers': markers,
        'sources': list(dict.fromkeys(sources)),
        'score': round(float(best_obs['score']), 4) if best_obs is not None else None,
        'timestamp': best_obs['timestamp'] if best_obs is not None else None,
        'evidence': evidence_name,
    }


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
        yield from self.recognize_counted(image, None)

    def recognize_counted(self, image, diagnostics):
        import numpy as np
        for result in self.ocr.predict(np.asarray(image)[:, :, ::-1].copy()):
            data = result.json['res']
            if diagnostics is not None and diagnostics['detected_boxes'] is not None:
                boxes = data.get('dt_polys')
                diagnostics['detected_boxes'] = (None if boxes is None else
                                                 diagnostics['detected_boxes'] + len(boxes))
            for text, score, box in zip(data['rec_texts'], data['rec_scores'], data['rec_boxes']):
                yield dict(text=text, score=float(score), box=[int(v) for v in box])


def configured_ocr_urls(env=None) -> list[str]:
    source = os.environ if env is None else env
    raw_multi = source.get('PROCESSING_OCR_URLS', '')
    urls = [item.strip().rstrip('/') for item in raw_multi.split(',') if item.strip()]
    if urls:
        return urls
    raw_single = source.get('PROCESSING_OCR_URL', '').strip().rstrip('/')
    return [raw_single] if raw_single else []


class OcrClient:
    """Stateless remote HTTP OCR adapter matching PaddleEngine.recognize()."""

    _FAILOVER_STATUSES = frozenset({429, 502, 503, 504})
    _FAILOVER_CODES = frozenset({
        'transport_unavailable', 'remote_unavailable', 'queue_full',
        'resource_busy', 'service_draining', 'model_not_ready',
        'inference_failed', 'deadline_exceeded',
    })

    def __init__(self, urls=None, tokens=None, *, timeout=None, allow_private_http=None, clients=None):
        here = Path(__file__).resolve()
        for candidate in (str(here.parent), str(here.parents[1])):
            if candidate not in sys.path:
                sys.path.insert(0, candidate)
        from services.gpu_inference.client import Client
        from services.gpu_inference.protocol import (
            OCR_MAX_DIMENSION, OCR_MAX_IMAGE_BYTES, OCR_MAX_PIXELS,
            OcrRequest, ProtocolError, now_ms,
        )
        self._ocr_request_cls = OcrRequest
        self._protocol_error_cls = ProtocolError
        self._now_ms = now_ms
        self._max_dim = OCR_MAX_DIMENSION
        self._max_bytes = OCR_MAX_IMAGE_BYTES
        self._max_pixels = OCR_MAX_PIXELS
        self._lock = threading.Lock()
        self._cursor = 0

        if clients is not None:
            client_list = list(clients)
            if not client_list:
                raise ValueError('至少需要一个 OCR 客户端实例')
            self.clients = client_list
            return

        resolved_urls = list(urls) if urls is not None else configured_ocr_urls()
        if not resolved_urls:
            raise ValueError('未配置 PROCESSING_OCR_URL 或 PROCESSING_OCR_URLS')
        if tokens is None:
            raw_tokens = os.environ.get('PROCESSING_OCR_TOKENS', '')
            if raw_tokens.strip():
                token_list = [item.strip() for item in raw_tokens.split(',') if item.strip()]
            else:
                single = (os.environ.get('PROCESSING_OCR_TOKEN') or os.environ.get('PROCESSING_GPU_TOKEN') or '').strip()
                token_list = [single] if single else []
        else:
            token_list = [str(t).strip() for t in tokens if str(t).strip()]
        if len(token_list) == 1:
            resolved_tokens = token_list * len(resolved_urls)
        elif len(token_list) == len(resolved_urls):
            resolved_tokens = token_list
        else:
            raise ValueError('OCR 凭据数量必须为 1 或与 OCR 节点地址数量一致')

        if allow_private_http is None:
            allow_private_http = (
                os.environ.get('PROCESSING_OCR_PRIVATE_HTTP', os.environ.get('PROCESSING_GPU_PRIVATE_HTTP', '')) == '1'
            )
        resolved_timeout = float(timeout if timeout is not None else os.environ.get('PROCESSING_OCR_TIMEOUT', '30'))
        self.clients = [
            Client(url, tok, timeout=resolved_timeout, allow_private_http=allow_private_http)
            for url, tok in zip(resolved_urls, resolved_tokens)
        ]

    def _encode_image(self, image) -> tuple[bytes, int, int, float]:
        from PIL import Image
        rgb = image.convert('RGB') if hasattr(image, 'convert') else Image.fromarray(image).convert('RGB')
        w, h = rgb.size
        scale = 1.0
        if max(w, h) > self._max_dim or w * h > self._max_pixels:
            scale = min(self._max_dim / max(1, max(w, h)), math.sqrt(self._max_pixels / max(1, w * h)))
            new_w = max(1, int(w * scale))
            new_h = max(1, int(h * scale))
            resampling = getattr(getattr(Image, 'Resampling', Image), 'LANCZOS', Image.BICUBIC)
            rgb = rgb.resize((new_w, new_h), resampling)
            scale = min(new_w / w, new_h / h)
            w, h = rgb.size
        for quality in (92, 80):
            buf = io.BytesIO()
            rgb.save(buf, format='JPEG', quality=quality)
            payload = buf.getvalue()
            if len(payload) <= self._max_bytes:
                return payload, w, h, scale
        raise self._protocol_error_cls('image_too_large', 413)

    def _ordered_clients(self):
        with self._lock:
            start = self._cursor % len(self.clients)
            self._cursor += 1
        return self.clients[start:] + self.clients[:start]

    def recognize_tuples(self, image) -> list[tuple[str, float, list[int]]]:
        payload, width, height, scale = self._encode_image(image)
        img_sha = hashlib.sha256(payload).hexdigest()
        last_error = None
        for transport in self._ordered_clients():
            request = self._ocr_request_cls(
                str(uuid.uuid4()), self._now_ms() + 60_000, img_sha, width, height, payload,
            )
            try:
                tuples = transport.ocr(request).tuples()
                if scale == 1.0:
                    return tuples
                inv = 1.0 / scale
                return [
                    (text, conf, [round(v * inv) for v in box])
                    for text, conf, box in tuples
                ]
            except self._protocol_error_cls as exc:
                if exc.status in (401, 403):
                    raise
                if exc.status in self._FAILOVER_STATUSES or exc.code in self._FAILOVER_CODES:
                    last_error = exc
                    continue
                raise
        raise last_error

    def recognize(self, image):
        for text, confidence, box in self.recognize_tuples(image):
            yield dict(text=text, score=float(confidence), confidence=float(confidence), box=box)


def save_static_overlay(frames, destination):
    """Human-only evidence. Never pass the composite to recognition or aggregation."""
    import cv2
    import numpy as np
    from PIL import Image

    total, thumbnails, times = None, [], []
    for timestamp, gray in frames:
        pixels = np.asarray(gray)
        if not 20 <= pixels.mean() <= 235:
            continue
        thumb = np.asarray(gray.resize((64, 64)), dtype=np.int16)
        if any(np.abs(thumb - prev).mean() < 4 for prev in thumbnails):
            continue
        if total is None:
            total = np.zeros(pixels.shape, dtype=np.float32)
        if pixels.shape != total.shape:
            continue
        total += pixels
        thumbnails.append(thumb)
        times.append(timestamp)

    if len(times) < 4:
        return None
    total /= len(times)
    total -= cv2.GaussianBlur(total, (0, 0), sigmaX=2)
    low, high = np.percentile(total, (1, 99))
    if high <= low:
        return None
    total -= low
    total *= 255 / (high - low)
    np.clip(total, 0, 255, out=total)
    Image.fromarray(total.astype(np.uint8)).save(destination, quality=85)
    return dict(version=1, evidence=destination.name, effective_n=len(times), sampled_times=times)


def video_duration(file):
    probe = subprocess.run(['ffprobe', '-v', 'error', '-show_entries', 'format=duration', '-of', 'json', str(file)],
                           capture_output=True, text=True, timeout=30, check=True)
    return float(json.loads(probe.stdout)['format']['duration'])


def extract_frames(file, times, temp, progress=None):
    from PIL import Image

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
        yield index, timestamp, original


def enhanced_composite(frames):
    """Build the mask and a legible, uncompressed contrast view from the same samples."""
    import cv2
    import numpy as np

    width, height = frames[0][1].size
    scale = 1280 / max(width, height)
    w, h = round(width * scale), round(height * scale)
    stack = np.empty((len(frames), h, w), dtype=np.float32)
    for plane, (_, gray) in zip(stack, frames):
        if gray.size != (width, height):
            raise ValueError('inconsistent frame dimensions')
        plane[:] = cv2.resize(np.asarray(gray), (w, h), interpolation=(
            cv2.INTER_AREA if scale < 1 else cv2.INTER_CUBIC))
        plane -= cv2.GaussianBlur(plane, (0, 0), 2)
    detail = np.median(stack, axis=0, overwrite_input=True)
    del stack
    kernel = cv2.getStructuringElement(cv2.MORPH_ELLIPSE, (7, 7))
    mask = 255 - cv2.dilate((detail >= 5).astype('uint8') * 255, kernel)
    return mask, np.clip(128 + detail*10, 0, 255).astype('uint8')


def enhanced_hints(frames, candidates, mappings, engine, evidence_dir, prefix):
    """Review-only evidence. A composite never contributes a frame vote."""
    def source(mark):
        return (mark['platform'] == 'Telegram' or
                mappings.get(mark['key'], {}).get('kind') in ('source', 'channel'))

    if len(frames) < 4 or any(m['kind'] == 'account' and not source(m) for m in candidates):
        return []
    import cv2
    import numpy as np
    from PIL import Image

    mask, detail = enhanced_composite(frames)
    if not np.any(mask == 0):
        return []
    h, w = mask.shape
    regions = [(0, 0, w, h), (round(w*260/1280), round(h*210/720), round(w*1030/1280), round(h*475/720))]
    regions.extend((0, round(h*i/5), w, round(h*(i+2)/5)) for i in range(4))
    known = {m['token'].lstrip('@').casefold() for m in candidates}
    reads = []
    for left, top, right, bottom in regions:
        crop = cv2.resize(mask[top:bottom, left:right], None, fx=1, fy=.6, interpolation=cv2.INTER_AREA)
        for row in engine.recognize(Image.fromarray(crop).convert('RGB')):
            score = float(row['score'])
            if not .5 <= score <= 1:
                continue
            mark = text_identity(row['text'])
            if not mark or mark['kind'] != 'account' or source(mark):
                continue
            token = mark['token'].lstrip('@').casefold()
            if token in known:
                continue
            x, y, r, b = row['box']
            if not (0 <= x < r <= crop.shape[1] and 0 <= y < b <= crop.shape[0]):
                continue
            reads.append((score, token, mark['text'], (left+x, top+round(y/.6), left+r, top+round(b/.6))))

    hints, boxes = [], []
    for score, token, text, (x, y, r, b) in sorted(reads, reverse=True):
        if token in known or any(
            max(0, min(r, u)-max(x, l)) * max(0, min(b, v)-max(y, t))
            >= .5 * min((r-x)*(b-y), (u-l)*(v-t)) for l, t, u, v in boxes
        ):
            continue
        known.add(token)
        boxes.append((x, y, r, b))
        name = f'{prefix}-02-{len(hints)}.jpg'
        pad = max(16, (b-y)//2)
        image = detail[max(0,y-pad):b+pad, max(0,x-pad):r+pad]
        Image.fromarray(image).save(evidence_dir / name, quality=90)
        hints.append(dict(text=text, score=round(score, 4), evidence=name))
        if len(hints) == 3:
            break
    return hints


def scan_video(item, root, directory, engine, job_id, progress=None, mappings_path=None):
    from PIL import Image, ImageFilter, ImageOps
    file = validate_source(item, root)
    duration = video_duration(file)
    observations, successes, best_scores = [], 0, {}
    fallback_frames = []
    spare_frames = []
    counted = getattr(engine, 'recognize_counted', None)
    # Remote OCR exposes recognition rows only. Missing detector counts are unknown.
    counts = dict(crops=0, enhanced_crops=0, detected_boxes=0 if counted else None,
                  recognition_rows=0, empty=0, short=0, numeric=0, other_format=0,
                  low_score=0, invalid_box=0, observations=0,
                  single_groups=0, weak_groups=0, passed_groups=0)
    overlay_frames = []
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
        counts['crops'] += 1
        counts['enhanced_crops'] += int(enhance)
        rows = counted(crop, counts) if counted else engine.recognize(crop)
        for result in rows:
            counts['recognition_rows'] += 1
            identity = text_identity(result['text'], counts)
            if not identity:
                continue
            if result['score'] < .50 or not math.isfinite(result['score']):
                counts['low_score'] += 1
                continue
            key = identity['key']
            filename = f'{prefix}-{key}.jpg'
            if result['score'] > best_scores.get(key, 0):
                x1, y1, x2, y2 = result['box']
                box = (max(0, x1 - 18), max(0, y1 - 18), min(crop.width, x2 + 18), min(crop.height, y2 + 18))
                if box[2] <= box[0] or box[3] <= box[1]:
                    counts['invalid_box'] += 1
                    continue
                evidence = crop.crop(box)
                evidence.thumbnail((800, 400))
                evidence.save(evidence_dir / filename, quality=90)
                best_scores[key] = result['score']
            x1, y1, x2, y2 = result['box']
            source_box = [round(region[0] + x1 / scale), round(region[1] + y1 / scale),
                          round(region[0] + x2 / scale), round(region[1] + y2 / scale)]
            counts['observations'] += 1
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
        preferred = {round(i * (len(times) - 1) / 3) for i in range(4)}
        for index, timestamp, original in extract_frames(file, times, temp, progress):
            successes += 1
            overlay_frames.append((timestamp, original.convert('L')))
            for region in regions_for(original.width, original.height):
                scan_crop(original, region, index, timestamp, enhance=False)
            if index in preferred:
                fallback_frames.append((index, timestamp, original))
            elif len(fallback_frames) + len(spare_frames) < 2:
                spare_frames.append((index, timestamp, original))
        fallback_frames.extend(spare_frames[:max(0, 2 - len(fallback_frames))])
        spare_frames.clear()
        fallback_frames.sort(key=lambda frame: frame[0])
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
        candidates = aggregate(observations, counts)
        jav = None
        if should_scan_jav_intro(file, duration, candidates):
            if progress:
                progress.update(stage="核对片头番号", done=len(times), total=len(times), unit="帧")
            jav = scan_jav_intro(file, duration, engine, temp, evidence_dir, prefix, candidates)
    fallback_frames.clear()
    retained = {c['evidence'] for c in candidates}
    try:
        overlay = save_static_overlay(overlay_frames, evidence_dir / f'{prefix}-01.jpg')
    except (ImportError, OSError) as exc:
        print(f'Static overlay unavailable: {exc}', file=sys.stderr)
        overlay = None
    if overlay:
        retained.add(overlay['evidence'])
    if jav and jav.get('evidence'):
        retained.add(jav['evidence'])
    try:
        mappings = read_json(mappings_path, {}) if mappings_path else {}
        hints = enhanced_hints(overlay_frames, candidates, mappings, engine, evidence_dir, prefix)
        retained.update(hint['evidence'] for hint in hints)
    except Exception as exc:
        print(f'Enhanced review unavailable: {type(exc).__name__}', file=sys.stderr)
        hints = []
    for evidence in evidence_dir.glob(prefix + '-*.jpg'):
        if evidence.name not in retained:
            evidence.unlink()
    result = dict(candidates=candidates, sampled_frames=successes, duration=round(duration, 3),
                  ocr_diagnostics=counts)
    if hints:
        result['enhanced_hints'] = hints
    if overlay:
        result['static_overlay'] = overlay
    if jav:
        result['jav'] = jav
    return result


def process_job(*args, **kwargs):
    raise RuntimeError('独立水印发布已退役；使用 processing_worker.py 的原生结果发布')


def main():
    raise SystemExit('独立水印写入 worker 已退役；使用 processing_worker.py')


if __name__ == '__main__':
    raise SystemExit(main())
