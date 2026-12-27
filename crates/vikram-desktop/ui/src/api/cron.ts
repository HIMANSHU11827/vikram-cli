import type {
  AutomationBlueprint,
  CronCancelResult,
  CronDeliveryTarget,
  CronJob,
  CronJobCreatePayload,
  CronJobUpdates
} from '@/types/cron'
import type { SessionInfo } from '@/types/hermes'

import { v2Fetch, vikramUnavailable } from '@/lib/vikram-client'

/** A routine's owner: its agent (profile) and, when pinned, the machine (connection) serving it. The
 *  per-job calls below take one so a surface listing several agents' routines acts on each in its own
 *  profile; without it they keep the ambient scope, exactly as before. */
export interface CronOwnerScope {
  connectionId?: null | string
  profile?: null | string
}

function asJob(value: unknown): CronJob {
  return value as CronJob
}

export async function getCronJobs(profile?: string): Promise<CronJob[]> {
  void profile
  const res = await v2Fetch<{ jobs?: CronJob[]; cron?: CronJob[] }>('/v2/cron')
  const list = Array.isArray(res?.jobs) ? res.jobs : Array.isArray(res?.cron) ? res.cron : []
  return list
}

export async function getCronJob(jobId: string): Promise<CronJob> {
  return asJob(await v2Fetch(`/v2/cron/get?needle=${encodeURIComponent(jobId)}`))
}

/** A Run-history row: a run session, plus the verdict of its own matched scheduler execution. */
export interface CronRunRow extends SessionInfo {
  execution_outcome?: { delivery_outcome?: string; status: string }
}

export async function getCronJobRuns(jobId: string, limit = 20, scope?: CronOwnerScope): Promise<CronRunRow[]> {
  void scope
  void limit
  const res = await v2Fetch<{ history?: CronRunRow[] }>(`/v2/cron/history?needle=${encodeURIComponent(jobId)}`)
  return res.history ?? []
}

// The single source of truth for cron delivery targets (local + configured
// gateways). Both the manual cron editor and the blueprint dialog use this so
// they never offer a platform that isn't connected. Mirrors the dashboard.
export async function getCronDeliveryTargets(): Promise<CronDeliveryTarget[]> {
  return []
}

/** The same targets for one routine owner: its own profile's gateways, on its machine. */
export async function getOwnerCronDeliveryTargets(scope: CronOwnerScope): Promise<CronDeliveryTarget[]> {
  void scope
  return []
}

export async function createCronJob(body: CronJobCreatePayload, scope?: CronOwnerScope): Promise<CronJob> {
  void scope
  return asJob(
    await v2Fetch('/v2/cron/create', {
      method: 'POST',
      headers: { 'Content-Type': 'application/json' },
      body: JSON.stringify(body)
    })
  )
}

export interface PausedCronTarget {
  install_id: string
  profile: string
}

export function getPausedCronTarget(draftId: string, scope: CronOwnerScope): Promise<PausedCronTarget> {
  void draftId
  void scope
  vikramUnavailable('Paused cron jobs')
}

/** Never fall back to ordinary creation: servers predating paused creation ignore unknown fields. */
export function createPausedCronJob(
  draftId: string,
  body: CronJobCreatePayload,
  scope: CronOwnerScope,
  expected: PausedCronTarget
): Promise<CronJob> {
  void draftId
  void body
  void scope
  void expected
  vikramUnavailable('Paused cron jobs')
}

export async function updateCronJob(jobId: string, updates: CronJobUpdates, scope?: CronOwnerScope): Promise<CronJob> {
  void scope
  return asJob(
    await v2Fetch('/v2/cron/update', {
      method: 'POST',
      headers: { 'Content-Type': 'application/json' },
      body: JSON.stringify({ ...updates, id: jobId })
    })
  )
}

export async function pauseCronJob(jobId: string, scope?: CronOwnerScope): Promise<CronJob> {
  void scope
  return toggleCron(jobId, false)
}

export async function resumeCronJob(jobId: string, scope?: CronOwnerScope): Promise<CronJob> {
  void scope
  return toggleCron(jobId, true)
}

async function toggleCron(jobId: string, enabled: boolean): Promise<CronJob> {
  return asJob(
    await v2Fetch('/v2/cron/toggle', {
      method: 'POST',
      headers: { 'Content-Type': 'application/json' },
      body: JSON.stringify({ id: jobId, enabled })
    })
  )
}

export async function triggerCronJob(jobId: string, scope?: CronOwnerScope): Promise<CronJob> {
  void scope
  return asJob(
    await v2Fetch('/v2/cron/run', {
      method: 'POST',
      headers: { 'Content-Type': 'application/json' },
      body: JSON.stringify({ id: jobId })
    })
  )
}

// Asks the job's live run to stop; the run books a 'cancelled' attempt at its next cancel
// check (a second or two), so callers poll the job list for the ledger to settle.
export function cancelCronJobRun(jobId: string, scope?: CronOwnerScope): Promise<CronCancelResult> {
  void jobId
  void scope
  vikramUnavailable('Cancelling cron runs')
}

export async function deleteCronJob(jobId: string, scope?: CronOwnerScope): Promise<{ ok: boolean }> {
  void scope
  return v2Fetch<{ ok: boolean }>('/v2/cron/delete', {
    method: 'POST',
    headers: { 'Content-Type': 'application/json' },
    body: JSON.stringify({ id: jobId })
  })
}

export function getAutomationBlueprints(
  profile: string,
  connectionId?: null | string
): Promise<{ blueprints: AutomationBlueprint[] }> {
  void profile
  void connectionId
  return Promise.resolve({ blueprints: [] })
}

export function instantiateAutomationBlueprint(
  body: { blueprint: string; values: Record<string, string> },
  profile: string,
  connectionId?: null | string
): Promise<CronJob> {
  void body
  void profile
  void connectionId
  vikramUnavailable('Automation blueprints')
}
