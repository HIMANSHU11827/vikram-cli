import { compactNumber } from '@hermes/shared'
import { useStore } from '@nanostores/react'
import { useCallback, useMemo, useState } from 'react'

import { Badge } from '@/components/ui/badge'
import { Button } from '@/components/ui/button'
import { Codicon } from '@/components/ui/codicon'
import { Dialog, DialogContent, DialogTitle } from '@/components/ui/dialog'
import { RowButton } from '@/components/ui/row-button'
import { type ProfileScope, setToolsetEnabled } from '@/hermes'
import { useI18n } from '@/i18n'
import { isDesktopToolsetVisible } from '@/lib/desktop-toolsets'
import { isBrowserHostedDesktop } from '@/lib/platform'
import { queryClient } from '@/lib/query-client'
import { invalidateSlashCompletions } from '@/lib/slash-completion-cache'
import { cn } from '@/lib/utils'
import { notify, notifyError } from '@/store/notifications'
import { $capabilitiesManagedPerAgent } from '@/store/shell-policy'
import type { ToolsetInfo } from '@/types/hermes'

import { DetailColumn, ListColumn, MasterDetail } from '../../master-detail'
import { asText, toolNames, toolsetDisplayLabel } from '../../settings/helpers'
import { CatalogSwitch } from '../catalog/catalog-switch'
import { CapabilityEmpty } from '../primitives'
import { CapabilitySearch } from '../ui/capability-search'
import { CatalogSurface, type CatalogSurfaceItem, type CatalogSurfaceSection } from '../ui/catalog-surface'

import { useToolCalls } from './tool-calls'
import { ToolsetDetail } from './toolset-detail'
import {
  filteredToolsets,
  TOOLSET_ESSENTIALS,
  TOOLSET_FEATURE_COUNT,
  TOOLSET_FEATURE_MIN,
  TOOLSET_MORE_THEME,
  TOOLSET_THEMES,
  toolsetCalls,
  toolsetGroup,
  TOOLSETS_QUERY_KEY,
  toolsetsQueryKey,
  toolsetTheme,
  type ToolsetThemeId
} from './toolsets-data'

interface ToolsetsTabProps {
  /** The scope's toolset list, straight from the shell's query. */
  toolsets: ToolsetInfo[]
  /** Inventory and usage belong to this connection/profile, not all agents. */
  profile: ProfileScope
  query: string
  onQueryChange: (query: string) => void
  /** Data-derived "Try …" placeholder nudges. */
  hints?: string[]
}

/** Classic management catalog; redesigned mode uses it as read-only inventory. */
export function ToolsetsTab({ hints, onQueryChange, profile, query, toolsets }: ToolsetsTabProps) {
  const { t } = useI18n()
  const readOnly = useStore($capabilitiesManagedPerAgent)
  const [bulkBusy, setBulkBusy] = useState(false)
  const ts = t.catalog.toolsets
  const toolCalls = useToolCalls(profile)
  const [selectedToolset, setSelectedToolset] = useState<string | null>(null)
  const [selectedGroup, setSelectedGroup] = useState<string | null>(null)
  const [detailOpen, setDetailOpen] = useState(false)
  const browserHosted = isBrowserHostedDesktop()

  const themeLabels = useMemo<Record<ToolsetThemeId, string>>(
    () => ({
      work: ts.themes.work.label,
      create: ts.themes.create.label,
      recall: ts.themes.recall.label,
      connect: ts.themes.connect.label,
      more: ts.themes.more.label
    }),
    [ts]
  )

  const setToolsets = useCallback(
    (fn: (cur: ToolsetInfo[] | undefined) => ToolsetInfo[] | undefined) =>
      queryClient.setQueryData<ToolsetInfo[]>(toolsetsQueryKey(profile), prev => fn(prev) ?? prev),
    [profile]
  )

  const refreshToolsets = useCallback(() => {
    void queryClient.invalidateQueries({ queryKey: TOOLSETS_QUERY_KEY })
  }, [])

  const bulkToolsets = useMemo(() => toolsets.filter(ts => isDesktopToolsetVisible(ts.name)), [toolsets])

  async function handleToggleToolset(toolset: ToolsetInfo, enabled: boolean) {
    setToolsets(current => current?.map(row => (row.name === toolset.name ? { ...row, enabled } : row)))

    try {
      await setToolsetEnabled(toolset.name, enabled, profile)
    } catch (err) {
      setToolsets(current =>
        current?.map(row => (row.name === toolset.name ? { ...row, enabled: toolset.enabled } : row))
      )
      notifyError(err, t.skills.failedToUpdate(toolsetDisplayLabel(toolset)))
    }
  }

  // The backend saves a shared disabled list: bulk writes remain sequential.
  async function bulkApply(targets: ToolsetInfo[], enabled: boolean) {
    if (bulkBusy || targets.length === 0) {
      return
    }

    setBulkBusy(true)
    let done = 0

    try {
      for (const row of targets) {
        await setToolsetEnabled(row.name, enabled, profile)
        setToolsets(cur => cur?.map(r => (r.name === row.name ? { ...r, enabled } : r)))
        done += 1
      }

      notify({ kind: 'success', title: t.skills.bulkUpdated(done), message: '' })
    } catch (err) {
      notifyError(err, t.skills.failedToUpdate(t.skills.tabToolsets))
    } finally {
      invalidateSlashCompletions()
      setBulkBusy(false)
    }
  }

  // Most-used first; absent counts sort A–Z until the analytics scan lands.
  const visibleToolsets = useMemo(
    () => filteredToolsets(toolsets, query, toolCalls ?? {}, true),
    [query, toolCalls, toolsets]
  )

  const groups = useMemo(() => {
    const seen = new Map<string, string>()

    for (const row of toolsets) {
      if (!isDesktopToolsetVisible(row.name)) {
        continue
      }

      const group = toolsetGroup(row, themeLabels)

      if (!seen.has(group.id)) {
        seen.set(group.id, group.label)
      }
    }

    return Array.from(seen, ([id, label]) => ({ id, label }))
  }, [themeLabels, toolsets])

  const groupFilteredToolsets = useMemo(() => {
    if (!selectedGroup) {
      return visibleToolsets
    }

    return visibleToolsets.filter(row => toolsetGroup(row, themeLabels).id === selectedGroup)
  }, [selectedGroup, themeLabels, visibleToolsets])

  // Classic dialog's toolset; null when closed or when search filters it out.
  const activeToolset = useMemo(
    () => visibleToolsets.find(ts => ts.name === selectedToolset) ?? null,
    [selectedToolset, visibleToolsets]
  )

  // Master-detail selection defaults to the first visible row so the right pane
  // is populated immediately on desktop.
  const splitActiveToolset = useMemo(
    () => groupFilteredToolsets.find(row => row.name === selectedToolset) ?? groupFilteredToolsets[0] ?? null,
    [groupFilteredToolsets, selectedToolset]
  )

  // Same search row as every other Capabilities tab; it stays put when a query
  // empties the list.
  const search = (
    <header className="catalog-search-header shrink-0">
      <CapabilitySearch
        actions={
          browserHosted && (
            <CatalogSwitch
              aria-label={t.skills.all}
              checked={bulkToolsets.length > 0 && bulkToolsets.every(row => row.enabled)}
              disabled={bulkBusy}
              onCheckedChange={checked =>
                void bulkApply(
                  bulkToolsets.filter(row => row.enabled !== checked),
                  checked
                )
              }
            />
          )
        }
        hints={hints}
        onChange={onQueryChange}
        placeholder={t.skills.searchToolsets}
        scope={t.skills.tabToolsets}
        value={query}
      />
    </header>
  )

  if (visibleToolsets.length === 0) {
    return (
      <div className="flex h-full min-h-0 flex-col">
        {search}
        <CapabilityEmpty noun="tools" query={query} />
      </div>
    )
  }

  if (browserHosted) {
    const activeGroup = splitActiveToolset ? toolsetGroup(splitActiveToolset, themeLabels) : null
    const activeLabel = splitActiveToolset ? toolsetDisplayLabel(splitActiveToolset) : ''

    return (
      <div className="flex h-full min-h-0 flex-col">
        {search}
        <div
          className={cn(
            'min-h-0 flex-1',
            detailOpen ? '[&_aside]:max-sm:hidden' : '[&_main]:max-sm:hidden [&>.master-detail>section]:max-sm:hidden'
          )}
          data-toolsets-list
        >
          <MasterDetail resizeId="capabilities-split" split="wide">
            <ListColumn
              header={
                groups.length > 1 && (
                  <div className="mb-2 flex flex-wrap gap-1 px-1" role="group" aria-label={t.skills.tabToolsets}>
                    <button
                      aria-pressed={selectedGroup === null}
                      className={cn(
                        'rounded-md px-2 py-1 text-[0.7rem] font-medium transition-colors',
                        selectedGroup === null
                          ? 'bg-(--ui-row-active-background) text-foreground'
                          : 'text-(--ui-text-tertiary) hover:bg-(--ui-control-active-background) hover:text-foreground'
                      )}
                      onClick={() => setSelectedGroup(null)}
                      type="button"
                    >
                      {t.skills.all}
                    </button>
                    {groups.map(group => (
                      <button
                        aria-pressed={selectedGroup === group.id}
                        className={cn(
                          'rounded-md px-2 py-1 text-[0.7rem] font-medium transition-colors',
                          selectedGroup === group.id
                            ? 'bg-(--ui-row-active-background) text-foreground'
                            : 'text-(--ui-text-tertiary) hover:bg-(--ui-control-active-background) hover:text-foreground'
                        )}
                        key={group.id}
                        onClick={() => setSelectedGroup(current => (current === group.id ? null : group.id))}
                        type="button"
                      >
                        {group.label}
                      </button>
                    ))}
                  </div>
                )
              }
            >
              {groupFilteredToolsets.length === 0 ? (
                <CapabilityEmpty noun="tools" query={query} />
              ) : (
                groupFilteredToolsets.map(row => {
                  const label = toolsetDisplayLabel(row)
                  const selected = splitActiveToolset?.name === row.name
                  const group = toolsetGroup(row, themeLabels)
                  const calls = toolCalls ? toolsetCalls(row, toolCalls) : 0

                  return (
                    <div
                      className={cn(
                        'row-hover relative flex w-full min-w-0 items-start gap-3 rounded-md px-2 py-2 text-left',
                        selected && 'bg-(--ui-row-active-background)'
                      )}
                      data-toolset-id={row.name}
                      key={row.name}
                    >
                      <RowButton
                        aria-label={label}
                        aria-pressed={selected}
                        className="absolute inset-0 rounded-md focus-visible:outline-2 focus-visible:outline-primary focus-visible:-outline-offset-2"
                        onClick={() => {
                          setSelectedToolset(row.name)
                          setDetailOpen(true)
                        }}
                      />
                      <Codicon className="mt-0.5 shrink-0 text-(--ui-text-tertiary)" name="tools" size="1.1rem" />
                      <span className="pointer-events-none min-w-0 flex-1">
                        <span className="flex items-center gap-2">
                          <span className="min-w-0 flex-1 truncate text-[0.78rem] font-medium">{label}</span>
                          <Badge size="xs" variant={row.enabled ? 'success' : 'muted'}>
                            {row.enabled ? t.common.on : t.common.off}
                          </Badge>
                        </span>
                        <span className="mt-1 line-clamp-2 text-[length:var(--conversation-caption-font-size)] leading-(--conversation-caption-line-height) text-(--ui-text-tertiary)">
                          {asText(row.description) || t.skills.noDescription}
                        </span>
                        <span className="mt-1.5 flex items-center gap-2 text-[0.65rem] text-(--ui-text-quaternary)">
                          <Badge size="xs" variant="outline">
                            {group.label}
                          </Badge>
                          {calls > 0 && <span className="ml-auto">{ts.callCount(compactNumber(calls), calls)}</span>}
                        </span>
                      </span>
                    </div>
                  )
                })
              )}
            </ListColumn>
            <DetailColumn>
              <div className="sm:hidden">
                <Button onClick={() => setDetailOpen(false)} size="sm" variant="text">
                  <Codicon name="arrow-left" />
                  {t.catalog.back}
                </Button>
              </div>
              {splitActiveToolset ? (
                <ToolsetDetail
                  configure={!readOnly}
                  groupLabel={activeGroup?.label}
                  headerAction={
                    <div className="flex items-center gap-2">
                      <span className="text-xs text-(--ui-text-tertiary)">
                        {splitActiveToolset.enabled ? t.common.on : t.common.off}
                      </span>
                      <CatalogSwitch
                        aria-label={t.skills.toggleToolset(activeLabel, !splitActiveToolset.enabled)}
                        checked={splitActiveToolset.enabled}
                        disabled={bulkBusy}
                        onCheckedChange={checked => void handleToggleToolset(splitActiveToolset, checked)}
                      />
                    </div>
                  }
                  onConfiguredChange={refreshToolsets}
                  profile={profile}
                  toolCalls={toolCalls ?? {}}
                  toolset={splitActiveToolset}
                />
              ) : (
                <CapabilityEmpty noun="tools" query={query} />
              )}
            </DetailColumn>
          </MasterDetail>
        </div>
      </div>
    )
  }

  const item = (toolset: ToolsetInfo, layout: CatalogSurfaceSection['layout']): CatalogSurfaceItem => {
    const calls = toolCalls ? toolsetCalls(toolset, toolCalls) : 0
    const count = toolNames(toolset).length
    const tools = ts.toolCount(count)
    const label = toolsetDisplayLabel(toolset)

    return {
      id: toolset.name,
      name: label,
      description: asText(toolset.description),
      eyebrow: count ? tools : undefined,
      badge: calls > 0 ? ts.callCount(compactNumber(calls), calls) : layout === 'list' && count ? tools : undefined,
      action: !readOnly && (
        <CatalogSwitch
          aria-label={t.skills.toggleToolset(label, !toolset.enabled)}
          checked={toolset.enabled}
          disabled={bulkBusy}
          onCheckedChange={checked => void handleToggleToolset(toolset, checked)}
        />
      ),
      onOpen: () => setSelectedToolset(toolset.name)
    }
  }

  // The feature row is the four most-used toolsets once there is real usage to
  // rank by; before that it's the essentials. Everything else sits under what it does.
  const used = visibleToolsets.slice(0, TOOLSET_FEATURE_COUNT)

  const ranked =
    !!toolCalls && used.length === TOOLSET_FEATURE_COUNT && used.every(toolset => toolsetCalls(toolset, toolCalls) > 0)

  const featured =
    query || visibleToolsets.length <= TOOLSET_FEATURE_MIN
      ? []
      : ranked
        ? used
        : visibleToolsets.filter(toolset => TOOLSET_ESSENTIALS.includes(toolset.name))

  const rest = visibleToolsets.filter(toolset => !featured.includes(toolset))

  const sections: CatalogSurfaceSection[] = [
    {
      id: 'featured',
      label: ranked ? ts.mostUsed : ts.essentials,
      blurb: ranked ? ts.mostUsedBlurb : ts.essentialsBlurb,
      layout: 'feature',
      items: featured.map(toolset => item(toolset, 'feature'))
    },
    ...[...TOOLSET_THEMES, TOOLSET_MORE_THEME].map(theme => ({
      id: theme.id,
      label: ts.themes[theme.id].label,
      blurb: ts.themes[theme.id].blurb,
      layout: 'list' as const,
      items: rest.filter(toolset => toolsetTheme(toolset.name).id === theme.id).map(toolset => item(toolset, 'list'))
    }))
  ]

  return (
    <div className="flex h-full min-h-0 flex-col">
      {search}
      <CatalogSurface
        actions={
          !readOnly && (
            <CatalogSwitch
              aria-label={t.skills.all}
              checked={bulkToolsets.length > 0 && bulkToolsets.every(ts => ts.enabled)}
              disabled={bulkBusy}
              onCheckedChange={checked =>
                void bulkApply(
                  bulkToolsets.filter(row => row.enabled !== checked),
                  checked
                )
              }
            />
          )
        }
        kind="plugins"
        sections={sections}
      />
      <Dialog
        onOpenChange={open => {
          if (!open) {
            setSelectedToolset(null)
          }
        }}
        open={selectedToolset !== null}
      >
        <DialogContent className="max-w-2xl">
          <DialogTitle className="sr-only">
            {activeToolset ? toolsetDisplayLabel(activeToolset) : t.skills.tabToolsets}
          </DialogTitle>
          {activeToolset && (
            <ToolsetDetail
              configure={!readOnly}
              onConfiguredChange={refreshToolsets}
              profile={profile}
              toolCalls={toolCalls ?? {}}
              toolset={activeToolset}
            />
          )}
        </DialogContent>
      </Dialog>
    </div>
  )
}
