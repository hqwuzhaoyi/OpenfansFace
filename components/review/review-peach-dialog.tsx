'use client'

import { useEffect, useLayoutEffect, useMemo, useRef, useState } from 'react'
import { AlertTriangle, Film, FolderInput } from 'lucide-react'
import {
  Alert,
  AlertContent,
  AlertDescription,
  AlertIcon,
} from '@/components/beui/motion/alert'
import { AnimatedBadge } from '@/components/beui/motion/animated-badge'
import { DigitSwap } from '@/components/beui/motion/digit-swap'
import { ResponsiveDialogContent } from '@/components/review/responsive-dialog'
import {
  WorkspaceButton as Button,
  WorkspaceField,
  WorkspaceInput,
  WorkspacePath,
  WorkspaceSelect,
} from '@/components/workbench/inner'
import {
  Dialog,
  DialogDescription,
  DialogHeader,
  DialogTitle,
} from '@/components/ui/dialog'
import { api } from '@/lib/face-api'
import type { JavSignal, ProcessingTask } from '@/lib/processing-model'

export type JavSuffix = '' | '-C' | '-U' | '-UC'

export interface PeachHandoffItemDraft {
  code: string
  suffix: JavSuffix
}

export interface PeachLookupAsset {
  id: number
  code?: string | null
  location?: string | null
  path?: string | null
  size?: number | null
  studio?: string | null
  catalog_title?: string | null
  performers?: string[]
}

export interface PeachLookupResponse {
  ok: boolean
  default_folder: string
  folders: string[]
  codes: Record<
    string,
    {
      exists: boolean
      assets: PeachLookupAsset[]
      performers: string[]
    }
  >
  matched_performers?: Record<string, string[]>
}

export interface ReviewPeachDialogProps {
  open: boolean
  onOpenChange: (open: boolean) => void
  mode: 'single' | 'batch'
  targets: ProcessingTask[]
  groupLabel?: string
  isAutoSelected?: boolean
  otherSelectedCount?: number
  onConfirm: (payload: {
    targets: ProcessingTask[]
    targetFolder: string
    items: Record<string, PeachHandoffItemDraft>
  }) => void
  returnFocus?: React.RefObject<HTMLElement | null>
}

const SUFFIX_OPTIONS: { value: JavSuffix; label: string }[] = [
  { value: '', label: '原样' },
  { value: '-C', label: '-C 中字' },
  { value: '-U', label: '-U 无码' },
  { value: '-UC', label: '-UC 无码中字' },
]

function formatBytes(value: number): string {
  if (!Number.isFinite(value) || value <= 0) return '0 B'
  if (value < 1024) return `${value} B`
  if (value < 2 ** 20) return `${(value / 1024).toFixed(1)} KB`
  if (value < 2 ** 30) return `${(value / 2 ** 20).toFixed(1)} MB`
  return `${(value / 2 ** 30).toFixed(2)} GB`
}

function getJavSignal(task: ProcessingTask): JavSignal | null {
  if (task.data?.jav?.detected) return task.data.jav
  if (task.data?.watermark?.jav?.detected) return task.data.watermark.jav
  return null
}

function defaultDraft(task: ProcessingTask): PeachHandoffItemDraft {
  const sig = getJavSignal(task)
  const code = (sig?.code || '').trim().toUpperCase()
  const hint = (sig?.subtitle_hint || '').toUpperCase()
  const suffix: JavSuffix =
    hint === 'UC' ? '-UC' : hint === 'U' ? '-U' : hint === 'C' ? '-C' : ''
  return { code, suffix }
}

function fileExtension(name: string): string {
  const dot = name.lastIndexOf('.')
  return dot > 0 ? name.slice(dot) : ''
}

export function ReviewPeachDialog({
  open,
  onOpenChange,
  mode,
  targets,
  groupLabel,
  isAutoSelected = false,
  otherSelectedCount = 0,
  onConfirm,
  returnFocus,
}: ReviewPeachDialogProps) {
  const [instantEntry, setInstantEntry] = useState(false)
  const prevOpenRef = useRef(false)
  const fallbackTrigger = useRef<HTMLElement | null>(null)

  const [targetFolder, setTargetFolder] = useState('Telegram-未整理')
  const [customFolder, setCustomFolder] = useState('')
  const [drafts, setDrafts] = useState<Record<string, PeachHandoffItemDraft>>({})
  const [lookup, setLookup] = useState<PeachLookupResponse | null>(null)
  const [lookupBusy, setLookupBusy] = useState(false)
  const [lookupError, setLookupError] = useState('')
  const lookupSeqRef = useRef(0)

  // Lock entry motion once when opening so modality switches never replay animation.
  useLayoutEffect(() => {
    const wasOpen = prevOpenRef.current
    prevOpenRef.current = open
    if (!wasOpen && open && typeof document !== 'undefined') {
      const active = document.activeElement
      if (active instanceof HTMLElement && !active.closest('[role="dialog"]')) {
        fallbackTrigger.current = active
      }
      const keyboard =
        document.documentElement.dataset.input === 'keyboard' ||
        Boolean(active?.matches(':focus-visible'))
      const reduced = window.matchMedia('(prefers-reduced-motion: reduce)').matches
      setInstantEntry(keyboard || reduced)
    }
  }, [open])

  const targetSig = useMemo(() => targets.map(t => t.vid).join('|'), [targets])

  useEffect(() => {
    if (!open) return
    const initial: Record<string, PeachHandoffItemDraft> = {}
    for (const t of targets) {
      initial[t.vid] = defaultDraft(t)
    }
    setDrafts(initial)
    setTargetFolder('Telegram-未整理')
    setCustomFolder('')
    setLookupError('')
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [open, targetSig])

  const queryCodes = useMemo(() => {
    const set = new Set<string>()
    for (const t of targets) {
      const code = (drafts[t.vid]?.code ?? defaultDraft(t).code).trim().toUpperCase()
      if (code.length >= 2) set.add(code)
    }
    return [...set].sort()
  }, [targets, drafts])

  const queryKey = queryCodes.join(',')

  useEffect(() => {
    if (!open) return
    const seq = ++lookupSeqRef.current
    const timer = setTimeout(async () => {
      setLookupBusy(true)
      try {
        const res = await api<PeachLookupResponse>('/api/review/peach-lookup', {
          method: 'POST',
          body: JSON.stringify({ codes: queryCodes }),
        })
        if (lookupSeqRef.current === seq) {
          setLookup(res)
          setLookupError('')
        }
      } catch (e: any) {
        if (lookupSeqRef.current === seq) {
          setLookupError(e?.message || 'Peach 账本查询失败')
        }
      } finally {
        if (lookupSeqRef.current === seq) {
          setLookupBusy(false)
        }
      }
    }, lookup ? 220 : 0)
    return () => clearTimeout(timer)
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [open, queryKey])

  const folderOptions = useMemo(() => {
    const seen = new Set<string>()
    const opts: { value: string; label: string }[] = []
    const pushOpt = (value: string, label: string) => {
      if (!value || seen.has(value)) return
      seen.add(value)
      opts.push({ value, label })
    }
    pushOpt('Telegram-未整理', 'Telegram-未整理（默认入库区）')
    for (const performer of Object.keys(lookup?.matched_performers || {})) {
      pushOpt(performer, `${performer}（Peach 匹配演员）`)
    }
    for (const folder of lookup?.folders || []) {
      pushOpt(folder, folder)
    }
    pushOpt('__custom__', '自定义目录…')
    return opts
  }, [lookup])

  const effectiveFolder = targetFolder === '__custom__' ? customFolder.trim() : targetFolder
  const folderInvalid =
    !effectiveFolder ||
    effectiveFolder.startsWith('/') ||
    effectiveFolder.endsWith('/') ||
    effectiveFolder.includes('..') ||
    effectiveFolder.includes('\\')

  const duplicateCount = useMemo(() => {
    let count = 0
    for (const t of targets) {
      const code = (drafts[t.vid]?.code ?? '').trim().toUpperCase()
      if (code && lookup?.codes?.[code]?.exists) count += 1
    }
    return count
  }, [targets, drafts, lookup])

  const displayCount = targets.length
  const totalBytes = targets.reduce((sum, t) => sum + (Number(t.size) || 0), 0)

  return (
    <Dialog open={open} onOpenChange={onOpenChange}>
      <ResponsiveDialogContent
        open={open}
        inert={!open}
        style={{
          animationName: open ? 'review-dialog-in' : 'review-dialog-out',
          animationDuration: instantEntry ? '0ms' : '180ms',
        }}
        overlayProps={{
          style: {
            animationName: open ? 'review-overlay-in' : 'review-dialog-out',
            animationDuration: instantEntry ? '0ms' : '140ms',
          },
        }}
        onCloseAutoFocus={event => {
          event.preventDefault()
          const target = returnFocus?.current?.isConnected
            ? returnFocus.current
            : fallbackTrigger.current?.isConnected
              ? fallbackTrigger.current
              : null
          if (target && !target.matches(':disabled') && !target.closest('[inert]')) {
            target.focus({ preventScroll: true })
          }
        }}
        className="w-full max-w-[min(640px,95vw)] flex! flex-col! gap-0! p-0! overflow-hidden! max-h-[88dvh]"
      >
        <DialogHeader className="shrink-0 border-b px-4 py-3 pr-12 text-left">
          <DialogTitle className="flex items-center gap-2 text-sm font-semibold">
            <FolderInput size={15} className="shrink-0" aria-hidden="true" />
            {mode === 'single' ? (
              <span>交给 Peach · 1 个视频</span>
            ) : (
              <span>
                批量交给 Peach · <DigitSwap value={displayCount} /> 个视频
              </span>
            )}
          </DialogTitle>
          <DialogDescription className="text-xs text-muted-foreground">
            {groupLabel ? `${groupLabel} · ` : ''}
            移入 /media/jav/{effectiveFolder || '…'} 并从 8919 待确认移除，同名自动保留两份。
          </DialogDescription>
        </DialogHeader>

        <div
          className="min-h-0 flex-1 overflow-auto overscroll-contain p-4 grid gap-3"
          data-sheet-scroll
        >
          {mode === 'batch' && isAutoSelected && targets.length > 1 && (
            <Alert variant="warning" className="rounded-lg p-3 text-xs">
              <AlertIcon className="mt-0.5 size-4" />
              <AlertContent className="space-y-0.5">
                <AlertDescription className="leading-relaxed">
                  当前包含推荐组默认全选的 {targets.length} 个视频，请核对下方番号与目录后再确认。
                </AlertDescription>
              </AlertContent>
            </Alert>
          )}

          {mode === 'single' && otherSelectedCount > 0 && (
            <p className="text-xs text-muted-foreground">
              仅移交当前查看的这 1 个视频，不影响列表中已勾选的其他项。
            </p>
          )}

          {duplicateCount > 0 && (
            <Alert variant="warning" className="rounded-lg p-3 text-xs">
              <AlertIcon className="mt-0.5 size-4">
                <AlertTriangle className="size-4" />
              </AlertIcon>
              <AlertContent className="space-y-0.5">
                <AlertDescription className="leading-relaxed">
                  Peach 库内已有 {duplicateCount} 个同番号影片，请核对大小与版本后决定留存或改用删除。
                </AlertDescription>
              </AlertContent>
            </Alert>
          )}

          <div className="grid gap-2 sm:grid-cols-[minmax(0,1fr)_auto] sm:items-end">
            <WorkspaceField label="Peach 目标目录">
              <WorkspaceSelect
                label="选择 Peach 目标目录"
                value={targetFolder}
                onChange={setTargetFolder}
                options={folderOptions}
              />
            </WorkspaceField>
            <span className="text-xs font-medium tabular-nums text-muted-foreground pb-1">
              {displayCount} 个视频 · {formatBytes(totalBytes)}
              {lookupBusy ? ' · 查询中' : ''}
            </span>
          </div>

          {targetFolder === '__custom__' && (
            <WorkspaceField label="自定义子目录（位于 /media/jav/ 下）">
              <WorkspaceInput
                aria-label="自定义 Peach 目录"
                placeholder="例如：森日向子"
                value={customFolder}
                onChange={e => setCustomFolder(e.target.value)}
              />
            </WorkspaceField>
          )}

          {lookupError && (
            <p role="alert" className="text-xs text-[var(--wb-danger)]">
              {lookupError}
            </p>
          )}

          <div
            className="max-h-[300px] overflow-auto overscroll-contain rounded-lg border divide-y"
            aria-label="本次移交 Peach 文件清单"
          >
            {targets.map(target => {
              const fileName = target.name || target.path.split('/').pop() || target.path
              const draft = drafts[target.vid] ?? defaultDraft(target)
              const cleanCode = draft.code.trim().toUpperCase()
              const ext = fileExtension(fileName)
              const previewName = cleanCode ? `${cleanCode}${draft.suffix}${ext}` : fileName
              const hit = cleanCode ? lookup?.codes?.[cleanCode] : undefined
              const sig = getJavSignal(target)
              return (
                <div key={target.vid} className="p-2.5 grid gap-2 min-w-0">
                  <div className="flex items-baseline justify-between gap-2 min-w-0">
                    <strong
                      className="text-xs font-medium min-w-0 flex-1 [overflow-wrap:anywhere]"
                      title={fileName}
                    >
                      {fileName}
                    </strong>
                    <span className="text-[11px] text-muted-foreground tabular-nums shrink-0">
                      {formatBytes(Number(target.size) || 0)}
                    </span>
                  </div>

                  <div className="grid gap-2 sm:grid-cols-[minmax(0,1fr)_136px] items-center">
                    <WorkspaceInput
                      aria-label={`${fileName} 番号`}
                      placeholder="番号（留空保留原文件名）"
                      value={draft.code}
                      onChange={e => {
                        const nextCode = e.target.value.toUpperCase()
                        setDrafts(prev => ({
                          ...prev,
                          [target.vid]: { ...(prev[target.vid] ?? draft), code: nextCode },
                        }))
                      }}
                    />
                    <WorkspaceSelect
                      label={`${fileName} 版本后缀`}
                      value={draft.suffix}
                      disabled={!cleanCode}
                      onChange={val => {
                        const nextSuffix = (val || '') as JavSuffix
                        setDrafts(prev => ({
                          ...prev,
                          [target.vid]: { ...(prev[target.vid] ?? draft), suffix: nextSuffix },
                        }))
                      }}
                      options={SUFFIX_OPTIONS}
                    />
                  </div>

                  <div className="flex flex-wrap items-center gap-1.5 text-[11px]">
                    <AnimatedBadge size="sm" status="neutral" showIcon={false}>
                      <Film size={11} aria-hidden="true" />
                      <span className="tabular-nums">
                        {effectiveFolder ? `${effectiveFolder}/${previewName}` : previewName}
                      </span>
                    </AnimatedBadge>
                    {sig?.markers?.slice(0, 2).map(m => (
                      <AnimatedBadge key={m} size="sm" status="info" showIcon={false}>
                        {m}
                      </AnimatedBadge>
                    ))}
                    {hit?.exists && (
                      <AnimatedBadge size="sm" status="warning" showIcon={false}>
                        {`Peach 已有${hit.performers?.length ? ` · ${hit.performers[0]}` : ''}${
                          hit.assets?.[0]?.size ? ` · ${formatBytes(Number(hit.assets[0].size))}` : ''
                        }`}
                      </AnimatedBadge>
                    )}
                  </div>

                  <WorkspacePath value={target.path} compact label="原路径" />
                </div>
              )
            })}
          </div>
        </div>

        <div className="shrink-0 flex items-center justify-end gap-2 border-t bg-background px-4 py-3 pb-[max(12px,env(safe-area-inset-bottom))]">
          <Button variant="outline" size="sm" onClick={() => onOpenChange(false)}>
            取消
          </Button>
          <Button
            size="sm"
            disabled={!targets.length || folderInvalid}
            onClick={() => {
              if (!targets.length || folderInvalid) return
              const items: Record<string, PeachHandoffItemDraft> = {}
              for (const t of targets) {
                const draft = drafts[t.vid] ?? defaultDraft(t)
                items[t.vid] = {
                  code: draft.code.trim().toUpperCase(),
                  suffix: draft.code.trim() ? draft.suffix : '',
                }
              }
              onConfirm({ targets, targetFolder: effectiveFolder, items })
            }}
          >
            <FolderInput size={14} aria-hidden="true" />
            <span>确认交给 Peach</span>
            {targets.length > 1 && (
              <span className="ws-btn-badge">
                · <DigitSwap value={targets.length} />
              </span>
            )}
          </Button>
        </div>
      </ResponsiveDialogContent>
    </Dialog>
  )
}
