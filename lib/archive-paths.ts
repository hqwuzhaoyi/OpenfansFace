import fs from 'node:fs'
import path from 'node:path'
import { createHash } from 'node:crypto'

export type FoldedDirCache = Map<string, Map<string, string[]>>

export function foldArchiveName(value: string): string {
  return value.normalize('NFC').toLowerCase()
}

export function foldArchivePath(filePath: string): string {
  return filePath.normalize('NFC').toLowerCase()
}

export function validateArchiveName(name: unknown): string {
  if (typeof name !== 'string' || name !== name.trim() || !name || Buffer.byteLength(name) > 240 || /[\\/:*?"<>|\x00-\x1f]/.test(name) || name.endsWith('.') || ['.', '..'].includes(name)) {
    throw new Error('文件名无效，请勿包含路径分隔符或特殊字符')
  }
  return name
}

export function alternateName(name: string, vid: string, index = 1): string {
  const ext = path.extname(name), stem = path.basename(name, ext)
  const digest = createHash('sha256').update(vid).digest('hex').slice(0, 8)
  const tag = index <= 1 ? digest : `${digest}-${index}`
  const suffix = ` (保留两份-${tag})${ext}`
  let shortened = stem
  while (shortened.length > 0 && Buffer.byteLength(shortened + suffix) > 240) shortened = shortened.slice(0, -1)
  return validateArchiveName(shortened + suffix)
}

export function readDirFolded(dir: string): Map<string, string[]> {
  try {
    const stat = fs.lstatSync(/*turbopackIgnore: true*/ dir)
    if (!stat.isDirectory() || stat.isSymbolicLink()) return new Map()
  } catch (e) {
    if ((e as NodeJS.ErrnoException).code === 'ENOENT') return new Map()
    throw e
  }
  let names: string[]
  try {
    names = fs.readdirSync(/*turbopackIgnore: true*/ dir)
  } catch (e) {
    if ((e as NodeJS.ErrnoException).code === 'ENOENT') return new Map()
    throw e
  }
  const map = new Map<string, string[]>()
  for (const name of names) {
    const key = foldArchiveName(name)
    const full = path.join(dir, name)
    const bucket = map.get(key)
    if (bucket) bucket.push(full)
    else map.set(key, [full])
  }
  for (const bucket of map.values()) bucket.sort()
  return map
}

export function findExistingCaseInsensitiveEntries(targetPath: string, cache?: FoldedDirCache): string[] {
  const parent = path.dirname(targetPath)
  const name = path.basename(targetPath)
  let entries = cache?.get(parent)
  if (!entries) {
    entries = readDirFolded(parent)
    cache?.set(parent, entries)
  }
  const matches = [...(entries.get(foldArchiveName(name)) ?? [])]
  if (matches.length === 0 && fs.existsSync(/*turbopackIgnore: true*/ targetPath)) {
    matches.push(targetPath)
  }
  return matches
}

export function findExistingCreatorEntries(
  creatorsRoot: string,
  creator: string,
  filename: string,
  cache?: FoldedDirCache,
): string[] {
  const creatorPath = path.join(creatorsRoot, creator)
  const creatorDirs = findExistingCaseInsensitiveEntries(creatorPath, cache)
  const seen = new Set<string>()
  const matches: string[] = []
  for (const dir of creatorDirs) {
    for (const entry of findExistingCaseInsensitiveEntries(path.join(dir, filename), cache)) {
      if (!seen.has(entry)) {
        seen.add(entry)
        matches.push(entry)
      }
    }
  }
  matches.sort()
  const direct = path.join(creatorPath, filename)
  if (matches.length === 0 && fs.existsSync(/*turbopackIgnore: true*/ direct)) {
    matches.push(direct)
  }
  return matches
}

export function uniqueAlternateName(
  dir: string,
  originalName: string,
  vid: string,
  reservedTargets: ReadonlySet<string>,
  cache?: FoldedDirCache,
  creatorsRoot?: string,
  creator?: string,
): string {
  for (let index = 1; index <= 1000; index++) {
    const candidate = alternateName(originalName, vid, index)
    const candidatePath = path.join(dir, candidate)
    if (reservedTargets.has(foldArchivePath(candidatePath))) continue
    const existing = creatorsRoot && creator
      ? findExistingCreatorEntries(creatorsRoot, creator, candidate, cache)
      : findExistingCaseInsensitiveEntries(candidatePath, cache)
    if (existing.length === 0) return candidate
  }
  throw new Error('目标目录同名文件过多，无法生成保留两份文件名')
}

