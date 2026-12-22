# Tracks

Модуль [Tracks](../concepts/tracks.md) анализирует дорожки раздач через CrabServer или TorrServer с помощью `ffprobe`.

## Включение

Для анализа нужен `ffprobe` в среде, где работает **CrabServer или TorrServer**. Если сервер запущен в Docker, проверьте наличие программы внутри его контейнера. Установка `ffmpeg` только на хосте или в контейнере CrabIndex не поможет.

```yaml
tracks: true
trackslog: true
trackscategory: crabindex-home
tsuri:
  - http://127.0.0.1:8090
```

| Параметр | По умолчанию | Описание |
| --- | --- | --- |
| `tracks` | `false` | Включить анализ |
| `trackslog` | `true` | Писать журнал в `Data/log/tracks.log` |
| `trackscategory` | `crabindex` | Категория для временных торрентов. По ней же удаляются «осиротевшие» торренты |
| `tsuri` | `["http://127.0.0.1:8090"]` | Адреса CrabServer и TorrServer. При авторизации укажите учётные данные в URL, например `https://user:pass@host/ts` |

:::warning[Внимание]
`trackscategory` должна быть уникальной для каждого инстанса, который использует общий сервер. Иначе инстансы будут удалять торренты друг друга при очистке «сирот».
:::

## CrabServer

Укажите адрес CrabServer в `tsuri`. Tracks определяет сервер автоматически. При включённой авторизации достаточно [роли `user`](https://github.com/Sheinices/CrabServer/blob/v0.3.9/docs/access.md#L146-L147). Роль `viewer` не позволяет добавлять и удалять торренты.

В [Compose из CrabServer 0.3.9](https://github.com/Sheinices/CrabServer/blob/v0.3.9/compose.yaml#L1-L8) сборка с FFmpeg по умолчанию выключена. Добавьте `CRAB_FFMPEG=1` в `.env` рядом с `compose.yaml` **CrabServer** и выполните в этом каталоге `docker compose up -d --build crabserver`. Проверьте, что `GET /ffp/status` возвращает `{"available":true}`.

CrabServer начинает чтение при первом запросе `/ffp/{hash}/{id}`. Tracks отправляет его, как только появился список файлов. Если прокси заменяет заголовок `Server`, пропускайте также `GET /echo` с исходным ответом CrabServer. Иначе Tracks будет ждать сидов по правилам TorrServer.

## Очередь и таймауты

| Параметр | По умолчанию | Описание |
| --- | --- | --- |
| `tracksdelay` | `20000` | Пауза между раздачами, мс (±10%) |
| `tracksconcurrency` | `2` | Сколько анализов выполняется одновременно на все серверы |
| `tracksatempt` | `20` | После стольких неудач раздача исключается из анализа |
| `tracksffptimeout` | `60` | Таймаут `/ffp`, если у раздачи есть сиды, секунды |
| `tracksffptimeoutnosid` | `30` | Таймаут `/ffp`, если сидов нет, секунды |
| `tracksreadtimeout` | `30` | Ожидание списка файлов, секунды |
| `trackspeerwaittimeout` | `30` | Ожидание сидов или первых байтов перед `/ffp` в TorrServer, секунды |
| `tracksffpretry` | `2` | Сколько дополнительных файлов раздачи пробовать за одну попытку |
| `tracksminbufferkb` | `512` | Целевой размер буфера перед вызовом `/ffp` в TorrServer, КБ |
| `tracksorphansweepmin` | `15` | Интервал очистки «осиротевших» торрентов в `trackscategory`, минуты |

## Режим и расписание

```yaml
tracksmod: 0
tracksinterval:
  task1: 60
  task0: 180
```

| Параметр | По умолчанию | Описание |
| --- | --- | --- |
| `tracksmod` | `0` | `0` - анализировать раздачи любого возраста; `1` - не выполнять задачи для раздач старше месяца (typetask 3 и 4) |
| `tracksinterval.task1` | `60` | Пауза между проходами по раздачам за последние сутки, минуты |
| `tracksinterval.task0` | `180` | Базовая пауза для остальных задач, минуты (к ней добавляется номер задачи) |

## Несколько серверов

```yaml
tsuri:
  - http://ts-1:8090
  - http://ts-2:8090
  - http://ts-3:8090
tracksconcurrency: 6
```

Для каждой раздачи выбирается доступный сервер с учётом текущей загрузки. В одном списке можно сочетать CrabServer и TorrServer. Общее число одновременных анализов ограничивает `tracksconcurrency`. Перед добавлением раздачи Tracks проверяет `/ffp/status` и хранит результат отдельно для каждого сервера одну минуту. Если сервер явно сообщает об отсутствии `ffprobe`, остальные продолжают работу. При следующем обращении после паузы Tracks повторяет проверку.

## Сервер видит раздачи, но папка Data/tracks пуста

Проверьте адрес из `tsuri` с той же машины или из того же контейнера, где работает CrabIndex. Если используется прокси, сохраните префикс пути. Для сервера с авторизацией используйте те же учётные данные, что и в CrabIndex.

```bash
curl -i http://127.0.0.1:8090/echo
curl -i http://127.0.0.1:8090/ffp/status
```

- `{"available":false}` означает, что сервер не смог запустить `ffprobe`. В [Ubuntu](https://packages.ubuntu.com/resolute/amd64/ffmpeg/filelist) он входит в пакет `ffmpeg`. Для установки без Docker выполните `sudo apt install ffmpeg` на машине с сервером, проверьте `ffprobe -version` от имени пользователя службы и перезапустите её. Для Docker используйте образ с `ffprobe`. Снова проверьте статус.
- `{"available":true}` подтверждает наличие программы. Для сохранения файла нужен успешный ответ `GET /ffp/{hash}/{id}` со списком потоков `streams`. Если запрос возвращает HTTP 404, проверьте версию сервера и передачу маршрута `/ffp/` через прокси.
- HTTP 404 **только на** `/ffp/status` возможен в старых сборках. Tracks всё равно попробует запросить дорожки. В [TorrServer MatriX.152](https://github.com/YouROK/TorrServer/blob/MatriX.152/server/web/api/ffprobe.go#L47-L66) ответ `404` с ошибкой `ffprobe binary not found` на запрос конкретного файла означает отсутствие программы.

Если в журнале есть `API успешно вернул`, но запись не удалась, проверьте свободное место и права пользователя CrabIndex на каталог `Data/tracks`. В Docker проверьте также, куда смонтирован `/app/Data`. Файлы лежат во вложенных каталогах. Их можно найти командой `find Data/tracks -type f -name '*.json' | head` из каталога CrabIndex.

## Логи консоли

Подробные шаги модуля в консоли включает `logging.tracksConsoleDetail: true`; уровень категории задаётся в `logging.categories.tracks`. См. [Логирование](logging.md).

## Мониторинг

```bash
curl "http://localhost:9117/stats/tracks"
curl "http://localhost:9117/dev/TracksStats"      # локальная сеть или devkey
tail -f Data/log/tracks.log
```

## Отключение

```yaml
tracks: false
```

Уже собранные данные остаются в `Data/tracks/` и продолжают использоваться в ответах поиска.
