import test from 'node:test'
import assert from 'node:assert/strict'
import {
  formatPersonCountBreakdown,
  pendingQueuedDeltaForPerson,
  pruneSettledPersonCountDeltas,
  resolvePersonCountSummary,
} from '../lib/review-person-count.ts'

test('existing person computes archived + queued currentTotal and afterTotal with selection', () => {
  const summary = resolvePersonCountSummary({
    name: 'tiaotiaosheep',
    isExisting: true,
    baseQueued: 2,
    optimisticDelta: 0,
    statsEntry: { video_count: 12 },
    statsLoaded: true,
    selectedCount: 3,
  })
  assert.deepEqual(summary, {
    archived: 12,
    queued: 2,
    currentTotal: 14,
    delta: 3,
    afterTotal: 17,
    afterQueued: 5,
    isNew: false,
    unavailable: false,
  })
  assert.equal(formatPersonCountBreakdown(summary), '库内 12 · 待归档 2')
})

test('new person reports archived 0, isNew true, and afterTotal equal to delta', () => {
  const summary = resolvePersonCountSummary({
    name: 'newactor',
    isExisting: false,
    baseQueued: 0,
    optimisticDelta: 0,
    statsLoaded: true,
    selectedCount: 4,
  })
  assert.deepEqual(summary, {
    archived: 0,
    queued: 0,
    currentTotal: 0,
    delta: 4,
    afterTotal: 4,
    afterQueued: 4,
    isNew: true,
    unavailable: false,
  })
  assert.equal(formatPersonCountBreakdown(summary), '新人物 · 0')
})

test('loading stats or stats_error never fabricates 0 unless fallbackArchived is provided', () => {
  const loading = resolvePersonCountSummary({
    name: 'tiaotiaosheep',
    isExisting: true,
    baseQueued: 2,
    statsLoaded: false,
    selectedCount: 3,
  })
  assert.equal(loading.archived, null)
  assert.equal(loading.currentTotal, null)
  assert.equal(loading.afterTotal, null)
  assert.equal(loading.unavailable, false)
  assert.equal(formatPersonCountBreakdown(loading), '待归档 2')

  const errored = resolvePersonCountSummary({
    name: 'tiaotiaosheep',
    isExisting: true,
    baseQueued: 0,
    statsEntry: { stats_error: 'timeout' },
    statsLoaded: true,
    statsError: 'timeout',
    selectedCount: 2,
  })
  assert.equal(errored.archived, null)
  assert.equal(errored.currentTotal, null)
  assert.equal(errored.afterTotal, null)
  assert.equal(errored.unavailable, true)
  assert.equal(formatPersonCountBreakdown(errored), '库存未知')

  const withFallback = resolvePersonCountSummary({
    name: 'tiaotiaosheep',
    isExisting: true,
    baseQueued: 1,
    statsEntry: { stats_error: 'timeout' },
    statsLoaded: true,
    statsError: 'timeout',
    fallbackArchived: 9,
    selectedCount: 2,
  })
  assert.equal(withFallback.archived, 9)
  assert.equal(withFallback.currentTotal, 10)
  assert.equal(withFallback.afterTotal, 12)
  assert.equal(withFallback.unavailable, false)
})

test('optimistic confirm, undo, and pruning prevent double counting and never go negative', () => {
  const deltas = [
    { id: 'op-1', creator: 'tiaotiaosheep', delta: 3, settledAtSeq: 1 },
    { id: 'op-2', creator: 'tiaotiaosheep', delta: 2, settledAtSeq: null },
    { id: 'op-3', creator: 'other', delta: 5, settledAtSeq: 1 },
  ]
  assert.equal(pendingQueuedDeltaForPerson(deltas, 'tiaotiaosheep'), 5)

  // Fetch started at seq 1 already includes op-1 and op-3 on the server; op-2 is still in flight.
  const pruned = pruneSettledPersonCountDeltas(deltas, 1)
  assert.deepEqual(pruned, [{ id: 'op-2', creator: 'tiaotiaosheep', delta: 2, settledAtSeq: null }])
  assert.equal(pendingQueuedDeltaForPerson(pruned, 'tiaotiaosheep'), 2)

  // Undo delta larger than baseQueued clamps queued to 0 rather than negative.
  const clamped = resolvePersonCountSummary({
    name: 'tiaotiaosheep',
    isExisting: true,
    baseQueued: 1,
    optimisticDelta: -3,
    statsEntry: { video_count: 10 },
    statsLoaded: true,
    selectedCount: 1,
  })
  assert.equal(clamped.queued, 0)
  assert.equal(clamped.currentTotal, 10)
  assert.equal(clamped.afterTotal, 11)
})
