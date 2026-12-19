import {
  isAcceptedInFlight,
  nativeArchive,
  nativeArchiveCancel,
  nativeArchiveRecords,
  nativeReviewConfirmArchiveAsync,
} from '@/lib/archive-native-backend'
import crypto from 'node:crypto'
import { NextRequest, NextResponse } from 'next/server'

export async function GET() {
  try {
    return NextResponse.json(await nativeArchiveRecords(), {
      headers: { 'Cache-Control': 'no-store' },
    })
  } catch (error: any) {
    return NextResponse.json(
      { error: error.message, code: error.code },
      { status: error.status || 503 },
    )
  }
}

export async function POST(req: NextRequest) {
  try {
    const body = await req.json()
    const action = body?.action
    if (action === 'reconcile') {
      const id = typeof body?.op_id === 'string' ? body.op_id : ''
      if (!id) return NextResponse.json({ error: '缺少操作编号' }, { status: 400 })
      return NextResponse.json(await nativeArchive('archive-reconcile', { id }), {
        headers: { 'Cache-Control': 'no-store' },
      })
    }
    if (action === 'cancel') {
      const id = typeof body?.op_id === 'string' ? body.op_id : ''
      if (!id) return NextResponse.json({ error: '缺少操作编号' }, { status: 400 })
      return NextResponse.json(await nativeArchiveCancel(id), {
        headers: { 'Cache-Control': 'no-store' },
      })
    }
    if (action === 'retry') {
      const retryPayload = body?.retry_payload
      if (!retryPayload || typeof retryPayload !== 'object') {
        return NextResponse.json({ error: '该记录不支持直接重试' }, { status: 400 })
      }
      const nextOpId = crypto.randomUUID()
      const payload = { ...retryPayload, operation_id: nextOpId }
      const result = await nativeReviewConfirmArchiveAsync(payload, 2000)
      if (isAcceptedInFlight(result)) {
        return NextResponse.json(result, { status: 202, headers: { 'Cache-Control': 'no-store' } })
      }
      return NextResponse.json(result, { headers: { 'Cache-Control': 'no-store' } })
    }
    return NextResponse.json({ error: '未知归档操作' }, { status: 400 })
  } catch (error: any) {
    return NextResponse.json(
      { error: error.message, code: error.code, path: error.path, step: error.step },
      { status: error.status || 500 },
    )
  }
}
