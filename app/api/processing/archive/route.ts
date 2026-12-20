import {
  isAcceptedInFlight,
  nativeArchive,
  nativeArchiveCancel,
  nativeArchiveRecords,
  nativeArchiveRetryAsync,
} from '@/lib/archive-native-backend'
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
      const id = typeof body?.op_id === 'string' ? body.op_id : ''
      if (!id) return NextResponse.json({ error: '缺少要重试的操作编号' }, { status: 400 })
      const result = await nativeArchiveRetryAsync(id, 2000)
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
