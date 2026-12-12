import { nativeArchive } from '@/lib/archive-native-backend'
import { NextRequest, NextResponse } from 'next/server'
export async function POST(req:NextRequest) {
  try {
    const body = await req.json()
    const payload = body && typeof body === 'object' && body.target_kind === 'channel'
      ? (({ watermark_key: _wk, watermark_keys: _wks, ...rest }) => rest)(body)
      : body
    return NextResponse.json(await nativeArchive('queue-confirm',payload),{headers:{'Cache-Control':'no-store'}})
  }
  catch(error:any) { return NextResponse.json({error:error.message,code:error.code,path:error.path,step:error.step},{status:error.status||500}) }
}
export async function DELETE(req:NextRequest) {
  try { return NextResponse.json(await nativeArchive('queue-undo',await req.json()),{headers:{'Cache-Control':'no-store'}}) }
  catch(error:any) { return NextResponse.json({error:error.message,code:error.code,path:error.path,step:error.step},{status:error.status||500}) }
}
