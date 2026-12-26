// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (c) 2026 CrabIndex contributors

import { afterEach, describe, expect, it, onTestFinished, vi } from 'vitest'
import { fireEvent, render, screen } from '@testing-library/react'
import { RouterProvider } from 'react-router'
import { createAppRouter } from './App.jsx'
import { AuthProvider } from './components/Auth.jsx'
import * as api from './lib/api.js'

function renderGate() {
  const router = createAppRouter('/')
  onTestFinished(() => router.dispose())
  render(
    <AuthProvider>
      <RouterProvider router={router} />
    </AuthProvider>,
  )
}

describe('session check', () => {
  afterEach(() => vi.restoreAllMocks())

  it('announces the pending check and shows login as soon as the session resolves', async () => {
    const request = Promise.withResolvers()
    vi.spyOn(api, 'getSession').mockReturnValue(request.promise)
    renderGate()

    expect(screen.getByRole('status')).toHaveTextContent('Проверяем сессию')
    expect(screen.queryByRole('progressbar')).not.toBeInTheDocument()
    expect(screen.queryByLabelText('Dev-ключ')).not.toBeInTheDocument()

    request.resolve({ authenticated: false })
    expect(await screen.findByLabelText('Dev-ключ')).toBeInTheDocument()
    expect(screen.queryByRole('status')).not.toBeInTheDocument()
  })

  it('returns to the loader while retrying a failed check', async () => {
    const retry = Promise.withResolvers()
    vi.spyOn(api, 'getSession')
      .mockRejectedValueOnce(new Error('Offline'))
      .mockReturnValueOnce(retry.promise)
    renderGate()

    const button = await screen.findByRole('button', { name: 'Повторить' })
    expect(screen.queryByRole('status')).not.toBeInTheDocument()
    fireEvent.click(button)
    expect(screen.getByRole('status')).toHaveTextContent('Проверяем сессию')
    expect(button).not.toBeInTheDocument()

    retry.reject(new api.ApiError('Unauthorized', 401))
    expect(await screen.findByLabelText('Dev-ключ')).toBeInTheDocument()
    expect(screen.queryByRole('status')).not.toBeInTheDocument()
  })
})
