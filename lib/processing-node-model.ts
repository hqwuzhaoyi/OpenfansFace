export type NodeLifecycleStatus =
  | 'registered'
  | 'online'
  | 'model_ready'
  | 'accepting'
  | 'offline'

export interface NodeGpuTelemetry {
  model: string
  device_uuid: string
  vram_total_bytes: number
  free_vram_bytes: number | null
  gpu_util_percent: number | null
}

export interface NodeTelemetry {
  last_heartbeat_at: number | null
  instance_id: string | null
  cpu_cores: number
  ram_total_bytes: number
  free_ram_bytes: number | null
  gpu: NodeGpuTelemetry | null
  running_tasks: number
}

export interface AgentNode {
  node_id: string
  hostname: string
  os: string
  arch: string
  agent_version: string
  device_group_id: string
  status: NodeLifecycleStatus
  accepting_tasks: boolean
  model_ready: boolean
  registered_at: number
  updated_at: number
  desired_version: string
  current_version: string
  telemetry: NodeTelemetry
}

export interface DeviceGroupPool {
  device_group_id: string
  device_group_name: string
  hostname: string
  os: string
  arch: string
  is_gpu: boolean
  gpu_model: string | null
  gpu_device_uuid: string | null
  cpu_cores: number
  ram_total_bytes: number
  vram_total_bytes: number | null
  free_ram_bytes: number | null
  free_vram_bytes: number | null
  gpu_util_percent: number | null
  agents: AgentNode[]
  has_online_agent: boolean
  accepting_agents_count: number
  total_running_tasks: number
}

export interface NodeListApiResponse {
  schema_version: 1
  cluster: {
    total_nodes: number
    online_nodes: number
    accepting_nodes: number
    device_groups_count: number
    evaluated_at: number
  }
  nodes: AgentNode[]
}

export interface NodeControlRequest {
  node_id: string
  action: 'revoke_acceptance' | 'restore_acceptance' | 'drain'
}

export interface NodeControlResponse {
  ok: boolean
  node_id: string
  accepting: boolean
  status: string
}

type Fields = Record<string, unknown>

function fields(value: unknown): Fields {
  return value && typeof value === 'object' && !Array.isArray(value) ? value as Fields : {}
}

function metric(value: unknown) {
  return typeof value === 'number' && Number.isFinite(value) && value >= 0 ? value : null
}

function slots(source: Fields) {
  return {
    running: metric(source.running),
    queued: metric(source.queued),
    capacity: metric(source.capacity),
  }
}

// Only project known fields. Probe errors and URL credentials can contain secrets.
function parseEndpoint(value: unknown, fresh: boolean) {
  const entry = fields(value)
  if (typeof entry.url !== 'string') return null
  const url = URL.parse(entry.url)
  if (!url || !['http:', 'https:'].includes(url.protocol)) return null

  const health = fields(entry.health)
  const execution = fields(health.execution)
  const providers = Array.isArray(execution.providers)
    ? execution.providers.filter((p): p is string =>
        p === 'CUDAExecutionProvider' || p === 'CoreMLExecutionProvider' || p === 'CPUExecutionProvider')
    : []
  const role = providers.includes('CUDAExecutionProvider') ? 'CUDA'
    : providers.includes('CoreMLExecutionProvider') ? 'CoreML'
    : providers.includes('CPUExecutionProvider') ? 'CPU' : null
  const resources = fields(health.resources)
  const free = metric(resources.memory_free_mib)
  const used = metric(resources.memory_used_mib)
  const online = fresh && !entry.error && (health.live === true ||
    (health.live == null && typeof health.model_ready === 'boolean'))
  const model_ready = online && (entry.model_ready ?? health.model_ready) === true
  const ocr = fields(health.ocr)
  const ocrReady = online && ocr.enabled === true && ocr.model_ready === true
  return {
    host: url.host, role, providers, online, model_ready,
    accepting: model_ready && (entry.accepting ?? health.accepting) === true,
    memory_free_mib: free,
    memory_total_mib: metric(resources.memory_total_mib) ??
      (free !== null && used !== null ? free + used : null),
    ...slots(health),
    ocr: typeof ocr.enabled === 'boolean' ? {
      enabled: ocr.enabled,
      model_ready: ocrReady,
      accepting: ocrReady && ocr.accepting === true,
      engine: (fields(ocr.execution).engine ?? ocr.engine) === 'paddleocr' ? 'paddleocr' : null,
      ...slots(ocr),
    } : null,
  }
}

export function parseInferencePool(value: unknown, now = Date.now() / 1000) {
  const heartbeat = fields(value)
  const at = metric(heartbeat.at)
  const age = at ? now - at : null
  const state = age === null ? 'missing' : age >= 90 || age < -30 ? 'stale' : 'fresh'
  const inference = fields(heartbeat.inference)
  const entries = fields(inference.health).endpoints
  return {
    state, at, age_seconds: age === null ? null : Math.floor(age),
    backend: inference.backend === 'gpu-detection' || inference.backend === 'cpu' ? inference.backend : null,
    active: metric(heartbeat.active),
    concurrency: metric(heartbeat.concurrency),
    endpoints: Array.isArray(entries) && inference.backend === 'gpu-detection'
      ? entries.map(entry => parseEndpoint(entry, state === 'fresh')).filter(node => node !== null)
      : [],
  }
}

export type NodesResponse = (NodeListApiResponse | {
  schema_version: 1
  cluster: null
  nodes: []
}) & { inference_pool: ReturnType<typeof parseInferencePool> }
