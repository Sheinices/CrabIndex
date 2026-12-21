// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (c) 2026 CrabIndex contributors

import { useCallback, useEffect, useRef, useState } from 'react'
import { useOutletContext } from 'react-router'
import { CheckCircle2, Download, ExternalLink, RefreshCw } from 'lucide-react'
import { applyUpdate, getUpdate } from '../lib/api.js'
import { isBusy, isCffetchBusy, notesLines, stageKey } from '../lib/update.js'
import { CffetchUpdate } from '../components/CffetchUpdate.jsx'
import { useUpdateProgress } from '../hooks/useUpdateProgress.js'
import { useConfirm } from '../components/Confirm.jsx'
import { DocsLink, ErrorBox, PageHeader, ProgressBar, Spinner, StatusDot } from '../components/ui.jsx'
import { formatBytes, formatDate } from '../lib/format.js'
import { tGlobal, useT } from '../lang/index.jsx'

function DownloadProgress({ downloadedBytes, totalBytes }) {
  const t = useT()
  if (!(totalBytes > 0) || !(downloadedBytes >= 0)) return null
  const percent = Math.min(100, Math.floor(100 * downloadedBytes / totalBytes))

  return (
    <div className="space-y-1.5 pt-1.5">
      <ProgressBar value={percent} label={t('stage_downloading')} />
      <div className="flex flex-wrap justify-between gap-2 text-xs tabular-nums text-muted">
        <span>{formatBytes(downloadedBytes)} / {formatBytes(totalBytes)}</span>
        <span>{percent}%</span>
      </div>
    </div>
  )
}

function RequestStatus({ progress, error, info }) {
  const t = useT()
  if (progress) {
    const complete = progress.stage === 'complete'
    const title = t(stageKey(progress.stage))
    return (
      <div role="status" className="space-y-1 text-sm">
        <p className="flex items-center gap-2 font-semibold">
          {complete ? <CheckCircle2 className="size-4 text-ok" aria-hidden="true" /> : <Spinner />}
          {title}
        </p>
        {progress.message && progress.message !== title ? <p className="text-muted">{progress.message}</p> : null}
        {progress.stage === 'downloading' ? <DownloadProgress {...progress} /> : null}
      </div>
    )
  }
  if (error || info.error) {
    return (
      <p role="alert" className="text-sm text-danger">
        {t('update_check_failed', { msg: error?.message || info.error })}
      </p>
    )
  }
  return info.available ? (
    <StatusDot tone="warn" label={t('update_available_version', { version: info.latest.version })} />
  ) : (
    <StatusDot tone="ok" label={t('update_up_to_date')} />
  )
}

export function UpdatePage() {
  const t = useT()
  const { setUpdateAvailable } = useOutletContext() || {}
  const confirm = useConfirm()
  const request = useRef(null)
  const [info, setInfo] = useState(null)
  const [error, setError] = useState(null)
  const [checking, setChecking] = useState(true)
  const [starting, setStarting] = useState(false)
  const [progress, setProgress] = useState(null)
  const [failure, setFailure] = useState(null)
  const [cffetch, setCffetch] = useState(null)
  const serverBusy = checking || starting || !!progress
  const busy = serverBusy || isCffetchBusy(cffetch)

  useUpdateProgress(progress?.target, setProgress, setFailure)

  const load = useCallback(async (force = false) => {
    request.current?.abort()
    const controller = new AbortController()
    request.current = controller
    setChecking(true)
    try {
      const signal = AbortSignal.any([controller.signal, AbortSignal.timeout(25_000)])
      const result = await getUpdate(force, { signal })
      if (controller.signal.aborted) return
      const running = isBusy(result?.state)
      const target = result?.state?.target || result?.latest?.version
      if (!result?.current || (!result.error && !result.latest?.version) || (running && !target)) {
        throw new Error(tGlobal('update_invalid_response'))
      }
      setError(null)
      setInfo(result)
      setCffetch(result.cffetch || null)
      setFailure(null)
      setUpdateAvailable?.(Boolean(!result.error && result.available))
      setProgress(running ? { ...result.state, target } : null)
    } catch (e) {
      if (!controller.signal.aborted) {
        setError(e)
        setUpdateAvailable?.(false)
      }
    } finally {
      if (!controller.signal.aborted) setChecking(false)
    }
  }, [setUpdateAvailable])

  useEffect(() => {
    load()
    return () => request.current?.abort()
  }, [load])

  const start = async () => {
    const target = info.latest.version
    const ok = await confirm({
      title: t('update_confirm_title', { version: target }),
      message: (
        <>
          <p>{t('update_confirm_body_1')}</p>
          <p>{t('update_confirm_body_2')}</p>
        </>
      ),
      confirmLabel: t('update_confirm_ok'),
    })
    // The global confirmation may still be open after a browser Back navigation.
    if (!ok || request.current?.signal.aborted) return
    const controller = new AbortController()
    request.current = controller
    setStarting(true)
    setFailure(null)
    try {
      const signal = AbortSignal.any([controller.signal, AbortSignal.timeout(25_000)])
      const result = await applyUpdate(target, { signal })
      if (controller.signal.aborted) return
      if (!result?.ok || !result.target) throw new Error(t('update_invalid_response'))
      setProgress({
        target: result.target,
        stage: 'downloading',
        downloadedBytes: 0,
        totalBytes: info.asset?.size,
      })
    } catch (e) {
      if (controller.signal.aborted) return
      if (e?.status === 0 || e?.status >= 500) {
        // The server might already have accepted the request. Never repeat a POST automatically.
        setProgress({ target, stage: 'connecting' })
      } else if (e?.status !== 401) {
        setFailure(e?.message || t('update_toast_not_started'))
      }
    } finally {
      setStarting(false)
    }
  }

  const latest = info?.latest
  const notes = notesLines(latest?.notes)
  // After a lost reply or a stale release, require a fresh check before another POST.
  const canOffer = info?.available && !progress && !failure && !error && !info.error
  const lastFailure = failure || (!progress && !starting && info?.state?.stage === 'error' && info.state.message)

  return (
    <>
      <PageHeader
        title={t('nav_update')}
        description={t('update_desc')}
        actions={
          <>
            <DocsLink href="/docs/admin/#обновление-из-панели" />
            <button type="button" className="btn btn-sm" onClick={() => load(true)} disabled={busy}>
              {checking ? <Spinner /> : <RefreshCw className="size-4" aria-hidden="true" />}
              {checking ? t('update_checking') : t('update_check_now')}
            </button>
          </>
        }
      />
      {!info ? <ErrorBox error={error} /> : null}
      {info ? (
        <div className="grid items-start gap-5 wrap-anywhere xl:grid-cols-[minmax(19rem,1fr)_2fr]">
          <div className="min-w-0 space-y-5">
            <section className="card p-5" aria-labelledby="upd-status">
              <h2 id="upd-status" className="font-semibold">{t('update_versions')}</h2>
              <dl className="my-4 grid grid-cols-[auto_1fr] gap-x-3 gap-y-2 text-sm tabular-nums">
                <dt className="text-muted">{t('update_installed')}</dt>
                <dd className="text-right font-semibold">{info.current}</dd>
                <dt className="text-muted">{t('update_latest')}</dt>
                <dd className="text-right font-semibold">{latest?.version || '—'}</dd>
                {latest?.publishedAt ? (
                  <>
                    <dt className="text-muted">{t('update_released')}</dt>
                    <dd className="text-right">{formatDate(latest.publishedAt)}</dd>
                  </>
                ) : null}
                {latest?.checkedAt ? (
                  <>
                    <dt className="text-muted">{t('update_checked')}</dt>
                    <dd className="text-right">{formatDate(latest.checkedAt)}</dd>
                  </>
                ) : null}
              </dl>
              <div className="space-y-3 border-t border-border pt-4 text-sm">
                <RequestStatus info={info} progress={progress} error={error} />
                {lastFailure ? (
                  <p className="text-danger" role="alert">{t('update_last_attempt', { msg: lastFailure })}</p>
                ) : null}
                {canOffer && info.canSelfUpdate ? (
                  <button type="button" className="btn btn-primary w-full" onClick={start} disabled={busy}>
                    {starting ? <Spinner /> : <Download className="size-4 shrink-0" aria-hidden="true" />}
                    {starting ? t('update_starting') : t('update_to_version', { version: latest.version })}
                    {!starting && info.asset?.size > 0 ? <span>· {formatBytes(info.asset.size)}</span> : null}
                  </button>
                ) : null}
                {canOffer && !info.canSelfUpdate ? (
                  <div>
                    <p className="font-medium">{t('update_panel_unavailable')}</p>
                    <p className="mt-1 text-muted">{info.reason}</p>
                  </div>
                ) : null}
              </div>
            </section>

            {cffetch ? (
              <CffetchUpdate
                info={cffetch}
                onChange={setCffetch}
                disabled={serverBusy || !!error}
                serverUpdate={!!info.available}
              />
            ) : null}
          </div>

          {latest ? (
            <section className="card p-5" aria-labelledby="upd-notes">
              <div className="mb-4 flex flex-wrap items-center justify-between gap-2">
                <h2 id="upd-notes" className="font-semibold">
                  {t('update_whats_new_in', { name: latest.name || latest.version })}
                </h2>
                {latest.url ? (
                  <a href={latest.url} target="_blank" rel="noreferrer" className="btn btn-sm btn-ghost">
                    <ExternalLink className="size-4" aria-hidden="true" /> {t('update_release_on_github')}
                  </a>
                ) : null}
              </div>
              {notes.length ? (
                <div className="space-y-1 text-sm leading-relaxed whitespace-pre-wrap">
                  {notes.map((line, i) => <p key={i}>{line || ' '}</p>)}
                </div>
              ) : (
                <p className="text-sm text-muted">{t('update_notes_empty')}</p>
              )}
            </section>
          ) : null}
          <p className="text-xs leading-relaxed text-muted xl:col-span-2">{t('update_github_note')}</p>
        </div>
      ) : null}
    </>
  )
}
