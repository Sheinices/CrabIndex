// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (c) 2026 CrabIndex contributors

import { useId } from 'react'

export function CrabMark() {
  const id = useId()
  return (
    <svg className="crab-mark" viewBox="40 -16 400 278" fill="none">
      <defs>
        <linearGradient id={`${id}-shell`} x2="0.25" y2="1">
          <stop stopColor="#ff941b" />
          <stop offset=".55" stopColor="#ff4d06" />
          <stop offset="1" stopColor="#c72404" />
        </linearGradient>
        <linearGradient id={`${id}-rack`} x2="0.4" y2="1">
          <stop stopColor="#38465a" />
          <stop offset="1" stopColor="#131c2c" />
        </linearGradient>
        <radialGradient id={`${id}-eye`} cx=".32" cy=".3" r=".72">
          <stop stopColor="#49556d" />
          <stop offset="1" stopColor="#111a29" />
        </radialGradient>
        <g id={`${id}-limbs`} fill={`url(#${id}-shell)`} strokeLinejoin="round">
          <path fill="#1d283b" d="M181 126 107 95 98 118 158 157 89 147 90 170 172 179 124 191 140 202 188 190Z" />
          <path d="M179 151 110 130Q101 128 92 133L58 168Q47 195 73 223L79 180 111 151 175 164Z" />
          <path fill="#bd2d08" d="M73 223 58 177 79 180ZM111 151 157 149 175 164Z" />
          <path fill="#ff9b22" d="M58 168 92 133 106 131 79 163Z" />
          <path d="M181 162 130 158 96 184Q82 208 109 235L115 200 137 178 183 172Z" />
          <path fill="#bf2605" d="M109 235 96 192 115 200ZM137 178 130 158 161 172Z" />
          <path d="M181 174 139 194Q124 217 162 243L154 207 192 190Z" />
          <path fill="#b82806" d="M162 243 139 202 154 207Z" />
          <g className="crab-claw">
            <path d="M166 119 126 82 102 118 165 143Z" />
            <path fill="#a72206" d="M102 118 139 116 165 143Z" />
            <path fill="#1b2639" d="M102 117 103 29 147 3 170 2Q148 9 126 55L179 21 148 74Z" />
            <path d="M102 118 77 65 99 20Q135 -7 171 2 142 5 120 30L132 75Z" />
            <path fill="#ffae30" d="M99 20Q136 -7 171 2 142 5 120 30Z" />
            <path fill="#ff6810" d="M99 20 120 30 132 75 105 94Z" />
            <path fill="#bc2407" d="M77 65 105 94 102 118Z" />
            <path d="M132 75 128 54 180 20Q174 70 137 92Z" />
            <path fill="#ff8917" d="M128 54 180 20 152 60 132 75Z" />
          </g>
        </g>
        <g id={`${id}-stalk`}>
          <path d="M210 80 201 55" stroke="#222b3b" strokeWidth="10" strokeLinecap="round" />
          <circle cx="201" cy="53" r="18" fill={`url(#${id}-eye)`} stroke="#fc5e0e" strokeWidth="2" />
          <circle cx="196" cy="48" r="5" fill="#f3f6fa" />
        </g>
      </defs>

      <use href={`#${id}-limbs`} />
      <use href={`#${id}-limbs`} transform="translate(480 0) scale(-1 1)" />

      {/* Three bays share one slanted face. */}
      <path
        fill={`url(#${id}-shell)`}
        d="M160 96Q160 91 168 88L230 67Q240 64 250 67L312 88Q320 91 320 96
           V155Q320 166 313 174L297 194 248 215Q240 219 232 215L183 194 167 174Q160 166 160 155Z"
      />
      <path fill={`url(#${id}-rack)`} d="M240 126 320 96V155Q320 166 313 174L297 194 248 215Q244 217 240 217Z" />
      <path fill="#ff8415" d="M160 96 230 67Q240 64 250 67L320 96 240 126Z" />
      <path fill="#ff6509" d="M240 65 250 67 320 96 240 126Z" />
      <path
        fill="none"
        stroke="#fff7e9"
        strokeWidth="5"
        d="M160 96 233 124Q240 127 247 124L320 96
           M160 127 233 155Q240 158 247 155L320 127
           M160 157 233 186Q240 189 247 186L320 157"
      />
      <g fill="#eef3fc">
        <circle cx="263" cy="132" r="4" />
        <circle cx="277" cy="127" r="4" />
        <circle cx="263" cy="163" r="4" />
        <circle cx="277" cy="158" r="4" />
        <circle cx="263" cy="194" r="4" />
        <circle cx="277" cy="189" r="4" />
      </g>
      <g fill="#ff9c29">
        <circle className="crab-led" cx="291" cy="122" r="5" />
        <circle className="crab-led" cx="291" cy="153" r="5" />
        <circle className="crab-led" cx="291" cy="184" r="5" />
      </g>
      <use href={`#${id}-stalk`} />
      <use href={`#${id}-stalk`} transform="translate(480 0) scale(-1 1)" />
    </svg>
  )
}
