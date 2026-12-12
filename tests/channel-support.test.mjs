import { test } from 'node:test'
import assert from 'node:assert/strict'
import { channelFolder, creatorFolder } from '../lib/source-resolution.ts'
import {
  isRememberableWatermark,
  pickRuleCandidates,
  pickUnmatchedAccountRules,
} from '../lib/person-picker-model.ts'
import { peachPersonHref } from '../lib/person-peach-model.ts'
import { groupBatches } from '../lib/review-batches.ts'
import { watermarkSuggestion } from '../lib/watermark-model.ts'

test('channelFolder and creatorFolder stay strictly partitioned', () => {
  assert.equal(channelFolder('/media2/pikpak/channels/MarioBase/clip.mp4', '/media2'), 'MarioBase')
  assert.equal(creatorFolder('/media2/pikpak/channels/MarioBase/clip.mp4', '/media2'), null)
  assert.equal(channelFolder('/media2/pikpak/creators/Alice/clip.mp4', '/media2'), null)
  assert.equal(creatorFolder('/media2/pikpak/creators/Alice/clip.mp4', '/media2'), 'Alice')
})

test('Telegram channel watermarks are rememberable only in channel mode', () => {
  const tgMark = {
    key: 'a'.repeat(64),
    kind: 'account',
    platform: 'Telegram',
    token: 'MarioBase',
    text: 't.me/MarioBase',
    frames: 3,
  }
  assert.equal(isRememberableWatermark(tgMark, [tgMark], 'creator'), false)
  assert.equal(isRememberableWatermark(tgMark, [tgMark], 'channel'), true)

  const fakeTask = {
    vid: 'vid-1',
    name: 'clip.mp4',
    path: '/media/clip.mp4',
    size: 100,
    mtime_ns: '1',
    manual: 0,
    deferred: 0,
    note: '',
    review_token: 'tok',
    data: {
      kind: 'none',
      candidates: [],
      watermark: { status: 'done', candidates: [tgMark] },
    },
  }
  const channelMatches = pickRuleCandidates([tgMark], { name: 'MarioBase' }, [tgMark], [fakeTask], 'channel')
  assert.deepEqual(channelMatches.map(m => m.key), [tgMark.key])
  assert.deepEqual(pickRuleCandidates([tgMark], { name: 'MarioBase' }, [tgMark], [fakeTask], 'creator'), [])

  const unmatched = pickUnmatchedAccountRules([tgMark], { name: 'OtherChannel' }, [tgMark], [fakeTask], new Set(), 'channel')
  assert.deepEqual(unmatched.map(m => m.key), [tgMark.key])
  assert.deepEqual(pickUnmatchedAccountRules([tgMark], { name: 'OtherChannel' }, [tgMark], [fakeTask], new Set(), 'creator'), [])
})

test('peachPersonHref resolves creators vs studios by target kind', () => {
  assert.equal(
    peachPersonHref('42', null, 'http://192.168.2.127:8919', 'creator'),
    'http://192.168.2.127:8900/creators/42',
  )
  assert.equal(
    peachPersonHref('42', null, 'http://192.168.2.127:8919', 'channel'),
    'http://192.168.2.127:8900/studios/42',
  )
  assert.equal(
    peachPersonHref('42', 'https://peach.example/app', 'http://localhost:3000', 'studio'),
    'https://peach.example/app/studios/42',
  )
})

test('groupBatches keeps creator and channel batches separate even with matching names', () => {
  const rows = [
    { vid: 'v1', name: 'a.mp4', creator: 'MarioBase', target_kind: 'creator', at: '2026-12-12T10:00:00Z', status: 'ok' },
    { vid: 'v2', name: 'b.mp4', creator: 'MarioBase', target_kind: 'channel', at: '2026-12-12T10:00:00Z', status: 'ok' },
  ]
  const batches = groupBatches(rows)
  assert.equal(batches.length, 2)
  assert.deepEqual(
    batches.map(b => `${b.target_kind}:${b.creator}`).sort(),
    ['channel:MarioBase', 'creator:MarioBase'],
  )
})

test('watermarkSuggestion sets suggested_kind only for channel mappings', () => {
  const key = 'c'.repeat(64)
  const cand = { key, text: 't.me/MarioBase', token: 'MarioBase', platform: 'Telegram', kind: 'account', frames: 3, score: 0.9, timestamp: 1.0, evidence: '' }
  const channelResult = watermarkSuggestion([cand], { [key]: { key, text: 't.me/MarioBase', token: 'MarioBase', platform: 'Telegram', kind: 'channel', creator: 'MarioBase', confirmed_at: '2026-12-12' } }, [])
  assert.deepEqual(channelResult, { suggested_creator: 'MarioBase', suggested_kind: 'channel', conflict: false })

  const personResult = watermarkSuggestion([cand], { [key]: { key, text: '@Alice', token: 'Alice', platform: 'X', kind: 'person', creator: 'Alice', confirmed_at: '2026-12-12' } }, [])
  assert.deepEqual(personResult, { suggested_creator: 'Alice', conflict: false })
})
