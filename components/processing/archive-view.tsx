'use client'

import { useCallback, useEffect, useMemo, useRef, useState } from 'react'
import Link from 'next/link'
import {
  AlertTriangle,
  Archive,
  CheckCircle2,
  Loader2,
  RefreshCw,
  RotateCcw,
  Undo2,
  X,
} from 'lucide-react'
import { toast } from 'sonner'
import { api } from '@/lib/face-api'
import { canUnarchiveHistoryItem, requestUnarchive } from '@/lib/archive-actions'
import { Button } from '@/components/ui/button'
import { AnimatedBadge } from '@/components/beui/motion/animated-badge'
import { PathText } from '@/components/review/video'
import { WorkspaceSearch, WorkspaceTabs } from '@/components/workbench/controls'
import { WorkspaceButton, WorkspaceSection } from '@/components/workbench/inner'
import {
  WorkbenchHeaderActions,
  useSyncWorkbenchBreadcrumb,
  type WorkbenchBreadcrumbSegment,
} from '@/components/workbench/breadcrumb'
import { useBackgroundOperations } from '@/components/workbench/background-operations'

interface DeadLetterRecord {
  id: string
  action: string
  status: string
  phase: string
  saga_state: string
  creator: string
  target_kind: 'creator' | 'channel' | string
  vids: string[]
  file_count: number
  error: string
  code: string
  retryable: boolean
  needs_reconcile: boolean
  created_at: number | null
  updated_at: number | null
}

interface InFlightRecord {
  id: string
  action: string
  status: string
  phase: string
  saga_state: string
  creator: string
  target_kind: 'creator' | 'channel' | string
  vids: string[]
  file_count: number
  created_at: number | null
  updated_at: number | null
}

interface ArchiveHistoryEntry {
  vid: string
  name?: string
  creator: string
  target_kind?: 'creator' | 'channel'
  dst?: string | null
  original_path?: string | null
  staged_path?: string | null
  operation?: string | null
  operation_id?: string | null
  renamed_keep_both?: boolean
  undone?: boolean
  at?: string
}

interface ArchiveRecordsResponse {
  ok: boolean
  dead_letters: DeadLetterRecord[]
  in_flight: InFlightRecord[]
  history: ArchiveHistoryEntry[]
  legacy_queue_count?: number
  counts: {
    dead_letters: number
    in_flight: number
    history: number
  }
}

type ArchiveFilter = 'all' | 'failed' | 'in_flight' | 'history'

const SAGA_LABELS: Record<string, string> = {
  queued: '排队中',
  planned: '已规划',
  moved: '已搬运',
  ledgered: '已入账',
  done: '已完成',
  cancelled: '已取消',
  rolled_back: '已回退',
  rejected: '未通过',
  failed: '失败',
  recovery_needed: '待核对',
}

function formatEpoch(sec?: number | null): string {
  if (!sec || !Number.isFinite(sec)) return ''
  return new Date(sec * 1000).toLocaleString('zh-CN', {
    month: '2-digit',
    day: '2-digit',
    hour: '2-digit',
    minute: '2-digit',
  })
}

function formatIso(raw?: string): string {
  if (!raw) return ''
  const ms = Date.parse(raw)
  if (!Number.isFinite(ms)) return raw
  return new Date(ms).toLocaleString('zh-CN', {
    month: '2-digit',
    day: '2-digit',
    hour: '2-digit',
    minute: '2-digit',
  })
}

function fileBaseName(path?: string | null, fallback?: string): string {
  if (fallback) return fallback
  if (!path) return '未命名视频'
  const parts = path.replace(/\\/g, '/').split('/')
  return parts[parts.length - 1] || path
}

export default function ProcessingArchiveView({
  onNavigateOverview,
}: {
  onNavigateOverview?: () => void
}) {
  const { subscribe } = useBackgroundOperations()
  const [data, setData] = useState<ArchiveRecordsResponse | null>(null)
  const [loading, setLoading] = useState(true)
  const [error, setError] = useState('')
  const [filter, setFilter] = useState<ArchiveFilter>('all')
  const [query, setQuery] = useState('')
  const [busyId, setBusyId] = useState<string | null>(null)
  const [confirmUndoKey, setConfirmUndoKey] = useState<string | null>(null)
  const seqRef = useRef(0)

  const breadcrumbSegments = useMemo<WorkbenchBreadcrumbSegment[]>(
    () => [
      {
        key: 'operations',
        label: '处理操作台',
        href: '/operations',
        onClick: onNavigateOverview,
      },
      { key: 'archive', label: '归档记录' },
    ],
    [onNavigateOverview],
  )
  useSyncWorkbenchBreadcrumb(breadcrumbSegments)

  const load = useCallback(async (silent = false) => {
    const seq = ++seqRef.current
    if (!silent) setLoading(true)
    setError('')
    try {
      const res = await api<ArchiveRecordsResponse>('/api/processing/archive')
      if (seq === seqRef.current) setData(res)
    } catch (err) {
      if (seq === seqRef.current) {
        setError((err as Error).message || '无法加载归档记录')
      }
    } finally {
      if (seq === seqRef.current) setLoading(false)
    }
  }, [])

  useEffect(() => {
    void load()
    const timer = setInterval(() => void load(true), 15_000)
    return () => {
      clearInterval(timer)
      seqRef.current++
    }
  }, [load])

  useEffect(() => {
    return subscribe((event) => {
      if (
        event.type === 'archive-settled' ||
        event.type === 'auto-merge-settled' ||
        event.type === 'review-mutation-settled' ||
        event.type === 'server-op-settled'
      ) {
        void load(true)
      }
    })
  }, [subscribe, load])

  const normalizedQuery = query.trim().toLowerCase()

  const deadLetters = useMemo(() => {
    const items = data?.dead_letters || []
    if (!normalizedQuery) return items
    return items.filter(
      (item) =>
        item.creator.toLowerCase().includes(normalizedQuery) ||
        item.id.toLowerCase().includes(normalizedQuery) ||
        item.error.toLowerCase().includes(normalizedQuery) ||
        item.vids.some((v) => v.toLowerCase().includes(normalizedQuery)),
    )
  }, [data, normalizedQuery])

  const inFlight = useMemo(() => {
    const items = data?.in_flight || []
    if (!normalizedQuery) return items
    return items.filter(
      (item) =>
        item.creator.toLowerCase().includes(normalizedQuery) ||
        item.id.toLowerCase().includes(normalizedQuery) ||
        item.vids.some((v) => v.toLowerCase().includes(normalizedQuery)),
    )
  }, [data, normalizedQuery])

  const history = useMemo(() => {
    const items = data?.history || []
    if (!normalizedQuery) return items
    return items.filter(
      (item) =>
        (item.name || '').toLowerCase().includes(normalizedQuery) ||
        (item.creator || '').toLowerCase().includes(normalizedQuery) ||
        (item.dst || '').toLowerCase().includes(normalizedQuery) ||
        (item.vid || '').toLowerCase().includes(normalizedQuery) ||
        (item.operation_id || '').toLowerCase().includes(normalizedQuery),
    )
  }, [data, normalizedQuery])

  const handleDeadLetterAction = async (
    item: DeadLetterRecord,
    action: 'retry' | 'reconcile',
  ) => {
    setBusyId(item.id)
    try {
      const res = await api<{ ok?: boolean; accepted?: boolean; moved?: number; status?: string; errors?: string[] }>(
        '/api/processing/archive',
        {
          method: 'POST',
          body: JSON.stringify({
            action,
            op_id: item.id,
          }),
        },
      )
      if (action === 'reconcile') {
        toast.success('已触发核对恢复')
      } else if (res.accepted) {
        toast.success(`已重新提交归档（${item.creator || item.file_count + ' 个'}）`)
      } else if (res.ok === false) {
        toast.error(res.errors?.[0] || '重试未完成')
      } else {
        toast.success(`重试完成（归档 ${res.moved ?? 0} 个）`)
      }
      await load(true)
    } catch (err) {
      toast.error((err as Error).message || '操作失败')
    } finally {
      setBusyId(null)
    }
  }

  const handleCancelQueued = async (item: InFlightRecord) => {
    setBusyId(item.id)
    try {
      const res = await api<{ cancelled?: boolean; message?: string }>(
        '/api/processing/archive',
        {
          method: 'POST',
          body: JSON.stringify({ action: 'cancel', op_id: item.id }),
        },
      )
      if (res.cancelled) {
        toast.success('已取消排队，未搬运文件')
      } else {
        toast.info(res.message || '归档进行中，完成后可撤回')
      }
      await load(true)
    } catch (err) {
      toast.error((err as Error).message || '取消失败')
    } finally {
      setBusyId(null)
    }
  }

  const handleUnarchive = async (entry: ArchiveHistoryEntry) => {
    const key = `${entry.vid}::${entry.operation_id || ''}`
    setBusyId(key)
    try {
      await requestUnarchive({
        vid: entry.vid,
        ...(entry.operation_id ? { op_id: entry.operation_id } : {}),
      })
      setConfirmUndoKey(null)
      toast.success('已撤回归档，文件已移回原目录')
      await load(true)
    } catch (err) {
      toast.error((err as Error).message || '撤回失败')
    } finally {
      setBusyId(null)
    }
  }

  const deadCount = data?.counts.dead_letters ?? 0
  const inFlightCount = data?.counts.in_flight ?? 0
  const historyCount = data?.counts.history ?? 0

  return (
    <div className="ws-ops-archive space-y-4 p-4">
      <WorkbenchHeaderActions>
        <WorkspaceButton
          variant="ghost"
          size="sm"
          onClick={() => void load()}
          disabled={loading}
          aria-label="刷新归档记录"
          title="刷新归档记录"
        >
          <RefreshCw size={14} className={loading ? 'animate-spin' : ''} aria-hidden="true" />
          <span>刷新</span>
        </WorkspaceButton>
      </WorkbenchHeaderActions>

      <div className="flex flex-wrap items-center justify-between gap-3">
        <WorkspaceTabs
          value={filter}
          onChange={(v) => setFilter(v as ArchiveFilter)}
          label="归档记录筛选"
          variant="segment"
          items={[
            { value: 'all', label: `全部` },
            {
              value: 'failed',
              label: `需处理 (${deadCount})`,
              icon: deadCount > 0 ? <AlertTriangle size={13} className="text-destructive" /> : undefined,
            },
            { value: 'in_flight', label: `进行中 (${inFlightCount})` },
            { value: 'history', label: `已完成 (${historyCount})` },
          ]}
        />
        <div className="w-full sm:w-72">
          <WorkspaceSearch
            value={query}
            onChange={setQuery}
            placeholder="搜索人物、文件名或编号"
            label="搜索归档记录"
          />
        </div>
      </div>

      {error && (
        <div role="alert" className="flex flex-wrap items-center justify-between gap-2 rounded-lg border border-destructive/40 bg-destructive/10 px-3 py-2 text-sm text-destructive">
          <span>归档记录加载失败：{error}</span>
          <Button size="sm" variant="outline" onClick={() => void load()}>
            重新加载
          </Button>
        </div>
      )}

      {(data?.legacy_queue_count ?? 0) > 0 && (
        <div className="flex flex-wrap items-center justify-between gap-2 rounded-lg border bg-muted/40 px-3 py-2 text-sm">
          <span>遗留待归档队列中仍有 {data?.legacy_queue_count} 条未处理记录</span>
          <Button asChild size="sm" variant="outline">
            <Link href="/integration?legacy=1">前往遗留待归档</Link>
          </Button>
        </div>
      )}

      {!error && (filter === 'all' || filter === 'failed') && (
        <WorkspaceSection title="需要处理" count={deadLetters.length}>
          {deadLetters.length === 0 ? (
            <div className="flex items-center gap-2 rounded-lg border bg-card/50 px-3 py-2.5 text-sm text-muted-foreground">
              <CheckCircle2 size={15} className="text-emerald-600 dark:text-emerald-400" aria-hidden="true" />
              <span>当前没有需要人工重试或核对的归档失败记录。</span>
            </div>
          ) : (
            <div className="space-y-2">
              {deadLetters.map((item) => (
                <div
                  key={item.id}
                  className="flex flex-wrap items-center justify-between gap-3 rounded-lg border border-destructive/30 bg-destructive/5 px-3 py-2.5 text-sm"
                >
                  <div className="min-w-0 flex-1 space-y-1">
                    <div className="flex flex-wrap items-center gap-2">
                      <span className="font-medium text-foreground">
                        {item.creator || '未指定目标'}
                      </span>
                      {item.target_kind === 'channel' && (
                        <span className="rounded border px-1.5 py-0.5 text-xs text-muted-foreground">
                          频道
                        </span>
                      )}
                      <span className="tabular-nums text-xs text-muted-foreground">
                        {item.file_count} 个视频
                      </span>
                      <AnimatedBadge status="warning">
                        {SAGA_LABELS[item.saga_state] || item.status}
                      </AnimatedBadge>
                      {item.updated_at && (
                        <span className="tabular-nums text-xs text-muted-foreground">
                          {formatEpoch(item.updated_at)}
                        </span>
                      )}
                    </div>
                    <p className="text-xs text-destructive break-all">{item.error}</p>
                    <p className="font-mono text-[11px] text-muted-foreground">{item.id}</p>
                  </div>
                  <div className="flex items-center gap-2">
                    {item.needs_reconcile ? (
                      <Button
                        size="sm"
                        variant="outline"
                        disabled={busyId === item.id}
                        onClick={() => void handleDeadLetterAction(item, 'reconcile')}
                      >
                        {busyId === item.id ? (
                          <Loader2 size={14} className="mr-1 animate-spin" />
                        ) : (
                          <RefreshCw size={14} className="mr-1" />
                        )}
                        核对恢复
                      </Button>
                    ) : item.retryable ? (
                      <Button
                        size="sm"
                        variant="outline"
                        disabled={busyId === item.id}
                        onClick={() => void handleDeadLetterAction(item, 'retry')}
                      >
                        {busyId === item.id ? (
                          <Loader2 size={14} className="mr-1 animate-spin" />
                        ) : (
                          <RotateCcw size={14} className="mr-1" />
                        )}
                        重试
                      </Button>
                    ) : (
                      <Button asChild size="sm" variant="outline">
                        <Link href="/review">回人工确认重审</Link>
                      </Button>
                    )}
                  </div>
                </div>
              ))}
            </div>
          )}
        </WorkspaceSection>
      )}

      {!error && (filter === 'all' || filter === 'in_flight') && inFlight.length > 0 && (
        <WorkspaceSection title={`进行中（${inFlight.length}）`}>
          <div className="space-y-2">
            {inFlight.map((item) => (
              <div
                key={item.id}
                className="flex flex-wrap items-center justify-between gap-3 rounded-lg border bg-card px-3 py-2 text-sm"
              >
                <div className="min-w-0 flex-1 space-y-0.5">
                  <div className="flex flex-wrap items-center gap-2">
                    <span className="font-medium">{item.creator || '归档任务'}</span>
                    {item.target_kind === 'channel' && (
                      <span className="rounded border px-1.5 py-0.5 text-xs text-muted-foreground">
                        频道
                      </span>
                    )}
                    <span className="tabular-nums text-xs text-muted-foreground">
                      {item.file_count} 个视频
                    </span>
                    <AnimatedBadge status={item.status === 'queued' ? 'neutral' : 'loading'}>
                      {SAGA_LABELS[item.saga_state] || SAGA_LABELS[item.status] || item.status}
                    </AnimatedBadge>
                  </div>
                  <p className="font-mono text-[11px] text-muted-foreground">{item.id}</p>
                </div>
                {item.status === 'queued' ? (
                  <Button
                    size="sm"
                    variant="ghost"
                    disabled={busyId === item.id}
                    onClick={() => void handleCancelQueued(item)}
                  >
                    <X size={14} className="mr-1" />
                    取消排队
                  </Button>
                ) : (
                  <span className="text-xs text-muted-foreground">归档进行中，完成后可撤回</span>
                )}
              </div>
            ))}
          </div>
        </WorkspaceSection>
      )}

      {!error && (filter === 'all' || filter === 'history') && (
        <WorkspaceSection title={`归档记录（${history.length}）`}>
          {history.length === 0 ? (
            <div className="flex items-center gap-2 rounded-lg border bg-card/50 px-3 py-4 text-sm text-muted-foreground">
              <Archive size={15} aria-hidden="true" />
              <span>暂无归档记录。</span>
            </div>
          ) : (
            <div className="divide-y rounded-lg border bg-card">
              {history.map((entry, idx) => {
                const undoKey = `${entry.vid}::${entry.operation_id || ''}`
                const canUndo = canUnarchiveHistoryItem(entry)
                const confirming = confirmUndoKey === undoKey
                const isChannel = entry.target_kind === 'channel'
                return (
                  <div
                    key={`${undoKey}::${idx}`}
                    className="flex flex-wrap items-center justify-between gap-3 px-3 py-2.5 text-sm"
                  >
                    <div className="min-w-0 flex-1 space-y-1">
                      <div className="flex flex-wrap items-center gap-2">
                        <span className="font-medium text-foreground">
                          {fileBaseName(entry.dst || entry.original_path, entry.name)}
                        </span>
                        <span className="text-xs text-muted-foreground">→</span>
                        {isChannel ? (
                          <span className="font-medium text-foreground">
                            {entry.creator}（频道）
                          </span>
                        ) : (
                          <Link
                            href={`/persons/${encodeURIComponent(entry.creator)}`}
                            className="font-medium text-foreground underline-offset-4 hover:underline"
                          >
                            {entry.creator}
                          </Link>
                        )}
                        {entry.renamed_keep_both && (
                          <span className="rounded border px-1.5 py-0.5 text-[11px] text-muted-foreground">
                            保留两份
                          </span>
                        )}
                        {entry.operation === 'stage-duplicate' && (
                          <span className="rounded border px-1.5 py-0.5 text-[11px] text-muted-foreground">
                            重复移入回收站
                          </span>
                        )}
                        {entry.undone && (
                          <span className="rounded border px-1.5 py-0.5 text-[11px] text-muted-foreground">
                            已撤回
                          </span>
                        )}
                        {entry.at && (
                          <span className="tabular-nums text-xs text-muted-foreground">
                            {formatIso(entry.at)}
                          </span>
                        )}
                      </div>
                      {(entry.dst || entry.staged_path) && (
                        <div className="text-xs text-muted-foreground">
                          <PathText value={entry.staged_path || entry.dst || ''} />
                        </div>
                      )}
                    </div>
                    {canUndo && (
                      <div className="flex items-center gap-1.5">
                        {confirming ? (
                          <>
                            <Button
                              size="sm"
                              variant="destructive"
                              disabled={busyId === undoKey}
                              onClick={() => void handleUnarchive(entry)}
                            >
                              {busyId === undoKey ? (
                                <Loader2 size={14} className="mr-1 animate-spin" />
                              ) : (
                                <Undo2 size={14} className="mr-1" />
                              )}
                              确认撤回
                            </Button>
                            <Button
                              size="sm"
                              variant="ghost"
                              disabled={busyId === undoKey}
                              onClick={() => setConfirmUndoKey(null)}
                            >
                              取消
                            </Button>
                          </>
                        ) : (
                          <Button
                            size="sm"
                            variant="outline"
                            disabled={busyId === undoKey}
                            onClick={() => setConfirmUndoKey(undoKey)}
                          >
                            <Undo2 size={14} className="mr-1" />
                            撤回
                          </Button>
                        )}
                      </div>
                    )}
                  </div>
                )
              })}
            </div>
          )}
        </WorkspaceSection>
      )}
    </div>
  )
}
