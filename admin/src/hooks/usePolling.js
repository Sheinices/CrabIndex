// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (c) 2026 CrabIndex contributors

import { useCallback, useEffect, useRef, useState } from 'react'

/**
 * Load on mount and when the resource key changes, even when automatic refresh
 * is paused. Manual reloads supersede pending requests. Timers never overlap.
 */
export function usePolling(fn, intervalMs, { enabled = true, key } = {}) {
  const [data, setData] = useState(null)
  const [error, setError] = useState(null)
  const [loading, setLoading] = useState(true)
  const fnRef = useRef(fn)
  const active = useRef(null)
  const mounted = useRef(false)
  const wasEnabled = useRef(enabled)

  useEffect(() => {
    fnRef.current = fn
  })

  const reload = useCallback(async () => {
    if (!mounted.current) return
    active.current?.abort()
    const request = new AbortController()
    active.current = request
    const { signal } = request
    setLoading(true)
    try {
      const d = await fnRef.current({ signal })
      if (signal.aborted) return
      setData(d)
      setError(null)
    } catch (e) {
      if (!signal.aborted && e?.name !== 'AbortError') setError(e)
    } finally {
      if (!signal.aborted) {
        active.current = null
        setLoading(false)
      }
    }
  }, [])

  useEffect(() => {
    mounted.current = true
    setData(null)
    setError(null)
    reload()
    return () => {
      mounted.current = false
      active.current?.abort()
    }
  }, [key, reload])

  useEffect(() => {
    const resumed = enabled && !wasEnabled.current
    wasEnabled.current = enabled
    if (!enabled || !intervalMs) return undefined
    const tick = () => {
      if (!active.current && document.visibilityState !== 'hidden') reload()
    }
    if (resumed) tick()
    const id = setInterval(tick, intervalMs)
    document.addEventListener('visibilitychange', tick)
    return () => {
      clearInterval(id)
      document.removeEventListener('visibilitychange', tick)
    }
  }, [enabled, intervalMs, reload])

  return { data, error, loading, reload }
}
