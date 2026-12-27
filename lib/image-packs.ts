export type CompanionReceipt = { moved: number; held: number; reason: string }

export function companionSummary(info?: CompanionReceipt) {
  if (!info || (!info.moved && !info.held)) return ''
  const parts = []
  if (info.moved) parts.push(`随行 ${info.moved} 件`)
  if (info.held) parts.push(`保留 ${info.held} 件`)
  return parts.join(' · ')
}

// Allow the client to select a pack and a destination, never individual move paths.
export function packEnvelope(body: Record<string, unknown>) {
  const { mode, id, person, kind, dir, version, preview } = body
  if (
    (mode !== 'preview' && mode !== 'apply') ||
    (kind !== 'creator' && kind !== 'stage' && kind !== 'peach') ||
    typeof id !== 'string' ||
    typeof version !== 'string' ||
    typeof person !== 'string' ||
    typeof dir !== 'string' ||
    dir.split('/').some((part) => !part || part.startsWith('.') || part.includes('\\')) ||
    (mode === 'apply' && typeof preview !== 'string')
  )
    return null
  const request = { id, action: 'image-pack', person, payload: { kind, dir, version } }
  return { mode, request, version: mode === 'apply' ? preview : undefined }
}
