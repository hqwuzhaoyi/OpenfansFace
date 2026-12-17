import { test } from 'node:test'
import assert from 'node:assert/strict'
import {
  buildPickerRecommendations,
  collectBatchWatermarkRules,
  confirmedWatermarkKeys,
  extractAccountFromWatermarkText,
  extractAccountHandleFromWatermarkText,
  extractFilenameNameHints,
  findSimilarExistingPeople,
  isRememberableWatermark,
  isSiteNoiseWatermarkText,
  isTelegramTwinMark,
  normalizeWatermarkRuleGroupKey,
  pickOptInTextRules,
  pickRuleCandidates,
  pickUnmatchedAccountRules,
  rankPersonChoices,
  resolveEffectiveWatermarkRule,
  resolveEffectiveWatermarkRules,
  watermarkMatchesPerson,
} from '../lib/person-picker-model.ts'

function makeTask(overrides) {
  return {
    vid: overrides.vid || 'vid-1',
    path: '/mnt/media2/pikpak/My Telegram/test.mp4',
    name: overrides.name || 'test.mp4',
    size: 1000,
    mtime_ns: '100',
    stage: 'review',
    retry_stage: 'face',
    text_attempts: 1,
    face_attempts: 1,
    next_retry: 0,
    priority: 0,
    is_new: 0,
    batch_id: 'b1',
    created_at: 1,
    updated_at: 1,
    manual: 0,
    deferred: 0,
    note: '',
    data: {
      suggested: overrides.suggested ?? null,
      candidates: overrides.candidates || [],
      text_candidates: overrides.text_candidates || [],
      folder: overrides.folder || [],
      watermark: {
        vid: overrides.vid || 'vid-1',
        path: '/mnt/media2/pikpak/My Telegram/test.mp4',
        size: 1000,
        mtime_ns: '100',
        pipeline: 'ocr-v2',
        job_id: 'j1',
        status: 'done',
        checked_at: '2026-11-23T00:00:00Z',
        sampled_frames: 8,
        candidates: overrides.watermark || [],
      },
    },
  }
}

const catalog = [
  { name: 'hime_tsu', rep_thumb: null, aliases: ['Hime', 'onlyhimefans'], recent_at: '2026-11-23T15:51:58Z' },
  { name: 'luna_bunny', rep_thumb: '/thumb?p=luna.jpg', aliases: [] },
  { name: 'LunaAoki', rep_thumb: null, aliases: [] },
  { name: 'kriim_brd', rep_thumb: null, aliases: [] },
  { name: 'saku_j', rep_thumb: null, aliases: [] },
  { name: 'aryminh', rep_thumb: null, aliases: [] },
  { name: 'cocopie0218', rep_thumb: null, aliases: [] },
  { name: 'raikun325', rep_thumb: null, aliases: [] },
  { name: 'unrelated_creator', rep_thumb: null, aliases: [] },
]

test('person:Hime_ recommends hime_tsu via alias and same-video watermark join (Hime_ + Tsu)', () => {
  const task = makeTask({
    suggested: 'Hime_',
    candidates: [
      {
        name: 'Hime_',
        sources: ['watermark'],
        score: null,
        evidence: [
          { name: 'Hime_', source: 'watermark', confirmed: false, detail: '账号尚未确认：fansly.com/Hime_' },
          { name: 'Hime_', source: 'watermark', confirmed: false, detail: '账号尚未确认：fansly.com/Hime' },
        ],
      },
    ],
    text_candidates: [
      { name: 'Hime', source: 'watermark', confirmed: false, detail: '账号尚未确认：fansly.com/Hime' },
      { name: 'Hime_', source: 'watermark', confirmed: false, detail: '账号尚未确认：fansly.com/Hime_' },
    ],
    watermark: [
      { key: 'k1', text: 'fansly.com/Hime', token: 'Hime', platform: 'Fansly', kind: 'account', frames: 6, score: 0.99, timestamp: 1, evidence: 'a.jpg', box: [1183, 988, 1765, 1066] },
      { key: 'k2', text: 'fansly.com/Hime_', token: 'Hime_', platform: 'Fansly', kind: 'account', frames: 3, score: 0.98, timestamp: 2, evidence: 'b.jpg', box: [1179, 981, 1767, 1080] },
      { key: 'k3', text: 'TG@ysjcc', token: 'ysjcc', platform: 'Telegram', kind: 'account', frames: 2, score: 0.98, timestamp: 3, evidence: 'c.jpg', box: [67, 54, 168, 82] },
      { key: 'k4', text: 'Tsu', token: 'Tsu', platform: 'unknown', kind: 'text', frames: 6, score: 0.89, timestamp: 4, evidence: 'd.jpg', box: [1775, 991, 1913, 1064] },
      { key: 'k5', text: 'Hotwife', token: 'Hotwife', platform: 'unknown', kind: 'text', frames: 2, score: 0.94, timestamp: 5, evidence: 'e.jpg', box: [845, 84, 929, 179] },
    ],
  })

  // With alias in catalog
  const withAlias = buildPickerRecommendations([task], catalog, 'Hime_')
  assert.equal(withAlias.related[0]?.name, 'hime_tsu')
  assert.match(withAlias.related[0]?.match_reason || '', /别名命中|文字线索/)
  // Strong existing related person ranks ahead of uncreated direct candidate Hime_
  assert.equal(withAlias.suggestions[0]?.name, 'hime_tsu')
  assert.equal(withAlias.suggestions[1]?.name, 'Hime_')
  assert.equal(withAlias.suggestions[1]?.is_new, true)

  // Even without aliases, Hime_ + Tsu watermark join still matches hime_tsu
  const noAliasCatalog = catalog.map(p => (p.name === 'hime_tsu' ? { ...p, aliases: [] } : p))
  const withoutAlias = buildPickerRecommendations([task], noAliasCatalog, 'Hime_')
  assert.equal(withoutAlias.related[0]?.name, 'hime_tsu')
  assert.match(withoutAlias.related[0]?.match_reason || '', /水印拼接 · Hime_ \+ Tsu/)
  assert.equal(withoutAlias.suggestions[0]?.name, 'hime_tsu')

  // Adjacent watermark join hint is also generated without noisy non-adjacent ones
  assert.ok(withAlias.nameHints.some(h => h.name === 'Hime_Tsu'))
  assert.ok(!withAlias.nameHints.some(h => /Hotwife/.test(h.name) && h.name.includes('_')))
})

test('recalls luna_bunny, kriim_brd, saku_j, aryminh, cocopie0218, and raikun325', () => {
  const lunaTask = makeTask({
    candidates: [{ name: 'luna', sources: ['watermark'], score: null, evidence: [] }],
    watermark: [
      { key: 'l1', text: 'OnlyFans.com/luna', token: 'luna', platform: 'OnlyFans', kind: 'account', frames: 8, score: 0.99, timestamp: 1, evidence: 'l1.jpg', box: [563, 1390, 954, 1430] },
      { key: 'l2', text: 'bunny', token: 'bunny', platform: 'unknown', kind: 'text', frames: 8, score: 0.99, timestamp: 1, evidence: 'l2.jpg', box: [948, 1391, 1075, 1434] },
      { key: 'l3', text: 'luna_bunny', token: 'luna_bunny', platform: 'unknown', kind: 'text', frames: 5, score: 0.95, timestamp: 1, evidence: 'l3.jpg' },
    ],
  })
  const lunaRes = buildPickerRecommendations([lunaTask], catalog, 'luna')
  assert.equal(lunaRes.related[0]?.name, 'luna_bunny')
  assert.equal(lunaRes.suggestions[0]?.name, 'luna_bunny')

  const kriimTask = makeTask({
    candidates: [{ name: 'kriim', sources: ['watermark'], score: null, evidence: [] }],
    watermark: [
      { key: 'k1', text: 'X@kriim', token: 'kriim', platform: 'X', kind: 'account', frames: 2, score: 0.99, timestamp: 1, evidence: 'k1.jpg' },
      { key: 'k2', text: 'brd', token: 'brd', platform: 'unknown', kind: 'text', frames: 4, score: 0.98, timestamp: 1, evidence: 'k2.jpg' },
    ],
  })
  assert.equal(buildPickerRecommendations([kriimTask], catalog).related[0]?.name, 'kriim_brd')

  const sakuTask = makeTask({
    candidates: [{ name: 'sakuj', sources: ['watermark'], score: null, evidence: [] }],
    watermark: [
      { key: 's1', text: 'OnlyFans.com/sakuj', token: 'sakuj', platform: 'OnlyFans', kind: 'account', frames: 3, score: 0.99, timestamp: 1, evidence: 's1.jpg' },
    ],
  })
  const sakuRes = buildPickerRecommendations([sakuTask], catalog)
  assert.equal(sakuRes.related[0]?.name, 'saku_j')
  assert.match(sakuRes.related[0]?.match_reason || '', /去符号一致/)

  const arymiTask = makeTask({
    candidates: [{ name: 'arymi', sources: ['watermark'], score: null, evidence: [] }],
    watermark: [
      { key: 'a1', text: 'OnlyFans.com/arymi', token: 'arymi', platform: 'OnlyFans', kind: 'account', frames: 3, score: 0.99, timestamp: 1, evidence: 'a1.jpg' },
    ],
  })
  assert.ok(buildPickerRecommendations([arymiTask], catalog).related.some(r => r.name === 'aryminh'))

  const cocopTask = makeTask({
    candidates: [{ name: 'cocop', sources: ['watermark'], score: null, evidence: [] }],
    watermark: [
      { key: 'c1', text: 'onlyfans@cocop', token: 'cocop', platform: 'OnlyFans', kind: 'account', frames: 2, score: 0.99, timestamp: 1, evidence: 'c1.jpg' },
      { key: 'c2', text: 'cocopie0218', token: 'cocopie0218', platform: 'unknown', kind: 'text', frames: 2, score: 0.98, timestamp: 1, evidence: 'c2.jpg' },
    ],
  })
  assert.equal(buildPickerRecommendations([cocopTask], catalog).related[0]?.name, 'cocopie0218')

  const raikunTask = makeTask({
    candidates: [{ name: 'raikun3255', sources: ['watermark'], score: null, evidence: [] }],
    watermark: [
      { key: 'r1', text: '@raikun3255', token: '@raikun3255', platform: 'unknown', kind: 'account', frames: 7, score: 0.99, timestamp: 1, evidence: 'r1.jpg' },
    ],
  })
  const raikunRes = buildPickerRecommendations([raikunTask], catalog)
  assert.equal(raikunRes.related[0]?.name, 'raikun325')
  assert.match(raikunRes.related[0]?.match_reason || '', /前缀关联/)
})

test('ignores Telegram watermarks and generic stop words', () => {
    const tgPeople = [
    { name: 'ysjcc', rep_thumb: null },
    { name: 'fansly_official', rep_thumb: null },
  ]
  const task = makeTask({
    watermark: [
      { key: 't1', text: 'TG@ysjcc', token: 'ysjcc', platform: 'Telegram', kind: 'account', frames: 8, score: 0.99, timestamp: 1, evidence: 't1.jpg' },
      { key: 't2', text: 'fansly', token: 'fansly', platform: 'unknown', kind: 'text', frames: 8, score: 0.99, timestamp: 1, evidence: 't2.jpg' },
    ],
  })
  const res = buildPickerRecommendations([task], tgPeople)
  assert.equal(res.related.length, 0)
  assert.equal(res.suggestions.length, 0)
})

test('rankPersonChoices and findSimilarExistingPeople rank symbol-stripped and 1-edit matches', () => {
  assert.equal(rankPersonChoices(catalog, 'Hime')[0]?.name, 'hime_tsu')
  assert.equal(rankPersonChoices(catalog, 'Hime Tsu')[0]?.name, 'hime_tsu')
  assert.equal(rankPersonChoices(catalog, 'sakuj')[0]?.name, 'saku_j')
  assert.equal(rankPersonChoices(catalog, 'raikun3255')[0]?.name, 'raikun325')

  assert.equal(findSimilarExistingPeople(catalog, 'Hime_')[0]?.name, 'hime_tsu')
  assert.equal(findSimilarExistingPeople(catalog, 'sakuj')[0]?.name, 'saku_j')
})

test('promotes face.matches with thumbnails/support ahead of unconfirmed new watermarks and matches watermarks', () => {
  const faceCatalog = [
    ...catalog,
    { name: 'room_103', rep_thumb: '/thumb?p=room103.jpg', aliases: [] },
    { name: '鱼籽储存器', rep_thumb: '/thumb?p=yuzi.jpg', aliases: [] },
  ]
  const conflictTask = {
    ...makeTask({
      candidates: [
        {
          name: 'tpjgdwampd',
          sources: ['watermark'],
          score: null,
          evidence: [{ name: 'tpjgdwampd', source: 'watermark', confirmed: false, detail: '账号尚未确认：Onlyfans.com/tpjgdwampd' }],
        },
      ],
      watermark: [
        { key: 'w1', text: 'Onlyfans.com/tpjgdwampd', token: 'tpjgdwampd', platform: 'OnlyFans', kind: 'account', frames: 3, score: 0.99, timestamp: 1, evidence: 'w1.jpg' },
      ],
    }),
    data: {
      kind: 'conflict',
      suggested: null,
      candidates: [
        {
          name: 'tpjgdwampd',
          sources: ['watermark'],
          score: null,
          evidence: [{ name: 'tpjgdwampd', source: 'watermark', confirmed: false, detail: '账号尚未确认：Onlyfans.com/tpjgdwampd' }],
        },
      ],
      face: {
        face_count: 5,
        thumbs: ['/home/prajna/t0.jpg'],
        cache_reused: true,
        reference_people: 400,
        sampled_frames: 8,
        matches: [
          { name: 'room_103', source: 'face', score: 0.8147, support: 5, thumb: '/home/prajna/m1.jpg', timestamp: 277.663 },
          { name: '鱼籽储存器', source: 'face', score: 0.5146, support: 5, thumb: '/home/prajna/m2.jpg', timestamp: 1244.339 },
        ],
      },
      watermark: {
        vid: 'vid-face',
        path: '/mnt/media2/pikpak/My Telegram/3.mp4',
        size: 1000,
        mtime_ns: '100',
        pipeline: 'ocr-v2',
        job_id: 'j1',
        status: 'done',
        checked_at: '2026-11-23T00:00:00Z',
        sampled_frames: 8,
        candidates: [
          { key: 'w1', text: 'Onlyfans.com/tpjgdwampd', token: 'tpjgdwampd', platform: 'OnlyFans', kind: 'account', frames: 3, score: 0.99, timestamp: 1, evidence: 'w1.jpg' },
        ],
      },
    },
  }

  const res = buildPickerRecommendations([conflictTask], faceCatalog)
  assert.equal(res.suggestions[0]?.name, 'room_103')
  assert.equal(res.suggestions[1]?.name, '鱼籽储存器')
  assert.equal(res.suggestions[2]?.name, 'tpjgdwampd')
  assert.equal(res.suggestions[2]?.is_new, true)
  assert.equal(res.suggestions[0]?.face_thumb, '/thumb?p=%2Fhome%2Fprajna%2Fm1.jpg')
  assert.equal(res.suggestions[0]?.face_support, 5)
  assert.equal(res.suggestions[0]?.face_timestamp, 277.663)
  assert.deepEqual(res.suggestions[0]?.sources, ['face'])
  assert.match(res.suggestions[0]?.match_reason || '', /人脸 0\.815/)

  const himePerson = faceCatalog.find(p => p.name === 'hime_tsu')
  const himeMarks = [
    { text: 'fansly.com/Hime', token: 'Hime', platform: 'Fansly', kind: 'account' },
    { text: 'fansly.com/Hime_', token: 'Hime_', platform: 'Fansly', kind: 'account' },
    { text: 'Tsu', token: 'Tsu', platform: 'unknown', kind: 'text' },
    { text: 'TG@ysjcc', token: 'ysjcc', platform: 'Telegram', kind: 'account' },
    { text: 'other_person', token: 'other_person', platform: 'OnlyFans', kind: 'account' },
  ]
  assert.equal(watermarkMatchesPerson(himeMarks[0], himePerson, himeMarks), true)
  assert.equal(watermarkMatchesPerson(himeMarks[1], himePerson, himeMarks), true)
  assert.equal(watermarkMatchesPerson(himeMarks[2], himePerson, himeMarks), true)
  assert.equal(watermarkMatchesPerson(himeMarks[3], himePerson, himeMarks), false)
  assert.equal(watermarkMatchesPerson(himeMarks[4], himePerson, himeMarks), false)
})

test('pickRuleCandidates ranks specific matching watermarks first, excludes confirmed ones, and omits unrelated marks', () => {
  const himePerson = { name: 'hime_tsu', aliases: ['Hime'] }
  const commonMarks = [
    { key: 'k-short', text: 'fansly.com/Hime', token: 'Hime', platform: 'Fansly', kind: 'account', frames: 6 },
    { key: 'k-exact', text: 'fansly.com/Hime_', token: 'Hime_', platform: 'Fansly', kind: 'account', frames: 3 },
    { key: 'k-tg', text: 'TG@ysjcc', token: 'ysjcc', platform: 'Telegram', kind: 'account', frames: 8 },
    { key: 'k-other', text: 'Onlyfans.com/other', token: 'other', platform: 'OnlyFans', kind: 'account', frames: 9 },
  ]
  const taskUnconfirmed = makeTask({
    watermark: commonMarks,
    text_candidates: [
      { name: 'Hime', source: 'watermark', confirmed: false, key: 'k-short' },
      { name: 'Hime_', source: 'watermark', confirmed: false, key: 'k-exact' },
    ],
  })
  const picked = pickRuleCandidates(commonMarks, himePerson, commonMarks, [taskUnconfirmed])
  assert.deepEqual(picked.map(m => m.key), ['k-exact', 'k-short'])

  // Excludes watermark once already confirmed for hime_tsu
  const taskConfirmed = makeTask({
    watermark: commonMarks,
    text_candidates: [
      { name: 'hime_tsu', source: 'watermark', confirmed: true, key: 'k-exact' },
      { name: 'Hime', source: 'watermark', confirmed: false, key: 'k-short' },
    ],
  })
  assert.deepEqual([...confirmedWatermarkKeys([taskConfirmed], 'hime_tsu')], ['k-exact'])
  assert.deepEqual(
    pickRuleCandidates(commonMarks, himePerson, commonMarks, [taskConfirmed]).map(m => m.key),
    ['k-short'],
  )

  // Returns empty list when chosen person (face-matched room_103) doesn't match unrelated watermarks
  assert.deepEqual(
    pickRuleCandidates(
      [{ key: 'k-other', text: 'Onlyfans.com/tpjgdwampd', token: 'tpjgdwampd', platform: 'OnlyFans', kind: 'account', frames: 7 }],
      { name: 'room_103', aliases: [] },
      commonMarks,
      [taskUnconfirmed],
    ),
    [],
  )
})

test('supports kind=text domain watermarks like xiaogoupro.com and suppresses Telegram-twin bare handles like @ZYFLS66', () => {
  const zyCatalog = [
    ...catalog,
    { name: 'xiaogoupro', rep_thumb: null, aliases: [] },
  ]
  const zyMarks = [
    { key: 'k-zy-bare', text: '@ZYFLS66', token: '@ZYFLS66', platform: 'unknown', kind: 'account', frames: 8 },
    { key: 'k-zy-tg', text: 'TG@ZYFLS66', token: 'ZYFLS66', platform: 'Telegram', kind: 'account', frames: 7 },
    { key: 'k-fls', text: '资源福利社', token: '资源福利社', platform: 'unknown', kind: 'text', frames: 8 },
    { key: 'k-vip', text: '会员群自购', token: '会员群自购', platform: 'unknown', kind: 'text', frames: 8 },
    { key: 'k-xg-dom', text: 'xiaogoupro.com', token: 'xiaogoupro.com', platform: 'unknown', kind: 'text', frames: 6 },
    { key: 'k-xg-raw', text: 'xiaogoupro', token: 'xiaogoupro', platform: 'unknown', kind: 'text', frames: 2 },
  ]
  const zyTask = {
    ...makeTask({
      candidates: [
        {
          name: 'ZYFLS66',
          sources: ['watermark'],
          score: null,
          evidence: [{ name: 'ZYFLS66', source: 'watermark', confirmed: false, key: 'k-zy-bare', detail: '账号尚未确认：@ZYFLS66' }],
        },
      ],
      watermark: zyMarks,
    }),
    data: {
      kind: 'suggested',
      suggested: 'ZYFLS66',
      candidates: [
        {
          name: 'ZYFLS66',
          sources: ['watermark'],
          score: null,
          evidence: [{ name: 'ZYFLS66', source: 'watermark', confirmed: false, key: 'k-zy-bare', detail: '账号尚未确认：@ZYFLS66' }],
        },
      ],
      face: {
        face_count: 4,
        thumbs: ['/home/prajna/z0.jpg'],
        cache_reused: true,
        reference_people: 210,
        sampled_frames: 8,
        matches: [{ name: 'xiaogoupro', source: 'face', score: 0.5389, support: 4, thumb: '/home/prajna/xg.jpg', timestamp: 113.6 }],
      },
      watermark: {
        vid: 'vid-zy',
        path: '/mnt/media2/pikpak/My Telegram/1月16日 (4).mp4',
        size: 1000,
        mtime_ns: '100',
        pipeline: 'ocr-v2',
        job_id: 'j-zy',
        status: 'done',
        checked_at: '2026-11-24T00:00:00Z',
        sampled_frames: 8,
        candidates: zyMarks,
      },
    },
  }

  assert.equal(isTelegramTwinMark(zyMarks[0], zyMarks), true)
  assert.equal(isRememberableWatermark(zyMarks[0], zyMarks), false)
  assert.equal(isRememberableWatermark(zyMarks[1], zyMarks), false)
  assert.equal(isRememberableWatermark(zyMarks[4], zyMarks), true)
  assert.equal(isRememberableWatermark(zyMarks[5], zyMarks), true)

  const xiaogou = zyCatalog.find(p => p.name === 'xiaogoupro')
  assert.equal(watermarkMatchesPerson(zyMarks[4], xiaogou, zyMarks), true)
  assert.equal(watermarkMatchesPerson(zyMarks[5], xiaogou, zyMarks), true)

  const common = zyMarks.filter(m => isRememberableWatermark(m, zyMarks))
  assert.deepEqual(
    pickRuleCandidates(common, xiaogou, zyMarks, [zyTask]).map(m => m.key),
    ['k-xg-dom', 'k-xg-raw'],
  )

  const rec = buildPickerRecommendations([zyTask], zyCatalog, 'ZYFLS66')
  assert.equal(rec.suggestions[0]?.name, 'xiaogoupro')
  assert.equal(rec.suggestions.some(s => s.name === 'ZYFLS66'), false)
})

test('resolveEffectiveWatermarkRule checks top matching candidate by default and respects manual override/uncheck', () => {
  const mExact = { key: 'k-exact', text: 'xiaogoupro.com' }
  const mPrefix = { key: 'k-prefix', text: 'xiaogou' }
  const mOther = { key: 'k-other', text: 'studio_mark' }
  const commonMarks = [mExact, mPrefix, mOther]
  const ruleCandidates = [mExact, mPrefix]

  // 1. Default state (undefined) auto-checks ruleCandidates[0]
  assert.deepEqual(
    resolveEffectiveWatermarkRule({
      draftWatermarkKey: undefined,
      commonMarks,
      ruleCandidates,
      candidateIdx: 0,
    }),
    {
      suggestedMark: mExact,
      effectiveKey: 'k-exact',
      checked: true,
      candidateIndex: 0,
    },
  )

  // 2. Prefix-only candidate is also auto-checked when it is the top candidate
  assert.deepEqual(
    resolveEffectiveWatermarkRule({
      draftWatermarkKey: undefined,
      commonMarks: [mPrefix],
      ruleCandidates: [mPrefix],
      candidateIdx: 0,
    }),
    {
      suggestedMark: mPrefix,
      effectiveKey: 'k-prefix',
      checked: true,
      candidateIndex: 0,
    },
  )

  // 3. No matching candidates leaves rule unchecked and bar hidden
  assert.deepEqual(
    resolveEffectiveWatermarkRule({
      draftWatermarkKey: undefined,
      commonMarks: [mOther],
      ruleCandidates: [],
      candidateIdx: 0,
    }),
    {
      suggestedMark: null,
      effectiveKey: '',
      checked: false,
      candidateIndex: -1,
    },
  )

  // 4. Explicit uncheck ('') keeps suggestedMark visible while unchecking effectiveKey
  assert.deepEqual(
    resolveEffectiveWatermarkRule({
      draftWatermarkKey: '',
      commonMarks,
      ruleCandidates,
      candidateIdx: 0,
    }),
    {
      suggestedMark: mExact,
      effectiveKey: '',
      checked: false,
      candidateIndex: 0,
    },
  )

  // 5. Cycling candidateIdx while checked or unchecked updates suggestedMark cleanly
  assert.deepEqual(
    resolveEffectiveWatermarkRule({
      draftWatermarkKey: 'k-prefix',
      commonMarks,
      ruleCandidates,
      candidateIdx: 1,
    }),
    {
      suggestedMark: mPrefix,
      effectiveKey: 'k-prefix',
      checked: true,
      candidateIndex: 1,
    },
  )
  assert.deepEqual(
    resolveEffectiveWatermarkRule({
      draftWatermarkKey: '',
      commonMarks,
      ruleCandidates,
      candidateIdx: 1,
    }),
    {
      suggestedMark: mPrefix,
      effectiveKey: '',
      checked: false,
      candidateIndex: 1,
    },
  )

  // 6. Manual selection of a non-candidate common mark from the drawer
  assert.deepEqual(
    resolveEffectiveWatermarkRule({
      draftWatermarkKey: 'k-other',
      commonMarks,
      ruleCandidates,
      candidateIdx: 0,
    }),
    {
      suggestedMark: mOther,
      effectiveKey: 'k-other',
      checked: true,
      candidateIndex: -1,
    },
  )

  // 7. Stale manual key no longer in commonMarks falls back to current default candidate
  assert.deepEqual(
    resolveEffectiveWatermarkRule({
      draftWatermarkKey: 'k-missing',
      commonMarks: [mPrefix],
      ruleCandidates: [mPrefix],
      candidateIdx: 0,
    }),
    {
      suggestedMark: mPrefix,
      effectiveKey: 'k-prefix',
      checked: true,
      candidateIndex: 0,
    },
  )
})

test('pickUnmatchedAccountRules and resolveEffectiveWatermarkRules default-check account marks while respecting manual override', () => {
  const k1 = { key: 'k-yzdm', kind: 'account', platform: 'unknown', token: '@YIZHIDINGMEI777', text: '@YIZHIDINGMEI777', frames: 3 }
  const k2 = { key: 'k-dm', kind: 'account', platform: 'unknown', token: '@DINGMEI777', text: '@DINGMEI777', frames: 2 }
  const kTg = { key: 'k-tg', kind: 'account', platform: 'Telegram', token: 'dyytk', text: 'TG@dyytk', frames: 4 }
  const kTgBare = { key: 'k-tgbare', kind: 'account', platform: 'unknown', token: '@dyytk', text: '@dyytk', frames: 4 }
  const kTxt = { key: 'k-txt', kind: 'text', platform: 'unknown', token: '快上车', text: '快上车频道矩阵', frames: 5 }
  const allMarks = [k1, k2, kTg, kTgBare, kTxt]
  const commonMarks = allMarks.filter(m => isRememberableWatermark(m, allMarks))
  const person = { name: '一只顶美', aliases: [] }
  const task = { vid: 'v1', data: { candidates: [], text_candidates: [] } }

  const matched = pickRuleCandidates(commonMarks, person, allMarks, [task])
  assert.equal(matched.length, 0)

  const unmatched = pickUnmatchedAccountRules(
    commonMarks,
    person,
    allMarks,
    [task],
    new Set(matched.map(m => m.key)),
  )
  assert.deepEqual(unmatched.map(m => m.key), ['k-yzdm', 'k-dm'])

  const initial = resolveEffectiveWatermarkRules({
    draftWatermarkKeys: undefined,
    commonMarks,
    matchedCandidates: matched,
    unmatchedAccountMarks: unmatched,
  })
  assert.deepEqual(initial.visibleMarks.map(m => m.key), ['k-yzdm', 'k-dm'])
  assert.deepEqual(initial.effectiveKeys, ['k-yzdm', 'k-dm'])

  const manuallyCleared = resolveEffectiveWatermarkRules({
    draftWatermarkKeys: [],
    commonMarks,
    matchedCandidates: matched,
    unmatchedAccountMarks: unmatched,
  })
  assert.deepEqual(manuallyCleared.effectiveKeys, [])

  const multiArmed = resolveEffectiveWatermarkRules({
    draftWatermarkKeys: ['k-yzdm', 'k-dm', 'k-stale'],
    commonMarks,
    matchedCandidates: matched,
    unmatchedAccountMarks: unmatched,
  })
  assert.deepEqual(multiArmed.effectiveKeys, ['k-yzdm', 'k-dm'])

  // Literal matched person auto-checks matched[0] and account marks
  const literalPerson = { name: 'YIZHIDINGMEI777', aliases: [] }
  const matchedLiteral = pickRuleCandidates(commonMarks, literalPerson, allMarks, [task])
  const unmatchedLiteral = pickUnmatchedAccountRules(
    commonMarks,
    literalPerson,
    allMarks,
    [task],
    new Set(matchedLiteral.map(m => m.key)),
  )
  const resolvedLiteral = resolveEffectiveWatermarkRules({
    draftWatermarkKeys: undefined,
    commonMarks,
    matchedCandidates: matchedLiteral,
    unmatchedAccountMarks: unmatchedLiteral,
  })
  assert.deepEqual(resolvedLiteral.visibleMarks.map(m => m.key), ['k-yzdm', 'k-dm'])
  assert.deepEqual(resolvedLiteral.effectiveKeys, ['k-yzdm', 'k-dm'])

  // Literal matched person with an extra non-account matched mark checks all visible marks by default
  const kTextMatch = { key: 'k-txt-match', kind: 'text', platform: 'unknown', token: 'YIZHIDINGMEI777', text: 'YIZHIDINGMEI777', frames: 2 }
  const resolvedWithTextMatch = resolveEffectiveWatermarkRules({
    draftWatermarkKeys: undefined,
    commonMarks: [k1, kTextMatch, k2],
    matchedCandidates: [k1, kTextMatch],
    unmatchedAccountMarks: [k2],
  })
  assert.deepEqual(resolvedWithTextMatch.visibleMarks.map(m => m.key), ['k-yzdm', 'k-txt-match', 'k-dm'])
  assert.deepEqual(resolvedWithTextMatch.effectiveKeys, ['k-yzdm', 'k-txt-match', 'k-dm'])
})

test('extractAccountHandleFromWatermarkText recovers truncated/Linktree/multi-platform watermarks and preserves rememberable + recall guards', () => {
  assert.equal(extractAccountHandleFromWatermarkText('nlyfans.com/hanimepuppi'), 'hanimepuppi')
  assert.equal(extractAccountHandleFromWatermarkText('linktr.ee/PicoPuppy'), 'PicoPuppy')
  assert.equal(extractAccountHandleFromWatermarkText('inktr.ee/PicoPuppy'), 'PicoPuppy')
  assert.equal(extractAccountHandleFromWatermarkText('linktree/PicoPuppy'), 'PicoPuppy')
  assert.equal(extractAccountHandleFromWatermarkText('https://Linktr.ee/dognine'), 'dognine')
  assert.equal(extractAccountHandleFromWatermarkText('FANSLY/OF/UMATE:demifairytw'), 'demifairytw')
  assert.deepEqual(extractAccountFromWatermarkText('https://Linktr.ee/dognine'), { handle: 'dognine', platform: 'Linktree' })
  assert.equal(extractAccountHandleFromWatermarkText('OnlyFans.com/'), null)
  assert.equal(extractAccountHandleFromWatermarkText('y.com/npxvip'), null)
  assert.equal(extractAccountHandleFromWatermarkText('Plain:text'), null)
  assert.equal(extractAccountHandleFromWatermarkText('OF/TG:yijiqwq'), null)

  const mNly = { key: 'k-nly', kind: 'text', platform: 'unknown', token: 'nlyfans.com/hanimepuppi', text: 'nlyfans.com/hanimepuppi', frames: 6 }
  const mLt = { key: 'k-lt', kind: 'text', platform: 'unknown', token: 'linktr.ee/PicoPuppy', text: 'linktr.ee/PicoPuppy', frames: 5 }
  const mDemi = { key: 'k-demi', kind: 'text', platform: 'unknown', token: 'FANSLY/OF/UMATE:demifairytw', text: 'FANSLY/OF/UMATE:demifairytw', frames: 4 }
  const mEmptyOf = { key: 'k-of-empty', kind: 'text', platform: 'unknown', token: 'OnlyFans.com/', text: 'OnlyFans.com/', frames: 8 }
  const mY = { key: 'k-y', kind: 'text', platform: 'unknown', token: 'y.com/npxvip', text: 'y.com/npxvip', frames: 4 }

  assert.equal(isRememberableWatermark(mNly, [mNly]), true)
  assert.equal(isRememberableWatermark(mLt, [mLt]), true)
  assert.equal(isRememberableWatermark(mDemi, [mDemi]), true)
  assert.equal(isRememberableWatermark(mEmptyOf, [mEmptyOf]), false)
  assert.equal(isRememberableWatermark(mY, [mY]), false)

  const demiPerson = { name: 'demifairytw', aliases: [] }
  const hanimePerson = { name: 'hanimepuppi', aliases: [] }
  const xiaogouPerson = { name: '小狗饲养员', aliases: ['picopupy99'] }
  assert.equal(watermarkMatchesPerson(mDemi, demiPerson, [mDemi]), true)
  assert.equal(watermarkMatchesPerson(mNly, hanimePerson, [mNly]), true)
  assert.deepEqual(
    pickUnmatchedAccountRules([mDemi, mLt, mEmptyOf], xiaogouPerson, [mDemi, mLt, mEmptyOf], [makeTask({})]).map(m => m.key),
    ['k-lt', 'k-demi'],
  )

  const demiTask = makeTask({ watermark: [mDemi, mEmptyOf] })
  const demiRec = buildPickerRecommendations([demiTask], [...catalog, demiPerson], null, 'creator', ['马里奥小屋'])
  assert.equal(demiRec.related[0]?.name, 'demifairytw')
  assert.ok(demiRec.nameHints.some(h => h.name === 'demifairytw'))
  assert.ok(!demiRec.nameHints.some(h => h.name.includes('OnlyFans.com/')))
})

test('extractFilenameNameHints covers 5 mid-confidence families and rejects channels, stopwords, NFD edge cases, and random hashes', () => {
  // 1. Downloader <handle>-<seq/hash>-<hash>
  assert.deepEqual(extractFilenameNameHints('asianarches-112-RNGYW1x0.mp4'), ['asianarches'])
  assert.deepEqual(extractFilenameNameHints('amano3p-zU3fTRET-wBLcXEK6.mp4'), ['amano3p'])
  assert.deepEqual(extractFilenameNameHints('fjqwldus1998-41-Nozn6x6l.mp4'), ['fjqwldus1998'])

  // 2. 8-hex prefix + creator + date (including macOS NFD Japanese kana)
  const nfdName = 'c026403b_\u3086\u3059\u3099\u306f0724_.mp4'
  assert.deepEqual(extractFilenameNameHints(nfdName), ['ゆずは'])
  assert.deepEqual(extractFilenameNameHints('fb2c2ba7_ゆずは08051_.mp4'), ['ゆずは'])
  assert.deepEqual(extractFilenameNameHints('bb6bf35e_01ranmeguru.mp4'), ['ranmeguru'])

  // 3. Leading ASCII creator + cosplay (never leaks character or franchise name)
  assert.deepEqual(
    extractFilenameNameHints('DreamlikeUwU cosplay Sakamata Chloe - Hololive (1).mp4'),
    ['DreamlikeUwU'],
  )
  assert.deepEqual(
    extractFilenameNameHints('DreamlikeUwU_cosplay_Greater_Lord_Rukkhadevata_Genshin_Impact_2.mp4'),
    ['DreamlikeUwU'],
  )

  // 4. Chinese bracket 【Creator】
  assert.deepEqual(extractFilenameNameHints('【Miuzxc】 (1).mp4'), ['Miuzxc'])

  // 5. Clean standalone single-creator ASCII name
  assert.deepEqual(extractFilenameNameHints('MisakiSuzuki.mp4'), ['MisakiSuzuki'])

  // Negatives: channels, stopwords, character cosplay leak, technical prefixes, random base62 IDs
  for (const neg of [
    '【福利】 (1).mp4',
    '【高清】.mp4',
    '【完整版】.mp4',
    '【自拍】.mp4',
    '【马里奥小屋】 (1).mp4',
    'yijiqwq-112-RNGYW1x0.mp4',
    'VID_20240327_191029_385.mp4',
    'IMG_1234.mp4',
    'RPReplay_Final1700000.mp4',
    'InShot_20240101_01.mp4',
    'WeChat_20240101.mp4',
    'From-123456-AbCdEf99.mp4',
    'myfans240610xxxx.mp4',
    'JUoJq0xrKND.mp4',
    'o_lFxLv85u1.mp4',
    'sSHR0aS7Ta5.mp4',
    'masturbate_3.mp4',
    'omake_2.mp4',
    'cbc242d8_IMG_4034.mp4',
    '【自定义频道名】 (1).mp4',
    'video_20240329_030419_edit.mp4',
    'e5787c5c_インスタライブ中に_.mp4',
    '51a19693_みくりコラボ_.mp4',
  ]) {
    assert.deepEqual(
      extractFilenameNameHints(neg, ['自定义频道名', '马里奥小屋']),
      [],
      `expected [] for ${neg}`,
    )
  }

  // buildPickerRecommendations does NOT match Chloe or chloe from DreamlikeUwU cosplay filename
  const cosCatalog = [
    ...catalog,
    { name: 'chloe', rep_thumb: null, aliases: [] },
    { name: 'DreamlikeUwU', rep_thumb: null, aliases: [] },
  ]
  const cosTask = makeTask({ name: 'DreamlikeUwU cosplay Sakamata Chloe - Hololive (1).mp4' })
  const cosRec = buildPickerRecommendations([cosTask], cosCatalog, null, 'creator', ['马里奥小屋'])
  assert.deepEqual(cosRec.related.map(r => r.name), ['DreamlikeUwU'])
  assert.ok(!cosRec.nameHints.some(h => /chloe|hololive/i.test(h.name)))

  // Clean filename hint survives top-6 slicing even when 6 noisy plain-text OCR marks exist
  const noisyOcrTask = makeTask({
    name: 'DreamlikeUwU cosplay Sakamata Chloe - Hololive (1).mp4',
    watermark: [
      { key: 'n1', kind: 'text', platform: 'unknown', text: 'Oreamlikeu', token: 'Oreamlikeu' },
      { key: 'n2', kind: 'text', platform: 'unknown', text: 'Oreal', token: 'Oreal' },
      { key: 'n3', kind: 'text', platform: 'unknown', text: 'mlikeuwu', token: 'mlikeuwu' },
      { key: 'n4', kind: 'text', platform: 'unknown', text: 'Dreamlikeuwu', token: 'Dreamlikeuwu' },
      { key: 'n5', kind: 'text', platform: 'unknown', text: 'Oreamlikeuwu', token: 'Oreamlikeuwu' },
      { key: 'n6', kind: 'text', platform: 'unknown', text: 'mlikelwu', token: 'mlikelwu' },
    ],
  })
  const noisyRec = buildPickerRecommendations([noisyOcrTask], [], null, 'creator', [])
  assert.equal(noisyRec.nameHints[0]?.name, 'DreamlikeUwU')
  assert.equal(noisyRec.nameHints[0]?.source, '文件名线索')
})

test('collectBatchWatermarkRules aggregates across case and CJK edge punctuation with coverage counts', () => {
  // G1-style partial coverage (6/10) across mixed case ComerZZ/Comerzz
  const g1Tasks = Array.from({ length: 10 }, (_, idx) => {
    if (idx < 6) {
      const tok = idx % 2 === 0 ? 'ComerZZ' : 'Comerzz'
      const key = idx % 2 === 0 ? 'k_comer_upper' : 'k_comer_lower'
      return makeTask({
        vid: `g1-${idx}`,
        name: `clip-${idx}.mp4`,
        watermark: [
          { key, text: tok, token: tok, kind: 'text', platform: 'unknown', frames: idx === 0 ? 5 : 2, score: 0.95 },
          { key: `k_tg_${idx}`, text: 't.me/MarioBase', token: 'MarioBase', kind: 'account', platform: 'Telegram', frames: 4, score: 0.96 },
        ],
      })
    }
    return makeTask({
      vid: `g1-${idx}`,
      name: `clip-${idx}.mp4`,
      watermark: [
        { key: `k_tg_${idx}`, text: 't.me/MarioBase', token: 'MarioBase', kind: 'account', platform: 'Telegram', frames: 4, score: 0.96 },
      ],
    })
  })

  const aggregatedG1 = collectBatchWatermarkRules(g1Tasks, 'creator')
  assert.equal(aggregatedG1.length, 1, 'Telegram t.me/MarioBase must stay excluded and ComerZZ variants merged')
  assert.equal(aggregatedG1[0].hitCount, 6)
  assert.equal(aggregatedG1[0].totalTargets, 10)
  assert.deepEqual(aggregatedG1[0].keys.sort(), ['k_comer_lower', 'k_comer_upper'])
  assert.equal(aggregatedG1[0].key, 'k_comer_upper')

  const g1AllMarks = g1Tasks[0].data.watermark.candidates
  // Choosing ComerZZ auto-checks matched rule; choosing AnotherPerson leaves ComerZZ in opt-in (default unchecked)
  const matchedComer = pickRuleCandidates(aggregatedG1, { name: 'ComerZZ' }, g1AllMarks, g1Tasks, 'creator')
  assert.equal(matchedComer.length, 1)
  const unmatchedAuto = pickUnmatchedAccountRules(aggregatedG1, { name: 'OtherCreator' }, g1AllMarks, g1Tasks, new Set(), 'creator')
  assert.equal(unmatchedAuto.length, 0, 'kind=text must not auto-check for unmatched person')
  const optInComer = pickOptInTextRules(aggregatedG1, { name: 'OtherCreator' }, g1AllMarks, g1Tasks, new Set(), 'creator')
  assert.equal(optInComer.length, 1)
  assert.deepEqual(
    resolveEffectiveWatermarkRules({
      draftWatermarkKeys: undefined,
      commonMarks: aggregatedG1,
      matchedCandidates: [],
      unmatchedAccountMarks: [],
      optInMarks: optInComer,
    }).effectiveKeys,
    [],
  )
  assert.deepEqual(
    resolveEffectiveWatermarkRules({
      draftWatermarkKeys: undefined,
      commonMarks: aggregatedG1,
      matchedCandidates: matchedComer,
      unmatchedAccountMarks: [],
      optInMarks: [],
    }).effectiveKeys,
    ['k_comer_upper'],
  )

  // Channel targetKind strictly disables rule memory & opt-in exposure
  assert.deepEqual(collectBatchWatermarkRules(g1Tasks, 'channel'), [])
  assert.deepEqual(pickOptInTextRules(aggregatedG1, { name: 'MarioBase' }, g1AllMarks, g1Tasks, new Set(), 'channel'), [])

  // V (11) / CJK edge punctuation merges "汐梦瑶" + "汐梦瑶、" under same normalized handle
  assert.equal(normalizeWatermarkRuleGroupKey({ platform: 'unknown', text: '汐梦瑶、', token: '汐梦瑶、' }), 'unknown\0汐梦瑶')
  const cjkSingle = [
    makeTask({
      vid: 'v11',
      name: 'V (11).mp4',
      watermark: [
        { key: 'k_xi_punct', text: '汐梦瑶、', token: '汐梦瑶、', kind: 'text', platform: 'unknown', frames: 4, score: 0.96 },
      ],
    }),
  ]
  const cjkRules = collectBatchWatermarkRules(cjkSingle, 'creator')
  assert.equal(cjkRules.length, 1)
  assert.equal(
    pickOptInTextRules(cjkRules, { name: 'XMYao1998' }, cjkSingle[0].data.watermark.candidates, cjkSingle, new Set(), 'creator').length,
    1,
  )

  // Unmatched high-coverage non-TG account watermark auto-checks at >= 50% (and >= 2 hits in multi-video)
  const acctTasks = [0, 1, 2].map((idx) =>
    makeTask({
      vid: `acct-${idx}`,
      watermark: idx < 2
        ? [{ key: 'k_of', text: 'onlyfans.com/DreamlikeUwU', token: 'DreamlikeUwU', kind: 'account', platform: 'OnlyFans', frames: 5, score: 0.96 }]
        : [],
    }),
  )
  const acctAgg = collectBatchWatermarkRules(acctTasks, 'creator')
  assert.equal(
    pickUnmatchedAccountRules(acctAgg, { name: 'Dreamy' }, acctTasks[0].data.watermark.candidates, acctTasks, new Set(), 'creator').length,
    1,
  )
  // Below 50% (1/3) with frames >= 5 falls back to opt-in rather than auto-check
  const lowAcctTasks = acctTasks.map((t, i) => (i === 1 ? makeTask({ vid: 'acct-1', watermark: [] }) : t))
  const lowAcctAgg = collectBatchWatermarkRules(lowAcctTasks, 'creator')
  assert.equal(
    pickUnmatchedAccountRules(lowAcctAgg, { name: 'Dreamy' }, lowAcctTasks[0].data.watermark.candidates, lowAcctTasks, new Set(), 'creator').length,
    0,
  )
  assert.equal(
    pickOptInTextRules(lowAcctAgg, { name: 'Dreamy' }, lowAcctTasks[0].data.watermark.candidates, lowAcctTasks, new Set(), 'creator').length,
    1,
  )
})

test('site and editor noise watermarks are blocked from rule memory and nameHints', () => {
  const noiseTokens = [
    'PornHub',
    'PornoHub',
    'PornhuB',
    'Porno',
    'PornoHub ComerZZ',
    'PornoHub Comerzz',
    'InShOt',
    'InshOt',
    'CapCut',
    '剪映',
    '预览频道',
  ]
  for (const text of noiseTokens) {
    assert.equal(isSiteNoiseWatermarkText(text), true, `expected site noise for ${text}`)
    assert.equal(
      isRememberableWatermark({ key: `k-${text}`, text, token: text, kind: 'text', platform: 'unknown', frames: 8, score: 0.99 }),
      false,
      `expected blocked from isRememberableWatermark: ${text}`,
    )
  }

  const noiseTask = makeTask({
    vid: 'v-noise',
    name: 'clip.mp4',
    watermark: noiseTokens.map((text, idx) => ({
      key: `k-noise-${idx}`,
      text,
      token: text,
      kind: 'text',
      platform: 'unknown',
      frames: 8,
      score: 0.98,
    })),
  })
  assert.deepEqual(collectBatchWatermarkRules([noiseTask], 'creator'), [])
  const recs = buildPickerRecommendations([noiseTask], [], null, 'creator', [])
  assert.deepEqual(recs.nameHints, [])
})
