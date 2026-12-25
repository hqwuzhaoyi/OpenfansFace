import test from 'node:test'
import assert from 'node:assert/strict'
import fs from 'node:fs'
import path from 'node:path'
import os from 'node:os'
import vm from 'node:vm'
import ts from 'typescript'
import * as model from '../lib/watermark-model.ts'

test('static overlay requires a matching source, v1 metadata and an accepted JPEG', async t => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'overlay-fixture-'))
  t.after(() => fs.rmSync(root, {recursive:true, force:true}))
  const source = path.join(root, 'video.mp4')
  fs.writeFileSync(source, 'fixture')
  const name = 'a'.repeat(64) + '-01.jpg'
  const file = path.join(root, name)
  const overlay = {version:1, evidence:name, effective_n:4, sampled_times:[1,2,3,4]}
  const record = {status:'done', path:source, size:7, mtime_ns:String(fs.statSync(source,{bigint:true}).mtimeNs),
    artifact_attempt:'attempt', candidates:[], static_overlay:overlay}
  const modules = {
    fs, path, 'next/server': {NextResponse:Response},
    '@/lib/watermark-model': model,
    '@/lib/watermarks': {loadWatermarkRecords:() => ({v:record})},
    '@/lib/video-sources': {readVideoSources:() => ({}), videoSource:() => source},
    '@/lib/processing-artifacts': {acceptedAttemptFile:(attempt, relative) =>
      attempt === 'attempt' && relative === 'watermarks/evidence/'+name ? file : null},
  }
  const code = ts.transpileModule(fs.readFileSync(new URL('../app/api/watermarks/evidence/route.ts', import.meta.url), 'utf8'), {
    compilerOptions:{module:ts.ModuleKind.CommonJS, target:ts.ScriptTarget.ES2022, esModuleInterop:true},
  }).outputText
  const exports = {}
  vm.runInNewContext(code, {exports, require:id => modules[id]})
  const get = () => exports.GET({nextUrl:new URL('http://localhost/?vid=v&key=static-overlay')})
  assert.equal((await get()).status, 404)
  fs.writeFileSync(file, 'jpeg')
  const response = await get()
  assert.equal(response.status, 200)
  assert.equal(response.headers.get('content-type'), 'image/jpeg')
  assert.equal(response.headers.get('cache-control'), 'private, no-store')
  assert.equal(await response.text(), 'jpeg')
  for (const patch of [{version:2}, {effective_n:3}, {evidence:'../'+name}]) {
    record.static_overlay = {...overlay, ...patch}
    assert.equal(model.staticOverlayEvidence(record), null)
    assert.equal((await get()).status, 404)
  }
  record.static_overlay = overlay
  record.artifact_attempt = 'unaccepted'
  assert.equal((await get()).status, 404)
  record.artifact_attempt = 'attempt'
  record.size++
  assert.equal((await get()).status, 404)
})
