import { NextRequest, NextResponse } from 'next/server'
import { previewPersonBatchOperation, applyPersonBatchOperation, applyPersonBatchOperationAsync, personBatchOperationProgress, reconcilePersonBatchOperation } from '@/lib/person-batch-backend'

export async function POST(req:NextRequest){
  try{
    const body=await req.json()
    if(body.mode==='apply'&&body.async===true){
      const outcome=await applyPersonBatchOperationAsync(body.id,body.version)
      if('accepted'in outcome&&outcome.accepted===true&&!('ok'in outcome)){
        return NextResponse.json(outcome,{status:202,headers:{'Cache-Control':'no-store'}})
      }
      return NextResponse.json(outcome,{headers:{'Cache-Control':'no-store'}})
    }
    const result=body.mode==='preview'?await previewPersonBatchOperation(body.request):body.mode==='apply'?await applyPersonBatchOperation(body.id,body.version):body.mode==='reconcile'?await reconcilePersonBatchOperation(body.id,body.version):null
    return result?NextResponse.json(result,{headers:{'Cache-Control':'no-store'}}):NextResponse.json({error:'请选择预览或执行操作'},{status:400})
  }catch(error:any){return NextResponse.json({error:error.message||'批量操作失败',code:error.code,path:error.path,step:error.step},{status:error.status||500})}
}

export async function GET(req:NextRequest){
  try{return NextResponse.json(await personBatchOperationProgress(req.nextUrl.searchParams.get('id')||''),{headers:{'Cache-Control':'no-store'}})}
  catch(error:any){return NextResponse.json({error:error.message||'状态读取失败',code:error.code},{status:error.status||500})}
}
