'use client'

import { useEffect, useState } from 'react'
import * as Popover from '@radix-ui/react-popover'
import { ChevronDown } from 'lucide-react'
import { Checkbox } from '@/components/beui/motion/checkbox'
import { Button } from '@/components/ui/button'

export interface WatermarkRuleBarMark {
  key: string
  text: string
  kind?: string
  hitCount?: number
  totalTargets?: number
}

function formatMarkCoverage(mark: WatermarkRuleBarMark): string {
  return mark.totalTargets && mark.totalTargets > 1 && typeof mark.hitCount === 'number'
    ? `${mark.hitCount}/${mark.totalTargets}`
    : ''
}

export interface WatermarkRuleBarProps {
  marks: WatermarkRuleBarMark[]
  matchedKeys: ReadonlySet<string>
  selectedKeys: ReadonlySet<string>
  creator: string
  targetKind?: 'creator' | 'channel'
  disabled?: boolean
  onToggleKey: (key: string) => void
  onSetKeys: (keys: string[]) => void
  onMarkSource: (key: string) => Promise<boolean>
}

export function WatermarkRuleBar({
  marks,
  matchedKeys,
  selectedKeys,
  creator,
  targetKind = 'creator',
  disabled = false,
  onToggleKey,
  onSetKeys,
  onMarkSource,
}: WatermarkRuleBarProps) {
  const verb = targetKind === 'channel' ? '归到' : '归给'
  const [open, setOpen] = useState(false)
  const [confirmSourceKey, setConfirmSourceKey] = useState<string | null>(null)
  const marksSignature = marks.map(mark => mark.key).join(',')

  useEffect(() => {
    setOpen(false)
    setConfirmSourceKey(null)
  }, [marksSignature, creator])

  if (targetKind === 'channel' || !creator || !marks.length) return null

  const allKeys = marks.map(mark => mark.key)
  const selectedMarks = marks.filter(mark => selectedKeys.has(mark.key))
  const selectedCount = selectedMarks.length
  const allSelected = selectedCount === marks.length
  const someSelected = selectedCount > 0 && !allSelected
  const summaryLabel =
    selectedCount === 0
      ? '不记住水印'
      : marks.length === 1
        ? '记住水印'
        : allSelected
          ? `记住 ${selectedCount} 个水印`
          : `记住 ${selectedCount}/${marks.length}`
  const summaryNames = (selectedCount > 0 ? selectedMarks : marks)
    .map(mark => {
      const cov = formatMarkCoverage(mark)
      return cov ? `${mark.text} ${cov}` : mark.text
    })
    .join(' · ')

  return (
    <div
      className="ws-rule-optin"
      data-empty-selection={selectedCount === 0 ? 'true' : undefined}
      title={`${verb} ${creator} 时保存已选水印规则，点击右侧可调整勾选项`}
    >
      <Checkbox
        className="ws-rule-master"
        motionPreset="subtle"
        checked={allSelected}
        indeterminate={someSelected}
        disabled={disabled}
        aria-label="切换全部要记住的水印"
        onCheckedChange={checked => onSetKeys(checked ? allKeys : [])}
      />
      <Popover.Root
        open={open}
        onOpenChange={nextOpen => {
          setOpen(nextOpen)
          if (!nextOpen) setConfirmSourceKey(null)
        }}
      >
        <Popover.Trigger asChild>
          <button
            type="button"
            className="ws-rule-summary-trigger"
            disabled={disabled}
            aria-label={`选择要随 ${creator} 记住的水印（当前 ${selectedCount}/${marks.length}）`}
          >
            <span className="ws-rule-summary-label">{summaryLabel}</span>
            <span className="ws-rule-summary-names">{summaryNames}</span>
            <ChevronDown size={13} className="ws-rule-chevron" aria-hidden="true" />
          </button>
        </Popover.Trigger>
        <Popover.Content
          className="ws-rule-popover"
          side="top"
          align="end"
          sideOffset={6}
          collisionPadding={12}
        >
          <div className="ws-rule-popover-head">
            <span>{verb} {creator} 时记住</span>
            <span className="tabular-nums">{selectedCount}/{marks.length}</span>
          </div>
          <div className="ws-rule-popover-list">
            {marks.map(mark => {
              const checked = selectedKeys.has(mark.key)
              const matched = matchedKeys.has(mark.key)
              const showSourceAction = !matched && mark.kind === 'account'
              const isConfirming = confirmSourceKey === mark.key
              return (
                <div key={mark.key} className="ws-rule-popover-row">
                  {isConfirming ? (
                    <div className="ws-rule-popover-confirm">
                      <span className="ws-rule-source-prompt">
                        将 <code className="ws-rule-optin-token">{mark.text}</code> 仅标为来源？
                      </span>
                      <div className="ws-rule-source-actions">
                        <Button
                          type="button"
                          size="sm"
                          variant="ghost"
                          disabled={disabled}
                          onClick={() => setConfirmSourceKey(null)}
                        >
                          取消
                        </Button>
                        <Button
                          type="button"
                          size="sm"
                          variant="outline"
                          disabled={disabled}
                          onClick={async () => {
                            if (await onMarkSource(mark.key)) {
                              setConfirmSourceKey(null)
                              setOpen(false)
                            }
                          }}
                        >
                          确认
                        </Button>
                      </div>
                    </div>
                  ) : (
                    <>
                      <Checkbox
                        className="ws-rule-popover-check"
                        motionPreset="subtle"
                        checked={checked}
                        disabled={disabled}
                        label={mark.text}
                        aria-label={
                          checked
                            ? `取消记住水印 ${mark.text}`
                            : `勾选记住水印 ${mark.text}`
                        }
                        onCheckedChange={() => onToggleKey(mark.key)}
                      />
                      {formatMarkCoverage(mark) && (
                        <span className="shrink-0 text-[11px] text-muted-foreground tabular-nums">
                          {formatMarkCoverage(mark)}
                        </span>
                      )}
                      {showSourceAction && (
                        <Button
                          type="button"
                          size="sm"
                          variant="ghost"
                          className="ws-rule-popover-source"
                          disabled={disabled}
                          title="仅标为来源（如搬运频道），不作为人物候选"
                          onClick={() => setConfirmSourceKey(mark.key)}
                        >
                          仅作来源
                        </Button>
                      )}
                    </>
                  )}
                </div>
              )
            })}
          </div>
        </Popover.Content>
      </Popover.Root>
    </div>
  )
}
