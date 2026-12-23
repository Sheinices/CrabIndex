// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (c) 2026 CrabIndex contributors

import { afterEach, expect, it, vi } from 'vitest'
import { fireEvent, render, screen } from '@testing-library/react'
import { MemoryRouter } from 'react-router'
import { ResultProvider } from '../../components/ResultDrawer.jsx'
import { ToastProvider } from '../../components/Toast.jsx'
import * as api from '../../lib/api.js'
import { formatDate } from '../../lib/format.js'
import { JobsPage } from '../Jobs.jsx'

afterEach(() => vi.restoreAllMocks())

it('shows the archive deadline in local time and clears it after refresh', async () => {
  const job = { tracker: 'kinozal', pending: 12, mapCount: 420 }
  const retryAtUtc = '2030-01-02T03:04:05Z'
  vi.spyOn(api, 'getBackgroundJobs').mockResolvedValue({ jobs: [] })
  vi.spyOn(api, 'getParseAllStatus')
    .mockResolvedValueOnce([{ ...job, retryAtUtc }, { ...job, tracker: 'rutor' }])
    .mockResolvedValue([{ ...job, running: true }])

  render(
    <MemoryRouter>
      <ToastProvider>
        <ResultProvider>
          <JobsPage />
        </ResultProvider>
      </ToastProvider>
    </MemoryRouter>,
  )

  const paused = await screen.findByText(/пауза до/)
  expect(paused).toHaveTextContent(`пауза до ${formatDate(retryAtUtc)} · 12 / 420`)
  expect(screen.getByText(/приостановлен/)).toHaveTextContent('приостановлен · 12 / 420')

  fireEvent.click(screen.getByRole('button', { name: 'Обновить' }))
  expect(await screen.findByText('идёт · 12 / 420')).toBeInTheDocument()
  expect(screen.queryByText(/пауза до/)).not.toBeInTheDocument()
})
