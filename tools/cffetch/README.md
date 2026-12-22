# CrabIndex cffetch

Локальный HTTP-сервис для клиента `crab-cloudflare`. Его версия совпадает с версией CrabIndex.
Релиз включает этот каталог и образ `ghcr.io/sheinices/crabindex-cffetch` для Linux amd64 и arm64.

## Сборка и проверка

Из корня репозитория или распакованного релиза выполните

```bash
docker build -t crabindex-cffetch:local tools/cffetch
docker run -d --name cffetch --network host --memory 256m crabindex-cffetch:local
curl -fsS http://127.0.0.1:8192/health
```

При сборке устанавливаются пакеты для Python 3.13 по хешам из `requirements.txt`.
Тесты используют только локальные HTTP-страницы. Повторный запуск без доступа к сети

```bash
docker run --rm --network none crabindex-cffetch:local python -m unittest -v
```

На Linux с `--network host` сервис слушает `127.0.0.1:8192`. Для связи между контейнерами
используйте `docker-compose.example.yml`. Доступ к сервису даёт возможность отправлять
запросы от имени контейнера. Открывайте его только для доверенных клиентов.

## Интерфейс

- `GET /health` сообщает готовность, версию, профиль и наличие прокси без его адреса.
- `POST /fetch` принимает JSON с полем `url` для HTTP GET. Дополнительные поля
  `cookies`, `userAgent`, `headers`, `timeout` в секундах, `proxy` и `impersonate`
  соответствуют клиенту CrabIndex. Ответ содержит `status`, `body` и `cfMitigated`.
  При HTTP-ошибке с заголовком `Retry-After` его значение передаётся в `retryAfter`.
  При ошибке сервиса `status` равен нулю, причина указана в `error`.
- Максимальный размер запроса 256 КиБ, распакованной страницы 8 МиБ.
  Одновременно выполняются до четырёх запросов.

Переменные `CFFETCH_BIND` и `CFFETCH_PORT` задают адрес и порт.
`CFFETCH_PROXY` и `CFFETCH_IMPERSONATE` задают значения по умолчанию для запросов.
Версию обновляет `scripts/bump-version.sh` вместе с рабочим пространством Rust.
