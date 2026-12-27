// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (c) 2026 CrabIndex contributors

import { afterEach, describe, expect, it, vi } from 'vitest'
import { fireEvent, render, screen, waitFor, within } from '@testing-library/react'
import userEvent from '@testing-library/user-event'
import { createMemoryRouter, RouterProvider } from 'react-router'
import { ConfirmProvider } from '../../components/Confirm.jsx'
import { ToastProvider } from '../../components/Toast.jsx'
import { LangProvider, useLang } from '../../lang/index.jsx'
import { setBaseForTests } from '../../lib/base.js'
import mockSchema from '../../../mock/fixtures/schema.json'
import SettingsPage from '../settings/Settings.jsx'

const trackerFields = mockSchema.groups.find((group) => group.id === 'trackers').trackers
const kinozal = trackerFields.find((tracker) => tracker.id === 'Kinozal')
const rutor = trackerFields.find((tracker) => tracker.id === 'Rutor')

const schema = {
  groups: [
    {
      id: 'server',
      title: 'Сервер',
      fields: [
        { key: 'listenport', label: 'Порт', type: 'int', min: 1, max: 65535 },
        { key: 'devkey', label: 'Ключ', type: 'password' },
        { key: 'listenip', label: 'Адрес', type: 'string' },
      ],
    },
    {
      id: 'logging',
      title: 'Журналы',
      fields: [{ key: 'logging.categories', label: 'Категории', type: 'json' }],
    },
    {
      id: 'trackers',
      title: 'Трекеры',
      trackers: [
        {
          id: 'Rutor',
          title: 'RuTor',
          trackerSlug: 'rutor',
          fields: [
            ...rutor.fields.filter((field) => ['host', 'alias'].includes(field.key)),
            { key: 'reqMinute', label: 'Запросы', type: 'int', min: 1 },
          ],
        },
        {
          ...kinozal,
          fields: kinozal.fields.filter((field) => ['host', 'feedUrl'].includes(field.key)),
        },
      ],
    },
  ],
}

function Editor() {
  const { setLang } = useLang()
  return (
    <>
      <button onClick={() => setLang('en')}>English</button>
      <SettingsPage />
    </>
  )
}

async function setup(entry = '/settings') {
  setBaseForTests('/admin')
  localStorage.setItem('crab.lang', 'ru')
  const user = userEvent.setup()
  let data = {
    listenport: 9117,
    listenip: '',
    devkey: 'demo',
    admin: { enable: true, token: 'demoToken1234', path: '/admin' },
    logging: { categories: { db: 'Warning' } },
    Rutor: { host: 'http://rutor.info', alias: null, reqMinute: 4 },
    Kinozal: { host: 'https://kinozal.guru', cookie: 'test-cookie' },
  }
  const requests = []
  let revision = 'rev1'
  vi.stubGlobal('fetch', async (url, opts) => {
    const path = url.split('/api/')[1].split('?')[0]
    const body = opts.body && JSON.parse(opts.body)
    requests.push({ path, method: opts.method, body })
    if (path === 'lang') return Response.json({ languages: [] })
    if (path === 'config' && opts.method === 'GET') {
      return Response.json({ ok: true, data, schema, format: 'json', path: 'init.conf', revision })
    }
    if (body?.expectedRevision && body.expectedRevision !== revision) {
      return Response.json({ ok: false, error: 'Конфигурация изменилась на сервере' })
    }
    if (path === 'config/validate') return Response.json({ ok: true, errors: [], warnings: [] })
    if (path === 'config/diff') {
      const field = Object.keys(body.data).find((key) => JSON.stringify(data[key]) !== JSON.stringify(body.data[key]))
      return Response.json({
        ok: true,
        validation: { ok: true },
        diffs: [{ path: field, oldValue: data[field], newValue: body.data[field] }],
      })
    }
    if (path === 'config' && opts.method === 'POST') {
      data = body.data
      return Response.json({ ok: true, format: body.format })
    }
    throw new Error('Unexpected request ' + url)
  })
  const router = createMemoryRouter([{ path: '/settings', element: <Editor /> }], { initialEntries: [entry] })
  render(
    <LangProvider>
      <ToastProvider>
        <ConfirmProvider>
          <RouterProvider router={router} />
        </ConfirmProvider>
      </ToastProvider>
    </LangProvider>,
  )
  await screen.findByRole('button', { name: 'Проверить' })
  const port = screen.queryByRole('spinbutton')
  const externalSave = () => {
    revision = 'rev2'
  }
  return { user, port, requests, router, externalSave }
}

afterEach(() => {
  vi.unstubAllGlobals()
  localStorage.clear()
})

describe('settings editor', () => {
  it('opens the selected tracker, previews its address and keeps RSS automatic after saving', async () => {
    const { user, requests } = await setup('/settings?group=trackers&tracker=kinozal')
    const field = screen.getByLabelText(/Адрес трекера Kinozal.host/)
    expect(field.closest('details').open).toBe(true)
    expect(field).toHaveValue('https://kinozal.guru')
    expect(screen.queryByText('RuTor')).toBeNull()
    expect(screen.getByRole('checkbox')).toBeChecked()

    await user.click(screen.getByRole('button', { name: 'kinozal.jumpingcrab.com' }))
    expect(field).toHaveValue('https://kinozal.jumpingcrab.com')
    await user.click(screen.getByRole('button', { name: 'Сохранить…' }))
    const dialog = await screen.findByRole('dialog')
    expect(dialog).not.toHaveTextContent('test-cookie')
    expect(requests.filter((r) => r.path === 'config' && r.method === 'POST')).toHaveLength(0)
    await user.click(within(dialog).getByRole('button', { name: 'Сохранить' }))
    await waitFor(() => expect(screen.queryByRole('dialog')).toBeNull())
    const saved = requests.find((r) => r.path === 'config' && r.method === 'POST')
    expect(saved.body.data.Kinozal).toEqual({ host: 'https://kinozal.jumpingcrab.com', cookie: 'test-cookie' })
    expect(screen.getByRole('checkbox')).toBeChecked()
    await user.click(screen.getByRole('button', { name: /kinozal\.guru/ }))
    expect(screen.getByLabelText(/Kinozal.host/)).toHaveValue('https://kinozal.guru')
  })

  it('keeps the filtered address editable and only submits valid base URLs', async () => {
    const { user, requests } = await setup()
    await user.click(screen.getByRole('button', { name: 'Трекеры' }))
    await user.type(screen.getByRole('searchbox'), 'rutor.info')
    await user.click(screen.getByText('RuTor'))
    const host = screen.getByLabelText(/Rutor.host/)
    for (const value of ['', 'example.org', 'https://name:secret@example.org', 'https://example.org/details.php?id=1']) {
      fireEvent.change(host, { target: { value } })
      expect(host).toBeInvalid()
      expect(screen.getByRole('button', { name: 'Сохранить…' })).toBeDisabled()
    }
    fireEvent.change(host, { target: { value: 'https://new.test:8443/' } })
    fireEvent.blur(host)
    expect(host).toBeValid()
    expect(host).toHaveValue('https://new.test:8443')
    const mirror = screen.getByLabelText(/Rutor.alias/)
    fireEvent.change(mirror, { target: { value: 'file:///tmp/example' } })
    expect(mirror).toBeInvalid()
    fireEvent.change(mirror, { target: { value: 'https://mirror.test/prefix' } })
    await user.click(screen.getByRole('button', { name: 'Проверить' }))
    const validation = requests.find((r) => r.path === 'config/validate')
    expect(validation.body.data.Rutor).toEqual({
      host: 'https://new.test:8443',
      alias: 'https://mirror.test/prefix',
      reqMinute: 4,
    })
    await user.clear(mirror)
    await user.click(screen.getByRole('button', { name: /rutor\.info/ }))
    expect(screen.getByRole('button', { name: 'Сохранить…' })).toBeDisabled()
  })

  it('keeps unsaved changes when the language changes and clears stale validation on edit', async () => {
    const { user, port, requests } = await setup()
    await user.click(screen.getByRole('button', { name: 'Проверить' }))
    expect(await screen.findAllByText('Конфигурация корректна')).toHaveLength(2)
    fireEvent.change(port, { target: { value: '9217' } })
    expect(screen.getAllByText('Конфигурация корректна')).toHaveLength(1)
    await user.click(screen.getByRole('button', { name: 'English' }))
    expect(await screen.findByRole('button', { name: /Save/ })).toBeEnabled()
    expect(screen.getByRole('spinbutton')).toHaveValue(9217)
    expect(requests.filter((r) => r.path === 'config')).toHaveLength(1)
  })

  it('keeps invalid JSON when switching groups and cannot validate, format or save the previous value', async () => {
    const { user, requests, router } = await setup()
    await user.click(screen.getByRole('button', { name: 'Журналы' }))
    expect(router.state.location.search).toBe('?group=logging')
    const field = await screen.findByLabelText(/Категории/)
    fireEvent.change(field, { target: { value: '{"db":' } })
    expect(field).toBeInvalid()
    expect(field).toHaveAccessibleDescription(/JSON/)
    for (const name of ['Проверить', 'Сохранить…', 'Текст', 'Форматировать']) {
      expect(screen.getByRole('button', { name })).toBeDisabled()
    }
    await user.click(screen.getByRole('button', { name: 'Сервер' }))
    await user.click(within(screen.getByRole('alert')).getByRole('button', { name: 'logging.categories' }))
    expect(await screen.findByLabelText(/Категории/)).toHaveValue('{"db":')
    expect(screen.getByLabelText(/Категории/)).toHaveFocus()
    fireEvent.change(screen.getByLabelText(/Категории/), { target: { value: '{"db":"Debug"}' } })
    expect(screen.queryByRole('alert')).toBeNull()
    await user.click(screen.getByRole('button', { name: 'Проверить' }))
    const validation = requests.find((r) => r.path === 'config/validate')
    expect(validation.body.data.logging.categories).toEqual({ db: 'Debug' })
  })

  it('reveals a filtered tracker and focuses its invalid field from the error list', async () => {
    const { user } = await setup()
    await user.click(screen.getByRole('button', { name: 'Трекеры' }))
    await user.click(screen.getByText('RuTor'))
    fireEvent.change(screen.getByLabelText(/Запросы/), { target: { value: '0' } })
    await user.type(screen.getByRole('searchbox'), 'other')
    expect(screen.queryByLabelText(/Запросы/)).toBeNull()
    await user.click(screen.getByRole('button', { name: 'Rutor.reqMinute' }))
    const field = await screen.findByLabelText(/Запросы/)
    expect(field.closest('details').open).toBe(true)
    expect(field).toHaveFocus()
    expect(field).toHaveValue(0)
  })

  it('marks a restored empty string as unchanged', async () => {
    const { user } = await setup()
    const field = screen.getByLabelText(/Адрес listenip/)
    await user.type(field, 'any')
    await user.clear(field)
    expect(screen.getByRole('button', { name: 'Сохранить…' })).toBeDisabled()
  })

  it('preserves invalid numbers instead of truncating or silently resetting them', async () => {
    const { port } = await setup()
    for (const value of ['19.5', '0', '65536', '']) {
      fireEvent.change(port, { target: { value } })
      expect(port.value).toBe(value)
      expect(port).toBeInvalid()
      expect(screen.getByRole('button', { name: 'Сохранить…' })).toBeDisabled()
    }
    fireEvent.change(port, { target: { value: '9217' } })
    expect(port).toBeValid()
    expect(screen.getByRole('button', { name: 'Сохранить…' })).toBeEnabled()
    fireEvent.change(port, { target: { value: '9117' } })
    expect(screen.getByRole('button', { name: 'Сохранить…' })).toBeDisabled()
  })

  it('keeps unsaved input when another tab saves before preview', async () => {
    const { user, port, externalSave } = await setup()
    fireEvent.change(port, { target: { value: '9217' } })
    externalSave()
    await user.click(screen.getByRole('button', { name: 'Сохранить…' }))
    expect(await screen.findByRole('alert')).toHaveTextContent('Конфигурация изменилась на сервере')
    expect(screen.queryByRole('dialog')).toBeNull()
    expect(port).toHaveValue(9217)
  })

  it('keeps the preview and draft if the configuration changes after preview', async () => {
    const { user, port, externalSave } = await setup()
    fireEvent.change(port, { target: { value: '9217' } })
    await user.click(screen.getByRole('button', { name: 'Сохранить…' }))
    const dialog = within(await screen.findByRole('dialog'))
    externalSave()
    await user.click(dialog.getByRole('button', { name: 'Сохранить' }))
    expect(await dialog.findByRole('alert')).toHaveTextContent('Конфигурация изменилась на сервере')
    await user.click(dialog.getByRole('button', { name: 'Отмена' }))
    expect(port).toHaveValue(9217)
    expect(screen.getByRole('button', { name: 'Сохранить…' })).toBeEnabled()
  })

  it('only changes the display format and saves init.conf as JSON', async () => {
    const { user, port, requests } = await setup()
    await user.selectOptions(screen.getByLabelText(/Формат просмотра/), 'yaml')
    expect(screen.getByRole('button', { name: 'Сохранить…' })).toBeDisabled()
    fireEvent.change(port, { target: { value: '9217' } })
    await user.click(screen.getByRole('button', { name: 'Сохранить…' }))
    await user.click(within(await screen.findByRole('dialog')).getByRole('button', { name: 'Сохранить' }))
    await waitFor(() => expect(screen.queryByRole('dialog')).toBeNull())
    const save = requests.find((r) => r.path === 'config' && r.method === 'POST')
    expect(save.body).toMatchObject({ format: 'json', data: { listenport: 9217 } })
    expect(screen.getByRole('spinbutton')).toHaveValue(9217)
  })

  it('warns about a missing token before saving and never offers a broken entry URL', async () => {
    const { user } = await setup()
    await user.click(screen.getByRole('button', { name: 'Админ-панель' }))
    await user.clear(screen.getByLabelText(/Токен входа admin.token/))
    await user.click(screen.getByRole('button', { name: 'Сохранить…' }))
    const dialog = await screen.findByRole('dialog')
    expect(dialog).toHaveTextContent('Без admin.token панель недоступна')
    expect(dialog).not.toHaveTextContent('demoToken1234')
    await user.click(within(dialog).getByRole('button', { name: 'Сохранить' }))
    expect(await screen.findByText('Доступ к админ-панели изменён')).toBeInTheDocument()
    expect(screen.getByRole('dialog')).toHaveTextContent('Без admin.token панель недоступна')
    expect(screen.queryByRole('link')).toBeNull()
    expect(screen.queryByRole('button', { name: 'Скопировать адрес' })).toBeNull()
  })

  it('keeps access instructions visible after changing devkey instead of triggering an immediate 401', async () => {
    const { user, requests } = await setup()
    fireEvent.change(screen.getByLabelText(/Ключ devkey/), { target: { value: 'changed' } })
    await user.click(screen.getByRole('button', { name: 'Сохранить…' }))
    const dialog = await screen.findByRole('dialog')
    expect(dialog).not.toHaveTextContent('changed')
    await user.click(within(dialog).getByRole('button', { name: 'Сохранить' }))
    expect(await screen.findByText(/Для следующего входа/)).toBeInTheDocument()
    expect(requests.filter((r) => r.path === 'config' && r.method === 'GET')).toHaveLength(1)
  })
})
