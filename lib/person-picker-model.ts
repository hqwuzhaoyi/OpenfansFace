import type { ProcessingTask } from './processing-model'

function matchesAllWords(person: { name: string; aliases?: string[] }, query: string): boolean {
  const words = query.trim().normalize('NFKC').toLowerCase().split(/\s+/).filter(Boolean)
  const text = [person.name, ...(person.aliases || [])].join(' ').normalize('NFKC').toLowerCase()
  return words.every(word => text.includes(word))
}

export interface PersonChoice {
  name: string
  rep_thumb: string | null
  queued_count?: number
  aliases?: string[]
  sim?: number
  face_thumb?: string | null
  face_support?: number
  face_timestamp?: number
  sources?: string[]
  recent_at?: string
  match_count?: number
  match_reason?: string
  tier?: 'candidate' | 'related'
  is_new?: boolean
  relevance?: number
}

export interface PersonNameHint {
  name: string
  source: string
}

export interface PickerRecommendationResult {
  suggestions: PersonChoice[]
  related: PersonChoice[]
  nameHints: PersonNameHint[]
}

const STOP_WORDS = new Set([
  'fansly',
  'onlyfans',
  'twitter',
  'x',
  'instagram',
  'ig',
  'patreon',
  'tiktok',
  'telegram',
  'tg',
  'com',
  'net',
  'org',
  'www',
  'http',
  'https',
  'hotwife',
  'coser',
  'mp4',
  'mov',
  'mkv',
  'avi',
  'porn',
  'sex',
  'xxx',
  'nsfw',
  'free',
  'vip',
  'ppv',
  'bts',
  'only',
  'fans',
  'official',
  'backup',
  'video',
  'videos',
  '1080p',
  '720p',
  '4k',
  '60fps',
  'pornhub',
  'pornohub',
  'porno',
  'xvideos',
  'xnxx',
  'inshot',
  'capcut',
  '剪映',
  '预览频道',
])

const SITE_NOISE_PREFIXES = new Set([
  'pornhub',
  'pornohub',
  'porno',
  'xvideos',
  'xnxx',
  'inshot',
  'capcut',
  '剪映',
  '预览频道',
])

const WATERMARK_EDGE_PUNCT_RE =
  /^[、。，,·~～—!！?？[\]【】()（）「」『』\s]+|[、。，,·~～—!！?？[\]【】()（）「」『』\s]+$/gu

const HAN_RE = /\p{Script=Han}/u
const KANA_OR_HAN_RE = /[\p{Script=Han}\p{Script=Hiragana}\p{Script=Katakana}]/u

const DOMAIN_SUFFIX_RE = /\.(?:com|net|org|tv|me|cc|io|vip|xyz|top|cn|jp|co|site|online|club|live)$/i

const NO_AT_HANDLE_STOPWORDS = new Set([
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

const TELEGRAM_WM_CONTEXT_RE =
  /(?<![A-Za-z0-9_])(?:tg|telegram|电报|電報)(?![A-Za-z0-9_])|(?<![A-Za-z0-9_])t\.?me(?:[/\\]|(?=[flj][A-Za-z0-9_]{3,}))/i

const WATERMARK_URL_RULES: readonly [RegExp, string][] = [
  [/(?<![\w.])onlyfans[\s:.,]?com\/([A-Za-z0-9_][A-Za-z0-9_.-]{2,63})(?![\w.-])/i, 'OnlyFans'],
  [/(?<![\w.])fansly[\s:.,]?com\/([A-Za-z0-9_][A-Za-z0-9_.-]{2,63})(?![\w.-])/i, 'Fansly'],
  [/(?<![\w.])(?:twitter|x)\.com\/([A-Za-z0-9_][A-Za-z0-9_.-]{2,63})(?![\w.-])/i, 'X'],
  [/(?<![\w.])patreon\.com\/([A-Za-z0-9_][A-Za-z0-9_.-]{2,63})(?![\w.-])/i, 'Patreon'],
  [/(?<![\w.])instagram\.com\/([A-Za-z0-9_][A-Za-z0-9_.-]{2,63})(?![\w.-])/i, 'Instagram'],
  [/(?<![\w.])myfans[\s:.,]?jp\/([A-Za-z0-9_][A-Za-z0-9_.-]{2,63})(?![\w.-])/i, 'MyFans'],
  [/(?<![\w.])candfans[\s:.,]?jp\/([A-Za-z0-9_][A-Za-z0-9_.-]{2,63})(?![\w.-])/i, 'CandFans'],
  [/(?<![\w.])umate\.me\/([A-Za-z0-9_][A-Za-z0-9_.-]{2,63})(?![\w.-])/i, 'Umate'],
  [/(?<![\w.])linktr[\s:.,]?ee\/([A-Za-z0-9_][A-Za-z0-9_.-]{2,63})(?![\w.-])/i, 'Linktree'],
  [/(?:^|(?<![A-Za-z0-9_]))(?:sly|nsly|ansly)\.com\/([A-Za-z0-9_][A-Za-z0-9_.-]{2,63})(?![\w.-])/i, 'Fansly'],
  [/(?:^|(?<![A-Za-z0-9_]))(?:nlyfans|lyfans|yfans|fans|ns)\.com\/([A-Za-z0-9_][A-Za-z0-9_.-]{2,63})(?![\w.-])/i, 'OnlyFans'],
  [/(?:^|(?<![A-Za-z0-9_]))inktr[\s:.,]?ee\/([A-Za-z0-9_][A-Za-z0-9_.-]{2,63})(?![\w.-])/i, 'Linktree'],
  [/(?:^|(?<![A-Za-z0-9_]))(?:[Ff]ansly|[Nn]sly|[Ss]ly)\.com([A-Z][A-Za-z0-9_.-]{2,63})(?![\w.-])/, 'Fansly'],
  [/^com\/([A-Za-z0-9_][A-Za-z0-9_.-]{2,63})$/i, 'unknown'],
]

const MULTI_PLATFORM_COLON_RE =
  /(?:^|(?<![A-Za-z0-9_/]))(?:onlyfans|of|fansly|umate|myfans|candfans|patreon|twitter|twi|tw|x|instagram|ins|ig|推特|推)(?:\s*\/\s*(?:onlyfans|of|fansly|umate|myfans|candfans|patreon|twitter|twi|tw|x|instagram|ins|ig|推特|推)){1,4}\s*[:：]@?([A-Za-z0-9_\u4e00-\u9fff][A-Za-z0-9_.\-\u4e00-\u9fff]{2,63})(?![\w.-])/i

const DEFAULT_BLOCKED_CHANNELS = [
  'yijiqwq',
  'mariobase',
  '马里奥小屋',
  'ysjof',
  'rewudingzh',
  'bierewo2',
  'jjzx08',
]

const FILENAME_HINT_STOP_WORDS = new Set([
  ...STOP_WORDS,
  'cos',
  'cosplay',
  'song',
  'clip',
  'sample',
  'omake',
  'inshot',
  'wechat',
  'rpreplay',
  'from-telegram',
  'myfans',
  'candfans',
  'umate',
  'masturbate',
  'preview',
  'trailer',
  'teaser',
  'full',
  'part',
  'img',
  'vid',
  'mov',
  'dsc',
  'pxl',
  'rec',
  'screenrecording',
  '福利',
  '高清',
  '完整版',
  '自拍',
  '合集',
  '原版',
  '流出',
  '无码',
  '有码',
  '中字',
  '中文字幕',
  '字幕',
  '精选',
  '独家',
  '会员',
  '定制',
  '私拍',
  '福利姬',
  '网红',
  '宵夜',
  '电报',
  '搬运',
  '资源',
  '探花',
  '麻豆',
  '糖心',
  '推特',
])

const NON_CREATOR_TECH_PREFIX_RE =
  /^(?:(?:VID|VIDEO|IMG|MOV|DSC|PXL|REC|CLIP|EDIT|SCREEN|EXPORT|FINAL|RECORDING|CAMERA|RPReplay|InShot|WeChat|From|ScreenRecording)(?:[_\-.]|$)|myfans\d{4,})/i

const DATE_LIKE_RE = /^(?:(?:19|20)\d{6}|\d{6}|\d{4}[-_]\d{2}[-_]\d{2})$/

export function isTelegramWatermarkText(raw: string): boolean {
  const normalized = raw.normalize('NFKC').trim()
  if (!normalized) return false
  return TELEGRAM_WM_CONTEXT_RE.test(normalized)
}

function validNoAtWatermarkHandle(raw: string): string | null {
  const handle = raw.replace(/\.+$/, '')
  if (handle.length < 3 || handle.length > 64 || DOMAIN_SUFFIX_RE.test(handle)) return null
  const cjkMatches = handle.match(/[\u4e00-\u9fff]/g)
  if (cjkMatches && cjkMatches.length > 0) {
    return cjkMatches.length >= 2 ? handle : null
  }
  if (
    handle.length >= 4 &&
    /[A-Za-z]/.test(handle) &&
    !NO_AT_HANDLE_STOPWORDS.has(handle.toLowerCase())
  ) {
    return handle
  }
  return null
}

export function extractAccountFromWatermarkText(
  raw: string,
): { handle: string; platform: string } | null {
  const text = raw.normalize('NFKC').trim().replace(/\s+/g, ' ')
  if (!text || text.length < 3 || isTelegramWatermarkText(text)) return null

  for (const [pattern, platform] of WATERMARK_URL_RULES) {
    const match = pattern.exec(text)
    if (!match) continue
    const candidate = match[1].replace(/\.+$/, '')
    if (
      candidate.length >= 3 &&
      !DOMAIN_SUFFIX_RE.test(candidate) &&
      !NO_AT_HANDLE_STOPWORDS.has(candidate.toLowerCase())
    ) {
      return { handle: candidate, platform }
    }
  }

  const multi = MULTI_PLATFORM_COLON_RE.exec(text)
  if (multi) {
    const valid = validNoAtWatermarkHandle(multi[1])
    if (valid) {
      return { handle: valid, platform: 'unknown' }
    }
  }

  return null
}

export function extractAccountHandleFromWatermarkText(raw: string): string | null {
  return extractAccountFromWatermarkText(raw)?.handle ?? null
}

export function stripDomainSuffix(value: string): string {
  return value
    .trim()
    .replace(/^(?:https?:\/\/)?(?:www\.)?/i, '')
    .replace(/^@+/, '')
    .replace(DOMAIN_SUFFIX_RE, '')
    .trim()
}

export function collectTelegramTokens(
  allMarks?: { token?: string; text?: string; platform?: string }[],
): Set<string> {
  const tokens = new Set<string>()
  for (const m of allMarks || []) {
    if (m.platform !== 'Telegram') continue
    const token = normPersonText((m.token || m.text || '').replace(/^@+/, ''))
    if (token) tokens.add(token)
  }
  return tokens
}

export function isTelegramTwinMark(
  mark: { token?: string; text?: string; platform?: string },
  allMarks?: { token?: string; text?: string; platform?: string }[],
): boolean {
  if (mark.platform === 'Telegram') return true
  if (mark.platform && mark.platform !== 'unknown') return false
  const token = normPersonText((mark.token || mark.text || '').replace(/^@+/, ''))
  if (!token) return false
  return collectTelegramTokens(allMarks).has(token)
}

function isTelegramMarkOrText(
  mark: { token?: string; text?: string; platform?: string },
  allMarks?: { token?: string; text?: string; platform?: string }[],
): boolean {
  return (
    isTelegramTwinMark(mark, allMarks) ||
    isTelegramWatermarkText(mark.text || '') ||
    isTelegramWatermarkText(mark.token || '')
  )
}

export function isSiteNoiseWatermarkText(raw: string): boolean {
  const norm = normPersonText(raw).replace(WATERMARK_EDGE_PUNCT_RE, '')
  if (!norm) return false
  const compact = compactPersonText(norm)
  if (SITE_NOISE_PREFIXES.has(norm) || (compact && SITE_NOISE_PREFIXES.has(compact))) {
    return true
  }
  const firstWord = norm.split(/[\s_.\-/\\:：()（）[\]【】「」『』]+/u).find(Boolean)
  return Boolean(firstWord && SITE_NOISE_PREFIXES.has(firstWord))
}

export function isRememberableWatermark(
  mark: { key?: string; kind?: string; platform?: string; token?: string; text?: string },
  allMarks?: { token?: string; text?: string; platform?: string }[],
  targetKind: 'creator' | 'channel' = 'creator',
): boolean {
  if (targetKind === 'channel') return false
  if (!mark.key || (mark.kind !== 'account' && mark.kind !== 'text')) return false
  const rawValue = mark.token || mark.text || ''
  if (isTelegramMarkOrText(mark, allMarks)) return false
  if (mark.kind === 'text') {
    const extracted = extractAccountHandleFromWatermarkText(mark.text || rawValue)
    if (extracted) {
      return !STOP_WORDS.has(stemPersonText(extracted)) && !isSiteNoiseWatermarkText(extracted)
    }
    if (isSiteNoiseWatermarkText(mark.text || rawValue)) return false
    return isUsableTextClue(stripDomainSuffix(rawValue))
  }
  const token = stripDomainSuffix(rawValue)
  return Boolean(
    token &&
      !STOP_WORDS.has(stemPersonText(token)) &&
      !isSiteNoiseWatermarkText(token) &&
      !isSiteNoiseWatermarkText(rawValue),
  )
}

export function normPersonText(value: string): string {
  return value.trim().normalize('NFKC').toLowerCase()
}

export function stemPersonText(value: string): string {
  return normPersonText(value).replace(/^[_\-.\s]+|[_\-.\s]+$/g, '')
}

export function compactPersonText(value: string): string {
  return normPersonText(value).replace(/[\p{P}\p{S}\s]+/gu, '')
}

export function splitPersonSegments(value: string): string[] {
  return normPersonText(value)
    .split(/[_\-.\s/()（）\[\]【】]+/u)
    .filter(Boolean)
}

function charLen(value: string): number {
  return Array.from(value).length
}

/**
 * Single-edit distance (insert, delete, substitute, adjacent transposition)
 * with digit protection so distinct numeric suffixes do not falsely collide.
 */
export function isOneEditPerson(a: string, b: string): boolean {
  const charsA = Array.from(a)
  const charsB = Array.from(b)
  if (Math.abs(charsA.length - charsB.length) > 1 || a === b) return false

  let oneEdit = false
  if (charsA.length !== charsB.length) {
    const longer = charsA.length > charsB.length ? charsA : charsB
    const shorter = charsA.length > charsB.length ? charsB : charsA
    let i = 0
    while (i < shorter.length && longer[i] === shorter[i]) i++
    oneEdit = longer.slice(i + 1).join('') === shorter.slice(i).join('')
  } else {
    let i = 0
    while (i < charsA.length && charsA[i] === charsB[i]) i++
    const restMatch = charsA.slice(i + 1).join('') === charsB.slice(i + 1).join('')
    const swapMatch =
      i + 1 < charsA.length &&
      charsA[i] === charsB[i + 1] &&
      charsA[i + 1] === charsB[i] &&
      charsA.slice(i + 2).join('') === charsB.slice(i + 2).join('')
    oneEdit = restMatch || swapMatch
  }
  if (!oneEdit) return false

  const digitsA = (a.match(/\d/g) || []).join('')
  const digitsB = (b.match(/\d/g) || []).join('')
  if (digitsA === digitsB) return true
  if (Math.abs(digitsA.length - digitsB.length) === 1 && (a.startsWith(b) || b.startsWith(a))) {
    const longer = a.length > b.length ? a : b
    return /\d$/.test(longer)
  }
  return false
}

function isUsableTextClue(raw: string): boolean {
  if (isSiteNoiseWatermarkText(raw)) return false
  const n = normPersonText(raw)
  if (!n || n.includes('/') || n.includes('\\')) return false
  if (/^\d+$/.test(n) || /^\d+[pvg](?:\d+[pvg])*$/i.test(n)) return false
  const s = stemPersonText(n)
  if (!s || STOP_WORDS.has(s) || STOP_WORDS.has(compactPersonText(s))) return false
  if (HAN_RE.test(s)) return charLen(s) >= 2
  return charLen(compactPersonText(s)) >= 2
}

interface ClueItem {
  value: string
  fromTextCandidate: boolean
  fromFilenameHint?: boolean
  box?: number[]
}

function buildBlockedChannelSet(blockedChannels: readonly string[] = []): Set<string> {
  const set = new Set<string>()
  for (const raw of [...DEFAULT_BLOCKED_CHANNELS, ...blockedChannels]) {
    const trimmed = raw.trim().replace(/^@+/, '').replace(/^tg@/i, '')
    if (!trimmed) continue
    const n = normPersonText(trimmed)
    const c = compactPersonText(trimmed)
    if (n) set.add(n)
    if (c) set.add(c)
  }
  return set
}

function caseTransitionCount(ascii: string): number {
  let prev: 'u' | 'l' | null = null
  let transitions = 0
  for (const ch of ascii) {
    if (ch >= 'A' && ch <= 'Z') {
      if (prev === 'l') transitions++
      prev = 'u'
    } else if (ch >= 'a' && ch <= 'z') {
      if (prev === 'u') transitions++
      prev = 'l'
    }
  }
  return transitions
}

function isPlausibleCreatorLatin(candidate: string): boolean {
  if (/_[0-9]+$/.test(candidate)) return false
  if (/\d{6,}/.test(candidate) || /_(?:edit|final|clip|cut|raw|copy|export|v\d+)$/i.test(candidate)) return false
  if (/^[0-9a-f]{8,}$/i.test(candidate)) return false
  const letters = candidate.match(/[A-Za-z]/g) || []
  if (letters.length < 4) return false
  const hasUpper = /[A-Z]/.test(candidate)
  const hasLower = /[a-z]/.test(candidate)
  const hasDigit = /[0-9]/.test(candidate)
  if (hasUpper && hasLower && hasDigit) return false
  if (caseTransitionCount(candidate) > 3) return false
  const vowels = (candidate.match(/[aeiouy]/gi) || []).length
  if (vowels < 2 || vowels / letters.length < 0.2) return false
  return true
}

function isValidFilenameCreatorHint(raw: string, blockedSet: ReadonlySet<string>): boolean {
  const candidate = raw.normalize('NFC').trim()
  if (!candidate) return false
  if (/[\\/@#\s\x00-\x1f。！？!?、，,]/.test(candidate)) return false
  if (isTelegramWatermarkText(candidate) || DOMAIN_SUFFIX_RE.test(candidate.toLowerCase())) return false
  const norm = normPersonText(candidate)
  const compact = compactPersonText(candidate)
  if (!norm || blockedSet.has(norm) || (compact && blockedSet.has(compact))) return false
  if (FILENAME_HINT_STOP_WORDS.has(norm) || (compact && FILENAME_HINT_STOP_WORDS.has(compact))) return false
  if (/^\d+$/.test(candidate) || /^[0-9a-f]{8,}$/i.test(candidate) || DATE_LIKE_RE.test(candidate)) {
    return false
  }
  if (NON_CREATOR_TECH_PREFIX_RE.test(candidate)) return false
  if (KANA_OR_HAN_RE.test(candidate)) {
    const len = charLen(candidate)
    return len >= 2 && len <= 20
  }
  const len = charLen(candidate)
  if (len < 3 || len > 40) return false
  if (!/^[A-Za-z0-9_][A-Za-z0-9_.-]*$/.test(candidate)) return false
  return (candidate.match(/[A-Za-z]/g) || []).length >= 2
}

export function extractFilenameNameHints(
  name: string,
  blockedChannels: readonly string[] = [],
): string[] {
  const base = name.split(/[/\\]/).pop()?.trim() || ''
  if (!base) return []
  const dot = base.lastIndexOf('.')
  const stem = (
    dot > 0 && base.length - dot - 1 >= 1 && base.length - dot - 1 <= 6
      ? base.slice(0, dot)
      : base
  )
    .normalize('NFC')
    .trim()
  if (!stem) return []

  const blockedSet = buildBlockedChannelSet(blockedChannels)
  const results: string[] = []
  const seen = new Set<string>()
  const pushValid = (raw: string) => {
    const cleaned = raw.trim()
    if (!isValidFilenameCreatorHint(cleaned, blockedSet)) return
    const key = normPersonText(cleaned)
    if (!seen.has(key)) {
      seen.add(key)
      results.push(cleaned)
    }
  }

  // 1. Downloader `<handle>-<seq/hash>-<hash>`
  const downloaderMatch = stem.match(
    /^([A-Za-z0-9_][A-Za-z0-9_.]{2,39})-(?:\d{1,6}|[A-Za-z0-9_]{6,16})-([A-Za-z0-9_]{6,16})(?:\s*(?:\(\d+\)|（\d+）|_\d+))*$/,
  )
  if (downloaderMatch) {
    const [, handle, tailHash] = downloaderMatch
    const tailLooksHash =
      (/[0-9]/.test(tailHash) && /[A-Za-z]/.test(tailHash)) ||
      (/[A-Z]/.test(tailHash) && /[a-z]/.test(tailHash))
    if (tailLooksHash) {
      pushValid(handle)
      return results
    }
  }

  // 2. 8-hex prefix + creator + required 4-6 digit date (or clean latin handle)
  const hexPrefixMatch = stem.match(/^[0-9a-f]{8}_(.+)$/i)
  if (hexPrefixMatch) {
    const rest = hexPrefixMatch[1].replace(/(?:\s*(?:\(\d+\)|（\d+）))+$/u, '').replace(/_+$/u, '').trim()
    const cjkMatch = rest.match(
      /^([\p{Script=Han}\p{Script=Hiragana}\p{Script=Katakana}ー々]{2,20}?)\d{4,6}$/u,
    )
    if (cjkMatch) {
      pushValid(cjkMatch[1])
      return results
    }
    const latinMatch = rest.match(/^(?:\d{1,2})?([A-Za-z][A-Za-z0-9]{4,29})$/)
    if (latinMatch && isPlausibleCreatorLatin(latinMatch[1])) {
      pushValid(latinMatch[1])
      return results
    }
    return results
  }

  // 3. Leading ASCII creator + `cosplay` description
  const cosplayMatch = stem.match(/^([A-Za-z][A-Za-z0-9_.]{2,39})[\s_]+cosplay(?:[\s_-]|$)/i)
  if (cosplayMatch) {
    pushValid(cosplayMatch[1])
    return results
  }

  // 4. Chinese bracket prefix `【Creator】`
  const bracketMatch = stem.match(
    /^【([^【】\s/\\@#]{2,24})】(?:\s*(?:\(\d+\)|（\d+）|_\d+|-\d+))*$/u,
  )
  if (bracketMatch) {
    pushValid(bracketMatch[1])
    return results
  }

  // 5. Clean standalone single-creator ASCII name
  const soloMatch = stem.match(/^([A-Za-z][A-Za-z0-9_]{4,35})$/)
  if (soloMatch && isPlausibleCreatorLatin(soloMatch[1])) {
    pushValid(soloMatch[1])
  }

  return results
}

interface RelatedHit {
  relevance: number
  reason: string
  matchedTasks: Set<string>
}

function boxesAdjacent(boxA?: number[], boxB?: number[]): boolean {
  if (!boxA || !boxB || boxA.length !== 4 || boxB.length !== 4) return false
  const [ax1, ay1, ax2, ay2] = boxA
  const [bx1, by1, bx2, by2] = boxB
  if (![ax1, ay1, ax2, ay2, bx1, by1, bx2, by2].every(Number.isFinite)) return false
  const heightA = Math.max(1, ay2 - ay1)
  const heightB = Math.max(1, by2 - by1)
  const overlapY = Math.min(ay2, by2) - Math.max(ay1, by1)
  if (overlapY < Math.min(heightA, heightB) * 0.25) return false
  const gap = bx1 - ax2
  const maxGap = Math.max(40, Math.max(heightA, heightB) * 1.5)
  return bx1 >= ax1 && gap >= -20 && gap <= maxGap
}

function timestampValue(recentAt?: string): number {
  if (!recentAt) return 0
  const parsed = Date.parse(recentAt.includes('T') ? recentAt : `${recentAt.replace(' ', 'T')}Z`)
  return Number.isFinite(parsed) ? parsed : 0
}

function validateHintName(raw: string): boolean {
  const trimmed = raw.trim()
  return Boolean(trimmed && trimmed.length <= 120 && !/[\\/\x00-\x1f]/.test(trimmed) && trimmed !== '.' && trimmed !== '..')
}

export function buildPickerRecommendations(
  tasks: ProcessingTask[],
  people: PersonChoice[],
  groupLabel?: string | null,
  targetKind: 'creator' | 'channel' = 'creator',
  blockedChannels: readonly string[] = [],
): PickerRecommendationResult {
  if (!tasks.length) {
    return { suggestions: [], related: [], nameHints: [] }
  }

  const catalogMap = new Map(people.map(p => [p.name, p]))
  const catalogReady = people.length > 0

  const toThumbUrl = (raw?: string | null): string | null => {
    if (!raw) return null
    return raw.startsWith('/thumb?') || raw.startsWith('http') || raw.startsWith('/')
      ? raw.startsWith('/home/') || raw.startsWith('/data/') || raw.startsWith('/mnt/') || raw.startsWith('/private/')
        ? `/thumb?p=${encodeURIComponent(raw)}`
        : raw
      : `/thumb?p=${encodeURIComponent(raw)}`
  }

  // 1. Direct candidates from task.data.candidates and task.data.face.matches
  const directMap = new Map<
    string,
    {
      seenTasks: Set<string>
      sim?: number
      thumb: string | null
      face_thumb: string | null
      face_support?: number
      face_timestamp?: number
      sources: Set<string>
    }
  >()
  const ensureDirect = (name: string, fallbackThumb: string | null, taskVid: string) => {
    let entry = directMap.get(name)
    if (!entry) {
      entry = {
        seenTasks: new Set(),
        sim: undefined,
        thumb: fallbackThumb,
        face_thumb: null,
        sources: new Set<string>(),
      }
      directMap.set(name, entry)
    }
    entry.seenTasks.add(taskVid)
    if (!entry.thumb && fallbackThumb) entry.thumb = fallbackThumb
    return entry
  }
  const offerFaceStats = (
    entry: {
      sim?: number
      face_thumb: string | null
      face_support?: number
      face_timestamp?: number
    },
    score?: number,
    support?: number,
    thumb?: string,
    timestamp?: number,
  ) => {
    const formattedThumb = toThumbUrl(thumb)
    const isBetter = typeof score === 'number' && (entry.sim === undefined || score > entry.sim)
    if (isBetter) {
      entry.sim = score
      if (typeof support === 'number') entry.face_support = support
      if (formattedThumb) entry.face_thumb = formattedThumb
      if (typeof timestamp === 'number') entry.face_timestamp = timestamp
    } else {
      if (!entry.face_thumb && formattedThumb) entry.face_thumb = formattedThumb
      if (entry.face_support === undefined && typeof support === 'number') entry.face_support = support
      if (entry.face_timestamp === undefined && typeof timestamp === 'number') entry.face_timestamp = timestamp
    }
  }

  for (const t of tasks) {
    const faceThumb = toThumbUrl(t.data?.face?.thumbs?.[0])
    const tMarks = t.data?.watermark?.candidates || []
    const tMarkByKey = new Map(tMarks.map(m => [m.key, m]))
    for (const c of t.data?.candidates || []) {
      const candKind = c.target_kind || 'creator'
      if (targetKind === 'channel' && candKind !== 'channel') continue
      if (targetKind === 'creator' && candKind === 'channel') continue
      const onlyUnconfirmedTgTwin =
        targetKind !== 'channel' &&
        (c.evidence?.length || 0) > 0 &&
        c.evidence.every(
          e =>
            e.source === 'watermark' &&
            e.confirmed !== true &&
            Boolean(e.key && tMarkByKey.get(e.key) && isTelegramTwinMark(tMarkByKey.get(e.key)!, tMarks)),
        )
      if (onlyUnconfirmedTgTwin) continue
      const prev = ensureDirect(c.name, faceThumb, t.vid)
      for (const s of c.sources || []) prev.sources.add(s)
      for (const e of c.evidence || []) {
        if (e.source === 'face') {
          offerFaceStats(prev, e.score, e.support, e.thumb, e.timestamp)
        }
      }
      if (typeof (c as { score?: unknown }).score === 'number') {
        offerFaceStats(prev, (c as { score: number }).score)
      }
    }
    if (targetKind !== 'channel') {
      for (const m of t.data?.face?.matches || []) {
        if (!m?.name) continue
        const prev = ensureDirect(m.name, faceThumb, t.vid)
        prev.sources.add(m.source || 'face')
        offerFaceStats(prev, m.score, m.support, m.thumb, m.timestamp)
      }
    }
  }

  const directEntries: PersonChoice[] = [...directMap.entries()].map(([name, info]) => {
    const existing = catalogMap.get(name)
    const count = info.seenTasks.size
    const parts: string[] = []
    if (tasks.length > 1) parts.push(`${count}/${tasks.length} 命中`)
    if (info.sources.has('watermark')) parts.push('水印线索')
    if (info.sources.has('folder')) parts.push('目录线索')
    if (info.sim !== undefined) {
      parts.push(
        `人脸 ${info.sim.toFixed(3)}${typeof info.face_support === 'number' ? ` · ${info.face_support} 张脸` : ''}`,
      )
    } else if (info.sources.has('face')) {
      parts.push('人脸匹配')
    }
    const sortScore =
      (info.sources.has('watermark') ? 1_000_000 : 0) + count * 1000 + (info.sim ?? 0) * 100
    return {
      name,
      rep_thumb: existing?.rep_thumb || info.face_thumb || info.thumb || null,
      aliases: existing?.aliases,
      sim: info.sim,
      face_thumb: info.face_thumb,
      face_support: info.face_support,
      face_timestamp: info.face_timestamp,
      sources: [...info.sources],
      recent_at: existing?.recent_at,
      match_count: count,
      match_reason: parts.join(' · ') || `${count}/${tasks.length} 命中`,
      tier: 'candidate',
      is_new: catalogReady && !existing,
      relevance: sortScore,
    }
  })

  const directExisting = directEntries
    .filter(c => !c.is_new)
    .sort((a, b) => (b.relevance || 0) - (a.relevance || 0) || a.name.localeCompare(b.name, 'zh-CN'))
  const directNew = directEntries
    .filter(c => c.is_new)
    .sort((a, b) => (b.relevance || 0) - (a.relevance || 0) || a.name.localeCompare(b.name, 'zh-CN'))

  const directNormNames = new Set(directEntries.map(c => normPersonText(c.name)))
  const directExactNames = new Set(directEntries.map(c => c.name))

  // 2. Collect per-task clues for cross-person recall and nameHints
  const perTaskClues = tasks.map(task => {
    const accountClues: ClueItem[] = []
    const textClues: ClueItem[] = []
    const seenAccount = new Set<string>()
    const seenText = new Set<string>()

    const pushAccount = (
      raw: string | undefined | null,
      fromTextCandidate = false,
      box?: number[],
      fromFilenameHint = false,
    ) => {
      if (!raw) return
      const cleaned = raw.replace(/^@+/, '').trim()
      if (!cleaned) return
      const n = normPersonText(cleaned)
      if (!n || STOP_WORDS.has(stemPersonText(n))) return
      const key = `${n}|${fromTextCandidate ? 1 : 0}|${fromFilenameHint ? 1 : 0}`
      if (!seenAccount.has(key)) {
        seenAccount.add(key)
        accountClues.push({ value: cleaned, fromTextCandidate, fromFilenameHint, box })
      }
    }

    const pushText = (raw: string | undefined | null, box?: number[]) => {
      if (!raw) return
      const cleaned = raw.replace(/^@+/, '').trim()
      if (!isUsableTextClue(cleaned)) return
      const n = normPersonText(cleaned)
      if (!seenText.has(n)) {
        seenText.add(n)
        textClues.push({ value: cleaned, fromTextCandidate: false, box })
      }
    }

    const tMarks = task.data?.watermark?.candidates || []
    if (targetKind === 'channel') {
      for (const c of task.data?.candidates || []) {
        if (c.target_kind === 'channel') pushAccount(c.name)
      }
      for (const tc of task.data?.text_candidates || []) {
        if (tc.target_kind === 'channel') pushAccount(tc.name, true)
      }
      for (const wm of tMarks) {
        const stripped = stripDomainSuffix(wm.token || wm.text || '')
        if (wm.kind === 'account') {
          pushAccount(stripped || wm.token || wm.text, false, wm.box)
        } else if (wm.kind === 'text') {
          pushText(stripped || wm.token || wm.text, wm.box)
        }
      }
    } else {
      for (const c of task.data?.candidates || []) {
        if (c.target_kind !== 'channel') pushAccount(c.name)
      }
      for (const tc of task.data?.text_candidates || []) {
        if (tc.target_kind !== 'channel') pushAccount(tc.name, true)
      }
      for (const f of task.data?.folder || []) pushAccount(f.name)
      for (const wm of tMarks) {
        const rawMarkText = wm.token || wm.text || ''
        if (isTelegramMarkOrText(wm, tMarks)) continue
        if (wm.kind === 'text') {
          const extracted = extractAccountHandleFromWatermarkText(wm.text || rawMarkText)
          if (extracted) {
            pushAccount(extracted, false, wm.box)
            continue
          }
        }
        const stripped = stripDomainSuffix(rawMarkText)
        if (wm.kind === 'account') {
          pushAccount(stripped || rawMarkText, false, wm.box)
        } else if (wm.kind === 'text') {
          pushText(stripped || rawMarkText, wm.box)
        }
      }
      for (const hint of extractFilenameNameHints(task.name || '', blockedChannels)) {
        pushAccount(hint, false, undefined, true)
      }
    }
    if (groupLabel && targetKind !== 'channel') pushAccount(groupLabel)

    return { taskVid: task.vid, accountClues, textClues }
  })

  // 3. Score every existing person not already in direct candidates
  const relatedScored: PersonChoice[] = []
  for (const person of people) {
    if (directExactNames.has(person.name) || directNormNames.has(normPersonText(person.name))) {
      continue
    }
    const targets: { raw: string; isAlias: boolean }[] = [
      { raw: person.name, isAlias: false },
      ...(person.aliases || []).map(a => ({ raw: a, isAlias: true })),
    ]

    let best: RelatedHit | null = null
    const offer = (relevance: number, reason: string, taskVid: string) => {
      if (!best || relevance > best.relevance) {
        best = { relevance, reason, matchedTasks: new Set([taskVid]) }
      } else if (relevance === best.relevance) {
        best.matchedTasks.add(taskVid)
      }
    }

    for (const { taskVid, accountClues, textClues } of perTaskClues) {
      for (const target of targets) {
        const tNorm = normPersonText(target.raw)
        const tCompact = compactPersonText(target.raw)
        const tSegments = splitPersonSegments(target.raw)
        const tHasHan = HAN_RE.test(tNorm)
        const tLatin = /^[a-z0-9_.-]+$/i.test(tCompact)

        // 100: exact name/alias hit in account clues or text_candidates
        for (const clue of accountClues) {
          const cNorm = normPersonText(clue.value)
          if (cNorm && cNorm === tNorm) {
            const label = target.isAlias
              ? `别名命中 · ${clue.value}`
              : clue.fromFilenameHint
                ? `文件名线索 · ${clue.value}`
                : clue.fromTextCandidate
                  ? `文字线索 · ${clue.value}`
                  : `线索命中 · ${clue.value}`
            offer(100, label, taskVid)
          }
        }

        // 96: same-video watermark join (account + non-TG text fragment)
        if (tCompact) {
          for (const acc of accountClues) {
            if (acc.fromFilenameHint) continue
            const accStem = stemPersonText(acc.value)
            const accCompact = compactPersonText(acc.value)
            if (charLen(accStem) < 3 || !accCompact) continue
            for (const txt of textClues) {
              const txtStem = stemPersonText(txt.value)
              const txtCompact = compactPersonText(txt.value)
              if (charLen(txtStem) < 2 || !txtCompact) continue
              if (accCompact + txtCompact === tCompact || txtCompact + accCompact === tCompact) {
                offer(96, `水印拼接 · ${acc.value} + ${txt.value}`, taskVid)
              }
            }
          }
        }

        // 92: non-stopword text watermark exact match
        for (const txt of textClues) {
          const cNorm = normPersonText(txt.value)
          const cCompact = compactPersonText(txt.value)
          const validTextLen = HAN_RE.test(cNorm) ? charLen(cNorm) >= 2 : charLen(cCompact) >= 4
          if (!validTextLen) continue
          if (cNorm === tNorm || (cCompact && cCompact === tCompact)) {
            offer(92, `水印文字 · ${txt.value}`, taskVid)
          }
        }

        // 90: symbol-stripped compact equality (e.g. sakuj == saku_j, Hime Tsu == hime_tsu)
        if (tCompact) {
          for (const clue of accountClues) {
            const cCompact = compactPersonText(clue.value)
            const validCompactLen = HAN_RE.test(cCompact) ? charLen(cCompact) >= 2 : charLen(cCompact) >= 4
            if (validCompactLen && cCompact === tCompact) {
              offer(90, `去符号一致 · ${clue.value}`, taskVid)
            }
          }
        }

        // 85: word/underscore segment prefix association (e.g. Hime_ -> hime_tsu, luna -> luna_bunny, kriim -> kriim_brd)
        for (const clue of accountClues) {
          const cNorm = normPersonText(clue.value)
          const cStem = stemPersonText(clue.value)
          const hasHan = HAN_RE.test(cStem)
          const segMatch = (charLen(cStem) >= 3 || (hasHan && charLen(cStem) >= 2)) && tSegments[0] === cStem
          const delimPrefix = /[_\-.]$/.test(cNorm) && charLen(cStem) >= 3 && tNorm.startsWith(cNorm)
          if (segMatch || delimPrefix) {
            offer(85, `前缀关联 · ${clue.value}`, taskVid)
          }
        }

        // 78: strong prefix / reverse truncation association (e.g. arymi -> aryminh, cocop -> cocopie0218, raikun3255 -> raikun325)
        for (const clue of accountClues) {
          const cStem = stemPersonText(clue.value)
          const cLen = charLen(cStem)
          const tLen = charLen(tNorm)
          const forward = cLen >= 4 && tNorm.startsWith(cStem) && tLen > 0 && cLen / tLen >= 0.4
          const reverse = tLen >= 5 && cStem.startsWith(tNorm) && cLen > 0 && tLen / cLen >= 0.7
          if (forward || reverse) {
            offer(78, `前缀关联 · ${clue.value}`, taskVid)
          }
        }

        // 70: 1-edit approximate spelling on latin handles >= 6 chars
        if (tLatin && !tHasHan && charLen(tCompact) >= 6) {
          for (const clue of accountClues) {
            const cCompact = compactPersonText(clue.value)
            if (/^[a-z0-9]+$/i.test(cCompact) && charLen(cCompact) >= 6 && isOneEditPerson(cCompact, tCompact)) {
              offer(70, `近似拼写 · ${clue.value}`, taskVid)
            }
          }
        }
      }
    }

    if (best !== null) {
      const hit: RelatedHit = best
      relatedScored.push({
        name: person.name,
        rep_thumb: person.rep_thumb,
        aliases: person.aliases,
        recent_at: person.recent_at,
        match_count: hit.matchedTasks.size,
        match_reason: hit.reason,
        tier: 'related',
        is_new: false,
        relevance: hit.relevance,
      })
    }
  }

  relatedScored.sort(
    (a, b) =>
      (b.relevance || 0) - (a.relevance || 0) ||
      (b.match_count || 0) - (a.match_count || 0) ||
      timestampValue(b.recent_at) - timestampValue(a.recent_at) ||
      a.name.localeCompare(b.name, 'zh-CN'),
  )
  const related = relatedScored.slice(0, 5)
  const strongRelated = related.filter(r => (r.relevance || 0) >= 85)
  const weakRelated = related.filter(r => (r.relevance || 0) < 85)

  const suggestions: PersonChoice[] = [
    ...directExisting,
    ...strongRelated,
    ...directNew,
    ...weakRelated,
  ]

  // 4. Name hints for creating new people (plus box-adjacent join clues)
  const hintMap = new Map<string, string>()
  const seenHintNorm = new Set<string>()
  const addHint = (raw: string | undefined, source: string) => {
    if (!raw) return
    const cleaned = raw.trim()
    const normKey = normPersonText(cleaned)
    if (!validateHintName(cleaned) || hintMap.has(cleaned) || seenHintNorm.has(normKey)) return
    hintMap.set(cleaned, source)
    seenHintNorm.add(normKey)
  }

  for (const t of tasks) {
    for (const c of t.data?.candidates || []) addHint(c.name, '候选线索')
    const wms = t.data?.watermark?.candidates || []
    const deferredPlainTextMarks: { text: string; source: string }[] = []
    for (const w of wms) {
      const rawText = w.token || w.text || ''
      if (w.platform === 'Telegram') continue
      if (targetKind !== 'channel' && isTelegramMarkOrText(w, wms)) {
        continue
      }
      if (targetKind !== 'channel' && w.kind === 'text') {
        const extracted = extractAccountFromWatermarkText(w.text || rawText)
        if (extracted) {
          if (
            !STOP_WORDS.has(stemPersonText(extracted.handle)) &&
            !isSiteNoiseWatermarkText(extracted.handle)
          ) {
            addHint(
              extracted.handle,
              extracted.platform !== 'unknown' ? `${extracted.platform}水印` : '水印线索',
            )
          }
          continue
        }
      }
      const token = rawText.replace(/^@+/, '').trim()
      if (token.length >= 2 && token.length <= 60) {
        const source = w.platform && w.platform !== 'unknown' ? `${w.platform}水印` : '水印线索'
        if (w.kind === 'text') {
          if (isUsableTextClue(stripDomainSuffix(token)) && !isSiteNoiseWatermarkText(w.text || token)) {
            deferredPlainTextMarks.push({ text: token, source })
          }
        } else if (!STOP_WORDS.has(stemPersonText(token)) && !isSiteNoiseWatermarkText(w.text || token)) {
          addHint(token, source)
        }
      }
    }
    // Box-adjacent account + short text join hints (e.g. fansly.com/Hime_ + Tsu -> Hime_Tsu)
    for (const acc of wms) {
      if (acc.platform === 'Telegram' || acc.kind !== 'account') continue
      const accToken = (acc.token || '').replace(/^@+/, '').trim()
      if (charLen(stemPersonText(accToken)) < 3) continue
      for (const txt of wms) {
        if (txt.platform === 'Telegram' || txt.kind !== 'text') continue
        const txtToken = (txt.token || txt.text || '').trim()
        if (!/^[a-z0-9]{2,16}$/i.test(txtToken) || STOP_WORDS.has(txtToken.toLowerCase())) continue
        if (boxesAdjacent(acc.box, txt.box)) {
          const joiner = accToken.endsWith('_') || accToken.endsWith('-') ? '' : '_'
          addHint(`${accToken}${joiner}${txtToken}`, '水印拼接')
        }
      }
    }
    for (const f of t.data?.folder || []) addHint(f.name, '目录线索')
    if (targetKind !== 'channel') {
      for (const hint of extractFilenameNameHints(t.name || '', blockedChannels)) {
        addHint(hint, '文件名线索')
      }
    }
    for (const item of deferredPlainTextMarks) {
      addHint(item.text, item.source)
    }
  }

  const nameHints: PersonNameHint[] = [...hintMap.entries()]
    .slice(0, 6)
    .map(([name, source]) => ({ name, source }))

  return { suggestions, related, nameHints }
}

function searchScore(person: { name: string; aliases?: string[] }, query: string): number {
  const qNorm = normPersonText(query)
  if (!qNorm) return 1
  const qCompact = compactPersonText(query)
  const pNorm = normPersonText(person.name)
  const pCompact = compactPersonText(person.name)
  const aliases = person.aliases || []

  if (pNorm === qNorm) return 100
  if (aliases.some(a => normPersonText(a) === qNorm)) return 95
  if (pNorm.startsWith(qNorm) || aliases.some(a => normPersonText(a).startsWith(qNorm))) return 88

  if (qCompact && (pCompact === qCompact || aliases.some(a => compactPersonText(a) === qCompact))) {
    return 84
  }
  if (
    charLen(qCompact) >= 2 &&
    (pCompact.includes(qCompact) || aliases.some(a => compactPersonText(a).includes(qCompact)))
  ) {
    return 76
  }
  if (matchesAllWords(person, query)) return 70

  if (/^[a-z0-9]+$/i.test(qCompact) && charLen(qCompact) >= 5) {
    if (/^[a-z0-9]+$/i.test(pCompact) && isOneEditPerson(qCompact, pCompact)) return 60
    if (aliases.some(a => {
      const ac = compactPersonText(a)
      return /^[a-z0-9]+$/i.test(ac) && isOneEditPerson(qCompact, ac)
    })) {
      return 60
    }
  }
  return 0
}

export function rankPersonChoices<T extends { name: string; aliases?: string[] }>(
  choices: T[],
  query: string,
): T[] {
  const trimmed = query.trim()
  if (!trimmed) return choices
  return choices
    .map((person, index) => ({ person, index, score: searchScore(person, trimmed) }))
    .filter(entry => entry.score > 0)
    .sort((a, b) => b.score - a.score || a.index - b.index)
    .map(entry => entry.person)
}

export function findSimilarExistingPeople<T extends { name: string; aliases?: string[] }>(
  people: T[],
  draft: string,
  limit = 3,
): T[] {
  const normalizedDraft = normPersonText(draft)
  const compactDraft = compactPersonText(draft)
  if (charLen(compactDraft || normalizedDraft) < 2) return []

  const nonExact = people.filter(
    p =>
      normPersonText(p.name) !== normalizedDraft &&
      !(p.aliases || []).some(a => normPersonText(a) === normalizedDraft),
  )

  const scored: { person: T; score: number }[] = []
  for (const person of nonExact) {
    let score = searchScore(person, draft)
    if (!score) {
      // Also catch prefix stem matches like draft="Hime_" against "hime_tsu" or "raikun3255" against "raikun325"
      const dStem = stemPersonText(draft)
      const targets = [person.name, ...(person.aliases || [])]
      for (const target of targets) {
        const tNorm = normPersonText(target)
        const tCompact = compactPersonText(target)
        if (charLen(dStem) >= 3 && tNorm.startsWith(dStem)) {
          score = Math.max(score, 78)
        } else if (charLen(tCompact) >= 4 && compactDraft.startsWith(tCompact)) {
          score = Math.max(score, 74)
        }
      }
    }
    if (score > 0) scored.push({ person, score })
  }

  return scored
    .sort((a, b) => b.score - a.score || a.person.name.localeCompare(b.person.name, 'zh-CN'))
    .slice(0, limit)
    .map(entry => entry.person)
}

export function watermarkMatchesPerson(
  mark: { text?: string; token?: string; platform?: string },
  person: { name: string; aliases?: string[] } | string | null | undefined,
  allMarks?: { text?: string; token?: string; kind?: string; platform?: string }[],
  targetKind: 'creator' | 'channel' = 'creator',
): boolean {
  if (!person) return false
  const rawInput = mark.token || mark.text || ''
  if (targetKind !== 'channel' && isTelegramMarkOrText(mark, allMarks)) {
    return false
  }
  const rawToken =
    (targetKind !== 'channel' ? extractAccountHandleFromWatermarkText(mark.text || rawInput) : null) ||
    stripDomainSuffix(rawInput)
  const markNorm = normPersonText(rawToken)
  const markStem = stemPersonText(rawToken)
  const markCompact = compactPersonText(rawToken)
  if (!markNorm || !markStem || STOP_WORDS.has(markStem) || STOP_WORDS.has(markCompact)) return false

  const targetPerson = typeof person === 'string' ? { name: person, aliases: [] } : person
  const targets = [targetPerson.name, ...(targetPerson.aliases || [])]
    .map(v => v.trim())
    .filter(Boolean)

  for (const target of targets) {
    const tNorm = normPersonText(target)
    const tCompact = compactPersonText(target)
    const tSegs = splitPersonSegments(target)
    if (!tNorm) continue

    if (markNorm === tNorm) return true
    if (
      tCompact &&
      markCompact &&
      (HAN_RE.test(markCompact) ? charLen(markCompact) >= 2 : charLen(markCompact) >= 4) &&
      markCompact === tCompact
    ) {
      return true
    }

    const segMatch =
      (charLen(markStem) >= 3 || (HAN_RE.test(markStem) && charLen(markStem) >= 2)) &&
      tSegs[0] === markStem
    const delimPrefix = /[_\-.]$/.test(markNorm) && charLen(markStem) >= 3 && tNorm.startsWith(markNorm)
    const strongPrefix =
      charLen(markStem) >= 4 &&
      tNorm.startsWith(markStem) &&
      charLen(tNorm) > 0 &&
      charLen(markStem) / charLen(tNorm) >= 0.4
    if (segMatch || delimPrefix || strongPrefix) return true

    if (tCompact && markCompact && allMarks?.length) {
      for (const other of allMarks) {
        const otherInput = other.token || other.text || ''
        if (
          other === mark ||
          (targetKind !== 'channel' && isTelegramMarkOrText(other, allMarks))
        ) {
          continue
        }
        const oRaw =
          (targetKind !== 'channel'
            ? extractAccountHandleFromWatermarkText(other.text || otherInput)
            : null) || stripDomainSuffix(otherInput)
        const oStem = stemPersonText(oRaw)
        const oCompact = compactPersonText(oRaw)
        if (
          charLen(oStem) < 2 ||
          !oCompact ||
          STOP_WORDS.has(oStem) ||
          STOP_WORDS.has(oCompact)
        ) {
          continue
        }
        if (markCompact + oCompact === tCompact || oCompact + markCompact === tCompact) {
          return true
        }
      }
    }
  }
  return false
}

export function confirmedWatermarkKeys(
  tasks: ProcessingTask[],
  personName?: string,
  targetKind: 'creator' | 'channel' = 'creator',
): Set<string> {
  const keys = new Set<string>()
  const wanted = personName ? normPersonText(personName) : ''
  for (const task of tasks) {
    for (const tc of task.data?.text_candidates || []) {
      if (tc?.source !== 'watermark' || tc.confirmed !== true || !tc.key) continue
      if ((tc.target_kind || 'creator') !== targetKind) continue
      if (wanted && normPersonText(tc.name || '') !== wanted) continue
      keys.add(tc.key)
    }
    for (const c of task.data?.candidates || []) {
      if ((c.target_kind || 'creator') !== targetKind) continue
      const candWanted = !wanted || normPersonText(c.name || '') === wanted
      for (const e of c.evidence || []) {
        if (e?.source !== 'watermark' || e.confirmed !== true || !e.key) continue
        if ((e.target_kind || c.target_kind || 'creator') !== targetKind) continue
        if (wanted && !candWanted && normPersonText(e.name || '') !== wanted) continue
        keys.add(e.key)
      }
    }
  }
  return keys
}

export interface BatchWatermarkCandidate {
  key: string
  keys: string[]
  groupKey: string
  text: string
  token: string
  kind: 'account' | 'text' | string
  platform: string
  frames: number
  score?: number
  timestamp?: number
  hitCount: number
  totalTargets: number
  isAccountLike: boolean
}

function edgePunctPenalty(raw: string): number {
  const trimmed = raw.trim()
  const cleaned = trimmed.replace(WATERMARK_EDGE_PUNCT_RE, '')
  return Math.max(0, Array.from(trimmed).length - Array.from(cleaned).length)
}

export function normalizeWatermarkRuleGroupKey(mark: {
  text?: string
  token?: string
  kind?: string
  platform?: string
}): string | null {
  const rawInput = mark.token || mark.text || ''
  if (mark.kind === 'text') {
    const extracted = extractAccountFromWatermarkText(mark.text || rawInput)
    if (extracted) {
      const plat = (
        extracted.platform && extracted.platform !== 'unknown'
          ? extracted.platform
          : mark.platform || 'unknown'
      )
        .trim()
        .toLowerCase()
      return `${plat}\0${normPersonText(extracted.handle)}`
    }
  }
  const normalizedToken = normPersonText(rawInput)
    .replace(/^@+/, '')
    .replace(WATERMARK_EDGE_PUNCT_RE, '')
    .trim()
  if (!normalizedToken) return null
  const plat = (mark.platform || 'unknown').trim().toLowerCase() || 'unknown'
  return `${plat}\0${normalizedToken}`
}

export function collectBatchWatermarkRules(
  tasks: readonly ProcessingTask[],
  targetKind: 'creator' | 'channel' = 'creator',
): BatchWatermarkCandidate[] {
  if (targetKind === 'channel' || !tasks.length) return []
  const totalTargets = tasks.length
  interface KeyEntry {
    key: string
    vids: Set<string>
    bestMark: NonNullable<NonNullable<ProcessingTask['data']['watermark']>['candidates']>[number]
    maxFrames: number
    maxScore: number
    cleanPenalty: number
    isAccount: boolean
  }
  interface GroupEntry {
    groupKey: string
    vids: Set<string>
    byKey: Map<string, KeyEntry>
    maxFrames: number
    maxScore: number
    isAccountLike: boolean
  }
  const groups = new Map<string, GroupEntry>()

  for (const task of tasks) {
    const taskMarks = task.data?.watermark?.candidates || []
    for (const mark of taskMarks) {
      if (!isRememberableWatermark(mark, taskMarks, targetKind)) continue
      const groupKey = normalizeWatermarkRuleGroupKey(mark)
      if (!groupKey) continue
      const frames = typeof mark.frames === 'number' && Number.isFinite(mark.frames) ? mark.frames : 0
      const score = typeof mark.score === 'number' && Number.isFinite(mark.score) ? mark.score : 0
      const isAccount = mark.kind === 'account'
      const accountLike =
        isAccount ||
        (mark.kind === 'text' && Boolean(extractAccountHandleFromWatermarkText(mark.text || mark.token || '')))
      let grp = groups.get(groupKey)
      if (!grp) {
        grp = {
          groupKey,
          vids: new Set(),
          byKey: new Map(),
          maxFrames: frames,
          maxScore: score,
          isAccountLike: accountLike,
        }
        groups.set(groupKey, grp)
      }
      grp.vids.add(task.vid)
      grp.maxFrames = Math.max(grp.maxFrames, frames)
      grp.maxScore = Math.max(grp.maxScore, score)
      grp.isAccountLike = grp.isAccountLike || accountLike

      const penalty = edgePunctPenalty(mark.token || mark.text || '')
      let ke = grp.byKey.get(mark.key)
      if (!ke) {
        ke = {
          key: mark.key,
          vids: new Set(),
          bestMark: mark,
          maxFrames: frames,
          maxScore: score,
          cleanPenalty: penalty,
          isAccount,
        }
        grp.byKey.set(mark.key, ke)
      }
      ke.vids.add(task.vid)
      const prevFrames =
        typeof ke.bestMark.frames === 'number' && Number.isFinite(ke.bestMark.frames) ? ke.bestMark.frames : 0
      const prevScore =
        typeof ke.bestMark.score === 'number' && Number.isFinite(ke.bestMark.score) ? ke.bestMark.score : 0
      if (frames > prevFrames || (frames === prevFrames && score > prevScore)) {
        ke.bestMark = mark
      }
      ke.maxFrames = Math.max(ke.maxFrames, frames)
      ke.maxScore = Math.max(ke.maxScore, score)
    }
  }

  const out: BatchWatermarkCandidate[] = []
  for (const grp of groups.values()) {
    const keyEntries = [...grp.byKey.values()].sort(
      (a, b) =>
        Number(b.isAccount) - Number(a.isAccount) ||
        b.vids.size - a.vids.size ||
        a.cleanPenalty - b.cleanPenalty ||
        b.maxFrames - a.maxFrames ||
        b.maxScore - a.maxScore ||
        a.key.localeCompare(b.key),
    )
    const rep = keyEntries[0]
    if (!rep) continue
    out.push({
      key: rep.key,
      keys: keyEntries.map(k => k.key),
      groupKey: grp.groupKey,
      text: rep.bestMark.text,
      token: rep.bestMark.token,
      kind: rep.bestMark.kind,
      platform: rep.bestMark.platform,
      frames: grp.maxFrames,
      score: grp.maxScore,
      timestamp: rep.bestMark.timestamp,
      hitCount: grp.vids.size,
      totalTargets,
      isAccountLike: grp.isAccountLike,
    })
  }

  return out.sort(
    (a, b) =>
      b.hitCount - a.hitCount ||
      Number(b.isAccountLike) - Number(a.isAccountLike) ||
      b.frames - a.frames ||
      (b.token || b.text || '').length - (a.token || a.text || '').length ||
      a.key.localeCompare(b.key),
  )
}

function isConfirmedBatchMark(
  mark: { key: string; keys?: readonly string[] },
  confirmedKeys: ReadonlySet<string>,
): boolean {
  if (confirmedKeys.has(mark.key)) return true
  return Boolean(mark.keys?.some(k => confirmedKeys.has(k)))
}

export function pickRuleCandidates<
  T extends {
    key: string
    keys?: readonly string[]
    kind?: string
    platform?: string
    token?: string
    text?: string
    frames?: number
    hitCount?: number
  },
>(
  commonMarks: T[],
  person: { name: string; aliases?: string[] } | null | undefined,
  allMarks: { text?: string; token?: string; kind?: string; platform?: string }[],
  tasks: ProcessingTask[],
  targetKind: 'creator' | 'channel' = 'creator',
): T[] {
  if (targetKind === 'channel') return []
  const trimmedName = person?.name?.trim()
  if (!trimmedName || !commonMarks.length) return []
  const confirmedForPerson = confirmedWatermarkKeys(tasks, trimmedName, targetKind)
  const targetNorm = normPersonText(trimmedName)
  const targetCompacts = new Set(
    [trimmedName, ...(person?.aliases || [])].map(v => compactPersonText(v)).filter(Boolean),
  )

  return commonMarks
    .filter(
      mark =>
        isRememberableWatermark(mark, allMarks, targetKind) &&
        !isConfirmedBatchMark(mark, confirmedForPerson) &&
        watermarkMatchesPerson(mark, person, allMarks, targetKind),
    )
    .sort((a, b) => {
      const aRaw = (a.token || a.text || '').replace(/^@+/, '').trim()
      const bRaw = (b.token || b.text || '').replace(/^@+/, '').trim()
      const aStripped = extractAccountHandleFromWatermarkText(a.text || aRaw) || stripDomainSuffix(aRaw)
      const bStripped = extractAccountHandleFromWatermarkText(b.text || bRaw) || stripDomainSuffix(bRaw)
      const aExact = Number(normPersonText(aStripped) === targetNorm)
      const bExact = Number(normPersonText(bStripped) === targetNorm)
      if (bExact !== aExact) return bExact - aExact

      const aCompact = Number(targetCompacts.has(compactPersonText(aStripped)))
      const bCompact = Number(targetCompacts.has(compactPersonText(bStripped)))
      if (bCompact !== aCompact) return bCompact - aCompact

      const hitDiff = (b.hitCount ?? 0) - (a.hitCount ?? 0)
      if (hitDiff !== 0) return hitDiff
      const lenDiff = bRaw.length - aRaw.length
      if (lenDiff !== 0) return lenDiff
      return (b.frames ?? 0) - (a.frames ?? 0)
    })
}

export interface ResolvedWatermarkRule<T extends { key: string }> {
  suggestedMark: T | null
  effectiveKey: string
  checked: boolean
  candidateIndex: number
}

export function resolveEffectiveWatermarkRule<T extends { key: string }>(params: {
  draftWatermarkKey: string | undefined
  commonMarks: T[]
  ruleCandidates: T[]
  candidateIdx: number
}): ResolvedWatermarkRule<T> {
  const { draftWatermarkKey, commonMarks, ruleCandidates, candidateIdx } = params
  const clampedIdx = ruleCandidates.length
    ? Math.max(0, Math.min(candidateIdx, ruleCandidates.length - 1))
    : 0
  const defaultMark = ruleCandidates[clampedIdx] ?? null

  if (draftWatermarkKey === '') {
    return {
      suggestedMark: defaultMark,
      effectiveKey: '',
      checked: false,
      candidateIndex: defaultMark ? clampedIdx : -1,
    }
  }

  if (draftWatermarkKey) {
    const explicit = commonMarks.find(m => m.key === draftWatermarkKey)
    if (explicit) {
      return {
        suggestedMark: explicit,
        effectiveKey: explicit.key,
        checked: true,
        candidateIndex: ruleCandidates.findIndex(m => m.key === explicit.key),
      }
    }
  }

  return {
    suggestedMark: defaultMark,
    effectiveKey: defaultMark?.key ?? '',
    checked: Boolean(defaultMark),
    candidateIndex: defaultMark ? clampedIdx : -1,
  }
}

export function pickUnmatchedAccountRules<
  T extends {
    key: string
    keys?: readonly string[]
    kind?: string
    platform?: string
    token?: string
    text?: string
    frames?: number
    hitCount?: number
    totalTargets?: number
  },
>(
  commonMarks: T[],
  person: { name: string; aliases?: string[] } | null | undefined,
  allMarks: { text?: string; token?: string; kind?: string; platform?: string }[],
  tasks: ProcessingTask[],
  matchedKeys?: ReadonlySet<string>,
  targetKind: 'creator' | 'channel' = 'creator',
): T[] {
  if (targetKind === 'channel') return []
  const trimmedName = person?.name?.trim()
  if (!trimmedName || !commonMarks.length) return []
  const confirmedForPerson = confirmedWatermarkKeys(tasks, trimmedName, targetKind)
  return commonMarks
    .filter(mark => {
      const accountLike =
        mark.kind === 'account' ||
        (mark.kind === 'text' &&
          Boolean(extractAccountHandleFromWatermarkText(mark.text || mark.token || '')))
      if (!accountLike) return false
      const total = mark.totalTargets ?? 1
      const hits = mark.hitCount ?? 1
      const coverageOk = total <= 1 || (hits >= 2 && hits * 2 >= total)
      return (
        coverageOk &&
        isRememberableWatermark(mark, allMarks, targetKind) &&
        !isConfirmedBatchMark(mark, confirmedForPerson) &&
        !matchedKeys?.has(mark.key)
      )
    })
    .sort((a, b) => {
      const hitDiff = (b.hitCount ?? 0) - (a.hitCount ?? 0)
      if (hitDiff !== 0) return hitDiff
      const frameDiff = (b.frames ?? 0) - (a.frames ?? 0)
      if (frameDiff !== 0) return frameDiff
      const aRaw = (a.token || a.text || '').replace(/^@+/, '').trim()
      const bRaw = (b.token || b.text || '').replace(/^@+/, '').trim()
      return bRaw.length - aRaw.length
    })
}

export function pickOptInTextRules<
  T extends {
    key: string
    keys?: readonly string[]
    kind?: string
    platform?: string
    token?: string
    text?: string
    frames?: number
    score?: number
    hitCount?: number
    totalTargets?: number
  },
>(
  commonMarks: T[],
  person: { name: string; aliases?: string[] } | null | undefined,
  allMarks: { text?: string; token?: string; kind?: string; platform?: string }[],
  tasks: ProcessingTask[],
  excludedKeys?: ReadonlySet<string>,
  targetKind: 'creator' | 'channel' = 'creator',
): T[] {
  if (targetKind === 'channel') return []
  const trimmedName = person?.name?.trim()
  if (!trimmedName || !commonMarks.length) return []
  const confirmedForPerson = confirmedWatermarkKeys(tasks, trimmedName, targetKind)
  return commonMarks
    .filter(mark => {
      if (excludedKeys?.has(mark.key)) return false
      if (!isRememberableWatermark(mark, allMarks, targetKind)) return false
      if (isConfirmedBatchMark(mark, confirmedForPerson)) return false
      const total = mark.totalTargets ?? 1
      const hits = mark.hitCount ?? 1
      const frames = mark.frames ?? 0
      const score = mark.score ?? 1
      if (total <= 1) {
        return frames >= 3 || (commonMarks.length === 1 && frames >= 2 && score >= 0.85)
      }
      return hits >= 2 || (total <= 3 && frames >= 5)
    })
    .sort((a, b) => {
      const hitDiff = (b.hitCount ?? 0) - (a.hitCount ?? 0)
      if (hitDiff !== 0) return hitDiff
      const frameDiff = (b.frames ?? 0) - (a.frames ?? 0)
      if (frameDiff !== 0) return frameDiff
      const aRaw = (a.token || a.text || '').replace(/^@+/, '').trim()
      const bRaw = (b.token || b.text || '').replace(/^@+/, '').trim()
      return bRaw.length - aRaw.length
    })
    .slice(0, 6)
}

export interface ResolvedWatermarkRules<T extends { key: string }> {
  visibleMarks: T[]
  matchedKeySet: Set<string>
  effectiveKeys: string[]
}

export function resolveEffectiveWatermarkRules<T extends { key: string; kind?: string }>(params: {
  draftWatermarkKeys: string[] | undefined
  commonMarks: T[]
  matchedCandidates: T[]
  unmatchedAccountMarks: T[]
  optInMarks?: T[]
}): ResolvedWatermarkRules<T> {
  const { draftWatermarkKeys, commonMarks, matchedCandidates, unmatchedAccountMarks, optInMarks = [] } = params
  const commonByKey = new Map(commonMarks.map(mark => [mark.key, mark]))
  const matchedKeySet = new Set(matchedCandidates.map(mark => mark.key))

  let effectiveKeys: string[]
  if (draftWatermarkKeys !== undefined) {
    const seen = new Set<string>()
    effectiveKeys = []
    for (const key of draftWatermarkKeys) {
      if (commonByKey.has(key) && !seen.has(key)) {
        seen.add(key)
        effectiveKeys.push(key)
      }
    }
  } else {
    const defaultCandidates = [
      ...matchedCandidates.map(m => m.key),
      ...unmatchedAccountMarks.map(m => m.key),
    ]
    const seen = new Set<string>()
    effectiveKeys = []
    for (const key of defaultCandidates) {
      if (commonByKey.has(key) && !seen.has(key)) {
        seen.add(key)
        effectiveKeys.push(key)
      }
    }
  }

  const visibleMarks: T[] = []
  const visibleSeen = new Set<string>()
  const appendMark = (mark: T | undefined) => {
    if (!mark || !commonByKey.has(mark.key) || visibleSeen.has(mark.key)) return
    visibleSeen.add(mark.key)
    visibleMarks.push(mark)
  }
  for (const mark of matchedCandidates) appendMark(mark)
  for (const mark of unmatchedAccountMarks) appendMark(mark)
  for (const mark of optInMarks) appendMark(mark)
  for (const key of effectiveKeys) appendMark(commonByKey.get(key))

  return {
    visibleMarks,
    matchedKeySet,
    effectiveKeys,
  }
}
