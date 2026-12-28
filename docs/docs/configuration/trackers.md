# Трекеры

Каждый из 25 трекеров настраивается своим блоком в `init.yaml`. Блок необязателен: если его нет, используются значения по умолчанию. Имена блоков не чувствительны к регистру.

## Как изменить адрес в панели

В разделе **Трекеры** нажмите **Адрес** в строке нужного трекера. То же поле доступно через **Настройки → Трекеры → Адрес трекера**. Трекер можно найти по имени или домену.

1. Введите адрес с `http://` или `https://` и при необходимости порт. Укажите только адрес сайта, без пути к странице, параметров и данных входа. Кнопка с пометкой **по умолчанию** возвращает исходный адрес.
2. Проверьте зеркало и адрес ленты, если задавали их вручную. У [Kinozal](../trackers/kinozal.md#выбор-сайта) вход, RSS и запросы хешей используют один сайт.
3. Нажмите **Сохранить…**, сверьте адрес в предпросмотре и подтвердите изменение. Следующий запуск парсера прочитает новые настройки. Уже сохранённые ссылки в базе при этом не переписываются.

Если настроены логин, пароль или cookie, после сохранения парсер может отправить их на новый сайт. Выбирайте только адреса, которым доверяете.

## Структура блока

```yaml
Kinozal:
  host: https://kinozal.guru      # канонический адрес трекера
  useproxy: false                 # ходить через пул proxy
  reqMinute: 3                    # лимит запросов в минуту
  log: true                       # писать Data/log/kinozal.log
  cookie: ""                      # готовая сессионная cookie
  login:
    u: ""                         # логин
    p: ""                         # пароль
```

| Параметр | Тип | По умолчанию | Описание |
| --- | --- | --- | --- |
| `host` | string | свой у каждого трекера | Базовый адрес. Из него строятся URL раздач, которые хранятся в FileDB |
| `alias` | string | пусто | Поле «Зеркало для запросов» доступно у парсеров с поддержкой `alias`. Допускается префикс пути. Какой адрес сохраняется в FileDB, зависит от парсера. Kinozal использует только `host` |
| `useproxy` | bool | `false` | Направлять запросы через пул [`proxy`](proxy.md). Правила `globalproxy` действуют независимо от этого флага |
| `reqMinute` | int | `8`, для Kinozal `3`, для Megapeer `5` | Определяет интервал между запросами парсера |
| `log` | bool | `true` | Журнал парсера `Data/log/{трекер}.log` (работает при `logParsers: true`) |
| `cookie` | string | пусто | Сессионная cookie, скопированная из браузера. Если задана, логин обычно не нужен |
| `login.u`, `login.p` | string | пусто | Логин и пароль для трекеров, которые умеют авторизоваться сами |
| `topicFetchAttempts` | int | `5` | RuTracker использует этот лимит для HTML-режима `parse` и для `ParseLatest`. Архив запрашивает каждую тему один раз за проход страницы |
| `feedUrl` | string | автоматически для rutracker.org, kinozal.guru и kinozal.jumpingcrab.com | Каталог Atom-лент [RuTracker](../trackers/rutracker.md) или полный URL публичной RSS-ленты на том же сайте [Kinozal](../trackers/kinozal.md). Пустая строка включает HTML |

### reqMinute и пауза между запросами

CrabIndex делит 60 000 мс на число запросов в минуту и округляет интервал вверх до целой миллисекунды. Для отдельных значений действуют фиксированные интервалы.

| `reqMinute` | Пауза |
| --- | --- |
| `-1` | 10 мс (без ограничения) |
| `0` или меньше `-1` | 60 секунд |
| от 1 до 59 | `3` → 20 с, `5` → 12 с, `7` → 8572 мс, `8` → 7,5 с, `30` → 2 с |
| `60` и больше | 1 секунда |

:::note[Примечание]
Ключ `parseDelay`, который встречается в `Data/example.yaml`, при загрузке игнорируется: пауза всегда вычисляется из `reqMinute`. Config API показывает `parseDelay` только для информации.
:::

Уменьшайте `reqMinute`, если трекер отвечает `429` или временно блокирует адрес.

## Блоки и адреса по умолчанию

| Блок | Трекер | `host` по умолчанию |
| --- | --- | --- |
| `Rutracker` | [Rutracker](../trackers/rutracker.md) | `https://rutracker.org` |
| `Kinozal` | [Kinozal](../trackers/kinozal.md) | `https://kinozal.guru` |
| `Rutor` | [Rutor](../trackers/rutor.md) | `http://rutor.info` |
| `NNMClub` | [NNM-Club](../trackers/nnmclub.md) | `https://nnmclub.to` |
| `Megapeer` | [Megapeer](../trackers/megapeer.md) | `http://megapeer.vip` |
| `Toloka` | [Toloka](../trackers/toloka.md) | `https://toloka.to` |
| `TorrentBy` | [Torrent.by](../trackers/torrentby.md) | `https://torrent.by` |
| `Anibelka` | [Anibelka](../trackers/anibelka.md) | `https://anibelka.com` |
| `Korsars` | [Korsars](../trackers/korsars.md) | `https://korsars.pro` |
| `Ultradox` | [Ultradox](../trackers/ultradox.md) | `https://ultradox.vip` |
| `Mazepa` | [Mazepa](../trackers/mazepa.md) | `https://mazepa.to` |
| `Lostfilm` | [LostFilm](../trackers/lostfilm.md) | `https://www.lostfilm.tv` |
| `Selezen` | [Selezen](../trackers/selezen.md) | `https://use.selezen.club` |
| `Baibako` | [BaibaKo](../trackers/baibako.md) | `http://baibako.tv` |
| `Animelayer` | [AnimeLayer](../trackers/animelayer.md) | `https://animelayer.ru` |
| `Anidub` | [AniDub](../trackers/anidub.md) | `https://tr.anidub.com` |
| `Aniliberty` | [AniLiberty](../trackers/aniliberty.md) | `https://aniliberty.top` |
| `Rudub` | [RuDub](../trackers/rudub.md) | `https://r4.rudub.world` |
| `Anistar` | [AniStar](../trackers/anistar.md) | `https://anistar.org` |
| `Anifilm` | [AniFilm](../trackers/anifilm.md) | `https://anifilm.pro` |
| `Leproduction` | [LE-Production](../trackers/leproduction.md) | `https://www.le-production.online` |
| `Viruseproject` | [ViruseProject](../trackers/viruseproject.md) | `https://viruseproject.tv` |
| `Bitru` | [BitRu](../trackers/bitru.md) | `https://bitru.org` |
| `Knaben` | [Knaben](../trackers/knaben.md) | `https://api.knaben.org` |
| `SubsPlease` | [SubsPlease](../trackers/subsplease.md) | `https://subsplease.org` |

Обновление сохраняет явно заданную частоту запросов каждого трекера.

## Авторизация

Трекеры делятся на анонимные и требующие учётную запись. Для вторых есть два способа:

- **`cookie`** - войдите на трекер в браузере и скопируйте значение заголовка `Cookie` (например, `uid=…; pass=…`). Самый надёжный способ: повторный вход не нужен, пока cookie не истекла.
- **`login.u` / `login.p`** - CrabIndex сам выполнит вход и получит cookie. Поддерживается не всеми трекерами.

Какой способ поддерживает конкретный трекер и нужна ли ему авторизация вообще - смотрите на его странице в разделе [Трекеры](../trackers/overview.mdx). Некоторые трекеры (например, Anibelka) должны использоваться только анонимно: не задавайте для них `cookie` и `login`, иначе персональные passkey попадут в magnet-ссылки.

```yaml
# cookie
Kinozal:
  cookie: "uid=12345678; pass=XXXXXXXX"

# или логин и пароль
Toloka:
  login:
    u: "mylogin"
    p: "mypassword"
```

:::warning[Внимание]
Не храните настоящие логины, пароли и cookie в публичных репозиториях. Файл `init.yaml` должен быть доступен на чтение только пользователю сервиса (`chmod 600`).
:::

## Отключение трекеров

```yaml
disable_trackers:
  - megapeer
  - knaben
```

Для отключённых трекеров:

- раздачи не попадают в результаты поиска;
- трекер не отдаётся другим инстансам через `/sync/fdb/torrents`;
- трекер исчезает из `/api/v1.0/trackers` и списков Torznab;
- новые запуски парсера и `ResumeParseAll` возвращают `disabled`.

При загрузке конфигурации CrabIndex останавливает фоновый обход отключённого трекера и очищает его счётчики ошибок. После включения можно продолжить сохранённую очередь. Чтобы исключить трекер из входящей синхронизации, уберите его из `synctrackers`.

## Трекеры за Cloudflare

Если трекер отвечает страницей проверки Cloudflare («Just a moment…» или заголовок `cf-mitigated`), CrabIndex автоматически переключает этот хост на FlareSolverr и cffetch. Настройка - [FlareSolverr и cffetch](flaresolverr.md).

## Пример: Rutracker

```yaml
Rutracker:
  host: https://rutracker.org
  alias: ""               # Worker/onion, если FlareSolverr не используется
  reqMinute: 30
  topicFetchAttempts: 5
  log: true
```

Подробности по каждому трекеру - в разделе [Трекеры](../trackers/overview.mdx).
