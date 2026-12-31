import type { HermesApiRequest, HermesReadDirResult, HermesReadFileTextResult } from '@/global'
import type {
  EnvVarInfo,
  HermesConfigRecord,
  MemoryStatusResponse,
  StatusResponse
} from '@/types/hermes'

import { v2Fetch, vikramUnavailable } from './vikram-client'

function asRecord(value: unknown): Record<string, unknown> {
  return value && typeof value === 'object' && !Array.isArray(value)
    ? (value as Record<string, unknown>)
    : {}
}

function encodeTextDataUrl(text: string): string {
  try {
    const bytes = new TextEncoder().encode(text)
    let binary = ''
    for (let i = 0; i < bytes.length; i += 0x8000) {
      binary += String.fromCharCode(...bytes.subarray(i, i + 0x8000))
    }
    return `data:text/plain;charset=utf-8;base64,${btoa(binary)}`
  } catch {
    return `data:text/plain;charset=utf-8,${encodeURIComponent(text)}`
  }
}

export function normalizeStatusResponse(rawValue: unknown): StatusResponse {
  const raw = asRecord(rawValue)
  const workspace = typeof raw.workspace === 'string' ? raw.workspace : ''
  const ok = raw.ok !== false

  return {
    active_sessions:
      typeof raw.active_sessions === 'number'
        ? raw.active_sessions
        : typeof raw.active_session_count === 'number'
          ? raw.active_session_count
          : 0,
    config_unset: Array.isArray(raw.config_unset)
      ? raw.config_unset.filter((entry): entry is string => typeof entry === 'string')
      : undefined,
    config_file_tooling: typeof raw.config_file_tooling === 'boolean' ? raw.config_file_tooling : false,
    config_path: typeof raw.config_path === 'string' ? raw.config_path : '',
    config_version: typeof raw.config_version === 'number' ? raw.config_version : 0,
    env_path: typeof raw.env_path === 'string' ? raw.env_path : '',
    fs_rename: typeof raw.fs_rename === 'boolean' ? raw.fs_rename : false,
    gateway_exit_reason: typeof raw.gateway_exit_reason === 'string' ? raw.gateway_exit_reason : null,
    gateway_health_url: typeof raw.gateway_health_url === 'string' ? raw.gateway_health_url : null,
    gateway_heartbeat_stale_s:
      typeof raw.gateway_heartbeat_stale_s === 'number' ? raw.gateway_heartbeat_stale_s : null,
    gateway_pid: typeof raw.gateway_pid === 'number' ? raw.gateway_pid : null,
    gateway_platforms: asRecord(raw.gateway_platforms) as StatusResponse['gateway_platforms'],
    gateway_running: typeof raw.gateway_running === 'boolean' ? raw.gateway_running : ok,
    gateway_shared_with: Array.isArray(raw.gateway_shared_with) ? (raw.gateway_shared_with as string[]) : null,
    gateway_state: typeof raw.gateway_state === 'string' ? raw.gateway_state : ok ? 'running' : 'stopped',
    gateway_updated_at: typeof raw.gateway_updated_at === 'string' ? raw.gateway_updated_at : null,
    hermes_home: typeof raw.hermes_home === 'string' ? raw.hermes_home : workspace,
    latest_config_version: typeof raw.latest_config_version === 'number' ? raw.latest_config_version : 0,
    platform: typeof raw.platform === 'string' ? raw.platform : 'vikram',
    release_date: typeof raw.release_date === 'string' ? raw.release_date : '',
    version: typeof raw.version === 'string' && raw.version ? raw.version : '0.0.0'
  } as StatusResponse & { platform: string }
}

export function normalizeMemoryStatus(rawValue: unknown): MemoryStatusResponse {
  const raw = asRecord(rawValue)
  const builtin = asRecord(raw.builtin_files)
  const entries = Array.isArray(raw.memory) ? raw.memory : []
  const providers = Array.isArray(raw.providers) ? (raw.providers as MemoryStatusResponse['providers']) : []

  return {
    active: typeof raw.active === 'string' ? raw.active : '',
    providers,
    builtin_files: {
      memory: typeof builtin.memory === 'number' ? builtin.memory : entries.length,
      user: typeof builtin.user === 'number' ? builtin.user : 0
    }
  }
}

export function normalizeConfigRecord(rawValue: unknown): HermesConfigRecord {
  return asRecord(rawValue)
}

/**
 * Translate legacy Hermes `/api/*` REST calls made through `window.hermesDesktop.api`
 * into Vikram `/v2/*` calls with complete, crash-safe shapes.
 */
export async function vikramAdapterFetch<T>(request: HermesApiRequest): Promise<T> {
  const method = (request.method || 'GET').toUpperCase()
  const parsed = new URL(request.path.startsWith('/') ? request.path : `/${request.path}`, 'http://vikram.local')
  const pathname = parsed.pathname
  const params = parsed.searchParams

  if (pathname === '/api/status') {
    return normalizeStatusResponse(await v2Fetch('/v2/status')) as T
  }

  if (pathname === '/api/profiles') {
    return {
      profiles: [
        {
          has_env: true,
          is_default: true,
          model: null,
          name: 'default',
          path: '',
          provider: null,
          skill_count: 0
        }
      ]
    } as T
  }

  if (pathname === '/api/profiles/active') {
    return { current: 'default', active: 'default' } as T
  }

  if (pathname === '/api/profiles/sessions/sidebar' || pathname === '/api/profiles/sessions') {
    const res = await v2Fetch<{ sessions?: unknown[] }>('/v2/sessions').catch(() => ({ sessions: [] }))
    const sessions = Array.isArray(res?.sessions) ? res.sessions : []
    if (pathname === '/api/profiles/sessions/sidebar') {
      return { sessions, recents: sessions, cron: [], total: sessions.length, has_more: false } as T
    }
    return { sessions, total: sessions.length, limit: 50, offset: 0, has_more: false } as T
  }

  if (pathname === '/api/profiles/projects/tree') {
    return { projects: [], tree: [] } as T
  }

  if (pathname.startsWith('/api/profiles/')) {
    return {} as T
  }

  if (pathname === '/api/models' || pathname.startsWith('/api/models/')) {
    const res = await v2Fetch<{ models?: string[] }>('/v2/models').catch(() => ({ models: [] }))
    return { models: Array.isArray(res?.models) ? res.models : [] } as T
  }

  if (pathname.startsWith('/api/model/')) {
    if (pathname === '/api/model/set' && (method === 'POST' || method === 'PUT')) {
      const body = asRecord(request.body)
      const provider = typeof body.provider === 'string' && body.provider ? body.provider : 'vikram'
      const model = typeof body.model === 'string' ? body.model : ''
      await v2Fetch('/v2/config/provider', {
        method: 'POST',
        headers: { 'Content-Type': 'application/json' },
        body: JSON.stringify({
          provider,
          model,
          ...(typeof body.base_url === 'string' ? { base_url: body.base_url } : {}),
          ...(typeof body.api_key_env === 'string' ? { api_key_env: body.api_key_env } : {})
        })
      })
      return { ok: true, provider, model } as T
    }

    const cfg = await v2Fetch<Record<string, unknown>>('/v2/config').catch(() => ({} as Record<string, unknown>))
    const defaultProvider = typeof cfg.provider === 'string' && cfg.provider ? cfg.provider : 'vikram'
    const currentModel = typeof cfg.model === 'string' && cfg.model ? cfg.model : 'default'

    if (pathname === '/api/model/info') {
      return { model: currentModel, provider: defaultProvider, capabilities: {} } as T
    }

    if (pathname === '/api/model/auxiliary') {
      return { main: { model: currentModel, provider: defaultProvider }, tasks: [] } as T
    }

    if (pathname === '/api/model/moa') {
      return {
        default_preset: 'default',
        active_preset: 'default',
        presets: {},
        aggregator: { provider: defaultProvider, model: currentModel },
        aggregator_temperature: 0.7,
        degraded_reference_policy: 'loud',
        enabled: false,
        reference_models: [],
        reference_temperature: 0.7,
        reference_timeout: null
      } as T
    }

    if (pathname === '/api/model/recommended-default') {
      return {
        provider: params.get('provider') || defaultProvider,
        model: currentModel,
        free_tier: null
      } as T
    }

    if (pathname === '/api/model/options') {
      const modelsRes = await v2Fetch<{ models?: string[] }>('/v2/models').catch(() => ({ models: [] }))
      const modelList = Array.isArray(modelsRes?.models) ? modelsRes.models : []
      return {
        providers: [
          {
            slug: defaultProvider,
            name: defaultProvider,
            models: modelList,
            is_current: true,
            total_models: modelList.length
          }
        ],
        model: currentModel,
        provider: defaultProvider
      } as T
    }

    return {} as T
  }

  if (pathname === '/api/config' || pathname === '/api/config/defaults') {
    if (method === 'PUT' || method === 'POST') {
      const body = asRecord(request.body)
      await v2Fetch('/v2/config/update', {
        method: 'POST',
        headers: { 'Content-Type': 'application/json' },
        body: JSON.stringify({ patch: body })
      })
      return { ok: true } as T
    }
    return normalizeConfigRecord(await v2Fetch('/v2/config')) as T
  }

  if (pathname === '/api/env') {
    if (method === 'POST' || method === 'PUT') {
      const body = asRecord(request.body)
      return (await v2Fetch('/v2/env/set', {
        method: 'POST',
        headers: { 'Content-Type': 'application/json' },
        body: JSON.stringify({ name: body.key ?? body.name ?? '', value: body.value ?? '' })
      })) as T
    }
    const res = await v2Fetch<{ env?: (EnvVarInfo & { key?: string; name?: string })[] }>('/v2/env')
    const out: Record<string, EnvVarInfo> = {}
    for (const entry of Array.isArray(res?.env) ? res.env : []) {
      const key = entry.key ?? entry.name
      if (key) out[key] = entry
    }
    return out as T
  }

  if (pathname === '/api/fs/list') {
    const dir = params.get('path') ?? params.get('dir') ?? ''
    const query = dir ? `?dir=${encodeURIComponent(dir)}` : ''
    const res = await v2Fetch<{ files?: Array<{ name?: string; path?: string; isDir?: boolean }> }>(
      `/v2/workspace/files${query}`
    )
    const files = Array.isArray(res?.files) ? res.files : []
    const result: HermesReadDirResult = {
      entries: files.map(f => ({
        name: String(f.name ?? ''),
        path: String(f.path ?? f.name ?? ''),
        isDirectory: Boolean(f.isDir)
      }))
    }
    return result as T
  }

  if (pathname === '/api/fs/read-text' || pathname === '/api/fs/read') {
    const filePath = params.get('path') ?? ''
    const res = await v2Fetch<{ path?: string; content?: string }>(
      `/v2/workspace/file?path=${encodeURIComponent(filePath)}`
    )
    const text = typeof res?.content === 'string' ? res.content : ''
    const result: HermesReadFileTextResult = {
      path: typeof res?.path === 'string' && res.path ? res.path : filePath,
      text,
      byteSize: text.length,
      truncated: false
    }
    return result as T
  }

  if (pathname === '/api/fs/read-data-url') {
    const filePath = params.get('path') ?? ''
    const res = await v2Fetch<{ path?: string; content?: string }>(
      `/v2/workspace/file?path=${encodeURIComponent(filePath)}`
    )
    const text = typeof res?.content === 'string' ? res.content : ''
    return { dataUrl: encodeTextDataUrl(text) } as T
  }

  if (pathname === '/api/fs/stat') {
    const filePath = params.get('path') ?? ''
    if (!filePath) {
      return { exists: true, isDirectory: true, isFile: false, mtimeMs: Date.now(), size: 0 } as T
    }
    try {
      const res = await v2Fetch<{ path?: string; content?: string }>(
        `/v2/workspace/file?path=${encodeURIComponent(filePath)}`
      )
      const size = typeof res?.content === 'string' ? res.content.length : 0
      return { exists: true, isDirectory: false, isFile: true, mtimeMs: Date.now(), size } as T
    } catch {
      return { exists: false, isDirectory: false, isFile: false, mtimeMs: 0, size: 0 } as T
    }
  }

  if (pathname === '/api/fs/git-status') {
    const res = await v2Fetch<{ branch?: string; files?: Array<{ status?: string; path?: string }> }>(
      '/v2/workspace/git'
    )
    const files = Array.isArray(res?.files) ? res.files : []
    return {
      branch: typeof res?.branch === 'string' ? res.branch : '',
      files,
      clean: files.length === 0
    } as T
  }

  if (pathname === '/api/fs/git-root') {
    const status = await v2Fetch<{ workspace?: string }>('/v2/status')
    return { root: typeof status?.workspace === 'string' && status.workspace ? status.workspace : null } as T
  }

  if (pathname === '/api/fs/default-cwd') {
    const [status, git] = await Promise.all([
      v2Fetch<{ workspace?: string }>('/v2/status').catch(() => ({ workspace: '' })),
      v2Fetch<{ branch?: string }>('/v2/workspace/git').catch(() => ({ branch: '' }))
    ])
    return {
      cwd: typeof status?.workspace === 'string' ? status.workspace : '',
      branch: typeof git?.branch === 'string' ? git.branch : ''
    } as T
  }

  if (pathname === '/api/desktop-plugins/root') {
    return { root: '' } as T
  }

  if (pathname === '/api/desktop-plugins/list') {
    return { entries: [] } as T
  }

  if (pathname === '/api/desktop-plugins/reconcile') {
    return { touched: [], refused: [] } as T
  }

  if (pathname === '/api/desktop-plugins/adopt') {
    return { published: [] } as T
  }

  if (pathname === '/api/plugins' || pathname === '/api/plugins/') {
    return { plugins: [] } as T
  }

  if (pathname.startsWith('/api/plugins/')) {
    if (pathname.endsWith('/status')) {
      return { state: 'stopped' } as T
    }
    return { ok: true, plugins: [] } as T
  }

  if (pathname === '/api/ui-preferences') {
    return { exists: false, revision: 0, values: {} } as T
  }

  if (pathname === '/api/experiments') {
    return { variants: {} } as T
  }

  if (pathname === '/api/auth/me') {
    return { authenticated: true } as T
  }

  if (pathname === '/api/cron/jobs') {
    const res = await v2Fetch<{ jobs?: unknown[]; cron?: unknown[] }>('/v2/cron')
    const jobs = Array.isArray(res?.jobs) ? res.jobs : Array.isArray(res?.cron) ? res.cron : []
    return { jobs } as T
  }

  if (pathname === '/api/cron/blueprints' || pathname.startsWith('/api/cron/blueprints/')) {
    if (method === 'POST' || method === 'PUT') {
      return { ok: true } as T
    }
    return { blueprints: [] } as T
  }

  if (pathname === '/api/skills') {
    const [runtimeRes, storeRes] = await Promise.all([
      v2Fetch<{ skills?: Array<Record<string, unknown>> }>('/v2/runtime/skills').catch(() => ({ skills: [] })),
      v2Fetch<{ skills?: Array<Record<string, unknown>> }>('/v2/skills').catch(() => ({ skills: [] }))
    ])
    const merged = new Map<string, Record<string, unknown>>()
    for (const s of Array.isArray(storeRes?.skills) ? storeRes.skills : []) {
      const name = typeof s?.name === 'string' ? s.name : ''
      if (name) merged.set(name, s)
    }
    for (const s of Array.isArray(runtimeRes?.skills) ? runtimeRes.skills : []) {
      const name = typeof s?.name === 'string' ? s.name : ''
      if (name) merged.set(name, s)
    }
    return [...merged.values()].map(s => ({
      ...s,
      category: typeof s.category === 'string' && s.category ? s.category : 'general',
      description:
        typeof s.description === 'string' ? s.description : typeof s.desc === 'string' ? s.desc : '',
      enabled: s.enabled !== false,
      name: String(s.name ?? '')
    })) as T
  }

  if (pathname === '/api/skills/hub/sources') {
    return { sources: [], index_available: false, featured: [], installed: {} } as T
  }

  if (pathname === '/api/skills/hub/updates') {
    return { updates: [] } as T
  }

  if (pathname === '/api/skills/hub/search') {
    return { results: [], source_counts: {}, timed_out: [], installed: {} } as T
  }

  if (pathname === '/api/skills/hub/official') {
    return { skills: [] } as T
  }

  if (pathname === '/api/tools/toolsets') {
    const res = await v2Fetch<{ tools?: unknown[] }>('/v2/runtime/tools')
    return (Array.isArray(res?.tools) ? res.tools : []) as T
  }

  const toolsetConfigMatch = pathname.match(/^\/api\/tools\/toolsets\/([^/]+)\/config$/)
  if (toolsetConfigMatch) {
    return {
      name: decodeURIComponent(toolsetConfigMatch[1]),
      has_category: false,
      providers: [],
      active_provider: null
    } as T
  }

  const toolsetModelsMatch = pathname.match(/^\/api\/tools\/toolsets\/([^/]+)\/models$/)
  if (toolsetModelsMatch) {
    return { models: [] } as T
  }

  if (pathname === '/api/mcp/servers') {
    const res = await v2Fetch<{ servers?: unknown[] }>('/v2/mcp/config')
    return { servers: Array.isArray(res?.servers) ? res.servers : [] } as T
  }

  const mcpTestMatch = pathname.match(/^\/api\/mcp\/servers\/([^/]+)\/test$/)
  if (mcpTestMatch) {
    const serverName = decodeURIComponent(mcpTestMatch[1])
    const res = await v2Fetch<{ servers?: Array<{ name?: string; healthy?: boolean }> }>('/v2/mcp/pool').catch(() => ({
      servers: []
    }))
    const match = (Array.isArray(res?.servers) ? res.servers : []).find(s => s?.name === serverName)
    return (match?.healthy ? { ok: true, tools: [] } : { ok: false, error: 'MCP server is not connected', tools: [] }) as T
  }

  if (pathname === '/api/messaging/platforms') {
    const res = await v2Fetch<{ platforms?: unknown[]; available?: unknown[] }>('/v2/platforms')
    return {
      platforms: Array.isArray(res?.platforms) ? res.platforms : [],
      available: Array.isArray(res?.available) ? res.available : []
    } as T
  }

  if (pathname.startsWith('/api/messaging/')) {
    if (pathname === '/api/messaging/relay') {
      return { links: [], platforms: [] } as T
    }
    if (pathname.startsWith('/api/messaging/relay/link/')) {
      return { status: 'pending', linked: false } as T
    }
    if (pathname.startsWith('/api/messaging/relay/') && pathname.endsWith('/link')) {
      return { code: '', expires_at: null } as T
    }
    if (pathname.startsWith('/api/messaging/relay/') && method === 'DELETE') {
      return { unlinked: true } as T
    }
    if (pathname === '/api/messaging/telegram/onboarding/start') {
      return { pairing_id: '', qr_url: null, bot_username: null } as T
    }
    if (pathname.startsWith('/api/messaging/telegram/onboarding/')) {
      if (pathname.endsWith('/apply') || method === 'DELETE') {
        return { ok: true } as T
      }
      return { status: 'pending', linked: false } as T
    }
    if (pathname.startsWith('/api/messaging/catalog/')) {
      if (pathname.endsWith('/install')) {
        return { ok: false, error: 'Catalog install not supported in Vikram v2' } as T
      }
      return { platforms: [], catalog: [] } as T
    }
    return { ok: true } as T
  }

  if (pathname === '/api/memory') {
    return normalizeMemoryStatus(await v2Fetch('/v2/memory')) as T
  }

  if (pathname === '/api/curator') {
    return {
      enabled: false,
      paused: false,
      interval_hours: null,
      last_run_at: null,
      min_idle_hours: null,
      stale_after_days: null,
      archive_after_days: null
    } as T
  }

  if (pathname === '/api/delegation/routing') {
    return {
      configured: 'default',
      blocked_reason: null,
      backends: [],
      model_map: { options: [], default: null },
      profile_routes: { profiles: [], default: null },
      profiles: ['default']
    } as T
  }

  if (pathname === '/api/tools/terminal/backends') {
    return { backends: [], current: 'local' } as T
  }

  if (pathname === '/api/tools/computer-use/status') {
    return { available: false, enabled: false, permissions: {} } as T
  }

  if (pathname === '/api/audio/elevenlabs/voices') {
    return { available: false, voices: [] } as T
  }

  if (pathname === '/api/local-models/status') {
    return {
      enabled: false,
      tag: '',
      configured_tag: '',
      update_available: false,
      runtime_installed: false,
      runtime_backend: null,
      server_running: false,
      server_base_url: null
    } as T
  }

  if (pathname === '/api/local-models/catalog') {
    return { models: [] } as T
  }

  if (pathname === '/api/local-models/jobs') {
    return { jobs: [] } as T
  }

  if (pathname === '/api/webapp/socket-ticket') {
    // Ask the desktop bridge (or gateway) for a real one-use ticket. Never
    // echo a bearer token as a socket ticket: URLs are logged and replayed.
    return v2Fetch<T>(request.path, {
      method,
      ...(request.body !== undefined && method !== 'GET' && method !== 'HEAD'
        ? {
            headers: { 'Content-Type': 'application/json' },
            body: JSON.stringify(request.body)
          }
        : {})
    })
  }

  if (pathname === '/api/webapp-access/status') {
    return { running: true, mode: 'local', url: typeof window !== 'undefined' ? window.location.origin : '' } as T
  }

  if (pathname.startsWith('/v2/')) {
    return v2Fetch<T>(request.path, {
      method,
      ...(request.body !== undefined && method !== 'GET' && method !== 'HEAD'
        ? {
            headers: { 'Content-Type': 'application/json' },
            body: JSON.stringify(request.body)
          }
        : {})
    })
  }

  return vikramUnavailable(`Endpoint ${pathname}`)
}
