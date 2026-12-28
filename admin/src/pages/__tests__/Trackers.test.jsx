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
  it('keeps an authenticated session separate from a rate-limited hash request', async () => {
    const data = overview({ ok: true })
    const atUtc = '2026-12-27T19:38:21Z'
    const lastSuccessUtc = '2026-12-27T05:04:30Z'
    const retryAtUtc = '2026-12-27T20:38:21Z'
    data.trackers[0].hashQueue = {
      pending: 169,
      httpStatus: 429,
      consecutive429: 3,
      retryAtUtc,
      lastRun: { outcome: 'rateLimited', attempted: 1, saved: 0, atUtc, lastSuccessUtc },
    }
    vi.spyOn(api, 'getOverview').mockResolvedValue(data)
    renderTrackers()

    const queue = (await screen.findByText('Очередь хешей RSS · 169')).closest('td')
    expect(queue).not.toContainElement(screen.getByText('выполнен'))
    expect(queue).toHaveTextContent('HTTP 429 · 3 подряд')
    expect(queue).toHaveTextContent('Сохранено хешей · 0 из 1')
    expect(queue).toHaveTextContent(`Попытка · ${formatDate(atUtc)}`)
    expect(queue).toHaveTextContent(`Последний успех · ${formatDate(lastSuccessUtc)}`)
    expect(queue).toHaveTextContent(`пауза до ${formatDate(retryAtUtc)}`)
    expect(screen.queryByText(/суточный лимит/i)).not.toBeInTheDocument()
  })

  it('shows the last refusal after the pause and replaces it when the queue drains', async () => {
    const before = overview({ ok: true })
    before.trackers[0].hashQueue = {
      pending: 2,
      lastRun: { outcome: 'rateLimited', attempted: 1, saved: 0 },
    }
    const after = overview({ ok: true })
    after.trackers[0].hashQueue = {
      pending: 0,
      lastRun: { outcome: 'saved', attempted: 2, saved: 2 },
    }
    vi.spyOn(api, 'getOverview').mockResolvedValueOnce(before).mockResolvedValue(after)
    renderTrackers()
    expect(await screen.findByText('Последний отказ · HTTP 429')).toBeInTheDocument()
    expect(screen.queryByText(/пауза до/)).not.toBeInTheDocument()
    fireEvent.click(screen.getByRole('button', { name: 'Обновить' }))
    expect(await screen.findByText('Очередь хешей RSS · 0')).toBeInTheDocument()
    expect(screen.getByText('Сохранено хешей · 2 из 2')).toHaveClass('text-ok')
    expect(screen.queryByText(/HTTP 429/)).not.toBeInTheDocument()
  })

  it.each([
    [{ dailyLimit: 100 }, 'Суточный лимит · 100 раздач'],
    [{ httpStatus: 503 }, 'Пауза после HTTP 503'],
    [{ lastRun: { outcome: 'missing' } }, 'Не все хеши найдены'],
    [{ lastRun: { outcome: 'failed', attempted: 0 } }, 'Ошибка получения хешей'],
  ])('distinguishes hash and source problems for %o', async (state, message) => {
    const data = overview({ ok: true })
    data.trackers[0].hashQueue = { pending: 3, ...state }
    vi.spyOn(api, 'getOverview').mockResolvedValue(data)
    renderTrackers()
    expect(await screen.findByText(message)).toBeInTheDocument()
    expect(screen.queryByText(/HTTP 429|из 0/)).not.toBeInTheDocument()
  })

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
