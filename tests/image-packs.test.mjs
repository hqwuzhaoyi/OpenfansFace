import test from 'node:test'
import assert from 'node:assert/strict'
import { companionSummary, packEnvelope } from '../lib/image-packs.ts'

test('video-only receipts stay quiet', () => {
  assert.equal(companionSummary(), '')
  assert.equal(companionSummary({ moved: 0, held: 0 }), '')
  assert.equal(companionSummary({ moved: 2, held: 1 }), '随行 2 件 · 保留 1 件')
  assert.equal(companionSummary({ moved: 0, held: 1 }), '保留 1 件')
})

test('image pack requests require a sealed apply and cannot inject moves', () => {
  const body = {
    id: crypto.randomUUID(),
    kind: 'creator',
    person: 'Fixture',
    dir: 'inbox/set',
    version: 'inventory',
    mode: 'preview',
  }
  const preview = packEnvelope({ ...body, files: [{ src: 'other' }], action: 'clear-staging' })
  assert.equal(preview.request.action, 'image-pack')
  assert.equal(preview.request.files, undefined)
  assert.equal(packEnvelope({ ...body, mode: 'apply' }), null)
  for (const dir of ['inbox/../other', '/other', 'inbox/.hidden', 'inbox/../creators']) {
    assert.equal(packEnvelope({ ...body, dir }), null)
  }
  assert.deepEqual(packEnvelope({ ...body, mode: 'apply', preview: 'seal' }), {
    ...preview,
    mode: 'apply',
    version: 'seal',
  })
})

test('LAN HTTP image pack submission uses the operation ID fallback', async () => {
  const { generateOperationId } = await import('../lib/operations-client.ts')
  const original = Object.getOwnPropertyDescriptor(globalThis, 'crypto')
  const getRandomValues = crypto.getRandomValues.bind(crypto)
  try {
    Object.defineProperty(globalThis, 'crypto', { configurable: true, value: { getRandomValues } })
    const id = generateOperationId()
    assert.match(id, /^[0-9a-f]{8}-[0-9a-f]{4}-4[0-9a-f]{3}-[89ab][0-9a-f]{3}-[0-9a-f]{12}$/)
    const preview = packEnvelope({ mode: 'preview', id, dir: 'inbox/set', version: 'v', kind: 'stage', person: '' })
    assert.equal(preview.request.id, id)
  } finally {
    Object.defineProperty(globalThis, 'crypto', original)
  }
})
