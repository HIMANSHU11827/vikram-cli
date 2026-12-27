import type { McpServerSummary } from '@/types/hermes'

import type { ProfileScope } from './client'
import { v2Fetch, vikramUnavailable } from '@/lib/vikram-client'

export interface McpToolAnnotations {
  destructiveHint?: boolean
  idempotentHint?: boolean
  openWorldHint?: boolean
  readOnlyHint?: boolean
}

export interface McpTestResult {
  ok: boolean
  error?: string
  /** `schema_chars` (converted registry-schema size, chars) is additive —
   *  older backends omit it and the cost overlay shows no token estimate. */
  tools: { annotations?: McpToolAnnotations; description: string; name: string; schema_chars?: number }[]
  /** Capability counts (absent on older backends / failed probes). */
  prompts?: number
  resources?: number
}

export interface McpOAuthFlow {
  flow_id: string
  server_name: string
  status: 'starting' | 'authorization_required' | 'approved' | 'error'
  authorization_url: string | null
  error: string | null
  tools?: { name: string; description: string }[]
}

/** Return cached live tools when connected (unless `refresh: true`), else connect, list tools, disconnect. */
export async function testMcpServer(
  name: string,
  profile?: ProfileScope,
  options?: { refresh?: boolean }
): Promise<McpTestResult> {
  void profile
  void options
  const res = await v2Fetch<{
    servers?: Array<{ name?: string; healthy?: boolean; tool_count?: number }>
  }>('/v2/mcp/pool').catch(() => ({ servers: [] }))
  const match = (Array.isArray(res?.servers) ? res.servers : []).find(s => s?.name === name)
  if (match?.healthy) {
    return { ok: true, tools: [] }
  }
  return { ok: false, error: 'MCP server is not connected', tools: [] }
}

export interface McpServerToolsFilterPayload {
  exclude?: string[]
  include?: string[]
}

/** Persist enabled/disabled state for both config and plugin MCP servers. */
export async function saveMcpServerEnabled(
  name: string,
  enabled: boolean,
  profile?: ProfileScope
): Promise<{ enabled: boolean; name: string; ok: boolean }> {
  void profile
  const res = await v2Fetch<{ ok: boolean }>('/v2/mcp/config/toggle', {
    method: 'POST',
    headers: { 'Content-Type': 'application/json' },
    body: JSON.stringify({ name, enabled })
  })
  return { enabled, name, ok: res.ok }
}

/** Persist per-server include/exclude tool filters for both config and plugin MCP servers. */
export function saveMcpServerTools(
  name: string,
  filter: McpServerToolsFilterPayload,
  profile?: ProfileScope
): Promise<{ name: string; ok: boolean; tools: McpServerToolsFilterPayload | null }> {
  void name
  void filter
  void profile
  vikramUnavailable('MCP tool filters')
}

/** Replace the whole `mcp_servers` map (the mcp.json editor's save). Unlike
 *  `saveHermesConfig`, this REPLACES rather than deep-merges, so deletes,
 *  re-enables (dropping `enabled: false`), and removed nested fields persist. */
export async function saveMcpServers(
  servers: Record<string, Record<string, unknown>>,
  profile?: ProfileScope
): Promise<{ ok: boolean }> {
  void profile
  const current = await v2Fetch<{ servers?: Array<{ name?: string }> }>('/v2/mcp/config').catch(() => ({
    servers: []
  }))
  const nextNames = new Set(Object.keys(servers))
  for (const existing of Array.isArray(current?.servers) ? current.servers : []) {
    const name = typeof existing?.name === 'string' ? existing.name : ''
    if (name && !nextNames.has(name)) {
      await v2Fetch('/v2/mcp/config/remove', {
        method: 'POST',
        headers: { 'Content-Type': 'application/json' },
        body: JSON.stringify({ name })
      })
    }
  }
  for (const [name, entry] of Object.entries(servers)) {
    await v2Fetch('/v2/mcp/config/save', {
      method: 'POST',
      headers: { 'Content-Type': 'application/json' },
      body: JSON.stringify({ input: { name, ...entry } })
    })
  }
  return { ok: true }
}

/** Capture the source before the first await. Every OAuth RPC, including
 *  cleanup after a foreground switch, belongs to this (connection, profile).
 *  Import the store lazily: it consumes the API barrel during initialization. */
export function mcpOAuthRpc(scope?: ProfileScope) {
  void scope

  return async <T>(action: 'start' | 'poll' | 'callback' | 'cancel', params: Record<string, unknown>): Promise<T> => {
    void action
    void params
    vikramUnavailable('MCP OAuth')
  }
}

// ---------------------------------------------------------------------------
// MCP servers — structured list / test / enable toggle / catalog (parity with
// `hermes mcp` and the dashboard MCP page). Raw JSON editing stays in
// config.yaml via saveHermesConfig.
// ---------------------------------------------------------------------------

export async function listMcpServers(): Promise<{ servers: McpServerSummary[] }> {
  const res = await v2Fetch<{ servers?: McpServerSummary[] }>('/v2/mcp/config')
  return { servers: Array.isArray(res?.servers) ? res.servers : [] }
}

export async function setMcpServerEnabled(name: string, enabled: boolean): Promise<{ ok: boolean }> {
  return v2Fetch<{ ok: boolean }>('/v2/mcp/config/toggle', {
    method: 'POST',
    headers: { 'Content-Type': 'application/json' },
    body: JSON.stringify({ name, enabled })
  })
}
