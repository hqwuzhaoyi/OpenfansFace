import type { ReviewVideo } from './review-ui'

export interface WatermarkCandidate {
  key: string
  text: string
  token: string
  platform: string
  kind: 'account' | 'text'
  frames: number
  score: number
  timestamp: number
  evidence: string
  box?: number[]
  frame_size?: number[]
  timestamps?: number[]
}
export interface JavSignal {
  detected: boolean
  code?: string | null
  subtitle_hint?: string | null
  markers?: string[]
  sources?: string[]
  score?: number | null
  timestamp?: number | null
  evidence?: string | null
}
export interface WatermarkRecord {
  vid: string
  path: string
  size: number
  mtime_ns: string
  pipeline: string
  job_id: string
  status: 'done' | 'error'
  error?: string
  checked_at: string
  sampled_frames: number
  duration?: number
  candidates: WatermarkCandidate[]
  jav?: JavSignal
}
export interface WatermarkMapping {
  key: string
  text: string
  token: string
  platform: string
  kind: 'person' | 'channel' | 'source'
  creator?: string
  confirmed_at: string
}
export interface WatermarkJob {
  id: string
  created_at: string
  force: boolean
  videos: { vid: string; path: string; size: number; mtime_ns: string }[]
}
export interface WatermarkProgress {
  job_id: string
  status: 'running' | 'complete' | 'error'
  processed: number
  total: number
  failed: number
  stage?: string
  error?: string
}
export interface WatermarkVideo extends ReviewVideo {
  watermark: WatermarkRecord | null
  suggested_creator: string | null
  conflict: boolean
  face_candidates: string[]
}
export interface WatermarkData {
  videos: WatermarkVideo[]
  mappings: Record<string, WatermarkMapping>
  worker: { online: boolean; error?: string; pipeline?: string }
  job: { id: string; total: number; created_at: string; vids: string[] } | null
  progress: WatermarkProgress | null
  active: boolean
}

export function watermarkMatches(record: WatermarkRecord | undefined, path: string, size: number, mtimeNs: string, pipeline?: string): record is WatermarkRecord {
  return !!record && record.path === path && record.size === size && record.mtime_ns === mtimeNs && (!pipeline || record.pipeline === pipeline)
}

/** OCR confidence measures text recognition, never the probability of an identity. */
export function watermarkSuggestion(candidates: WatermarkCandidate[], mappings: Record<string, WatermarkMapping>, faceCandidates: string[] = []) {
  const targets = new Map<string, { name: string; kind: 'creator' | 'channel' }>()
  for (const c of candidates) {
    if (c.frames < 2) continue
    const m = mappings[c.key]
    if (!m?.creator) continue
    if (m.kind === 'person') targets.set(`creator:${m.creator}`, { name: m.creator, kind: 'creator' })
    else if (m.kind === 'channel') targets.set(`channel:${m.creator}`, { name: m.creator, kind: 'channel' })
  }
  const sole = targets.size === 1 ? [...targets.values()][0] : null
  const faceConflict = targets.size > 0 && faceCandidates.some(name => !sole || sole.kind === 'channel' || name !== sole.name)
  const ok = Boolean(sole && !faceConflict)
  return {
    suggested_creator: ok ? sole!.name : null,
    ...(ok && sole!.kind === 'channel' ? { suggested_kind: 'channel' as const } : {}),
    conflict: targets.size > 1 || faceConflict,
  }
}

export function watermarkGroups(videos: WatermarkVideo[], mappings: Record<string, WatermarkMapping>) {
  const groups = new Map<string, { key: string; label: string; candidate?: WatermarkCandidate; mapping?: WatermarkMapping; videos: WatermarkVideo[] }>()
  for (const video of videos) {
    const candidates = video.watermark?.candidates || []
    const keys = candidates.length ? candidates.map(c => c.key) : [!video.watermark ? 'unscanned' : video.watermark.status === 'error' ? 'error' : 'empty']
    for (const key of keys) {
      if (!groups.has(key)) {
        const candidate = candidates.find(c => c.key === key)
        groups.set(key, { key, candidate, mapping: mappings[key], videos: [], label: candidate ? `${candidate.platform === 'unknown' ? '未知平台' : candidate.platform} · ${candidate.token}` : ({ unscanned: '待提取 / 文件已变化', error: '提取失败', empty: '未检出重复水印' }[key] || key) })
      }
      groups.get(key)!.videos.push(video)
    }
  }
  return [...groups.values()].sort((a, b) => Number(!!b.candidate) - Number(!!a.candidate) || b.videos.length - a.videos.length || a.label.localeCompare(b.label, 'zh-CN'))
}

export type WatermarkFilter = 'results' | 'unscanned' | 'empty' | 'error' | 'source'
/** Search inside a group narrows its selection scope to matching videos. */
export function filterWatermarkGroups(groups: ReturnType<typeof watermarkGroups>, filter: WatermarkFilter, query: string) {
  const search = query.trim().toLowerCase()
  return groups.filter(g => filter === 'results' ? !!g.candidate : filter === 'source' ? g.mapping?.kind === 'source' : g.key === filter)
    .map(group => {
      if (!search || [group.label, group.mapping?.creator || ''].some(s => s.toLowerCase().includes(search))) return group
      return { ...group, videos: group.videos.filter(v => `${v.name} ${v.path}`.toLowerCase().includes(search)) }
    }).filter(group => group.videos.length > 0)
}
