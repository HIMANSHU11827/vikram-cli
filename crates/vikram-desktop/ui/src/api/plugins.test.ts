// @vitest-environment jsdom
import { afterEach, describe, expect, it, vi } from 'vitest'

import { setApiRequestConnection, setApiRequestProfile } from '@/hermes'

import { activeConnection, pluginRest, pluginSocket, setPluginRequestOwner } from './plugins'

// desktop.getConnection/getConnectionFor are IPC round-trips into the main
// process with no timeout of their own (#93454). A wedged main-process
// round-trip must reject instead of hanging pluginSocket's connect() forever.
describe('activeConnection connection timeout (#93454)', () => {
  afterEach(() => {
    setApiRequestConnection(null)
    setApiRequestProfile(null)
    Reflect.deleteProperty(window, 'hermesDesktop')
    vi.useRealTimers()
  })

  it('rejects instead of hanging forever when getConnection() wedges', async () => {
    vi.useFakeTimers()
    setApiRequestProfile('coder')
    Object.defineProperty(window, 'hermesDesktop', {
      configurable: true,
      value: { getConnection: vi.fn(() => new Promise(() => undefined)) }
    })

    const pending = expect(activeConnection()).rejects.toThrow('Timed out connecting to profile "coder"')

    await vi.advanceTimersByTimeAsync(20_000)
    await pending
  })

  it('rejects instead of hanging forever when getConnectionFor() wedges', async () => {
    vi.useFakeTimers()
    setApiRequestConnection('gw-tailscale')
    setApiRequestProfile('research')
    Object.defineProperty(window, 'hermesDesktop', {
      configurable: true,
      value: {
        getConnection: vi.fn(() => new Promise(() => undefined)),
        getConnectionFor: vi.fn(() => new Promise(() => undefined))
      }
    })

    const pending = expect(activeConnection()).rejects.toThrow('Timed out connecting to profile "research"')

    await vi.advanceTimersByTimeAsync(20_000)
    await pending
  })
})

// Vikram gateway-v2 exposes no per-plugin REST or WebSocket namespace. Both
// doors must fail visibly / no-op instead of dialing `/api/plugins/<id>`.
describe('plugin bridges on Vikram v2', () => {
  afterEach(() => {
    setPluginRequestOwner(null)
    Reflect.deleteProperty(window, 'hermesDesktop')
    vi.unstubAllGlobals()
  })

  it('pluginSocket returns a no-op dispose without dialing a socket or minting a URL', () => {
    const getPluginWsUrl = vi.fn()
    Object.defineProperty(window, 'hermesDesktop', { configurable: true, value: { getPluginWsUrl } })
    const WebSocketSpy = vi.fn()
    vi.stubGlobal('WebSocket', WebSocketSpy)

    const dispose = pluginSocket('kanban', '/events', () => undefined)
    expect(typeof dispose).toBe('function')
    dispose()
    expect(WebSocketSpy).not.toHaveBeenCalled()
    expect(getPluginWsUrl).not.toHaveBeenCalled()
  })

  it('pluginSocket rejects path traversal', () => {
    expect(() => pluginSocket('kanban', '/../admin', () => undefined)).toThrow('illegal path traversal')
  })

  it('pluginRest rejects with a visible not-available error instead of dialing /api/plugins', async () => {
    const api = vi.fn()
    Object.defineProperty(window, 'hermesDesktop', { configurable: true, value: { api } })

    await expect(pluginRest('kanban', '/board')).rejects.toThrow('Plugin REST bridge is not available in Vikram')
    expect(api).not.toHaveBeenCalled()
  })

  it('pluginRest rejects path traversal', async () => {
    await expect(pluginRest('kanban', '/../admin')).rejects.toThrow('illegal path traversal')
  })
})
