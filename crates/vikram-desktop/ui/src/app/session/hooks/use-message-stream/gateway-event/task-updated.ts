import { sayPetMessage } from '@/store/pet-plugin-messages'

import type { PetMessageTone } from '@/store/pet-plugin-messages'

import type { GatewayEventContext } from './types'

const TONES: Record<string, PetMessageTone> = {
  queued: 'wait',
  running: 'wait',
  finalizing: 'wait',
  delegated: 'wait',
  completed: 'info',
  cancelled: 'info',
  failed: 'error'
}

/** Vikram kernel `task.updated`: show the task's title and state in the pet bubble. */
export function handleTaskUpdatedEvent(ctx: GatewayEventContext): boolean {
  if (ctx.event.type !== 'task.updated') {
    return false
  }
  const title = typeof ctx.payload?.title === 'string' ? ctx.payload.title.trim() : ''
  const state = typeof (ctx.payload as Record<string, unknown> | undefined)?.state === 'string'
    ? String((ctx.payload as Record<string, unknown>).state)
    : ''
  if (!title || !state) {
    return true
  }
  const taskId = typeof ctx.payload?.task_id === 'string' ? ctx.payload.task_id : ''
  const text = `${title} — ${state}`
  const terminal = state === 'completed' || state === 'cancelled' || state === 'failed'
  sayPetMessage('vikram-tasks', 'Task', text, {
    id: taskId || undefined,
    tone: TONES[state] ?? 'info',
    ttlMs: terminal ? 6_000 : 30_000
  })
  return true
}
