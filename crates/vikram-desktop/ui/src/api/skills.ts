import type { OfficialSkillInfo, SkillInfo, StarmapGraph } from '@/types/hermes'
import type { ActionResponse } from '@/types/hermes'
import type { SkillHubPreview, SkillHubScanResult, SkillHubSearchResponse, SkillHubSourcesResponse } from '@/types/skill-hub'

import type { ProfileScope } from './client'
import { v2Fetch, vikramUnavailable } from '@/lib/vikram-client'

export async function getSkills(_profile?: ProfileScope): Promise<SkillInfo[]> {
  const [runtimeRes, storeRes] = await Promise.all([
    v2Fetch<{ skills?: Array<Partial<SkillInfo> & Record<string, unknown>> }>('/v2/runtime/skills').catch(() => ({
      skills: []
    })),
    v2Fetch<{ skills?: Array<Partial<SkillInfo> & Record<string, unknown>> }>('/v2/skills').catch(() => ({
      skills: []
    }))
  ])
  const merged = new Map<string, Partial<SkillInfo> & Record<string, unknown>>()
  for (const s of Array.isArray(storeRes?.skills) ? storeRes.skills : []) {
    const name = String(s?.name ?? '')
    if (name) merged.set(name, s)
  }
  for (const s of Array.isArray(runtimeRes?.skills) ? runtimeRes.skills : []) {
    const name = String(s?.name ?? '')
    if (name) merged.set(name, s)
  }
  return [...merged.values()].map(s => ({
    ...s,
    category: typeof s.category === 'string' && s.category ? s.category : 'general',
    description:
      typeof s.description === 'string' ? s.description : typeof s.desc === 'string' ? s.desc : '',
    enabled: s.enabled !== false,
    name: String(s.name ?? ''),
    provenance:
      s.provenance ?? (s.source === 'builtin' ? 'bundled' : s.source === 'external' ? 'external' : 'agent')
  }))
}

/** Raw SKILL.md text (frontmatter included) for a skill on disk. */
export function getSkillContent(
  name: string,
  _profile?: ProfileScope
): Promise<{ content: string; name: string; path: string }> {
  return v2Fetch<{ content: string; name: string; path: string }>(
    `/v2/skills/detail?name=${encodeURIComponent(name)}`
  )
}

export async function setSkillEnabled(
  name: string,
  enabled: boolean,
  _profile?: ProfileScope
): Promise<{ ok: boolean; name: string; enabled: boolean }> {
  const res = await v2Fetch<{ ok: boolean }>('/v2/skills/toggle', {
    method: 'POST',
    headers: { 'Content-Type': 'application/json' },
    body: JSON.stringify({ name, enabled })
  })
  return { ok: res.ok, name, enabled }
}

export function setSkillLocked(name: string, locked: boolean, _profile?: ProfileScope): Promise<{ ok: boolean; name: string; locked: boolean }> {
  void name
  void locked
  vikramUnavailable('Skill locking')
}

export function getStarmapGraph(): Promise<StarmapGraph> {
  vikramUnavailable('Learning graph')
}

export interface LearningNodeDetail {
  content: string
  kind: 'memory' | 'skill'
  label: string
  ok: boolean
}

export function getLearningNode(id: string, _profile?: ProfileScope): Promise<LearningNodeDetail> {
  void id
  vikramUnavailable('Learning graph')
}

export function deleteLearningNode(id: string, _profile?: ProfileScope): Promise<{ message: string; ok: boolean }> {
  void id
  vikramUnavailable('Learning graph')
}

export function editLearningNode(
  id: string,
  content: string,
  _profile?: ProfileScope
): Promise<{ message: string; ok: boolean }> {
  void id
  void content
  vikramUnavailable('Learning graph')
}

export function getOfficialSkills(_profile?: ProfileScope): Promise<{ skills: OfficialSkillInfo[] }> {
  return Promise.resolve({ skills: [] })
}

export interface SkillHubUpdate {
  name: string
  identifier: string
  source: string
}

export function getSkillHubUpdates(_profile?: ProfileScope): Promise<{ updates: SkillHubUpdate[] }> {
  return Promise.resolve({ updates: [] })
}

export function getSkillHubSources(_profile?: null | string): Promise<SkillHubSourcesResponse> {
  return Promise.resolve({ sources: [], index_available: false, featured: [], installed: {} })
}

export function searchSkillsHub(
  query: string,
  source = 'all',
  limit = 20,
  _profile?: null | string
): Promise<SkillHubSearchResponse> {
  void query
  void source
  void limit
  return Promise.resolve({ results: [], source_counts: {}, timed_out: [], installed: {} })
}

export function previewSkillHub(identifier: string, _profile?: ProfileScope): Promise<SkillHubPreview> {
  void identifier
  vikramUnavailable('Skills hub')
}

export function scanSkillHub(identifier: string, _profile?: null | string): Promise<SkillHubScanResult> {
  void identifier
  vikramUnavailable('Skills hub')
}

export function installSkillFromHub(identifier: string, _profile?: ProfileScope): Promise<ActionResponse> {
  void identifier
  vikramUnavailable('Skills hub')
}

export function uninstallSkillFromHub(name: string, _profile?: ProfileScope): Promise<ActionResponse> {
  void name
  vikramUnavailable('Skills hub')
}

export function updateSkillsFromHub(_profile?: ProfileScope): Promise<ActionResponse> {
  vikramUnavailable('Skills hub')
}
