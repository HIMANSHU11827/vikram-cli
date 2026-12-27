import type { HermesApiRequest } from '@/global'

import type { UiPreferencesBridge, UiPreferencesSnapshot } from './ui-preferences/sync'

const PATH = '/api/ui-preferences'
const POLL_MS = 10_000

let bootSnapshot: null | UiPreferencesSnapshot = null
let unavailable = false

/** The serving host has no machine preferences store (Vikram gateway-v2): stop asking. */
export function markBrowserUiPreferencesUnavailable(): void {
  unavailable = true
}

export function setBrowserUiPreferencesBootSnapshot(snapshot: null | UiPreferencesSnapshot): void {
  bootSnapshot = snapshot
}

function takeBootSnapshot(): null | UiPreferencesSnapshot {
  const snapshot = bootSnapshot
  bootSnapshot = null

  return snapshot
}

/**
 * The Webapp's door to the serving machine's UI preferences store. The server
 * cannot push, so changes made by another device, origin or native Desktop on
 * that machine arrive by a cheap poll while this tab is visible, and at once
 * when the tab regains focus.
 */
export function createBrowserUiPreferences(
  api: <T>(request: HermesApiRequest) => Promise<T>,
  initialSnapshot: null | UiPreferencesSnapshot = takeBootSnapshot()
): UiPreferencesBridge {
  const onMissing = (error: unknown): never => {
    if ((error as { status?: number })?.status === 404) unavailable = true
    throw error
  }
  const read = () =>
    unavailable
      ? Promise.reject(new Error('ui-preferences unavailable'))
      : api<UiPreferencesSnapshot>({ path: PATH, timeoutMs: 10_000 }).catch(onMissing)

  return {
    ...(initialSnapshot ? { snapshot: initialSnapshot } : {}),
    read,
    write: payload =>
      unavailable
        ? Promise.reject(new Error('ui-preferences unavailable'))
        : api<UiPreferencesSnapshot>({ body: payload, method: 'PATCH', path: PATH, timeoutMs: 10_000 }).catch(onMissing),
    onChanged: callback => {
      const poll = () => {
        if (!unavailable && document.visibilityState === 'visible') {
          read().then(callback, () => undefined)
        }
      }

      const timer = window.setInterval(poll, POLL_MS)
      window.addEventListener('focus', poll)
      document.addEventListener('visibilitychange', poll)

      return () => {
        window.clearInterval(timer)
        window.removeEventListener('focus', poll)
        document.removeEventListener('visibilitychange', poll)
      }
    }
  }
}
