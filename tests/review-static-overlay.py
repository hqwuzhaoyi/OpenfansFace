"""Run with Playwright and Pillow against a local Next dev server. Media and APIs are mocked."""
import io
import sys
from urllib.parse import parse_qs, urlparse

from PIL import Image, ImageDraw
from playwright.sync_api import sync_playwright, expect


def row(vid, kind, cached=True):
    watermark = dict(status='done', candidates=[], artifact_attempt='11111111-1111-4111-8111-111111111111')
    if cached:
        watermark['static_overlay'] = dict(version=1, evidence='a'*64+'-01.jpg', effective_n=6,
                                           sampled_times=list(range(6)))
    candidates = [] if kind == 'none' else [dict(name='Alice', sources=['folder'], evidence=[])]
    return dict(vid=vid, path=f'/fixture/{vid}.mp4', name=vid+'.mp4', size=1000, mtime_ns='1', note='',
                data=dict(kind=kind, watermark=watermark, candidates=candidates))


rows = [row('overlay', 'none'), row('suggestion', 'suggested'), row('legacy', 'none', False)]
rows[0]['data']['watermark']['enhanced_hints'] = [
    dict(text='@review_fixture', score=.91, evidence='a'*64+'-02-0.jpg'),
    dict(text='@Review_Fixture', score=.92, evidence='a'*64+'-02-1.jpg'),
]
rows[0]['path'] = '/left/common/overlay.mp4'
rows[1]['path'] = '/right/common/suggestion.mp4'
rows[2]['path'] = '/left/common/legacy.mp4'
for i in (0, 2):
    rows[i].update(stage='review')
    rows[i]['data'].update(face_complete=True, face=dict(face_count=i, matches=[], reference_people=1, thumbs=[]))
group = dict(key='none', label='测试', kind='none', count=len(rows))
payload = dict(counts=dict(all=3, suggested=1, none=2), group=group, groups=[group], total=len(rows),
               folder_stats={'/left/common': dict(total=2, empty=1, unmatched=1),
                             '/right/common': dict(total=1, empty=0, unmatched=0)},
               rows=[rows[0], rows[2], rows[1]], page=0, limit=24, waiting=0, online=True, folders=[], focus_missing=False)
jpeg = io.BytesIO()
image = Image.new('L', (360, 240), 128)
ImageDraw.Draw(image).text((28, 90), 'STATIC TEST', fill=240, font_size=42)
image.save(jpeg, format='JPEG')


def intercept(route):
    path = urlparse(route.request.url).path
    if path == '/api/watermarks/evidence':
        requests.append(route.request.url)
        return route.fulfill(body=jpeg.getvalue(), content_type='image/jpeg')
    if path == '/api/review':
        folder = parse_qs(urlparse(route.request.url).query).get('folder', [''])[0]
        visible = [r for r in payload['rows'] if not folder or r['path'].rsplit('/', 1)[0] == folder]
        return route.fulfill(json=dict(payload, rows=visible, total=len(visible)))
    return route.fulfill(json=dict(stats={}, persons=[], groups=[], items=[], operations=[]))


with sync_playwright() as playwright:
    browser = playwright.chromium.launch(channel='chrome')
    for width in (1440, 390):
        requests = []
        page = browser.new_page(viewport=dict(width=width, height=900), reduced_motion='reduce')
        page.route('**/api/**', intercept)
        errors = []
        page.on('pageerror', errors.append)
        page.goto(f'http://127.0.0.1:{int(sys.argv[1])}/review?group=none')
        toggle = page.get_by_role('button', name='静态叠图')
        expect(toggle).to_have_count(1, timeout=15000)
        expect(page.locator('[data-vid="overlay"]')).to_contain_text('静态叠图')
        expect(toggle).to_have_attribute('aria-expanded', 'false')
        assert not requests
        page.screenshot(path=f'/tmp/fox-{width}-collapsed.png')
        toggle.press('Enter')
        preview = page.get_by_alt_text('静态水印增强叠图')
        expect(preview).to_be_visible()
        preview.evaluate('img => img.decode()')
        assert len(requests) == 1 and 'vid=overlay&key=static-overlay' in requests[0]
        assert preview.bounding_box()['width'] <= width
        expect(page.get_by_text('不计入 OCR', exact=False)).to_be_visible()
        page.screenshot(path=f'/tmp/fox-{width}-expanded.png')
        toggle.press('Space')
        expect(preview).to_have_count(0)
        expect(toggle).to_be_focused()
        expect(page.get_by_text('本批 2 · 未提取有效特征 1 · 已提取未匹配 1')).to_be_visible()
        other = page.get_by_role('checkbox', name='选择 suggestion.mp4')
        other.press('Space')
        expect(other).to_be_checked()
        page.get_by_role('button', name='只复核文件夹 /left/common').press('Enter')
        back = page.get_by_role('button', name='返回全部文件夹')
        expect(back).to_be_focused()
        expect(page.locator('[data-vid="legacy"]')).to_contain_text('已提取人脸特征，未匹配人物')
        expect(page.locator('[data-vid="overlay"]')).to_contain_text('未提取到有效人脸特征')
        expect(other).to_have_count(0)
        expect(page.get_by_role('button', name='清空当前组选择')).to_have_count(0)
        back.press('Enter')
        expect(page.get_by_role('button', name='只复核文件夹 /left/common')).to_be_focused()
        expect(other).to_be_checked()
        hint = page.get_by_role('button', name='增强水印 · 待人工核对')
        expect(hint).to_have_count(1)
        hint.press('Enter')
        expect(page.get_by_text('@review_fixture', exact=True)).to_be_visible()
        crop = page.get_by_alt_text('增强水印裁图')
        expect(crop).to_have_count(1)
        expect(crop).to_be_visible()
        assert crop.evaluate('(img) => img.decode().then(() => img.naturalWidth)') == 360
        assert 'key=enhanced-' in crop.get_attribute('src')
        assert crop.bounding_box()['width'] <= width
        assert page.evaluate('document.documentElement.scrollWidth <= window.innerWidth')
        page.screenshot(path=f'/tmp/wm-816-{width}.png')
        hint.press('Space')
        expect(hint).to_be_focused()
        expect(crop).to_have_count(0)
        expect(other).to_be_checked()
        assert not errors, errors
        page.close()
        print(width, 'passed')
    browser.close()
