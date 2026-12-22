// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (c) 2026 CrabIndex contributors

import { afterEach, describe, expect, it, vi } from 'vitest'
import { fireEvent, render, screen, within } from '@testing-library/react'
import { MemoryRouter } from 'react-router'
import { ConfirmProvider } from '../../components/Confirm.jsx'
import { ResultProvider } from '../../components/ResultDrawer.jsx'
import { ToastProvider } from '../../components/Toast.jsx'
import * as api from '../../lib/api.js'
import { TrackersPage } from '../Trackers.jsx'

afterEach(() => vi.restoreAllMocks())

function overview(status) {
  const login = { required: true, configured: true, canCheck: true, status }
  return { trackers: [{ slug: 'kinozal', enabled: true, login }] }
}

async function checkLogin(status) {
  vi.spyOn(api, 'getOverview').mockResolvedValueOnce(overview(null)).mockResolvedValue(overview(status))
  vi.spyOn(api, 'getStatsHistory').mockResolvedValue({})
  vi.spyOn(api, 'checkTrackerLogin').mockResolvedValue({ ok: status.ok, error: status.error, status })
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

  const check = await screen.findByRole('button', { name: 'Проверить' })
  expect(check.title).toContain('Проверить текущую сессию')
  fireEvent.click(check)
  expect(api.checkTrackerLogin).toHaveBeenCalledWith('kinozal')
  return within(screen.getByRole('table'))
}

describe('Kinozal login', () => {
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
