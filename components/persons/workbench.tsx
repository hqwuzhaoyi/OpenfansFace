'use client'

import { PrivateImage, PrivateVideo } from '@/components/private-media'
import { useCallback, useEffect, useRef, useState } from 'react'
import Link from 'next/link'
import { AnimatePresence } from 'motion/react'
import { WorkbenchMotion, WorkbenchNotice, WorkbenchStep } from './motion'
import { useTheme } from '@/components/theme-provider'
import { Archive, ArrowDownAZ, ArrowRight, Check, ChevronRight, Copy, FileVideo, Folder, FolderOpen, Grid2X2, Pencil, Play, RefreshCw, Search, ShieldCheck, Sparkles, Trash2, Undo2, X } from 'lucide-react'
import { Dialog, DialogDescription, DialogTitle } from '@/components/ui/dialog'
import { api } from '@/lib/face-api'
import { decodedName } from '@/lib/review-logic'
import type { PlanRow } from '@/lib/review-plan'
import type { ReviewVideo } from '@/lib/review-ui'
import type { LibraryPerson, PersonLibrary, PersonVideo, PersonDirectoryStats } from '@/lib/person-library-model'
import { ExternalProfiles } from './external-profiles'
import { PeachPersonLink } from './peach-link'
import { AccountAssociation } from './account-association'
import { CircleHelp, Link2, Unlink2 } from 'lucide-react'
import { WorkbenchButton as Button, WorkbenchInput as Input, WorkbenchBadge as Badge, WorkbenchCheckbox as Checkbox, WorkbenchCount as Count, WorkbenchDialogContent as DialogContent } from './ui'
import { PersonSearch } from './person-search'
import { PeopleActionDialog } from './people-actions'
import type { PersonBatchAction, PersonBatchResult } from '@/lib/person-batch-model'
import { FileActionDialog, type FileActionSelection } from './file-actions'
import type { PersonFileAction, PersonFileResult, PersonFilePlan } from '@/lib/person-file-model'
import { PersonVideoDialog, type PlayerContextKind } from './video-player-modal'
import { FolderInput, Merge } from 'lucide-react'
import { sortedLibraryPeople, type PersonSort } from '@/lib/person-list-model'
import { readWorkbenchCache, readPersistedWorkbenchCache, writeWorkbenchCache, deleteWorkbenchCache } from '@/components/workbench/state'
import { useBackgroundOperations } from '@/components/workbench/background-operations'
import { isDestructivePersonAction, lockBadgeStatus, resolveEntityLock, type ScopeLockInfo } from '@/lib/locks-model'
import { InlineBeuiLoader, PersonLibrarySkeleton, WorkbenchListSkeleton } from '@/components/workbench/loading-skeletons'
import { Skeleton } from '@/components/ui/skeleton'
import { AnimatedBadge } from '@/components/beui/motion/animated-badge'
import { WorkspaceButton } from '@/components/workbench/inner'
import { WorkbenchHeaderActions, useSyncWorkbenchBreadcrumb, type WorkbenchBreadcrumbSegment } from '@/components/workbench/breadcrumb'
import './tokens.css'
import './workbench.css'

interface Plan {rows:PlanRow[];version:string}
type Undo = {kind:'queue';name:string;vid:string}|{kind:'reject';name:string;vid:string;id:string}
const PERSONS_CACHE_TTL_MS=5*60*1000
const sizeText=(size:number)=>size>=2**40?`${(size/2**40).toFixed(2)} TB`:size>=2**30?`${(size/2**30).toFixed(2)} GB`:size>=2**20?`${(size/2**20).toFixed(1)} MB`:size>=1024?`${(size/1024).toFixed(1)} KB`:`${size} B`
const timeText=(duration?:number)=>duration&&Number.isFinite(duration)?`${Math.floor(duration/60)}:${String(Math.floor(duration%60)).padStart(2,'0')}`:'时长未记录'
const queueVideo=(row:PlanRow):PersonVideo=>({vid:row.vid,path:row.src||row.vid,name:row.name,folder:'.',size:row.size,size_gb:row.size_gb,modified_at:'',thumb:row.thumb,evidence:[],state:'queued'})

const libraryUrlFor=(targetName:string,targetKind:'creator'|'channel')=>targetKind==='channel'?(targetName?`/persons?kind=channel&name=${encodeURIComponent(targetName)}`:'/persons?kind=channel'):(targetName?`/persons/${encodeURIComponent(targetName)}`:'/persons')
const lockKeyFor=(targetName:string,targetKind:'creator'|'channel')=>targetKind==='channel'?`channel:${targetName}`:targetName

export function PersonWorkbench({initialName='',initialKind='creator'}:{initialName?:string;initialKind?:'creator'|'channel'}) {return <WorkbenchMotion><PersonWorkbenchContent initialName={initialName} initialKind={initialKind}/></WorkbenchMotion>}
function PersonWorkbenchContent({initialName='',initialKind='creator'}:{initialName?:string;initialKind?:'creator'|'channel'}) {
  const [kind,setKind]=useState<'creator'|'channel'>(initialKind)
  const isChannel=kind==='channel',cachePrefix=isChannel?'channels':'persons',entityNoun=isChannel?'频道':'人物'
  const initPrefix=initialKind==='channel'?'channels':'persons'
  const [selectedPeople,setSelectedPeople]=useState<string[]>([]),[peopleAction,setPeopleAction]=useState<PersonBatchAction|null>(null)
  const [accountPerson,setAccountPerson]=useState<string|null>(null),[accountsRevision,setAccountsRevision]=useState(0)
  const [people,setPeople]=useState<LibraryPerson[]>(()=>readWorkbenchCache<LibraryPerson[]>(`${initPrefix}:list`,PERSONS_CACHE_TTL_MS)??[]),[peopleError,setPeopleError]=useState(''),[peopleLoading,setPeopleLoading]=useState(()=>!readWorkbenchCache<LibraryPerson[]>(`${initPrefix}:list`,PERSONS_CACHE_TTL_MS))
  const [peopleStats,setPeopleStats]=useState<Record<string,PersonDirectoryStats>>(()=>readWorkbenchCache<Record<string,PersonDirectoryStats>>(`${initPrefix}:stats`,PERSONS_CACHE_TTL_MS)??{}),[statsLoaded,setStatsLoaded]=useState(()=>!!readWorkbenchCache<Record<string,PersonDirectoryStats>>(`${initPrefix}:stats`,PERSONS_CACHE_TTL_MS)),[statsLoading,setStatsLoading]=useState(false),[statsError,setStatsError]=useState(''),[peopleSort,setPeopleSort]=useState<PersonSort>('recent')
  const statsSequence=useRef(0),statsAbort=useRef<AbortController|null>(null)
  const [name,setName]=useState(()=>decodedName(initialName)||readWorkbenchCache<string>(`${initPrefix}:selected`,PERSONS_CACHE_TTL_MS)||readWorkbenchCache<LibraryPerson[]>(`${initPrefix}:list`,PERSONS_CACHE_TTL_MS)?.[0]?.name||''),[peopleQuery,setPeopleQuery]=useState('')
  const [data,setData]=useState<PersonLibrary|null>(()=>{const initial=decodedName(initialName)||readWorkbenchCache<string>(`${initPrefix}:selected`,PERSONS_CACHE_TTL_MS)||readWorkbenchCache<LibraryPerson[]>(`${initPrefix}:list`,PERSONS_CACHE_TTL_MS)?.[0]?.name||'';return initial?readWorkbenchCache<PersonLibrary>(`${initPrefix}:library:${initial}`,PERSONS_CACHE_TTL_MS)??null:null}),[loading,setLoading]=useState(false),[error,setError]=useState('')
  const [plan,setPlan]=useState<Plan|null>(()=>readWorkbenchCache<Plan>('integration:plan',PERSONS_CACHE_TTL_MS)??null),[planError,setPlanError]=useState(''),[planLoading,setPlanLoading]=useState(false)
  const [tab,setTab]=useState<'owned'|'queued'>('owned'),[folder,setFolder]=useState('*'),[query,setQuery]=useState(''),[descending,setDescending]=useState(false)
  const [selected,setSelected]=useState<string[]>([]),[limit,setLimit]=useState(60),[recommendationLimit,setRecommendationLimit]=useState(20)
  const [later,setLater]=useState<string[]>([]),[mobile,setMobile]=useState<'people'|'library'|'suggestions'>('library')
  const [fileAction,setFileAction]=useState<FileActionSelection|null>(null),[pendingFilePlan,setPendingFilePlan]=useState<PersonFilePlan|null>(null)
  const {lockedPeople,lockedVids,enqueuePersonBatch,enqueuePersonFile,enqueueArchive,subscribe}=useBackgroundOperations()
  const [playing,setPlaying]=useState<{video:PersonVideo;context:PlayerContextKind}|null>(null),[busy,setBusy]=useState(false),[message,setMessage]=useState(''),[undo,setUndo]=useState<Undo|null>(null)
  const [confirmArchive,setConfirmArchive]=useState<{rows:PlanRow[];version:string;name:string}|null>(null)
  const { resolved: theme } = useTheme()
  const kindRef=useRef(kind),nameRef=useRef(name),tabRef=useRef(tab),sequence=useRef(0),planSequence=useRef(0),mounted=useRef(true)
  kindRef.current=kind;nameRef.current=name;tabRef.current=tab
  useEffect(()=>{if(name)writeWorkbenchCache(`${cachePrefix}:selected`,name,{persist:true})},[name,cachePrefix])
  useEffect(()=>{mounted.current=true;return()=>{mounted.current=false}},[])
  const loadStats=useCallback(async(force=false,targetKind:'creator'|'channel'=kindRef.current)=>{
    const prefix=targetKind==='channel'?'channels':'persons'
    statsAbort.current?.abort();const controller=new AbortController();statsAbort.current=controller;const token=++statsSequence.current
    const persistedStats=!force?readPersistedWorkbenchCache<Record<string,PersonDirectoryStats>>(`${prefix}:stats`,PERSONS_CACHE_TTL_MS):undefined
    if(persistedStats){setPeopleStats(persistedStats);setStatsLoaded(true)}
    if(force||!persistedStats)setStatsLoading(true)
    setStatsError('')
    const params=new URLSearchParams({stats:'1'})
    if(targetKind==='channel')params.set('kind','channel')
    if(force)params.set('refresh','1')
    try{const result=await api<{stats:Record<string,PersonDirectoryStats>}>(`/api/persons/library?${params}`,{signal:controller.signal});if(mounted.current&&kindRef.current===targetKind&&token===statsSequence.current){writeWorkbenchCache(`${prefix}:stats`,result.stats,{persist:true});setPeopleStats(result.stats);setStatsLoaded(true)}}
    catch(e){if(mounted.current&&!controller.signal.aborted&&kindRef.current===targetKind&&token===statsSequence.current)setStatsError((e as Error).message)}
    finally{if(mounted.current&&!controller.signal.aborted&&kindRef.current===targetKind&&token===statsSequence.current)setStatsLoading(false)}
  },[])
  useEffect(()=>{void loadStats(false,kind);return()=>statsAbort.current?.abort()},[kind,loadStats])
  const loadPeople=useCallback(async(force=false,targetKind:'creator'|'channel'=kindRef.current)=>{
    const prefix=targetKind==='channel'?'channels':'persons'
    const persistedList=!force?readPersistedWorkbenchCache<LibraryPerson[]>(`${prefix}:list`,PERSONS_CACHE_TTL_MS):undefined
    if(persistedList){setPeople(persistedList);setPeopleLoading(false);const selected=readPersistedWorkbenchCache<string>(`${prefix}:selected`,PERSONS_CACHE_TTL_MS);setName(current=>current||selected||persistedList[0]?.name||'')}
    if(!persistedList)setPeopleLoading(true)
    setPeopleError('')
    const params=new URLSearchParams()
    if(targetKind==='channel')params.set('kind','channel')
    if(force)params.set('refresh','1')
    const queryStr=params.toString()
    try {const result=await api<{persons:LibraryPerson[]}>(`/api/persons/library${queryStr?`?${queryStr}`:''}`);if(mounted.current&&kindRef.current===targetKind){writeWorkbenchCache(`${prefix}:list`,result.persons,{persist:true});setPeople(result.persons);setSelectedPeople(current=>current.filter(name=>result.persons.some(p=>p.name===name)));setName(current=>current||result.persons[0]?.name||'')}return result.persons}
    catch(e){if(mounted.current&&kindRef.current===targetKind)setPeopleError((e as Error).message)}finally{if(mounted.current&&kindRef.current===targetKind)setPeopleLoading(false)}
  },[])
  useEffect(()=>{void loadPeople(false,kind)},[kind,loadPeople])
  useEffect(()=>{if(initialName&&decodedName(initialName)!==nameRef.current){const nextName=decodedName(initialName);const targetPrefix=kindRef.current==='channel'?'channels':'persons';setData(readPersistedWorkbenchCache<PersonLibrary>(`${targetPrefix}:library:${nextName}`,PERSONS_CACHE_TTL_MS)??null);setName(nextName)}},[initialName])
  const refresh=useCallback(async(target:string,signal?:AbortSignal,force=false,targetKind:'creator'|'channel'=kindRef.current)=>{
    const prefix=targetKind==='channel'?'channels':'persons'
    const token=++sequence.current
    const cached=!force?readPersistedWorkbenchCache<PersonLibrary>(`${prefix}:library:${target}`,PERSONS_CACHE_TTL_MS):undefined
    if(cached)setData(current=>current??cached)
    if(!cached)setLoading(true)
    setError('')
    const params=new URLSearchParams({name:target})
    if(targetKind==='channel')params.set('kind','channel')
    if(force)params.set('refresh','1')
    try {const next=await api<PersonLibrary>(`/api/persons/library?${params}`,{signal});if(mounted.current&&kindRef.current===targetKind&&nameRef.current===target&&token===sequence.current){writeWorkbenchCache(`${prefix}:library:${target}`,next,{persist:true});writeWorkbenchCache(`${prefix}:library:${next.name}`,next,{persist:true});setData(next);if(next.name!==target){setName(next.name);history.replaceState(null,'',libraryUrlFor(next.name,targetKind))}setFolder(prev=>prev==='*'||next.folders.some(f=>f.name===prev)?prev:'*');setPlaying(current=>current&&current.context==='owned'&&!next.files.some(v=>v.vid===current.video.vid)?null:current);setSelected(prev=>prev.filter(id=>next.files.some(v=>v.vid===id)));setPeople(prev=>{const updated=prev.map(p=>p.name===target?{...p,queued:next.queued}:p);writeWorkbenchCache(`${prefix}:list`,updated,{persist:true});return updated})}return next}
    catch(e){if(!signal?.aborted&&mounted.current&&kindRef.current===targetKind&&nameRef.current===target&&token===sequence.current)setError((e as Error).message);throw e}
    finally{if(mounted.current&&kindRef.current===targetKind&&token===sequence.current&&!signal?.aborted)setLoading(false)}
  },[])
  useEffect(()=>{
    setData(name?readWorkbenchCache<PersonLibrary>(`${cachePrefix}:library:${name}`,PERSONS_CACHE_TTL_MS)??null:null);setSelected([]);setQuery('');setFolder('*');setLater([]);setLimit(60);setRecommendationLimit(20);setUndo(null);setError('');setPlanError('')
    if(!name)return
    const controller=new AbortController();void refresh(name,controller.signal,false,kind).catch(()=>{});return()=>controller.abort()
  },[name,kind,cachePrefix,refresh])
  const loadPlan=useCallback(async(target:string,signal?:AbortSignal)=>{
    const token=++planSequence.current
    if(!readWorkbenchCache('integration:plan',PERSONS_CACHE_TTL_MS))setPlanLoading(true)
    setPlanError('')
    try{const next=await api<Plan>('/api/plan/preview',{signal});writeWorkbenchCache('integration:plan',next,{persist:true});if(mounted.current&&nameRef.current===target&&!signal?.aborted&&token===planSequence.current)setPlan(next);return next}
    catch(e){if(mounted.current&&nameRef.current===target&&!signal?.aborted&&token===planSequence.current)setPlanError((e as Error).message);throw e}
    finally{if(mounted.current&&nameRef.current===target&&!signal?.aborted&&token===planSequence.current)setPlanLoading(false)}
  },[])
  useEffect(()=>{if(tab!=='queued'||!name)return;const controller=new AbortController();void loadPlan(name,controller.signal).catch(()=>{});return()=>controller.abort()},[name,tab,loadPlan])
  const person=people.find(p=>p.name===name)
  const visiblePeople=sortedLibraryPeople(people.map(p=>({...p,...(Object.hasOwn(peopleStats,p.name)?peopleStats[p.name]:statsLoaded&&!statsLoading&&!statsError?{video_count:0,total_bytes:0}:{}),...(p.name===name&&data?{video_count:data.files.length,total_bytes:data.files.reduce((sum,file)=>sum+file.size,0),stats_error:undefined}:{})})),peopleQuery,peopleSort)
  const queueRows=(plan?.rows||[]).filter(r=>r.creator===name&&(r.target_kind==='channel')===isChannel),queueMap=new Map(queueRows.map(row=>[row.vid,row]))
  const allFiles=tab==='owned'?(data?.files||[]):queueRows.map(queueVideo)
  const filtered=allFiles.filter(v=>(tab==='queued'||folder==='*'||v.folder===folder)&&`${v.name} ${v.path}`.toLowerCase().includes(query.toLowerCase())).sort((a,b)=>(descending?-1:1)*a.name.localeCompare(b.name,'zh-CN'))
  const visible=filtered.slice(0,limit),chosen=queueRows.filter(r=>selected.includes(r.vid)),canArchive=chosen.length>0&&chosen.every(r=>r.status==='ok')
  const candidates=[...(data?.recommendations||[])].sort((a,b)=>Number(later.includes(a.vid))-Number(later.includes(b.vid))||later.indexOf(a.vid)-later.indexOf(b.vid))
  function switchKind(nextKind:'creator'|'channel'){
    if(nextKind===kind)return
    const nextPrefix=nextKind==='channel'?'channels':'persons'
    const cachedList=readPersistedWorkbenchCache<LibraryPerson[]>(`${nextPrefix}:list`,PERSONS_CACHE_TTL_MS)??[]
    const cachedStats=readPersistedWorkbenchCache<Record<string,PersonDirectoryStats>>(`${nextPrefix}:stats`,PERSONS_CACHE_TTL_MS)??{}
    const nextName=readPersistedWorkbenchCache<string>(`${nextPrefix}:selected`,PERSONS_CACHE_TTL_MS)||cachedList[0]?.name||''
    const cachedLib=nextName?readPersistedWorkbenchCache<PersonLibrary>(`${nextPrefix}:library:${nextName}`,PERSONS_CACHE_TTL_MS)??null:null
    setKind(nextKind);setPeople(cachedList);setPeopleLoading(!cachedList.length);setPeopleStats(cachedStats);setStatsLoaded(Boolean(Object.keys(cachedStats).length));setPeopleError('');setStatsError('')
    setName(nextName);setData(cachedLib);setSelectedPeople([]);setSelected([]);setPeopleQuery('');setQuery('');setFolder('*');setTab('owned');setLater([]);setPlaying(null);setFileAction(null);setPeopleAction(null);setAccountPerson(null);setConfirmArchive(null);setMessage('');setError('')
    history.replaceState(null,'',libraryUrlFor(nextName,nextKind))
  }
  function selectPerson(next:string){if(next===name)return;setMessage('');setData(readWorkbenchCache<PersonLibrary>(`${cachePrefix}:library:${next}`,PERSONS_CACHE_TTL_MS)??null);setSelected([]);setName(next);setTab('owned');setMobile('library');history.replaceState(null,'',libraryUrlFor(next,kind))}
  function switchTab(next:'owned'|'queued'){setTab(next);setSelected([]);setQuery('');setFolder('*');setLimit(60)}
  function toggle(vid:string){setSelected(prev=>prev.includes(vid)?prev.filter(v=>v!==vid):(lockedVids.has(vid)||Boolean(name&&lockedPeople.has(lockKeyFor(name,kind))))?prev:[...prev,vid])}
  function notify(text:string){setMessage(text)}
  const reloadAfterSave=useCallback(async(target:string,force=false)=>{await refresh(target,undefined,force).catch(()=>notify('操作已保存，列表刷新失败，请点刷新，不要重复提交。'));if(tabRef.current==='queued')await loadPlan(target).catch(()=>{})},[refresh,loadPlan])
  async function enqueue(video:PersonVideo){
    if(!busy)window.location.assign('/review?vid='+encodeURIComponent(video.vid))
  }
  async function reject(video:PersonVideo){
    if(busy)return;const target=name;setBusy(true);setUndo(null)
    try{const result=await api<{id:string}>('/api/persons/recommendations',{method:'POST',body:JSON.stringify({name:target,vid:video.vid})});setUndo({kind:'reject',name:target,vid:video.vid,id:result.id});notify(`已记为“不是此${entityNoun}”，不再向当前${entityNoun}推荐。`);await reloadAfterSave(target,true)}catch(e){notify((e as Error).message)}finally{setBusy(false)}
  }
  async function undoLast(){
    if(!undo||busy)return;const action=undo;setBusy(true)
    try{await api(action.kind==='queue'?'/api/plan/queue':'/api/persons/recommendations',{method:'DELETE',body:JSON.stringify(action.kind==='queue'?{vids:[action.vid]}:action)});setUndo(null);notify('已撤销，视频可重新核对。');await reloadAfterSave(action.name,true)}catch(e){notify((e as Error).message)}finally{setBusy(false)}
  }
  async function returnToReview(vids:string[]){
    if(busy||!vids.length)return;const target=name;setBusy(true);setUndo(null)
    try{await api('/api/plan/queue',{method:'DELETE',body:JSON.stringify({vids})});notify('已撤销人物归名，文件没有移动。');setSelected([]);await reloadAfterSave(target,true)}catch(e){notify((e as Error).message)}finally{setBusy(false)}
  }
  function applyArchive(){
    if(!confirmArchive)return
    if(lockedPeople.has(lockKeyFor(confirmArchive.name,kind))||confirmArchive.rows.some(r=>lockedVids.has(r.vid)))return
    const snapshot=confirmArchive
    setConfirmArchive(null)
    setUndo(null)
    const sizeGb=(snapshot.rows.reduce((sum,r)=>sum+(r.size_gb||0),0)).toFixed(2)
    const rowVersions:Record<string,string>={}
    for(const r of snapshot.rows){if(r.row_version)rowVersions[r.vid]=r.row_version}
    enqueueArchive({vids:snapshot.rows.map(v=>v.vid),version:snapshot.version,...(Object.keys(rowVersions).length?{rowVersions}:{}),creators:[snapshot.name],sizeGb,personName:snapshot.name})
    setSelected(prev=>prev.filter(vid=>!snapshot.rows.some(r=>r.vid===vid)))
  }
  useEffect(()=>{
    return subscribe(event=>{
      if(event.type==='person-batch-settled'){
        const {task}=event
        const current=nameRef.current
        void (async()=>{
          const currentPeople=await loadPeople(true)
          void loadStats(true)
          setAccountsRevision(n=>n+1)
          if(task.people.includes(current)){
            const next=task.target||(currentPeople?.some(p=>p.name===current)?current:currentPeople?.[0]?.name||'')
            if(next){
              if(next!==current){deleteWorkbenchCache('persons:library:'+next);setData(null);setPlan(null);setName(next);history.replaceState(null,'',`/persons/${encodeURIComponent(next)}`)}
              await reloadAfterSave(next,true)
            }else{
              setData(null);setPlan(null);setName('');history.replaceState(null,'','/persons')
            }
          }
        })()
      }else if(event.type==='person-file-settled'){
        const {task}=event
        const current=nameRef.current
        void loadStats(true)
        if(task.action==='delete-person'&&current===task.person){
          void (async()=>{
            deleteWorkbenchCache('persons:library:'+current)
            const currentPeople=await loadPeople(true)
            const next=currentPeople?.some(p=>p.name===current)?current:currentPeople?.[0]?.name||''
            if(next){
              if(next!==current){deleteWorkbenchCache('persons:library:'+next);setData(null);setPlan(null);setName(next);history.replaceState(null,'',`/persons/${encodeURIComponent(next)}`)}
              await reloadAfterSave(next,true)
            }else{
              setData(null);setPlan(null);setName('');history.replaceState(null,'','/persons')
            }
          })()
          return
        }
        void loadPeople(true)
        if(task.action==='review-delete'||task.action==='review-peach-handoff'){
          if(current)void reloadAfterSave(current,true)
        }else if(current&&(current===task.person||current===task.targetPerson||current===task.result?.person)){
          const nextPerson=task.result?.person||current
          if(nextPerson!==current&&(task.action==='rename-person'||task.action==='merge-person')){
            deleteWorkbenchCache('persons:library:'+nextPerson);setData(null);setPlan(null);setName(nextPerson);setTab('owned');history.replaceState(null,'',`/persons/${encodeURIComponent(nextPerson)}`)
          }else{
            void reloadAfterSave(current,true)
          }
        }
      }else if(event.type==='archive-settled'||event.type==='auto-merge-settled'){
        const {task}=event
        const current=nameRef.current
        const currentKind=kindRef.current
        const currentLock=current?lockKeyFor(current,currentKind):''
        void loadPeople(true,currentKind)
        void loadStats(true,currentKind)
        if(current&&(task.creators.includes(current)||task.creators.includes(currentLock)||('personName' in task&&task.personName===current))){
          void reloadAfterSave(current,true)
        }
      }else if(event.type==='server-op-settled'){
        const {settled}=event
        const current=nameRef.current
        const currentKind=kindRef.current
        const currentLock=current?lockKeyFor(current,currentKind):''
        void (async()=>{
          const affectsCurrent=Boolean(current)&&(settled.people.includes(current)||settled.people.includes(currentLock))
          if(isDestructivePersonAction(settled.action)||settled.people.length>0){
            setAccountsRevision(n=>n+1)
          }
          if(!current){
            void loadPeople(true,currentKind)
            void loadStats(true,currentKind)
            return
          }
          if(currentKind==='creator'&&affectsCurrent&&isDestructivePersonAction(settled.action)){
            const currentPeople=await loadPeople(true,'creator')
            void loadStats(true,'creator')
            const stillExists=currentPeople?.some(p=>p.name===current)
            if(!stillExists){
              const next=settled.people.find(p=>p!==current&&currentPeople?.some(cp=>cp.name===p))||currentPeople?.[0]?.name||''
              if(next){
                deleteWorkbenchCache('persons:library:'+next);setData(null);setPlan(null);setName(next);setTab('owned');history.replaceState(null,'',libraryUrlFor(next,'creator'))
                await reloadAfterSave(next,true)
              }else{
                setData(null);setPlan(null);setName('');history.replaceState(null,'','/persons')
              }
              return
            }
          }else{
            void loadPeople(true,currentKind)
            void loadStats(true,currentKind)
          }
          if(affectsCurrent||settled.people.length===0){
            await reloadAfterSave(current,true)
          }
        })()
      }
    })
  },[subscribe,loadPeople,loadStats,reloadAfterSave])
  async function rolledBackFileAction(){
    const current=nameRef.current
    deleteWorkbenchCache('persons:list');deleteWorkbenchCache('persons:stats')
    if(current)deleteWorkbenchCache('persons:library:'+current)
    // Refresh observations after compensation without applying success-only selection or notice changes.
    await Promise.allSettled([loadPeople(true),loadStats(true),...(current?[refresh(current,undefined,true)]:[]),...(current&&tabRef.current==='queued'?[loadPlan(current)]:[])])
  }
  async function savedFileAction(result:PersonFileResult){
    setSelected([]);setUndo(null)
    deleteWorkbenchCache('persons:library:'+name);deleteWorkbenchCache('persons:list');deleteWorkbenchCache('persons:stats')
    notify(result.warning|| (fileAction?.action==='merge-person'?`已将 ${name} 合并到 ${result.person}`:fileAction?.action==='rename-person'?`人物已重命名为 ${result.person}`:result.staged?`已将 ${result.changed} 个视频移入回收站`:`已更新 ${result.changed} 个文件，路径和记录已同步`))
    await loadPeople(true);void loadStats(true)
    if(result.person!==name){deleteWorkbenchCache('persons:library:'+result.person);setData(null);setPlan(null);setName(result.person);setTab('owned');history.replaceState(null,'',`/persons/${encodeURIComponent(result.person)}`)}
    else await reloadAfterSave(name,true)
  }
  async function savedPeopleAction(result:PersonBatchResult){
    for(const item of result.completed)deleteWorkbenchCache('persons:library:'+item)
    if(result.target)deleteWorkbenchCache('persons:library:'+result.target)
    deleteWorkbenchCache('persons:list');deleteWorkbenchCache('persons:stats')
    setSelectedPeople(result.remaining);setSelected([]);setUndo(null);setData(null);setPlan(null)
    const currentPeople=await loadPeople(true);void loadStats(true);setAccountsRevision(n=>n+1)
    if(result.target&&result.ok)setMobile('library')
    const next=result.target||(currentPeople?.some(p=>p.name===name)?name:currentPeople?.[0]?.name||'')
    if(next){deleteWorkbenchCache('persons:library:'+next);setName(next);history.replaceState(null,'',`/persons/${encodeURIComponent(next)}`);await reloadAfterSave(next,true)}
    else {setName('');history.replaceState(null,'','/persons')}
    notify(result.ok?peopleAction==='merge'?`已合并 ${result.completed.length} 个人物，保留 ${result.target}`:`已删除 ${result.completed.length} 个人物，目录文件已移入回收站`:`已完成 ${result.completed.length} 项，剩余 ${result.remaining.length} 项未完成`)
  }
  const manageFiles=(action:PersonFileAction,files:PersonVideo[])=>{if(pendingFilePlan){setFileAction({action:pendingFilePlan.action,files:[],resumePlan:pendingFilePlan});return};setMessage('');setUndo(null);setFileAction({action,files})}
  const count=tab==='owned'?data?.files.length:plan?queueRows.length:data?.queued??person?.queued
  const selectableVisiblePeople=visiblePeople.filter(p=>!lockedPeople.has(lockKeyFor(p.name,kind)))
  const selectedPeopleLocked=selectedPeople.some(p=>lockedPeople.has(lockKeyFor(p,kind)))
  const currentPersonLocked=Boolean(name&&lockedPeople.has(lockKeyFor(name,kind)))
  const selectedVideosLocked=selected.some(vid=>lockedVids.has(vid))
  const chosenVideosLocked=chosen.some(r=>lockedVids.has(r.vid))
  const confirmArchiveLocked=Boolean(confirmArchive&&(currentPersonLocked||lockedPeople.has(lockKeyFor(confirmArchive.name,kind))||confirmArchive.rows.some(r=>lockedVids.has(r.vid))))
  const selectableVisibleVideos=visible.filter(v=>!lockedVids.has(v.vid)&&!currentPersonLocked)
  const initialPeoplePending=peopleLoading&&!name
  const ownedInitialLoading=initialPeoplePending||(loading&&!data)||(Boolean(name)&&!data&&!error)
  const queuedInitialLoading=initialPeoplePending||(planLoading&&!plan)
  const activeTabInitialLoading=tab==='owned'?ownedInitialLoading:queuedInitialLoading
  const activeTabBusy=initialPeoplePending||(tab==='owned'?loading||ownedInitialLoading:planLoading)
  const recInitialLoading=ownedInitialLoading
  const personSubSegment:WorkbenchBreadcrumbSegment|null=name?(tab==='queued'?{key:'tab:queued',label:'待归档'}:folder!=='*'?{key:`folder:${folder}`,label:folder==='.'?'根目录':folder}:null):null
  const breadcrumbItems:WorkbenchBreadcrumbSegment[]=[
    {key:'home',label:'首页',href:'/',icon:'home'},
    {
      key:'persons',
      label:isChannel?'频道库':'人物库',
      ...(name?{
        href:libraryUrlFor('',kind),
        onClick:()=>{if(window.innerWidth<=767)setMobile('people');else document.querySelector<HTMLInputElement>('.pw-people input')?.focus()},
      }:{}),
    },
    ...(name?[{
      key:`${kind}:${name}`,
      label:name,
      ...(personSubSegment?{
        href:libraryUrlFor(name,kind),
        onClick:()=>{if(tab!=='owned')switchTab('owned');else if(folder!=='*'){setFolder('*');setLimit(60);setSelected([])}},
      }:{}),
    }]:[]),
    ...(personSubSegment?[personSubSegment]:[]),
  ]
  useSyncWorkbenchBreadcrumb(breadcrumbItems)
  const hasMobileAlertBar=Boolean((name&&currentPersonLocked)||pendingFilePlan)
  return <div className="pw pw-directory pw-live" data-theme={theme}>
    <WorkbenchHeaderActions
      mobileInline={
        <WorkspaceButton variant="ghost" size="icon" aria-label={`刷新${entityNoun}和视频`} title="刷新" disabled={loading||peopleLoading} onClick={()=>{deleteWorkbenchCache(`${cachePrefix}:list`);deleteWorkbenchCache(`${cachePrefix}:stats`);if(name)deleteWorkbenchCache(`${cachePrefix}:library:${name}`);void loadPeople(true,kind);void loadStats(true,kind);if(name){void refresh(name,undefined,true,kind).catch(()=>{});if(tab==='queued')void loadPlan(name).catch(()=>{})}}}><RefreshCw size={15}/></WorkspaceButton>
      }
      mobileBar={hasMobileAlertBar?(
        <>
          {name&&currentPersonLocked&&<AnimatedBadge size="sm" status={lockBadgeStatus(lockedPeople.get(lockKeyFor(name,kind))?.status)}>{lockedPeople.get(lockKeyFor(name,kind))?.label}</AnimatedBadge>}
          {pendingFilePlan&&<WorkspaceButton variant="outline" size="sm" onClick={()=>setFileAction({action:pendingFilePlan.action,files:[],resumePlan:pendingFilePlan})}>查看文件操作</WorkspaceButton>}
        </>
      ):null}
    >
      {name&&currentPersonLocked&&<AnimatedBadge size="sm" status={lockBadgeStatus(lockedPeople.get(lockKeyFor(name,kind))?.status)}>{lockedPeople.get(lockKeyFor(name,kind))?.label}</AnimatedBadge>}
      {pendingFilePlan&&<WorkspaceButton variant="outline" size="sm" onClick={()=>setFileAction({action:pendingFilePlan.action,files:[],resumePlan:pendingFilePlan})}>查看文件操作</WorkspaceButton>}
      <WorkspaceButton variant="ghost" size="icon" aria-label={`刷新${entityNoun}和视频`} title="刷新" disabled={loading||peopleLoading} onClick={()=>{deleteWorkbenchCache(`${cachePrefix}:list`);deleteWorkbenchCache(`${cachePrefix}:stats`);if(name)deleteWorkbenchCache(`${cachePrefix}:library:${name}`);void loadPeople(true,kind);void loadStats(true,kind);if(name){void refresh(name,undefined,true,kind).catch(()=>{});if(tab==='queued')void loadPlan(name).catch(()=>{})}}}><RefreshCw size={15}/></WorkspaceButton>
    </WorkbenchHeaderActions>
    <div className="pw-surface">
      <nav className="pw-mobile-nav" aria-label="人物与频道工作区">{(['people','library','suggestions'] as const).map((section,i)=><Button key={section} data-active={mobile===section} onClick={()=>setMobile(section)}>{[entityNoun,'视频目录','推荐'][i]}{section==='people'&&people.length>0?<Badge>{people.length}</Badge>:section==='suggestions'&&candidates.length>0?<Badge>{candidates.length}</Badge>:null}</Button>)}</nav>
      <div className="pw-layout" data-mobile={mobile}>
        <aside className="pw-people"><div className="pw-panel-title"><div className="inline-flex rounded-lg border border-border bg-muted/40 p-0.5" role="group" aria-label="浏览类型">{(['creator','channel'] as const).map(option=><button key={option} type="button" aria-pressed={kind===option} className={`rounded-md px-2.5 py-1 text-xs font-medium ${kind===option?'bg-background text-foreground shadow-xs':'text-muted-foreground hover:text-foreground'}`} onClick={()=>switchKind(option)}>{option==='channel'?'频道':'人物'}</button>)}</div><span><Count value={people.length}/></span></div><PersonSearch value={peopleQuery} onChange={setPeopleQuery} sort={peopleSort} onSortChange={setPeopleSort} theme={theme}/>{!isChannel&&<div className="pw-people-select-all"><Checkbox label="全选" aria-label="选择当前搜索结果" checked={selectableVisiblePeople.length>0&&selectableVisiblePeople.every(p=>selectedPeople.includes(p.name))} indeterminate={selectableVisiblePeople.some(p=>selectedPeople.includes(p.name))&&!selectableVisiblePeople.every(p=>selectedPeople.includes(p.name))} disabled={!selectableVisiblePeople.length} onCheckedChange={checked=>setSelectedPeople(current=>checked?[...new Set([...current,...selectableVisiblePeople.map(p=>p.name)])]:current.filter(name=>!selectableVisiblePeople.some(p=>p.name===name)))}/></div>}<div className="pw-person-list" aria-busy={peopleLoading&&!people.length}>
          {peopleLoading&&!people.length&&<WorkbenchListSkeleton count={7} variant="person" label={`正在加载${entityNoun}`}/>}
          {peopleError&&<ErrorBox text={peopleError} retry={()=>void loadPeople(false,kind)}/>}
          {visiblePeople.map(p=>{
            const lock=lockedPeople.get(lockKeyFor(p.name,kind))
            const isChecked=selectedPeople.includes(p.name)
            return <div key={p.name} className="pw-person-row" data-selected={p.name===name} data-checked={isChecked} data-locked={Boolean(lock)}>{!isChannel&&<Checkbox className="pw-person-checkbox" aria-label={`选择人物 ${p.name}`} checked={isChecked} disabled={Boolean(lock)&&!isChecked} onCheckedChange={checked=>{if(checked&&lock)return;setSelectedPeople(current=>checked?[...new Set([...current,p.name])]:current.filter(n=>n!==p.name))}}/>}<Button className="pw-person" aria-pressed={p.name===name} onClick={()=>selectPerson(p.name)}><span className="pw-avatar">{p.rep_thumb?<img data-private-media draggable={false} src={p.rep_thumb} alt="" loading="lazy"/>:Array.from(p.name)[0]||'?'}</span><span className="pw-person-copy"><strong title={p.name}>{p.name}</strong><small className="pw-person-stat" title={p.stats_error||undefined}>{p.video_count!=null&&p.total_bytes!=null?<><span>{p.video_count.toLocaleString('zh-CN')} 个视频</span><span>{sizeText(p.total_bytes)}</span></>:p.stats_error||statsError?<span>{p.stats_error?'统计不可用':'统计未加载'}</span>:<Skeleton className="inline-block h-2.5 w-20 align-middle"/>}</small></span>{lock?<AnimatedBadge size="sm" status={lockBadgeStatus(lock.status)}>{lock.label}</AnimatedBadge>:p.queued>0&&<Badge className="pw-counter" title={`${p.queued} 个待归档`} aria-label={`${p.queued} 个待归档`}>{p.queued}</Badge>}</Button>{!isChannel&&<Button className="pw-account-link" data-linked={(p.account_count||0)>0} disabled={Boolean(lock)} title={p.account_error||(p.account_count==null?'关联状态未读取':p.account_count?`已手动关联 ${p.account_count} 个账号`:'关联账号')} aria-label={`${p.name}：${p.account_count==null?'关联状态未读取':p.account_count?`已关联 ${p.account_count} 个账号`:'未关联账号'}，管理关联`} onClick={()=>setAccountPerson(p.name)}><span>{p.account_count==null?<CircleHelp size={15}/>:p.account_count?<Link2 size={15}/>:<Unlink2 size={15}/>}{p.account_count!=null&&p.account_count>0&&<b>{p.account_count}</b>}</span></Button>}</div>
          })}
          {!peopleLoading&&!peopleError&&!visiblePeople.length&&<p className="pw-load">{peopleQuery?`没有匹配的${entityNoun}。`:`暂无${entityNoun}，先确认视频归属。`}</p>}
        </div><div className="pw-person-foot">
          {!isChannel&&selectedPeople.length>0?<WorkbenchStep phase="selected" className="pw-people-bulk"><div className="pw-people-selection"><span className="pw-selection-count" aria-live="polite" aria-atomic="true">已选 <Count value={selectedPeople.length}/> 人</span><Button className="pw-clear-people" aria-label="清空人物选择" title="清空选择" onClick={()=>{setSelectedPeople([]);document.querySelector<HTMLButtonElement>('.pw-people [aria-label="选择当前搜索结果"]')?.focus()}}><X size={14}/></Button></div><div className="pw-people-bulk-actions" role="group" aria-label="人物批量操作"><Button aria-label="删除所选人物" disabled={selectedPeople.length>50||selectedPeopleLocked} onClick={()=>setPeopleAction('delete')}><Trash2 size={14}/>删除</Button><Button aria-label="合并所选人物" disabled={selectedPeople.length<2||selectedPeople.length>50||selectedPeopleLocked} title="勾选至少两个人物后合并" onClick={()=>setPeopleAction('merge')}><Merge size={14}/>合并</Button></div>{selectedPeopleLocked&&<small>已选人物正在处理</small>}{selectedPeople.length>50&&<small>单次最多操作 50 个人物</small>}</WorkbenchStep>:<div className="pw-foot-note pw-foot-count">{visiblePeople.length} / {people.length} {isChannel?'个频道':'人'}</div>}
          {(statsLoading||statsError)&&<div className="pw-foot-note">{statsLoading?<InlineBeuiLoader label="正在统计视频数量和体积" size={12}/>:<p role="alert">统计未更新<Button onClick={()=>void loadStats(true,kind)}>重试</Button></p>}</div>}
        </div></aside>
        <main className="pw-library"><div className="pw-library-body"><div className="pw-library-head"><div><h2 className="pw-library-title">{name||`选择${entityNoun}`}<span>的{isChannel?'频道目录':'影像库'}</span>{!isChannel&&<Button className="pw-person-rename" aria-label="重命名人物" title="重命名人物" disabled={busy||currentPersonLocked||loading||!name} onClick={()=>manageFiles('rename-person',[])}><Pencil size={14}/></Button>}</h2>{name&&<p><FolderOpen size={13} aria-hidden="true"/><span className="pw-library-location" title={data?.root}>{isChannel?'channels':'creators'} / {name}</span><span>·</span>{data?`${data.files.length} 个视频`:loading?<InlineBeuiLoader label={`正在读取${entityNoun}目录`} size={12}/>:'—'}</p>}</div><PeachPersonLink name={name} kind={kind} refreshKey={data}/></div>
          {!isChannel&&name&&<ExternalProfiles name={name} compact refreshKey={accountsRevision} onManage={()=>setAccountPerson(name)}/>}
          <div className="pw-tabs" role="group" aria-label="文件状态"><Button data-active={tab==='owned'} onClick={()=>switchTab('owned')}><Grid2X2 size={14}/>已有视频<Badge>{data?.files.length??'—'}</Badge></Button><Button data-active={tab==='queued'} onClick={()=>switchTab('queued')}><Archive size={14}/>待归档<Badge>{plan?queueRows.length:data?.queued??person?.queued??'—'}</Badge></Button></div>
          <div className="pw-toolbar"><label className="pw-search"><Search size={14}/><Input aria-label="搜索视频" placeholder="搜索文件名或路径…" value={query} onChange={e=>{setQuery(e.target.value);setLimit(60);setSelected([])}}/></label><Button className="pw-icon" aria-label={descending?'按名称正序':'按名称倒序'} onClick={()=>setDescending(v=>!v)}><ArrowDownAZ size={16}/></Button>{(!isChannel||tab==='queued')&&<Button className="pw-text-button" disabled={!selectableVisibleVideos.length} onClick={()=>setSelected(selectableVisibleVideos.every(v=>selected.includes(v.vid))?selected.filter(id=>!selectableVisibleVideos.some(v=>v.vid===id)):[...new Set([...selected,...selectableVisibleVideos.map(v=>v.vid)])])}>选择本页</Button>}</div>
          {tab==='owned'&&data&&<div className="pw-folders" data-has-subfolders={data.folders.some(f=>f.name!=='.')?'true':'false'}><Button data-active={folder==='*'} onClick={()=>{setFolder('*');setLimit(60);setSelected([])}}><Folder size={13}/>全部视频</Button>{data.folders.some(f=>f.name!=='.')&&data.folders.map(f=><Button key={f.name} data-active={folder===f.name} onClick={()=>{setFolder(f.name);setLimit(60);setSelected([])}}><Folder size={13}/>{f.name==='.'?'根目录':f.name}<span>{f.count}</span></Button>)}</div>}
          <div className="pw-library-scroll" key={`${kind}-${name}-${tab}`} aria-busy={activeTabBusy}>
            {(tab==='owned'?loading&&!!data:planLoading&&!!plan)&&<div className="mb-3"><InlineBeuiLoader label={tab==='owned'?`正在刷新${entityNoun}目录`:'正在检查待归档路径'}/></div>}
            {(tab==='owned'?error:planError)&&<ErrorBox text={tab==='owned'?error:planError} retry={()=>{if(tab==='owned')void refresh(name,undefined,false,kind).catch(()=>{});else void loadPlan(name).catch(()=>{})}}/>}
            <div className="pw-section-heading"><h2>{tab==='owned'?(folder==='*'?'全部视频':folder==='.'?'根目录':folder):'已确认，尚未归档'}</h2><small>{filtered.length} 个{filtered.length!==(count||0)?'匹配结果':''}</small></div>
            {activeTabInitialLoading?<PersonLibrarySkeleton count={6} label={tab==='owned'?`正在读取${entityNoun}目录`:'正在检查待归档路径'}/>:<div className="pw-clips">{visible.map(video=>{const videoLock=resolveEntityLock(lockedVids.get(video.vid),currentPersonLocked?lockedPeople.get(lockKeyFor(name,kind)):undefined);return <VideoCard key={video.vid} video={video} queue={queueMap.get(video.vid)} queued={tab==='queued'} selectable={!isChannel||tab==='queued'} selected={selected.includes(video.vid)} busy={busy||Boolean(videoLock)} lock={videoLock} onToggle={()=>toggle(video.vid)} onPlay={()=>setPlaying({video,context:tab})} onReturn={()=>void returnToReview([video.vid])} onManage={isChannel?undefined:action=>manageFiles(action,[video])} notify={notify}/>})}</div>}
            {filtered.length>visible.length&&<Button className="pw-load-more" onClick={()=>setLimit(n=>n+60)}>再显示 60 个（已显示 {visible.length} / {filtered.length}）</Button>}
            {!(activeTabBusy||(tab==='owned'?error:planError))&&!filtered.length&&<div className="pw-empty pw-empty-library"><FolderOpen size={30}/><h3>{query?'没有匹配的视频':tab==='queued'?`当前${entityNoun}没有待归档任务`:`这个${entityNoun}目录暂时没有视频`}</h3><p>{tab==='queued'?'核对右侧候选后，确认归属即可进入这里。':data&&!data.directory_exists?`第一次归档时会创建${entityNoun}目录。`:'右侧推荐经确认和归档后会出现在这里。'}</p></div>}
          </div></div>
          {!isChannel&&tab==='owned'&&selected.length>0&&<div className="pw-archive-actions"><span>已选 {selected.length} 个{selectedVideosLocked?' · 含处理中视频':''}{selected.length>500?' · 单次最多 500 个':''}</span><div><Button disabled={currentPersonLocked||selectedVideosLocked||selected.length>500} className="pw-outline" onClick={()=>manageFiles('move-files',allFiles.filter(file=>selected.includes(file.vid)))}><FolderInput size={14}/>移动所选</Button><Button disabled={currentPersonLocked||selectedVideosLocked||selected.length>500} className="pw-danger" onClick={()=>manageFiles('delete-files',allFiles.filter(file=>selected.includes(file.vid)))}><Trash2 size={14}/>删除所选</Button></div></div>}
          {tab==='queued'&&<div className="pw-archive-actions"><span>已选 {chosen.length} 个{chosenVideosLocked?' · 含处理中视频':''}{chosen.some(r=>r.status!=='ok')?' · 含需处理的项目':''}</span><div><Button disabled={busy||currentPersonLocked||chosenVideosLocked||!chosen.length} className="pw-outline" onClick={()=>void returnToReview(chosen.map(r=>r.vid))}>撤销归名</Button><Button className="pw-primary" disabled={currentPersonLocked||chosenVideosLocked||planLoading||!canArchive||!plan} onClick={()=>setConfirmArchive({rows:chosen,version:plan!.version,name})}>归档所选<ArrowRight size={14}/></Button></div></div>}
        </main>
        <aside className="pw-recommendations"><div className="pw-rec-title"><div><Sparkles size={17}/><h2>推荐加入</h2><Badge>{candidates.length}</Badge></div></div><div className="pw-rec-scroll" aria-busy={recInitialLoading}>
          {recInitialLoading&&<WorkbenchListSkeleton count={3} variant="card" label="正在读取推荐依据"/>}
          {error&&<ErrorBox text={error} retry={()=>void refresh(name,undefined,false,kind).catch(()=>{})}/>}
          {candidates.slice(0,recommendationLimit).map(video=><Recommendation key={video.vid} video={video} name={name} isChannel={isChannel} busy={busy||currentPersonLocked||lockedVids.has(video.vid)} notify={notify} play={()=>setPlaying({video,context:'recommendation'})} add={()=>void enqueue(video)} reject={()=>void reject(video)} later={()=>{setLater(prev=>[...prev.filter(id=>id!==video.vid),video.vid]);notify('已放到本次推荐末尾，稍后核对。')}}/>)}
          {candidates.length>recommendationLimit&&<Button className="pw-load-more" onClick={()=>setRecommendationLimit(n=>n+20)}>再显示 20 条推荐</Button>}
          {!recInitialLoading&&!loading&&!error&&!candidates.length&&<div className="pw-empty"><Check size={26}/><h3>暂时没有待核对推荐</h3><p>已确认的可到“待归档”查看。</p></div>}
        </div><div className="pw-rec-footer">确认归属 → 待归档 → 执行文件归档</div></aside>
      </div>
    </div>
    <AnimatePresence initial={false}>{message&&<WorkbenchNotice><span>{message}</span>{undo&&<Button disabled={busy} onClick={()=>void undoLast()}><Undo2 size={13}/>撤销这次</Button>}<Button aria-label="关闭提示" onClick={()=>setMessage('')}><X size={14}/></Button></WorkbenchNotice>}</AnimatePresence>
    {!isChannel&&peopleAction&&<PeopleActionDialog action={peopleAction} people={selectedPeople} directoryPeople={people} theme={theme} onClose={()=>setPeopleAction(null)} onSaved={savedPeopleAction} onBusyChange={()=>{}} onEnqueueBackground={({plan,people:batchPeople,thumbs})=>{enqueuePersonBatch({plan,people:batchPeople,thumbs});setSelectedPeople(prev=>prev.filter(p=>!batchPeople.includes(p)))}}/>}
    {!isChannel&&fileAction&&<FileActionDialog key={`${fileAction.action}:${fileAction.files.map(v=>v.vid).join()}`} selection={fileAction} person={fileAction.resumePlan?.person||name} people={people} theme={theme} onClose={()=>setFileAction(null)} onSaved={savedFileAction} onRolledBack={rolledBackFileAction} onBusyChange={()=>{}} onSubmitted={setPendingFilePlan} onForget={()=>{setPendingFilePlan(null)}} onEnqueueBackground={({plan,person:targetPerson})=>{enqueuePersonFile({plan,person:targetPerson});const targetVids=new Set(fileAction.files.map(f=>f.vid));setSelected(prev=>prev.filter(id=>!targetVids.has(id)))}}/>}
    {!isChannel&&accountPerson&&<AccountAssociation key={accountPerson} name={accountPerson} theme={theme} onClose={()=>setAccountPerson(null)} onChanged={()=>{setAccountsRevision(n=>n+1);void loadPeople(false,'creator')}}/>}
    <PersonVideoDialog
      video={playing?.video||null}
      playlist={playing?.context==='recommendation'?candidates:filtered}
      context={playing?.context||tab}
      personName={name}
      personRoot={data?.root}
      selectedIds={selected}
      busy={busy||currentPersonLocked||Boolean(playing&&lockedVids.has(playing.video.vid))}
      theme={theme}
      onClose={()=>setPlaying(null)}
      onSelectVideo={next=>setPlaying(current=>current?{...current,video:next}:null)}
      onToggleCheck={toggle}
      onManageFile={isChannel?undefined:(action,video)=>manageFiles(action,[video])}
      onReturnQueued={vid=>void returnToReview([vid])}
      onAcceptRecommendation={video=>void enqueue(video)}
      onRejectRecommendation={video=>void reject(video)}
      onLaterRecommendation={video=>{setLater(prev=>[...prev.filter(id=>id!==video.vid),video.vid]);notify('已放到本次推荐末尾，稍后核对。')}}
      notify={notify}
    />
    <Dialog open={!!confirmArchive} onOpenChange={open=>!open&&setConfirmArchive(null)}><DialogContent className="pw-modal" data-theme={theme}><DialogTitle>归档选中的 {confirmArchive?.rows.length} 个视频？</DialogTitle><DialogDescription>这一步会移动文件到已确认{entityNoun}的目录，并同步 Peach 账本。未选中的任务继续保留。</DialogDescription><div className="pw-archive-confirm">{confirmArchive?.rows.map(row=><div key={row.vid}><strong>{row.name}</strong><CopyPath value={row.dst||''} label="目标路径" notify={notify}/></div>)}</div><div className="pw-modal-actions"><Button onClick={()=>setConfirmArchive(null)}>返回检查</Button><Button className="pw-primary" disabled={confirmArchiveLocked} onClick={()=>void applyArchive()}>确认移动并归档</Button></div></DialogContent></Dialog>
  </div>
}

function ErrorBox({text,retry}:{text:string;retry:()=>void}){return <div className="pw-error" role="alert"><p>{text}</p><Button className="pw-outline" onClick={retry}>重新加载</Button></div>}
function CopyPath({value,label='原文件路径',notify}:{value:string;label?:string;notify:(message:string)=>void}){
  return <div className="pw-source-path"><div><span>{label}</span><Button aria-label={`复制${label}`} onClick={async()=>{try{await navigator.clipboard.writeText(value);notify('完整文件路径已复制。')}catch{notify('复制失败，请选中路径文字复制。')}}}><Copy size={12}/>复制</Button></div><p>{value}</p></div>
}
function Thumbnail({video,onPlay}:{video:ReviewVideo;onPlay:()=>void}) {return <Button className="pw-image-button" aria-label={`播放 ${video.name}`} onClick={onPlay}>{video.thumb?<img data-private-media draggable={false} src={video.thumb} alt="" loading="lazy"/>:<span className="pw-no-thumb"><FileVideo size={34}/><span>点击播放视频</span></span>}<span className="pw-play"><Play size={18} fill="currentColor"/></span></Button>}
function VideoCard({video,queue,queued,selectable=true,selected,busy,lock,onToggle,onPlay,onReturn,onManage,notify}:{video:PersonVideo;queue?:PlanRow;queued:boolean;selectable?:boolean;selected:boolean;busy:boolean;lock?:ScopeLockInfo;onToggle:()=>void;onPlay:()=>void;onReturn:()=>void;onManage?:(action:PersonFileAction)=>void;notify:(message:string)=>void}) {
  const [pathOpen,setPathOpen]=useState(false)
  return <article className="pw-card" data-selected={selected} data-locked={Boolean(lock)||undefined}><div className="pw-thumb"><Thumbnail video={video} onPlay={onPlay}/>{selectable&&<div className="pw-check"><Checkbox aria-label={`选择 ${video.name}`} checked={selected} disabled={busy&&!selected} onCheckedChange={onToggle}/></div>}<span className="pw-duration">{timeText(video.duration)}</span></div><div className="pw-card-body"><h3 title={video.name}>{video.name}</h3><p><span>{video.folder==='.'?'根目录':video.folder}</span><span>{sizeText(video.size)}</span>{lock&&<AnimatedBadge size="sm" status={lockBadgeStatus(lock.status)}>{lock.label}</AnimatedBadge>}</p>
    {queue&&<div className={`pw-queue-status ${queue.status==='ok'?'ready':'issue'}`}><span>{queue.reason}</span>{queue.status!=='ok'&&<Link href="/operations?tab=tasks&view=archive">去归档记录处理<ChevronRight size={12}/></Link>}</div>}
    <div className="pw-card-actions"><Button onClick={()=>setPathOpen(v=>!v)} aria-expanded={pathOpen}><FolderOpen size={13}/>路径</Button>{queued?<Button disabled={busy} onClick={onReturn}><Undo2 size={13}/>撤销归名</Button>:onManage&&<span className="pw-file-actions"><Button disabled={busy} title="重命名" aria-label={`重命名 ${video.name}`} onClick={()=>onManage('rename-file')}><Pencil size={13}/></Button><Button disabled={busy} title="移动" aria-label={`移动 ${video.name}`} onClick={()=>onManage('move-files')}><FolderInput size={13}/></Button><Button disabled={busy} title="删除" aria-label={`删除 ${video.name}`} onClick={()=>onManage('delete-files')}><Trash2 size={13}/></Button></span>}</div>
    {pathOpen&&<><CopyPath value={video.path} label={queued?'原文件路径':'文件路径'} notify={notify}/>{queue?.dst&&<CopyPath value={queue.dst} label="归档目标" notify={notify}/>}</>}
  </div></article>
}
function Recommendation({video,name,isChannel=false,busy,notify,play,add,reject,later}:{video:PersonVideo;name:string;isChannel?:boolean;busy:boolean;notify:(message:string)=>void;play:()=>void;add:()=>void;reject:()=>void;later:()=>void}) {
  const [expanded,setExpanded]=useState(false)
  return <article className="pw-recommendation"><div className="pw-rec-heading"><Button className="pw-mini-thumb" aria-label={`播放推荐 ${video.name}`} onClick={play}>{video.thumb?<img data-private-media draggable={false} src={video.thumb} alt=""/>:<FileVideo size={20}/>}<Play size={15}/></Button><div><h3 title={video.name}>{video.name}</h3><p>{timeText(video.duration)} · {sizeText(video.size)}</p></div></div><CopyPath value={video.path} notify={notify}/>
    {video.conflict&&<div className="pw-evidence conflict"><strong>证据冲突，需要逐项核对</strong><p>不同线索指向不同人物，不能仅凭推荐确认。</p></div>}
    {video.evidence.map((e,index)=><div key={`${e.kind}-${index}`} className="pw-evidence"><div><ShieldCheck size={14}/><strong>{e.title}</strong></div><p>{e.detail}</p>{e.score!==undefined&&<p>相似度 {e.score.toFixed(3)}{e.faces!==undefined?` · 检出 ${e.faces} 张脸`:''}</p>}{expanded&&<div className="pw-proof-detail">{e.timestamp!==undefined&&<span>采样时间 <b>{timeText(e.timestamp)}</b></span>}{e.image&&<PrivateImage className="pw-evidence-image" src={e.image} alt={`水印证据：${e.detail}`} loading="lazy"/>}{e.kind==='face'&&<p>相似度是模型分数，不是身份正确概率。</p>}</div>}</div>)}
    <Button className="pw-proof-toggle" aria-expanded={expanded} onClick={()=>setExpanded(v=>!v)}>{expanded?'收起依据':'展开依据'}<ChevronRight size={12}/></Button><div className="pw-candidate-actions"><Button className="pw-primary" disabled={busy} aria-label={`去人工确认 ${video.name}`} onClick={add}><Check size={13}/>去人工确认</Button><Button disabled={busy} onClick={reject}>{isChannel?'不属此频道':'不是此人'}</Button><Button disabled={busy} onClick={later}>稍后</Button></div>
  </article>
}
