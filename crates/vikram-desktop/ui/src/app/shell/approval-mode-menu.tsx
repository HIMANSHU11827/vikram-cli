import { useStore } from '@nanostores/react'
import { computed } from 'nanostores'

import type { StatusbarItem } from '@/app/shell/statusbar-controls'
import { findGroup, findGroupOfPane } from '@/components/pane-shell/tree/model'
import {
  $activeTreeGroup,
  $collapsedTreeSides,
  $dismissedPanes,
  $hiddenTreePanes,
  $layoutTree,
  isPaneVisible
} from '@/components/pane-shell/tree/store'
import {
  DropdownMenuLabel,
  DropdownMenuRadioGroup,
  DropdownMenuRadioItem,
  DropdownMenuSeparator
} from '@/components/ui/dropdown-menu'
import { $registryVersion, registry } from '@/contrib/registry'
import type { PluginWorkspaceOptions } from '@/contrib/types'
import { useI18n } from '@/i18n'
import { Shield, ShieldOff } from '@/lib/icons'
import {
  $approvalModes,
  type ApprovalMode,
  approvalModeIn,
  approvalModeRead,
  type ApprovalOwner,
  setApprovalModeForOwner,
  VIKRAM_APPROVAL_MODE_META,
  VIKRAM_APPROVAL_MODES
} from '@/store/approval-mode'
import { $lastApprovalContentPane, isApprovalContentPane } from '@/store/session-focus'

import { useApprovalOwnerRequester, useApprovalOwnerSync } from './approval-owner'

const declaresPerProfileApprovals = (paneId: string): boolean =>
  (registry.getArea('panes').find(c => c.id === paneId)?.data as Partial<PluginWorkspaceOptions> | undefined)
    ?.approvalScope === 'per-profile'

// A workspace that declares `approvalScope: 'per-profile'` (a group room) runs several
// independently gated profiles, so the ambient profile's mode neither describes nor controls it.
const $showsPerProfileWorkspace = computed(
  [
    $activeTreeGroup,
    $layoutTree,
    $lastApprovalContentPane,
    $dismissedPanes,
    $hiddenTreePanes,
    $collapsedTreeSides,
    $registryVersion
  ],
  (groupId, tree, remembered) => {
    const active = tree && groupId ? findGroup(tree, groupId)?.active : undefined
    const visible = (paneId?: null | string) => (paneId && isPaneVisible(paneId) ? paneId : undefined)

    // A preview fronting the remembered pane's group covers it without leaving it.
    const covered = (paneId: null | string) => {
      if (!paneId || !tree || $hiddenTreePanes.get().has(paneId) || $dismissedPanes.get().has(paneId)) {
        return undefined
      }

      const front = findGroupOfPane(tree, paneId)?.active

      return front && !isApprovalContentPane(front) && visible(front) ? paneId : undefined
    }

    const content =
      (isApprovalContentPane(active) && visible(active)) ||
      visible(remembered) ||
      covered(remembered) ||
      visible(tree ? findGroupOfPane(tree, 'workspace')?.active : undefined)

    return Boolean(content && declaresPerProfileApprovals(content))
  }
)

export function useApprovalModeStatusbarItem(
  // The agent the chip describes and writes: the focused chat's owner, never a bare
  // profile name, which every gateway serving a `default` shares (#166589).
  owner: ApprovalOwner,
  gatewayState: string,
  // Identity of the window's active route: a move between gateways re-reads the mode.
  routeIdentity?: unknown
): StatusbarItem {
  const { t } = useI18n()
  const copy = t.shell.approvalMode
  const modes = useStore($approvalModes)
  const mode = approvalModeIn(modes, owner)
  const requestGateway = useApprovalOwnerRequester(owner)
  const hasProfileTarget = !useStore($showsPerProfileWorkspace)
  const ownerOpen = useApprovalOwnerSync(owner, gatewayState === 'open', routeIdentity)
  const read = ownerOpen && approvalModeRead(modes, owner)

  if (!hasProfileTarget) {
    return {
      icon: <Shield className="size-3.5 opacity-70" />,
      id: 'approval-mode',
      label: copy.perProfile,
      menuAlign: 'end',
      menuClassName: 'w-72 p-1',
      menuContent: <DropdownMenuLabel className="whitespace-normal">{copy.perProfileDescription}</DropdownMenuLabel>,
      title: copy.perProfileDescription,
      variant: 'menu'
    }
  }

  const menu = (
    <>
      <DropdownMenuLabel>{copy.title}</DropdownMenuLabel>
      {!read && (
        <DropdownMenuLabel className="whitespace-normal font-normal text-(--ui-text-tertiary)">
          {copy.unreadDescription}
        </DropdownMenuLabel>
      )}
      <DropdownMenuSeparator />
      <DropdownMenuRadioGroup
        onValueChange={value => {
          void setApprovalModeForOwner(requestGateway, owner, value as ApprovalMode).catch(() => undefined)
        }}
        value={read ? mode : ''}
      >
        {VIKRAM_APPROVAL_MODES.map(value => (
          <DropdownMenuRadioItem className="items-start gap-2" key={value} value={value}>
            <span className="flex min-w-0 flex-col gap-0.5">
              <span className="text-xs text-foreground">{VIKRAM_APPROVAL_MODE_META[value].label}</span>
              <span className="text-[0.6875rem] leading-snug text-(--ui-text-tertiary)">
                {VIKRAM_APPROVAL_MODE_META[value].description}
              </span>
            </span>
          </DropdownMenuRadioItem>
        ))}
      </DropdownMenuRadioGroup>
    </>
  )

  if (!read) {
    return {
      icon: <Shield className="size-3.5 opacity-40" />,
      id: 'approval-mode',
      label: copy.unread,
      menuAlign: 'end',
      menuClassName: 'w-72 p-1',
      menuContent: menu,
      title: copy.ariaLabel(copy.unread),
      variant: 'menu'
    }
  }

  return {
    // `approval-mode-off` is the redesign bar's hook: its chip rule restyles every chip alike (portal-status-bar.css).
    className: mode === 'bypass' ? 'approval-mode-off bg-(--chrome-action-hover) text-foreground' : undefined,
    icon: mode === 'bypass' ? <ShieldOff className="size-3.5" /> : <Shield className="size-3.5 opacity-70" />,
    id: 'approval-mode',
    label: VIKRAM_APPROVAL_MODE_META[mode].label,
    menuAlign: 'end',
    menuClassName: 'w-72 p-1',
    menuContent: menu,
    title: copy.ariaLabel(VIKRAM_APPROVAL_MODE_META[mode].label),
    variant: 'menu'
  }
}
