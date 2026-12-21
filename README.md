| ![Логотип CrabIndex](web/public/img/icon-192.png) |
| :---: |
| **CrabIndex** |
| Сервер на Rust для поиска по 25 торрент-трекерам. Выбирайте раздачи в браузере или прямо в карточке фильма в PRISMA и Lampa. |
| [![Скачать CrabIndex][release-badge]][release] &ensp; [![Запустить в Docker][docker-badge]](#docker) &ensp; [![Ask DeepWiki][wiki-badge]][wiki] |

[release]: https://github.com/Sheinices/CrabIndex/releases/latest
[image]: https://github.com/Sheinices/CrabIndex/pkgs/container/crabindex
[wiki]: https://deepwiki.com/Sheinices/CrabIndex
[release-badge]: https://img.shields.io/github/v/release/Sheinices/CrabIndex?label=CrabIndex&logo=github&logoColor=white&labelColor=252B36&color=C84308
[docker-badge]: https://img.shields.io/badge/Docker-amd64%20%2F%20arm64-18745A?logo=docker&logoColor=white&labelColor=252B36
[wiki-badge]: https://img.shields.io/badge/Ask-DeepWiki-2563EB?labelColor=252B36

CrabIndex обновляет локальную базу в фоне, поэтому при поиске не приходится
ждать ответа каждого трекера. Для подключения **PRISMA** и **Lampa** выберите
Jackett, для **Sonarr**, **Radarr** и **Prowlarr** — Torznab.

[Скачать](#скачать) · [Установка](#установка) · [Первый поиск](#первый-поиск) ·
[Клиенты](#подключение-клиентов) · [Панель](#админ-панель) · [Обновление](#обновление) ·
[Решение проблем](#решение-проблем) · [Руководства](#руководства)

## Скачать

| Платформа | Загрузка | Как запустить |
| --- | --- | --- |
| Linux | [x86-64](https://github.com/Sheinices/CrabIndex/releases/latest/download/crabindex-linux-x86_64.tar.gz) · [ARM64](https://github.com/Sheinices/CrabIndex/releases/latest/download/crabindex-linux-arm64.tar.gz) | [Установщик](#linux-с-systemd) · [Вручную](docs/docs/deployment/linux.md) |
| Docker | [Образ для amd64 и arm64][image] | [Один контейнер](#docker) · [Docker Compose](docs/docs/deployment/docker.md) |
| Windows | [ZIP для x64](https://github.com/Sheinices/CrabIndex/releases/latest/download/crabindex-windows-x86_64.zip) | [PowerShell](#windows-и-macos) |
| macOS | [Apple Silicon](https://github.com/Sheinices/CrabIndex/releases/latest/download/crabindex-macos-arm64.tar.gz) · [Intel](https://github.com/Sheinices/CrabIndex/releases/latest/download/crabindex-macos-x86_64.tar.gz) | [Терминал](#windows-и-macos) |

[Все выпуски](https://github.com/Sheinices/CrabIndex/releases) ·
[Контрольные суммы SHA-256](https://github.com/Sheinices/CrabIndex/releases/latest/download/SHA256SUMS) ·
[Выбор сервера и диска](docs/docs/deployment/where-to-run.md)

## Установка

**Для дома** подойдёт [синхронизация](docs/docs/concepts/sync.md). Она включена
по умолчанию. CrabIndex скачает базу с `sync.crab.rip` и будет загружать
изменения. Для полной базы оставьте на SSD хотя бы 10 ГБ.

**Для самостоятельного парсинга** выберите [трекеры](docs/docs/trackers/overview.mdx)
и настройте [расписание](docs/docs/deployment/cron.md). Для некоторых трекеров
нужен аккаунт. Если используете [FlareSolverr](docs/docs/configuration/flaresolverr.md),
рекомендуем от двух ядер и 4 ГБ памяти.

### Linux с systemd

Выполните команду на сервере. Заранее скачивать архив не нужно.

```bash
curl -fsSL https://raw.githubusercontent.com/Sheinices/CrabIndex/main/scripts/install.sh | sudo bash
```

1. Выберите язык и путь к админ-панели. По умолчанию это `/admin`.
2. Выберите **Синхронизация** (`--db sync`) или **Собственный парсинг** (`--db parse`).
   Во втором режиме установщик добавит задания cron для трекеров и предложит
   запустить FlareSolverr и cffetch в Docker.
3. Сохраните порт, ссылку на панель с токеном и пароль `devkey`.
   Установщик запустит службу `crabindex` из каталога `/opt/crabindex`.

[Параметры установщика](docs/docs/installation.md) · [Скрипт установки](scripts/install.sh) ·
[Управление службой](docs/docs/deployment/linux.md#управление)

### Docker

Для поиска на этом компьютере запустите один контейнер. Настройки и база
останутся в отдельных томах при замене контейнера.

```bash
docker run -d --name crabindex --restart unless-stopped \
  -p 127.0.0.1:9117:9117 \
  -v crabindex-config:/app/config \
  -v crabindex-data:/app/Data \
  ghcr.io/sheinices/crabindex:latest
```

Для доступа с телевизора добавьте перед именем образа ещё один параметр
`-p 192.168.1.25:9117:9117`. Замените `192.168.1.25` адресом компьютера в домашней сети.

Для самостоятельного парсинга есть [пример Docker Compose](docker-compose.example.yml)
с FlareSolverr, WARP и cffetch. Задания cron запускайте
[на хосте](docs/docs/deployment/docker.md#cron-для-контейнера).

### Windows и macOS

Распакуйте архив в отдельную папку. Откройте терминал там, где лежат
программа, `Data/` и `wwwroot/`. Команды ниже создадут `init.yaml` из шаблона,
только если у вас ещё нет файла настроек, и запустят сервер.

**Windows · PowerShell**

```powershell
if (-not (Test-Path init.yaml) -and
    -not (Test-Path init.conf)) {
    Copy-Item Data\example.yaml init.yaml
}

.\crabindex.exe
```

**macOS · Терминал**

```bash
if [ ! -e init.yaml ] && [ ! -e init.conf ]; then
  cp Data/example.yaml init.yaml
fi

./crabindex
```

Оставьте окно открытым. Для остановки нажмите **Ctrl+C**, чтобы сервер сохранил
изменения на диск. [Автозапуск в Windows и macOS](docs/docs/deployment/windows.md)

## Первый поиск

1. На компьютере с CrabIndex откройте [127.0.0.1:9117/health](http://127.0.0.1:9117/health).
   Ответ `{"status":"OK"}` означает, что сервер запущен. Если вы выбрали
   другой порт, подставьте его вместо `9117`.
2. Откройте **Обзор** в [админ-панели](#админ-панель) и дождитесь первых раздач.
   - **Синхронизация** начнётся примерно через 20 секунд после запуска.
     Искать можно уже во время загрузки. Полная база может загружаться несколько часов.
   - **Собственный парсинг** начнётся по расписанию. Чтобы запустить его сразу,
     откройте **Трекеры** и выберите **Парсинг** у нужного трекера.
3. На [странице поиска](http://127.0.0.1:9117/) введите название фильма
   или сериала, например `Матрица`, и нажмите **Найти**.
4. В разделе **Фильтры** выберите качество и озвучку. Сравните размер и число
   сидов. Нажмите **Magnet** у подходящей раздачи, чтобы скопировать ссылку.

Откройте ссылку в [CrabServer](https://github.com/Sheinices/CrabServer)
для просмотра в браузере или в [CrabPlay](https://github.com/Sheinices/CrabPlay)
на Android и Android TV.

## Подключение клиентов

Вместо `192.168.1.25` подставьте адрес сервера в домашней сети. На телефоне
и телевизоре `127.0.0.1` указывает на само устройство. В поле **API Key**
вставьте `apikey` из настроек CrabIndex. Если ключ не задан, оставьте поле пустым.

**[PRISMA](docs/docs/clients/overview.md#prisma) и [Lampa](docs/docs/clients/overview.md#lampa).**
В PRISMA выберите источник **Jackett - CrabIndex**, в Lampa — парсер **Jackett**.
Укажите `http://192.168.1.25:9117`. Откройте карточку фильма и запустите поиск
торрентов. Приложение само передаст название и год.

**[Sonarr и Radarr](docs/docs/clients/overview.md#sonarr-и-radarr).**
Добавьте индексатор **Torznab** и укажите адрес
`http://192.168.1.25:9117/torznab/api`.

**[Prowlarr](docs/docs/clients/overview.md#prowlarr).**
Выберите **Generic Torznab** и укажите адрес
`http://192.168.1.25:9117/api/v1/indexer/1/newznab`.

[AIOStreams](docs/docs/clients/overview.md#aiostreams) ·
[Фильтры поиска](docs/docs/configuration/search.md) ·
[Поиск по IMDb и Кинопоиску](docs/docs/configuration/alloha.md)

### Поиск через API

Этот запрос повторяет поиск из карточки фильма через [Jackett API](docs/docs/api-reference/jackett.md).
Если поиск защищён ключом, заранее задайте переменную окружения `CRABINDEX_API_KEY`.

```bash
curl -fsSG http://127.0.0.1:9117/api/v2.0/indexers/all/results \
  -H "X-Api-Key: $CRABINDEX_API_KEY" \
  --data-urlencode "title=Матрица" \
  --data-urlencode "title_original=The Matrix" \
  --data-urlencode "year=1999"
```

Раздачи вернутся в массиве `Results`. Если он пуст, попробуйте найти фильм
по названию [в браузере](http://127.0.0.1:9117/).

[JSON API](docs/docs/api-reference/native.md) · [Torznab](docs/docs/api-reference/torznab.md) ·
[Prowlarr](docs/docs/api-reference/prowlarr.md) ·
[Swagger на сервере](http://127.0.0.1:9117/swagger) ·
[Спецификация OpenAPI](web/public/openapi.yaml)

## Админ-панель

Откройте **полную ссылку с токеном** из установщика или консоли первого
запуска и введите `devkey`. Сохраните ссылку и пароль в надёжном месте.
Для повторного просмотра выполните команду на сервере.

| Установка | Как узнать адрес и пароль |
| --- | --- |
| Linux с systemd | `cd /opt/crabindex && sudo -u crabindex ./crabindex admin` |
| Docker | `docker exec crabindex ./crabindex admin` |
| Windows (PowerShell) | `.\crabindex.exe admin` |
| macOS и Linux из архива | `./crabindex admin` |

Если Docker вывел `<host>`, подставьте адрес компьютера, сохранив путь и токен.

- **Обзор** показывает, как наполняется база и какие ошибки требуют внимания.
- **Трекеры** и **Задачи** позволяют проверить вход на трекер, запустить
  парсер и посмотреть, сколько страниц он обработал.
- **Настройки** позволяют проверить изменения перед сохранением. Сервер читает
  `init.yaml` (в Docker `/app/config/init.yaml`), а при его отсутствии — `init.conf`
  в формате JSON.
- **Обслуживание** позволяет [проверить и восстановить FileDB](docs/docs/operations/maintenance.md).
  Начните с режима `report`. Он только проверяет базу и записывает отчёт.
- **WAF** показывает заблокированные запросы и позволяет настроить лимиты,
  списки IP-адресов, доменов и правила для ботов.

> [!IMPORTANT]
> `devkey` даёт доступ к управлению сервером. В поисковых клиентах используйте
> только `apikey`. По умолчанию поиск открыт для всех, кто может подключиться.
> Перед публикацией в интернете задайте `apikey`, настройте
> [HTTPS через обратный прокси](docs/docs/deployment/reverse-proxy.md)
> и ограничьте доступ к панели и служебным маршрутам.

[Вход и настройки панели](docs/docs/admin.md) ·
[Пример конфигурации](Data/example.yaml) · [Права доступа](docs/docs/operations/access-matrix.md)

## Обновление

Сначала сохраните [резервную копию](docs/docs/deployment/linux.md#резервное-копирование)
конфигурации и `Data/`. Текущую версию можно проверить на странице
[/version](http://127.0.0.1:9117/version).

**Linux с systemd.** В панели откройте **Обновление → Проверить сейчас**,
нажмите **Обновить до …** и подтвердите версию. CrabIndex проверит SHA-256
архива и перезапустит службу. При обрыве загрузки сервер повторит запрос сам.
После перезапуска войдите заново с `devkey`. Если службе не хватает прав на
запись, используйте [установщик с параметром `--update`](docs/docs/installation.md#обновление).

**cffetch** обновляется отдельно. После обновления CrabIndex откройте
**Обновление → cffetch**. Панель работает с контейнерами штатного установщика
и требует доступа к Docker. Флаг `--docker-stats` даёт службе права уровня
root на хосте и по умолчанию выключен. Для сохранения доступа повторяйте
флаг при каждом запуске установщика с `--update`.

**Docker Compose.** В каталоге с файлом Compose выполните команды ниже.
Если используете cffetch из примера Compose, добавьте `cffetch` после
`crabindex` в обеих командах.

```bash
docker compose pull crabindex
docker compose up -d crabindex
```

**Один контейнер.** Выполните `docker pull ghcr.io/sheinices/crabindex:latest`
и пересоздайте контейнер с [теми же томами](#docker).

**Windows, macOS и ручная установка.** Остановите сервер. Возьмите из нового
архива программу (`crabindex` или `crabindex.exe`) и папку `wwwroot/`.
Замените только их, сохранив настройки и `Data/`. Снова запустите сервер.

[Обновление из панели](docs/docs/admin.md#обновление-из-панели) ·
[Обновление Docker](docs/docs/deployment/docker.md#обновление) ·
[Ошибки при обновлении](docs/docs/operations/troubleshooting.md#обновление-crabindex)

## Решение проблем

| Что произошло | Что проверить |
| --- | --- |
| Сервер отвечает, но поиск пуст | В **Обзоре** посмотрите число раздач. Если база пустая, проверьте `syncapi` или [расписание cron](docs/docs/deployment/cron.md). Если раздачи есть, сбросьте фильтры. |
| На компьютере поиск работает, на телевизоре нет | Откройте `/health` с телевизора по адресу компьютера. Проверьте порт в брандмауэре и [настройки Docker](#docker). |
| Клиент получает `401` | Сверьте ключ в клиенте с `apikey` в настройках сервера. |
| Синхронизация остановилась после `429` | Дождитесь [окончания паузы](docs/docs/concepts/sync.md#ограничения-сервера). Перезапуск сервера её не снимает. |
| Панель возвращает `404` | [Получите ссылку с токеном](#админ-панель) и откройте её целиком. Одного пути `/admin` недостаточно. |
| Перестал обновляться один трекер | Проверьте **Обзор → Здоровье**, затем **Трекеры** и **Логи**. Сверьте [настройки трекера](docs/docs/configuration/trackers.md). |

[Диагностика](docs/docs/operations/troubleshooting.md) ·
[Здоровье и уведомления](docs/docs/operations/health.md) ·
[Логи](docs/docs/configuration/logging.md)

## Руководства

[Документация на сервере](http://127.0.0.1:9117/docs/) ·
[Руководства на GitHub](https://github.com/Sheinices/CrabIndex/tree/main/docs/docs) ·
[Спросить о коде на DeepWiki][wiki]

- **Поиск** — [веб-интерфейс](docs/docs/concepts/web-ui.md),
  [подбор раздач](docs/docs/concepts/search.md), [аудио- и видеодорожки](docs/docs/concepts/tracks.md).
- **База** — [устройство FileDB](docs/docs/concepts/filedb.md),
  [состояние синхронизации](docs/docs/concepts/sync.md),
  [свой сервер синхронизации](docs/docs/deployment/sync-server.md).
- **Администрирование** — [конфигурация](docs/docs/configuration/overview.md),
  [фоновые задачи](docs/docs/concepts/background-jobs.md), [защита WAF](docs/docs/operations/waf.md),
  [прокси для трекеров](docs/docs/configuration/proxy.md).
- **Разработка** — [архитектура](docs/docs/concepts/architecture.md),
  [HTTP API](docs/docs/api-reference/overview.md), [новый трекер](docs/docs/development/adding-trackers.md),
  [cffetch](tools/cffetch/).

<details>
<summary>Сборка из исходников и тесты</summary>

Нужны Rust stable, Git, Bash и Make. Версии Node.js и npm для сборки
интерфейсов указаны в [`.nvmrc`](.nvmrc) и [`web/package.json`](web/package.json).

```bash
git clone https://github.com/Sheinices/CrabIndex.git
cd CrabIndex
make web
make release
cp -n Data/example.yaml init.yaml
./target/release/crabindex
```

`make web` собирает [сайт](web/), [панель](admin/) и [документацию](docs/)
в `wwwroot/`. Для проверки сервера запустите `make test`, для обоих
интерфейсов — `make test-web`. Команда `make dist` соберёт комплект в `dist/`.

[Сборка и структура проекта](docs/docs/development/building.md) ·
[Публикация релизов](.github/workflows/release.yml)

В новых исходных файлах используйте заголовок `SPDX-License-Identifier: AGPL-3.0-or-later`
по образцу соседних файлов.

</details>

---

CrabIndex распространяется по [лицензии GNU AGPL v3 или более поздней версии](LICENSE).
