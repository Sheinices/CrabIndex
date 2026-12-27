// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (c) 2026 CrabIndex contributors

import { useId, useRef, useState } from 'react'
import { Eye, EyeOff, Wand2 } from 'lucide-react'
import { generateToken, stringListToText, textToStringList } from '../../lib/config.js'
import { Toggle } from '../../components/ui.jsx'
import { useT } from '../../lang/index.jsx'

function StringListField({ value, onChange, ...props }) {
  const t = useT()
  // Keep the trailing newline while editing, even though the document omits blank entries.
  const [draft, setDraft] = useState(null)
  return (
    <textarea
      {...props}
      className="input min-h-20 font-mono text-xs"
      value={draft ?? stringListToText(value)}
      spellCheck={false}
      placeholder={t('sf_one_per_line')}
      onChange={(e) => {
        const text = e.target.value
        setDraft(text)
        onChange(textToStringList(text))
      }}
      onBlur={() => setDraft(null)}
    />
  )
}

function DefaultChoice({ value, onChange, autoValue, emptyValue, children }) {
  // A temporary switch to automatic mode should not erase a custom list or URL.
  const manualValue = useRef(emptyValue)
  const toggle = (e) => {
    if (e.target.checked) {
      manualValue.current = value
      onChange(autoValue)
    } else {
      onChange(manualValue.current)
    }
  }

  return (
    <label className="mt-2 flex items-center gap-2 text-sm">
      <input type="checkbox" checked={value == null} onChange={toggle} />
      {children}
    </label>
  )
}

function JsonField({ value, onChange, problem, onInvalid, ...props }) {
  const [text, setText] = useState(() => problem?.text ?? (value == null ? '' : JSON.stringify(value, null, 2)))

  return (
    <textarea
      {...props}
      className="input min-h-32 font-mono text-xs"
      value={text}
      spellCheck={false}
      onChange={(e) => {
        const next = e.target.value
        setText(next)
        let parsed
        try {
          parsed = next.trim() ? JSON.parse(next) : null
        } catch {
          onInvalid({ text: next, key: 'sf_bad_json' })
          return
        }
        onChange(parsed)
      }}
    />
  )
}

function IntegerField({ field, value, onChange, problem, onInvalid, ...props }) {
  return (
    <input
      {...props}
      type="number"
      inputMode={field.min >= 0 ? 'numeric' : undefined}
      className="input tabular-nums"
      min={field.min ?? undefined}
      max={field.max ?? undefined}
      step="1"
      value={problem?.text ?? value ?? ''}
      onChange={(e) => {
        const text = e.target.value
        const n = e.target.valueAsNumber
        if (!Number.isSafeInteger(n)) {
          onInvalid({ text, key: 'sf_integer' })
        } else if (field.key === 'timeStatsUpdate' && n === 0) {
          onInvalid({ text, key: 'sf_stats_interval' })
        } else if (field.min != null && n < field.min) {
          onInvalid({ text, key: 'sf_min', limit: field.min })
        } else if (field.max != null && n > field.max) {
          onInvalid({ text, key: 'sf_max', limit: field.max })
        } else {
          onChange(n)
        }
      }}
    />
  )
}

function validAddress(text, mirror) {
  if (!text) return mirror
  const prefix = /^https?:\/\//i.exec(text)
  if (!prefix || /[\\?#\s]/.test(text)) return false
  const [authority, ...path] = text.slice(prefix[0].length).split('/')
  if (!authority || authority.includes('@') || (!mirror && path.some(Boolean))) return false
  try {
    const url = new URL(text)
    return !!url.hostname && url.port !== '0'
  } catch {
    return false
  }
}

function TrackerAddressField({ field, value, onChange, problem, onInvalid, ...props }) {
  const t = useT()
  const mirror = field.key === 'alias'
  const addresses = field.enumValues || []
  const text = problem?.text ?? value ?? ''

  const edit = (next) => {
    if (validAddress(next, mirror)) {
      onChange(next || null)
    } else {
      onInvalid({ text: next, key: mirror ? 'sf_bad_alias' : 'sf_bad_host' })
    }
  }

  return (
    <>
      <input
        {...props}
        type="url"
        className="input font-mono text-xs @sm:text-sm"
        autoCapitalize="none"
        autoComplete="off"
        spellCheck={false}
        required={!mirror}
        placeholder={mirror ? t('sf_alias_empty') : addresses[0]}
        value={text}
        onChange={(e) => edit(e.target.value)}
        onBlur={() => {
          if (!problem && text.endsWith('/')) edit(text.replace(/\/+$/, ''))
        }}
      />
      {addresses.length > 1 || (addresses.length === 1 && addresses[0] !== text) ? (
        <div className="mt-2 flex flex-wrap gap-2">
          {addresses.map((address, index) => (
            <button
              key={address}
              type="button"
              className="btn btn-sm max-w-full flex-wrap gap-x-1.5 gap-y-0.5 aria-pressed:border-brand aria-pressed:text-accent"
              aria-pressed={address === text}
              onClick={() => edit(address)}
            >
              <span className="font-mono wrap-anywhere">{address.replace(/^https?:\/\//, '')}</span>
              {index === 0 ? <span className="text-muted">{t('sf_host_default')}</span> : null}
            </button>
          ))}
        </div>
      ) : null}
    </>
  )
}

function PasswordField({ token, value, onChange, ...props }) {
  const t = useT()
  const [reveal, setReveal] = useState(false)
  return (
    <div className="flex items-center gap-2">
      <input
        {...props}
        type={reveal ? 'text' : 'password'}
        className="input min-w-0 flex-1 font-mono"
        autoComplete="off"
        spellCheck={false}
        value={value ?? ''}
        onChange={(e) => onChange(e.target.value || null)}
      />
      <button
        type="button"
        className="btn shrink-0 px-2.5"
        onClick={() => setReveal((r) => !r)}
        aria-label={reveal ? t('sf_hide') : t('sf_show')}
        aria-pressed={reveal}
        aria-controls={props.id}
      >
        {reveal ? <EyeOff className="size-4" aria-hidden="true" /> : <Eye className="size-4" aria-hidden="true" />}
      </button>
      {token ? (
        <button
          type="button"
          className="btn shrink-0 px-2.5"
          onClick={() => {
            onChange(generateToken())
            setReveal(true)
          }}
          title={t('sf_gen_token')}
          aria-label={t('sf_gen_token')}
        >
          <Wand2 className="size-4" aria-hidden="true" />
        </button>
      ) : null}
    </div>
  )
}

/** One schema-driven config field. Keep invalid drafts separate from the typed document. */
export function SettingsField({ field, path, value, onChange, problem, onInvalid }) {
  const t = useT()
  const id = useId()
  const descId = `${id}-desc`
  const errorId = `${id}-error`
  const description = field.description ? (
    <p id={descId} className="mt-1.5 text-xs leading-relaxed text-muted">
      {field.description}
    </p>
  ) : null
  const label = field.label || field.key
  const fieldKey = <span className="block font-mono text-xs font-normal text-muted">{path}</span>
  // Missing feed addresses select automatic discovery. An empty string explicitly selects HTML.
  const feed = path === 'Rutracker.feedUrl' || path === 'Kinozal.feedUrl'
  const props = {
    id,
    'data-setting': path,
    'aria-invalid': !!problem,
    'aria-describedby': [problem && errorId, field.description && descId].filter(Boolean).join(' ') || undefined,
  }

  if (field.type === 'bool') {
    return (
      <div className="space-y-1">
        <Toggle
          id={id}
          checked={!!value}
          onChange={onChange}
          label={<span className="font-medium">{label}</span>}
          describedBy={props['aria-describedby']}
        />
        {fieldKey}
        {description}
      </div>
    )
  }

  let control
  switch (field.type) {
    case 'url':
      control = (
        <TrackerAddressField
          {...props}
          field={field}
          value={value}
          onChange={onChange}
          problem={problem}
          onInvalid={onInvalid}
        />
      )
      break
    case 'int':
      control = <IntegerField {...props} field={field} value={value} onChange={onChange} problem={problem} onInvalid={onInvalid} />
      break
    case 'select': {
      const proxyHeader = path === 'clientIpHeader'
      const choices = field.enumValues || []
      const current = String(value ?? '')
      const known = choices.some((v) => String(v) === current)
      control = (
        <select
          {...props}
          className="input"
          value={current}
          onChange={(e) => {
            const next = e.target.value
            if (next === '') onChange(null)
            else onChange(path === 'tracksmod' ? Number(next) : next)
          }}
        >
          {(!proxyHeader || !current) && (
            <option value="" disabled={proxyHeader}>
              {t(proxyHeader ? 'sf_proxy_legacy_opt' : 'sf_default_opt')}
            </option>
          )}
          {current && !known ? <option value={current}>{current}</option> : null}
          {choices.map((v) => (
            <option key={v} value={v}>{v}</option>
          ))}
        </select>
      )
      break
    }
    case 'stringList': {
      const trackers = path === 'synctrackers'
      control = (
        <>
          <StringListField {...props} value={value} onChange={onChange} disabled={trackers && value == null} />
          {trackers ? (
            <DefaultChoice value={value} onChange={onChange} autoValue={null} emptyValue={[]}>
              {t('sf_all_trackers')}
            </DefaultChoice>
          ) : null}
          {trackers && value?.length === 0 ? <p className="mt-1 text-xs text-warn">{t('sf_no_trackers')}</p> : null}
        </>
      )
      break
    }
    case 'json':
      control = <JsonField {...props} value={value} onChange={onChange} problem={problem} onInvalid={onInvalid} />
      break
    case 'password':
      control = <PasswordField {...props} token={path === 'admin.token'} value={value} onChange={onChange} />
      break
    default: {
      control = (
        <>
          <input
            {...props}
            type="text"
            className="input"
            disabled={feed && value == null}
            placeholder={feed ? t(value == null ? 'sf_feed_auto' : 'sf_feed_html') : undefined}
            value={value == null ? '' : typeof value === 'object' ? JSON.stringify(value) : value}
            onChange={(e) => onChange(feed ? e.target.value : e.target.value || null)}
          />
          {feed ? (
            <DefaultChoice value={value} onChange={onChange} autoValue={undefined} emptyValue="">
              {t('sf_feed_default')}
            </DefaultChoice>
          ) : null}
        </>
      )
    }
  }

  const fullWidth = ['json', 'stringList', 'password'].includes(field.type) || feed || path === 'Kinozal.host'
  return (
    <div className={fullWidth ? 'col-span-full' : ''}>
      <label htmlFor={id} className="mb-1.5 block text-sm font-medium">
        {label}{' '}
        {fieldKey}
      </label>
      {control}
      {problem ? <p id={errorId} className="mt-1 text-xs text-danger">{t(problem.key, { limit: problem.limit })}</p> : null}
      {description}
    </div>
  )
}
