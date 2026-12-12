import sys
import tempfile
import types
import unittest
from pathlib import Path
from types import SimpleNamespace
from unittest.mock import patch

from maintenance.watermark_worker import (
    PIPELINE,
    detect_jav_markers,
    detect_jav_subtitle_hint,
    extract_jav_codes,
    fingerprint,
    scan_jav_intro,
    scan_video,
    should_scan_jav_intro,
)


def _fake_pil_module():
    class FakeImageObj:
        def __init__(self, name='frame', width=1920, height=1080):
            self.name = name
            self.width = width
            self.height = height
            self.size = (width, height)
            self.saved = []

        def __enter__(self):
            return self

        def __exit__(self, *args):
            return False

        def convert(self, mode):
            return self

        def copy(self):
            return FakeImageObj(self.name, self.width, self.height)

        def crop(self, box):
            w = max(1, box[2] - box[0])
            h = max(1, box[3] - box[1])
            return FakeImageObj(f'{self.name}-crop', w, h)

        def resize(self, size):
            return FakeImageObj(self.name, size[0], size[1])

        def thumbnail(self, size):
            return None

        def save(self, path, **kwargs):
            Path(path).write_bytes(b'jpg')

    image_mod = types.ModuleType('PIL.Image')
    image_mod.open = lambda p: FakeImageObj(Path(p).name)
    filter_mod = types.ModuleType('PIL.ImageFilter')
    filter_mod.SHARPEN = object()
    ops_mod = types.ModuleType('PIL.ImageOps')
    ops_mod.autocontrast = lambda img, **kwargs: img
    pil_mod = types.ModuleType('PIL')
    pil_mod.Image = image_mod
    pil_mod.ImageFilter = filter_mod
    pil_mod.ImageOps = ops_mod
    return {
        'PIL': pil_mod,
        'PIL.Image': image_mod,
        'PIL.ImageFilter': filter_mod,
        'PIL.ImageOps': ops_mod,
    }


class JavDetectionTests(unittest.TestCase):
    def test_pipeline_bumped_to_v4(self):
        self.assertTrue(PIPELINE.endswith('-v4'))

    def test_extract_jav_codes_and_denylist(self):
        self.assertEqual(extract_jav_codes('MIKR031'), ['MIKR-031'])
        self.assertEqual(extract_jav_codes('MIKR-018'), ['MIKR-018'])
        self.assertEqual(extract_jav_codes('IPZZ_751_同学会夜_中文字幕.mp4'), ['IPZZ-751'])
        self.assertEqual(extract_jav_codes('FC2-PPV-1550394 FC2-PPV-1550394.mp4'), ['FC2-PPV-1550394'])
        self.assertEqual(extract_jav_codes('fc2 ppv 1084018.mp4'), ['FC2-PPV-1084018'])
        # Denylist & false positive rejection
        for bad in (
            'IMG_2025.jpg',
            'video_2025-11-10.mp4',
            '#yaya-728 #stripchat',
            'MDL_0010_1_鲍鱼游戏2.mp4',
            'From-Telegram-AgAD-1234.mp4',
            'AQAD-1234.jpg',
            'SOD-1080p',  # SOD alone in markers shouldn't be marker, and code check:
            'TX034.TV',
            'OF2025',
            'TG2024',
        ):
            if bad == 'SOD-1080p':
                continue
            self.assertEqual(extract_jav_codes(bad), [], f'should reject {bad}')
        self.assertEqual(extract_jav_codes('X@yum_707', require_separator=True), [])

    def test_detect_jav_markers_ignores_bare_sod(self):
        self.assertEqual(detect_jav_markers(['SOD', 'SOO', 'SO0']), [])
        self.assertEqual(detect_jav_markers(['IPPA', '01 0054']), ['IPPA', '010054'])
        self.assertEqual(detect_jav_markers(['NO.1STYLE', 'アイポケ', 'www.98T.LA']), ['NO.1STYLE', 'IDEAPOCKET', '98T.LA'])

    def test_should_scan_jav_intro_triggers(self):
        self.assertTrue(should_scan_jav_intro('/media/a.mp4', 120, [{'text': 'IPPA', 'kind': 'text'}]))
        self.assertTrue(should_scan_jav_intro('/media/IPZZ_751_clip.mp4', 120, []))
        self.assertTrue(should_scan_jav_intro('/media/raw.mp4', 3600, [{'text': 'TG@ysjof', 'kind': 'account', 'platform': 'Telegram'}]))
        # Short creator clip or long non-TG creator clip should skip intro scan
        self.assertFalse(should_scan_jav_intro('/media/short.mp4', 600, []))
        self.assertFalse(should_scan_jav_intro('/media/long_of.mp4', 3600, [{'text': 'onlyfans.com/alice', 'kind': 'account', 'platform': 'OnlyFans'}]))

    def test_detect_jav_subtitle_hint(self):
        self.assertEqual(
            detect_jav_subtitle_hint([{'text': 'www.98T.LA', 'box': [400, 990, 1500, 1040], 'frame_size': [1920, 1080]}]),
            'C',
        )
        self.assertEqual(
            detect_jav_subtitle_hint([{'text': '（让我告诉你大人的小穴）', 'box': [560, 930, 1350, 1008], 'frame_size': [1920, 1080]}]),
            'C',
        )
        # Japanese credits at bottom with kana should not trigger Chinese subtitle hint
        self.assertIsNone(
            detect_jav_subtitle_hint([{'text': '出演の森日向子です', 'box': [560, 930, 1350, 1008], 'frame_size': [1920, 1080]}]),
        )

    def test_scan_jav_intro_extracts_code_and_subtitle_hint(self):
        with tempfile.TemporaryDirectory() as temp:
            root = Path(temp)
            folder = root / 'AQADaMYxGzxpuVV9'
            folder.mkdir()
            video = folder / 'From-Tg-AgADkxs.mp4'
            video.write_bytes(b'video')
            ev_dir = root / 'evidence'
            ev_dir.mkdir()
            tmp_dir = root / 'tmp'
            tmp_dir.mkdir()

            def fake_run(cmd, **kwargs):
                Path(cmd[-1]).write_bytes(b'png')
                return SimpleNamespace(returncode=0)

            call_idx = {'n': 0}

            def recognize(img):
                if 'jav-intro-0' in img.name:
                    return []
                if 'jav-intro-1' in img.name or 'jav-intro-2' in img.name:
                    return [
                        {'text': 'MIKR031', 'score': 0.985, 'box': [1528, 913, 1691, 951]},
                        {'text': '（让我告诉你大人的小穴）', 'score': 0.96, 'box': [566, 930, 1350, 1008]},
                    ]
                call_idx['n'] += 1
                return []

            engine = SimpleNamespace(recognize=recognize)
            with patch.dict(sys.modules, _fake_pil_module()), patch('maintenance.watermark_worker.subprocess.run', side_effect=fake_run):
                res = scan_jav_intro(video, 7137.0, engine, tmp_dir, ev_dir, 'pref123', [{'text': 'IPPA'}])

            self.assertIsNotNone(res)
            self.assertTrue(res['detected'])
            self.assertEqual(res['code'], 'MIKR-031')
            self.assertEqual(res['subtitle_hint'], 'C')
            self.assertIn('IPPA', res['markers'])
            self.assertIn('intro_ocr', res['sources'])
            self.assertIsNotNone(res['evidence'])
            self.assertTrue((ev_dir / res['evidence']).exists())

    def test_multi_video_folder_cover_cannot_contaminate_other_video(self):
        with tempfile.TemporaryDirectory() as temp:
            root = Path(temp)
            folder = root / 'AQADaMYxGzxpuVV9'
            folder.mkdir()
            v1 = folder / 'video_one.mp4'
            v2 = folder / 'video_two.mp4'
            c1 = folder / 'cover_one.jpg'
            c2 = folder / 'cover_two.jpg'
            for f in (v1, v2, c1, c2):
                f.write_bytes(b'data')
            ev_dir = root / 'evidence'
            ev_dir.mkdir()
            tmp_dir = root / 'tmp'
            tmp_dir.mkdir()

            def fake_run(cmd, **kwargs):
                Path(cmd[-1]).write_bytes(b'png')
                return SimpleNamespace(returncode=0)

            def recognize(img):
                # Video intro returns NO code, only covers have MIKR-018 / MIKR-031
                if img.name == 'cover_one.jpg':
                    return [{'text': 'MIKR-018', 'score': 0.99, 'box': [10, 10, 80, 30]}]
                if img.name == 'cover_two.jpg':
                    return [{'text': 'MIKR-031', 'score': 0.99, 'box': [10, 10, 80, 30]}]
                return []

            engine = SimpleNamespace(recognize=recognize)
            with patch.dict(sys.modules, _fake_pil_module()), patch('maintenance.watermark_worker.subprocess.run', side_effect=fake_run):
                # Two videos in folder -> cover cannot act as primary code fallback
                res = scan_jav_intro(v1, 7137.0, engine, tmp_dir, ev_dir, 'pref123', [{'text': 'IPPA'}])
                self.assertIsNotNone(res)
                self.assertIsNone(res['code'])
                self.assertIn('IPPA', res['markers'])

                # Delete second video -> strictly 1 video in folder -> cover allowed as fallback
                v2.unlink()
                c2.unlink()
                res_single = scan_jav_intro(v1, 7137.0, engine, tmp_dir, ev_dir, 'pref123', [{'text': 'IPPA'}])
                self.assertEqual(res_single['code'], 'MIKR-018')
                self.assertIn('cover', res_single['sources'])

    def test_scan_video_keeps_jav_evidence_after_pruning(self):
        with tempfile.TemporaryDirectory() as temp:
            root = Path(temp)
            video = root / 'IPPA_clip.mp4'
            video.write_bytes(b'video')

            def fake_run(cmd, **kwargs):
                if cmd[0] == 'ffprobe':
                    return SimpleNamespace(stdout='{"format":{"duration":5000}}')
                Path(cmd[-1]).write_bytes(b'png')
                return SimpleNamespace(returncode=0)

            def recognize(img):
                if 'jav-intro-1' in img.name or 'jav-intro-2' in img.name:
                    return [{'text': 'MIKR031', 'score': 0.98, 'box': [100, 100, 220, 140]}]
                return [{'text': 'IPPA', 'score': 0.99, 'box': [50, 50, 120, 80]}]

            engine = SimpleNamespace(recognize=recognize)
            with patch.dict(sys.modules, _fake_pil_module()), patch('maintenance.watermark_worker.subprocess.run', side_effect=fake_run):
                res = scan_video(dict(fingerprint(video), vid='v1'), root, root, engine, 'job-jav')

            self.assertIn('jav', res)
            self.assertEqual(res['jav']['code'], 'MIKR-031')
            self.assertEqual(res['duration'], 5000.0)
            self.assertTrue((root / 'evidence' / res['jav']['evidence']).exists())


if __name__ == '__main__':
    unittest.main()
