import type { ModelOptionsResult } from '@hermes/shared'

import type {
  AnalyticsResponse,
  AuxiliaryModelsResponse,
  MoaConfigResponse,
  ModelAssignmentRequest,
  ModelAssignmentResponse,
  ModelInfoResponse
} from '@/types/hermes'

import type { ProfileScope } from './client'
import { v2Fetch, vikramUnavailable } from '@/lib/vikram-client'

export async function getGlobalModelInfo(profile?: ProfileScope): Promise<ModelInfoResponse> {
  void profile
  const cfg = await v2Fetch<Record<string, unknown>>('/v2/config').catch(() => ({} as Record<string, unknown>))
  const provider = typeof cfg.provider === 'string' && cfg.provider ? cfg.provider : 'vikram'
  const model = typeof cfg.model === 'string' && cfg.model ? cfg.model : 'default'
  return {
    model,
    provider,
    capabilities: {}
  }
}

export function getUsageAnalytics(days = 30, profile?: ProfileScope): Promise<AnalyticsResponse> {
  void days
  void profile
  vikramUnavailable('Usage analytics')
}

export async function getGlobalModelOptions(
  opts?: {
    refresh?: boolean
    pickerUsage?: boolean
    includeUnconfigured?: boolean
    explicitOnly?: boolean
  },
  profile?: ProfileScope
): Promise<ModelOptionsResult> {
  void opts
  void profile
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
    const label = (typeof rec.name === 'string' && rec.name.trim()) ||
      (typeof rec.provider === 'string' && rec.provider.trim()) ||
      defaultProvider
    const slug = (typeof rec.provider === 'string' && rec.provider.trim()) ||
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
  return {
    providers,
    ...(currentModel ? { model: currentModel } : {}),
    provider: activeProvider
  }
}

export interface RecommendedDefaultModel {
  provider: string
  model: string
  /** True/false for Nous (free vs paid tier); null for other providers. */
  free_tier: boolean | null
}

export function getRecommendedDefaultModel(provider: string, profile?: ProfileScope): Promise<RecommendedDefaultModel> {
  void provider
  void profile
  vikramUnavailable('Recommended default model')
}

export async function setGlobalModel(
  provider: string,
  model: string
): Promise<{ ok: boolean; provider: string; model: string }> {
  await v2Fetch('/v2/config/provider', {
    method: 'POST',
    headers: { 'Content-Type': 'application/json' },
    body: JSON.stringify({ provider, model })
  })
  return { ok: true, provider, model }
}

export async function getAuxiliaryModels(profile?: ProfileScope): Promise<AuxiliaryModelsResponse> {
  void profile
  const cfg = await v2Fetch<Record<string, unknown>>('/v2/config').catch(() => ({} as Record<string, unknown>))
  const provider = typeof cfg.provider === 'string' && cfg.provider ? cfg.provider : 'vikram'
  const model = typeof cfg.model === 'string' && cfg.model ? cfg.model : 'default'
  return { main: { model, provider }, tasks: [] }
}

export async function getMoaModels(profile?: ProfileScope): Promise<MoaConfigResponse> {
  void profile
  return {
    default_preset: 'default',
    active_preset: 'default',
    presets: {},
    aggregator: { provider: 'vikram', model: 'default' },
    aggregator_temperature: 0.7,
    degraded_reference_policy: 'loud',
    enabled: false,
    reference_models: [],
    reference_temperature: 0.7,
    reference_timeout: null
  } as unknown as MoaConfigResponse
}

export function saveMoaModels(
  body: MoaConfigResponse,
  profile?: ProfileScope
): Promise<MoaConfigResponse & { ok: boolean }> {
  void body
  void profile
  vikramUnavailable('Mixture-of-agents models')
}

export async function setModelAssignment(
  body: ModelAssignmentRequest,
  profile?: ProfileScope
): Promise<ModelAssignmentResponse> {
  void profile
  await v2Fetch('/v2/config/provider', {
    method: 'POST',
    headers: { 'Content-Type': 'application/json' },
    body: JSON.stringify(body)
  })
  return { ok: true } as ModelAssignmentResponse
}
