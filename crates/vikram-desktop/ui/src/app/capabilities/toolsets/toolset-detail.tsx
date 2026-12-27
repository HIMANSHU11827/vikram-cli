import { compactNumber } from '@hermes/shared'
import type { ReactNode } from 'react'
import { useNavigate } from 'react-router'

import { Badge } from '@/components/ui/badge'
import { Button } from '@/components/ui/button'
import { type ProfileScope, profileScopeKey } from '@/hermes'
import { useI18n } from '@/i18n'
import { usePortalShell } from '@/store/shell-variant'
import type { ToolsetInfo } from '@/types/hermes'

import { ToolChip } from '../../master-detail'
import { PanelPill } from '../../overlays/panel'
import { SETTINGS_ROUTE } from '../../routes'
import { BrowserRealProfilePanel } from '../../settings/browser-real-profile-panel'
import { ComputerUsePanel } from '../../settings/computer-use-panel'
import { asText, toolNames, toolsetDisplayLabel } from '../../settings/helpers'
import { TerminalBackendPanel } from '../../settings/terminal-backend-panel'
import { ToolsetConfigPanel } from '../../settings/toolset-config-panel'
import { DetailHeader } from '../primitives'

import { toolsetInputSchema } from './toolsets-data'

function ToolsetSchemaSection({ schema }: { schema: Record<string, unknown> }) {
  const properties =
    schema.properties && typeof schema.properties === 'object' && !Array.isArray(schema.properties)
      ? (schema.properties as Record<string, unknown>)
      : null
  const required = new Set(Array.isArray(schema.required) ? schema.required.filter((v): v is string => typeof v === 'string') : [])
  const entries = properties ? Object.entries(properties) : []

  return (
    <section className="space-y-2">
      <h4 className="text-xs font-medium uppercase tracking-wider text-(--ui-text-tertiary)">Parameters</h4>
      {entries.length > 0 ? (
        <div className="divide-y divide-(--ui-stroke-tertiary) rounded-md border border-(--ui-stroke-tertiary) bg-(--ui-bg-quinary)/40">
          {entries.map(([key, value]) => {
            const prop = value && typeof value === 'object' && !Array.isArray(value) ? (value as Record<string, unknown>) : {}
            const type = typeof prop.type === 'string' ? prop.type : Array.isArray(prop.type) ? prop.type.join(' | ') : undefined
            const desc = typeof prop.description === 'string' ? prop.description : undefined

            return (
              <div className="space-y-0.5 px-3 py-2" key={key}>
                <div className="flex flex-wrap items-center gap-1.5">
                  <code className="font-mono text-xs font-medium text-foreground">{key}</code>
                  {type && (
                    <Badge size="xs" variant="muted">
                      {type}
                    </Badge>
                  )}
                  {required.has(key) && (
                    <Badge size="xs" variant="warn">
                      required
                    </Badge>
                  )}
                </div>
                {desc && (
                  <p className="text-[length:var(--conversation-caption-font-size)] leading-(--conversation-caption-line-height) text-(--ui-text-tertiary)">
                    {desc}
                  </p>
                )}
              </div>
            )
          })}
        </div>
      ) : (
        <pre className="overflow-x-auto rounded-md border border-(--ui-stroke-tertiary) bg-(--ui-bg-quinary) p-3 font-mono text-[0.72rem] leading-relaxed text-(--ui-text-secondary)">
          {JSON.stringify(schema, null, 2)}
        </pre>
      )}
    </section>
  )
}

export function ToolsetDetail({
  toolset,
  toolCalls,
  onConfiguredChange,
  profile,
  configure = true,
  embedded = false,
  groupLabel,
  headerAction
}: {
  toolset: ToolsetInfo
  toolCalls: Record<string, number>
  onConfiguredChange?: () => void
  profile?: ProfileScope
  configure?: boolean
  /** Inside a list row that already shows the name, description and tools: only the settings below them. */
  embedded?: boolean
  /** Optional group/toolset badge shown in the detail header. */
  groupLabel?: string
  /** Optional action (e.g. On/Off toggle) rendered in the detail header. */
  headerAction?: ReactNode
}) {
  const { t } = useI18n()
  const navigate = useNavigate()
  const portal = usePortalShell()
  const tools = toolNames(toolset)
  const label = toolsetDisplayLabel(toolset)
  const schema = toolsetInputSchema(toolset)

  return (
    <>
      {/* "Configured" as a resting state is noise — only the warn state earns a pill. */}
      {!embedded && (
        <div className="flex items-start justify-between gap-4">
          <div className="min-w-0 flex-1">
            <DetailHeader
              description={asText(toolset.description) || t.skills.noDescription}
              pills={
                <>
                  {groupLabel && (
                    <Badge size="default" variant="muted">
                      {groupLabel}
                    </Badge>
                  )}
                  {!toolset.configured && <PanelPill tone="warn">{t.skills.needsKeys}</PanelPill>}
                </>
              }
              title={label}
            />
          </div>
          {headerAction && <div className="shrink-0 pt-0.5">{headerAction}</div>}
        </div>
      )}
      {!embedded && tools.length > 0 && (
        <div className="flex flex-wrap gap-1">
          {tools.map(name => (
            <ToolChip key={name}>
              {name}
              {(toolCalls[name] ?? 0) > 0 && (
                <span className="ml-1 text-(--ui-text-quaternary)">×{compactNumber(toolCalls[name])}</span>
              )}
            </ToolChip>
          ))}
        </div>
      )}
      {!embedded && schema && <ToolsetSchemaSection schema={schema} />}
      {configure && toolset.name === 'vision' && (
        // Vision has no provider matrix — model resolution runs through the
        // auxiliary model config. Point at the actual home (Settings → Models,
        // aux "vision" row) via an internal deep link instead of leaving the
        // detail pane empty.
        <div className="grid gap-1.5">
          <p className="text-[length:var(--conversation-caption-font-size)] text-(--ui-text-tertiary)">
            {t.skills.visionModelHint}
          </p>
          <div>
            <Button
              onClick={() => {
                const query = new URLSearchParams({ tab: 'config:model', aux: 'vision' })

                // Classic has no per-agent settings page: its link is main's, to the app's Settings.
                if (portal && profile) {
                  query.set('agentProfile', typeof profile === 'string' ? profile : (profile.profile ?? 'default'))
                  query.set('panel', 'settings')

                  if (typeof profile === 'object' && profile.connectionId) {
                    query.set('connection', profile.connectionId)
                  }
                }

                navigate(`${SETTINGS_ROUTE}?${query}`)
              }}
              size="xs"
              variant="textStrong"
            >
              {t.skills.visionModelLink}
            </Button>
          </div>
        </div>
      )}
      {configure && toolset.name === 'computer_use' && (
        <ComputerUsePanel onConfiguredChange={onConfiguredChange} profile={profile} />
      )}
      {/* Real-profile consent toggle ABOVE the backend/provider matrix — the
          config option users kept missing because its only GUI home was the
          generic Settings → Config editor. */}
      {configure && toolset.name === 'browser' && <BrowserRealProfilePanel profile={profile} />}
      {configure && toolset.name === 'terminal' && (
        <TerminalBackendPanel
          key={profileScopeKey(profile)}
          onConfiguredChange={onConfiguredChange}
          profile={profile}
        />
      )}
      {configure && (
        <ToolsetConfigPanel
          key={`${toolset.name}:${profileScopeKey(profile)}`}
          onConfiguredChange={onConfiguredChange}
          profile={profile}
          toolset={toolset.name}
        />
      )}
    </>
  )
}
