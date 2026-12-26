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
