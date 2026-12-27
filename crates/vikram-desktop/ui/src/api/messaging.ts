import type {
  MessagingCatalogInstallResponse,
  MessagingPlatformInfo,
  MessagingPlatformsResponse,
  MessagingPlatformTestResponse,
  MessagingPlatformUpdate,
  PairingResponse,
  PairingUser,
  RelayLinkCode,
  RelayLinkCodeState,
  RelayLinksResponse,
  TelegramOnboardingApplyResponse,
  TelegramOnboardingStartResponse,
  TelegramOnboardingStatusResponse
} from '@/types/hermes'
import type {
  WebhookCreatePayload,
  WebhookCreateResponse,
  WebhookEnableResponse,
  WebhooksResponse
} from '@/types/webhooks'

import { type ProfileScope } from './client'
import { v2Fetch, vikramUnavailable } from '@/lib/vikram-client'

type V2PlatformRow = {
  [key: string]: unknown
  configured?: boolean
  description?: null | string
  docs_url?: null | string
  enabled?: boolean
  envKey?: string
  env_vars?: MessagingPlatformInfo['env_vars'] | null
  gateway_running?: boolean | null
  id?: string
  name?: string
}

type V2PlatformsReply = {
  available?: MessagingPlatformsResponse['available']
  platforms?: V2PlatformRow[] | null
}

/** The v2 list endpoint serves a lean summary per platform; the rich Messaging
 *  UI filters over `env_vars` and reads fields the summary omits. Fill the rich
 *  contract at the edge so an omitted/null field never reaches a render `.filter`. */
function mapV2Platform(row: V2PlatformRow): MessagingPlatformInfo {
  const id = String(row.id ?? '')
  const name = String(row.name ?? row.id ?? '')
  const configured = Boolean(row.configured)
  const enabled = Boolean(row.enabled)
  const envVars =
    Array.isArray(row.env_vars) && row.env_vars.length > 0
      ? row.env_vars
      : typeof row.envKey === 'string' && row.envKey.trim()
        ? [
            {
              name: row.envKey.trim(),
              label: `${name} Token`,
              description: `Credential stored in ${row.envKey.trim()}`,
              required: true,
              secret: true,
              is_set: configured,
              value: ''
            }
          ]
        : []
  return {
    ...row,
    configured,
    description: typeof row.description === 'string' ? row.description : '',
    docs_url: typeof row.docs_url === 'string' ? row.docs_url : '',
    enabled,
    env_vars: envVars,
    gateway_running: typeof row.gateway_running === 'boolean' ? row.gateway_running : true,
    id,
    name,
    state: configured ? (enabled ? 'connected' : 'configured') : 'not_configured'
  } as unknown as MessagingPlatformInfo
}

export async function getMessagingPlatforms(profile?: ProfileScope): Promise<MessagingPlatformsResponse> {
  void profile
  const result = await v2Fetch<V2PlatformsReply>('/v2/platforms')

  return {
    platforms: (Array.isArray(result?.platforms) ? result.platforms : []).map(mapV2Platform),
    available: Array.isArray(result?.available) ? result.available : []
  }
}

/** Install and enable catalog platform `name` into the profile (the catalog install every surface uses).
 *  A refusal resolves `ok: false` with the reason and the terminal command. */
export function installMessagingCatalogPlatform(
  name: string,
  profile?: ProfileScope
): Promise<MessagingCatalogInstallResponse> {
  void name
  void profile
  return Promise.resolve({
    ok: false,
    error: 'Catalog platform install is not available in Vikram'
  })
}

/** The running gateway's answer to a save: `applied` means it started, restarted or stopped the
 *  platform's adapter itself (`state` is that platform's live state); false means only a restart
 *  applies the change (`detail` says why when the gateway could not build the adapter). */
export interface MessagingLiveApply {
  applied: boolean
  detail?: string
  state?: null | string
}

/** `hot_served`: the change is live without a gateway restart (mirrors `live.applied`; older
 *  backends send only `hot_served`, for a multiplexed named profile). */
export interface MessagingPlatformUpdateResponse {
  hot_served?: boolean
  live?: MessagingLiveApply
  ok: boolean
  platform: string
}

export async function updateMessagingPlatform(
  platformId: string,
  body: MessagingPlatformUpdate,
  profile?: ProfileScope
): Promise<MessagingPlatformUpdateResponse> {
  void profile
  const envVars = (body as { env_vars?: Record<string, unknown> }).env_vars
  if (envVars && typeof envVars === 'object') {
    for (const [key, val] of Object.entries(envVars)) {
      const value = typeof val === 'string' ? val.trim() : ''
      if (!value) continue
      await v2Fetch('/v2/platforms/credential', {
        method: 'POST',
        headers: { 'Content-Type': 'application/json' },
        body: JSON.stringify({ id: platformId, key, value })
      })
    }
  }
  if (typeof body.enabled === 'boolean') {
    await v2Fetch('/v2/platforms/toggle', {
      method: 'POST',
      headers: { 'Content-Type': 'application/json' },
      body: JSON.stringify({ id: platformId, enabled: body.enabled })
    })
  }
  return {
    ok: true,
    platform: platformId,
    hot_served: true,
    live: {
      applied: true,
      state: body.enabled === false ? 'configured' : 'connected'
    }
  }
}

export async function testMessagingPlatform(
  platformId: string,
  profile?: ProfileScope
): Promise<MessagingPlatformTestResponse> {
  void profile
  const res = await getMessagingPlatforms()
  const row = res.platforms.find(p => p.id === platformId)
  const ok = Boolean(row?.configured)
  return {
    ok,
    platform: platformId,
    state: ok ? (row?.enabled ? 'connected' : 'configured') : 'not_configured',
    detail: ok ? 'Credential configured in Vikram' : 'Credential not set yet'
  } as unknown as MessagingPlatformTestResponse
}

// -- Team Gateway account links -----------------------------------------------
// A relay-fronted instance reaches Telegram/Discord/Slack only through the shared bot; these mint
// the one-time `/link <code>` that binds a chat account to this agent. The profile tag picks the
// backend (a profile may point at another host); the relay itself serves that gateway's own profile.

export function getRelayLinks(profile?: ProfileScope): Promise<RelayLinksResponse> {
  void profile
  return Promise.resolve({ platforms: [] })
}

export function requestRelayLink(platform: string, profile?: ProfileScope): Promise<RelayLinkCode> {
  void platform
  void profile
  vikramUnavailable('Relay links')
}

export function getRelayLinkState(code: string, profile?: ProfileScope): Promise<RelayLinkCodeState> {
  void code
  void profile
  vikramUnavailable('Relay link status')
}

export function unlinkRelayAccount(
  platform: string,
  platformUserId: string,
  profile?: ProfileScope
): Promise<{ unlinked: boolean }> {
  void platform
  void platformUserId
  void profile
  vikramUnavailable('Relay account unlink')
}

// -- Telegram QR onboarding ---------------------------------------------------
// Pairing state lives in the memory of the backend process that started it, so
// every call in one flow carries the SAME profile scope — the Electron router
// picks the backend from it, and a mismatched apply would 404 the pairing.

export function startTelegramOnboarding(
  botName?: string,
  profile?: ProfileScope
): Promise<TelegramOnboardingStartResponse> {
  void botName
  void profile
  vikramUnavailable('Telegram QR onboarding')
}

export function getTelegramOnboardingStatus(
  pairingId: string,
  profile?: ProfileScope
): Promise<TelegramOnboardingStatusResponse> {
  void pairingId
  void profile
  vikramUnavailable('Telegram QR onboarding')
}

export function applyTelegramOnboarding(
  pairingId: string,
  allowedUserIds: string[],
  profile?: ProfileScope
): Promise<TelegramOnboardingApplyResponse> {
  void pairingId
  void allowedUserIds
  void profile
  vikramUnavailable('Telegram QR onboarding')
}

export function cancelTelegramOnboarding(pairingId: string, profile?: ProfileScope): Promise<{ ok: boolean }> {
  void pairingId
  void profile
  vikramUnavailable('Telegram QR onboarding')
}

// -- Pairing (who may DM the bot) --------------------------------------------
// Unknown DMers get a one-time code and land in `pending` until an admin
// approves them. Approval grants on the row's `request_id`, never on the code:
// the code is the requester's proof that the channel is theirs and is never
// returned by the API, while an authenticated admin is only ever identifying
// a row they can already see.

export function getPairing(profile?: ProfileScope): Promise<PairingResponse> {
  void profile
  return Promise.resolve({ pending: [], approved: [] })
}

export function approvePairing(
  platform: string,
  requestId: string,
  profile?: ProfileScope
): Promise<{ ok: boolean; user: PairingUser }> {
  void platform
  void requestId
  void profile
  vikramUnavailable('Pairing')
}

export function revokePairing(platform: string, userId: string, profile?: ProfileScope): Promise<{ ok: boolean }> {
  void platform
  void userId
  void profile
  vikramUnavailable('Pairing')
}

// -- Webhooks (subscription CRUD) --------------------------------------------
// The webhook receiver is its own gateway platform; subscriptions live in a
// shared JSON store the CLI/dashboard also drive. Enable mutates config and
// best-effort restarts the gateway; subscription changes hot-reload.

/** `profile` = the backend owner this view captured at mount; omitted → the
 *  ambient request scope. Keyed explicitly so a view that survives an active
 *  profile switch keeps talking to the profile it belongs to (#71352). */
export function getWebhooks(profile?: ProfileScope): Promise<WebhooksResponse> {
  void profile
  return Promise.resolve({ base_url: '', enabled: false, subscriptions: [] })
}

export function enableWebhooks(profile?: ProfileScope): Promise<WebhookEnableResponse> {
  void profile
  vikramUnavailable('Webhooks')
}

export function createWebhook(body: WebhookCreatePayload, profile?: ProfileScope): Promise<WebhookCreateResponse> {
  void body
  void profile
  vikramUnavailable('Webhooks')
}

export function deleteWebhook(name: string, profile?: ProfileScope): Promise<{ ok: boolean }> {
  void name
  void profile
  vikramUnavailable('Webhooks')
}

export function setWebhookEnabled(
  name: string,
  enabled: boolean,
  profile?: ProfileScope
): Promise<{ enabled: boolean; name: string; ok: boolean }> {
  void name
  void enabled
  void profile
  vikramUnavailable('Webhooks')
}
