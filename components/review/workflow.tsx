'use client'
import { useEffect, useState } from 'react'
import Link from 'next/link'
import { useReducedMotion } from 'motion/react'
import { AlertTriangle, ArrowRight, Check, Loader2, Undo2, X } from 'lucide-react'
import { DigitSwap } from '@/components/beui/motion/digit-swap'
import { Button } from '@/components/ui/button'
import { WorkspaceButton, WorkspaceCard } from '@/components/workbench/inner'

export type ConfirmArchiveReceiptPhase = 'queued' | 'running' | 'done' | 'failed' | 'legacy_queued'

export function ReviewFlow({ step = 1 }: { step?: 1 | 2 | 3 }) {
  return <div className="space-y-2 rounded-xl border bg-card p-3 sm:p-4">
    <ol aria-label="归档流程" className="flex flex-wrap items-center gap-x-3 gap-y-2 text-xs sm:text-sm">
      {[{ n: 1, label: '人工确认', href: '/review' }, { n: 2, label: '归档记录', href: '/operations?tab=tasks&view=archive' }].map((s, i) => <li key={s.n} className="flex items-center gap-3"><a href={s.href} aria-current={step === s.n ? 'step' : undefined} className={`flex items-center gap-2 rounded px-1 py-1 ${step === s.n ? 'font-semibold text-foreground' : 'text-muted-foreground'}`}><span className={`flex h-6 w-6 items-center justify-center rounded-full border ${step === s.n ? 'border-foreground bg-foreground text-background' : ''}`}>{step > s.n ? <Check className="h-3 w-3" /> : s.n}</span>{s.label}</a>{i < 1 && <ArrowRight className="h-3 w-3 text-muted-foreground" />}</li>)}
    </ol>
    <p className="text-xs leading-relaxed text-muted-foreground">{step === 1 ? '现在：核对视频属于谁。确认后直接异步归档。' : '这里是已经完成或待处理的归档记录，显示实际存放位置。'}</p>
  </div>
}

export function QueueReceipt({
  count,
  creator,
  targetKind = 'creator',
  onUndo,
  onDismiss,
  busy = false,
  phase = 'done',
  keepBothCount = 0,
  stagedCount = 0,
  errorMessage,
  countBefore = null,
  countAfter = null,
  archivedCount = null,
  queuedAfter = null,
  receiptKey,
}: {
  count: number
  creator: string
  targetKind?: 'creator' | 'channel'
  onUndo: () => void
  onDismiss?: () => void
  busy?: boolean
  phase?: ConfirmArchiveReceiptPhase
  keepBothCount?: number
  stagedCount?: number
  errorMessage?: string
  countBefore?: number | null
  countAfter?: number | null
  archivedCount?: number | null
  queuedAfter?: number | null
  receiptKey?: string
}) {
  const verb = targetKind === 'channel' ? '已归到' : '已归给'
  const reduce = useReducedMotion()
  const isKeyboard = typeof document !== 'undefined' && document.documentElement.dataset.input === 'keyboard'
  const instant = Boolean(reduce || isKeyboard)
  const [displayAfter, setDisplayAfter] = useState<number | null>(() =>
    instant || countBefore == null || countAfter == null ? countAfter : countBefore,
  )

  useEffect(() => {
    if (instant || countBefore == null || countAfter == null || countBefore === countAfter) {
      setDisplayAfter(countAfter)
      return
    }
    setDisplayAfter(countBefore)
    const raf = requestAnimationFrame(() => setDisplayAfter(countAfter))
    return () => cancelAnimationFrame(raf)
  }, [receiptKey, countBefore, countAfter, instant])

  const breakdownTitle = archivedCount != null
    ? `库内 ${archivedCount}${queuedAfter ? ` · 待归档 ${queuedAfter}` : ''}`
    : undefined

  const titleContent = (() => {
    if (phase === 'queued') {
      return `排队归档到 ${creator}（${count} 个视频）`
    }
    if (phase === 'running') {
      return `正在归档到 ${creator}（${count} 个视频）`
    }
    if (phase === 'failed') {
      return `${creator}（${count} 个视频）归档未完成`
    }
    if (countBefore != null && countAfter != null) {
      return (
        <>
          <span>{verb} {creator}</span>
          <span className="ws-result-delta tabular-nums" title={breakdownTitle}>
            {countBefore} → <DigitSwap value={displayAfter ?? countAfter} duration={instant ? 0 : 0.18} stagger={0} /> <em>(+{count})</em>
          </span>
        </>
      )
    }
    if (phase === 'legacy_queued') {
      return `已确认归名 ${count} 个视频，待归档`
    }
    return `已归档 ${count} 个视频${targetKind === 'channel' ? '到频道' : '给'} ${creator}`
  })()

  const descContent = (() => {
    if (phase === 'legacy_queued') {
      if (archivedCount != null && queuedAfter != null) {
        return `库内 ${archivedCount} · 待归档 ${queuedAfter}，文件暂未移动。`
      }
      return queuedAfter != null ? `待归档 ${queuedAfter}，文件暂未移动。` : '已加入待归档，文件暂未移动。'
    }
    if (phase === 'queued') {
      return '正在排队等待搬运，可立即取消。'
    }
    if (phase === 'running') {
      return '归档进行中，完成后可撤回。'
    }
    if (phase === 'failed') {
      return errorMessage || '请前往归档记录查看失败原因并重试。'
    }
    const notes: string[] = []
    if (archivedCount != null) notes.push(`库内 ${archivedCount}`)
    if (keepBothCount > 0) notes.push(`保留两份 ${keepBothCount} 个`)
    if (stagedCount > 0) notes.push(`重复移入回收站 ${stagedCount} 个`)
    return notes.length > 0 ? notes.join(' · ') : '已同步媒体目录与 Peach 账本。'
  })()

  const isLegacy = phase === 'legacy_queued'

  const undoLabel = (() => {
    if (phase === 'queued') return '取消排队'
    if (phase === 'running') return '归档中，完成后可撤回'
    return '撤销这次'
  })()

  return (
    <WorkspaceCard className="ws-result" role="status">
      {phase === 'failed' ? (
        <AlertTriangle size={16} className="ws-result-icon shrink-0 text-destructive" aria-hidden="true" />
      ) : phase === 'queued' || phase === 'running' ? (
        <Loader2 size={16} className="ws-result-icon shrink-0 animate-spin" aria-hidden="true" />
      ) : (
        <Check size={16} className="ws-result-icon shrink-0" aria-hidden="true" />
      )}
      <div className="ws-result-copy min-w-0 flex-1">
        <strong>{titleContent}</strong>
        <span className="ws-result-desc">{descContent}</span>
      </div>
      <div className="ws-result-actions">
        {phase !== 'failed' && (
          <WorkspaceButton
            className="ws-result-undo"
            variant="ghost"
            onClick={onUndo}
            disabled={busy || phase === 'running'}
          >
            <Undo2 size={14} aria-hidden="true" />
            <span>{undoLabel}</span>
          </WorkspaceButton>
        )}
        <Button asChild size="sm" className="ws-result-link">
          <Link href={isLegacy ? '/integration?legacy=1' : '/operations?tab=tasks&view=archive'}>
            <span>{phase === 'failed' ? '处理失败项' : isLegacy ? '查看待归档' : '查看归档记录'}</span>
            <ArrowRight size={14} aria-hidden="true" />
          </Link>
        </Button>
        {onDismiss && (
          <WorkspaceButton
            className="ws-icon ws-result-dismiss"
            variant="ghost"
            size="icon"
            aria-label="关闭确认提示"
            title="关闭"
            onClick={onDismiss}
          >
            <X size={14} aria-hidden="true" />
          </WorkspaceButton>
        )}
      </div>
    </WorkspaceCard>
  )
}
