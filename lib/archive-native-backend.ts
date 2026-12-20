import { nativeJsonRequest } from './native-json-transport'
import fs from 'node:fs'
import path from 'node:path'
import { BASE } from './env'
import { validateFileOperationId } from './file-operation-routing'
import type { ArchiveRun } from './archive-run-model'
import type { AutoWatermarkApplyResult, AutoWatermarkPreview, UnarchiveResult } from './archive-actions'
import { invalidateIntegrationCacheAsync } from './integration'
export type ArchiveRowVersions = Record<string, string>
export interface ArchiveApplyRequest {
  operation_id?: string
  vids: string[]
  version?: string
  row_versions?: ArchiveRowVersions
  async?: boolean
}
export interface ArchiveResolveRequest {
  operation_id?: string
  vids: string[]
  version?: string
  row_versions?: ArchiveRowVersions
  kind: 'rename' | 'stage-duplicate' | 'clear'
  name?: string
}
function normalizeRowVersions(raw: unknown): ArchiveRowVersions | undefined {
  if (!raw || typeof raw !== 'object' || Array.isArray(raw)) return undefined
  const out: ArchiveRowVersions = {}
  for (const [k, v] of Object.entries(raw as Record<string, unknown>)) {
    if (typeof v === 'string' && v.length > 0) out[k] = v
  }
  return Object.keys(out).length > 0 ? out : undefined
}
function normalizeArchiveBody(command: string, body: unknown): unknown {
  if (command !== 'archive-apply' && command !== 'archive-resolve') return body
  if (!body || typeof body !== 'object' || Array.isArray(body)) return body
  const { row_versions, ...rest } = body as Record<string, unknown>
  const normalized = normalizeRowVersions(row_versions)
  return normalized ? { ...rest, row_versions: normalized } : rest
}
export function isAcceptedInFlight(result: Record<string, unknown> | null | undefined): boolean {
  const status = String(result?.status || '')
  return (
    result?.accepted === true &&
    ['queued', 'accepted', 'running', 'rolling_back', 'recovery_needed'].includes(status)
  )
}
/** Thin transport only. Rust owns queue, metadata, media and Peach mutations. */
export function nativeArchiveEnabled():true { return true }
export async function nativeArchive(command:string,body:unknown={}):Promise<unknown>{
  const result=await request({command,body:normalizeArchiveBody(command,body)})
  if(!['archive-preview','archive-records','review-page','review-status','auto-watermark-preview'].includes(command))await invalidateIntegrationCacheAsync()
  return result
}
export async function nativeReviewConfirmArchiveAsync(body:unknown={},waitMs=2000):Promise<Record<string,unknown>>{
  const result=await nativeJsonRequest<Record<string,unknown>>('v1/archive',{command:'review-confirm-archive',body,wait_ms:waitMs},{label:'确认归档',completion:'allow_accepted',error:(message,status)=>Object.assign(new Error(message),{status})})
  if(!isAcceptedInFlight(result))await invalidateIntegrationCacheAsync()
  return result
}
export async function nativeArchiveRetryAsync(opId:string,waitMs=2000):Promise<Record<string,unknown>>{
  const result=await nativeJsonRequest<Record<string,unknown>>('v1/archive',{command:'archive-retry',body:{op_id:opId},wait_ms:waitMs},{label:'重试归档',completion:'allow_accepted',error:(message,status)=>Object.assign(new Error(message),{status})})
  if(!isAcceptedInFlight(result))await invalidateIntegrationCacheAsync()
  return result
}
export async function nativeArchiveCancel(id:string):Promise<Record<string,unknown>>{
  const result=await nativeJsonRequest<Record<string,unknown>>('v1/archive',{command:'archive-cancel',body:{id}},{label:'取消归档排队',completion:'required',error:(message,status)=>Object.assign(new Error(message),{status})})
  return result
}
export async function nativeArchiveRecords():Promise<Record<string,unknown>>{
  return await nativeArchive('archive-records',{}) as Record<string,unknown>
}
export async function nativeArchiveApplyAsync(body:unknown={},waitMs=2000):Promise<Record<string,unknown>>{
  const result=await nativeJsonRequest<Record<string,unknown>>('v1/archive',{command:'archive-apply',body:normalizeArchiveBody('archive-apply',body),wait_ms:waitMs},{label:'归档',completion:'allow_accepted',error:(message,status)=>Object.assign(new Error(message),{status})})
  if(!isAcceptedInFlight(result))await invalidateIntegrationCacheAsync()
  return result
}
export async function nativeAutoWatermarkPreview():Promise<AutoWatermarkPreview>{
  return await nativeArchive('auto-watermark-preview',{}) as AutoWatermarkPreview
}
export async function nativeAutoWatermarkApply(body:unknown={}):Promise<AutoWatermarkApplyResult>{
  return await nativeArchive('auto-watermark-apply',body) as AutoWatermarkApplyResult
}
export async function nativeAutoWatermarkApplyAsync(body:unknown={},waitMs=3000):Promise<Record<string,unknown>>{
  const result=await nativeJsonRequest<Record<string,unknown>>('v1/archive',{command:'auto-watermark-apply',body,wait_ms:waitMs},{label:'自动合入',completion:'allow_accepted',error:(message,status)=>Object.assign(new Error(message),{status})})
  if(!isAcceptedInFlight(result))await invalidateIntegrationCacheAsync()
  return result
}
export async function nativeArchiveUnarchive(body:unknown={}):Promise<UnarchiveResult>{
  return await nativeArchive('archive-unarchive',body) as UnarchiveResult
}
function legacyProgress(id:string|null):Pick<ArchiveRun,'job'|'result'>|null {
  if(!id){
    try { id=JSON.parse(fs.readFileSync(path.join(BASE,'jobs/archive.json'),'utf8')).id }
    catch(error){if((error as NodeJS.ErrnoException).code==='ENOENT')return null;throw error}
  }
  validateFileOperationId(id)
  try { const run=JSON.parse(fs.readFileSync(path.join(BASE,'archive-runs',id+'.json'),'utf8')) as ArchiveRun;return {job:run.job,result:run.result} }
  catch(error){if((error as NodeJS.ErrnoException).code==='ENOENT')return null;throw error}
}
export async function nativeArchiveProgress(id:string|null):Promise<Pick<ArchiveRun,'job'|'result'>|{job:null}> {
  const old=legacyProgress(id)
  if(id&&old)return old // Receipt read only; never dispatch an old ID to an executor.
  const current=await request(null,id||'') as Pick<ArchiveRun,'job'|'result'>|{job:null}
  if(id&&'result'in current&&current.result)await invalidateIntegrationCacheAsync()
  if(old&&(!current.job||Number(old.job.started_at)>Number(current.job.started_at)))return old
  return current
}
async function request(payload:unknown,id?:string):Promise<unknown>{
  return nativeJsonRequest('v1/archive',payload,{label:'归档',completion:'required',error:(message,status)=>Object.assign(new Error(message),{status})},id)
}
