export const strictEncodeURIComponent = (value: string) =>
  encodeURIComponent(value).replace(
    /[!'()*]/g,
    ch => `%${ch.charCodeAt(0).toString(16).toUpperCase()}`
  )

export function normalizeVideoApiPath(src: string, name?: string): string {
  try {
    const parsed = new URL(src, 'http://localhost')
    const rawP = parsed.searchParams.get('p')
    if (!rawP) return src
    const fileName = (name || rawP.split(/[\\/]/).pop() || 'video.mp4').trim() || 'video.mp4'
    return `/api/video/${strictEncodeURIComponent(fileName)}?p=${strictEncodeURIComponent(rawP)}`
  } catch {
    return src
  }
}

export interface ExternalPlayerLinks {
  streamUrl: string
  iina: string
  infuse: string
  nplayer: string
  senplayer: string
}

export function buildExternalPlayerLinks(
  src: string,
  name?: string,
  origin = 'http://127.0.0.1:8919'
): ExternalPlayerLinks {
  const relative = normalizeVideoApiPath(src, name)
  const streamUrl = relative.startsWith('http') ? relative : `${origin}${relative}`
  const encodedStream = strictEncodeURIComponent(streamUrl)
  return {
    streamUrl,
    iina: `iina://weblink?url=${encodedStream}`,
    infuse: `infuse://x-callback-url/play?url=${encodedStream}`,
    nplayer: /^https?:\/\//i.test(streamUrl) ? `nplayer-${streamUrl}` : `nplayer://${encodedStream}`,
    senplayer: `senplayer://x-callback-url/play?url=${encodedStream}`,
  }
}

export type CopyStreamResult =
  | { ok: true; method: 'clipboard' | 'execCommand'; secureContext: boolean }
  | { ok: false; method: 'none'; secureContext: boolean }

export function isBrowserSecureContext(): boolean {
  if (typeof window === 'undefined') return true
  return window.isSecureContext !== false
}

export function copyTextWithExecCommand(text: string, container?: HTMLElement | null): boolean {
  if (typeof document === 'undefined' || typeof document.execCommand !== 'function') return false
  const active = document.activeElement instanceof HTMLElement ? document.activeElement : null
  const host =
    container ??
    (document.fullscreenElement instanceof HTMLElement ? document.fullscreenElement : null) ??
    active?.closest<HTMLElement>('[role="dialog"]') ??
    document.body
  if (!host) return false

  const node = document.createElement('textarea')
  node.value = text
  node.readOnly = true
  node.tabIndex = -1
  node.setAttribute('aria-hidden', 'true')
  node.style.cssText =
    'position:fixed;left:-9999px;top:0;width:1px;height:1px;opacity:0;pointer-events:none;font-size:16px'
  host.appendChild(node)

  try {
    node.focus({ preventScroll: true })
    node.select()
    node.setSelectionRange?.(0, text.length)
    return document.execCommand('copy')
  } catch {
    return false
  } finally {
    node.remove()
    if (active?.isConnected) {
      active.focus({ preventScroll: true })
    }
  }
}

export function copyInputElementValue(input: HTMLInputElement | null): boolean {
  if (!input || typeof document === 'undefined') return false
  try {
    input.focus({ preventScroll: true })
    input.select()
    input.setSelectionRange?.(0, input.value.length)
    if (typeof document.execCommand === 'function') {
      return document.execCommand('copy')
    }
    return false
  } catch {
    return false
  }
}

export async function copyTextToClipboard(
  text: string,
  container?: HTMLElement | null
): Promise<CopyStreamResult> {
  const secureContext = isBrowserSecureContext()

  if (secureContext && typeof navigator !== 'undefined' && typeof navigator.clipboard?.writeText === 'function') {
    try {
      await navigator.clipboard.writeText(text)
      return { ok: true, method: 'clipboard', secureContext }
    } catch {
      // Fall through to execCommand fallback when Clipboard API rejects.
    }
  }

  if (copyTextWithExecCommand(text, container)) {
    return { ok: true, method: 'execCommand', secureContext }
  }

  return { ok: false, method: 'none', secureContext }
}

export function shouldOpenManualStreamCopy(result: CopyStreamResult): boolean {
  return !result.ok || !result.secureContext
}
