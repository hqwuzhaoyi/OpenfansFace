import { createHash } from 'node:crypto'
import { stat } from 'node:fs/promises'
import path from 'node:path'
import { BASE } from './env'
import { readJson } from './jsonio'
import type { ProcessingTask } from './processing-model'
import { validHints, type WatermarkRecord } from './watermark-model'

type Receipt = Pick<WatermarkRecord, 'vid'|'path'|'size'|'mtime_ns'|'pipeline'|'job_id'|'artifact_attempt'|'enhanced_hints'> & {
  version: number
  crops: Record<string, string>
}

// Backfills belong only to the presentation layer. Never merge into the cached OCR record.
export function reviewReceipt(record?: WatermarkRecord) {
  if (!record?.vid || record.status !== 'done' || record.enhanced_hints?.length) return
  const id = createHash('sha256').update(record.vid).digest('hex')
  const saved = readJson<Receipt | null>(path.join(BASE, 'watermarks', 'review-enhanced-v1', id + '.json'), null)
  if (saved?.version !== 1 || !saved.job_id || !saved.crops ||
      (['vid','path','size','mtime_ns','pipeline','job_id','artifact_attempt'] as const).some(k => saved[k] !== record[k])) return
  const hints = validHints(saved.enhanced_hints).filter(h => {
    const bytes = saved.crops[h.evidence]
    return h.evidence.startsWith(id + '-') && typeof bytes === 'string' && bytes.startsWith('/9j/') && bytes.length <= 2_000_000
  })
  return hints.length ? { hints, crops: saved.crops } : undefined
}

export async function attachReviewHints(page: unknown) {
  const rows = (page as {rows?: ProcessingTask[]})?.rows
  if (!Array.isArray(rows)) return page
  await Promise.all(rows.map(async task => {
    if (task.stage !== 'review') return
    const record = task.data?.watermark
    const saved = reviewReceipt(record)
    if (!record || !saved || task.vid !== record.vid || task.path !== record.path) return
    const file = await stat(/*turbopackIgnore: true*/ task.path, {bigint:true}).catch(() => null)
    if (file && file.isFile() && Number(file.size) === record.size && String(file.mtimeNs) === record.mtime_ns)
      task.review_hints = saved.hints
  }))
  return page
}
