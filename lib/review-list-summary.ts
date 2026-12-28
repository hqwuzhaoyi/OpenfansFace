import type { ProcessingTask, IdentityCandidate } from './processing-model'

const UNTRUSTED_CATALOG_TEXT_DETAIL_PREFIX = '文字线索命中已有库人物（待核对）：'

type Reason={kind:'watermark'|'folder'|'face'|'other';text:string;confirmed:boolean}
const finite=(value:unknown):value is number=>typeof value==='number'&&Number.isFinite(value)
export function candidateReasons(candidate:IdentityCandidate):Reason[]{
  const reasons:Reason[]=[]
  for(const evidence of candidate.evidence||[]){
    if(evidence.filename_match)reasons.push({kind:'watermark',confirmed:false,text:evidence.detail})
    else if(evidence.source==='watermark')reasons.push({kind:'watermark',confirmed:evidence.confirmed===true,text:evidence.confirmed===true?`本轮命中已确认账号映射：${evidence.detail||'账号文字未记录'}`:(evidence.detail?.startsWith('账号尚未确认')||evidence.detail?.startsWith(UNTRUSTED_CATALOG_TEXT_DETAIL_PREFIX))?evidence.detail:`账号尚未确认：${evidence.detail||'文字未记录'}`})
    else if(evidence.source==='folder')reasons.push({kind:'folder',confirmed:false,text:evidence.detail||'文件名或文件夹名称命中'})
    else if(evidence.source==='face')reasons.push({kind:'face',confirmed:false,text:`人脸相似度 ${finite(evidence.score)?evidence.score.toFixed(3):'未记录'}${finite(evidence.support)?` · ${evidence.support} 张脸支持`:''}`})
    else if(evidence.detail)reasons.push({kind:'other',confirmed:false,text:evidence.detail})
  }
  if(!reasons.length&&finite((candidate as {score?:unknown}).score)){
    const score=(candidate as {score:number}).score
    reasons.push({kind:'face',confirmed:false,text:`人脸相似度 ${score.toFixed(3)}`})
  }
  if(!reasons.length)reasons.push({kind:'other',confirmed:false,text:'候选依据未记录，请查看详情核对'})
  return [...new Map(reasons.map(reason=>[reason.kind+':'+reason.text,reason])).values()]
}
export function reviewFolder(path:string){
  const slash=path.lastIndexOf('/')
  return slash<0?'目录未知':path.slice(0,slash)||'/'
}

export function faceReviewStatus(task:ProcessingTask){
  const {face,face_complete,face_skipped}=task.data
  if(task.stage==='error'||task.stage==='retry'||task.error){
    return task.retry_stage==='face'?'人脸分析失败':'分析异常，需核对人脸结果'
  }
  if(face_skipped)return '已跳过人脸分析'
  if(task.stage==='face'||task.stage==='face_queued')return '人脸分析未完成'
  if(task.stage==='queued'||task.stage==='text')return '等待人脸分析'
  if(task.stage==='excluded')return '人脸结果未知'
  if(face_complete!==true||!face)return face_complete===false?'人脸分析未完成':'人脸结果未知'
  if(!Number.isSafeInteger(face.face_count)||face.face_count<0)return '人脸结果未知'
  if(face.face_count===0)return '未提取到有效人脸特征'
  if(!Array.isArray(face.matches))return '已提取人脸特征，匹配结果未知'
  if(face.matches.length)return '已提取人脸特征，有匹配线索'
  if(!Number.isSafeInteger(face.reference_people)||face.reference_people<=0)return '已提取人脸特征，缺少参考库信息'
  return '已提取人脸特征，未匹配人物'
}

export function watermarkReviewStatus(task:ProcessingTask){
  const record=task.data.watermark
  if(record?.status==='error'||record?.error||(task.retry_stage==='text'&&(task.stage==='error'||task.stage==='retry')))return '水印识别失败'
  if(task.stage==='text'||task.stage==='queued')return '水印识别未完成'
  if(task.data.text_complete===false)return '水印识别未完成'
  if(record?.status!=='done'||!Array.isArray(record.candidates))return '水印结果未知'
  if(record.candidates.length)return `OCR 文字 · ${record.candidates.length} 条`
  return record.sampled_frames>0?'本轮未检出重复文字':'水印采样未确认'
}

export function reviewListSummary(task:ProcessingTask){
  const candidates=(task.data.candidates||[]).map(candidate=>({name:candidate.name,reasons:candidateReasons(candidate)}))
  const conflict=task.data.kind==='conflict'||(!task.data.kind&&candidates.length>1)
  const evidence=(task.data.candidates||[]).flatMap(candidate=>candidate.evidence||[])
  const confirmed=new Set(evidence.filter(e=>e.source==='watermark'&&e.confirmed===true&&e.key).map(e=>e.key))
  const unconfirmed=new Set(evidence.filter(e=>e.source==='watermark'&&e.confirmed!==true&&e.key).map(e=>e.key))
  const marks=(task.data.watermark?.candidates||[]).map(mark=>({key:mark.key,text:mark.text,frames:finite(mark.frames)&&mark.frames>=0?mark.frames:null,time:finite(mark.timestamp)&&mark.timestamp>=0?mark.timestamp:null,label:confirmed.has(mark.key)?'已确认映射':unconfirmed.has(mark.key)?'账号待核对':mark.platform==='Telegram'?'频道线索':'文字线索',confirmed:confirmed.has(mark.key)}))
  marks.sort((a,b)=>(confirmed.has(a.key)?0:unconfirmed.has(a.key)?1:2)-(confirmed.has(b.key)?0:unconfirmed.has(b.key)?1:2))
  const javSignal=task.data.jav?.detected?task.data.jav:task.data.watermark?.jav?.detected?task.data.watermark.jav:null
  const javLabel=javSignal?javSignal.code?`${javSignal.code}${javSignal.subtitle_hint?`-${javSignal.subtitle_hint}`:''}`:javSignal.markers?.[0]||'待查番号':null
  const sampleTime=marks.find(mark=>mark.time!==null)?.time??0.1
  const status=conflict?'候选冲突':task.manual?'人工接管':evidence.some(e=>e.filename_match)?'建议新建':candidates.length?'待核对':javLabel?`JAV · ${javLabel}`:'需选择人物'
  return {candidates,conflict,marks,sampleTime,status,jav:javSignal,javLabel,warning:task.manual?(task.error||'部分分析未完成'):task.data.watermark?.status==='error'?'文字识别未完成':null}
}
