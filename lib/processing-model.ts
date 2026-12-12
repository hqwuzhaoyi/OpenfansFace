import type { JavSignal, WatermarkRecord } from './watermark-model'

export type { JavSignal }
export type ProcessingStage = 'queued' | 'text' | 'face_queued' | 'face' | 'retry' | 'review' | 'error' | 'excluded'
export interface IdentityCandidate {
  name: string; sources: string[]; score: number | null
  target_kind?: 'creator' | 'channel'
  evidence: { name: string; source: string; confirmed?: boolean; target_kind?: 'creator' | 'channel'; score?: number; support?: number; detail: string; thumb?: string; timestamp?: number; key?: string }[]
}
export interface FaceMatchClue {
  name: string; source?: string; score?: number; support?: number; detail?: string; thumb?: string; timestamp?: number
}
export interface ProcessingTask {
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

export function isTrustedCandidateName(
  name: string | null | undefined,
  tasks: readonly ProcessingTask[],
  existingPeople: ReadonlySet<string>,
  targetKind: 'creator' | 'channel' = 'creator',
): boolean {
  const trimmed = name?.trim()
  if (!trimmed) return false
  if (existingPeople.has(trimmed)) return true
  return tasks.some(task =>
    (task.data.candidates || []).some(
      candidate =>
        candidate.name === trimmed &&
        (candidate.target_kind || 'creator') === targetKind &&
        (candidate.evidence || []).some(ev => ev.source === 'watermark' && ev.confirmed === true),
    ),
  )
}

export function isTrustedSuggestedGroup(
  group: { key?: string; label?: string; kind?: string; target_kind?: 'creator' | 'channel' } | null | undefined,
  tasks: readonly ProcessingTask[],
  existingPeople: ReadonlySet<string>,
  existingChannels?: ReadonlySet<string>,
): boolean {
  if (!group || group.kind !== 'suggested' || !group.label) return false
  const isChannel = group.target_kind === 'channel' || Boolean(group.key?.startsWith('channel:'))
  return isTrustedCandidateName(
    group.label,
    tasks,
    isChannel ? (existingChannels ?? new Set()) : existingPeople,
    isChannel ? 'channel' : 'creator',
  )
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
  if (bucket === 'suggested' && task.data.suggested) {
    if (task.data.suggested_kind === 'channel') {
      return { key: 'channel:' + task.data.suggested, label: task.data.suggested, kind: bucket, target_kind: 'channel' }
    }
    return { key: 'person:' + task.data.suggested, label: task.data.suggested, kind: bucket }
  }
  if (bucket === 'none' && task.data.face?.unknown_group) return { key: 'face:' + task.data.face.unknown_group, label: rawParentFolderName(task.path) || '未命名相似组', kind: bucket }
  return { key: bucket, label: { conflict: '证据冲突', none: '无候选人物', suggested: '无候选人物' }[bucket], kind: bucket }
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
