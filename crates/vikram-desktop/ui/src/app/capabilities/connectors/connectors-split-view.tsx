import { type McpServerRuntimeRow, type McpServerSummary } from '@hermes/shared'
import { useQuery } from '@tanstack/react-query'
import { useMemo, useState } from 'react'

import { PanelEmpty } from '@/app/overlays/panel'
import { PageLoader } from '@/components/page-loader'
import { Button } from '@/components/ui/button'
import { ConfirmDialog } from '@/components/ui/confirm-dialog'
import { Dialog, DialogContent, DialogDescription, DialogTitle } from '@/components/ui/dialog'
import { Switch } from '@/components/ui/switch'
import { type McpTestResult, type ProfileScope, profileScopeKey, saveMcpServerEnabled, testMcpServer } from '@/hermes'
import { useI18n } from '@/i18n'
import { Loader2, Plus, RefreshCw, Trash2 } from '@/lib/icons'
import { queryClient } from '@/lib/query-client'
import { cn } from '@/lib/utils'
import { v2Fetch } from '@/lib/vikram-client'
import { notify, notifyError } from '@/store/notifications'

import { CapRow, DetailColumn, ListColumn, ListStrip, MasterDetail, ToolChip } from '../../master-detail'
import { CapabilitySearch } from '../ui/capability-search'

import { type AddServerDraft, EMPTY_ADD_DRAFT, entryOfDraft, isDraftComplete } from './add-server-draft'
import { AddServerForm } from './add-server-form'
import { listMcpServers, mcpServerStatus, setMcpBearerToken } from './data/rpc'

interface ConnectorsSplitViewProps {
  agentControls?: boolean
  profile: ProfileScope
}

type ProbeEntry = McpTestResult | 'probing'

export function ConnectorsSplitView({ agentControls = true, profile }: ConnectorsSplitViewProps) {
  const { t } = useI18n()
  const copy = t.connectorsPage
  const mcpCopy = t.settings.mcp
  const scopeKey = profileScopeKey(profile)
  const queryKey = useMemo(() => ['vikram-connectors-mcp', scopeKey] as const, [scopeKey])

  const [query, setQuery] = useState('')
  const [selectedName, setSelectedName] = useState<string | null>(null)
  const [addOpen, setAddOpen] = useState(false)
  const [removeTarget, setRemoveTarget] = useState<McpServerSummary | null>(null)
  const [togglingName, setTogglingName] = useState<string | null>(null)
  const [probes, setProbes] = useState<Record<string, ProbeEntry>>({})

  const { data, isLoading, isError, refetch } = useQuery({
    queryKey,
    queryFn: async () => {
      const [list, runtime] = await Promise.all([listMcpServers(profile), mcpServerStatus(profile)])

      return {
        runtime: runtime.servers,
        servers: list.servers
      }
    },
    staleTime: 15_000
  })

  const servers = data?.servers ?? []
  const runtimeByName = useMemo(
    () => new Map<string, McpServerRuntimeRow>((data?.runtime ?? []).map(row => [row.name, row])),
    [data?.runtime]
  )

  const filtered = useMemo(() => {
    const q = query.trim().toLowerCase()

    if (!q) {
      return servers
    }

    return servers.filter(server => {
      const target = server.url ?? [server.command ?? '', ...(server.args ?? [])].join(' ')

      return (
        server.name.toLowerCase().includes(q) ||
        server.transport.toLowerCase().includes(q) ||
        target.toLowerCase().includes(q)
      )
    })
  }, [query, servers])

  const selected = useMemo(
    () => filtered.find(server => server.name === selectedName) ?? filtered[0] ?? null,
    [filtered, selectedName]
  )

  const handleToggle = async (server: McpServerSummary, enabled: boolean) => {
    if (!agentControls || togglingName === server.name) {
      return
    }

    setTogglingName(server.name)

    try {
      await saveMcpServerEnabled(server.name, enabled, profile)
      await queryClient.invalidateQueries({ queryKey })
    } catch (err) {
      notifyError(err, mcpCopy.saveFailed)
    } finally {
      setTogglingName(null)
    }
  }

  const handleTest = async (server: McpServerSummary) => {
    setProbes(current => ({ ...current, [server.name]: 'probing' }))

    try {
      const result = await testMcpServer(server.name, profile ?? undefined, { refresh: true })
      setProbes(current => ({ ...current, [server.name]: result }))
      await queryClient.invalidateQueries({ queryKey })
    } catch (err) {
      setProbes(current => ({
        ...current,
        [server.name]: { ok: false, error: err instanceof Error ? err.message : String(err), tools: [] }
      }))
    }
  }

  const addButton = (
    <Button onClick={() => setAddOpen(true)} size="xs" variant="outline">
      <Plus className="size-3.5" />
      {copy.add.action}
    </Button>
  )

  if (isLoading && !data) {
    return <PageLoader label={copy.page.loading} />
  }

  const selectedRuntime = selected ? runtimeByName.get(selected.name) : undefined
  const selectedProbe = selected ? probes[selected.name] : undefined

  return (
    <div className="capabilities-page flex h-full min-h-0 flex-col gap-3 pt-5 pb-2" data-slot="connectors-split-view">
      <CapabilitySearch
        actions={addButton}
        onChange={setQuery}
        placeholder={copy.searchPlaceholder(servers.length)}
        scope={copy.title}
        value={query}
      />

      {isError && (
        <div className="flex items-center justify-between rounded-md border border-(--ui-stroke-tertiary) px-3 py-2 text-xs text-destructive">
          <span>{copy.page.hostedFailedTitle}</span>
          <Button onClick={() => void refetch()} size="xs" variant="text">
            {copy.page.retry}
          </Button>
        </div>
      )}

      <div className="min-h-0 flex-1">
        <MasterDetail resizeId="capabilities-split" split="wide">
          <ListColumn
            header={
              <ListStrip
                left={
                  <span className="text-[0.68rem] text-muted-foreground/70">
                    {filtered.length} {filtered.length === 1 ? 'connector' : 'connectors'}
                  </span>
                }
              />
            }
          >
            {filtered.length === 0 ? (
              servers.length === 0 ? (
                <PanelEmpty action={addButton} icon="plug" title={copy.page.emptyTitle} />
              ) : (
                <PanelEmpty
                  action={
                    <Button onClick={() => setQuery('')} size="xs" variant="secondary">
                      {copy.page.clearSearch}
                    </Button>
                  }
                  description={copy.page.noMatchBody}
                  icon="search"
                  title={copy.page.noMatchTitle}
                />
              )
            ) : (
              filtered.map(server => {
                const runtime = runtimeByName.get(server.name)
                const subtitle = server.url ?? [server.command ?? '', ...(server.args ?? [])].join(' ').trim()

                return (
                  <CapRow
                    active={selected?.name === server.name}
                    busy={togglingName === server.name}
                    enabled={server.enabled}
                    key={server.name}
                    meta={runtime?.tools ? `${runtime.tools} tools` : server.transport}
                    onSelect={() => setSelectedName(server.name)}
                    onToggle={next => void handleToggle(server, next)}
                    subtitle={subtitle || server.transport}
                    title={server.name}
                  />
                )
              })
            )}
          </ListColumn>

          <DetailColumn>
            {selected ? (
              <ConnectorServerDetail
                agentControls={agentControls}
                onRemove={() => setRemoveTarget(selected)}
                onTest={() => void handleTest(selected)}
                onToggle={next => void handleToggle(selected, next)}
                probe={selectedProbe}
                runtime={selectedRuntime}
                server={selected}
                toggling={togglingName === selected.name}
              />
            ) : (
              <PanelEmpty action={addButton} icon="plug" title={copy.page.emptyTitle} />
            )}
          </DetailColumn>
        </MasterDetail>
      </div>

      <AddConnectorDialog
        existingNames={useMemo(() => new Set(servers.map(s => s.name)), [servers])}
        onAdded={name => {
          setSelectedName(name)
          void queryClient.invalidateQueries({ queryKey })
        }}
        onOpenChange={setAddOpen}
        open={addOpen}
        profile={profile}
      />

      <ConfirmDialog
        confirmLabel={mcpCopy.remove}
        description={copy.dialog.removeServerBody}
        destructive
        onClose={() => setRemoveTarget(null)}
        onConfirm={async () => {
          if (!removeTarget) {
            return
          }

          await v2Fetch('/v2/mcp/config/remove', {
            method: 'POST',
            headers: { 'Content-Type': 'application/json' },
            body: JSON.stringify({ name: removeTarget.name })
          })
          notify({ kind: 'info', message: `${removeTarget.name} removed` })
          if (selectedName === removeTarget.name) {
            setSelectedName(null)
          }
          await queryClient.invalidateQueries({ queryKey })
        }}
        open={removeTarget !== null}
        title={copy.dialog.removeServerTitle(removeTarget?.name ?? '')}
      />
    </div>
  )
}

function ConnectorServerDetail({
  agentControls,
  onRemove,
  onTest,
  onToggle,
  probe,
  runtime,
  server,
  toggling
}: {
  agentControls: boolean
  onRemove: () => void
  onTest: () => void
  onToggle: (enabled: boolean) => void
  probe?: ProbeEntry
  runtime?: McpServerRuntimeRow
  server: McpServerSummary
  toggling: boolean
}) {
  const { t } = useI18n()
  const mcpCopy = t.settings.mcp

  const testing = probe === 'probing'
  const testResult = probe && probe !== 'probing' ? probe : undefined
  const statusLabel = !server.enabled
    ? 'Disabled'
    : testing
      ? 'Testing…'
      : runtime?.status === 'connected' || testResult?.ok
        ? 'Connected'
        : runtime?.needs_auth
          ? 'Needs auth'
          : runtime?.status === 'failed' || (testResult !== undefined && !testResult.ok)
            ? 'Disconnected'
            : 'Configured'

  const statusTone =
    !server.enabled
      ? 'bg-(--ui-bg-quinary) text-(--ui-text-tertiary)'
      : statusLabel === 'Connected'
        ? 'bg-emerald-500/15 text-emerald-400'
        : statusLabel === 'Disconnected'
          ? 'bg-destructive/15 text-destructive'
          : 'bg-(--ui-bg-quinary) text-(--ui-text-secondary)'

  const targetValue = server.url ?? server.command ?? '—'
  const args = server.args ?? []

  return (
    <div className="space-y-5">
      <div className="flex flex-wrap items-start justify-between gap-3">
        <div className="min-w-0 space-y-1">
          <div className="flex flex-wrap items-center gap-2">
            <h2 className="text-base font-semibold text-foreground">{server.name}</h2>
            <ToolChip>{server.transport}</ToolChip>
            <span className={cn('rounded-full px-2 py-0.5 text-[0.65rem] font-medium', statusTone)}>
              {statusLabel}
            </span>
            {runtime?.tools ? (
              <span className="text-xs text-(--ui-text-tertiary)">{runtime.tools} tools</span>
            ) : null}
          </div>
        </div>

        <div className="flex items-center gap-2">
          <Switch
            aria-label={server.name}
            checked={server.enabled}
            disabled={!agentControls || toggling}
            onCheckedChange={onToggle}
          />
        </div>
      </div>

      <div className="flex flex-wrap items-center gap-2 border-y border-(--ui-stroke-tertiary) py-2.5">
        <Button disabled={testing} onClick={onTest} size="xs" variant="outline">
          {testing ? <Loader2 className="size-3.5 animate-spin" /> : <RefreshCw className="size-3.5" />}
          {testing ? 'Testing…' : mcpCopy.test}
        </Button>

        <Button
          className="ml-auto text-destructive hover:text-destructive"
          disabled={!agentControls}
          onClick={onRemove}
          size="xs"
          variant="text"
        >
          <Trash2 className="size-3.5" />
          {mcpCopy.remove}
        </Button>
      </div>

      {probe && probe !== 'probing' && (
        <div
          className={cn(
            'rounded-md border px-3 py-2 text-xs',
            probe.ok
              ? 'border-emerald-500/30 bg-emerald-500/10 text-emerald-300'
              : 'border-destructive/30 bg-destructive/10 text-destructive'
          )}
        >
          {probe.ok
            ? `Connection healthy${probe.tools.length > 0 ? ` (${probe.tools.length} tools discovered)` : ''}.`
            : probe.error || 'Connection check failed.'}
        </div>
      )}

      <dl className="grid gap-3 text-xs">
        <div className="grid gap-1">
          <dt className="font-medium text-(--ui-text-tertiary)">Transport</dt>
          <dd className="font-mono text-foreground">{server.transport}</dd>
        </div>

        <div className="grid gap-1">
          <dt className="font-medium text-(--ui-text-tertiary)">{server.url ? 'URL' : 'Command'}</dt>
          <dd className="break-all rounded-md bg-(--ui-bg-quinary) px-2.5 py-1.5 font-mono text-foreground">
            {targetValue}
          </dd>
        </div>

        <div className="grid gap-1">
          <dt className="font-medium text-(--ui-text-tertiary)">Arguments</dt>
          <dd className="flex flex-wrap gap-1.5">
            {args.length > 0 ? (
              args.map((arg, idx) => <ToolChip key={`${idx}-${arg}`}>{arg}</ToolChip>)
            ) : (
              <span className="text-(--ui-text-tertiary)">—</span>
            )}
          </dd>
        </div>
      </dl>
    </div>
  )
}

function AddConnectorDialog({
  existingNames,
  onAdded,
  onOpenChange,
  open,
  profile
}: {
  existingNames: ReadonlySet<string>
  onAdded: (name: string) => void
  onOpenChange: (open: boolean) => void
  open: boolean
  profile: ProfileScope
}) {
  const { t } = useI18n()
  const copy = t.connectorsPage.add
  const [draft, setDraft] = useState<AddServerDraft>(EMPTY_ADD_DRAFT)
  const [saving, setSaving] = useState(false)

  const name = draft.name.trim()
  const nameTaken = name !== '' && existingNames.has(name)

  const close = () => {
    setDraft(EMPTY_ADD_DRAFT)
    onOpenChange(false)
  }

  const save = async () => {
    if (!isDraftComplete(draft) || nameTaken || saving) {
      return
    }

    setSaving(true)

    try {
      const entry = entryOfDraft(draft)
      await v2Fetch('/v2/mcp/config/save', {
        method: 'POST',
        headers: { 'Content-Type': 'application/json' },
        body: JSON.stringify({ input: { name, ...entry } })
      })

      if (draft.transport === 'http' && draft.auth === 'bearer' && draft.bearer.trim() !== '') {
        await setMcpBearerToken(profile, name, draft.bearer.trim())
      }

      onAdded(name)
      close()
    } catch (err) {
      notifyError(err, copy.saveFailed)
    } finally {
      setSaving(false)
    }
  }

  return (
    <Dialog onOpenChange={next => (next ? onOpenChange(true) : close())} open={open}>
      <DialogContent bodyClassName="gap-0 overflow-hidden p-0" className="max-h-[min(44rem,85vh)] min-w-[min(34rem,90vw)]" fitContent>
        <header className="flex shrink-0 items-center border-b border-(--ui-stroke-tertiary) px-5 py-3">
          <DialogTitle className="text-base font-semibold">{copy.title}</DialogTitle>
        </header>
        <DialogDescription className="sr-only">{copy.hint}</DialogDescription>

        <div className="min-h-0 flex-1 overflow-y-auto px-5 py-4">
          <AddServerForm draft={draft} nameTaken={nameTaken} onChange={setDraft} />
        </div>

        <footer className="flex shrink-0 items-center justify-end gap-2 border-t border-(--ui-stroke-tertiary) px-5 py-3">
          <Button onClick={close} size="sm" variant="ghost">
            {t.common.cancel}
          </Button>
          <Button
            disabled={saving || nameTaken || !isDraftComplete(draft)}
            onClick={() => void save()}
            size="sm"
          >
            {saving ? <Loader2 className="size-3.5 animate-spin" /> : null}
            {t.common.save}
          </Button>
        </footer>
      </DialogContent>
    </Dialog>
  )
}
