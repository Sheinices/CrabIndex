// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (c) 2026 CrabIndex contributors

import { useEffect, useRef } from 'react'
import { Download } from 'lucide-react'
import { useT } from '../lang/index.jsx'
import { applyCffetchUpdate, getCffetchUpdate } from '../lib/api.js'
import { isCffetchBusy } from '../lib/update.js'
import { useConfirm } from './Confirm.jsx'
import { DocsLink, Spinner, StatusDot } from './ui.jsx'

const POLL_MS = 2000

// Keep polling an accepted job after a lost response or page reload. Only the
// administrator can initiate a POST, retries here are strictly read-only.
function useCffetchProgress(polling, onChange) {
  useEffect(() => {
    if (!polling) return undefined
    const controller = new AbortController()
    let timer
    let failures = 0

    const tick = async () => {
      try {
        const signal = AbortSignal.any([controller.signal, AbortSignal.timeout(10_000)])
        const status = await getCffetchUpdate({ signal })
        if (controller.signal.aborted) return
        if (!status?.stage || !status.target) throw new Error('Invalid cffetch status')
        if (status.stage === 'idle') {
          // A lost POST might never have reached the server. An idle process
          // with the expected version already running needs no further action.
          const current = status.installed === status.target && status.healthy
          onChange(current ? status : { ...status, stage: 'error', error: 'not_started' })
          return
        }
        failures = 0
        onChange(status)
        if (!isCffetchBusy(status)) return
      } catch {
        if (controller.signal.aborted) return
        failures += 1
        if (failures >= 4) {
          onChange((prev) => ({
            ...prev,
            stage: 'error',
            error: 'lost',
            canUpdate: false,
            canInstall: false,
          }))
          return
        }
        onChange((prev) => ({ ...prev, stage: 'connecting' }))
      }
      timer = setTimeout(tick, POLL_MS)
    }

    timer = setTimeout(tick, POLL_MS)
    return () => {
      controller.abort()
      clearTimeout(timer)
    }
  }, [polling, onChange])
}

export function CffetchUpdate({ info, onChange, disabled, serverUpdate }) {
  const t = useT()
  const confirm = useConfirm()
  const lifetime = useRef(null)
  const busy = isCffetchBusy(info)
  const current = info.installed === info.target && info.healthy
  const version = info.target
  const install = Boolean(info.canInstall)
  useCffetchProgress(busy && info.stage !== 'starting', onChange)

  useEffect(() => {
    const controller = new AbortController()
    lifetime.current = controller
    return () => controller.abort()
  }, [])

  const start = async () => {
    const controller = lifetime.current
    const ok = await confirm({
      title: t(install ? 'cf_update_install_confirm' : 'cf_update_confirm', { version }),
      message: t(install ? 'cf_update_install_explain' : 'cf_update_explain'),
      confirmLabel: t(install ? 'cf_update_install_ok' : 'update_confirm_ok'),
    })
    if (!ok || controller.signal.aborted) return
    const pending = { ...info, error: null, canUpdate: false, canInstall: false }
    onChange({ ...pending, stage: 'starting' })
    try {
      const signal = AbortSignal.any([controller.signal, AbortSignal.timeout(20_000)])
      const result = await applyCffetchUpdate(version, install, { signal })
      if (controller.signal.aborted) return
      if (!result?.ok || !result.cffetch?.stage || result.cffetch.target !== version) {
        throw new Error('Invalid cffetch response')
      }
      onChange(result.cffetch)
    } catch (error) {
      if (controller.signal.aborted) return
      if (error.status === 409) {
        onChange({ ...pending, stage: 'error', error: error.body?.error || 'lost' })
      } else {
        onChange({ ...pending, stage: 'connecting' })
      }
    }
  }

  return (
    <section className="card space-y-3 p-5 text-sm" aria-labelledby="upd-cffetch">
      <div className="flex items-center justify-between gap-3">
        <h2 id="upd-cffetch" className="text-base font-semibold">cffetch</h2>
        <DocsLink href="/docs/admin/#cffetch" />
      </div>
      {busy ? (
        <p role="status" className="flex items-center gap-2">
          <Spinner /> {t(`cf_update_${info.stage}`, { version })}
        </p>
      ) : info.reason ? (
        <p className="leading-relaxed text-muted">{t(`cf_update_${info.reason}`)}</p>
      ) : (
        <>
          {install ? (
            <p className="text-muted">{t('cf_update_absent')}</p>
          ) : typeof info.healthy === 'boolean' ? (
            <div className="flex flex-wrap items-center justify-between gap-2">
              <StatusDot
                tone={info.healthy ? 'ok' : 'warn'}
                label={t(info.healthy ? 'cf_update_healthy' : 'cf_update_unhealthy')}
              />
              <span className="font-medium tabular-nums">{info.installed || t('cf_update_legacy')}</span>
            </div>
          ) : null}
          {current && !info.error ? (
            <p role="status" className="text-muted">
              {info.stage === 'done' ? t('cf_update_done', { version }) : t('update_up_to_date')}
            </p>
          ) : null}
          {info.enabled === false ? <p className="text-muted">{t('cf_update_disabled')}</p> : null}
          {info.canUpdate || install ? (
            <>
              {serverUpdate ? <p className="text-muted">{t('cf_update_server_first')}</p> : null}
              <button type="button" className="btn w-full" disabled={disabled} onClick={start}>
                <Download className="size-4 shrink-0" aria-hidden="true" />
                {t(install ? 'cf_update_install' : 'cf_update_action', { version })}
              </button>
            </>
          ) : null}
        </>
      )}
      {info.error ? <p role="alert" className="text-danger">{t(`cf_update_${info.error}`)}</p> : null}
    </section>
  )
}
