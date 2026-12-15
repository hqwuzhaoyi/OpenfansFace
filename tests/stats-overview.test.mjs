import test from 'node:test'
import assert from 'node:assert/strict'
import fs from 'node:fs'
import vm from 'node:vm'
import ts from 'typescript'

test('cold overview reuses the shared creator inventory without a synchronous NAS walk', async () => {
  const source = fs.readFileSync(new URL('../app/api/stats/route.ts', import.meta.url), 'utf8')
  const code = ts.transpileModule(source, {
    compilerOptions: { module: ts.ModuleKind.CommonJS, target: ts.ScriptTarget.ES2022, esModuleInterop: true },
  }).outputText
  const modules = {
    'next/server': { NextResponse: { json: value => value } },
    fs: { statfsSync: () => ({ blocks: 100, bavail: 50, bsize: 2 ** 30 }) },
    '@/lib/env': { MEDIA2: '/fixture' },
    '@/lib/redis': { cachedRedisJson: (_, ttl, load) => load() },
    '@/lib/review-scope': { reviewScope: () => ({}), pendingClusters: () => [] },
    '@/lib/review-store': { loadDecisions: () => ({ approved: [], rejected: [] }), resolvedVids: () => new Set() },
    '@/lib/integration': {
      loadReport: () => ({}), loadClaims: () => [], loadQueue: () => [],
      stagingStats: () => ({ files: 1, gb: 3, path: '/fixture/stage' }),
      integratedStats: () => assert.fail('synchronous walk'),
      integratedStatsAsync: async () => ({ A: { files: 2, gb: 1.2 }, B: { files: 5, gb: 2.4 } }),
    },
  }
  const exports = {}
  vm.runInNewContext(code, { exports, require: id => modules[id] })
  const stats = await exports.GET()
  assert.equal(stats.creators_dirs, 2)
  assert.equal(stats.funnel.integrated_files, 7)
  assert.equal(stats.funnel.integrated_gb, 3.6)
  assert.equal(stats.staging.files, 1)
  assert.equal('path' in stats.staging, false)
})
