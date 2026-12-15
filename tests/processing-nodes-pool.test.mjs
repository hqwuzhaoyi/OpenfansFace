import test from 'node:test'
import assert from 'node:assert/strict'
import { parseInferencePool } from '../lib/processing-node-model.ts'

const now = 1800000000
const ready = { live: true, model_ready: true, accepting: true, running: 1, queued: 0, capacity: 2 }
const cuda = {
  url: 'http://user:SECRET@192.168.2.43:8921/SECRET?token=SECRET#SECRET',
  health: {
    ...ready, execution: { providers: ['CUDAExecutionProvider', 'CPUExecutionProvider', 'SECRET'] },
    resources: { memory_free_mib: 2893, memory_used_mib: 9104 },
  },
}
const mac = {
  url: 'http://192.168.2.45:8921',
  health: {
    ...ready, execution: { providers: ['CoreMLExecutionProvider'] },
    resources: { memory_free_mib: 14013, memory_total_mib: 32768 },
    ocr: { ...ready, enabled: true, execution: { engine: 'paddleocr' }, queued: 2, capacity: 3 },
  },
}
function heartbeat(endpoints, at = now - 5) {
  return { at, active: 0, concurrency: 1, inference: {
    backend: 'gpu-detection', token: 'SECRET', health: { endpoints },
  } }
}

test('fresh pool distinguishes face slots, OCR slots and worker concurrency', () => {
  const pool = parseInferencePool(heartbeat([cuda, mac]), now)
  assert.equal(pool.state, 'fresh')
  assert.deepEqual([pool.active, pool.concurrency, pool.age_seconds], [0, 1, 5])
  const [a, b] = pool.endpoints
  assert.equal(a.host, '192.168.2.43:8921')
  assert.deepEqual(a.providers, ['CUDAExecutionProvider', 'CPUExecutionProvider'])
  assert.deepEqual([a.online, a.accepting, a.model_ready], [true, true, true])
  assert.deepEqual([a.memory_free_mib, a.memory_total_mib], [2893, 11997])
  assert.equal(a.ocr, null)
  assert.equal(b.role, 'CoreML')
  assert.equal(b.memory_total_mib, 32768)
  assert.deepEqual([b.running, b.queued, b.capacity], [1, 0, 2])
  assert.deepEqual(b.ocr, { enabled: true, model_ready: true, accepting: true, engine: 'paddleocr',
    running: 1, queued: 2, capacity: 3 })
})

test('missing or invalid heartbeat cannot establish liveness', () => {
  for (const input of [null, {}, { at: 'bad' }, heartbeat([cuda], 0)]) {
    assert.equal(parseInferencePool(input, now).state, 'missing')
  }
  assert.deepEqual(parseInferencePool(heartbeat(null), now).endpoints, [])
})

test('stale or future snapshots cannot advertise ready nodes or OCR', () => {
  for (const at of [now - 90, now + 31]) {
    const pool = parseInferencePool(heartbeat([mac], at), now)
    assert.equal(pool.state, 'stale')
    assert.equal(pool.endpoints[0].online, false)
    assert.equal(pool.endpoints[0].accepting, false)
    assert.equal(pool.endpoints[0].ocr.accepting, false)
  }
})

test('failed probes and invalid URLs never expose credentials or invent metrics', () => {
  const pool = parseInferencePool(heartbeat([cuda, { url: mac.url, error: 'SECRET' },
    { url: 'SECRET' }, null, { url: 'file://SECRET/path' }]), now)
  assert.doesNotMatch(JSON.stringify(pool), /SECRET|user/)
  assert.equal(pool.endpoints.length, 2)
  const failed = pool.endpoints[1]
  assert.equal(failed.online, false)
  assert.equal(failed.running, null)
  assert.equal(failed.memory_total_mib, null)
})

test('a reachable endpoint can be ready but refusing new work', () => {
  const [node] = parseInferencePool(heartbeat([{ ...cuda, accepting: false }]), now).endpoints
  assert.equal(node.online, true)
  assert.equal(node.model_ready, true)
  assert.equal(node.accepting, false)
})
