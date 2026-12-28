import {test} from 'node:test'
import assert from 'node:assert/strict'
import {reviewListSummary,candidateReasons,faceReviewStatus,watermarkReviewStatus,reviewFolder} from '../lib/review-list-summary.ts'
const candidate=(name,evidence)=>({name,sources:evidence.map(e=>e.source),score:null,evidence})
const task=(candidates,extra={})=>({manual:0,error:null,data:{kind:'suggested',candidates,...extra}})
const mark=(key,text,platform,time)=>({key,text,platform,timestamp:time,frames:4,score:.99,kind:'account'})
test('unconfirmed watermark text never becomes confirmed identity or a confidence percentage',()=>{
 const r=reviewListSummary(task([candidate('Alice',[{source:'watermark',key:'a',confirmed:false,detail:'账号尚未确认：@Alice'}])],{watermark:{status:'done',candidates:[mark('a','@Alice','X',12)]}}))
 assert.equal(r.status,'待核对');assert.equal(r.marks[0].label,'账号待核对');assert.equal(r.candidates[0].reasons[0].confirmed,false);assert.match(r.candidates[0].reasons[0].text,/尚未确认/);assert.doesNotMatch(JSON.stringify(r),/99%/)
})
test('confirmed mapping and channel text remain distinct; relevant author frame comes first',()=>{
 const author=candidate('Alice',[{source:'watermark',key:'a',confirmed:true,detail:'@author'}])
 const r=reviewListSummary(task([author],{watermark:{status:'done',candidates:[mark('channel','@mirror','Telegram',1),mark('a','@author','X',28)]}}))
 assert.equal(r.status,'待核对');assert.equal(r.sampleTime,28);assert.equal(r.marks[0].label,'已确认映射');assert.equal(r.marks[1].label,'频道线索');assert.match(r.candidates[0].reasons[0].text,/本轮命中已确认账号映射/)
 const multi=reviewListSummary(task([author,candidate('Bob',[{source:'folder'}])],{kind:'suggested',suggested:'Alice'}))
 assert.equal(multi.conflict,false);assert.equal(multi.status,'待核对');assert.deepEqual(multi.candidates.map(c=>c.name),['Alice','Bob'])
})
test('conflicting candidates preserve their separate reasons and do not rank one as resolved',()=>{
 const candidates=[candidate('Alice',[{source:'folder',detail:'文件名或文件夹名称命中'}]),candidate('Bob',[{source:'face',score:.71,support:2,detail:'需人工核对'}])]
 const r=reviewListSummary(task(candidates,{kind:'conflict',suggested:null}))
 assert.equal(r.conflict,true);assert.equal(r.status,'候选冲突');assert.deepEqual(r.candidates.map(c=>c.name),['Alice','Bob']);assert.match(r.candidates[1].reasons[0].text,/0.710.*2 张脸/);assert.doesNotMatch(r.candidates[1].reasons[0].text,/71%/)
 const legacy=reviewListSummary({manual:0,error:null,data:{candidates}})
 assert.equal(legacy.conflict,true);assert.equal(legacy.status,'候选冲突');assert.deepEqual(legacy.candidates,r.candidates)
})
test('missing measurements and reasons stay unknown instead of invented zeroes',()=>{
 assert.match(candidateReasons(candidate('A',[{source:'face'}]))[0].text,/未记录/)
 assert.doesNotMatch(candidateReasons(candidate('A',[{source:'face'}]))[0].text,/0 张脸/)
 assert.match(candidateReasons(candidate('A',[]))[0].text,/依据未记录/)
 const r=reviewListSummary(task([],{watermark:{candidates:[{key:'x',text:'raw',frames:NaN,timestamp:NaN}]}}));assert.equal(r.status,'需选择人物');assert.equal(r.marks[0].frames,null);assert.equal(r.sampleTime,.1)
})
test('manual takeover and conflicting evidence remain visible together',()=>{
 const r=reviewListSummary({...task([candidate('A',[]),candidate('B',[])],{kind:'conflict',suggested:null}),manual:1,error:'原视频读取失败'})
 assert.equal(r.status,'候选冲突');assert.equal(r.warning,'原视频读取失败')
})
test('detected JAV signal surfaces code label in review list summary',()=>{
 const r=reviewListSummary(task([],{jav:{detected:true,code:'MIKR-031',subtitle_hint:'C',markers:['IPPA']}}))
 assert.equal(r.javLabel,'MIKR-031-C')
 assert.equal(r.status,'JAV · MIKR-031-C')
})

test('catalog text unconfirmed detail renders directly without duplicate unconfirmed prefix',()=>{
 const r=reviewListSummary(task([candidate('VERONICA0804',[{source:'watermark',key:'k',confirmed:false,detail:'文字线索命中已有库人物（待核对）：VERONICA0804'}])]))
 assert.equal(r.status,'待核对')
 assert.equal(r.candidates[0].reasons[0].confirmed,false)
 assert.equal(r.candidates[0].reasons[0].text,'文字线索命中已有库人物（待核对）：VERONICA0804')
})

const noCandidate=(count,extra={})=>({...task([],{
 kind:'none',face_complete:true,face:{face_count:count,matches:[],reference_people:10},
 watermark:{status:'done',sampled_frames:8,candidates:[{...mark('raw','TEST','unknown',1),kind:'text'}]},
 ...extra,
}),stage:'review'})

test('same leaf directories stay distinct with both extraction outcomes and independent OCR',()=>{
 assert.notEqual(reviewFolder('/a/common/clip.mp4'),reviewFolder('/b/common/clip.mp4'))
 assert.equal(reviewFolder('/a/common/other.mp4'),'/a/common')
 assert.equal(reviewFolder('/root.mp4'),'/')
 for(const count of [0,6]){
  const row=noCandidate(count)
  assert.equal(faceReviewStatus(row),count?'已提取人脸特征，未匹配人物':'未提取到有效人脸特征')
  assert.equal(watermarkReviewStatus(row),'OCR 文字 · 1 条')
  const summary=reviewListSummary(row)
  assert.equal(summary.marks[0].label,'文字线索')
  assert.equal(summary.candidates.length,0)
  row.data.watermark.candidates=[mark('channel','@fixture','Telegram',0)]
  assert.equal(reviewListSummary(row).marks[0].label,'频道线索')
  assert.equal(reviewListSummary(row).marks[0].confirmed,false)
  row.data.watermark.candidates=[]
  assert.equal(watermarkReviewStatus(row),'本轮未检出重复文字')
  row.data.watermark.status='error'
  assert.equal(watermarkReviewStatus(row),'水印识别失败')
 }
})

test('missing, incomplete, skipped and failed stages never imply negative matches',()=>{
 assert.equal(faceReviewStatus(noCandidate(0,{face_skipped:true})),'已跳过人脸分析')
 assert.equal(faceReviewStatus(noCandidate(0,{face_complete:false})),'人脸分析未完成')
 assert.equal(faceReviewStatus(noCandidate(0,{face_complete:undefined})),'人脸结果未知')
 assert.equal(faceReviewStatus(noCandidate(2,{face:{face_count:2}})),'已提取人脸特征，匹配结果未知')
 assert.equal(faceReviewStatus({...noCandidate(2),stage:'queued'}),'等待人脸分析')
 const failed={...noCandidate(0),stage:'error',retry_stage:'face',manual:1}
 assert.equal(faceReviewStatus(failed),'人脸分析失败')
 assert.equal(watermarkReviewStatus(failed),'OCR 文字 · 1 条')
 assert.equal(watermarkReviewStatus(noCandidate(2,{watermark:undefined})),'水印结果未知')
 assert.equal(watermarkReviewStatus(noCandidate(2,{watermark:{status:'done',sampled_frames:0,candidates:[]}})),'水印采样未确认')
})
