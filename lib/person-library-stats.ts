import { rustRequest } from './file-operation-backend'
import type { PersonDirectoryStats } from './person-library-model'

export const personVideoExtension=/\.(mp4|m4v|mov|mkv|webm|avi|wmv|ts|mts|m2ts)$/i
type Result={stats:Record<string,PersonDirectoryStats>;updated_at:string}
// Native reads are fresh and bounded; no Node directory walk or stale filesystem cache.
export function invalidatePersonStats(){}
export async function personDirectoryStats(force=false,kind:'creator'|'channel'='creator'):Promise<Result>{
  const params=new URLSearchParams({stats:'1'})
  if(force)params.set('refresh','1')
  if(kind==='channel')params.set('kind','channel')
  return rustRequest<Result>(null,undefined,'v1/person-library?'+params)
}
