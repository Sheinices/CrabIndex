// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (c) 2026 CrabIndex contributors

import { lazy, Suspense, useCallback, useEffect, useMemo, useRef, useState } from 'react'
import { useBlocker, useSearchParams } from 'react-router'
import {
  CheckCircle2,
  ChevronDown,
  Code2,
  Copy,
  ExternalLink,
  FileCheck2,
  KeyRound,
  ListTree,
  RefreshCw,
  Save,
  Search,
  Sparkles,
} from 'lucide-react'
import * as apiClient from '../../lib/api.js'
import {
  adminAccessChanges,
  adminEntryUrl,
  deepClone,
  getByPath,
  setByPath,
  validateAdminSection,
  withAdminGroup,
} from '../../lib/config.js'
import { useToast } from '../../components/Toast.jsx'
import { useConfirm } from '../../components/Confirm.jsx'
import { Modal } from '../../components/Modal.jsx'
import { DocsLink, ErrorBox, PageHeader, Spinner } from '../../components/ui.jsx'
import { useTheme } from '../../hooks/useTheme.js'
import { formatDate } from '../../lib/format.js'
import { SettingsField } from './SettingsField.jsx'
import { ACCESS_LABELS, DiffDialog } from './DiffDialog.jsx'
import { tGlobal, useT } from '../../lang/index.jsx'

const CodeEditor = lazy(() => import('./CodeEditor.jsx'))

function focusInvalidField(path) {
  const fields = document.querySelectorAll('[data-setting][aria-invalid="true"]')
  const field = Array.from(fields).find((item) => item.dataset.setting === path)
  if (!field) return false
  const details = field.closest('details')
  if (details) details.open = true
  field.focus({ preventScroll: true })
  field.scrollIntoView?.({ block: 'center' })
  return true
}

function FieldGrid({ fields, data, onChange, prefix, problems, onInvalid }) {
  return (
    <div className="grid gap-x-5 gap-y-6 wrap-anywhere @xl:grid-cols-2">
      {(fields || []).map((field) => {
        const path = prefix ? `${prefix}.${field.key}` : field.key
        return (
          <SettingsField
            key={path}
            field={field}
            path={path}
            value={getByPath(data, path)}
            onChange={(v) => onChange(path, v)}
            problem={problems[path]}
            onInvalid={(problem) => onInvalid(path, problem)}
          />
        )
      })}
    </div>
  )
}

function TrackersGroup({ group, data, original, requestedTracker, ...editor }) {
  const t = useT()
  const trackers = group.trackers || []
  const selected = trackers.find((tr) => tr.trackerSlug === requestedTracker)
  const [q, setQ] = useState(selected?.title ?? '')
  const search = q.trim().toLowerCase()
  const list = trackers.filter((tr) => {
    if (!search) return true
    // Keep the editor visible while replacing the address used to find it.
    const hosts = tr.fields.find((field) => field.key === 'host')?.enumValues || []
    const values = [
      tr.title,
      ...hosts,
      data[tr.id]?.host,
      original[tr.id]?.host,
      data[tr.id]?.alias,
      original[tr.id]?.alias,
    ]
    return values.some((value) => value?.toLowerCase().includes(search))
  })
  return (
    <div className="space-y-3">
      <div className="relative max-w-sm">
        <Search className="pointer-events-none absolute top-1/2 left-3 size-4 -translate-y-1/2 text-muted" aria-hidden="true" />
        <input
          type="search"
          className="input pl-9"
          placeholder={t('st_search_tracker_host')}
          aria-label={t('tr_search')}
          value={q}
          onChange={(e) => setQ(e.target.value)}
        />
      </div>
      <p className="text-xs text-muted">{t('st_shown_of', { shown: list.length, total: trackers.length })}</p>
      {list.map((tr) => (
        <details key={tr.id} open={tr === selected || undefined} className="group rounded-xl border border-border">
          <summary className="flex cursor-pointer list-none items-center gap-3 px-4 py-3 [&::-webkit-details-marker]:hidden">
            <span className="shrink-0 font-medium">{tr.title}</span>
            <span className="truncate font-mono text-xs text-muted">{String(getByPath(data, `${tr.id}.host`) ?? '')}</span>
            <ChevronDown className="ml-auto size-4 shrink-0 transition-transform group-open:rotate-180" aria-hidden="true" />
          </summary>
          <div className="@container border-t border-border p-4">
            <FieldGrid fields={tr.fields} data={data} prefix={tr.id} {...editor} />
          </div>
        </details>
      ))}
    </div>
  )
}

function accessSummary(original, data) {
  const changes = adminAccessChanges(original, data)
  if (!changes.length) return null

  let warning
  if (data.admin?.enable === false) warning = 'st_admin_disabled_note'
  else if (!data.admin?.token) warning = 'st_admin_token_missing'
  else if (!data.devkey) warning = 'st_admin_key_missing'

  const urlChanged = changes.includes('admin.path') || changes.includes('admin.token')
  return {
    changes,
    warning,
    url: urlChanged && !warning ? adminEntryUrl(data) : null,
  }
}

function SavedAccessDialog({ info, onClose }) {
  const t = useT()
  const toast = useToast()
  if (!info) return null
  const copy = async () => {
    try {
      await navigator.clipboard.writeText(info.url)
      toast.info(t('st_addr_copied'))
    } catch {
      toast.error(t('copy_failed'))
    }
  }
  return (
    <Modal
      open
      onClose={onClose}
      title={t('st_access_changed_title')}
      description={t('st_config_saved')}
      footer={
        <>
          <button type="button" className="btn" onClick={onClose}>
            {t('close')}
          </button>
          {info.url ? (
            <a className="btn btn-primary" href={info.url}>
              <ExternalLink className="size-4" aria-hidden="true" /> {t('st_go_new_addr')}
            </a>
          ) : null}
        </>
      }
    >
      <div className="space-y-3 text-sm">
        <ul className="list-disc pl-5 text-muted">
          {info.changes.map((k) => (
            <li key={k}>{t(ACCESS_LABELS[k] || k)}</li>
          ))}
        </ul>
        {info.warning ? <p className="text-danger">{t(info.warning)}</p> : null}
        {info.url ? (
          <div>
            <p className="label">{t('st_entry_addr')}</p>
            <div className="flex gap-2">
              <code className="input min-w-0 overflow-x-auto font-mono text-xs whitespace-nowrap">{info.url}</code>
              <button type="button" className="btn" onClick={copy} aria-label={t('st_copy_addr')}>
                <Copy className="size-4" aria-hidden="true" />
              </button>
            </div>
            <p className="mt-2">{t('st_session_old_addr')}</p>
          </div>
        ) : null}
        {!info.warning && info.changes.includes('devkey') ? <p>{t('st_use_new_devkey')}</p> : null}
        <p className="text-xs text-muted">
          {t('st_cmd_note_prefix')} <code className="font-mono">crabindex admin</code>.
        </p>
      </div>
    </Modal>
  )
}

export default function SettingsPage() {
  const t = useT()
  const toast = useToast()
  const confirm = useConfirm()
  const { theme } = useTheme()
  // `?group=waf` deep-links to a settings group (e.g. from the WAF page).
  const [searchParams, setSearchParams] = useSearchParams()
  const requestedGroup = searchParams.get('group')
  const loadRequest = useRef(null)
  const pendingFocus = useRef(null)

  const [loading, setLoading] = useState(true)
  const [loadError, setLoadError] = useState(null)
  const [operation, setOperation] = useState(null)
  const busy = loading || !!operation
  const [meta, setMeta] = useState({})
  const [schema, setSchema] = useState(null)
  const [original, setOriginal] = useState({})
  const [formData, setFormData] = useState({})
  const [raw, setRaw] = useState('')
  const [rawBase, setRawBase] = useState('')
  const [format, setFormat] = useState('yaml')
  const [mode, setMode] = useState('form')
  const [problems, setProblems] = useState({})
  const hasProblems = Object.keys(problems).length > 0
  const formChanged = useMemo(() => JSON.stringify(original) !== JSON.stringify(formData), [original, formData])
  const dirty = hasProblems || formChanged || (mode === 'raw' && raw !== rawBase)
  const [rev, setRev] = useState(0)
  const [validation, setValidation] = useState(null)
  const [pending, setPending] = useState(null)
  const [accessInfo, setAccessInfo] = useState(null)

  const groups = schema?.groups || []
  const group = groups.find((g) => g.id === requestedGroup) || groups[0]
  const selectGroup = (id) => {
    const next = new URLSearchParams(searchParams)
    next.set('group', id)
    next.delete('tracker')
    setSearchParams(next, { replace: true })
  }

  const showProblem = (path, groupId) => {
    if (focusInvalidField(path)) return
    pendingFocus.current = path
    if (groupId !== group.id) {
      selectGroup(groupId)
    } else {
      // Reset a search hiding the tracker. Invalid drafts stay in problems.
      if (searchParams.has('tracker')) selectGroup(groupId)
      setRev((r) => r + 1)
    }
  }

  useEffect(() => {
    if (pendingFocus.current) {
      focusInvalidField(pendingFocus.current)
      pendingFocus.current = null
    }
  }, [group?.id, rev])

  const load = useCallback(async (fmt) => {
    loadRequest.current?.abort()
    const controller = new AbortController()
    loadRequest.current = controller
    const { signal } = controller
    setLoading(true)
    setLoadError(null)
    try {
      const res = await apiClient.getConfig(fmt, { signal })
      if (signal.aborted) return
      if (!res?.ok || !res.data) throw new Error(res?.error || tGlobal('st_err_load'))
      let sch = res.schema
      if (!sch) sch = (await apiClient.getConfigSchema({ signal }))?.schema
      if (signal.aborted) return
      if (!sch?.groups?.length) throw new Error(tGlobal('st_schema_empty'))
      setSchema(withAdminGroup(sch))
      setOriginal(deepClone(res.data || {}))
      setFormData(deepClone(res.data || {}))
      setRaw(res.content || '')
      setRawBase(res.content || '')
      setFormat((res.displayFormat || res.format) === 'json' ? 'json' : 'yaml')
      setMeta({
        path: res.path,
        format: res.format,
        lastModifiedUtc: res.lastModifiedUtc,
        revision: res.revision,
        sensitiveFields: res.sensitiveFields,
      })
      setProblems({})
      setValidation(null)
      setRev((r) => r + 1)
    } catch (e) {
      if (!signal.aborted && e?.status !== 401) setLoadError(e)
    } finally {
      if (!signal.aborted) setLoading(false)
    }
  }, [])

  useEffect(() => {
    load()
    return () => loadRequest.current?.abort()
  }, [load])

  useEffect(() => {
    if (!dirty) return undefined
    const onUnload = (e) => {
      e.preventDefault()
      e.returnValue = ''
    }
    window.addEventListener('beforeunload', onUnload)
    return () => window.removeEventListener('beforeunload', onUnload)
  }, [dirty])

  const blocker = useBlocker(({ currentLocation, nextLocation }) => dirty && currentLocation.pathname !== nextLocation.pathname)
  useEffect(() => {
    if (blocker.state !== 'blocked') return
    confirm({
      title: t('st_unsaved_title'),
      message: <p>{t('st_unsaved_msg')}</p>,
      confirmLabel: t('st_leave'),
      danger: true,
    }).then((ok) => (ok ? blocker.proceed() : blocker.reset()))
  }, [blocker, confirm, t])

  const onFieldChange = useCallback((path, value) => {
    const before = getByPath(original, path)
    const nextValue = value === null && (before === '' || before === undefined) ? before : value
    setFormData((d) => setByPath(d, path, nextValue))
    setValidation(null)
    setProblems((prev) => {
      if (!prev[path]) return prev
      const next = { ...prev }
      delete next[path]
      return next
    })
  }, [original])

  const editor = {
    data: formData,
    onChange: onFieldChange,
    problems,
    onInvalid: (path, problem) => {
      setValidation(null)
      setProblems((prev) => ({ ...prev, [path]: { ...problem, group: group.id } }))
    },
  }

  /** Current editor state as `{ data, format }` (raw mode is parsed server-side). */
  const payload = async () => {
    if (mode === 'form') return { data: deepClone(formData), format }
    const parsed = await apiClient.parseConfig({ content: raw, format })
    if (!parsed?.ok || !parsed.data) throw new Error(parsed?.error || t('st_err_parse'))
    return { data: parsed.data, format }
  }

  const guard = async (action, fn) => {
    if (busy || hasProblems) return
    setOperation(action)
    setValidation(null)
    try {
      await fn()
    } catch (e) {
      if (e?.status === 401) return
      // Keep errors next to the editor or the open confirmation until the next edit.
      if (action === 'save') {
        setPending((current) => ({ ...current, saveError: e }))
      } else {
        setValidation({ requestError: e })
      }
    } finally {
      setOperation(null)
    }
  }

  const switchMode = (next) =>
    guard('mode', async () => {
      if (next === mode) return
      if (next === 'raw') {
        const r = await apiClient.renderConfig({ data: formData, format })
        if (!r?.ok) throw new Error(r?.error || t('st_err_render'))
        setRaw(r.content || '')
        setRawBase(r.content || '')
      } else {
        const p = await apiClient.parseConfig({ content: raw, format })
        if (!p?.ok || !p.data) throw new Error(p?.error || t('st_err_parse'))
        setFormData(p.data)
        setRev((x) => x + 1)
      }
      setMode(next)
    })

  const changeFormat = (next) =>
    guard('format', async () => {
      if (next === format) return
      if (mode === 'raw') {
        const { data } = await payload()
        const r = await apiClient.renderConfig({ data, format: next })
        if (!r?.ok) throw new Error(r?.error || t('st_err_render'))
        setFormData(data)
        setRaw(r.content || '')
        setRawBase(r.content || '')
      }
      setFormat(next)
    })

  const validate = () =>
    guard('validate', async () => {
      const p = await payload()
      const res = await apiClient.validateConfig(p)
      const errors = [...new Set([...(res?.errors || []), ...validateAdminSection(p.data)])]
      if (res?.error && !errors.includes(res.error)) errors.unshift(res.error)
      const merged = { ...res, errors, ok: res?.ok === true && errors.length === 0 }
      setValidation(merged)
      if (merged.ok && !merged.warnings?.length) toast.success(t('st_valid_ok'))
      else if (merged.ok) toast.info(t('st_valid_warn'))
      else toast.error(t('st_valid_err'))
    })

  const formatDoc = () =>
    guard('formatDoc', async () => {
      const p = await payload()
      const res = await apiClient.formatConfig(p)
      if (!res?.ok) throw new Error(res?.error || t('st_err_format'))
      setFormData(res.data || p.data)
      setRaw(res.content || '')
      setRawBase(res.content || '')
      setMode('raw')
      setValidation(null)
      setRev((x) => x + 1)
      toast.success(t('st_formatted'))
    })

  const prepareSave = () =>
    guard('preview', async () => {
      const { data } = await payload()
      const snapshot = {
        data,
        format: meta.format || format,
        expectedRevision: meta.revision,
      }
      const diff = await apiClient.diffConfig(snapshot)
      if (!diff?.ok || !diff.validation) throw new Error(diff?.error || t('st_err_save'))
      setPending({
        payload: snapshot,
        diff,
        adminErrors: validateAdminSection(data),
        access: accessSummary(original, data),
      })
    })

  const confirmSave = () =>
    guard('save', async () => {
      const { payload: p, access } = pending
      const res = await apiClient.saveConfig(p)
      if (!res?.ok) throw new Error(res?.error || res?.message || t('st_err_save'))
      setPending(null)
      toast.success(t('st_saved'), res.message)
      setAccessInfo(access)
      setOriginal(p.data)
      setFormData(p.data)
      setRawBase(raw)
      setValidation(null)
      setMeta((prev) => ({ ...prev, lastModifiedUtc: res.lastModifiedUtc }))
      // Changing access can immediately invalidate the session or the entire old path.
      if (!access) await load(format)
    })

  const reload = async () => {
    if (dirty) {
      const ok = await confirm({
        title: t('st_reload_title'),
        message: <p>{t('st_reload_msg')}</p>,
        danger: true,
        confirmLabel: t('st_reload'),
      })
      if (!ok) return
    }
    load(format)
  }

  if (!schema) {
    return (
      <>
        <PageHeader title={t('nav_settings')} />
        {loading ? (
          <Spinner className="size-5" label={t('st_loading_config')} />
        ) : (
          <ErrorBox error={loadError} onRetry={() => load()} />
        )}
      </>
    )
  }

  return (
    <>
      <PageHeader
        title={t('nav_settings')}
        description={
          <>
            <span className="font-mono">{meta.path || 'init.yaml'}</span>
            {meta.lastModifiedUtc ? t('st_modified', { date: formatDate(meta.lastModifiedUtc) }) : ''}
            {dirty ? <span className="ml-2 font-medium text-warn">{t('st_dirty')}</span> : null}
          </>
        }
        actions={
          <>
            {original.web !== false ? (
              <DocsLink href="/docs/configuration/overview/#редактирование-в-админ-панели" />
            ) : null}
            <button type="button" className="btn btn-sm" onClick={reload} disabled={busy}>
              {loading ? <Spinner /> : <RefreshCw className="size-4" aria-hidden="true" />} {t('st_reload')}
            </button>
            <button type="button" className="btn btn-sm" onClick={formatDoc} disabled={busy || hasProblems}>
              {operation === 'formatDoc' ? <Spinner /> : <Sparkles className="size-4" aria-hidden="true" />} {t('st_format')}
            </button>
            <button type="button" className="btn btn-sm" onClick={validate} disabled={busy || hasProblems}>
              {operation === 'validate' ? <Spinner /> : <FileCheck2 className="size-4" aria-hidden="true" />} {t('st_validate')}
            </button>
            <button
              type="button"
              className="btn btn-primary btn-sm"
              onClick={prepareSave}
              disabled={busy || hasProblems || !dirty}
            >
              {operation === 'preview' ? <Spinner /> : <Save className="size-4" aria-hidden="true" />} {t('st_save_ellipsis')}
            </button>
          </>
        }
      />
      <ErrorBox error={loadError} onRetry={reload} />

      <div className="mb-4 flex flex-wrap items-center gap-3">
        <div role="group" aria-label={t('st_editor_mode')} className="inline-flex rounded-lg border border-border p-0.5">
          {[
            { id: 'form', label: t('st_mode_form'), icon: ListTree },
            { id: 'raw', label: t('st_mode_raw'), icon: Code2 },
          ].map(({ id, label, icon: Icon }) => (
            <button
              key={id}
              type="button"
              aria-pressed={mode === id}
              onClick={() => switchMode(id)}
              disabled={busy || hasProblems}
              className={`inline-flex items-center gap-2 rounded-md px-3 py-1.5 text-sm disabled:opacity-60 ${
                mode === id ? 'bg-brand/15 font-medium text-accent' : 'text-muted hover:text-fg'
              }`}
            >
              <Icon className="size-4" aria-hidden="true" /> {label}
            </button>
          ))}
        </div>
        <label className="flex items-center gap-2 text-sm">
          <span className="text-muted">{t('st_format_label')}</span>
          <select
            className="input w-auto py-1.5"
            value={format}
            onChange={(e) => changeFormat(e.target.value)}
            disabled={busy || hasProblems}
          >
            <option value="yaml">YAML</option>
            <option value="json">JSON</option>
          </select>
        </label>
        {meta.format && meta.format !== format ? (
          <p className="text-xs text-muted">{t('st_disk_format', { format: meta.format.toUpperCase() })}</p>
        ) : null}
        {mode === 'raw' || group?.id === 'admin' || group?.id === 'server' ? (
          <p className="text-xs leading-relaxed text-muted">
            <KeyRound className="mr-1 inline size-3.5 text-accent" aria-hidden="true" />
            {t('st_key_note_prefix')} <code>admin.path</code>, <code>admin.token</code> {t('or')}{' '}
            <code>devkey</code> {t('st_key_note_suffix')}
          </p>
        ) : null}
      </div>

      {hasProblems ? (
        <div role="alert" className="mb-4 rounded-lg border border-danger/40 bg-danger/10 px-4 py-3 text-sm text-danger">
          <p className="font-medium">{t('st_fix_fields')}</p>
          <ul className="mt-1 space-y-1">
            {Object.entries(problems).map(([path, problem]) => (
              <li key={path} className="wrap-anywhere">
                <button
                  type="button"
                  className="font-mono text-xs underline"
                  onClick={() => showProblem(path, problem.group)}
                >
                  {path}
                </button>
                {' — '}{t(problem.key, { limit: problem.limit })}
              </li>
            ))}
          </ul>
        </div>
      ) : null}

      <ErrorBox error={validation?.requestError} />
      {validation && !validation.requestError ? (
        <div
          role="status"
          className={`mb-4 rounded-xl border px-4 py-3 text-sm ${validation.ok ? 'border-ok/40 bg-ok/10' : 'border-danger/40 bg-danger/10 text-danger'}`}
        >
          <p className="flex items-center gap-2 font-medium">
            {validation.ok ? <CheckCircle2 className="size-4 text-ok" aria-hidden="true" /> : null}
            {validation.ok ? t(validation.warnings?.length ? 'st_valid_warn' : 'st_valid_ok') : t('st_valid_errors')}
          </p>
          {validation.errors?.length || validation.warnings?.length ? (
            <ul className="mt-1 list-disc pl-5">
              {(validation.errors || []).map((e) => (
                <li key={e}>{e}</li>
              ))}
              {(validation.warnings || []).map((w) => (
                <li key={w} className="text-warn">
                  {w}
                </li>
              ))}
            </ul>
          ) : null}
        </div>
      ) : null}

      {mode === 'raw' ? (
        <Suspense fallback={<Spinner label={t('st_loading_editor')} />}>
          <CodeEditor
            value={raw}
            format={format}
            theme={theme}
            readOnly={busy}
            label={t('st_config_label')}
            onChange={(v) => {
              setRaw(v)
              setValidation(null)
            }}
          />
        </Suspense>
      ) : (
        <div className="grid items-start gap-5 lg:grid-cols-[12rem_minmax(0,1fr)] xl:grid-cols-[14rem_minmax(0,1fr)]">
          <nav aria-label={t('st_groups')} className="lg:sticky lg:top-4 lg:max-h-[calc(100dvh-2rem)] lg:overflow-y-auto">
            <label className="lg:hidden">
              <span className="sr-only">{t('st_group')}</span>
              <select className="input" value={group?.id || ''} onChange={(e) => selectGroup(e.target.value)}>
                {groups.map((g) => (
                  <option key={g.id} value={g.id}>
                    {g.title}
                  </option>
                ))}
              </select>
            </label>
            <ul className="hidden space-y-0.5 lg:block">
              {groups.map((g) => (
                <li key={g.id}>
                  <button
                    type="button"
                    onClick={() => selectGroup(g.id)}
                    aria-current={group?.id === g.id ? 'true' : undefined}
                    className={`w-full rounded-lg px-3 py-2 text-left text-sm ${group?.id === g.id ? 'bg-brand/15 font-medium text-accent' : 'text-muted hover:bg-surface-2 hover:text-fg'}`}
                  >
                    {g.title}
                    {g.id === 'admin' ? <KeyRound className="ml-2 inline size-3.5" aria-hidden="true" /> : null}
                  </button>
                </li>
              ))}
            </ul>
          </nav>
          {group ? (
            <section
              className="card @container min-w-0 p-4 sm:p-5"
              aria-labelledby="settings-group-title"
              key={`${group.id}-${rev}`}
            >
              <h2 id="settings-group-title" className="font-semibold">
                {group.title}
              </h2>
              {group.description ? <p className="mt-1 mb-4 text-sm text-muted">{group.description}</p> : <div className="mb-4" />}
              {group.id === 'admin' ? (
                <div className="mb-4 rounded-lg border border-brand/40 bg-brand/10 px-3 py-2 text-sm">
                  {t('st_current_entry')} <code className="font-mono text-xs break-all">{adminEntryUrl(original).replace(/\?.*$/, (m) => (m.length > 1 ? '?••••••' : ''))}</code>
                  <br />
                  <span className="text-muted">{t('st_after_change_note')}</span>
                </div>
              ) : null}
              <fieldset disabled={busy} aria-busy={busy} className="min-w-0">
                {group.trackers ? (
                  <TrackersGroup
                    group={group}
                    original={original}
                    requestedTracker={searchParams.get('tracker')}
                    {...editor}
                  />
                ) : (
                  <FieldGrid fields={group.fields} {...editor} />
                )}
              </fieldset>
            </section>
          ) : (
            <p className="text-sm text-muted">{t('st_schema_empty')}</p>
          )}
        </div>
      )}

      <DiffDialog
        open={!!pending}
        diff={pending?.diff}
        extraErrors={pending?.adminErrors}
        accessChanges={pending?.access?.changes}
        accessWarning={pending?.access?.warning}
        saveError={pending?.saveError}
        sensitiveFields={meta.sensitiveFields}
        busy={busy}
        onClose={() => {
          if (!busy) setPending(null)
        }}
        onConfirm={confirmSave}
      />
      <SavedAccessDialog info={accessInfo} onClose={() => setAccessInfo(null)} />
    </>
  )
}
