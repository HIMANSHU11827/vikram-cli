export const VIKRAM_TOKEN_STORAGE_KEY = 'vikram.gateway.token'

function canUseStorage(): boolean {
  return typeof window !== 'undefined' && typeof window.localStorage !== 'undefined'
}

export function scrubTokenFromUrl(): void {
  if (typeof window === 'undefined') return
  try {
    const url = new URL(window.location.href)
    if (!url.searchParams.has('token')) return
    url.searchParams.delete('token')
    const next = `${url.pathname}${url.search}${url.hash}`
    window.history.replaceState(window.history.state, '', next || '/')
  } catch {
    // ignore URL/history failures
  }
}

export function readVikramToken(): string {
  if (!canUseStorage()) return ''
  try {
    const params = new URLSearchParams(window.location.search || '')
    const fromUrl = params.get('token')?.trim()
    if (fromUrl) {
      window.localStorage.setItem(VIKRAM_TOKEN_STORAGE_KEY, fromUrl)
      scrubTokenFromUrl()
      return fromUrl
    }
  } catch {
    // ignore URL parse/storage failures
  }
  try {
    return (window.localStorage.getItem(VIKRAM_TOKEN_STORAGE_KEY) || '').trim()
  } catch {
    return ''
  }
}

export function saveVikramToken(token: string): void {
  if (!canUseStorage()) return
  try {
    const trimmed = token.trim()
    if (trimmed) window.localStorage.setItem(VIKRAM_TOKEN_STORAGE_KEY, trimmed)
    else window.localStorage.removeItem(VIKRAM_TOKEN_STORAGE_KEY)
  } catch {
    // ignore storage failures
  }
}

export function clearVikramToken(): void {
  if (!canUseStorage()) return
  try {
    window.localStorage.removeItem(VIKRAM_TOKEN_STORAGE_KEY)
  } catch {
    // ignore storage failures
  }
}

export class VikramHttpError extends Error {
  readonly status: number
  readonly body: string

  constructor(status: number, body: string, message?: string) {
    super(message || (body ? `${status}: ${body}` : `HTTP ${status}`))
    this.name = 'VikramHttpError'
    this.status = status
    this.body = body
  }
}

export async function v2Fetch<T = unknown>(path: string, init: RequestInit = {}): Promise<T> {
  const token = readVikramToken()
  const headers = new Headers(init.headers)
  if (!headers.has('Accept')) headers.set('Accept', 'application/json')
  if (token) headers.set('Authorization', `Bearer ${token}`)

  const resp = await fetch(path, { ...init, headers })
  const text = await resp.text()

  if (resp.status === 401) {
    clearVikramToken()
  }

  if (!resp.ok) {
    let message = text || `HTTP ${resp.status}`
    try {
      const parsed = JSON.parse(text) as { error?: unknown; message?: unknown }
      if (typeof parsed?.error === 'string' && parsed.error) message = parsed.error
      else if (typeof parsed?.message === 'string' && parsed.message) message = parsed.message
    } catch {
      // keep raw text
    }
    throw new VikramHttpError(resp.status, text, message)
  }

  if (!text) return undefined as T
  try {
    return JSON.parse(text) as T
  } catch {
    return text as unknown as T
  }
}

export function v2Url(path: string): string {
  return path
}

/** Feature has no Vikram /v2 equivalent: surface it as a real failure, never fake success. */
export function vikramUnavailable(feature: string): never {
  throw new VikramHttpError(501, '', `${feature} is not available in Vikram`)
}
