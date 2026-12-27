import type { ReadableAtom } from 'nanostores'

import type { HermesConnection } from '@/global'
import { vikramUnavailable } from '@/lib/vikram-client'
import { RECONNECT_ATTEMPT_TIMEOUT_MS, withTimeout } from '@/lib/with-timeout'

import { getApiRequestConnection, getApiRequestProfile, type OwnerScope } from './client'

/** The (connection, profile) a plugin's backend call goes to. */
interface PluginRequestScope {
  connectionId: null | string
  profile: null | string
}

// The agent a plugin is used for (`$focusedAgentOwner`), pushed from store/focused-agent — the same
// no-store-import seam as setSessionOwnerResolver. Unset (no store loaded), calls ride the ambient scope.
let $pluginOwner: null | ReadableAtom<null | OwnerScope> = null

export function setPluginRequestOwner(owner: null | ReadableAtom<null | OwnerScope>): void {
  $pluginOwner = owner
}

/** The agent the plugin is used for when known, else the window's ambient scope. */
function pluginRequestScope(): PluginRequestScope {
  const owner = $pluginOwner?.get()

  return {
    connectionId: owner?.connectionId || getApiRequestConnection(),
    profile: owner?.profile || getApiRequestProfile()
  }
}

/** Resolve the ACTIVE backend's connection descriptor, (connectionId,
 *  profile)-scoped — mirroring how store/profile resolves $connection: a
 *  registry agent's descriptor comes from getConnectionFor (its SOURCE
 *  connection), everything else from the profile-keyed local pool. The
 *  getConnectionFor bridge is optional (older Desktop mains); without it the
 *  profile-scoped pool lookup is the best available answer.
 *
 *  Exported for tests. */
export async function activeConnection(scope: PluginRequestScope = pluginRequestScope()): Promise<HermesConnection> {
  const getConnectionFor = window.hermesDesktop.getConnectionFor
  const { connectionId, profile } = scope

  if (connectionId && getConnectionFor) {
    return withTimeout(
      getConnectionFor({ connectionId, profile }),
      RECONNECT_ATTEMPT_TIMEOUT_MS,
      `Timed out connecting to profile "${profile}"`
    )
  }

  return withTimeout(
    window.hermesDesktop.getConnection(profile),
    RECONNECT_ATTEMPT_TIMEOUT_MS,
    `Timed out connecting to profile "${profile}"`
  )
}

/** Options for a plugin REST call — mirrors the app's own `hermesDesktop.api`
 *  shape, minus the path (which is namespace-derived). */
export interface PluginRestOptions {
  method?: string
  body?: unknown
  /** Single-file multipart upload (see HermesApiRequest.upload). */
  upload?: { filename: string; contentType?: string; bytes: ArrayBuffer }
  timeoutMs?: number
}

// Normalize `path` to a leading-slash suffix relative to `/api/plugins/<id>`.
// The namespace is the boundary — reject `..` so a relative segment can't
// normalize out into another plugin's API or a core route. Check the path
// portion only (before any query/hash).
function pluginPathSuffix(caller: string, path: string): string {
  const suffix = path.startsWith('/') ? path : `/${path}`

  if (suffix.split(/[?#]/, 1)[0].split('/').includes('..')) {
    throw new Error(`${caller}: illegal path traversal in "${path}"`)
  }

  return suffix
}

/** The plugin REST door. Vikram gateway-v2 exposes no per-plugin REST namespace
 *  under `/v2`, so this fails visibly instead of dialing `/api/plugins/<id>`. */
export async function pluginRest<T>(pluginId: string, path: string, opts: PluginRestOptions = {}): Promise<T> {
  void pluginId
  void opts
  pluginPathSuffix('pluginRest', path)
  return vikramUnavailable('Plugin REST bridge')
}

/** The plugin WebSocket door. Vikram has no per-plugin WebSocket bridge; return
 *  a no-op dispose so consumers stay on their polling fallback. */
export function pluginSocket(pluginId: string, path: string, onMessage: (data: unknown) => void): () => void {
  void pluginId
  void onMessage
  pluginPathSuffix('pluginSocket', path)
  return () => {}
}
