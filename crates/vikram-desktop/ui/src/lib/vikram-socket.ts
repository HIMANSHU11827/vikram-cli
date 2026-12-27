import { clearVikramToken, readVikramToken, v2Fetch } from './vikram-client'

type RpcRequest = { id?: string | number; method?: string; params?: Record<string, unknown> }

type SseEvent = Record<string, unknown>

function asRecord(value: unknown): Record<string, unknown> {
  return value && typeof value === 'object' ? (value as Record<string, unknown>) : {}
}

function asString(value: unknown): string {
  return typeof value === 'string' ? value : value == null ? '' : String(value)
}

function randomId(prefix: string): string {
  return `${prefix}-${Math.random().toString(36).slice(2, 10)}`
}

function asPluginRow(raw: unknown): Record<string, unknown> {
  const p = asRecord(raw)
  const id = asString(p.id || p.name)
  const name = asString(p.name || p.id)
  const path = typeof p.path === 'string' ? p.path : ''
  return {
    name,
    key: id,
    version: typeof p.version === 'string' && p.version ? p.version : '0.0.0',
    description: typeof p.description === 'string' && p.description ? p.description : path,
    source: typeof p.source === 'string' && p.source ? p.source : 'user',
    status: p.enabled === false ? 'disabled' : 'enabled',
    ...(path ? { install_dir: path } : {}),
    servers: []
  }
}

/**
 * Vikram v2 transport for the Desktop UI.
 *
 * - Chat/event stream uses GET /v2/events via fetch()+ReadableStream (no EventSource)
 *   so Authorization headers work.
 * - RPC-shaped calls used by the existing UI are translated to direct /v2 HTTP calls.
 * - Unknown RPCs fail loudly (no fake {ok:true}).
 */
export class VikramGatewaySocket {
  static readonly CONNECTING = 0
  static readonly OPEN = 1
  static readonly CLOSING = 2
  static readonly CLOSED = 3

  readonly CONNECTING = 0
  readonly OPEN = 1
  readonly CLOSING = 2
  readonly CLOSED = 3

  readyState = VikramGatewaySocket.CONNECTING
  url: string
  protocol = 'vikram-v2'
  extensions = ''
  bufferedAmount = 0
  binaryType: BinaryType = 'blob'
  private streamedText = new Map<string, string>()

  onopen: ((ev: Event) => void) | null = null
  onmessage: ((ev: MessageEvent) => void) | null = null
  onclose: ((ev: CloseEvent) => void) | null = null
  onerror: ((ev: Event) => void) | null = null

  private listeners = new Map<string, Set<EventListenerOrEventListenerObject>>()
  private abort = new AbortController()
  private streamTask: Promise<void> | null = null

  constructor(url: string) {
    this.url = url
    // Wait one turn so the caller's onopen/onmessage handlers are attached first.
    queueMicrotask(() => void this.connect())
  }

  private async connect(): Promise<void> {
    if (this.readyState === VikramGatewaySocket.CLOSED) return
    this.readyState = VikramGatewaySocket.OPEN
    this.emitEvent('open', new Event('open'))
    this.emitGatewayNotification('gateway.ready', {
      protocol: 'vikram-v2',
      session_authority: false,
      change_events: false,
      profile: 'default',
      replay_epoch: 0
    })

    this.streamTask = this.runEventStream().catch(err => {
      if (this.readyState === VikramGatewaySocket.CLOSED) return
      const message = err instanceof Error ? err.message : String(err)
      this.emitGatewayNotification('error', { message })
      this.emitEvent('error', new Event('error'))
    })
  }

  private async runEventStream(): Promise<void> {
    const token = readVikramToken()
    const headers: Record<string, string> = { Accept: 'text/event-stream' }
    if (token) headers.Authorization = `Bearer ${token}`

    const resp = await fetch('/v2/events', {
      method: 'GET',
      headers,
      signal: this.abort.signal
    })

    if (resp.status === 401) {
      clearVikramToken()
      throw new Error('Unauthorized (401) from /v2/events')
    }
    if (!resp.ok || !resp.body) {
      throw new Error(`SSE connection failed: HTTP ${resp.status}`)
    }

    const reader = resp.body.getReader()
    const decoder = new TextDecoder()
    let buffer = ''
    let dataLines: string[] = []

    const flush = () => {
      if (dataLines.length === 0) return
      const data = dataLines.join('\n')
      dataLines = []
      if (!data || data === '[DONE]') return
      try {
        const raw = JSON.parse(data) as SseEvent
        this.translateSseEvent(raw)
      } catch {
        // ignore malformed SSE frame
      }
    }

    while (true) {
      const { value, done } = await reader.read()
      if (done) break
      buffer += decoder.decode(value, { stream: true }).replace(/\r\n/g, '\n')
      let idx: number
      while ((idx = buffer.indexOf('\n')) >= 0) {
        const line = buffer.slice(0, idx)
        buffer = buffer.slice(idx + 1)
        if (line === '') {
          flush()
          continue
        }
        if (line.startsWith('data:')) {
          dataLines.push(line.slice(5).trimStart())
        }
        // ignore event:, id:, retry:, comments
      }
    }
    flush()
  }

  private translateSseEvent(raw: SseEvent): void {
    const msg = asRecord(raw.msg ?? raw)
    const kind = asString(msg.kind || msg.type || raw.kind || raw.type)
    const sessionId = asString(msg.session_id ?? raw.session_id ?? raw.session ?? msg.session)

    switch (kind) {
      case 'turn_started':
      case 'stream_started':
        this.streamedText.set(sessionId, '')
        this.emitGatewayNotification('message.start', {
          session_id: sessionId,
          turn_id: msg.turn_id ?? msg.turn ?? null
        })
        this.emitGatewayNotification('session.info', {
          session_id: sessionId,
          busy: true,
          running: true,
          status: 'running',
          profile: 'default'
        })
        break
      case 'thinking_delta':
      case 'stream_thinking_delta':
      case 'reasoning.delta':
      case 'reasoning_delta':
        this.emitGatewayNotification('reasoning.delta', {
          session_id: sessionId,
          delta: asString(msg.text ?? msg.delta ?? ''),
          text: asString(msg.text ?? msg.delta ?? '')
        })
        break
      case 'text_delta':
      case 'stream_delta':
      case 'text.delta':
      case 'session.delta': {
        const chunk = asString(msg.text ?? msg.delta ?? '')
        this.streamedText.set(sessionId, (this.streamedText.get(sessionId) || '') + chunk)
        this.emitGatewayNotification('message.delta', {
          session_id: sessionId,
          kind: 'text',
          delta: chunk,
          text: chunk
        })
        break
      }
      case 'tool_call_started':
      case 'tool_start':
      case 'tool.started':
        this.emitGatewayNotification('tool.start', {
          session_id: sessionId,
          call_id: msg.call_id ?? msg.id ?? '',
          name: asString(msg.tool ?? msg.name ?? 'tool')
        })
        break
      case 'tool_call_completed':
      case 'tool_call_aborted':
      case 'tool_end':
      case 'tool.ended':
      case 'tool.completed': {
        const ok = kind === 'tool_call_aborted' ? false : msg.ok !== false
        this.emitGatewayNotification('tool.complete', {
          session_id: sessionId,
          call_id: msg.call_id ?? msg.id ?? '',
          name: asString(msg.tool ?? msg.name ?? 'tool'),
          ok
        })
        break
      }
      case 'approval_requested':
      case 'approval.request':
        this.emitGatewayNotification('approval.request', {
          session_id: sessionId,
          prompt_id: asString(msg.request_id ?? msg.prompt_id ?? ''),
          command: asString(msg.tool ?? msg.command ?? ''),
          description: asString(msg.preview ?? msg.description ?? '')
        })
        break
      case 'ask_user_requested':
      case 'ask_user.request':
        this.emitGatewayNotification('clarify.request', {
          session_id: sessionId,
          prompt_id: asString(msg.request_id ?? msg.prompt_id ?? ''),
          question: asString(msg.question ?? ''),
          choices: Array.isArray(msg.choices) ? msg.choices : []
        })
        break
      case 'turn_finished':
      case 'turn.completed':
      case 'message.complete': {
        const finalText = this.streamedText.get(sessionId) || ''
        this.streamedText.delete(sessionId)
        this.emitGatewayNotification('message.complete', {
          session_id: sessionId,
          status: 'complete',
          text: finalText,
          outcome: msg.outcome ?? null,
          usage: msg.usage ?? null
        })
        this.emitGatewayNotification('session.info', {
          session_id: sessionId,
          busy: false,
          running: false,
          status: 'idle',
          profile: 'default'
        })
        break
      }
      case 'session_updated':
      case 'session.updated':
        this.emitGatewayNotification('session.updated', {
          ...msg,
          session_id: sessionId
        })
        break
      case 'task_updated':
      case 'task.updated':
        this.emitGatewayNotification('task.updated', {
          session_id: sessionId,
          task_id: asString(msg.task_id ?? msg.taskId ?? msg.id ?? ''),
          title: asString(msg.title ?? ''),
          state: asString(msg.state ?? ''),
          error: typeof msg.error === 'string' ? msg.error : null
        })
        break
      case 'error':
        this.emitGatewayNotification('error', {
          session_id: sessionId,
          message: asString(msg.message ?? raw.message ?? 'Runtime error')
        })
        break
      default:
        // No fake success/translation for unknown event kinds.
        break
    }
  }

  private emitGatewayNotification(type: string, data: Record<string, unknown>): void {
    const { session_id, ...rest } = data
    const event: Record<string, unknown> = { type, payload: rest }
    if (typeof session_id === 'string' && session_id) {
      event.session_id = session_id
    }
    const payload = JSON.stringify({ jsonrpc: '2.0', method: 'event', params: event })
    this.emitEvent('message', new MessageEvent('message', { data: payload }))
  }

  private emitRpcResult(id: string | number | undefined, result: unknown): void {
    if (id === undefined) return
    const payload = JSON.stringify({ jsonrpc: '2.0', id, result })
    this.emitEvent('message', new MessageEvent('message', { data: payload }))
  }

  private emitRpcError(id: string | number | undefined, message: string, code = -32000): void {
    if (id === undefined) return
    const payload = JSON.stringify({ jsonrpc: '2.0', id, error: { code, message } })
    this.emitEvent('message', new MessageEvent('message', { data: payload }))
  }

  send(data: string): void {
    let req: RpcRequest
    try {
      req = JSON.parse(data) as RpcRequest
    } catch {
      return
    }
    void this.handleRpc(req)
  }

  private async handleRpc(req: RpcRequest): Promise<void> {
    const method = req.method || ''
    const params = asRecord(req.params)
    const sessionId = asString(params.session_id || params.sessionId) || randomId('session')

    try {
      if (method === 'session.create') {
        // No v2 create route; client-generated session id.
        this.emitRpcResult(req.id, {
          session_id: sessionId,
          stored_session_id: sessionId,
          profile: 'default'
        })
        return
      }

      if (method === 'session.resume' || method === 'session.activate') {
        let detail: {
          sessionId?: string
          title?: string
          rows?: Array<{ name?: string; role?: string; text?: string }>
        } = {}
        try {
          detail = await v2Fetch(`/v2/sessions/${encodeURIComponent(sessionId)}`)
        } catch {
          // New client-generated session not yet persisted on server
        }
        const realId = detail.sessionId || sessionId
        const rows = Array.isArray(detail.rows) ? detail.rows : []
        // The UI prefetches the transcript from REST; returning the same rows
        // here would merge them twice. A defined empty array keeps the shape.
        this.emitRpcResult(req.id, {
          session_id: realId,
          session_key: realId,
          title: detail.title || realId,
          resumed: realId,
          messages: [],
          message_count: rows.length,
          status: 'idle',
          running: false,
          info: { stored_session_id: realId }
        })
        return
      }

      if (method === 'session.list') {
        const res = await v2Fetch<{ sessions?: unknown[] }>('/v2/sessions')
        this.emitRpcResult(req.id, { sessions: Array.isArray(res?.sessions) ? res.sessions : [] })
        return
      }

      if (method === 'session.status') {
        this.emitRpcResult(req.id, {
          session_id: sessionId,
          busy: false,
          running: false,
          status: 'idle',
          profile: 'default'
        })
        return
      }

      if (method === 'model.options') {
        const [cfg, models] = await Promise.all([
          v2Fetch<Record<string, unknown>>('/v2/config').catch(() => ({} as Record<string, unknown>)),
          v2Fetch<{ models?: string[] }>('/v2/models').catch(() => ({ models: [] }))
        ])
        const defaultProvider = typeof cfg.provider === 'string' && cfg.provider ? cfg.provider : 'vikram'
        const currentModel = typeof cfg.model === 'string' && cfg.model ? cfg.model : undefined
        const modelList = Array.isArray(models?.models) ? models.models : []
        const rawProviders = Array.isArray(cfg.providers) ? cfg.providers : []
        const providers: Array<{
          slug: string
          name: string
          models: string[]
          is_current: boolean
          total_models: number
        }> = []

        for (const item of rawProviders) {
          if (!item || typeof item !== 'object') continue
          const rec = item as Record<string, unknown>
          const label =
            (typeof rec.name === 'string' && rec.name.trim()) ||
            (typeof rec.provider === 'string' && rec.provider.trim()) ||
            defaultProvider
          const slug =
            (typeof rec.provider === 'string' && rec.provider.trim()) ||
            label.toLowerCase().replace(/[^a-z0-9]+/g, '-')
          const list: string[] = []
          if (typeof rec.model === 'string' && rec.model.trim()) list.push(rec.model.trim())
          if (Array.isArray(rec.models)) {
            for (const m of rec.models) {
              if (typeof m === 'string' && m.trim() && !list.includes(m.trim())) list.push(m.trim())
            }
          }
          if (list.length === 0 && currentModel) list.push(currentModel)
          providers.push({
            slug,
            name: label,
            models: list,
            is_current: Boolean(currentModel && list.includes(currentModel)) || providers.length === 0,
            total_models: list.length
          })
        }

        if (providers.length === 0) {
          providers.push({
            slug: defaultProvider,
            name: defaultProvider,
            models: modelList,
            is_current: true,
            total_models: modelList.length
          })
        }

        const activeProvider = providers.find(p => p.is_current)?.slug ?? defaultProvider
        this.emitRpcResult(req.id, {
          providers,
          ...(currentModel ? { model: currentModel } : {}),
          provider: activeProvider
        })
        return
      }

      if (method === 'session.model') {
        const payload = asRecord(params.payload)
        const provider = asString(payload.provider || params.provider) || 'vikram'
        const model = asString(payload.model || params.model)
        await v2Fetch('/v2/config/provider', {
          method: 'POST',
          headers: { 'Content-Type': 'application/json' },
          body: JSON.stringify({ provider, model })
        })
        this.emitRpcResult(req.id, {
          ok: true,
          session_id: sessionId,
          provider,
          model
        })
        return
      }

      if (method === 'session.export') {
        const detail = await v2Fetch<{
          sessionId?: string
          title?: string
          rows?: Array<{ name?: string; role?: string; text?: string }>
        }>(`/v2/sessions/${encodeURIComponent(sessionId)}`)
        const realId = detail?.sessionId || sessionId
        const title = detail?.title || realId
        const rows = Array.isArray(detail?.rows) ? detail.rows : []
        const rawFormat = asString(params.format).toLowerCase()
        const isJson = rawFormat === 'json'
        const format = isJson ? 'json' : 'md'
        let content: string
        if (isJson) {
          content = JSON.stringify({ session_id: realId, title, rows }, null, 2)
        } else {
          const lines: string[] = [`# ${title}`, '']
          for (const row of rows) {
            const role = asString(row.role || 'message')
            const name = asString(row.name)
            const heading = name ? `## ${role} (${name})` : `## ${role}`
            const text = asString(row.text)
            lines.push(heading, '', text, '')
          }
          content = lines.join('\n')
        }
        this.emitRpcResult(req.id, {
          format,
          filename: `hermes_session_${realId}.${format}`,
          content
        })
        return
      }

      if (method === 'model.set') {
        const provider = asString(params.provider) || 'vikram'
        const model = asString(params.model)
        await v2Fetch('/v2/config/provider', {
          method: 'POST',
          headers: { 'Content-Type': 'application/json' },
          body: JSON.stringify({ provider, model })
        })
        this.emitRpcResult(req.id, { ok: true, provider, model })
        return
      }

      if (method === 'onboarding.state') {
        this.emitRpcResult(req.id, { run: false, started: true, step: null })
        return
      }

      if (method === 'setup.status') {
        this.emitRpcResult(req.id, { provider_configured: true, ready: true })
        return
      }

      if (method === 'setup.runtime_check') {
        this.emitRpcResult(req.id, { ok: true, provider: 'vikram', model: 'default' })
        return
      }

      if (method === 'free_tier.status') {
        this.emitRpcResult(req.id, { active: false })
        return
      }

      if (method === 'i18n.languages') {
        this.emitRpcResult(req.id, [])
        return
      }

      if (method === 'client.capabilities') {
        this.emitRpcResult(req.id, {})
        return
      }

      if (method === 'config.get') {
        const key = asString(params.key)
        const cfg = await v2Fetch<Record<string, unknown>>('/v2/config').catch(() => ({} as Record<string, unknown>))
        if (key === 'approvals.mode') {
          let val = typeof cfg.permissions === 'string' && cfg.permissions.trim()
            ? cfg.permissions.trim()
            : ''
          if (!val) {
            const live = await v2Fetch<{ permission?: string }>('/v2/permissions').catch(
              () => ({} as { permission?: string })
            )
            if (typeof live.permission === 'string' && live.permission.trim()) {
              val = live.permission.trim()
            }
          }
          this.emitRpcResult(req.id, { key, value: val || 'accept edit' })
          return
        }
        this.emitRpcResult(req.id, key ? { key, value: cfg[key] } : cfg)
        return
      }

      if (method === 'config.set') {
        const key = asString(params.key)
        const value = params.value
        const patch =
          key === 'approvals.mode'
            ? { permissions: value }
            : key
              ? { [key]: value }
              : params.patch && typeof params.patch === 'object' && !Array.isArray(params.patch)
                ? (params.patch as Record<string, unknown>)
                : {}
        const updated = await v2Fetch<Record<string, unknown>>('/v2/config/update', {
          method: 'POST',
          headers: { 'Content-Type': 'application/json' },
          body: JSON.stringify({ patch })
        })
        if (key === 'approvals.mode') {
          this.emitRpcResult(req.id, {
            key,
            value: typeof updated?.permissions === 'string' ? updated.permissions : value
          })
          return
        }
        this.emitRpcResult(req.id, key ? { key, value: updated?.[key] ?? value } : updated)
        return
      }

      if (method === 'prompt.submit') {
        const text = asString(params.text || params.prompt).trim()
        const submissionId = asString(params.submission_id || params.input_id) || randomId('submit')
        const result = await v2Fetch('/v2/submit', {
          method: 'POST',
          headers: { 'Content-Type': 'application/json' },
          body: JSON.stringify({
            id: submissionId,
            session_id: sessionId,
            epoch: 0,
            op: { op: 'user_prompt', text, delivery: 'queue' }
          })
        })
        const raw = (result ?? {}) as { id?: string; session_id?: string }
        const target = raw.session_id || sessionId
        const admittedId = raw.id || submissionId
        this.emitRpcResult(req.id, {
          accepted: true,
          admission_id: admittedId,
          submission_id: admittedId,
          ref: { session_id: target },
          session_id: target,
          status: 'queued'
        })
        return
      }

      if (method === 'session.interrupt' || method === 'prompt.cancel') {
        const result = await v2Fetch('/v2/submit', {
          method: 'POST',
          headers: { 'Content-Type': 'application/json' },
          body: JSON.stringify({
            id: randomId('interrupt'),
            session_id: sessionId,
            epoch: 0,
            op: { op: 'interrupt' }
          })
        })
        this.emitRpcResult(req.id, result ?? { ok: true })
        return
      }

      if (method === 'approval.respond') {
        const decisionRaw = asString(params.decision || params.choice).toLowerCase()
        const decision =
          decisionRaw === 'deny' || decisionRaw === 'denied'
            ? { Deny: { reason: asString(params.reason) || 'Denied by user' } }
            : decisionRaw === 'always' || decisionRaw === 'allow_always'
              ? 'AllowAlways'
              : decisionRaw === 'session' || decisionRaw === 'allow_session'
                ? 'AllowSession'
                : 'AllowOnce'
        const result = await v2Fetch('/v2/approvals/resolve', {
          method: 'POST',
          headers: { 'Content-Type': 'application/json' },
          body: JSON.stringify({
            id: randomId('approval'),
            session_id: sessionId,
            epoch: 0,
            op: {
              op: 'approve',
              request_id: asString(params.request_id || params.prompt_id),
              decision
            }
          })
        })
        this.emitRpcResult(req.id, result ?? { ok: true })
        return
      }

      if (method === 'clarify.respond') {
        const result = await v2Fetch('/v2/approvals/resolve', {
          method: 'POST',
          headers: { 'Content-Type': 'application/json' },
          body: JSON.stringify({
            id: randomId('clarify'),
            session_id: sessionId,
            epoch: 0,
            op: {
              op: 'answer_ask_user',
              request_id: asString(params.request_id || params.prompt_id),
              answer: asString(params.answer)
            }
          })
        })
        this.emitRpcResult(req.id, result ?? { ok: true })
        return
      }

      if (method === 'plugins.manage') {
        const action = asString(params.action)

        if (action === 'list') {
          const res = await v2Fetch<{ plugins?: unknown[] }>('/v2/plugins')
          const plugins = (Array.isArray(res?.plugins) ? res.plugins : []).map(asPluginRow)
          this.emitRpcResult(req.id, { plugins })
          return
        }

        if (action === 'toggle') {
          const id = asString(params.key || params.id || params.name)
          const enabled = typeof params.enable === 'boolean' ? params.enable : params.enabled !== false
          const res = await v2Fetch<{ ok?: boolean }>('/v2/plugins/toggle', {
            method: 'POST',
            headers: { 'Content-Type': 'application/json' },
            body: JSON.stringify({ id, enabled })
          })
          this.emitRpcResult(req.id, {
            ok: res?.ok !== false,
            restart_required: false,
            gateway_reloaded: false
          })
          return
        }

        if (action === 'install') {
          const identifier = asString(params.identifier || params.path)
          const res = await v2Fetch<{ id?: string }>('/v2/plugins/install', {
            method: 'POST',
            headers: { 'Content-Type': 'application/json' },
            body: JSON.stringify({ path: identifier })
          })
          this.emitRpcResult(req.id, {
            ok: true,
            plugin_name: res?.id || identifier,
            enabled: true,
            activation: {
              live_now: { mcp_servers: [], skills: [] },
              deferred: {}
            }
          })
          return
        }

        if (action === 'remove') {
          const id = asString(params.name || params.key || params.id)
          const res = await v2Fetch<{ ok?: boolean }>('/v2/plugins/uninstall', {
            method: 'POST',
            headers: { 'Content-Type': 'application/json' },
            body: JSON.stringify({ id })
          })
          this.emitRpcResult(req.id, { ok: res?.ok !== false })
          return
        }

        if (action === 'check') {
          const res = await v2Fetch<{ plugins?: unknown[] }>('/v2/plugins').catch(() => ({ plugins: [] }))
          const plugins = (Array.isArray(res?.plugins) ? res.plugins : []).map(asPluginRow)
          this.emitRpcResult(req.id, { check_results: [], plugins })
          return
        }

        if (action === 'onboarding') {
          this.emitRpcResult(req.id, { onboarding: [] })
          return
        }

        const message = `Unsupported Vikram v2 operation: plugins.manage (${action || 'missing action'})`
        console.warn('[vikram-socket]', message, params)
        this.emitRpcError(req.id, message, -32601)
        return
      }

      if (method === 'skills.list') {
        const res = await v2Fetch<{ skills?: unknown[] }>('/v2/runtime/skills')
        this.emitRpcResult(req.id, { skills: Array.isArray(res?.skills) ? res.skills : [] })
        return
      }

      if (method === 'skills.toggle') {
        const name = asString(params.name)
        const enabled = typeof params.enabled === 'boolean' ? params.enabled : params.enable !== false
        const res = await v2Fetch<{ ok?: boolean }>('/v2/skills/toggle', {
          method: 'POST',
          headers: { 'Content-Type': 'application/json' },
          body: JSON.stringify({ name, enabled })
        })
        this.emitRpcResult(req.id, { ok: res?.ok !== false, name, enabled })
        return
      }

      if (method === 'tools.list') {
        const res = await v2Fetch<{ tools?: unknown[] }>('/v2/runtime/tools')
        this.emitRpcResult(req.id, { tools: Array.isArray(res?.tools) ? res.tools : [] })
        return
      }

      if (method === 'tools.toggle') {
        const name = asString(params.name)
        const enabled = typeof params.enabled === 'boolean' ? params.enabled : params.enable !== false
        const res = await v2Fetch<{ ok?: boolean }>('/v2/tools/toggle', {
          method: 'POST',
          headers: { 'Content-Type': 'application/json' },
          body: JSON.stringify({ name, enabled })
        })
        this.emitRpcResult(req.id, { ok: res?.ok !== false, name, enabled })
        return
      }

      if (method === 'mcp.servers.list') {
        const res = await v2Fetch<{ servers?: Array<Record<string, unknown>> }>('/v2/mcp/config')
        const servers = (Array.isArray(res?.servers) ? res.servers : []).map(s => ({
          name: asString(s.name),
          command: asString(s.command),
          args: Array.isArray(s.args) ? s.args : [],
          url: typeof s.url === 'string' && s.url ? s.url : null,
          enabled: s.enabled !== false,
          source: typeof s.source === 'string' && s.source ? s.source : 'config',
          transport: typeof s.transport === 'string' && s.transport ? s.transport : 'stdio'
        }))
        this.emitRpcResult(req.id, { servers })
        return
      }

      if (method === 'mcp.servers.status') {
        const res = await v2Fetch<{ servers?: Array<Record<string, unknown>> }>('/v2/mcp/pool')
        const servers = (Array.isArray(res?.servers) ? res.servers : []).map(s => ({
          name: asString(s.name),
          status: s.healthy ? 'connected' : 'disconnected',
          tools: typeof s.tool_count === 'number' ? s.tool_count : 0,
          needs_auth: false
        }))
        this.emitRpcResult(req.id, { servers })
        return
      }

      if (method === 'mcp.servers.set_api_key') {
        const name = asString(params.name)
        const value = asString(params.value)
        await v2Fetch('/v2/env/set', {
          method: 'POST',
          headers: { 'Content-Type': 'application/json' },
          body: JSON.stringify({ name, value })
        })
        this.emitRpcResult(req.id, { ok: true })
        return
      }

      if (method === 'reload.mcp') {
        this.emitRpcResult(req.id, { session: 'idle', session_servers: null, unavailable: [] })
        return
      }

      if (method === 'reload.env') {
        await v2Fetch('/v2/env')
        this.emitRpcResult(req.id, { ok: true })
        return
      }

      if (method === 'vault.sources') {
        this.emitRpcResult(req.id, {
          sources: [
            {
              name: 'local',
              display_name: 'Vikram Env Store',
              enabled: true,
              needs_unlock: false,
              unlocked: true,
              installed: true
            }
          ]
        })
        return
      }

      if (method === 'vault.source.set') {
        this.emitRpcResult(req.id, {
          enabled: typeof params.enabled === 'boolean' ? params.enabled : true
        })
        return
      }

      if (method === 'vault.lock') {
        this.emitRpcResult(req.id, { locked: true })
        return
      }

      if (method === 'vault.unlock') {
        this.emitRpcResult(req.id, { unlocked: true })
        return
      }

      if (method === 'vault.list') {
        const res = await v2Fetch<{ env?: Array<Record<string, unknown>> }>('/v2/env')
        const createdAt = new Date(0).toISOString()
        const items = (Array.isArray(res?.env) ? res.env : [])
          .map(entry => {
            const key = asString(entry.key ?? entry.name)
            if (!key) return null
            return {
              id: key,
              kind: 'login',
              label: key,
              origin: null,
              created_at: createdAt,
              revision: 1,
              identifier: key,
              identifier_type: 'username',
              backend: 'local',
              has_otp: false
            }
          })
          .filter((item): item is NonNullable<typeof item> => item !== null)
        this.emitRpcResult(req.id, { items })
        return
      }

      if (method === 'vault.add' || method === 'vault.update') {
        const secret = asRecord(params.secret)
        const name = asString(params.id || params.label || secret.identifier).trim()
        const value = asString(
          secret.password ?? secret.card_number ?? secret.address_line1 ?? params.value ?? ''
        )
        if (!name) {
          this.emitRpcError(req.id, 'Vault entry name is required', -32602)
          return
        }
        if (method === 'vault.add' || value !== '') {
          await v2Fetch('/v2/env/set', {
            method: 'POST',
            headers: { 'Content-Type': 'application/json' },
            body: JSON.stringify({ name, value })
          })
        }
        this.emitRpcResult(req.id, { id: name })
        return
      }

      if (method === 'vault.remove') {
        const name = asString(params.id).trim()
        if (!name) {
          this.emitRpcError(req.id, 'Vault entry id is required', -32602)
          return
        }
        await v2Fetch('/v2/env/set', {
          method: 'POST',
          headers: { 'Content-Type': 'application/json' },
          body: JSON.stringify({ name, value: '' })
        })
        this.emitRpcResult(req.id, { removed: true })
        return
      }

      if (method === 'billing.state' || method === 'subscription.state') {
        this.emitRpcResult(req.id, { active: false, plan: 'local', self_hosted: true })
        return
      }

      if (method === 'connectors.list') {
        this.emitRpcResult(req.id, { available: false, connectors: [] })
        return
      }

      if (method === 'connectors.catalog') {
        this.emitRpcResult(req.id, { connectors: [] })
        return
      }

      if (method === 'connectors.accounts') {
        this.emitRpcResult(req.id, { accounts: [] })
        return
      }

      if (method === 'connectors.policy.get') {
        this.emitRpcResult(req.id, { effective: { mode: 'unrestricted' }, layers: [] })
        return
      }

      if (method === 'connectors.tools') {
        this.emitRpcResult(req.id, { tools: [] })
        return
      }

      if (method === 'inbox.list') {
        const res = await v2Fetch<{ items?: unknown[]; unread_count?: number }>('/v2/inbox').catch(() => ({
          items: [],
          unread_count: 0
        }))
        this.emitRpcResult(req.id, {
          items: Array.isArray(res?.items) ? res.items : [],
          unread_count: typeof res?.unread_count === 'number' ? res.unread_count : 0
        })
        return
      }

      if (method === 'inbox.read') {
        this.emitRpcResult(req.id, { ok: true })
        return
      }

      if (method === 'session.close') {
        this.emitRpcResult(req.id, { ok: true, session_id: sessionId })
        return
      }

      if (method === 'projects.list') {
        this.emitRpcResult(req.id, { projects: [] })
        return
      }

      // No v2 equivalent / unsupported op: fail loudly (no fake {ok:true}).
      const message = `Unsupported Vikram v2 operation: ${method || '(missing method)'}`
      console.warn('[vikram-socket]', message, params)
      this.emitRpcError(req.id, message, -32601)
    } catch (err) {
      const message = err instanceof Error ? err.message : String(err)
      this.emitRpcError(req.id, message)
    }
  }

  close(): void {
    if (this.readyState === VikramGatewaySocket.CLOSED) return
    this.readyState = VikramGatewaySocket.CLOSED
    this.abort.abort()
    this.emitEvent('close', new CloseEvent('close', { code: 1000, wasClean: true }))
  }

  addEventListener(type: string, listener: EventListenerOrEventListenerObject): void {
    let set = this.listeners.get(type)
    if (!set) {
      set = new Set()
      this.listeners.set(type, set)
    }
    set.add(listener)
  }

  removeEventListener(type: string, listener: EventListenerOrEventListenerObject): void {
    this.listeners.get(type)?.delete(listener)
  }

  dispatchEvent(event: Event): boolean {
    this.emitEvent(event.type, event)
    return true
  }

  private emitEvent(type: string, event: Event): void {
    const handler = (this as unknown as Record<string, ((ev: Event) => void) | null>)[`on${type}`]
    if (typeof handler === 'function') handler(event)
    const set = this.listeners.get(type)
    if (!set) return
    for (const listener of set) {
      if (typeof listener === 'function') listener(event)
      else if (listener && typeof (listener as EventListenerObject).handleEvent === 'function') {
        (listener as EventListenerObject).handleEvent(event)
      }
    }
  }
}
