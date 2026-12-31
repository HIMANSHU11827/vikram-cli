import { EventEmitter } from 'node:events'
import path from 'node:path'

import { afterEach, describe, expect, it, vi } from 'vitest'

import { isTrustedAppEntrySender, installIpcSenderGuard, type IpcSenderEventLike } from './ipc-sender-guard'

const entry = {
  rendererIndexes: [path.resolve('/app/dist/index.html')]
}

const devEntry = {
  devServer: 'http://localhost:5174',
  rendererIndexes: [path.resolve('/app/dist/index.html')]
}

function trustedEvent(): IpcSenderEventLike {
  const frame = { url: 'file:///app/dist/index.html?win=overlay#/' }
  return { sender: { mainFrame: frame }, senderFrame: frame }
}

class FakeIpc {
  readonly handlers = new Map<string, (...args: any[]) => any>()
  private readonly emitter = new EventEmitter()

  handle(channel: string, listener: (...args: any[]) => any) {
    if (this.handlers.has(channel)) {
      throw new Error(`second handler for ${channel}`)
    }
    this.handlers.set(channel, listener)
  }

  removeHandler(channel: string) {
    this.handlers.delete(channel)
  }

  on(channel: string, listener: (...args: any[]) => any) {
    this.emitter.on(channel, listener)
    return this
  }

  removeListener(channel: string, listener: (...args: any[]) => any) {
    this.emitter.removeListener(channel, listener)
    return this
  }

  off(channel: string, listener: (...args: any[]) => any) {
    return this.removeListener(channel, listener)
  }

  emit(channel: string, event: IpcSenderEventLike, ...args: unknown[]) {
    this.emitter.emit(channel, event, ...args)
  }

  invoke(channel: string, event: IpcSenderEventLike, ...args: unknown[]) {
    return this.handlers.get(channel)!(event, ...args)
  }

  listenerCount(channel: string) {
    return this.emitter.listenerCount(channel)
  }
}

afterEach(() => {
  vi.restoreAllMocks()
})

describe('isTrustedAppEntrySender', () => {
  it('accepts the packaged entry document and its windows', () => {
    expect(isTrustedAppEntrySender(trustedEvent(), entry)).toBe(true)
    const quick = { url: 'file:///app/dist/index.html?win=quick#/chat' }
    expect(isTrustedAppEntrySender({ sender: { mainFrame: quick }, senderFrame: quick }, entry)).toBe(true)
  })

  it('accepts the dev server origin in dev mode', () => {
    const frame = { url: 'http://localhost:5174/src/main.tsx' }
    expect(isTrustedAppEntrySender({ sender: { mainFrame: frame }, senderFrame: frame }, devEntry)).toBe(true)
    expect(isTrustedAppEntrySender({ sender: { mainFrame: frame }, senderFrame: frame }, entry)).toBe(false)
  })

  it('rejects other file documents, external origins, data: pages and subframes', () => {
    for (const url of [
      'file:///etc/passwd',
      'file:///app/dist/other.html',
      'https://example.com/',
      'http://localhost:5174.evil.example/',
      'data:text/html,hi',
      'about:blank'
    ]) {
      const frame = { url }
      expect(isTrustedAppEntrySender({ sender: { mainFrame: frame }, senderFrame: frame }, entry)).toBe(false)
    }

    const main = { url: 'file:///app/dist/index.html' }
    const subframe = { url: 'file:///app/dist/index.html' }
    expect(isTrustedAppEntrySender({ sender: { mainFrame: main }, senderFrame: subframe }, entry)).toBe(false)
    expect(isTrustedAppEntrySender({ senderFrame: main }, entry)).toBe(false)
    expect(isTrustedAppEntrySender({ sender: { mainFrame: main } }, entry)).toBe(false)
  })
})

describe('installIpcSenderGuard', () => {
  function setup() {
    const ipc = new FakeIpc()
    const warn = vi.spyOn(console, 'warn').mockImplementation(() => {})
    installIpcSenderGuard(ipc, event => isTrustedAppEntrySender(event, entry))
    return { ipc, warn }
  }

  it('runs handle listeners for the app entry and rejects everything else', () => {
    const { ipc, warn } = setup()
    const listener = vi.fn((_event, a: number, b: number) => a + b)
    ipc.handle('hermes:sum', listener)

    expect(ipc.invoke('hermes:sum', trustedEvent(), 2, 3)).toBe(5)
    expect(listener).toHaveBeenCalledTimes(1)

    const evilFrame = { url: 'https://evil.example/' }
    expect(() =>
      ipc.invoke('hermes:sum', { sender: { mainFrame: evilFrame }, senderFrame: evilFrame }, 1, 2)
    ).toThrow(/refused: untrusted sender/)
    expect(() =>
      ipc.invoke(
        'hermes:sum',
        { sender: { mainFrame: evilFrame }, senderFrame: evilFrame },
        1,
        2
      )
    ).toThrow(/refused: untrusted sender/)
    expect(listener).toHaveBeenCalledTimes(1)
    // Repeated rejections from the same document do not spam the log.
    expect(warn).toHaveBeenCalledTimes(1)
  })

  it('drops on listeners from untrusted senders but delivers trusted ones', () => {
    const { ipc } = setup()
    const listener = vi.fn()
    ipc.on('hermes:event', listener)

    ipc.emit('hermes:event', trustedEvent(), 'ok')
    const evilFrame = { url: 'data:text/html,hi' }
    ipc.emit('hermes:event', { sender: { mainFrame: evilFrame }, senderFrame: evilFrame }, 'no')

    expect(listener).toHaveBeenCalledTimes(1)
    expect(listener).toHaveBeenCalledWith(expect.objectContaining({ senderFrame: expect.anything() }), 'ok')
  })

  it('removes on listeners by their original callback via removeListener and off', () => {
    const { ipc } = setup()
    const first = vi.fn()
    const second = vi.fn()
    ipc.on('hermes:event', first)
    ipc.on('hermes:event', second)
    expect(ipc.listenerCount('hermes:event')).toBe(2)

    ipc.removeListener('hermes:event', first)
    ipc.off!('hermes:event', second)
    expect(ipc.listenerCount('hermes:event')).toBe(0)

    ipc.emit('hermes:event', trustedEvent(), 'x')
    expect(first).not.toHaveBeenCalled()
    expect(second).not.toHaveBeenCalled()
  })

  it('still supports removeHandler', () => {
    const { ipc } = setup()
    ipc.handle('hermes:one', () => 'value')
    expect(ipc.invoke('hermes:one', trustedEvent())).toBe('value')
    ipc.removeHandler('hermes:one')
    expect(ipc.handlers.has('hermes:one')).toBe(false)
  })
})
