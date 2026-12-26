// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (c) 2026 CrabIndex contributors

import { CrabMark } from './CrabMark.jsx'
import './CrabLoader.css'

const traces = [
  'M46 14H90L116 40H172',
  'M8 54H172',
  'M64 94H100L126 68H172',
]

function Signals() {
  return (
    <svg className="crab-signals" viewBox="0 0 172 108" fill="none" stroke="currentColor" strokeWidth="1.25">
      <g opacity="0.35" strokeLinejoin="round">
        <circle cx="43" cy="14" r="3" />
        <circle cx="5" cy="54" r="3" />
        <circle cx="61" cy="94" r="3" />
        {traces.map((d) => (
          <path key={d} d={d} />
        ))}
      </g>
      {traces.map((d) => (
        <path key={d} className="crab-pulse" d={d} pathLength="100" strokeLinecap="round" />
      ))}
    </svg>
  )
}

export function CrabLoader({ label, compact = false }) {
  return (
    <div className={compact ? 'crab-loader crab-loader-compact' : 'crab-loader'}>
      <div aria-hidden="true" className="crab-art">
        <Signals />
        <CrabMark />
        <Signals />
      </div>
      {!compact && (
        <p className="crab-wordmark">
          <span>Crab</span>Index
        </p>
      )}
      <p role="status" className="crab-status">
        {label}
      </p>
    </div>
  )
}
