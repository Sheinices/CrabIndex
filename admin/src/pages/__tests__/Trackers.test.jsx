// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (c) 2026 CrabIndex contributors

import { afterEach, describe, expect, it, vi } from 'vitest'
import { fireEvent, render, screen, within } from '@testing-library/react'
import { MemoryRouter } from 'react-router'
import { ConfirmProvider } from '../../components/Confirm.jsx'
import { ResultProvider } from '../../components/ResultDrawer.jsx'
import { ToastProvider } from '../../components/Toast.jsx'
import * as api from '../../lib/api.js'
import { formatDate } from '../../lib/format.js'
import { TrackersPage } from '../Trackers.jsx'

afterEach(() => vi.restoreAllMocks())

function overview(status) {
  const login = { required: true, configured: true, canCheck: true, status }
  return { trackers: [{ slug: 'kinozal', enabled: true, login }] }
}

function renderTrackers() {
  vi.spyOn(api, 'getStatsHistory').mockResolvedValue({})
  render(
    <MemoryRouter>
      <ToastProvider>
        <ConfirmProvider>
          <ResultProvider>
            <TrackersPage />
          </ResultProvider>
        </ConfirmProvider>
      </ToastProvider>
    </MemoryRouter>,
  )
}

async function checkLogin(status) {
  vi.spyOn(api, 'getOverview').mockResolvedValueOnce(overview(null)).mockResolvedValue(overview(status))
  vi.spyOn(api, 'checkTrackerLogin').mockResolvedValue({ ok: status.ok, error: status.error, status })
  renderTrackers()
  const check = await screen.findByRole('button', { name: 'Проверить' })
  expect(check.title).toContain('Проверить текущую сессию')
  fireEvent.click(check)
  expect(api.checkTrackerLogin).toHaveBeenCalledWith('kinozal')
  return within(screen.getByRole('table'))
}

describe('Kinozal RSS hash queue', () => {
  it('shows the durable backlog and local pause deadline separately from login', async () => {
    const retryAtUtc = '2026-12-26T18:55:05Z'
    const data = overview({ ok: false, verificationPending: true })
    data.trackers[0].hashQueue = { pending: 126, retryAtUtc }
    vi.spyOn(api, 'getOverview').mockResolvedValueOnce(data).mockResolvedValue(overview({ ok: true }))
    renderTrackers()

    expect(await screen.findByText('Очередь хешей RSS · 126')).toBeInTheDocument()
    expect(screen.getByText('проверка Cloudflare')).toBeInTheDocument()
    expect(screen.getByText(`пауза до ${formatDate(retryAtUtc)}`)).toHaveAttribute('datetime', retryAtUtc)

    fireEvent.click(screen.getByRole('button', { name: 'Обновить' }))
    expect(await screen.findByText('выполнен')).toBeInTheDocument()
    expect(screen.queryByText(/Очередь хешей RSS/)).not.toBeInTheDocument()
    expect(screen.queryByText(/пауза до/)).not.toBeInTheDocument()
  })

  it('distinguishes a broken checkpoint from an empty queue', async () => {
    const data = overview(null)
    data.trackers[0].hashQueue = { error: true }
    vi.spyOn(api, 'getOverview').mockResolvedValue(data)
    renderTrackers()
    expect(await screen.findByText('Не удалось прочитать очередь хешей RSS')).toBeInTheDocument()
    expect(screen.queryByText(/пауза до/)).not.toBeInTheDocument()
  })
})

describe('Kinozal login', () => {
  it('links to the address editor for this tracker', async () => {
    vi.spyOn(api, 'getOverview').mockResolvedValue(overview(null))
    renderTrackers()
    const link = await screen.findByRole('link', { name: 'Изменить адрес kinozal' })
    expect(link).toHaveAttribute('href', '/settings?group=trackers&tracker=kinozal')
  })

  it('explains a site challenge without reporting success or a bad password', async () => {
    const table = await checkLogin({ ok: false, verificationPending: true, error: 'site verification unavailable' })
    expect(await table.findByText('проверка Cloudflare')).toBeInTheDocument()
    expect(screen.getByRole('status')).toHaveTextContent('Парсер повторит попытку по расписанию')
    expect(screen.queryByRole('alert')).not.toBeInTheDocument()
    expect(api.getOverview).toHaveBeenCalledTimes(2)
  })

  it('reports a rejected login even when the API returned HTTP 200', async () => {
    const table = await checkLogin({ ok: false, error: 'wrong password' })
    expect(await table.findByText('ошибка')).toBeInTheDocument()
    expect(screen.getByRole('alert')).toHaveTextContent('wrong password')
  })

  it('confirms a working session', async () => {
    const table = await checkLogin({ ok: true })
    expect(await table.findByText('выполнен')).toBeInTheDocument()
    expect(screen.getByRole('status')).toHaveTextContent('Вход подтверждён')
  })
})
