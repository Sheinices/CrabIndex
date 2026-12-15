// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (c) 2026 CrabIndex contributors

import { useEffect, useEffectEvent } from 'react'
import { getSession, getUpdateStatus } from '../lib/api.js'
import { isBusy, reachedTarget } from '../lib/update.js'
import { useT } from '../lang/index.jsx'
import { useToast } from '../components/Toast.jsx'

const POLL_MS = 2000
const RESTART_TIMEOUT_MS = 3 * 60 * 1000
const INSTALL_TIMEOUT_MS = 6 * 60 * 1000

// A restart clears the in-memory session. The gate still exposes the new version
// through /session even if the whole restart happened between two polls.
async function readProgress(signal) {
  try {
    const result = await getUpdateStatus({ signal })
    if (result?.current && result.state) return result
  } catch {
    if (signal.aborted) return null
  }

  try {
    const session = await getSession({ signal })
    return { current: session?.version, signedOut: session?.authenticated === false }
  } catch {
    return null
  }
}

export function useUpdateProgress(target, setProgress, onFailure) {
  const t = useT()
  const toast = useToast()
  const fail = useEffectEvent((key, message) => {
    setProgress(null)
    onFailure(message || t(key))
  })
  const finish = useEffectEvent(() => {
    setProgress({ target, stage: 'complete' })
    toast.success(t('update_toast_done', { version: target }))
  })

  useEffect(() => {
    if (!target) return undefined

    const controller = new AbortController()
    const { signal } = controller
    let timer
    const installDeadline = Date.now() + INSTALL_TIMEOUT_MS
    let reconnectDeadline = null

    const tick = async () => {
      const request = AbortSignal.any([signal, AbortSignal.timeout(10_000)])
      const result = await readProgress(request)
      if (signal.aborted) return
      if (reachedTarget(result?.current, target)) {
        finish()
        timer = setTimeout(() => window.location.reload(), 1200)
        return
      }

      const state = result?.state
      if (state?.stage === 'error') {
        fail('update_toast_failed', state.message)
        return
      }
      if (result?.signedOut) {
        fail('update_session_ended')
        return
      }
      if (state && !isBusy(state)) {
        fail('update_stopped')
        return
      }

      // Losing one request does not imply a restart. Keep checking server state
      // so a recovered connection can report progress or an installation error.
      const disconnected = !state || state.stage === 'restarting'
      if (disconnected) {
        reconnectDeadline ??= Date.now() + RESTART_TIMEOUT_MS
      } else {
        reconnectDeadline = null
      }
      // A background browser tab may resume long after the restart. Check the
      // version once before reporting a timeout, even when the timer ran late.
      if (Date.now() >= (reconnectDeadline ?? installDeadline)) {
        fail(disconnected ? 'update_not_returned' : 'update_install_timeout')
        return
      }
      setProgress({
        ...state,
        target: state?.target || target,
        stage: state?.stage || 'connecting',
      })
      timer = setTimeout(tick, POLL_MS)
    }

    timer = setTimeout(tick, POLL_MS)
    return () => {
      controller.abort()
      clearTimeout(timer)
    }
  }, [target, setProgress])
}
