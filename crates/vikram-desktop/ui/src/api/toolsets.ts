import type {
  ActionResponse,
  ComputerUseStatus,
  TerminalBackendsResponse,
  ToolsetConfig,
  ToolsetInfo,
  ToolsetModelsResponse
} from '@/types/hermes'

import { capabilityScoped, type ProfileScope } from './client'
import { v2Fetch } from '@/lib/vikram-client'

// The optional trailing `profile` on every capability fetcher below is the
// Capabilities view's profile-scope override: it lets the Skills/Tools/MCP
// panels configure ANY profile without swapping the app-wide active profile.
// Omitting it (every pre-existing caller) means `profileScoped(undefined)`
// falls back to the app-wide `_apiProfile`, so behavior is byte-identical.
export async function getToolsets(profile?: ProfileScope): Promise<ToolsetInfo[]> {
  void profile
  const res = await v2Fetch<{
    tools?: Array<
      Partial<ToolsetInfo> & {
        desc?: string
        input_schema?: Record<string, unknown>
        schema?: Record<string, unknown>
      }
    >
  }>('/v2/runtime/tools')
  const list = Array.isArray(res?.tools) ? res.tools : []
  return list.map(t => {
    const schema = t.inputSchema ?? t.input_schema ?? t.schema
    return {
      configured: typeof t.configured === 'boolean' ? t.configured : true,
      description: typeof t.description === 'string' ? t.description : typeof t.desc === 'string' ? t.desc : '',
      enabled: t.enabled !== false,
      label: typeof t.label === 'string' && t.label ? t.label : String(t.name ?? ''),
      name: String(t.name ?? ''),
      tools: Array.isArray(t.tools) ? t.tools : [],
      ...(typeof t.category === 'string' && t.category ? { category: t.category } : {}),
      ...(typeof t.group === 'string' && t.group ? { group: t.group } : {}),
      ...(typeof t.toolset === 'string' && t.toolset ? { toolset: t.toolset } : {}),
      ...(typeof t.source === 'string' && t.source ? { source: t.source } : {}),
      ...(t.parameters && typeof t.parameters === 'object' ? { parameters: t.parameters } : {}),
      ...(schema && typeof schema === 'object' ? { inputSchema: schema } : {})
    }
  })
}

export function setToolsetEnabled(
  name: string,
  enabled: boolean,
  profile?: ProfileScope
): Promise<{ ok: boolean; name: string; enabled: boolean }> {
  void profile
  return v2Fetch<{ ok: boolean }>('/v2/tools/toggle', {
    method: 'POST',
    headers: { 'Content-Type': 'application/json' },
    body: JSON.stringify({ name, enabled })
  }).then(res => ({ ok: res.ok, name, enabled }))
}

export function getToolsetConfig(name: string, profile?: ProfileScope): Promise<ToolsetConfig> {
  return window.hermesDesktop.api<ToolsetConfig>({
    ...capabilityScoped(profile),
    path: `/api/tools/toolsets/${encodeURIComponent(name)}/config`
  })
}

export function getToolsetModels(
  name: string,
  provider?: string,
  profile?: ProfileScope
): Promise<ToolsetModelsResponse> {
  const suffix = provider ? `?provider=${encodeURIComponent(provider)}` : ''

  return window.hermesDesktop.api<ToolsetModelsResponse>({
    ...capabilityScoped(profile),
    path: `/api/tools/toolsets/${encodeURIComponent(name)}/models${suffix}`
  })
}

export function selectToolsetModel(
  name: string,
  model: string,
  provider?: string,
  profile?: ProfileScope
): Promise<{ ok: boolean; name: string; model: string }> {
  return window.hermesDesktop.api<{ ok: boolean; name: string; model: string }>({
    ...capabilityScoped(profile),
    path: `/api/tools/toolsets/${encodeURIComponent(name)}/model`,
    method: 'PUT',
    body: { model, provider }
  })
}

export interface SelectToolsetProviderResponse {
  ok: boolean
  name: string
  provider: string
  /** Present when the selection was scoped to one web capability. */
  capability?: string
  /** Exactly what the pick wrote (dotted key -> value, null when removed). Absent on older backends. */
  written?: Record<string, unknown>
  /** Present (true) when a managed Nous row was selected but the Portal
   *  entitlement is missing — the row won't activate until the user signs
   *  in to Nous Portal. */
  needs_nous_auth?: boolean
  /** The managed feature key (e.g. "browser") when needs_nous_auth is set. */
  feature?: string
}

export function selectToolsetProvider(
  name: string,
  provider: string,
  capability?: 'search' | 'extract',
  profile?: ProfileScope
): Promise<SelectToolsetProviderResponse> {
  return window.hermesDesktop.api<SelectToolsetProviderResponse>({
    ...capabilityScoped(profile),
    path: `/api/tools/toolsets/${encodeURIComponent(name)}/provider`,
    method: 'PUT',
    body: capability ? { provider, capability } : { provider }
  })
}

export function runToolsetPostSetup(
  name: string,
  key: string,
  profile?: ProfileScope
): Promise<ActionResponse & { key: string }> {
  return window.hermesDesktop.api<ActionResponse & { key: string }>({
    ...capabilityScoped(profile),
    path: `/api/tools/toolsets/${encodeURIComponent(name)}/post-setup`,
    method: 'POST',
    body: { key }
  })
}

export function getTerminalBackends(profile?: ProfileScope): Promise<TerminalBackendsResponse> {
  return window.hermesDesktop.api<TerminalBackendsResponse>({
    ...capabilityScoped(profile),
    path: '/api/tools/terminal/backends'
  })
}

export function selectTerminalBackend(
  backend: string,
  profile?: ProfileScope
): Promise<{ ok: boolean; backend: string }> {
  return window.hermesDesktop.api<{ ok: boolean; backend: string }>({
    ...capabilityScoped(profile),
    path: '/api/tools/terminal/backend',
    method: 'PUT',
    body: { backend }
  })
}

export function getComputerUseStatus(profile?: ProfileScope): Promise<ComputerUseStatus> {
  return window.hermesDesktop.api<ComputerUseStatus>({
    ...capabilityScoped(profile),
    path: '/api/tools/computer-use/status'
  })
}

export function grantComputerUsePermissions(profile?: ProfileScope): Promise<ActionResponse> {
  return window.hermesDesktop.api<ActionResponse>({
    ...capabilityScoped(profile),
    path: '/api/tools/computer-use/permissions/grant',
    method: 'POST'
  })
}
