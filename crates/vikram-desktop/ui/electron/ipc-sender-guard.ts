// Central provenance check for renderer → main IPC.
//
// Every BrowserWindow carries the preload bridge, so a document that is not the
// app's own entry page (a navigated external origin, a data: error page, a
// subframe) must not be able to invoke privileged handlers. Installing this
// guard once before handler registration covers `handle` and `on` in main.ts
// and in every register* module without editing each channel individually.

import { type AppEntry, isAppEntryUrl } from './app-entry-navigation'

export interface IpcSenderFrameLike {
  url?: string
}

export interface IpcSenderEventLike {
  sender?: { mainFrame?: unknown } | null
  senderFrame?: IpcSenderFrameLike | null
}

/** True only for the main frame of a document that is the app entry page. */
export function isTrustedAppEntrySender(event: IpcSenderEventLike, entry: AppEntry): boolean {
  const frame = event.senderFrame
  if (!frame || typeof frame.url !== 'string') {
    return false
  }
  if (!event.sender || event.sender.mainFrame !== frame) {
    return false
  }
  return isAppEntryUrl(frame.url, entry)
}

type Listener = (...args: any[]) => unknown

export interface GuardableIpcMain {
  handle(channel: string, listener: Listener): void
  on(channel: string, listener: Listener): unknown
  removeHandler(channel: string): void
  removeListener(channel: string, listener: Listener): unknown
  off?(channel: string, listener: Listener): unknown
}

/**
 * Wraps `handle`/`on` (and the matching removal methods) on `ipc` so listeners
 * only run for senders accepted by `isTrusted`. Must be called before any
 * handler or listener is registered.
 */
export function installIpcSenderGuard(
  ipc: GuardableIpcMain,
  isTrusted: (event: IpcSenderEventLike) => boolean
): void {
  const originalHandle = ipc.handle.bind(ipc)
  const originalOn = ipc.on.bind(ipc)
  const originalRemoveHandler = ipc.removeHandler.bind(ipc)
  const originalRemoveListener = ipc.removeListener.bind(ipc)
  const hasOff = typeof ipc.off === 'function'
  const warned = new Set<string>()
  const listenerWrappers = new Map<string, Map<Listener, Listener>>()

  const warnOnce = (channel: string, event: IpcSenderEventLike, mode: 'invoke' | 'send') => {
    const url = typeof event.senderFrame?.url === 'string' ? event.senderFrame.url : '<no frame>'
    const key = `${mode}:${channel}:${url}`
    if (warned.has(key)) {
      return
    }
    warned.add(key)
    console.warn(`[ipc] blocked ${mode} on ${channel} from untrusted document: ${url}`)
  }

  const guarded = (channel: string, listener: Listener, mode: 'invoke' | 'send'): Listener =>
    function (this: unknown, event: IpcSenderEventLike, ...args: unknown[]) {
      if (!isTrusted(event)) {
        warnOnce(channel, event, mode)
        if (mode === 'invoke') {
          throw new Error(`IPC ${channel} refused: untrusted sender`)
        }
        return undefined
      }
      return listener.apply(this, [event, ...args])
    }

  ipc.handle = (channel: string, listener: Listener) => {
    originalHandle(channel, guarded(channel, listener, 'invoke'))
  }

  ipc.removeHandler = (channel: string) => {
    listenerWrappers.delete(channel)
    originalRemoveHandler(channel)
  }

  ipc.on = (channel: string, listener: Listener) => {
    const wrapper = guarded(channel, listener, 'send')
    let byOriginal = listenerWrappers.get(channel)
    if (!byOriginal) {
      byOriginal = new Map()
      listenerWrappers.set(channel, byOriginal)
    }
    byOriginal.set(listener, wrapper)
    return originalOn(channel, wrapper)
  }

  const removeListener = (channel: string, listener: Listener) => {
    const byOriginal = listenerWrappers.get(channel)
    const wrapper = byOriginal?.get(listener)
    if (wrapper) {
      byOriginal!.delete(listener)
      if (byOriginal!.size === 0) {
        listenerWrappers.delete(channel)
      }
      return originalRemoveListener(channel, wrapper)
    }
    return originalRemoveListener(channel, listener)
  }

  ipc.removeListener = removeListener
  // `off` is an alias for `removeListener`; keep it so when the wrapper that
  // was actually registered is removed, the original callback works too.
  if (hasOff) {
    ipc.off = removeListener
  }
}
