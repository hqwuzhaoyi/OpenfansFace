import { NextRequest, NextResponse } from 'next/server'
import { packEnvelope } from '@/lib/image-packs'
import sharp from 'sharp'
import { nativeJsonRequest } from '@/lib/native-json-transport'

const policy = {
  label: '纯图整理',
  completion: 'required' as const,
  error: (message: string, status: number) => Object.assign(new Error(message), { status }),
}
function failure(error: unknown) {
  const e = error as { message?: string; status?: number }
  return NextResponse.json({ error: e.message || '读取图集失败' }, { status: e.status || 500 })
}

export async function GET(req: NextRequest) {
  try {
    const params = req.nextUrl.searchParams
    const sample = params.get('sample')
    if (sample) {
      const url = new URL('/v1/image-packs', process.env.FILE_OPERATIONS_RUST_URL)
      url.searchParams.set('sample', sample)
      const token = process.env.FILE_OPERATIONS_RUST_TOKEN
      const res = await fetch(url, {
        headers: token ? { Authorization: 'Bearer ' + token } : {},
        cache: 'no-store',
        signal: AbortSignal.timeout(15000),
      })
      if (!res.ok) return new Response(null, { status: res.status })
      const bytes = await sharp(await res.arrayBuffer(), { limitInputPixels: 50000000 })
        .rotate()
        .resize(400, 400, { fit: 'inside', withoutEnlargement: true })
        .webp()
        .toBuffer()
      return new Response(new Uint8Array(bytes), {
        headers: { 'Content-Type': 'image/webp', 'Cache-Control': 'private, no-store' },
      })
    }
    const query = new URLSearchParams({ q: params.get('q') || '', offset: params.get('offset') || '0' })
    return NextResponse.json(await nativeJsonRequest('v1/image-packs?' + query, null, policy))
  } catch (error) {
    return failure(error)
  }
}

export async function POST(req: NextRequest) {
  try {
    const envelope = packEnvelope(await req.json())
    if (!envelope) return NextResponse.json({ error: '无效操作' }, { status: 400 })
    const result = await nativeJsonRequest<{
      files?: { src: string; dst: string }[]
      version?: string
      changed?: number
      ok?: boolean
    }>('v1/person-files', envelope, policy)
    return NextResponse.json(
      envelope.mode === 'preview'
        ? { files: result.files, version: result.version }
        : { changed: result.changed, ok: result.ok },
    )
  } catch (error) {
    return failure(error)
  }
}
