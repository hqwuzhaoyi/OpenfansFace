import {
  isAcceptedInFlight,
  nativeArchiveCancel,
  nativeReviewConfirmArchiveAsync,
} from '@/lib/archive-native-backend'
import { NextRequest, NextResponse } from 'next/server'

export async function POST(req: NextRequest) {
  try {
    const body = await req.json()
    const cleanBody =
      body && typeof body === 'object' && body.target_kind === 'channel'
        ? (({ watermark_key: _wk, watermark_keys: _wks, ...rest }) => rest)(body)
        : body
    const { async: _async, wait_ms: rawWaitMs, ...payload } =
      cleanBody && typeof cleanBody === 'object' ? cleanBody : {}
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
