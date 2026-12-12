export interface PendingPersonCountDelta {
  id: string
  creator: string
  targetKind?: 'creator' | 'channel'
  delta: number
  settledAtSeq: number | null
}

export interface PersonCountSummary {
  archived: number | null
  queued: number
  currentTotal: number | null
  delta: number
  afterTotal: number | null
  afterQueued: number
  isNew: boolean
  unavailable: boolean
}

export function pendingQueuedDeltaForPerson(
  deltas: PendingPersonCountDelta[],
  name: string,
  targetKind: 'creator' | 'channel' = 'creator',
): number {
  let sum = 0
  for (const entry of deltas) {
    if (entry.creator === name && (entry.targetKind || 'creator') === targetKind) sum += entry.delta
  }
  return sum
}

export function pruneSettledPersonCountDeltas(
  deltas: PendingPersonCountDelta[],
  fetchedAtSeq: number,
  targetKind?: 'creator' | 'channel',
): PendingPersonCountDelta[] {
  return deltas.filter(
    entry =>
      (targetKind && (entry.targetKind || 'creator') !== targetKind) ||
      entry.settledAtSeq === null ||
      entry.settledAtSeq > fetchedAtSeq,
  )
}

export function resolvePersonCountSummary(input: {
  name: string
  isExisting: boolean
  baseQueued?: number
  optimisticDelta?: number
  statsEntry?: { video_count?: number | null; stats_error?: string }
  statsLoaded: boolean
  statsError?: string
  fallbackArchived?: number | null
  selectedCount: number
}): PersonCountSummary {
  const queued = Math.max(0, (input.baseQueued ?? 0) + (input.optimisticDelta ?? 0))
  const delta = Math.max(0, input.selectedCount)

  let archived: number | null = null
  let isNew = false
  let unavailable = false

  if (!input.isExisting) {
    archived = 0
    isNew = true
  } else if (input.statsEntry) {
    if (input.statsEntry.stats_error) {
      archived = typeof input.fallbackArchived === 'number' ? input.fallbackArchived : null
      unavailable = archived === null
    } else if (typeof input.statsEntry.video_count === 'number') {
      archived = input.statsEntry.video_count
    } else {
      archived = typeof input.fallbackArchived === 'number' ? input.fallbackArchived : null
    }
  } else if (input.statsLoaded && !input.statsError) {
    archived = typeof input.fallbackArchived === 'number' ? input.fallbackArchived : 0
  } else {
    archived = typeof input.fallbackArchived === 'number' ? input.fallbackArchived : null
    unavailable = Boolean(input.statsError) && archived === null
  }

  const currentTotal = archived === null ? null : archived + queued
  const afterTotal = currentTotal === null ? null : currentTotal + delta
  const afterQueued = queued + delta

  return {
    archived,
    queued,
    currentTotal,
    delta,
    afterTotal,
    afterQueued,
    isNew,
    unavailable,
  }
}

export function formatPersonCountBreakdown(
  summary: Pick<PersonCountSummary, 'archived' | 'queued' | 'isNew' | 'unavailable'>,
  kind: 'creator' | 'channel' = 'creator',
): string {
  if (summary.isNew) return kind === 'channel' ? '新频道 · 0' : '新人物 · 0'
  if (summary.archived === null) {
    if (summary.queued > 0) return `待归档 ${summary.queued}`
    return summary.unavailable ? '库存未知' : ''
  }
  return summary.queued > 0
    ? `库内 ${summary.archived} · 待归档 ${summary.queued}`
    : `库内 ${summary.archived}`
}
