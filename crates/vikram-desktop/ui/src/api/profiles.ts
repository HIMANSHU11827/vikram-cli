import type {
  ProfileCreatePayload,
  ProfileDesktopOverlay,
  ProfileSetupCommand,
  ProfileSoul,
  ProfilesResponse
} from '@/types/hermes'

import type { ProfileScope } from './client'
import { vikramUnavailable } from '@/lib/vikram-client'

export const PROFILE_CREATE_TIMEOUT_MS = 300_000

export async function getProfiles(scope?: ProfileScope): Promise<ProfilesResponse> {
  void scope
  return {
    profiles: [
      {
        has_env: true,
        is_default: true,
        model: null,
        name: 'default',
        path: '',
        provider: null,
        skill_count: 0
      }
    ]
  }
}

/** A connection's unscoped status. Vikram serves one workspace, not per-profile gateways. */
export async function getConnectionServedProfiles(connectionId: string): Promise<{ gateway_shared_with?: null | string[] }> {
  void connectionId
  return {}
}

export function createProfile(
  body: ProfileCreatePayload,
  scope?: ProfileScope
): Promise<{ name: string; ok: boolean; path: string; soul_set?: boolean }> {
  void body
  void scope
  vikramUnavailable('Multiple profiles')
}

export function renameProfile(
  name: string,
  newName: string,
  scope?: ProfileScope
): Promise<{ name: string; ok: boolean; path: string }> {
  void name
  void newName
  void scope
  vikramUnavailable('Multiple profiles')
}

export function deleteProfile(name: string, scope?: ProfileScope): Promise<{ ok: boolean; path: string }> {
  void name
  void scope
  vikramUnavailable('Multiple profiles')
}

export async function getProfileSoul(name: string, scope?: ProfileScope): Promise<ProfileSoul> {
  void name
  void scope
  return { content: '', exists: false }
}

export function updateProfileSoul(name: string, content: string, scope?: ProfileScope): Promise<{ ok: boolean }> {
  void name
  void content
  void scope
  vikramUnavailable('Multiple profiles')
}

export async function getProfileSetupCommand(name: string): Promise<ProfileSetupCommand> {
  void name
  return { command: '' }
}

export function exportProfileArchive(
  name: string,
  opts: { extraFiles?: Record<string, string>; output?: string } = {}
): Promise<{ archive: string; ok: boolean }> {
  void name
  void opts
  vikramUnavailable('Profile export')
}

export function importProfileArchive(
  archive: string,
  name?: string
): Promise<{ desktop: null | ProfileDesktopOverlay; name: string; ok: boolean; path: string }> {
  void archive
  void name
  vikramUnavailable('Profile import')
}
