import { NextRequest, NextResponse } from 'next/server'
import { nativeArchive } from '@/lib/archive-native-backend'

export async function POST(req: NextRequest) {
  try {
    const body = await req.json().catch(() => ({}))
    const raw = Array.isArray(body?.codes) ? body.codes : []
    const codes = [...new Set(
      raw
        .filter((v: unknown): v is string => typeof v === 'string')
        .map((v: string) => v.trim())
        .filter(Boolean),
    )].slice(0, 500)
    const result = await nativeArchive('review-peach-lookup', { codes })
    return NextResponse.json(result, { headers: { 'Cache-Control': 'no-store' } })
  } catch (e: any) {
    return NextResponse.json({ error: e.message, code: e.code }, { status: e.status || 500 })
  }
}
