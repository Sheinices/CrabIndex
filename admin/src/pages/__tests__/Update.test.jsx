// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (c) 2026 CrabIndex contributors

import { afterEach, describe, expect, it, vi } from 'vitest'
import { act, fireEvent, render, screen, within } from '@testing-library/react'
import { ToastProvider } from '../../components/Toast.jsx'
import { ConfirmProvider } from '../../components/Confirm.jsx'
import { setBaseForTests } from '../../lib/base.js'
import { UpdatePage } from '../Update.jsx'

function stub(body) {
  vi.stubGlobal(
    'fetch',
    vi.fn(async () => new Response(JSON.stringify(body), { status: 200, headers: { 'content-type': 'application/json' } })),
  )
}

function pageTree(showPage = true) {
  return (
    <ToastProvider>
      <ConfirmProvider>
        {showPage ? <UpdatePage /> : null}
      </ConfirmProvider>
    </ToastProvider>
  )
}

function renderPage() {
  setBaseForTests('/admin')
  return render(pageTree())
}

const LATEST = {
  version: '1.0.4',
  name: 'v1.0.4',
  publishedAt: '2026-09-26T10:00:00Z',
  notes: '## New\n- thing',
  url: 'https://github.com/x',
}
const AVAILABLE = {
  current: '1.0.3',
  available: true,
  canSelfUpdate: true,
  latest: LATEST,
  state: { stage: 'idle' },
}

async function observeUpdate(answer, stage = 'downloading') {
  vi.useFakeTimers()
  vi.stubGlobal('fetch', vi.fn(async (url, opts) => {
    if (url === '/admin/api/update') {
      return Response.json({ ...AVAILABLE, state: { stage, target: LATEST.version } })
    }
    return answer(url, opts)
  }))
  let view
  await act(async () => {
    view = renderPage()
  })
  return view
}

async function advance(ms = 2000) {
  await act(() => vi.advanceTimersByTimeAsync(ms))
}

describe('UpdatePage', () => {
  afterEach(() => {
    vi.useRealTimers()
    vi.unstubAllGlobals()
  })

  it('offers the update when a newer release can be installed', async () => {
    stub(AVAILABLE)
    renderPage()
    expect(await screen.findByRole('button', { name: /Обновить до 1\.0\.4/ })).toBeInTheDocument()
    expect(screen.getByText('Доступна версия 1.0.4')).toBeInTheDocument()
    expect(screen.getByText('- thing')).toBeInTheDocument()
  })

  it('explains why self-update is unavailable', async () => {
    stub({ current: '1.0.3', available: true, canSelfUpdate: false, reason: 'CrabIndex работает в Docker', latest: LATEST, state: { stage: 'idle' } })
    renderPage()
    expect(await screen.findByText('Обновление из панели недоступно')).toBeInTheDocument()
    expect(screen.getByText('CrabIndex работает в Docker')).toBeInTheDocument()
    expect(screen.queryByRole('button', { name: /Обновить до/ })).toBeNull()
  })

  it('says the version is current', async () => {
    stub({ current: '1.0.4', available: false, canSelfUpdate: true, latest: LATEST, state: { stage: 'idle' } })
    renderPage()
    expect(await screen.findByText('Установлена актуальная версия')).toBeInTheDocument()
  })

  it('does not submit a lingering confirmation after navigating away', async () => {
    stub(AVAILABLE)
    const page = renderPage()
    fireEvent.click(await screen.findByRole('button', { name: /Обновить до/ }))
    page.rerender(pageTree(false))
    const confirm = within(screen.getByRole('dialog')).getByRole('button', { name: 'Обновить' })
    await act(async () => fireEvent.click(confirm))
    expect(fetch).toHaveBeenCalledTimes(1)
  })

  it('pins the confirmed release and prevents a second start while the POST is pending', async () => {
    let respond
    const fetch = vi.fn(async (url) => {
      if (url.endsWith('/update')) return Response.json(AVAILABLE)
      return new Promise((resolve) => {
        respond = resolve
      })
    })
    vi.stubGlobal('fetch', fetch)
    renderPage()
    fireEvent.click(await screen.findByRole('button', { name: /Обновить до/ }))
    const dialog = within(screen.getByRole('dialog'))
    fireEvent.click(dialog.getByRole('button', { name: 'Обновить' }))
    expect(await screen.findByRole('button', { name: /Запуск обновления/ })).toBeDisabled()
    expect(screen.getByRole('button', { name: /Проверить сейчас/ })).toBeDisabled()
    expect(fetch).toHaveBeenLastCalledWith('/admin/api/update/apply?target=1.0.4', expect.objectContaining({ method: 'POST' }))
    respond(Response.json({ ok: false, error: 'release changed' }))
    expect(await screen.findByRole('alert')).toHaveTextContent('release changed')
    expect(screen.queryByRole('button', { name: /Обновить до/ })).toBeNull()
    expect(screen.getByRole('button', { name: /Проверить сейчас/ })).toBeEnabled()
  })

  it('reports the received bytes only while the archive is being downloaded', async () => {
    let stage = 'downloading'
    await observeUpdate(() => Response.json({
      current: '1.0.3',
      state: { stage, downloadedBytes: 512, totalBytes: 2048 },
    }))
    await advance()
    expect(screen.getByRole('progressbar', { name: 'Загрузка архива' })).toHaveAttribute('aria-valuenow', '25')
    expect(screen.getByText('25%')).toBeInTheDocument()
    stage = 'verifying'
    await advance()
    expect(screen.queryByRole('progressbar')).toBeNull()
  })

  it('checks the actual version before timing out a background tab', async () => {
    await observeUpdate(() => Response.json({ current: '1.0.4', state: { stage: 'idle' } }))
    vi.setSystemTime(Date.now() + 10 * 60 * 1000)
    await advance()
    expect(screen.getByText('CrabIndex обновлён до 1.0.4')).toBeInTheDocument()
  })

  it('recognises a fast restart that reset the session between polls', async () => {
    await observeUpdate((url) => {
      if (url.endsWith('/session')) return Response.json({ version: 'v1.0.4+abc', authenticated: false })
      return new Response(null, { status: 401 })
    })
    await advance()
    expect(screen.getByText('CrabIndex обновлён до 1.0.4')).toBeInTheDocument()
    expect(fetch.mock.calls.map(([url]) => url)).toEqual([
      '/admin/api/update',
      '/admin/api/update?status=1',
      '/admin/api/session',
    ])
  })

  it('recovers after a transient outage and shows a later server error', async () => {
    let stage = null
    await observeUpdate(() => {
      if (!stage) throw new TypeError('temporarily offline')
      return Response.json({ current: '1.0.3', state: { stage, message: stage === 'error' ? 'missing archive' : '' } })
    })
    await advance()
    expect(screen.getByRole('status')).toHaveTextContent('Восстанавливаем связь')
    stage = 'verifying'
    await advance()
    expect(screen.getByRole('status')).toHaveTextContent('Проверка контрольной суммы')
    stage = 'error'
    await advance()
    expect(screen.getByRole('alert')).toHaveTextContent('missing archive')
    expect(screen.getByRole('button', { name: /Проверить сейчас/ })).toBeEnabled()
  })

  it('unlocks checking after a restart timeout and stops polling', async () => {
    await observeUpdate(() => new Response(null, { status: 503 }), 'restarting')
    await advance(184_000)
    expect(screen.getByRole('alert')).toHaveTextContent('systemctl status crabindex')
    expect(screen.queryByRole('button', { name: /Обновить до/ })).toBeNull()
    expect(screen.getByRole('button', { name: /Проверить сейчас/ })).toBeEnabled()
    const count = fetch.mock.calls.length
    await advance(5000)
    expect(fetch).toHaveBeenCalledTimes(count)
  })

  it('cancels the in-flight status request on navigation', async () => {
    let signal
    const view = await observeUpdate((_, options) => {
      signal = options.signal
      return new Promise((_, reject) => {
        signal.addEventListener('abort', () => reject(signal.reason))
      })
    })
    await advance()
    view.unmount()
    expect(signal.aborted).toBe(true)
    await advance(5000)
    expect(fetch).toHaveBeenCalledTimes(2)
  })

  it('never offers an old release as current after a failed manual check', async () => {
    vi.stubGlobal('fetch', vi.fn()
      .mockResolvedValueOnce(Response.json(AVAILABLE))
      .mockResolvedValueOnce(new Response('unreachable', { status: 503 })))
    renderPage()
    await screen.findByText('Доступна версия 1.0.4')
    fireEvent.click(screen.getByRole('button', { name: 'Проверить сейчас' }))
    expect(await screen.findByRole('alert')).toHaveTextContent('unreachable')
    expect(screen.queryByRole('button', { name: /Обновить до/ })).toBeNull()
    expect(screen.queryByText('Установлена актуальная версия')).toBeNull()
  })
})
