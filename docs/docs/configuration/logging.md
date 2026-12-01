# Логирование

CrabIndex пишет логи в два места:

- **консоль** (stdout/stderr) - её собирает `journalctl` при запуске через systemd или `docker logs` в контейнере. Сообщения уровня Warning и выше идут в stderr, остальные - в stdout;
- **файлы** в `Data/log/` - подробные журналы FileDB, парсеров и модуля Tracks.

## Файлы в Data/log

| Файл | Что пишется | Управляется |
| --- | --- | --- |
| `fdb.ГГГГ-ММ-ДД.log` | Каждое добавление и изменение раздачи в FileDB (JSON-строка «было / стало») | `logFdb`, `logFdbRetentionDays`, `logFdbMaxSizeMb`, `logFdbMaxFiles` |
| `{трекер}.log` | Ход работы парсера: страницы, категории, ошибки, итоги | `logParsers` и `log` в блоке трекера |
| `tracks.log` | Анализ дорожек через TorrServer | `trackslog` |
| `app.log` | Те же строки, что уходят в консоль (запуск, конфиг, cron, FileDB, статистика, WAF, админ-панель), после фильтра уровней блока `logging`; формат `ГГГГ-ММ-ДД ЧЧ:ММ:СС [УРОВЕНЬ] категория: сообщение` | `logging.files`, `logging.fileMaxMb` |
| `sync.log` | Категории `sync` и `sync_spidr`: циклы синхронизации, дозапросы бакетов, удаления, сверка | `logging.files`, `logging.syncFileMaxMb` |

```yaml
logFdb: false             # журнал изменений базы; по умолчанию выключен
logFdbRetentionDays: 7    # удалять файлы старше N дней; 0 - не удалять
logFdbMaxSizeMb: 1024     # общий лимит размера fdb-журналов, МБ; 0 - без лимита
logFdbMaxFiles: 0         # лимит числа fdb-журналов; 0 - без лимита
logParsers: true          # журналы парсеров Data/log/{трекер}.log
trackslog: true           # Data/log/tracks.log
```

### Журнал изменений базы (logFdb)

`Data/log/fdb.*.log` - строка JSON «было / стало» на каждое добавление и изменение раздачи. Он нужен для разбора проблем («почему у раздачи поменялся magnet»), для работы поиска и синхронизации не нужен. При активном парсинге пишет на диск гигабайты (на одном сервере журналы заняли 11 ГБ), поэтому с версии 1.0.5 он **по умолчанию выключен**, а общий размер ограничен 1024 МБ. В установках до 1.0.5 в `init.yaml` обычно явно стоит `logFdb: true` - выключите его, если журнал не нужен.

Управлять удобнее в админ-панели: **Логи → Журнал изменений базы**. Там переключатель, текущий размер журналов на диске, срок хранения и лимит размера, кнопка «Удалить журналы». Изменения сохраняются в конфиг, как в разделе **Настройки**. Срок и размер проверяются раз в минуту: самые старые файлы удаляются автоматически.

Журнал парсера пишется, только если включены и `logParsers`, и `log` в блоке конкретного трекера:

```yaml
Rutor:
  log: false              # не писать Data/log/rutor.log
```

:::tip[Совет]
На маленьких дисках выключите журнал FileDB (`logFdb: false`) или ограничьте его (`logFdbMaxSizeMb: 500`, `logFdbMaxFiles: 5`): при первой синхронизации он растёт очень быстро. Размер каждого журнала парсера и файла `tracks.log` задаёт `logging.fileMaxMb` (по умолчанию 20 МБ). По достижении порога следующая запись запускает ротацию. CrabIndex оставляет одну предыдущую копию, например `rutracker.1.log` или `tracks.1.log`. Значение `0` отключает ротацию.
:::

## Консоль: блок logging

```yaml
logging:
  defaultLevel: Information
  consoleTimestamp: false
  tracksConsoleDetail: false
  cronSkipFastMs: 100
  categories:
    parsers: None
    fdb: Warning
    sync_spidr: Warning
```

| Параметр | По умолчанию | Описание |
| --- | --- | --- |
| `defaultLevel` | `Information` | Минимальный уровень для категорий без явной настройки: `Trace`, `Debug`, `Information`, `Warning`, `Error`, `Critical`, `None` |
| `consoleTimestamp` | `false` | Добавлять время `[ЧЧ:ММ:СС]` в строку (journald и Docker добавляют своё) |
| `tracksConsoleDetail` | `false` | Печатать в консоль все шаги модуля Tracks |
| `cronSkipFastMs` | `100` | Успешные запросы `/cron/*` быстрее N мс логируются на уровне Debug (то есть скрыты при `Information`). `0` - логировать все |
| `categories` | `parsers: None` | Уровень для отдельных категорий. `None` полностью отключает категорию |
| `files` | `true` | Писать строки консоли ещё и в `Data/log/app.log` (`sync.log` для категорий синхронизации). Те же уровни, что для консоли |
| `fileMaxMb` | `20` | Предел для `app.log` и каждого журнала парсера. Хранится одна предыдущая копия. `0` - без ротации |
| `syncFileMaxMb` | `50` | То же для `sync.log`: он подробнее (каждая страница и каждый докачанный бакет), поэтому лимит больше |

Каждая строка консоли начинается с имени категории: `sync: …`, `fdb: …`, `cron: [12:00:01] rutor/parse 1.5s 200`.

### Категории

| Категория | Что пишет |
| --- | --- |
| `host` | Запуск и остановка сервера, Cloudflare/FlareSolverr, сетевые ошибки |
| `config` | Загрузка и перезагрузка конфигурации (секреты замаскированы) |
| `cron` | Запросы `/cron/*`: путь, длительность, код ответа (`FAIL` для ошибок) |
| `fdb` | FileDB: сохранение `masterDb`, вытеснение кеша, обслуживание |
| `fastdb` | Перестройка поискового индекса |
| `sync` | Загрузка раздач с `syncapi` |
| `sync_spidr` | Обновление сидов/пиров с `syncapi` (можно писать как `syncSpidr`) |
| `stats` | Сбор статистики |
| `trackers` | Фоновые задачи трекеров, сборка `trackers.txt` |
| `parsers` | Подробности парсеров в консоли. По умолчанию `None`: подробности идут только в `Data/log/{трекер}.log` |
| `tracks`, `tracks index`, `tracks stats`, `tracks export` | Модуль Tracks |
| `security` | Самопроверка таблицы доступа при старте |

## Примеры

### Тихий режим

```yaml
logFdb: false
logging:
  defaultLevel: Warning
  categories:
    cron: Information
    sync_spidr: None
```

### Отладка парсера

```yaml
logParsers: true
logging:
  cronSkipFastMs: 0
  categories:
    parsers: Debug
    cron: Debug
```

```bash
tail -f Data/log/rutracker.log
```

Изменения блока `logging` применяются вместе с горячей перезагрузкой конфигурации, перезапуск не нужен.

## Где смотреть логи

```bash
journalctl -u crabindex -f              # systemd
docker logs -f crabindex                # Docker
tail -f /opt/crabindex/Data/log/kinozal.log
```
