'use client'

import { useLayoutEffect, useRef, useState } from 'react'
import { Trash2 } from 'lucide-react'
import {
  Alert,
  AlertContent,
  AlertDescription,
  AlertIcon,
} from '@/components/beui/motion/alert'
import { DigitSwap } from '@/components/beui/motion/digit-swap'
import { ResponsiveDialogContent } from '@/components/review/responsive-dialog'
import {
  WorkspaceButton as Button,
  WorkspacePath,
} from '@/components/workbench/inner'
import {
  Dialog,
  DialogDescription,
  DialogHeader,
  DialogTitle,
} from '@/components/ui/dialog'
import type { ProcessingTask } from '@/lib/processing-model'

export interface ReviewDeleteDialogProps {
  open: boolean
  onOpenChange: (open: boolean) => void
  mode: 'single' | 'batch'
  targets: ProcessingTask[]
  groupLabel?: string
  isAutoSelected?: boolean
  otherSelectedCount?: number
  onConfirm: (targets: ProcessingTask[]) => void
  returnFocus?: React.RefObject<HTMLElement | null>
}

function formatBytes(value: number): string {
  if (value < 1024) return `${value} B`
  if (value < 2 ** 20) return `${(value / 1024).toFixed(1)} KB`
  if (value < 2 ** 30) return `${(value / 2 ** 20).toFixed(1)} MB`
  return `${(value / 2 ** 30).toFixed(2)} GB`
}

export function ReviewDeleteDialog({
  open,
  onOpenChange,
  mode,
  targets,
  groupLabel,
  isAutoSelected = false,
  otherSelectedCount = 0,
  onConfirm,
  returnFocus,
}: ReviewDeleteDialogProps) {
  const [instantEntry, setInstantEntry] = useState(false)
  const prevOpenRef = useRef(false)
  const fallbackTrigger = useRef<HTMLElement | null>(null)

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
      const reduced = window.matchMedia(
        '(prefers-reduced-motion: reduce)',
      ).matches
      setInstantEntry(keyboard || reduced)
    }
  }, [open])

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
        className="w-full max-w-[min(560px,94vw)] flex! flex-col! gap-0! p-0! overflow-hidden! max-h-[88dvh]"
      >
        <DialogHeader className="shrink-0 border-b px-4 py-3 pr-12 text-left">
          <DialogTitle className="flex items-center gap-2 text-sm font-semibold">
            <Trash2 size={15} className="text-[var(--wb-danger)] shrink-0" aria-hidden="true" />
            {mode === 'single' ? (
              <span>移入回收站 · 1 个视频</span>
            ) : (
              <span>
                批量移入回收站 · <DigitSwap value={displayCount} /> 个视频
              </span>
            )}
          </DialogTitle>
          <DialogDescription className="text-xs text-muted-foreground">
            {groupLabel ? `${groupLabel} · ` : ''}
            文件将移入全局回收站并从待确认移除，可在「回收站」恢复原路径或永久删除。
          </DialogDescription>
        </DialogHeader>

        <div className="min-h-0 flex-1 overflow-auto overscroll-contain p-4 grid gap-3" data-sheet-scroll>
          {mode === 'batch' && isAutoSelected && targets.length > 1 && (
            <Alert variant="warning" className="rounded-lg p-3 text-xs">
              <AlertIcon className="mt-0.5 size-4" />
              <AlertContent className="space-y-0.5">
                <AlertDescription className="leading-relaxed">
                  当前包含推荐组默认全选的 {targets.length} 个视频，请核对下方清单后再确认。
                </AlertDescription>
              </AlertContent>
            </Alert>
          )}

          {mode === 'single' && otherSelectedCount > 0 && (
            <p className="text-xs text-muted-foreground">
              仅移入当前查看的这 1 个视频，不影响列表中已勾选的其他项。
            </p>
          )}

          <div className="flex flex-wrap items-center justify-between gap-2 text-xs">
            <span className="font-medium tabular-nums">
              {displayCount} 个视频 · {formatBytes(totalBytes)}
            </span>
          </div>

          <div
            className="max-h-[260px] overflow-auto overscroll-contain rounded-lg border divide-y"
            aria-label="本次移入回收站文件清单"
          >
            {targets.map(target => {
              const fileName = target.name || target.path.split('/').pop() || target.path
              return (
                <div key={target.vid} className="p-2.5 grid gap-1 min-w-0">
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
            className="ws-danger-btn"
            variant="outline"
            size="sm"
            disabled={!targets.length}
            onClick={() => {
              if (!targets.length) return
              onConfirm(targets)
            }}
          >
            <Trash2 size={14} aria-hidden="true" />
            <span>确认移入回收站</span>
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
