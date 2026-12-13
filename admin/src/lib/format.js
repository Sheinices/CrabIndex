// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (c) 2026 CrabIndex contributors

import { tGlobal as tg } from '../lang/index.jsx'

const nf = new Intl.NumberFormat('ru-RU')

export function formatNumber(n) {
  const v = Number(n)
  return Number.isFinite(v) ? nf.format(v) : '-'
}

export function formatBytes(n) {
  const v = Number(n)
  if (!Number.isFinite(v) || v < 0) return '-'
  const units = tg('fmt_bytes_units').split(',')
  let i = 0
  let x = v
  while (x >= 1024 && i < units.length - 1) {
    x /= 1024
    i++
  }
  return `${i === 0 ? x : x.toFixed(x < 10 ? 1 : 0)} ${units[i]}`
}

export function formatDuration(seconds) {
  const s = Math.floor(Number(seconds))
  if (!Number.isFinite(s) || s < 0) return '-'
  const d = Math.floor(s / 86400)
  const h = Math.floor((s % 86400) / 3600)
  const m = Math.floor((s % 3600) / 60)
  if (d) return tg('fmt_days_hours', { d, h })
  if (h) return tg('fmt_hours_minutes', { h, m })
  if (m) return tg('fmt_minutes', { m })
  return tg('fmt_seconds', { s })
}

export function formatDate(value) {
  if (!value) return '-'
  const d = new Date(value)
  if (Number.isNaN(d.getTime())) return String(value)
  return d.toLocaleString('ru-RU')
}

export function formatRelative(value, now = Date.now()) {
  if (!value) return '-'
  const t = new Date(value).getTime()
  if (Number.isNaN(t)) return String(value)
  const diff = Math.round((now - t) / 1000)
  if (diff < 0) return formatDate(value)
  if (diff < 60) return tg('fmt_just_now')
  return tg('fmt_ago', { duration: formatDuration(diff) })
}

/** Pretty-print a cron/dev response (JSON or text). */
export function prettyResponse(data) {
  if (data == null) return ''
  if (typeof data === 'string') {
    const t = data.trim()
    if (/^[[{]/.test(t)) {
      try {
        return JSON.stringify(JSON.parse(t), null, 2)
      } catch {
        return data
      }
    }
    return data
  }
  return JSON.stringify(data, null, 2)
}

export function jobPercent(job) {
  if (typeof job?.percent === 'number' && Number.isFinite(job.percent)) return Math.max(0, Math.min(100, job.percent))
  const done = Number(job?.pagesCompleted)
  const total = Number(job?.pagesTotal)
  if (total > 0 && Number.isFinite(done)) return Math.round((done / total) * 100)
  return null
}

export function jobSummary(job, t = tg) {
  if (job?.pagesSucceeded == null || job.pagesFailed == null) return job?.summary || ''

  const parts = [
    t('job_pages', { done: formatNumber(job.pagesCompleted), total: formatNumber(job.pagesTotal) }),
    t('job_succeeded', { count: formatNumber(job.pagesSucceeded) }),
  ]
  if (job.pagesSkipped != null) {
    parts.push(t('job_skipped', { count: formatNumber(job.pagesSkipped) }))
  }
  parts.push(t('job_failed', { count: formatNumber(job.pagesFailed) }))
  if (job.currentCategory) parts.push(t('job_category', { category: job.currentCategory }))
  if (job.currentPage != null) parts.push(t('job_page', { page: job.currentPage }))
  return parts.join(' · ')
}
