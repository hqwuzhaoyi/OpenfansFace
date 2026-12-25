import json
from pathlib import Path
import tempfile
import unittest
from unittest.mock import patch
from importlib.util import find_spec
from types import SimpleNamespace

from maintenance.watermark_worker import PIPELINE, aggregate, fingerprint, process_job, sample_times, save_static_overlay, scan_video, text_identity, validate_source


class WatermarkWorkerTests(unittest.TestCase):
    @unittest.skipUnless(all(find_spec(m) for m in ('PIL', 'cv2', 'numpy')), 'overlay dependencies')
    def test_static_overlay_filters_and_stretches(self):
        from PIL import Image
        with tempfile.TemporaryDirectory() as temp:
            path = Path(temp) / 'overlay.jpg'
            frames = []
            for time, level in enumerate([0, 255, 60, 90, 63, 120, 150]):
                image = Image.new('L', (96, 64), level)
                image.paste(min(255, level + 20), (30, 0, 36, 64))
                frames.append((time, image))
            self.assertIsNone(save_static_overlay(frames[:-1], path))
            self.assertFalse(path.exists())
            self.assertEqual(save_static_overlay(frames, path), dict(
                version=1, evidence=path.name, effective_n=4, sampled_times=[2, 3, 5, 6]))
            with Image.open(path) as result:
                self.assertEqual((result.format, result.mode, result.size), ('JPEG', 'L', (96, 64)))
                self.assertEqual(result.getextrema(), (0, 255))

    @unittest.skipUnless(all(find_spec(m) for m in ('PIL', 'cv2', 'numpy')), 'overlay dependencies')
    def test_static_overlay_reuses_decodes_without_ocr_votes(self):
        from PIL import Image
        with tempfile.TemporaryDirectory() as temp:
            root = Path(temp)
            video = root / 'test.mp4'
            video.write_bytes(b'fixture')
            decoded, recognized = [], []

            def run(command, **kwargs):
                if command[0] == 'ffprobe':
                    return SimpleNamespace(stdout='{"format":{"duration":10}}')
                decoded.append(command)
                image = Image.new('L', (160, 120), 40 + len(decoded) * 10)
                image.paste(200, (20, 0, 25, 120))
                image.save(command[-1])

            def recognize(image):
                recognized.append(image.mode)
                return [dict(text='@alice', score=.95, box=[5, 5, 60, 25])] if len(decoded) <= 2 else []

            with patch('maintenance.watermark_worker.subprocess.run', side_effect=run):
                result = scan_video(dict(fingerprint(video), vid='test'), root, root,
                                    SimpleNamespace(recognize=recognize), 'job')
            self.assertEqual(len(decoded), 8)
            self.assertEqual(recognized, ['RGB'] * (8 * 7))
            self.assertEqual([(c['token'], c['frames']) for c in result['candidates']], [('@alice', 2)])
            overlay = result['static_overlay']
            self.assertEqual(overlay['effective_n'], 8)
            self.assertTrue((root / 'evidence' / overlay['evidence']).is_file())

    def test_distinct_frames_not_crop_count(self):
        def observed(text, frame, score=.95):
            return dict(text=text, frame=frame, score=score, timestamp=frame, evidence='example.jpg')
        self.assertEqual(aggregate([observed('@alice', 0)] * 5), [])
        rows = aggregate([observed('@alice', 0), observed('@alice', 1), observed('@alice', 1), observed('@noise', 2)])
        self.assertEqual(len(rows), 1)
        self.assertEqual(rows[0]['frames'], 2)
        self.assertEqual(rows[0]['token'], '@alice')
        self.assertEqual(aggregate([observed('@alice', 0, .4), observed('@alice', 1, .4)]), [])

    def test_platform_and_punctuation_separate_accounts(self):
        self.assertNotEqual(text_identity('@a.b')['key'], text_identity('@a_b')['key'])
        self.assertNotEqual(text_identity('抖音号: alice')['key'], text_identity('快手号: alice')['key'])
        self.assertEqual(text_identity('抖音号：alice')['key'], text_identity('抖音号:alice')['key'])
        self.assertEqual(text_identity('转载频道')['kind'], 'text')
        self.assertIsNone(text_identity('00:12'))

    def test_creator_urls_and_repost_handles_are_accounts_not_verified_people(self):
        for text, platform, token in [('OnlyFans.com/papaxmama', 'OnlyFans', 'papaxmama'),
                                     ('t.me/MroHome', 'Telegram', 'MroHome'),
                                     ('T.ME/COSDHZ', 'Telegram', 'COSDHZ'),
                                     ('TG@ysjcc', 'Telegram', 'ysjcc'),
                                     ('onlyfans@cocopie0218', 'OnlyFans', 'cocopie0218'),
                                     ('X:@yuumeilyn', 'X', 'yuumeilyn'),
                                     ('X=@ne__6i', 'X', 'ne__6i'),
                                     ('推特 @alice_x', 'X', 'alice_x'),
                                     ('https://myfans.jp/secret_japan', 'MyFans', 'secret_japan'),
                                     ('candfans.jp/creator_1', 'CandFans', 'creator_1'),
                                     ('作者 @creator_99', 'unknown', '@creator_99'),
                                     ('ig: @yuumei_daily', 'Instagram', 'yuumei_daily'),
                                     ('patreon.com/laurus0711', 'Patreon', 'laurus0711')]:
            identity = text_identity(text)
            self.assertEqual((identity['platform'], identity['token'], identity['kind']), (platform, token, 'account'))
        self.assertEqual(text_identity('ooyq@aas.com/papaxmama')['kind'], 'text')

    def test_case_insensitive_vote_merge_and_faint_three_frame_threshold(self):
        def observed(text, frame, score):
            return dict(text=text, frame=frame, score=score, timestamp=frame, evidence='example.jpg')
        # Case variants merge votes while keeping highest-scoring casing
        merged = aggregate([observed('Comerzz', 0, .82), observed('ComerZz', 1, .94)])
        self.assertEqual(len(merged), 1)
        self.assertEqual((merged[0]['token'], merged[0]['frames']), ('ComerZz', 2))
        # Faint 0.50-0.59 detections require 3 frames; 2 faint frames or <0.50 stay rejected
        self.assertEqual(aggregate([observed('@faint', 0, .54), observed('@faint', 1, .56)]), [])
        self.assertEqual(aggregate([observed('@too_low', 0, .45), observed('@too_low', 1, .45), observed('@too_low', 2, .45)]), [])
        promoted = aggregate([observed('@faint', 0, .54), observed('@faint', 1, .56), observed('@faint', 2, .55)])
        self.assertEqual(len(promoted), 1)
        self.assertEqual(promoted[0]['frames'], 3)

    def test_sampling_covers_video_and_rejects_invalid_duration(self):
        samples = sample_times(100)
        self.assertEqual(len(samples), 8)
        self.assertLess(samples[0], 5)
        self.assertGreater(samples[-1], 90)
        self.assertTrue(all(0 <= t < .03 for t in sample_times(.03)))
        for duration in (0, -1, float('inf'), float('nan')):
            with self.assertRaises(ValueError):
                sample_times(duration)

    def test_file_containment_and_fingerprint(self):
        with tempfile.TemporaryDirectory() as temp:
            root = Path(temp)
            media = root / 'media'
            media.mkdir()
            video = media / 'one.mp4'
            video.write_bytes(b'video')
            item = fingerprint(video)
            self.assertEqual(validate_source(item, media), video)
            video.write_bytes(b'replacement')
            with self.assertRaises(ValueError):
                validate_source(item, media)
            outside = root / 'outside.mp4'
            outside.write_bytes(b'other')
            link = media / 'link.mp4'
            link.symlink_to(outside)
            with self.assertRaises(ValueError):
                validate_source(fingerprint(link), media)
            organized = media / 'pikpak/creators/A/video.mp4'
            organized.parent.mkdir(parents=True)
            organized.write_bytes(b'video')
            with self.assertRaises(ValueError):
                validate_source(fingerprint(organized), media)
            channel = media / 'pikpak/channels/MarioBase/video.mp4'
            channel.parent.mkdir(parents=True)
            channel.write_bytes(b'video')
            with self.assertRaises(ValueError):
                validate_source(fingerprint(channel), media)

    def test_legacy_job_cannot_publish_even_without_native_environment(self):
        from maintenance.watermark_worker import publish
        with tempfile.TemporaryDirectory(prefix='face-watermark-fixture-') as temp:
            root=Path(temp);directory=root/'watermarks';directory.mkdir()
            with patch.dict('os.environ', {}, clear=True):
                with self.assertRaisesRegex(RuntimeError, '已退役'):
                    process_job({'id':'retired'},directory,root)
                with self.assertRaisesRegex(RuntimeError, '原生协调器'):
                    publish(directory/'results.json',{})
            self.assertEqual(list(directory.iterdir()), [])

    @unittest.skipUnless(find_spec('PIL'), 'Pillow needed for frame extraction regression')
    def test_empty_ffmpeg_output_cannot_reuse_previous_frame(self):
        from PIL import Image
        with tempfile.TemporaryDirectory() as temp:
            root = Path(temp)
            video = root / 'one.mp4'
            video.write_bytes(b'video')
            calls = []
            def run(command, **kwargs):
                if command[0] == 'ffprobe':
                    return SimpleNamespace(stdout='{"format":{"duration":3}}')
                calls.append(command)
                if len(calls) == 1:
                    Image.new('RGB', (120, 90)).save(command[-1])
                return SimpleNamespace(returncode=0)
            engine = SimpleNamespace(recognize=lambda image: [])
            with patch('maintenance.watermark_worker.subprocess.run', side_effect=run):
                with self.assertRaisesRegex(ValueError, '有效视频帧不足'):
                    scan_video(dict(fingerprint(video), vid='one'), root, root, engine, 'job')

    @unittest.skipUnless(find_spec('PIL'), 'Pillow needed for contrast fallback test')
    def test_scan_video_contrast_fallback_recovers_faint_watermarks(self):
        from PIL import Image, ImageStat
        with tempfile.TemporaryDirectory() as temp:
            root = Path(temp)
            video = root / 'faint.mp4'
            video.write_bytes(b'video')
            def run(command, **kwargs):
                if command[0] == 'ffprobe':
                    return SimpleNamespace(stdout='{"format":{"duration":10}}')
                img = Image.new('RGB', (160, 120), (120, 120, 120))
                img.putpixel((10, 10), (200, 200, 200))
                img.save(command[-1])
                return SimpleNamespace(returncode=0)
            def recognize(image):
                # Non-enhanced image has low contrast (min 120 -> max 200); autocontrast stretches pixels to 0..255
                extrema = ImageStat.Stat(image).extrema
                if extrema[0][0] == 0:
                    return [dict(text='myfans.jp/faint_star', score=0.72, box=[5, 5, 60, 25])]
                return []
            engine = SimpleNamespace(recognize=recognize)
            with patch('maintenance.watermark_worker.subprocess.run', side_effect=run):
                res = scan_video(dict(fingerprint(video), vid='faint'), root, root, engine, 'job-faint')
            self.assertEqual(res['sampled_frames'], 8)
            self.assertEqual(len(res['candidates']), 1)
            self.assertEqual((res['candidates'][0]['platform'], res['candidates'][0]['token']), ('MyFans', 'faint_star'))

    def test_recovers_truncated_urls_prefixed_handles_and_suppresses_telegram_typos(self):
        expected_accounts = [
            ('sly.comAyame', 'Fansly', 'Ayame'),
            ('com/Ayame', 'unknown', 'Ayame'),
            ('ns.com/milkimind', 'OnlyFans', 'milkimind'),
            ('nsly.com/meehutao', 'Fansly', 'meehutao'),
            ('OnlyFans:com/demifairytw', 'OnlyFans', 'demifairytw'),
            ('https://myfansjp/ne_6i', 'MyFans', 'ne_6i'),
            ('https://myfans,jp/ne_6i', 'MyFans', 'ne_6i'),
            ('umate.me/Minimmm2006', 'Umate', 'Minimmm2006'),
            ('twi@kicoQAQ', 'X', 'kicoQAQ'),
            ('tw@ill', 'X', 'ill'),
            ('推特/iNS:@FortuneCutieoo', 'Instagram', 'FortuneCutieoo'),
            ('推特搜小号[@FortuneCutie01]', 'unknown', '@FortuneCutie01'),
            ('メインX→@marin_shibuki', 'unknown', '@marin_shibuki'),
            ('X:SLEEPSBG', 'X', 'SLEEPSBG'),
            ('X·SLEEPSBG', 'X', 'SLEEPSBG'),
            ('X.SLEEPSBG', 'X', 'SLEEPSBG'),
            ('X:kkyyds98', 'X', 'kkyyds98'),
            ('X:深情小K', 'X', '深情小K'),
        ]
        for text, platform, token in expected_accounts:
            identity = text_identity(text)
            self.assertIsNotNone(identity, text)
            self.assertEqual((identity['platform'], identity['token'], identity['kind']), (platform, token, 'account'), text)

        for tg_text in ('电报:tme/ldxs12', '电报:tmeldxs12', 't.mefdianzinvyou999', '唯一电报号ququ2003'):
            identity = text_identity(tg_text)
            self.assertIsNotNone(identity, tg_text)
            self.assertEqual(identity['platform'], 'Telegram', tg_text)
            self.assertNotEqual((identity['kind'], identity['platform']), ('account', 'unknown'), tg_text)

        for non_account in (
            'ooyq@aas.com/papaxmama',
            'InshOt',
            'sifangds.com',
            'https://19tv.tv',
            'X: The',
            'X:kkyyds9日',
            'X:PIC',
            'https://myfansjp/ne',
            'X&Twitter',
        ):
            identity = text_identity(non_account)
            if identity is not None:
                self.assertEqual(identity['kind'], 'text', non_account)

    def test_nlyfans_linktree_and_multi_platform_colon_rules_and_guards(self):
        nly = text_identity('nlyfans.com/hanimepuppi')
        full = text_identity('onlyfans.com/hanimepuppi')
        self.assertEqual((nly['kind'], nly['platform'], nly['token']), ('account', 'OnlyFans', 'hanimepuppi'))
        self.assertEqual(nly['key'], full['key'])

        bare_of = text_identity('OnlyFans.com/')
        self.assertIsNotNone(bare_of)
        self.assertEqual(bare_of['kind'], 'text')

        for raw, expected_platform, expected_token in [
            ('linktr.ee/PicoPuppy', 'Linktree', 'PicoPuppy'),
            ('inktr.ee/PicoPuppy', 'Linktree', 'PicoPuppy'),
            ('linktree/PicoPuppy', 'Linktree', 'PicoPuppy'),
            ('https://Linktr.ee/dognine', 'Linktree', 'dognine'),
            ('FANSLY/OF/UMATE:demifairytw', 'unknown', 'demifairytw'),
        ]:
            ident = text_identity(raw)
            self.assertIsNotNone(ident, raw)
            self.assertEqual((ident['kind'], ident['platform'], ident['token']), ('account', expected_platform, expected_token), raw)

        # Explicitly exclude short generic y.com/ suffix and generic colons/stopwords
        for non_account in ('y.com/npxvip', 'Plain:text', 'OF/X: the video', 'OF/X:video', '16/9:1080p'):
            ident = text_identity(non_account)
            self.assertIsNotNone(ident, non_account)
            self.assertEqual(ident['kind'], 'text', non_account)

        tg_combo = text_identity('OF/TG:yijiqwq')
        self.assertEqual((tg_combo['kind'], tg_combo['platform'], tg_combo['token']), ('account', 'Telegram', 'yijiqwq'))


if __name__ == '__main__':
    unittest.main()
