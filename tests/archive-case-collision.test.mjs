import { test } from 'node:test'
import assert from 'node:assert/strict'
import fs from 'node:fs'
import os from 'node:os'
import path from 'node:path'
import {
  alternateName,
  findExistingCaseInsensitiveEntries,
  findExistingCreatorEntries,
  foldArchiveName,
  foldArchivePath,
  readDirFolded,
  uniqueAlternateName,
} from '../lib/archive-paths.ts'

test('intra-batch case-only duplicate destination filenames fold to the same target key', () => {
  const creatorDir = '/mnt/media2/pikpak/creators/rercardo999'
  const dst1 = path.join(creatorDir, 'TG@jjzx08 (1).mp4')
  const dst2 = path.join(creatorDir, 'tg@JJZX08 (1).mp4')
  const targets = new Set()
  targets.add(foldArchivePath(dst1))
  assert.equal(targets.has(foldArchivePath(dst2)), true)
  // Case-only creator directory variants also collide.
  const dst3 = path.join('/mnt/media2/pikpak/creators/Rercardo999', 'tg@JJZX08 (1).MP4')
  assert.equal(targets.has(foldArchivePath(dst3)), true)
  // Unicode NFD vs NFC folds identically.
  assert.equal(foldArchiveName('cafe\u0301.mp4'), foldArchiveName('Caf\u00e9.MP4'))
})

test('existing destination file differing only in case is detected via directory scan', () => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'face-archive-ci-disk-'))
  try {
    const creators = path.join(root, 'creators')
    const creatorDir = path.join(creators, 'rercardo999')
    fs.mkdirSync(creatorDir, { recursive: true })
    const existing = path.join(creatorDir, 'TG@jjzx08 (1).mp4')
    fs.writeFileSync(existing, 'existing-content')

    const cache = new Map()
    const directMatches = findExistingCaseInsensitiveEntries(
      path.join(creatorDir, 'tg@JJZX08 (1).mp4'),
      cache,
    )
    assert.deepEqual(directMatches, [existing])

    // Creator-level lookup also finds the exact on-disk entry even when creator case differs.
    const creatorMatches = findExistingCreatorEntries(
      creators,
      'Rercardo999',
      'tg@JJZX08 (1).MP4',
      cache,
    )
    assert.deepEqual(creatorMatches, [existing])

    // readDirFolded maps folded key to exact on-disk path.
    const foldedMap = readDirFolded(creatorDir)
    assert.deepEqual(foldedMap.get('tg@jjzx08 (1).mp4'), [existing])

    // Non-existent sibling has no matches.
    assert.deepEqual(
      findExistingCreatorEntries(creators, 'rercardo999', 'other.mp4', cache),
      [],
    )
  } finally {
    fs.rmSync(root, { recursive: true, force: true })
  }
})

test('keep-both uniqueAlternateName avoids case-only collisions against both disk and batch targets', () => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'face-archive-ci-keepboth-'))
  try {
    const creators = path.join(root, 'creators')
    const creatorDir = path.join(creators, 'rercardo999')
    fs.mkdirSync(creatorDir, { recursive: true })

    const origName = 'tg@JJZX08 (1).mp4'
    const vid = 'vid-139'
    const cand1 = alternateName(origName, vid, 1)
    const cand2 = alternateName(origName, vid, 2)
    const cand3 = alternateName(origName, vid, 3)

    // Pre-occupy original AND uppercased cand1 on disk.
    fs.writeFileSync(path.join(creatorDir, 'TG@jjzx08 (1).mp4'), 'orig')
    fs.writeFileSync(path.join(creatorDir, cand1.toUpperCase()), 'disk-cand1')

    // Reserve uppercased cand2 in the same batch.
    const reserved = new Set([
      foldArchivePath(path.join(creatorDir, cand2.toUpperCase())),
    ])

    const cache = new Map()
    const chosen = uniqueAlternateName(
      creatorDir,
      origName,
      vid,
      reserved,
      cache,
      creators,
      'rercardo999',
    )
    assert.equal(chosen, cand3)

    // If another item in the same pass reserves cand3 (in uppercase), next call advances to index 4.
    reserved.add(foldArchivePath(path.join(creatorDir, chosen.toUpperCase())))
    const nextChosen = uniqueAlternateName(
      creatorDir,
      origName,
      vid,
      reserved,
      cache,
      creators,
      'rercardo999',
    )
    assert.equal(nextChosen, alternateName(origName, vid, 4))
  } finally {
    fs.rmSync(root, { recursive: true, force: true })
  }
})
