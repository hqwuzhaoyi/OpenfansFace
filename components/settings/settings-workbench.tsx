'use client'

import { useEffect, useMemo, useState } from 'react'
import { useQuery, useQueryClient } from '@tanstack/react-query'
import { Folder, Plus, RefreshCw, Save, X } from 'lucide-react'
import { CardContent } from '@/components/beui/motion/card'
import { Checkbox } from '@/components/beui/motion/checkbox'
import {
  WorkspaceButton as Button,
  WorkspaceCard as Card,
  WorkspaceField,
  WorkspaceInput,
  WorkspaceMessage,
  WorkspaceSelect,
} from '@/components/workbench/inner'
import { WorkbenchHeaderActions, useSyncWorkbenchBreadcrumb, type WorkbenchBreadcrumbSegment } from '@/components/workbench/breadcrumb'
import { InlineBeuiLoader } from '@/components/workbench/loading-skeletons'
import { workspaceToast as toast } from '@/components/workbench/feedback'
import { api } from '@/lib/face-api'
import type { ProcessingSettingsData } from '@/lib/processing-dashboard'
import './settings.css'

function normalizeInputDir(raw: string, mediaRoot?: string): string {
  let s = raw.trim().replace(/\\/g, '/').replace(/\/+$/, '')
  const root = (mediaRoot || '').trim().replace(/\\/g, '/').replace(/\/+$/, '')
  if (root && s.startsWith(root + '/')) {
    s = s.slice(root.length + 1)
  }
  return s.replace(/^\/+/, '')
}

function sameList(a: string[], b: string[]): boolean {
  return a.length === b.length && a.every((v, i) => v === b[i])
}

export default function SettingsWorkbench() {
  const queryClient = useQueryClient()
  const [draftDirs, setDraftDirs] = useState<string[]>([])
  const [dirsDirty, setDirsDirty] = useState(false)
  const [customInput, setCustomInput] = useState('')
  const [draftConcurrency, setDraftConcurrency] = useState<number>(1)
  const [concDirty, setConcDirty] = useState(false)
  const [savingDirs, setSavingDirs] = useState(false)
  const [savingConc, setSavingConc] = useState(false)
  const [dirError, setDirError] = useState('')
  const [concError, setConcError] = useState('')

  const settingsQuery = useQuery({
    queryKey: ['processing', 'settings'],
    queryFn: ({ signal }) =>
      api<ProcessingSettingsData>('/api/processing/settings', {
        signal: AbortSignal.any([signal, AbortSignal.timeout(10000)]),
        cache: 'no-store',
      }),
    refetchOnWindowFocus: false,
    retry: false,
  })

  const data = settingsQuery.data
  const savedDirs = useMemo(() => data?.scan_dirs ?? ['pikpak'], [data?.scan_dirs])
  const availableDirs = useMemo(() => data?.available_dirs ?? [], [data?.available_dirs])
  const availableSet = useMemo(() => new Set(availableDirs.map((d) => d.path)), [availableDirs])

  useEffect(() => {
    if (!data) return
    if (!dirsDirty) setDraftDirs(data.scan_dirs ?? ['pikpak'])
    if (!concDirty) setDraftConcurrency(Math.min(data.requested || 1, data.maximum || 1))
  }, [data, dirsDirty, concDirty])

  const breadcrumbItems: WorkbenchBreadcrumbSegment[] = [
    { key: 'home', label: '首页', href: '/', icon: 'home' },
    { key: 'settings', label: '设置' },
  ]
  useSyncWorkbenchBreadcrumb(breadcrumbItems)

  const toggleDir = (path: string, next: boolean) => {
    setDirError('')
    setDirsDirty(true)
    setDraftDirs((prev) => {
      if (next) return prev.includes(path) ? prev : [...prev, path]
      return prev.filter((item) => item !== path)
    })
  }

  const addCustomDir = () => {
    const clean = normalizeInputDir(customInput, data?.media_root)
    if (!clean) return
    setDirError('')
    if (data?.reserved_dirs?.some((r) => clean === r || clean.startsWith(r + '/'))) {
      setDirError('系统保留目录不能作为扫描目录')
      return
    }
    setDirsDirty(true)
    setDraftDirs((prev) => (prev.includes(clean) ? prev : [...prev, clean]))
    setCustomInput('')
  }

  const saveDirs = async () => {
    if (!draftDirs.length) {
      setDirError('请至少保留 1 个扫描目录')
      return
    }
    setSavingDirs(true)
    setDirError('')
    try {
      const updated = await api<ProcessingSettingsData>('/api/processing/settings', {
        method: 'PUT',
        body: JSON.stringify({ scan_dirs: draftDirs }),
      })
      setDraftDirs(updated.scan_dirs ?? draftDirs)
      setDirsDirty(false)
      await queryClient.invalidateQueries({ queryKey: ['processing'] })
      const excluded = updated.excluded_count ?? 0
      toast.success(excluded > 0 ? `已保存扫描目录，移出 ${excluded} 个范围外任务` : '已保存扫描目录')
    } catch (e: any) {
      setDirError(e.message)
      toast.error(e.message)
    } finally {
      setSavingDirs(false)
    }
  }

  const saveConcurrency = async () => {
    setSavingConc(true)
    setConcError('')
    try {
      const updated = await api<ProcessingSettingsData>('/api/processing/settings', {
        method: 'PUT',
        body: JSON.stringify({ concurrency: draftConcurrency }),
      })
      setDraftConcurrency(updated.requested)
      setConcDirty(false)
      await queryClient.invalidateQueries({ queryKey: ['processing'] })
      toast.success(`并发上限已设为 ${updated.requested} 路`)
    } catch (e: any) {
      setConcError(e.message)
      toast.error(e.message)
    } finally {
      setSavingConc(false)
    }
  }

  const customDirs = draftDirs.filter((path) => !availableSet.has(path))
  const dirsChanged = !sameList(draftDirs, savedDirs)
  const concChanged = data ? draftConcurrency !== data.requested : false

  return (
    <main className="st-page" aria-label="系统设置">
      <WorkbenchHeaderActions
        mobileInline={
          <Button
            variant="ghost"
            size="icon"
            aria-label="刷新设置"
            title="刷新"
            disabled={settingsQuery.isFetching}
            onClick={() => void settingsQuery.refetch()}
          >
            <RefreshCw size={15} className={settingsQuery.isFetching ? 'animate-spin' : ''} />
          </Button>
        }
      >
        <Button
          variant="ghost"
          size="sm"
          aria-label="刷新设置"
          title="刷新"
          disabled={settingsQuery.isFetching}
          onClick={() => void settingsQuery.refetch()}
        >
          <RefreshCw size={14} className={settingsQuery.isFetching ? 'animate-spin' : ''} />
          <span>刷新</span>
        </Button>
      </WorkbenchHeaderActions>

      <div className="st-content">
        {settingsQuery.error && (
          <WorkspaceMessage error>{settingsQuery.error.message}</WorkspaceMessage>
        )}

        {!data && !settingsQuery.error ? (
          <InlineBeuiLoader size={14} label="正在读取设置" showLabel />
        ) : null}

        {data && (
          <>
            <Card size="compact">
              <CardContent className="st-card-content">
                <div className="st-card-head">
                  <h2>扫描目录</h2>
                  {data.media_root && <code className="st-root-tag">{data.media_root}</code>}
                </div>

                <div className="st-dir-list" role="group" aria-label="可选媒体目录">
                  {availableDirs.map((dir) => {
                    const checked = draftDirs.includes(dir.path)
                    return (
                      <div key={dir.path} className="st-dir-row" data-checked={checked}>
                        <Checkbox
                          checked={checked}
                          motionPreset="subtle"
                          label={dir.path}
                          aria-label={`扫描目录 ${dir.path}`}
                          className="st-dir-check"
                          onCheckedChange={(next) => toggleDir(dir.path, next)}
                        />
                        <span className="st-dir-meta">
                          <Folder size={13} aria-hidden="true" />
                        </span>
                      </div>
                    )
                  })}

                  {customDirs.map((path) => (
                    <div key={path} className="st-dir-row" data-checked="true">
                      <span className="st-dir-path flex-1 min-w-0">{path}</span>
                      <Button
                        variant="ghost"
                        size="icon"
                        aria-label={`移除目录 ${path}`}
                        title={`移除 ${path}`}
                        onClick={() => toggleDir(path, false)}
                      >
                        <X size={14} />
                      </Button>
                    </div>
                  ))}

                  {!availableDirs.length && !customDirs.length && (
                    <WorkspaceMessage>媒体根目录下暂无可选子目录</WorkspaceMessage>
                  )}
                </div>

                <div className="st-add-row">
                  <WorkspaceInput
                    value={customInput}
                    placeholder="添加子目录，例如 pikpak/My Telegram"
                    aria-label="添加自定义扫描目录"
                    onChange={(e) => setCustomInput(e.target.value)}
                    onKeyDown={(e) => {
                      if (e.key === 'Enter') {
                        e.preventDefault()
                        addCustomDir()
                      }
                    }}
                  />
                  <Button
                    variant="outline"
                    size="sm"
                    disabled={!customInput.trim()}
                    onClick={addCustomDir}
                  >
                    <Plus size={14} />
                    <span>添加</span>
                  </Button>
                </div>

                {data.reserved_dirs && data.reserved_dirs.length > 0 && (
                  <p className="st-reserved">
                    系统排除：{data.reserved_dirs.join('、')}
                  </p>
                )}

                {dirError && <WorkspaceMessage error>{dirError}</WorkspaceMessage>}

                <div className="st-card-footer">
                  <span className="ws-muted tabular-nums">已选 {draftDirs.length} 个目录</span>
                  <Button
                    variant="primary"
                    size="sm"
                    disabled={savingDirs || !dirsChanged || draftDirs.length === 0}
                    onClick={saveDirs}
                  >
                    <Save size={14} />
                    <span>{savingDirs ? '保存中…' : '保存目录'}</span>
                  </Button>
                </div>
              </CardContent>
            </Card>

            <Card size="compact">
              <CardContent className="st-card-content">
                <div className="st-card-head">
                  <h2>分析并发</h2>
                  <span className="st-status-pill" data-offline={!data.online}>
                    <i />
                    <span>{data.online ? '在线' : '未连接'}</span>
                  </span>
                </div>

                <div className="st-concurrency-row">
                  <WorkspaceField label="同时执行上限">
                    <WorkspaceSelect
                      label="同时执行上限"
                      value={String(draftConcurrency)}
                      onChange={(value) => {
                        setConcError('')
                        setConcDirty(true)
                        setDraftConcurrency(Number(value))
                      }}
                      disabled={!data.supported || !data.online || savingConc}
                      options={Array.from({ length: data.maximum || 1 }, (_, i) => ({
                        value: String(i + 1),
                        label: `${i + 1} 路`,
                      }))}
                    />
                  </WorkspaceField>
                  <Button
                    variant="outline"
                    size="sm"
                    disabled={!data.supported || !data.online || savingConc || !concChanged}
                    onClick={saveConcurrency}
                  >
                    <Save size={14} />
                    <span>{savingConc ? '保存中…' : '保存并发'}</span>
                  </Button>
                </div>

                {concError && <WorkspaceMessage error>{concError}</WorkspaceMessage>}
              </CardContent>
            </Card>
          </>
        )}
      </div>
    </main>
  )
}
