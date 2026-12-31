import { reviewReceipt } from '@/lib/review-enhancement'
import { nativeJsonRequest } from '@/lib/native-json-transport'
import type { WatermarkRecord } from '@/lib/watermark-model'
import fs from 'fs'
import {acceptedAttemptFile} from '@/lib/processing-artifacts'
import path from 'path'
import { NextRequest, NextResponse } from 'next/server'
import { loadWatermarkRecords, WATERMARK_DIR } from '@/lib/watermarks'
import { readVideoSources, videoSource } from '@/lib/video-sources'
import { enhancedReviewHints, staticOverlayEvidence, watermarkMatches } from '@/lib/watermark-model'

export async function GET(req: NextRequest) {
  try {
    const vid = req.nextUrl.searchParams.get('vid'), key = req.nextUrl.searchParams.get('key')
    if (!vid || !key) return new NextResponse(null, { status: 404 })
    const filePath = videoSource(vid, readVideoSources())
    if (!filePath) return new NextResponse(null, { status: 404 })
    const stat = await fs.promises.stat(/*turbopackIgnore: true*/ filePath, { bigint: true })
    let record = loadWatermarkRecords()[vid]
    let attempt = record?.artifact_attempt
    if (key === 'static-overlay' && !record?.static_overlay) {
      const result = await nativeJsonRequest<{watermark: WatermarkRecord | null}>('v1/metadata',
        { command: 'processing-static-overlay-read', body: { vid } },
        { label: '读取回填叠图', completion: 'required', error: message => new Error(message) })
      if (!result.watermark) return new NextResponse(null, { status: 404 })
      record = result.watermark
      attempt = record.static_overlay?.artifact_attempt
    }
    // Accepted evidence from an earlier OCR pipeline remains valid while the file fingerprint matches;
    // acceptedAttemptFile still enforces receipt authenticity and supersession.
    if (!watermarkMatches(record, filePath, Number(stat.size), stat.mtimeNs.toString()) || record.status !== 'done') return new NextResponse(null, { status: 404 })
    if (key.startsWith('enhanced-') && record.vid === vid) {
      const saved = reviewReceipt(record)
      const hint = saved?.hints.find(h => key === 'enhanced-' + h.evidence)
      if (saved && hint) return new NextResponse(Buffer.from(saved.crops[hint.evidence], 'base64'),
        { headers: { 'Content-Type': 'image/jpeg', 'Cache-Control': 'private, no-store' } })
    }
    const evidenceName = key === 'static-overlay' ? staticOverlayEvidence(record)?.evidence
      : key.startsWith('enhanced-') ? enhancedReviewHints(record).find(h => key === 'enhanced-' + h.evidence)?.evidence
      : key === 'jav' ? record.jav?.evidence
      : record.candidates.find(c => c.key === key)?.evidence
    if (!evidenceName || !/^[a-f0-9-]+\.jpg$/.test(evidenceName)) return new NextResponse(null, { status: 404 })
    if (key === 'static-overlay' && !attempt) return new NextResponse(null, { status: 404 })
    const file = attempt?await acceptedAttemptFile(attempt,path.join('watermarks/evidence',evidenceName)):path.join(WATERMARK_DIR,'evidence',evidenceName)
    if(!file)return new NextResponse(null,{status:404})
    if (!attempt) {
      const [realFile, realEvidenceDir] = await Promise.all([
        fs.promises.realpath(/*turbopackIgnore: true*/ file),
        fs.promises.realpath(/*turbopackIgnore: true*/ path.join(WATERMARK_DIR, 'evidence')),
      ])
      if (!realFile.startsWith(realEvidenceDir + path.sep)) return new NextResponse(null, { status: 404 })
    }
    const buf = await fs.promises.readFile(/*turbopackIgnore: true*/ file)
    return new NextResponse(buf, { headers: { 'Content-Type': 'image/jpeg', 'Cache-Control': 'private, no-store' } })
  } catch { return new NextResponse(null, { status: 404 }) }
}
