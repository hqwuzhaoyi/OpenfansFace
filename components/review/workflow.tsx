'use client'
import { useEffect, useState } from 'react'
import Link from 'next/link'
import { useReducedMotion } from 'motion/react'
import { ArrowRight, Check, Undo2, X } from 'lucide-react'
import { DigitSwap } from '@/components/beui/motion/digit-swap'
import { Button } from '@/components/ui/button'
import { WorkspaceButton,WorkspaceCard } from '@/components/workbench/inner'

export function ReviewFlow({ step = 1 }: { step?: 1 | 2 | 3 }) {
  return <div className="space-y-2 rounded-xl border bg-card p-3 sm:p-4">
    <ol aria-label="归档流程" className="flex flex-wrap items-center gap-x-3 gap-y-2 text-xs sm:text-sm">
      {[{ n: 1, label: '人工确认', href: '/review' }, { n: 2, label: '待归档', href: '/integration' }, { n: 3, label: '已归档', href: '/integration?view=history' }].map((s,i) => <li key={s.n} className="flex items-center gap-3"><a href={s.href} aria-current={step === s.n ? 'step' : undefined} className={`flex items-center gap-2 rounded px-1 py-1 ${step === s.n ? 'font-semibold text-foreground' : 'text-muted-foreground'}`}><span className={`flex h-6 w-6 items-center justify-center rounded-full border ${step === s.n ? 'border-foreground bg-foreground text-background' : ''}`}>{step > s.n ? <Check className="h-3 w-3" /> : s.n}</span>{s.label}</a>{i < 2 && <ArrowRight className="h-3 w-3 text-muted-foreground" />}</li>)}
    </ol>
    <p className="text-xs leading-relaxed text-muted-foreground">{step === 1 ? '现在：核对视频属于谁。确认后进入待归档，文件暂不移动。' : step === 2 ? '现在：检查已确认的视频和目标路径。执行归档才移动文件；也可以撤销，退回上一步。' : '这里是已经完成归档的视频，显示实际存放位置。'}</p>
  </div>
}
export function QueueReceipt({
  count,
  creator,
  targetKind = 'creator',
  onUndo,
  onDismiss,
  busy = false,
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

  const breakdownTitle = archivedCount != null && queuedAfter != null
    ? `库内 ${archivedCount} · 待归档 ${queuedAfter}`
    : undefined

  return <WorkspaceCard className="ws-result" role="status"><Check size={16} className="ws-result-icon shrink-0" aria-hidden="true"/><div className="ws-result-copy min-w-0 flex-1"><strong>{countBefore != null && countAfter != null ? <><span>{verb} {creator}</span><span className="ws-result-delta tabular-nums" title={breakdownTitle}>{countBefore} → <DigitSwap value={displayAfter ?? countAfter} duration={instant ? 0 : 0.18} stagger={0} /> <em>(+{count})</em></span></> : `已确认 ${count} 个视频${targetKind === 'channel' ? '归到频道' : '属于'} ${creator}`}</strong><span className="ws-result-desc">{archivedCount != null && queuedAfter != null ? `库内 ${archivedCount} · 待归档 ${queuedAfter}，文件暂未移动。` : queuedAfter != null ? `待归档 ${queuedAfter}，文件暂未移动。` : '已加入待归档，文件暂未移动。'}</span></div><div className="ws-result-actions"><WorkspaceButton className="ws-result-undo" variant="ghost" onClick={onUndo} disabled={busy}><Undo2 size={14} aria-hidden="true"/><span>撤销这次</span></WorkspaceButton><Button asChild size="sm" className="ws-result-link"><Link href="/integration"><span>查看待归档</span><ArrowRight size={14} aria-hidden="true"/></Link></Button>{onDismiss&&<WorkspaceButton className="ws-icon ws-result-dismiss" variant="ghost" size="icon" aria-label="关闭确认提示" title="关闭" onClick={onDismiss}><X size={14} aria-hidden="true"/></WorkspaceButton>}</div></WorkspaceCard>
}
