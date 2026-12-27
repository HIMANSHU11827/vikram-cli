import type {
  ActionResponse,
  ActionStatusResponse,
  AudioSpeakResponse,
  AudioSttLeaseResponse,
  AudioTranscriptionResponse,
  AudioTtsLeaseResponse,
  BackendUpdateCheckResponse,
  CancelUpdateResponse,
  CuratorStatusResponse,
  DebugShareResponse,
  ElevenLabsVoicesResponse,
  MemoryProviderConfig,
  MemoryProviderOAuthStatus,
  MemoryStatusResponse,
  UpdateActiveWorkResponse
} from '@/types/hermes'

import { normalizeMemoryStatus } from '@/lib/vikram-adapter'
import { v2Fetch, vikramUnavailable } from '@/lib/vikram-client'
import {
  type OwnerScope,
  type ProfileScope,
  type ResolvedOwner
} from './client'

export const AUDIO_SPEAK_MIN_REQUEST_TIMEOUT_MS = 180_000
export const AUDIO_SPEAK_MAX_REQUEST_TIMEOUT_MS = 600_000
const AUDIO_SPEAK_TIMEOUT_MS_PER_CHAR = 35

export function audioSpeakRequestTimeoutMs(text: string): number {
  const estimated = Math.max(
    AUDIO_SPEAK_MIN_REQUEST_TIMEOUT_MS,
    Math.ceil(String(text || '').length * AUDIO_SPEAK_TIMEOUT_MS_PER_CHAR)
  )

  return Math.min(AUDIO_SPEAK_MAX_REQUEST_TIMEOUT_MS, estimated)
}

export const AUDIO_TRANSCRIBE_MIN_REQUEST_TIMEOUT_MS = 180_000
export const AUDIO_TRANSCRIBE_MAX_REQUEST_TIMEOUT_MS = 600_000
// The transcribe payload is the base64 audio data URL itself, so its string
// length tracks clip size. ~0.1ms/char keeps short clips at the floor while
// letting multi-minute recordings scale toward the cap (a base64 char is
// ~0.75 bytes, so at 128kbps ≈ 21k chars/s of audio this budgets ~2s of
// timeout per 1s of audio before the cap clamps it).
const AUDIO_TRANSCRIBE_TIMEOUT_MS_PER_CHAR = 0.1

export function audioTranscribeRequestTimeoutMs(dataUrl: string): number {
  const estimated = Math.max(
    AUDIO_TRANSCRIBE_MIN_REQUEST_TIMEOUT_MS,
    Math.ceil(String(dataUrl || '').length * AUDIO_TRANSCRIBE_TIMEOUT_MS_PER_CHAR)
  )

  return Math.min(AUDIO_TRANSCRIBE_MAX_REQUEST_TIMEOUT_MS, estimated)
}

// surface=declared serves the curated desktop schema; the dashboard consumes the raw plugin schema.
export async function getMemoryProviderConfig(provider: string, profile?: ProfileScope): Promise<MemoryProviderConfig> {
  void profile
  return { docs_url: '', fields: [], label: provider, name: provider }
}

export function saveMemoryProviderConfig(
  provider: string,
  values: Record<string, string>,
  profile?: ProfileScope
): Promise<{ ok: boolean }> {
  void provider
  void values
  void profile
  vikramUnavailable('Memory provider configuration')
}

// Memory-provider OAuth connect (provider-keyed; 404s for providers without an
// OAuth flow). Profile-scoped: the grant lands in the active profile's config.
export function startMemoryProviderOAuth(provider: string, profile?: ProfileScope): Promise<MemoryProviderOAuthStatus> {
  void provider
  void profile
  vikramUnavailable('Memory provider OAuth')
}

export async function getMemoryProviderOAuthStatus(
  provider: string,
  profile?: ProfileScope
): Promise<MemoryProviderOAuthStatus> {
  void provider
  void profile
  return { auth: null, connected: false, detail: '', state: 'idle' }
}

// ---------------------------------------------------------------------------
// Memory data + curator (parity with `hermes memory` / `hermes curator`).
// ---------------------------------------------------------------------------

export async function getMemoryStatus(profile?: ProfileScope): Promise<MemoryStatusResponse> {
  void profile
  return normalizeMemoryStatus(await v2Fetch('/v2/memory'))
}

export function resetMemory(target: 'all' | 'memory' | 'user'): Promise<{ ok: boolean; deleted: string[] }> {
  void target
  vikramUnavailable('Resetting all memory')
}

export async function getCuratorStatus(): Promise<CuratorStatusResponse> {
  return {
    enabled: false,
    paused: false,
    interval_hours: null,
    last_run_at: null,
    min_idle_hours: null,
    stale_after_days: null,
    archive_after_days: null
  }
}

export function setCuratorPaused(paused: boolean): Promise<{ ok: boolean; paused: boolean }> {
  void paused
  vikramUnavailable('Skill curator')
}

export function runCurator(): Promise<ActionResponse> {
  vikramUnavailable('Skill curator')
}

export function restartGateway(profile?: ProfileScope): Promise<ActionResponse> {
  void profile
  vikramUnavailable('Gateway restart')
}

export function updateHermes(options?: {
  force?: boolean
  escalate?: boolean
  actionId?: string
  owner?: ResolvedOwner
}): Promise<ActionResponse> {
  void options
  vikramUnavailable('Hermes updates')
}

export async function getUpdateActiveWork(owner?: ResolvedOwner): Promise<UpdateActiveWorkResponse> {
  void owner
  return { active_work: [], count: 0 }
}

export function cancelHermesUpdate(
  options?: { owner?: ResolvedOwner; actionId?: string }
): Promise<CancelUpdateResponse> {
  void options
  vikramUnavailable('Hermes updates')
}

/** Query the connected backend's own update state. In remote mode this is the
 *  authoritative source for the backend's behind-count + "what's changed",
 *  distinct from the Electron client clone's git state. `passive` asks only an
 *  already-warm backend (main never dials, bootstraps or spawns for it);
 *  `timeoutMs` bounds the request for a caller the user is waiting on. */
export async function checkHermesUpdate(
  force = false,
  owner?: ResolvedOwner,
  { passive, timeoutMs }: { passive?: boolean; timeoutMs?: number } = {}
): Promise<BackendUpdateCheckResponse> {
  void force
  void owner
  void passive
  void timeoutMs
  return {
    install_method: 'vikram',
    current_version: '0.0.0',
    behind: null,
    update_available: false,
    can_apply: false,
    channel_selectable: false,
    update_command: null,
    message: null,
    commits: []
  }
}

/** Persist the connected source backend's update channel (`stable` | `canary` | `main`)
 *  in its root config.yaml and return a fresh forced update check against that channel. */
export function setHermesUpdateChannel(
  channel: 'stable' | 'canary' | 'main',
  owner?: ResolvedOwner
): Promise<BackendUpdateCheckResponse> {
  void channel
  void owner
  vikramUnavailable('Hermes updates')
}

export async function getActionStatus(
  name: string,
  lines = 200,
  profile?: ProfileScope,
  owner?: ResolvedOwner,
  actionId?: string
): Promise<ActionStatusResponse> {
  void lines
  void profile
  void owner
  void actionId
  return {
    exit_code: null,
    lines: [],
    name,
    pid: null,
    running: false
  }
}

/** `owner` = the recording's owner, resolved when the mic opened: the audio is
 *  decoded on the backend its STT warm-up targeted. Omitted → the active scope. */
export function transcribeAudio(
  dataUrl: string,
  mimeType?: string,
  owner?: ResolvedOwner
): Promise<AudioTranscriptionResponse> {
  void dataUrl
  void mimeType
  void owner
  vikramUnavailable('Voice transcription')
}

// `owner` = the speaking session's (connection, profile) — a Bot's own TTS
// voice on its own gateway; omitted halves → the active scope.
export function speakText(text: string, owner?: OwnerScope): Promise<AudioSpeakResponse> {
  void text
  void owner
  vikramUnavailable('Text-to-speech')
}

// Acquiring a lease pre-loads the configured TTS engine. For local engines
// that is a model load and, on a fresh install, a voice download — well past
// the default 15s Electron backend timeout.
export const AUDIO_TTS_LEASE_REQUEST_TIMEOUT_MS = 180_000

/**
 * Tell the backend a speech-output toggle flipped so it can warm the TTS engine
 * (`active: true`) or release it once no surface needs it (`active: false`).
 * `lease` names the toggle — `desktop:read-aloud`, `desktop:conversation`.
 */
/** `owner`: the agent whose engine the lease warms (a call's pinned agent); omitted, the active route. */
export async function setTtsLease(lease: string, active: boolean, owner?: ResolvedOwner): Promise<AudioTtsLeaseResponse> {
  void owner
  return { ok: false, lease, active, leases: null, action: 'noop' }
}

// Same cold-start class as TTS: acquiring a lease pre-loads the local STT
// model (first-use download + load), which on CPU-bound hosts can exceed the
// transcription floor on its own (issue #105955). The desktop acquires when
// the mic opens so the load happens while the user is still speaking.
export const AUDIO_STT_LEASE_REQUEST_TIMEOUT_MS = 180_000

/**
 * Tell the backend a voice-input session started (`active: true`) so it can
 * warm the STT engine, or ended (`active: false`), which the backend only
 * acknowledges: the model stays loaded.
 * `lease` names the session — `desktop:voice-input:<renderer>`. `owner` is
 * the voice operation's owner, resolved once when it started, so a queued call
 * is never re-routed by a later gateway/profile switch.
 */
export async function setSttLease(lease: string, active: boolean, owner: ResolvedOwner): Promise<AudioSttLeaseResponse> {
  void owner
  return { ok: false, lease, active, action: 'noop', warmed: false }
}

export async function getElevenLabsVoices(profile?: ProfileScope): Promise<ElevenLabsVoicesResponse> {
  void profile
  return { available: false, voices: [] }
}

// ---------------------------------------------------------------------------
// Maintenance operations (parity with `hermes doctor` / `hermes security
// audit` / `hermes backup` / `hermes debug share` and the dashboard System
// page). All except debug share are spawn-based background actions tailed via
// getActionStatus().
//
// Every one carries the ambient profile: Electron pins the whole /api/ops
// family to the shared primary backend (connection-config's
// LOCAL_PRIMARY_SCOPED_ROUTES), so an unprofiled call acts on that backend's
// LAUNCH profile — and debug share uploads a home's logs and config.
// ---------------------------------------------------------------------------

export function runDoctor(): Promise<ActionResponse> {
  vikramUnavailable('Hermes doctor')
}

export function runSecurityAudit(): Promise<ActionResponse> {
  vikramUnavailable('Security audit')
}

export function runBackup(): Promise<ActionResponse & { archive?: string }> {
  vikramUnavailable('Backup')
}

// `owner` is resolved before the consent dialog opens: profile shortcuts stay
// live behind it, so the ambient scope at upload time may be another profile.
export function runDebugShare(owner: ResolvedOwner): Promise<DebugShareResponse> {
  void owner
  vikramUnavailable('Debug share')
}

// A backend from before the private debug share knows only the public-paste `consent` field, so it
// refuses `nous_consent` with this 400. Nothing was uploaded; the fix is updating Hermes on that
// machine, not retrying. The current backend's own refusal names `nous_consent` and is not this.
export function isPreNousDebugShareRefusal(error: unknown): boolean {
  const message = error instanceof Error ? error.message : String(error ?? '')

  return /\b400\b/.test(message) && message.includes('(consent: true)') && !message.includes('nous_consent')
}
