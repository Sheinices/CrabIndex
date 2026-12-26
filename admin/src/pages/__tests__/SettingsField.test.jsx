// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (c) 2026 CrabIndex contributors

import { useState } from 'react'
import { describe, expect, it, vi } from 'vitest'
import { render, screen } from '@testing-library/react'
import userEvent from '@testing-library/user-event'
import { SettingsField } from '../settings/SettingsField.jsx'

function ProxyList({ changed }) {
  const [value, setValue] = useState([])
  return (
    <SettingsField
      field={{ type: 'stringList', key: 'trustedProxies' }}
      path="trustedProxies"
      value={value}
      onChange={(list) => {
        changed(list)
        setValue(list)
      }}
    />
  )
}

function EditableField({ path, type, initial }) {
  const [value, setValue] = useState(initial)
  return <SettingsField field={{ type, key: path }} path={path} value={value} onChange={setValue} />
}

describe('Automatic settings', () => {
  it.each([
    ['synctrackers', 'stringList', ['rutor', 'toloka'], 'rutor\ntoloka'],
    ['Rutracker.feedUrl', 'string', 'https://example.org/feed', 'https://example.org/feed'],
    ['Kinozal.feedUrl', 'string', 'https://kinozal.guru/rss.xml', 'https://kinozal.guru/rss.xml'],
  ])('restores a custom %s after toggling the default twice', async (path, type, initial, text) => {
    const user = userEvent.setup()
    render(<EditableField path={path} type={type} initial={initial} />)
    const field = screen.getByRole('textbox')
    const automatic = screen.getByRole('checkbox')
    await user.click(automatic)
    expect(field).toBeDisabled()
    expect(field).toHaveValue('')
    await user.click(automatic)
    expect(field).toBeEnabled()
    expect(field).toHaveValue(text)
  })

  it('keeps the explicit HTML choice for Kinozal when the RSS address is cleared', async () => {
    const user = userEvent.setup()
    render(<EditableField path="Kinozal.feedUrl" type="string" initial="https://kinozal.guru/rss.xml" />)
    const field = screen.getByRole('textbox')
    await user.clear(field)
    expect(field).toBeEnabled()
    expect(field).toHaveValue('')
    expect(screen.getByRole('checkbox')).not.toBeChecked()
  })
})

describe('Proxy settings', () => {
  it('lets the operator type multiple addresses without saving empty lines', async () => {
    const user = userEvent.setup()
    const changed = vi.fn()
    render(<ProxyList changed={changed} />)
    const input = screen.getByRole('textbox')
    await user.type(input, '172.18.0.2{Enter}{Enter}192.0.2.0/29{Enter}')
    expect(changed).toHaveBeenLastCalledWith(['172.18.0.2', '192.0.2.0/29'])
    await user.tab()
    expect(input).toHaveValue('172.18.0.2\n192.0.2.0/29')
  })

  it('distinguishes a missing header from explicit xff without changing it on mount', async () => {
    const user = userEvent.setup()
    const field = { type: 'select', key: 'clientIpHeader', enumValues: ['xff', 'x-real-ip', 'cloudflare'] }
    const onChange = vi.fn()
    const props = { field, path: field.key, onChange }
    const { rerender } = render(<SettingsField {...props} />)
    expect(screen.getByRole('combobox')).toHaveDisplayValue(/loopback/)
    expect(onChange).not.toHaveBeenCalled()
    await user.selectOptions(screen.getByRole('combobox'), 'xff')
    expect(onChange).toHaveBeenCalledWith('xff')
    rerender(<SettingsField {...props} value="xff" />)
    expect(screen.queryByRole('option', { name: /loopback/ })).not.toBeInTheDocument()
  })
})
