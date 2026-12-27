import type { LocalCatalogModel, LocalHardware, LocalModelsStatus, LocalRuntimeJob } from '@/types/hermes'

import { vikramUnavailable } from '@/lib/vikram-client'

export interface LocalModelsScope {
  connectionId: string | null
  profile: string
}

// Managed local llama.cpp runtime is not available in Vikram; reads return
// clean disabled/empty state and mutating actions fail explicitly.

export async function getLocalModelsStatus(scope?: LocalModelsScope): Promise<LocalModelsStatus> {
  void scope
  return {
    enabled: false,
    tag: '',
    configured_tag: '',
    update_available: false,
    runtime_installed: false,
    runtime_backend: null,
    server_running: false,
    server_base_url: null,
    active_model_id: null,
    loaded_models: {},
    models: [],
    models_dir: ''
  }
}

export async function getLocalHardware(scope?: LocalModelsScope): Promise<LocalHardware> {
  void scope
  return {
    uma: false,
    vram_total_bytes: 0,
    vram_usable_bytes: 0,
    ram_total_bytes: 0,
    ram_available_bytes: 0,
    vram_label: '',
    gpu_name: null,
    gpu_util_percent: null,
    vram_used_bytes: null
  }
}

export async function getLocalCatalog(scope?: LocalModelsScope): Promise<{ models: LocalCatalogModel[] }> {
  void scope
  return { models: [] }
}

export function installLocalRuntime(
  backend?: string,
  scope?: LocalModelsScope
): Promise<{ backend: string; job_id: string; tag: string }> {
  void backend
  void scope
  vikramUnavailable('Local model runtime')
}

export interface QuickstartResponse {
  display_name: string
  download_bytes: number
  job_id: string
  model_id: string
  needs_download: boolean
  needs_runtime: boolean
}

export function quickstartLocalModels(modelId?: string, scope?: LocalModelsScope): Promise<QuickstartResponse> {
  void modelId
  void scope
  vikramUnavailable('Local model runtime')
}

export function downloadLocalModel(
  modelId: string,
  scope?: LocalModelsScope
): Promise<{ already_downloaded?: boolean; job_id: null | string }> {
  void modelId
  void scope
  vikramUnavailable('Local model downloads')
}

export function deleteLocalModel(modelId: string, scope?: LocalModelsScope): Promise<{ ok: boolean }> {
  void modelId
  void scope
  vikramUnavailable('Deleting local models')
}

export async function getLocalRuntimeJob(jobId: string, scope?: LocalModelsScope): Promise<LocalRuntimeJob> {
  void scope
  return {
    job_id: jobId,
    kind: 'model-download',
    target: '',
    model_id: null,
    status: 'error',
    phase: '',
    detail: '',
    total_bytes: null,
    done_bytes: 0,
    error: 'Local model runtime is not available in Vikram'
  }
}

export async function getLocalModelsJobs(scope?: LocalModelsScope): Promise<{ jobs: LocalRuntimeJob[] }> {
  void scope
  return { jobs: [] }
}

export function pauseLocalDownload(jobId: string, scope?: LocalModelsScope): Promise<{ ok: boolean; paused: boolean }> {
  void jobId
  void scope
  vikramUnavailable('Local model downloads')
}

export function resumeLocalDownload(
  jobId: string,
  scope?: LocalModelsScope
): Promise<{ ok: boolean; resumed: boolean }> {
  void jobId
  void scope
  vikramUnavailable('Local model downloads')
}

export function activateLocalModel(modelId: string, scope?: LocalModelsScope): Promise<{ job_id: string }> {
  void modelId
  void scope
  vikramUnavailable('Local model activation')
}

export function ejectLocalModel(modelId: string, scope?: LocalModelsScope): Promise<{ ok: boolean }> {
  void modelId
  void scope
  vikramUnavailable('Local model ejection')
}

export function setLocalServer(action: 'start' | 'stop', scope?: LocalModelsScope): Promise<{ ok: boolean }> {
  void action
  void scope
  vikramUnavailable('Local model server')
}

// ── Hugging Face browser + sideload ─────────────────────────────

export interface HFSearchHit {
  repo: string
  downloads: number
  likes: number
  updated: string
  gated: boolean
}

export interface HFFileGroup {
  label: string
  paths: string[]
  total_bytes: number
  fit: 'fits-gpu' | 'needs-ram' | 'too-big' | 'unknown'
}

export async function searchHFModels(
  q: string,
  limit: number = 20,
  scope?: LocalModelsScope
): Promise<{ hits: HFSearchHit[] }> {
  void q
  void limit
  void scope
  return { hits: [] }
}

export async function listHFRepoFiles(repo: string, scope?: LocalModelsScope): Promise<{ files: HFFileGroup[] }> {
  void repo
  void scope
  return { files: [] }
}

export function downloadBrowsedModel(
  repo: string,
  paths: string[],
  scope?: LocalModelsScope
): Promise<{ already_downloaded?: boolean; job_id: null | string; model_id: string }> {
  void repo
  void paths
  void scope
  vikramUnavailable('Local model downloads')
}

export function sideloadLocalModel(
  path: string,
  scope?: LocalModelsScope
): Promise<{ already_present?: boolean; model_id: string; ok: boolean }> {
  void path
  void scope
  vikramUnavailable('Sideloading local models')
}
