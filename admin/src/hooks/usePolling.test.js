// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (c) 2026 CrabIndex contributors

import { act, renderHook, waitFor } from '@testing-library/react'
import { afterEach, describe, expect, it, vi } from 'vitest'
import { usePolling } from './usePolling.js'

afterEach(() => {
  vi.useRealTimers()
  vi.restoreAllMocks()
})

function pending() {
  let resolve
  let reject
  const promise = new Promise((ok, fail) => {
    resolve = ok
    reject = fail
  })
  return { promise, resolve, reject }
}

describe('usePolling', () => {
  it('does not replace a new filter result with an old response even if the request ignores abort', async () => {
    const first = pending()
    const second = pending()
    const fn = vi.fn().mockReturnValueOnce(first.promise).mockReturnValueOnce(second.promise)
    const { result, rerender } = renderHook((key) => usePolling(fn, 0, { enabled: false, key }), { initialProps: 'a' })
    expect(fn).toHaveBeenCalledTimes(1)
    rerender('b')
    expect(fn.mock.calls[0][0].signal.aborted).toBe(true)
    await act(async () => second.resolve('b'))
    await act(async () => first.resolve('a'))
    expect(result.current).toMatchObject({ data: 'b', loading: false, error: null })
  })

  it('never stacks timer requests or accepts an old error after a manual refresh', async () => {
    vi.useFakeTimers()
    const first = pending()
    const fn = vi.fn().mockReturnValueOnce(first.promise).mockResolvedValue('latest')
    const { result, unmount } = renderHook(() => usePolling(fn, 1000))
    await act(() => vi.advanceTimersByTimeAsync(4000))
    expect(fn).toHaveBeenCalledTimes(1)
    await act(() => result.current.reload())
    await act(async () => first.reject(new Error('stale')))
    expect(result.current).toMatchObject({ data: 'latest', error: null })
    await act(() => vi.advanceTimersByTimeAsync(1000))
    expect(fn).toHaveBeenCalledTimes(3)
    unmount()
    await act(() => vi.advanceTimersByTimeAsync(2000))
    expect(fn).toHaveBeenCalledTimes(3)
  })

  it('refreshes once on resume and ignores delayed reload callbacks after unmount', async () => {
    const fn = vi.fn().mockResolvedValue('live')
    const { result, rerender, unmount } = renderHook(
      (enabled) => usePolling(fn, 30_000, { enabled }),
      { initialProps: false },
    )
    await waitFor(() => expect(result.current.loading).toBe(false))
    expect(fn).toHaveBeenCalledTimes(1)
    await act(async () => rerender(true))
    expect(fn).toHaveBeenCalledTimes(2)
    const delayed = result.current.reload
    unmount()
    await delayed()
    expect(fn).toHaveBeenCalledTimes(2)
  })

  it('refreshes on returning to a visible tab unless paused', async () => {
    vi.useFakeTimers()
    const visibility = vi.spyOn(document, 'visibilityState', 'get').mockReturnValue('hidden')
    const fn = vi.fn().mockResolvedValue('ok')
    const { rerender } = renderHook((enabled) => usePolling(fn, 1000, { enabled }), { initialProps: true })
    await act(() => vi.advanceTimersByTimeAsync(3000))
    expect(fn).toHaveBeenCalledTimes(1)
    visibility.mockReturnValue('visible')
    await act(async () => {
      document.dispatchEvent(new Event('visibilitychange'))
    })
    expect(fn).toHaveBeenCalledTimes(2)
    rerender(false)
    document.dispatchEvent(new Event('visibilitychange'))
    await act(() => vi.advanceTimersByTimeAsync(3000))
    expect(fn).toHaveBeenCalledTimes(2)
  })
})
