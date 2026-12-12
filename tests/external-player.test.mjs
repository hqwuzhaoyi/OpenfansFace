import { test } from 'node:test'
import assert from 'node:assert/strict'
import {
  buildExternalPlayerLinks,
  copyTextToClipboard,
  normalizeVideoApiPath,
  shouldOpenManualStreamCopy,
  strictEncodeURIComponent,
} from '../lib/external-player.ts'

function withBrowserGlobals(overrides, fn) {
  const prevWindow = globalThis.window
  const prevNavigator = globalThis.navigator
  const prevDocument = globalThis.document
  const prevHTMLElement = globalThis.HTMLElement

  class FakeHTMLElement {
    constructor() {
      this.isConnected = true
      this.style = { cssText: '' }
      this.attributes = new Map()
      this.focused = false
    }
    setAttribute(key, value) {
      this.attributes.set(key, String(value))
    }
    focus() {
      this.focused = true
    }
    closest() {
      return null
    }
  }

  Object.defineProperty(globalThis, 'HTMLElement', { value: FakeHTMLElement, configurable: true })
  Object.defineProperty(globalThis, 'window', { value: overrides.window, configurable: true })
  Object.defineProperty(globalThis, 'navigator', { value: overrides.navigator, configurable: true })
  Object.defineProperty(globalThis, 'document', {
    value: overrides.document?.(FakeHTMLElement),
    configurable: true,
  })

  return Promise.resolve()
    .then(fn)
    .finally(() => {
      Object.defineProperty(globalThis, 'window', { value: prevWindow, configurable: true })
      Object.defineProperty(globalThis, 'navigator', { value: prevNavigator, configurable: true })
      Object.defineProperty(globalThis, 'document', { value: prevDocument, configurable: true })
      Object.defineProperty(globalThis, 'HTMLElement', { value: prevHTMLElement, configurable: true })
    })
}

test('buildExternalPlayerLinks generates IINA weblink and encodes special characters', () => {
  const rawSrc = "/api/video?p=%2Fmedia%2F%E6%B5%8B%E8%AF%95%2Fclip%20(1)'!.mp4"
  const links = buildExternalPlayerLinks(rawSrc, "clip (1)'!.mp4", 'http://192.168.2.164:8919')
  const expectedPath = normalizeVideoApiPath(rawSrc, "clip (1)'!.mp4")
  const expectedStreamUrl = `http://192.168.2.164:8919${expectedPath}`
  const encodedStream = strictEncodeURIComponent(expectedStreamUrl)

  assert.equal(links.streamUrl, expectedStreamUrl)
  assert.equal(links.iina, `iina://weblink?url=${encodedStream}`)
  assert.equal(links.infuse, `infuse://x-callback-url/play?url=${encodedStream}`)
  assert.equal(links.nplayer, `nplayer-${expectedStreamUrl}`)
  assert.equal(links.senplayer, `senplayer://x-callback-url/play?url=${encodedStream}`)
  assert.ok(!links.iina.includes('(') && !links.iina.includes(')') && !links.iina.includes("'"))
})

test('copyTextToClipboard succeeds via Clipboard API in secure context without opening manual box', async () => {
  const writes = []
  await withBrowserGlobals(
    {
      window: { isSecureContext: true },
      navigator: {
        clipboard: {
          async writeText(value) {
            writes.push(value)
          },
        },
      },
      document: () => ({}),
    },
    async () => {
      const result = await copyTextToClipboard('https://example.com/api/video/test.mp4?p=1')
      assert.deepEqual(result, { ok: true, method: 'clipboard', secureContext: true })
      assert.equal(shouldOpenManualStreamCopy(result), false)
      assert.deepEqual(writes, ['https://example.com/api/video/test.mp4?p=1'])
    }
  )
})

test('copyTextToClipboard reports failure and opens manual box when Clipboard API rejects and execCommand fails', async () => {
  await withBrowserGlobals(
    {
      window: { isSecureContext: true },
      navigator: {
        clipboard: {
          async writeText() {
            throw new Error('NotAllowedError')
          },
        },
      },
      document: FakeHTMLElement => {
        const host = new FakeHTMLElement()
        let appended = null
        return {
          activeElement: null,
          fullscreenElement: null,
          body: {
            appendChild(node) {
              appended = node
            },
          },
          createElement() {
            const el = new FakeHTMLElement()
            el.select = () => {}
            el.setSelectionRange = () => {}
            el.remove = () => {
              appended = null
            }
            return el
          },
          execCommand() {
            assert.ok(appended)
            return false
          },
          host,
        }
      },
    },
    async () => {
      const result = await copyTextToClipboard('https://example.com/api/video/test.mp4?p=1')
      assert.deepEqual(result, { ok: false, method: 'none', secureContext: true })
      assert.equal(shouldOpenManualStreamCopy(result), true)
    }
  )
})

test('copyTextToClipboard falls back to execCommand in non-HTTPS context and always requests manual box', async () => {
  for (const execResult of [true, false]) {
    let copiedText = ''
    let removed = false
    await withBrowserGlobals(
      {
        window: { isSecureContext: false },
        navigator: {},
        document: FakeHTMLElement => {
          const trigger = new FakeHTMLElement()
          let node = null
          return {
            activeElement: trigger,
            fullscreenElement: null,
            body: {
              appendChild(child) {
                node = child
              },
            },
            createElement(tag) {
              assert.equal(tag, 'textarea')
              const el = new FakeHTMLElement()
              el.value = ''
              el.select = () => {
                copiedText = el.value
              }
              el.setSelectionRange = (start, end) => {
                assert.equal(start, 0)
                assert.equal(end, el.value.length)
              }
              el.remove = () => {
                removed = true
              }
              return el
            },
            execCommand(cmd) {
              assert.equal(cmd, 'copy')
              assert.ok(node)
              return execResult
            },
          }
        },
      },
      async () => {
        const result = await copyTextToClipboard('http://192.168.2.164:8919/api/video/clip.mp4?p=%2Ftmp%2Fclip.mp4')
        assert.equal(copiedText, 'http://192.168.2.164:8919/api/video/clip.mp4?p=%2Ftmp%2Fclip.mp4')
        assert.equal(removed, true)
        assert.deepEqual(result, {
          ok: execResult,
          method: execResult ? 'execCommand' : 'none',
          secureContext: false,
        })
        assert.equal(shouldOpenManualStreamCopy(result), true)
      }
    )
  }
})
