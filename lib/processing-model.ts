import type { JavSignal, WatermarkRecord } from './watermark-model'

export type { JavSignal }
export type ProcessingStage = 'queued' | 'text' | 'face_queued' | 'face' | 'retry' | 'review' | 'error' | 'excluded'
export interface IdentityCandidate {
  name: string; sources: string[]; score: number | null
  target_kind?: 'creator' | 'channel'
  evidence: { filename_match?: boolean; name: string; source: string; confirmed?: boolean; target_kind?: 'creator' | 'channel'; score?: number; support?: number; detail: string; thumb?: string; timestamp?: number; key?: string }[]
}
export interface FaceMatchClue {
  name: string; source?: string; score?: number; support?: number; detail?: string; thumb?: string; timestamp?: number
}
export interface ProcessingTask {
  review_hints?: WatermarkRecord['enhanced_hints']
  review_token?: string; review_blocked?: string
  vid: string; path: string; name: string; size: number; mtime_ns: string; duration?: number
  stage: ProcessingStage; retry_stage: string; text_attempts: number; face_attempts: number
  next_retry: number; priority: number; is_new: number; batch_id: string; created_at: number; updated_at: number
  error?: string; manual: number; deferred: number; note: string
  data: {
    watermark?: WatermarkRecord
    jav?: JavSignal
    folder?: { name: string; source: string; detail: string }[]
    candidates?: IdentityCandidate[]; kind?: 'none' | 'conflict' | 'suggested'; suggested?: string | null; suggested_kind?: 'creator' | 'channel'
    text_candidates?: { name: string; source: string; confirmed?: boolean; target_kind?: 'creator' | 'channel'; key?: string; detail?: string }[]
    face_skipped?: boolean; text_complete?: boolean; face_complete?: boolean; ready?: boolean
    face?: { matches: FaceMatchClue[]; face_count: number; thumbs: string[]; cache_reused: boolean; reference_people: number; sampled_frames: number | null; unknown_group?: string | null }
  }
}
export const stageLabel: Record<ProcessingStage, string> = { queued: '排队中', text: '文字提取中', face_queued: '等待人脸分析', face: '人脸分析中', retry: '等待重试', review: '待人工确认', error: '异常', excluded: '已移出' }
export function reviewBucket(task: ProcessingTask): 'suggested' | 'conflict' | 'none' {
  return task.data.kind || 'none'
}

export const UNTRUSTED_CATALOG_TEXT_DETAIL_PREFIX = '文字线索命中已有库人物（待核对）：'

const UNTRUSTED_STRUCTURED_FILENAME_DETAILS = new Set([
  '搬运模板文件名作者',
  'MyFans 文件名作者',
])

const LINKTREE_TEXT_RE =
  /(?<![\w.])(?:linktr[\s:.,]?ee|linktree|inktr[\s:.,]?ee)\/[A-Za-z0-9_][A-Za-z0-9_.-]{2,63}(?![\w.-])/i

const FULL_URL_ACCOUNT_TEXT_RE =
  /(?<![\w.])(?:onlyfans[\s:.,]?com|fansly[\s:.,]?com|(?:twitter|x)\.com|patreon\.com|instagram\.com|myfans[\s:.,]?jp|candfans[\s:.,]?jp|umate\.me)\/[A-Za-z0-9_][A-Za-z0-9_.-]{2,63}(?![\w.-])/i

const TRUNCATED_URL_ACCOUNT_TEXT_RE =
  /(?:^|(?<![A-Za-z0-9_]))(?:ansly|nsly|sly|nlyfans|lyfans|yfans|fans|ns)\.com\/[A-Za-z0-9_][A-Za-z0-9_.-]{2,63}(?![\w.-])/i

const MULTI_PLATFORM_COLON_TEXT_RE =
  /(?:^|(?<![A-Za-z0-9_/]))(?:onlyfans|of|fansly|umate|myfans|candfans|patreon|twitter|twi|tw|x|instagram|ins|ig|推特|推)(?:\s*\/\s*(?:onlyfans|of|fansly|umate|myfans|candfans|patreon|twitter|twi|tw|x|instagram|ins|ig|推特|推)){1,4}\s*[:：]@?[A-Za-z0-9_\u4e00-\u9fff][A-Za-z0-9_.\-\u4e00-\u9fff]{2,63}(?![\w.-])/i

function isRestrictedUnconfirmedWatermarkDetail(
  detail: string | undefined,
  markText?: string,
  markPlatform?: string,
): boolean {
  if (markPlatform && markPlatform.toLowerCase() === 'linktree') return true
  const rawFromDetail = (detail || '').replace(/^账号尚未确认：/, '').trim()
  const samples = [markText?.trim(), rawFromDetail].filter((s): s is string => Boolean(s))
  for (const sample of samples) {
    if (LINKTREE_TEXT_RE.test(sample)) return true
    if (FULL_URL_ACCOUNT_TEXT_RE.test(sample)) return false
    if (TRUNCATED_URL_ACCOUNT_TEXT_RE.test(sample) || MULTI_PLATFORM_COLON_TEXT_RE.test(sample)) return true
  }
  return false
}

export function isTrustedCandidateName(
  name: string | null | undefined,
  tasks: readonly ProcessingTask[],
  existingPeople: ReadonlySet<string>,
  targetKind: 'creator' | 'channel' = 'creator',
): boolean {
  const trimmed = name?.trim()
  if (!trimmed) return false
  const evidenceItems: {
    confirmed?: boolean
    source: string
    detail?: string
    markText?: string
    markPlatform?: string
  }[] = []
  for (const task of tasks) {
    const marksByKey = new Map(
      (task.data.watermark?.candidates || []).map(mark => [mark.key, mark]),
    )
    for (const candidate of task.data.candidates || []) {
      if (candidate.name !== trimmed || (candidate.target_kind || 'creator') !== targetKind) {
        continue
      }
      for (const ev of candidate.evidence || []) {
        const matchedMark = ev.key ? marksByKey.get(ev.key) : undefined
        evidenceItems.push({
          confirmed: ev.confirmed,
          source: ev.source,
          detail: ev.detail,
          markText: matchedMark?.text,
          markPlatform: matchedMark?.platform,
        })
      }
    }
  }
  if (
    evidenceItems.length > 0 &&
    evidenceItems.every(
      ev =>
        (ev.source === 'folder' && Boolean(ev.detail) && UNTRUSTED_STRUCTURED_FILENAME_DETAILS.has(ev.detail!)) ||
        (ev.source === 'watermark' &&
          ev.confirmed !== true &&
          (Boolean(ev.detail?.startsWith(UNTRUSTED_CATALOG_TEXT_DETAIL_PREFIX)) ||
            isRestrictedUnconfirmedWatermarkDetail(ev.detail, ev.markText, ev.markPlatform))),
    )
  ) {
    return false
  }
  if (existingPeople.has(trimmed)) return true
  return evidenceItems.some(ev => ev.source === 'watermark' && ev.confirmed === true)
}

// Prefill only the current targets. This never grants trusted-group auto-selection.
export function filenameSuggestion(tasks: readonly ProcessingTask[]): string | undefined {
  const name = tasks[0]?.data.suggested
  return name && tasks.every(({ data }) =>
    data.kind === 'suggested' && data.suggested === name &&
    data.candidates?.some(c => c.name === name && c.evidence.some(e => e.filename_match && !e.confirmed)),
  ) ? name : undefined
}

export function isTrustedSuggestedGroup(
  group: { key?: string; label?: string; kind?: string; target_kind?: 'creator' | 'channel' } | null | undefined,
  tasks: readonly ProcessingTask[],
  existingPeople: ReadonlySet<string>,
): boolean {
  if (!group || group.kind !== 'suggested' || !group.label) return false
  const isChannel = group.target_kind === 'channel' || Boolean(group.key?.startsWith('channel:'))
  if (isChannel) return false
  return isTrustedCandidateName(group.label, tasks, existingPeople, 'creator')
}
function rawParentFolderName(filePath?: string): string {
  if (!filePath) return ''
  const parts = filePath.replace(/\\/g, '/').split('/').filter(Boolean)
  return parts.length >= 2 ? parts[parts.length - 2] : ''
}

export function conflictSubgroupParts(data: ProcessingTask['data']): { key: string; label: string } | null {
  const candidates = data?.candidates || []
  if (!candidates.length) return null
  const wmCandidate = candidates.find(
    c => Array.isArray(c.sources) && c.sources.includes('watermark') && c.name?.trim(),
  )
  if (wmCandidate?.name?.trim()) {
    const rawName = wmCandidate.name.trim()
    const norm = rawName.replace(/^@+/, '').trim().toLowerCase()
    if (norm) return { key: `conflict:wm:${norm}`, label: `水印 · ${rawName}` }
  }
  const top: string[] = []
  for (const candidate of candidates) {
    const name = candidate.name?.trim()
    if (name && !top.includes(name)) {
      top.push(name)
      if (top.length === 2) break
    }
  }
  if (top.length === 2) {
    top.sort((a, b) => (a < b ? -1 : a > b ? 1 : 0))
    return { key: `conflict:pair:${top[0]}|${top[1]}`, label: `${top[0]} / ${top[1]}` }
  }
  return null
}

export function reviewGroup(task: ProcessingTask): { key: string; label: string; kind: 'suggested' | 'conflict' | 'none'; target_kind?: 'creator' | 'channel' } {
  const bucket = reviewBucket(task)
  if (bucket === 'suggested' && task.data.suggested && task.data.suggested_kind !== 'channel') {
    return { key: 'person:' + task.data.suggested, label: task.data.suggested, kind: bucket }
  }
  const effectiveBucket: 'conflict' | 'none' = task.data.suggested_kind === 'channel' ? 'none' : (bucket === 'conflict' ? 'conflict' : 'none')
  if (effectiveBucket === 'none' && task.data.face?.unknown_group) return { key: 'face:' + task.data.face.unknown_group, label: rawParentFolderName(task.path) || '未命名相似组', kind: effectiveBucket }
  return { key: effectiveBucket, label: { conflict: '证据冲突', none: '无候选人物' }[effectiveBucket], kind: effectiveBucket }
}
export function groupReviewTasks(tasks: ProcessingTask[]) {
  const groups = new Map<string, ReturnType<typeof reviewGroup> & { count: number }>()
  const faceFolders = new Map<string, Map<string, number>>()
  const conflictCounts = new Map<string, number>()
  const conflictParts = new Map<ProcessingTask, { key: string; label: string }>()
  for (const task of tasks) {
    const base = reviewGroup(task)
    if (base.key === 'conflict') {
      const part = conflictSubgroupParts(task.data)
      if (part) {
        conflictCounts.set(part.key, (conflictCounts.get(part.key) || 0) + 1)
        conflictParts.set(task, part)
      }
    }
  }
  const hasPromotedConflict = [...conflictCounts.values()].some(count => count >= 2)
  for (const task of tasks) {
    let group = reviewGroup(task)
    if (group.key === 'conflict') {
      const part = conflictParts.get(task)
      if (part && (conflictCounts.get(part.key) || 0) >= 2) {
        group = { key: part.key, label: part.label, kind: 'conflict' }
      } else if (hasPromotedConflict) {
        group = { key: 'conflict', label: '其他冲突', kind: 'conflict' }
      }
    }
    const old = groups.get(group.key)
    groups.set(group.key, { ...group, count: (old?.count || 0) + 1 })
    if (group.key.startsWith('face:')) {
      const folder = rawParentFolderName(task.path)
      if (folder) {
        const counts = faceFolders.get(group.key) ?? new Map<string, number>()
        counts.set(folder, (counts.get(folder) || 0) + 1)
        faceFolders.set(group.key, counts)
      }
    }
  }
  for (const [key, counts] of faceFolders) {
    let bestFolder = '', bestCount = -1
    for (const [folder, count] of counts) {
      if (count > bestCount || (count === bestCount && folder < bestFolder)) {
        bestFolder = folder
        bestCount = count
      }
    }
    const group = groups.get(key)
    if (group && bestFolder) group.label = bestFolder
  }
  const groupTier = (group: { key: string; kind: string }) => {
    if (group.kind === 'suggested') return 0
    if (group.kind === 'conflict') {
      if (group.key.startsWith('conflict:wm:')) return 1
      if (group.key.startsWith('conflict:pair:')) return 2
      return 3
    }
    if (group.key.startsWith('face:')) return 4
    if (group.key.startsWith('folder:')) return 5
    if (group.key === 'none') return 6
    return 7
  }
  return [...groups.values()].sort((a, b) => groupTier(a) - groupTier(b) || b.count - a.count || a.label.localeCompare(b.label, 'zh-CN'))
}

export function matchesReviewSelection(task:ProcessingTask,scope:{key:string;deferred:boolean}) {
  if (!(task.stage==='review'||!!task.manual) || !!task.deferred!==scope.deferred) return false
  const base = reviewGroup(task)
  if (base.key === scope.key) return true
  return base.key === 'conflict' && conflictSubgroupParts(task.data)?.key === scope.key
}
