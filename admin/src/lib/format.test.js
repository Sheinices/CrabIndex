// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (c) 2026 CrabIndex contributors

import { describe, expect, it } from 'vitest'
import { formatBytes, formatDuration, jobPercent, jobSummary, prettyResponse } from './format.js'

describe('format helpers', () => {
  it('formats durations and sizes', () => {
    expect(formatDuration(42)).toBe('42 с')
    expect(formatDuration(3700)).toBe('1 ч 1 мин')
    expect(formatDuration(90000)).toBe('1 д 1 ч')
    expect(formatBytes(512)).toBe('512 Б')
    expect(formatBytes(1536)).toBe('1.5 КБ')
  })

  it('computes job progress', () => {
    expect(jobPercent({ percent: 42 })).toBe(42)
    expect(jobPercent({ percent: null, pagesCompleted: 1, pagesTotal: 4 })).toBe(25)
    expect(jobPercent({ pagesTotal: 0 })).toBeNull()
  })

  it('keeps archive outcomes distinct and supports older servers', () => {
    const job = {
      pagesCompleted: 10,
      pagesTotal: 12,
      pagesSucceeded: 6,
      pagesSkipped: 3,
      pagesFailed: 1,
      currentPage: 0,
    }
    expect(jobSummary(job)).toBe('Страниц 10 из 12 · Успешно 6 · Пропущено 3 · Ошибок 1 · Страница 0')
    expect(jobSummary({ ...job, pagesSkipped: undefined })).not.toContain('Пропущено')
    expect(jobSummary({ summary: 'running' })).toBe('running')
  })

  it('pretty-prints JSON text responses', () => {
    expect(prettyResponse('{"a":1}')).toBe('{\n  "a": 1\n}')
    expect(prettyResponse('plain')).toBe('plain')
  })
})
