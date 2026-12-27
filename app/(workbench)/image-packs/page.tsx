'use client'

import { useEffect, useRef, useState } from 'react'
import { useQuery } from '@tanstack/react-query'
import { ChevronLeft, ChevronRight, Images, RefreshCw } from 'lucide-react'
import { generateOperationId } from '@/lib/operations-client'
import { Button } from '@/components/ui/button'
import { Input } from '@/components/ui/input'
import {
  Dialog,
  DialogContent,
  DialogDescription,
  DialogFooter,
  DialogHeader,
  DialogTitle,
} from '@/components/ui/dialog'

type Pack = { dir: string; count: number; samples: string[]; version: string }
type Preview = { id: string; version: string; files: { src: string; dst: string }[] }
const actions = { creator: '归给人物', peach: '交给 Peach', stage: '移入回收站' }

async function read<T>(url: string, options?: RequestInit): Promise<T> {
  const response = await fetch(url, options)
  const data = await response.json()
  if (!response.ok) throw new Error(data.error || '图集读取失败')
  return data
}

export default function ImagePacks() {
  const [query, setQuery] = useState('')
  const [search, setSearch] = useState('')
  const [offset, setOffset] = useState(0)
  const [pack, setPack] = useState<Pack>()
  const [kind, setKind] = useState<keyof typeof actions>('creator')
  const [person, setPerson] = useState('')
  const [preview, setPreview] = useState<Preview>()
  const [busy, setBusy] = useState(false)
  const [error, setError] = useState('')
  const [notice, setNotice] = useState('')
  const trigger = useRef<HTMLButtonElement | null>(null)
  const input = useRef<HTMLInputElement | null>(null)
  useEffect(() => {
    if (query.trim() === search) return
    const timer = setTimeout(() => {
      setSearch(query.trim())
      setOffset(0)
    }, 220)
    return () => clearTimeout(timer)
  }, [query, search])
  const list = useQuery({
    queryKey: ['image-packs', search, offset],
    queryFn: ({ signal }) =>
      read<{ items: Pack[]; total: number }>(
        '/api/image-packs?' + new URLSearchParams({ q: search, offset: String(offset) }),
        { signal },
      ),
    retry: false,
  })
  async function submit() {
    if (!pack || busy) return
    setBusy(true)
    setError('')
    try {
      const id = preview?.id || generateOperationId()
      const result = await read<Preview & { ok?: boolean; changed?: number }>('/api/image-packs', {
        method: 'POST',
        headers: { 'Content-Type': 'application/json' },
        body: JSON.stringify({
          dir: pack.dir,
          version: pack.version,
          person: kind === 'stage' ? '' : person.trim(),
          kind,
          id,
          mode: preview ? 'apply' : 'preview',
          preview: preview?.version,
        }),
      })
      if (!preview) {
        setPreview({ ...result, id })
        return
      }
      if (!result.ok) throw new Error('操作未完成，请核对回执')
      setNotice('已完成 · ' + result.changed + ' 件')
      setPack(undefined)
      if (list.data?.items.length === 1 && offset) setOffset(offset - 24)
      else await list.refetch()
    } catch (err) {
      setError((err as Error).message)
    } finally {
      setBusy(false)
    }
  }
  return (
    <main className="mx-auto w-full max-w-4xl space-y-4 overflow-y-auto overscroll-contain p-4 md:p-7">
      <div className="flex items-center gap-3">
        <Input
          ref={input}
          aria-label="搜索图集"
          placeholder="搜索图集"
          value={query}
          onChange={(e) => setQuery(e.target.value)}
        />
        <Button variant="ghost" aria-label="刷新图集" title="刷新图集" onClick={() => void list.refetch()}>
          <RefreshCw />
        </Button>
      </div>
      {notice && (
        <div role="status" className="text-sm">
          {notice}
        </div>
      )}
      {list.isPending ? (
        <p>读取图集中…</p>
      ) : list.error ? (
        <p role="alert">{list.error.message}</p>
      ) : (
        <>
          <div className="flex items-center justify-between text-sm tabular-nums">
            <span>{list.data.total} 个图集</span>
            <div className="flex items-center gap-2">
              <Button
                variant="ghost"
                disabled={!offset}
                title="上一页"
                aria-label="上一页"
                onClick={() => setOffset(offset - 24)}
              >
                <ChevronLeft />
              </Button>
              {1 + offset / 24} / {Math.max(1, Math.ceil(list.data.total / 24))}
              <Button
                variant="ghost"
                disabled={offset + 24 >= list.data.total}
                title="下一页"
                aria-label="下一页"
                onClick={() => setOffset(offset + 24)}
              >
                <ChevronRight />
              </Button>
            </div>
          </div>
          <div className="divide-y rounded-xl border">
            {list.data.items.map((item) => (
              <button
                key={item.dir}
                className="flex w-full items-center gap-3 p-4 text-left text-sm hover:bg-muted focus-visible:outline-ring"
                onClick={(e) => {
                  trigger.current = e.currentTarget
                  setPack(item)
                  setKind('creator')
                  setPerson('')
                  setPreview(undefined)
                  setError('')
                  setNotice('')
                }}
              >
                <Images className="size-4 shrink-0 text-muted-foreground" />
                <span className="min-w-0 flex-1 break-all">{item.dir}</span>
                <span className="tabular-nums text-muted-foreground">{item.count} 件</span>
              </button>
            ))}
          </div>
        </>
      )}
      <Dialog
        open={!!pack}
        onOpenChange={(open) => {
          if (!open && !busy) setPack(undefined)
        }}
      >
        <DialogContent
          className="max-h-[90dvh] overflow-y-auto overscroll-contain"
          onCloseAutoFocus={(e) => {
            e.preventDefault()
            ;(trigger.current?.isConnected ? trigger.current : input.current)?.focus()
          }}
        >
          <DialogHeader>
            <DialogTitle className="break-all">{pack?.dir}</DialogTitle>
            <DialogDescription>{pack?.count} 件</DialogDescription>
          </DialogHeader>
          <div className="grid grid-cols-2 gap-2">
            {pack?.samples.map((sample, i) => (
              <img
                key={sample}
                alt={'样图 ' + (i + 1)}
                src={'/api/image-packs?sample=' + encodeURIComponent(sample)}
                className="aspect-video w-full rounded-md bg-muted object-contain"
              />
            ))}
          </div>
          {preview ? (
            <div className="max-h-44 space-y-2 overflow-auto overscroll-contain break-all text-xs">
              {preview.files.map((f) => (
                <p key={f.src}>
                  {f.src}
                  <br />→ {f.dst}
                </p>
              ))}
            </div>
          ) : (
            <>
              <div className="flex flex-wrap gap-1">
                {(Object.keys(actions) as (keyof typeof actions)[]).map((k) => (
                  <Button
                    key={k}
                    variant={kind === k ? 'default' : 'outline'}
                    aria-pressed={kind === k}
                    disabled={busy}
                    onClick={() => {
                      setKind(k)
                      setPerson('')
                    }}
                  >
                    {actions[k]}
                  </Button>
                ))}
              </div>
              {kind !== 'stage' && (
                <Input
                  disabled={busy}
                  aria-label="目标"
                  placeholder={kind === 'creator' ? '人物名称' : 'JAV 子目录'}
                  value={person}
                  onChange={(e) => setPerson(e.target.value)}
                />
              )}
            </>
          )}
          {error && (
            <p role="alert" className="break-all text-sm text-destructive">
              {error}
            </p>
          )}
          <DialogFooter>
            {preview && (
              <Button disabled={busy} variant="outline" onClick={() => setPreview(undefined)}>
                返回
              </Button>
            )}
            <Button
              disabled={busy || (kind !== 'stage' && !person.trim())}
              variant={preview && kind === 'stage' ? 'destructive' : 'default'}
              onClick={() => void submit()}
            >
              {busy ? '处理中…' : preview ? '确认' + actions[kind] : '预览'}
            </Button>
          </DialogFooter>
        </DialogContent>
      </Dialog>
    </main>
  )
}
