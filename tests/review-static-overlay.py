"""Run with Playwright and Pillow against a local Next dev server. Media and APIs are mocked."""
import io
import sys
from urllib.parse import urlparse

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
group = dict(key='fixture', label='测试', kind='none', count=len(rows))
payload = dict(counts=dict(all=3, suggested=1, none=2), group=group, groups=[group], total=len(rows),
               rows=rows, page=0, limit=24, waiting=0, online=True, folders=[], focus_missing=False)
jpeg = io.BytesIO()
image = Image.new('L', (360, 240), 128)
ImageDraw.Draw(image).text((28, 90), 'STATIC TEST', fill=240, font_size=42)
image.save(jpeg, format='JPEG')


def intercept(route):
    path = urlparse(route.request.url).path
    if path == '/api/watermarks/evidence':
        requests.append(route.request.url)
        return route.fulfill(body=jpeg.getvalue(), content_type='image/jpeg')
    return route.fulfill(json=payload if path == '/api/review' else dict(persons=[], groups=[], items=[], operations=[]))


with sync_playwright() as playwright:
    browser = playwright.chromium.launch(channel='chrome')
    for width in (1440, 390):
        requests = []
        page = browser.new_page(viewport=dict(width=width, height=900), reduced_motion='reduce')
        page.route('**/api/**', intercept)
        errors = []
        page.on('pageerror', errors.append)
        page.goto(f'http://127.0.0.1:{int(sys.argv[1])}/review')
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
        assert not errors, errors
        page.close()
        print(width, 'passed')
    browser.close()
