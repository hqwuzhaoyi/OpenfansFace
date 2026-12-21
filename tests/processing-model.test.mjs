import { test } from 'node:test'
import assert from 'node:assert/strict'
import { filenameSuggestion, groupReviewTasks, isTrustedCandidateName, isTrustedSuggestedGroup, reviewGroup, UNTRUSTED_CATALOG_TEXT_DETAIL_PREFIX } from '../lib/processing-model.ts'

test('a video with several identities is counted once in conflicts, never once per candidate', () => {
  const rows = [
    { vid: 'a', manual: 0, data: { kind: 'suggested', suggested: 'Alice' } },
    { vid: 'b', manual: 0, data: { kind: 'conflict', candidates: [{name:'Alice'},{name:'Bob'}] } },
    { vid: 'c', manual: 0, data: { kind: 'none' } },
    { vid: 'd', manual: 1, data: { kind: 'suggested', suggested: 'Bob' } },
  ]
  const groups = groupReviewTasks(rows)
  assert.equal(groups.reduce((n,g) => n+g.count, 0), 4)
  assert.equal(groups.find(g => g.key === 'conflict').count, 1)
  assert.equal(reviewGroup(rows[3]).key, 'person:Bob')
})

test('face similarity groups use raw most common parent folder name without hash', () => {
  const rows = [
    { vid: 'a1', path: '/mnt/media2/pikpak/My Telegram/From-摸鱼评论区-AgADrBMAAistyVU/1.mov', manual: 0, data: { kind: 'none', face: { unknown_group: '0bdabbf147fdb8bf' } } },
    { vid: 'a2', path: '/mnt/media2/pikpak/My Telegram/From-异世界摸鱼协会-AgADWxAAAsZGyFU/2.mov', manual: 0, data: { kind: 'none', face: { unknown_group: '0bdabbf147fdb8bf' } } },
    { vid: 'a3', path: '/mnt/media2/pikpak/My Telegram/From-摸鱼评论区-AgADrBMAAistyVU/3.mov', manual: 0, data: { kind: 'none', face: { unknown_group: '0bdabbf147fdb8bf' } } },
    { vid: 'b1', path: 'alone.mp4', manual: 0, data: { kind: 'none', face: { unknown_group: 'bare0001' } } },
  ]
  const groups = groupReviewTasks(rows)
  assert.equal(groups.find(g => g.key === 'face:0bdabbf147fdb8bf').label, 'From-摸鱼评论区-AgADrBMAAistyVU')
  assert.equal(groups.find(g => g.key === 'face:bare0001').label, '未命名相似组')
})

test('conflict groups promote shared watermark and top-2 pair subgroups (>=2) and fall back singletons to 其他冲突', () => {
  const rows = [
    { vid: 'w1', manual: 0, data: { kind: 'conflict', candidates: [{ name: 'YIZHIDINGMEI777', sources: ['watermark'] }, { name: 'dyytk', sources: ['watermark'] }] } },
    { vid: 'w2', manual: 0, data: { kind: 'conflict', candidates: [{ name: 'YIZHIDINGMEI777', sources: ['watermark'] }, { name: 'DINGMEI777', sources: ['watermark'] }] } },
    { vid: 'p1', manual: 0, data: { kind: 'conflict', candidates: [{ name: 'yuumeilyn', sources: ['face'] }, { name: 'rercardo999', sources: ['face'] }] } },
    { vid: 'p2', manual: 0, data: { kind: 'conflict', candidates: [{ name: 'rercardo999', sources: ['face'] }, { name: 'yuumeilyn', sources: ['face'] }, { name: '야살 Yasal', sources: ['face'] }] } },
    { vid: 'solo', manual: 0, data: { kind: 'conflict', candidates: [{ name: 'SoloA', sources: ['face'] }, { name: 'SoloB', sources: ['face'] }] } },
  ]
  const groups = groupReviewTasks(rows)
  assert.deepEqual(
    groups.map(g => ({ key: g.key, label: g.label, count: g.count })),
    [
      { key: 'conflict:wm:yizhidingmei777', label: '水印 · YIZHIDINGMEI777', count: 2 },
      { key: 'conflict:pair:rercardo999|yuumeilyn', label: 'rercardo999 / yuumeilyn', count: 2 },
      { key: 'conflict', label: '其他冲突', count: 1 },
    ],
  )
})

test('trusted suggested group check permits existing people or confirmed watermarks, blocks raw unconfirmed handles', () => {
  const existing = new Set(['Alice'])
  const confirmedRow = {
    vid: 'c1',
    manual: 0,
    data: {
      kind: 'suggested',
      suggested: 'ConfirmedNew',
      candidates: [{ name: 'ConfirmedNew', sources: ['watermark'], evidence: [{ source: 'watermark', confirmed: true, key: 'k1' }] }],
    },
  }
  const rawHandleRow = {
    vid: 'u1',
    manual: 0,
    data: {
      kind: 'suggested',
      suggested: 'raw_ocr_handle',
      candidates: [{ name: 'raw_ocr_handle', sources: ['watermark'], evidence: [{ source: 'watermark', confirmed: false, key: 'k2' }] }],
    },
  }
  assert.equal(isTrustedCandidateName('Alice', [rawHandleRow], existing), true)
  assert.equal(isTrustedCandidateName('ConfirmedNew', [confirmedRow], new Set()), true)
  assert.equal(isTrustedCandidateName('raw_ocr_handle', [rawHandleRow], existing), false)

  assert.equal(isTrustedSuggestedGroup({ key: 'person:Alice', label: 'Alice', kind: 'suggested' }, [rawHandleRow], existing), true)
  assert.equal(isTrustedSuggestedGroup({ key: 'person:ConfirmedNew', label: 'ConfirmedNew', kind: 'suggested' }, [confirmedRow], new Set()), true)
  assert.equal(isTrustedSuggestedGroup({ key: 'person:raw_ocr_handle', label: 'raw_ocr_handle', kind: 'suggested' }, [rawHandleRow], existing), false)
  assert.equal(isTrustedSuggestedGroup({ key: 'conflict', label: '证据冲突', kind: 'conflict' }, [confirmedRow], existing), false)
})

test('restricted unconfirmed watermarks and structured filename clues never auto-trust even for existing people', () => {
  const existing = new Set(['demifairytw', 'しん', 'hanimepuppi'])
  const demiMultiPlatRow = {
    vid: 'v-demi',
    manual: 0,
    data: {
      kind: 'suggested',
      suggested: 'demifairytw',
      candidates: [
        {
          name: 'demifairytw',
          sources: ['watermark'],
          evidence: [{ name: 'demifairytw', source: 'watermark', confirmed: false, key: 'k-demi', detail: '账号尚未确认：FANSLY/OF/UMATE:demifairytw' }],
        },
      ],
      watermark: {
        candidates: [{ key: 'k-demi', text: 'FANSLY/OF/UMATE:demifairytw', token: 'FANSLY/OF/UMATE:demifairytw', platform: 'unknown', kind: 'text', frames: 4 }],
      },
    },
  }
  const hanimeRow = {
    vid: 'v-hani',
    manual: 0,
    data: {
      kind: 'suggested',
      suggested: 'hanimepuppi',
      candidates: [
        {
          name: 'hanimepuppi',
          sources: ['folder', 'watermark'],
          evidence: [
            { name: 'hanimepuppi', source: 'folder', detail: '搬运模板文件名作者' },
            { name: 'hanimepuppi', source: 'watermark', confirmed: false, key: 'k-hani', detail: '账号尚未确认：nlyfans.com/hanimepuppi' },
          ],
        },
      ],
      watermark: {
        candidates: [{ key: 'k-hani', text: 'nlyfans.com/hanimepuppi', token: 'nlyfans.com/hanimepuppi', platform: 'unknown', kind: 'text', frames: 6 }],
      },
    },
  }
  const myfansRow = {
    vid: 'v-shin',
    manual: 0,
    data: {
      kind: 'suggested',
      suggested: 'しん',
      candidates: [
        {
          name: 'しん',
          sources: ['folder'],
          evidence: [{ name: 'しん', source: 'folder', detail: 'MyFans 文件名作者' }],
        },
      ],
    },
  }
  assert.equal(isTrustedSuggestedGroup({ key: 'person:demifairytw', label: 'demifairytw', kind: 'suggested' }, [demiMultiPlatRow], existing), false)
  assert.equal(isTrustedSuggestedGroup({ key: 'person:hanimepuppi', label: 'hanimepuppi', kind: 'suggested' }, [hanimeRow], existing), false)
  assert.equal(isTrustedSuggestedGroup({ key: 'person:しん', label: 'しん', kind: 'suggested' }, [myfansRow], existing), false)

  // Once a face match or confirmed watermark also backs the existing person, auto-trust is permitted.
  const demiWithFaceRow = {
    ...demiMultiPlatRow,
    data: {
      ...demiMultiPlatRow.data,
      candidates: [
        {
          name: 'demifairytw',
          sources: ['watermark', 'face'],
          evidence: [
            ...demiMultiPlatRow.data.candidates[0].evidence,
            { name: 'demifairytw', source: 'face', score: 0.85, support: 4, detail: '人脸匹配' },
          ],
        },
      ],
    },
  }
  assert.equal(isTrustedSuggestedGroup({ key: 'person:demifairytw', label: 'demifairytw', kind: 'suggested' }, [demiWithFaceRow], existing), true)
})

test('active-catalog text-only candidates remain untrusted while face+catalog stays trusted', () => {
  const existing = new Set(['VERONICA0804', 'demifairytw'])
  const catalogTextOnly = {
    vid: 'cat-text-only',
    manual: 0,
    data: {
      kind: 'suggested',
      suggested: 'VERONICA0804',
      watermark: {
        candidates: [
          { key: 'k_ver', text: 'VERONICA0804', token: 'VERONICA0804', platform: 'unknown', kind: 'text', frames: 3 },
        ],
      },
      candidates: [
        {
          name: 'VERONICA0804',
          sources: ['watermark'],
          evidence: [
            {
              key: 'k_ver',
              source: 'watermark',
              confirmed: false,
              detail: `${UNTRUSTED_CATALOG_TEXT_DETAIL_PREFIX}VERONICA0804`,
            },
          ],
        },
      ],
    },
  }
  assert.equal(isTrustedCandidateName('VERONICA0804', [catalogTextOnly], existing, 'creator'), false)
  assert.equal(
    isTrustedSuggestedGroup(
      { key: 'person:VERONICA0804', label: 'VERONICA0804', kind: 'suggested' },
      [catalogTextOnly],
      existing,
    ),
    false,
  )

  const catalogPlusFace = {
    vid: 'cat-plus-face',
    manual: 0,
    data: {
      kind: 'suggested',
      suggested: 'VERONICA0804',
      watermark: {
        candidates: [
          { key: 'k_ver', text: 'VERONICA0804', token: 'VERONICA0804', platform: 'unknown', kind: 'text', frames: 3 },
        ],
      },
      candidates: [
        {
          name: 'VERONICA0804',
          sources: ['face', 'watermark'],
          score: 0.72,
          evidence: [
            {
              key: 'k_ver',
              source: 'watermark',
              confirmed: false,
              detail: `${UNTRUSTED_CATALOG_TEXT_DETAIL_PREFIX}VERONICA0804`,
            },
            {
              source: 'face',
              score: 0.72,
            },
          ],
        },
      ],
    },
  }
  assert.equal(isTrustedCandidateName('VERONICA0804', [catalogPlusFace], existing, 'creator'), true)
  assert.equal(
    isTrustedSuggestedGroup(
      { key: 'person:VERONICA0804', label: 'VERONICA0804', kind: 'suggested' },
      [catalogPlusFace],
      existing,
    ),
    true,
  )
})

test('filename evidence can prefill this selection without trusting the whole group', () => {
  const name = 'DreamlikeUwU'
  const evidence = [{ source: 'watermark', confirmed: false, filename_match: true }]
  const task = { data: { kind: 'suggested', suggested: name, candidates: [{ name, evidence }] } }
  assert.equal(filenameSuggestion([task, task]), name)
  assert.equal(filenameSuggestion([task, { data: { kind: 'none' } }]), undefined)
  assert.equal(isTrustedSuggestedGroup(reviewGroup(task), [task], new Set()), false)
  assert.equal(filenameSuggestion([]), undefined)
})
