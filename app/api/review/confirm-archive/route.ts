import {
  isAcceptedInFlight,
  nativeArchiveCancel,
  nativeReviewConfirmArchiveAsync,
} from '@/lib/archive-native-backend'
import { NextRequest, NextResponse } from 'next/server'

const ALLOWED_TARGET_KINDS = new Set(['creator', 'person', 'channel'])

export async function POST(req: NextRequest) {
  try {
    const body = await req.json()
    if (!body || typeof body !== 'object' || Array.isArray(body)) {
      return NextResponse.json({ error: '请求格式无效' }, { status: 400 })
    }
    if (
      body.target_kind !== undefined &&
      body.target_kind !== null &&
      (typeof body.target_kind !== 'string' || !ALLOWED_TARGET_KINDS.has(body.target_kind))
    ) {
      return NextResponse.json({ error: 'target_kind 参数无效' }, { status: 400 })
    }
    const cleanBody =
      body.target_kind === 'channel'
        ? (({ watermark_key: _wk, watermark_keys: _wks, ...rest }) => rest)(body)
        : body
    const { async: _async, wait_ms: rawWaitMs, source: _source, ...rest } = cleanBody
    const payload = { ...rest, source: 'review' }
    const waitMs = typeof rawWaitMs === 'number' && Number.isFinite(rawWaitMs) ? rawWaitMs : 2000
    const result = await nativeReviewConfirmArchiveAsync(payload, waitMs)
    if (isAcceptedInFlight(result)) {
      return NextResponse.json(result, { status: 202, headers: { 'Cache-Control': 'no-store' } })
    }
    return NextResponse.json(result, { headers: { 'Cache-Control': 'no-store' } })
  } catch (error: any) {
    return NextResponse.json(
      { error: error.message, code: error.code, path: error.path, step: error.step },
      { status: error.status || 500 },
    )
  }
}

export async function DELETE(req: NextRequest) {
  try {
    const queryId = req.nextUrl.searchParams.get('id')
    const body = queryId ? { id: queryId } : await req.json().catch(() => ({}))
    const id = typeof body?.id === 'string' ? body.id : typeof body?.operation_id === 'string' ? body.operation_id : ''
    if (!id.trim()) {
      return NextResponse.json({ error: '缺少操作编号' }, { status: 400 })
    }
    return NextResponse.json(await nativeArchiveCancel(id), {
      headers: { 'Cache-Control': 'no-store' },
    })
  } catch (error: any) {
    return NextResponse.json(
      { error: error.message, code: error.code, path: error.path, step: error.step },
      { status: error.status || 500 },
    )
  }
}
