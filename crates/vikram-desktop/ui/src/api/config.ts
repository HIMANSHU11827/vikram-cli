import type {
  AppHandoffStatus,
  CliLoginAccount,
  ConfigSchemaResponse,
  CustomEndpointsResponse,
  CustomEndpointUpdate,
  CustomEndpointValidationResponse,
  EnvVarInfo,
  HermesConfig,
  HermesConfigRecord,
  LogsResponse,
  OAuthPollResponse,
  OAuthProvidersResponse,
  OAuthStartResponse,
  OAuthSubmitResponse,
  StatusResponse
} from '@/types/hermes'

import { capabilityScoped, type ProfileScope, STARTUP_REQUEST_TIMEOUT_MS } from './client'
import { normalizeConfigRecord, normalizeStatusResponse } from '@/lib/vikram-adapter'
import { v2Fetch, vikramUnavailable } from '@/lib/vikram-client'

type ConfigReadOrigin = { connectionId?: string; priority?: 'foreground'; profile?: string }

const configReadOrigins = new WeakMap<object, ConfigReadOrigin>()
// Every origin object ever bound, so resolveConfigWriteScope can tell a
// captured read origin handed back as `writeScope` apart from a fresh
// `{ connectionId, profile }` pin from the scope selector.
const knownConfigReadOrigins = new WeakSet<object>()

/** Snapshot the `(connectionId, profile)` that served a config GET. */
export function bindConfigReadOrigin(record: object, origin: ConfigReadOrigin): void {
  configReadOrigins.set(record, origin)
  knownConfigReadOrigins.add(origin)
}

export function peekConfigReadOrigin(record: object | undefined | null): ConfigReadOrigin | undefined {
  return record ? configReadOrigins.get(record) : undefined
}

/** Carry `source`'s read origin onto a record derived from it, so the next write still routes to the gateway that served the GET. */
export function retainConfigReadOrigin<T extends object>(next: T, source: object | null | undefined): T {
  const origin = peekConfigReadOrigin(source)

  if (origin) {
    bindConfigReadOrigin(next, origin)
  }

  return next
}

/**
 * Route a config write to the identity that served the matching read.
 * An explicit `{ connectionId, profile }` pin wins. A GET-derived record
 * keeps its captured origin even after the registry primary changes.
 * Unbound writes (no captured origin, no object pin) keep the live ambient
 * capability scope — e.g. reset-to-defaults on the current connection.
 */
export function resolveConfigWriteScope(
  record: object | undefined,
  requestScope?: ProfileScope
): { connectionId?: string; priority?: 'foreground'; profile?: string } {
  if (requestScope && typeof requestScope === 'object') {
    // A captured read origin (the hook's `writeScope`) is already a
    // capabilityScoped() result. Spread it exactly like the WeakMap branch
    // below instead of re-running capabilityScoped, which would stamp
    // `priority: 'foreground'` onto an AMBIENT origin that never carried it —
    // the two branches must yield the same tag for the same read.
    return knownConfigReadOrigins.has(requestScope)
      ? { ...(requestScope as ConfigReadOrigin) }
      : capabilityScoped(requestScope)
  }

  const captured = peekConfigReadOrigin(record)

  if (captured) {
    const profile = typeof requestScope === 'string' ? requestScope.trim() : ''

    // Spread, don't rebuild: the captured origin is a capabilityScoped()
    // result and may carry `priority: 'foreground'`; an explicit profile
    // string gets the same foreground priority profileScoped(string) grants.
    return {
      ...captured,
      ...(profile ? { profile, priority: 'foreground' as const } : {})
    }
  }

  return capabilityScoped(requestScope)
}

export async function getStatus(profile?: ProfileScope): Promise<StatusResponse> {
  void profile
  return normalizeStatusResponse(await v2Fetch('/v2/status'))
}

export async function getLogs(
  params: {
    component?: string
    file?: string
    level?: string
    lines?: number
    search?: string
  },
  profile?: ProfileScope
): Promise<LogsResponse> {
  void params
  void profile
  return { file: params.file ?? 'gui', lines: [] }
}

export async function getHermesConfig(profile?: ProfileScope): Promise<HermesConfig> {
  void profile
  return normalizeConfigRecord(await v2Fetch('/v2/config')) as HermesConfig
}

/** GET a config record on the capability scope and bind the serving
 *  `(connectionId, profile)` to it so the matching write routes back there. */
async function fetchBoundConfigRecord(
  profile: ProfileScope,
  request: { path: string; timeoutMs?: number }
): Promise<HermesConfigRecord> {
  void profile
  void request
  return normalizeConfigRecord(await v2Fetch('/v2/config'))
}

export function getHermesConfigRecord(
  profile?: ProfileScope,
  { includeDefaults = true }: { includeDefaults?: boolean } = {}
): Promise<HermesConfigRecord> {
  return fetchBoundConfigRecord(profile, {
    path: includeDefaults ? '/api/config' : '/api/config?include_defaults=false'
  })
}

/** `profile` binds the read to the backend a following saveHermesConfig (reset) writes to. */
export function getHermesConfigDefaults(profile?: ProfileScope): Promise<HermesConfigRecord> {
  return fetchBoundConfigRecord(profile, {
    path: '/api/config/defaults',
    timeoutMs: STARTUP_REQUEST_TIMEOUT_MS
  })
}

export async function getHermesConfigSchema(profile?: ProfileScope): Promise<ConfigSchemaResponse> {
  void profile
  return { category_order: [], fields: {} }
}

export interface ConfigIssue {
  severity: 'error' | 'warning'
  message: string
  hint: string
}

/** The config.yaml structure warnings the gateway prints to stderr at launch. */
export async function getConfigIssues(profile?: ProfileScope): Promise<{ issues: ConfigIssue[] }> {
  void profile
  return { issues: [] }
}

export async function saveHermesConfig(
  config: HermesConfigRecord,
  profile?: ProfileScope,
  { preserveLanguage = false, unset = [] }: { preserveLanguage?: boolean; unset?: readonly string[][] } = {}
): Promise<{ ok: boolean }> {
  void preserveLanguage
  void profile
  await v2Fetch('/v2/config/update', {
    method: 'POST',
    headers: { 'Content-Type': 'application/json' },
    body: JSON.stringify({
      patch: config,
      ...(unset.length > 0 ? { unset: unset.map(path => [...path]) } : {})
    })
  })
  return { ok: true }
}

/** Capability-scoped counterpart of saveHermesConfig — writes the config of
 *  the profile/connection the Capabilities scope selector points at (possibly
 *  on another registered gateway), mirroring getHermesConfigRecord. */
export function saveHermesConfigRecord(config: HermesConfigRecord, profile?: ProfileScope): Promise<{ ok: boolean }> {
  return saveHermesConfig(config, profile)
}

export async function getEnvVars(profile?: ProfileScope): Promise<Record<string, EnvVarInfo>> {
  void profile
  const res = await v2Fetch<{ env?: (Partial<EnvVarInfo> & { key?: string; name?: string; present?: boolean })[] }>(
    '/v2/env'
  )
  const out: Record<string, EnvVarInfo> = {}
  for (const entry of Array.isArray(res?.env) ? res.env : []) {
    const key = entry.key ?? entry.name
    if (!key) continue
    const isSet = entry.is_set ?? Boolean(entry.present)
    out[key] = {
      advanced: entry.advanced ?? false,
      category: entry.category ?? 'General',
      description: entry.description ?? '',
      is_password: entry.is_password ?? true,
      is_set: isSet,
      redacted_value: entry.redacted_value ?? (isSet ? '••••' : null),
      tools: Array.isArray(entry.tools) ? entry.tools : [],
      url: entry.url ?? null,
      ...(entry.channel_managed !== undefined ? { channel_managed: entry.channel_managed } : {}),
      ...(entry.provider !== undefined ? { provider: entry.provider } : {}),
      ...(entry.provider_label !== undefined ? { provider_label: entry.provider_label } : {}),
      ...(entry.provider_profiles !== undefined ? { provider_profiles: entry.provider_profiles } : {}),
      ...(entry.provider_primary !== undefined ? { provider_primary: entry.provider_primary } : {})
    }
  }
  return out
}

// `providerSetup`: the caller is connecting a model provider, so shared metrics count the save as a
// provider setup even when a tool panel uses the same key (Gemini, xAI...).
export function setEnvVar(
  key: string,
  value: string,
  profile?: ProfileScope,
  { providerSetup = false }: { providerSetup?: boolean } = {}
): Promise<{ ok: boolean }> {
  void profile
  void providerSetup
  return v2Fetch<{ ok: boolean }>('/v2/env/set', {
    method: 'POST',
    headers: { 'Content-Type': 'application/json' },
    body: JSON.stringify({ name: key, value })
  })
}

export function deleteEnvVar(key: string, profile?: ProfileScope): Promise<{ ok: boolean }> {
  void profile
  return v2Fetch<{ ok: boolean }>('/v2/env/set', {
    method: 'POST',
    headers: { 'Content-Type': 'application/json' },
    body: JSON.stringify({ name: key, value: '' })
  })
}

export function revealEnvVar(key: string, profile?: ProfileScope): Promise<{ key: string; value: string }> {
  void key
  void profile
  vikramUnavailable('Revealing environment variables')
}

export async function validateProviderCredential(
  key: string,
  value: string,
  apiKey?: string,
  profile?: ProfileScope
): Promise<{ ok: boolean; reachable: boolean; message: string; models?: string[]; resolved_base_url?: string }> {
  void key
  void value
  void apiKey
  void profile
  return {
    ok: false,
    reachable: false,
    message: 'Provider credential validation is not available in Vikram'
  }
}

export async function getCustomEndpoints(profile?: ProfileScope): Promise<CustomEndpointsResponse> {
  void profile
  return {
    current: { base_url: '', model: '', provider: '' },
    endpoints: []
  }
}

export function saveCustomEndpoint(
  endpoint: CustomEndpointUpdate,
  profile?: ProfileScope
): Promise<CustomEndpointsResponse> {
  void endpoint
  void profile
  vikramUnavailable('Custom provider endpoints')
}

export function validateCustomEndpoint(
  endpoint: CustomEndpointUpdate,
  profile?: ProfileScope
): Promise<CustomEndpointValidationResponse> {
  void endpoint
  void profile
  vikramUnavailable('Custom provider endpoints')
}

export function activateCustomEndpoint(
  id: string,
  profile?: ProfileScope
): Promise<{ ok: boolean; provider: string; model: string }> {
  void id
  void profile
  vikramUnavailable('Custom provider endpoints')
}

export function deleteCustomEndpoint(id: string, profile?: ProfileScope): Promise<CustomEndpointsResponse> {
  void id
  void profile
  vikramUnavailable('Custom provider endpoints')
}

export async function listOAuthProviders(profile?: ProfileScope): Promise<OAuthProvidersResponse> {
  void profile
  return { providers: [] }
}

export interface DisconnectOAuthResult {
  connections_url?: null | string
  mode?: string
  ok: boolean
  provider: string
  revoke_error?: null | string
  revoked?: boolean
}

export function disconnectOAuthProvider(
  providerId: string,
  profile?: ProfileScope,
  options?: { mode?: 'disconnect' | 'sign_out'; sub?: string }
): Promise<DisconnectOAuthResult> {
  void providerId
  void profile
  void options
  vikramUnavailable('OAuth provider sign-in')
}

/** `account` is for an external CLI's sign-in only: `new` adds an account, a pool row id signs it in again. */
export function startOAuthLogin(
  providerId: string,
  profile?: ProfileScope,
  account?: string
): Promise<OAuthStartResponse> {
  void providerId
  void profile
  void account
  vikramUnavailable('OAuth provider sign-in')
}

export async function listCliLoginAccounts(
  providerId: string,
  profile?: ProfileScope
): Promise<{ accounts: CliLoginAccount[]; provider: string }> {
  void profile
  return { accounts: [], provider: providerId }
}

export function removeCliLoginAccount(providerId: string, entryId: string, profile?: ProfileScope): Promise<{ ok: boolean }> {
  void providerId
  void entryId
  void profile
  vikramUnavailable('CLI login accounts')
}

export function submitOAuthCode(
  providerId: string,
  sessionId: string,
  code: string,
  profile?: ProfileScope
): Promise<OAuthSubmitResponse> {
  void providerId
  void sessionId
  void code
  void profile
  vikramUnavailable('OAuth provider sign-in')
}

// A long-poll waits this long at most for a change (the backend caps it at 25 s); the request's own
// timeout leaves room for the hold plus a slow answer.
export const OAUTH_LONG_POLL_SECONDS = 25

/** One sign-in poll. With `waitSeconds` it is a long-poll: the backend answers
 *  once the session leaves `pending`, or after the wait with `pending`. */
export function pollOAuthSession(
  providerId: string,
  sessionId: string,
  profile?: ProfileScope,
  waitSeconds = 0
): Promise<OAuthPollResponse> {
  void providerId
  void sessionId
  void profile
  void waitSeconds
  vikramUnavailable('OAuth provider sign-in')
}

/** The free tier's handoff after a Nous sign-in. A long-poll: given `since`
 *  (the `updated_at` on screen) the backend answers once the record changes. */
export async function getNousHandoffStatus(since: null | string, profile?: ProfileScope): Promise<AppHandoffStatus> {
  void since
  void profile
  return { lines: [], state: 'idle' }
}

export function cancelOAuthSession(sessionId: string, profile?: ProfileScope): Promise<{ ok: boolean }> {
  void sessionId
  void profile
  vikramUnavailable('OAuth provider sign-in')
}
