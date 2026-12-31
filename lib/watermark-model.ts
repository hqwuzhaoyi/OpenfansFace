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
  artifact_attempt?: string
  enhanced_hints?: { text: string; score: number; evidence: string }[]
  static_overlay?: { artifact_attempt?: string; version: 1; evidence: string; effective_n: number; sampled_times: number[] }
  sampled_frames: number
  duration?: number
  candidates: WatermarkCandidate[]
  jav?: JavSignal
}

// Composites have no vote, mapping key, or action. Only accepted attempt artifacts can be shown.
export function enhancedReviewHints(record?: WatermarkRecord) {
  if (!record?.artifact_attempt || record.status !== 'done' || !Array.isArray(record.enhanced_hints)) return []
  return validHints(record.enhanced_hints)
}

export function validHints(hints: WatermarkRecord['enhanced_hints']) {
  if (!Array.isArray(hints)) return []
  const seen = new Set<string>()
  return hints.slice(0, 3).filter((hint, index) => {
    if (typeof hint?.text !== 'string' || !hint.text.trim() || hint.text.length > 200 ||
        !Number.isFinite(hint.score) || hint.score < .5 || hint.score > 1 ||
        typeof hint.evidence !== 'string' || !/^[a-f0-9]{64}-02-[012][.]jpg$/.test(hint.evidence) ||
        !hint.evidence.endsWith(`-02-${index}.jpg`)) return false
    const text = hint.text.normalize('NFKC').trim().toLowerCase()
    if (seen.has(text)) return false
    seen.add(text)
    return true
  })
}

export function staticOverlayEvidence(record?: WatermarkRecord) {
  const overlay = record?.static_overlay
  if (!(overlay?.artifact_attempt || record?.artifact_attempt) || record?.status !== 'done' || overlay?.version !== 1 ||
      typeof overlay.evidence !== 'string' || !/^[a-f0-9]{64}-01[.]jpg$/.test(overlay.evidence) ||
      !Array.isArray(overlay.sampled_times) || overlay.effective_n !== overlay.sampled_times.length ||
      overlay.effective_n < 4 || overlay.effective_n > 8) return null
  return overlay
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

const WM_TELEGRAM_CONTEXT_RE =
  /(?<![A-Za-z0-9_])(?:tg|telegram|电报|電報)(?![A-Za-z0-9_])|(?<![A-Za-z0-9_])t\.?me(?:[/\\]|(?=[flj][A-Za-z0-9_]{3,}))/i

const WM_HANDLE_EDGE_PUNCT_RE =
  /^[、。，,·~～—!！?？[\]【】()（）\s]+|[、。，,·~～—!！?？[\]【】()（）\s]+$/gu

const WM_NO_AT_STOPWORDS = new Set([
  'twitter',
  'onlyfans',
  'fansly',
  'instagram',
  'telegram',
  'com',
  'net',
  'org',
  'the',
  'and',
  'for',
  'vip',
  'sex',
  'xxx',
  'live',
  'video',
])

const WM_DOMAIN_SUFFIX_RE = /\.(?:com|net|org|cn|jp|club|vip|tv|io|me|cc)$/i

const WM_URL_RULES: readonly RegExp[] = [
  /(?<![\w.])onlyfans[\s:.,]?com\/([A-Za-z0-9_][A-Za-z0-9_.-]{2,63})(?![\w.-])/i,
  /(?<![\w.])fansly[\s:.,]?com\/([A-Za-z0-9_][A-Za-z0-9_.-]{2,63})(?![\w.-])/i,
  /(?<![\w.])(?:twitter|x)\.com\/([A-Za-z0-9_][A-Za-z0-9_.-]{2,63})(?![\w.-])/i,
  /(?<![\w.])patreon\.com\/([A-Za-z0-9_][A-Za-z0-9_.-]{2,63})(?![\w.-])/i,
  /(?<![\w.])instagram\.com\/([A-Za-z0-9_][A-Za-z0-9_.-]{2,63})(?![\w.-])/i,
  /(?<![\w.])myfans[\s:.,]?(?:jp\/)?([A-Za-z0-9_][A-Za-z0-9_.-]{2,63})(?![\w.-])/i,
  /(?<![\w.])candfans[\s:.,]?(?:jp\/)?([A-Za-z0-9_][A-Za-z0-9_.-]{2,63})(?![\w.-])/i,
  /(?<![\w.])umate\.me\/([A-Za-z0-9_][A-Za-z0-9_.-]{2,63})(?![\w.-])/i,
  /(?<![\w.])(?:linktr[\s:.,]?ee|linktree|inktr[\s:.,]?ee)\/([A-Za-z0-9_][A-Za-z0-9_.-]{2,63})(?![\w.-])/i,
  /(?:^|(?<![A-Za-z0-9_]))(?:ansly|nsly|sly|nlyfans|lyfans|yfans|fans|ns)\.com\/([A-Za-z0-9_][A-Za-z0-9_.-]{2,63})(?![\w.-])/i,
  /(?:^|(?<![A-Za-z0-9_]))(?:[Ff]ansly|[Nn]sly|[Ss]ly)\.com([A-Z][A-Za-z0-9_.-]{2,63})(?![\w.-])/,
  /(?<![A-Za-z0-9_])(?:onlyfans|fansly|twitter|twi|tw|x|instagram|ins|ig|推特|推)\s*[:：=·.]?\s*@\s*([A-Za-z0-9_][A-Za-z0-9_.-]{2,63})(?![\w.-])/i,
  /(?:^|(?<![\w.]))@\s*([A-Za-z0-9_][A-Za-z0-9_.-]{2,63})(?![\w.-])/,
  /^com\/([A-Za-z0-9_][A-Za-z0-9_.-]{2,63})$/i,
]

const WM_MULTI_PLAT_RE =
  /(?:^|(?<![A-Za-z0-9_/]))(?:onlyfans|of|fansly|umate|myfans|candfans|patreon|twitter|twi|tw|x|instagram|ins|ig|推特|推)(?:\s*\/\s*(?:onlyfans|of|fansly|umate|myfans|candfans|patreon|twitter|twi|tw|x|instagram|ins|ig|推特|推)){1,4}\s*[:：]@?([A-Za-z0-9_\u4e00-\u9fff][A-Za-z0-9_.\-\u4e00-\u9fff]{2,63})(?![\w.-])/i

function extractWatermarkAccountHandle(raw: string): string | null {
  const text = raw.normalize('NFKC').trim().replace(/\s+/g, ' ')
  if (!text || WM_TELEGRAM_CONTEXT_RE.test(text)) return null
  for (const re of WM_URL_RULES) {
    const m = re.exec(text)
    if (!m) continue
    const cand = m[1].replace(/\.+$/, '')
    if (cand.length >= 3 && !WM_DOMAIN_SUFFIX_RE.test(cand) && !WM_NO_AT_STOPWORDS.has(cand.toLowerCase())) {
      return cand
    }
  }
  const noAt =
    /(?:^|(?<![A-Za-z0-9_]))(?:X|Twitter|推特)\s*[:：·]([A-Za-z0-9_\u4e00-\u9fff][A-Za-z0-9_.\-\u4e00-\u9fff]{2,63})(?![\w.-])/.exec(text) ||
    /^X\.([A-Za-z0-9_][A-Za-z0-9_.-]{3,63})$/.exec(text) ||
    WM_MULTI_PLAT_RE.exec(text)
  if (noAt) {
    const cand = noAt[1].replace(/\.+$/, '')
    if (cand.length >= 3 && !WM_DOMAIN_SUFFIX_RE.test(cand)) {
      const han = cand.match(/[\u4e00-\u9fff]/g)
      if (han) return han.length >= 2 ? cand : null
      if (cand.length >= 4 && /[A-Za-z]/.test(cand) && !WM_NO_AT_STOPWORDS.has(cand.toLowerCase())) return cand
    }
  }
  return null
}

function cleanWatermarkHandleToken(raw: string, minAsciiLen: number, allowCjk: boolean): string | null {
  const stripped = raw
    .trim()
    .replace(WM_HANDLE_EDGE_PUNCT_RE, '')
    .replace(/^@+/, '')
    .replace(WM_HANDLE_EDGE_PUNCT_RE, '')
  if (!stripped || stripped === '.' || stripped === '..' || Array.from(stripped).length > 120) return null
  if (/[\s/\\\x00-\x1f]/.test(stripped)) return null
  const hanCount = (stripped.match(/[\u4e00-\u9fff]/g) || []).length
  const cjkKanaCount = (stripped.match(/[\u4e00-\u9fff\u3040-\u30ff]/g) || []).length
  if (cjkKanaCount > 0) {
    if (!allowCjk || (hanCount < 2 && !(cjkKanaCount >= 3 && Array.from(stripped).length >= 3))) return null
    return stripped.normalize('NFC').toLowerCase()
  }
  if (/^[A-Za-z0-9_.-]+$/.test(stripped) && /[A-Za-z]/.test(stripped) && stripped.length >= minAsciiLen) {
    return stripped.toLowerCase()
  }
  return null
}

function normalizedMappingHandle(mark: { text?: string; token?: string; kind?: string; platform?: string }): string | null {
  const rawText = (mark.text || '').trim()
  if (mark.platform === 'Telegram' || (rawText && WM_TELEGRAM_CONTEXT_RE.test(rawText))) return null
  const rawToken = (mark.token || '').trim() || rawText
  if (!rawText && !rawToken) return null
  if (mark.kind === 'account') {
    return cleanWatermarkHandleToken(rawToken, 3, true) || extractWatermarkAccountHandle(rawText)?.toLowerCase() || null
  }
  if (mark.kind === 'text') {
    return extractWatermarkAccountHandle(rawText)?.toLowerCase() || cleanWatermarkHandleToken(rawToken, 4, true)
  }
  if (mark.kind === 'person' || mark.kind === 'source' || mark.kind === 'channel' || !mark.kind) {
    return extractWatermarkAccountHandle(rawText)?.toLowerCase() || cleanWatermarkHandleToken(rawToken, 3, true)
  }
  return null
}

/** OCR confidence measures text recognition, never the probability of an identity. */
export function watermarkSuggestion(candidates: WatermarkCandidate[], mappings: Record<string, WatermarkMapping>, faceCandidates: string[] = []) {
  const handleIndex = new Map<string, WatermarkMapping | 'conflict'>()
  for (const entry of Object.values(mappings || {})) {
    if (!entry || entry.platform === 'Telegram') continue
    const validPerson = entry.kind === 'person' && Boolean(entry.creator?.trim())
    const validSource = entry.kind === 'source'
    if (!validPerson && !validSource) continue
    const handle = normalizedMappingHandle(entry)
    if (!handle) continue
    const prev = handleIndex.get(handle)
    if (!prev) {
      handleIndex.set(handle, entry)
    } else if (prev !== 'conflict' && (prev.kind !== entry.kind || prev.creator !== entry.creator)) {
      handleIndex.set(handle, 'conflict')
    }
  }

  const telegramTokens = new Set<string>()
  for (const c of candidates) {
    if (c.platform === 'Telegram' && mappings[c.key]?.kind !== 'person') {
      const tok = (c.token || c.text || '').trim().replace(/^@+/, '').trim().toLowerCase()
      if (tok) telegramTokens.add(tok)
    }
  }

  const targets = new Map<string, string>()
  let hasHandleConflict = false
  for (const c of candidates) {
    if (c.frames < 2) continue
    const isTg = c.platform === 'Telegram' || WM_TELEGRAM_CONTEXT_RE.test(c.text || '')
    const exact = mappings[c.key]
    let resolved: WatermarkMapping | undefined
    if (exact) {
      resolved = exact
    } else if (!isTg) {
      const handle = normalizedMappingHandle(c)
      if (handle && !(c.platform === 'unknown' && telegramTokens.has(handle))) {
        const indexed = handleIndex.get(handle)
        if (indexed === 'conflict') {
          hasHandleConflict = true
        } else if (indexed) {
          resolved = indexed
        }
      }
    }
    if (!resolved || resolved.kind !== 'person' || !resolved.creator?.trim()) continue
    targets.set(resolved.creator, resolved.creator)
  }
  const sole = targets.size === 1 ? [...targets.values()][0] : null
  const faceConflict = targets.size > 0 && faceCandidates.some(name => name !== sole)
  const conflict = hasHandleConflict || targets.size > 1 || faceConflict
  const ok = Boolean(sole && !conflict)
  return {
    suggested_creator: ok ? sole : null,
    conflict,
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
