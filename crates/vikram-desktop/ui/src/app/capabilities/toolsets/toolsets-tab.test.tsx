import { QueryClientProvider } from '@tanstack/react-query'
import { cleanup, fireEvent, render, screen, waitFor, within } from '@testing-library/react'
import { useState } from 'react'
import { MemoryRouter } from 'react-router'
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest'

import { queryClient } from '@/lib/query-client'
import type { ToolsetInfo } from '@/types/hermes'

import { ToolsetsTab } from './toolsets-tab'

const setToolsetEnabled = vi.fn(async (_name: string, _enabled: boolean) => ({ ok: true, name: _name, enabled: _enabled }))

vi.mock('@/hermes', async importOriginal => {
  const actual = await importOriginal<typeof import('@/hermes')>()

  return {
    ...actual,
    getUsageAnalytics: vi.fn(async () => ({ tools: [] })),
    setToolsetEnabled: (name: string, enabled: boolean) => setToolsetEnabled(name, enabled)
  }
})

const TOOLS: ToolsetInfo[] = [
  {
    name: 'read_file',
    label: 'Read File',
    description: 'Read contents of a file from the workspace.',
    enabled: true,
    configured: true,
    tools: ['read_file'],
    category: 'filesystem',
    inputSchema: {
      type: 'object',
      required: ['path'],
      properties: {
        path: { type: 'string', description: 'Path to the file to read.' },
        start_line: { type: 'integer', description: 'Optional 1-based start line.' }
      }
    }
  },
  {
    name: 'web_search',
    label: 'Web Search',
    description: 'Search the web for current information.',
    enabled: false,
    configured: true,
    tools: ['web_search', 'web_extract'],
    category: 'web'
  }
]

function Harness({ toolsets = TOOLS }: { toolsets?: ToolsetInfo[] }) {
  const [query, setQuery] = useState('')

  return (
    <MemoryRouter>
      <QueryClientProvider client={queryClient}>
        <ToolsetsTab onQueryChange={setQuery} profile="default" query={query} toolsets={toolsets} />
      </QueryClientProvider>
    </MemoryRouter>
  )
}

describe('ToolsetsTab (browser-hosted master-detail)', () => {
  beforeEach(() => {
    queryClient.clear()
    setToolsetEnabled.mockClear()
    document.documentElement.dataset.hermesDesktopHost = 'browser'
  })

  afterEach(() => {
    delete document.documentElement.dataset.hermesDesktopHost
    cleanup()
  })

  it('renders a master-detail split view with search, group filter, schema, and toggle', async () => {
    render(<Harness />)

    // First tool is auto-selected in the detail pane with its schema and On/Off toggle.
    expect(screen.getByRole('heading', { name: 'Read File' })).toBeTruthy()
    expect(screen.getByText('Parameters')).toBeTruthy()
    expect(screen.getByText('Path to the file to read.')).toBeTruthy()
    expect(screen.getByRole('switch', { name: 'Turn Read File toolset off' })).toBeTruthy()

    // Select the second tool from the left list.
    fireEvent.click(screen.getByRole('button', { name: 'Web Search' }))
    const detail = screen.getByRole('main')
    expect(within(detail).getByRole('heading', { name: 'Web Search' })).toBeTruthy()
    expect(within(detail).getByText('Search the web for current information.')).toBeTruthy()

    // Toggle it on via the detail pane switch.
    fireEvent.click(screen.getByRole('switch', { name: 'Turn Web Search toolset on' }))
    await waitFor(() => expect(setToolsetEnabled).toHaveBeenCalledWith('web_search', true))

    // Filter by category/group.
    fireEvent.click(screen.getByRole('button', { name: 'filesystem' }))
    expect(screen.queryByRole('button', { name: 'Web Search' })).toBeNull()
    expect(screen.getByRole('button', { name: 'Read File' })).toBeTruthy()

    // Reset filter and test search.
    fireEvent.click(screen.getByRole('button', { name: 'All' }))
    fireEvent.change(screen.getByPlaceholderText('Search tools...'), { target: { value: 'web_extract' } })
    expect(screen.getByRole('button', { name: 'Web Search' })).toBeTruthy()
    expect(screen.queryByRole('button', { name: 'Read File' })).toBeNull()
  })
})
