# Разработка

Blazar — Rust-приложение с нативным GUI. Терминальное ядро — `alacritty_terminal`, интерфейс — `egui`/`eframe` с рендерером `wgpu`. Один бинарник, без вебвью и фоновых сервисов.

## Сборка

```bash
git clone https://github.com/HomeworkTester/blazar.git
cd blazar
./scripts/cargo.sh build --release
./scripts/run.sh
```

`scripts/cargo.sh` использует локальный тулчейн из `../.toolchains/rust`, если он есть, иначе системный `cargo`.

Установка для пользователя:

```bash
./scripts/install.sh
```

Требования к сборке: Rust stable (edition 2024). `-dev`-пакеты X11/Wayland обычно не нужны — библиотеки подключаются во время выполнения.

## Тесты и проверки

```bash
./scripts/cargo.sh test
./scripts/cargo.sh clippy --all-targets
./scripts/cargo.sh fmt
```

Перед PR:

```bash
cargo fmt --all -- --check
cargo clippy --all-targets --locked -- -D warnings
cargo test --locked
```

CI выполняет эти же проверки на Ubuntu 22.04.

## Структура

| Файл | Назначение |
|---|---|
| `src/main.rs` | Точка входа, скрытый `--askpass`-helper, создание окна. |
| `src/app.rs` | Состояние приложения, вкладки, панели, верхняя панель, менеджеры, палитра, настройки, сессии, экспорт. |
| `src/config.rs` | TOML-модель, пути, права файлов, импорт `~/.ssh/config`, `secrets.toml`. |
| `src/session.rs` | PTY, чтение вывода, хуки, запись, триггеры, живой статус. |
| `src/terminal.rs` | Отрисовка сетки, ввод, выделение, буфер обмена, темы. |
| `src/design.rs` | Палитра, стили, иконки, кнопки, отрисовка логотипа. |
| `src/keys.rs` | Поиск, чтение, генерация ключей, команды деплоя. |
| `src/script.rs` | Запуск shell-хуков и декодирование `raw`-байтов макросов. |
| `src/trigger.rs` | Компиляция regex, очистка ANSI, уведомления и скрипты. |
| `src/evidence.rs` | Экспорт записей, manifest и events.log. |
| `src/events.rs` | Потокобезопасный журнал событий. |
| `src/update.rs` | Проверка обновлений, скачивание, SHA-256, помощник замены бинарника. |
| `src/editor.rs` | Многострочные редакторы: shell-команды с нумерацией строк, поля описаний. |
| `src/shell.rs` | Токенизатор shell/bash и построение подсвеченного `LayoutJob`. |
| `src/log.rs` | Очистка управляющих последовательностей и ограничение строк в логах. |
| `src/metrics.rs` | Сбор CPU/памяти локально и по SSH для дашборда. |

## Поток завершения сессии

```text
PTY child exits
      │
      ├─ post_disconnect (локальный sh -c, BLAZAR_EXIT_CODE, BLAZAR_DURATION_MS)
      ├─ metadata .meta.json
      ├─ sessions.json
      └─ events log
```

Хуки и триггеры подробно описаны в [docs/automation.md](automation.md). Сессия может быть screen-сессией: тогда при выходе Blazar она отсоединяется, а `post_disconnect` не выполняется до реального завершения процесса.

## Обновления в коде

`src/update.rs` состоит из трёх частей:

1. **Проверка.** `UpdateService` запускается при создании приложения. Поток делает первый запрос сразу и затем каждые 3 часа (`CHECK_INTERVAL`), а также принимает ручные команды из UI. Используются `GET /releases/latest` GitHub API и raw-файл `VERSION` из ветки `release`. Результат отправляется в UI через `mpsc`, поток вызывает `ctx.request_repaint()`.
2. **Загрузка.** `download_in_background` скачивает checksum, затем бинарник во временный `.part`, считает SHA-256 и переименовывает в `~/.local/share/blazar/updates/blazar-<version>.bin`. Ошибка очищает временный файл.
3. **Замена.** `schedule_install` проверяет доступность каталога бинарника, запускает отсоединённый `sh`-помощник и закрывает текущее окно. Помощник ждёт PID старого процесса, делает `blazar.bak`, заменяет файл и запускает новую версию.

Обновление не читает и не перезаписывает `config.toml`, `secrets.toml` и каталог данных. UI-состояние — `update_check`, `update_checking`, `update_download`, `update_download_rx`, `update_notice` в `BlazarApp`.

Константы репозитория и URL находятся в `src/update.rs`: `LATEST_RELEASE_URL`, `BRANCH_VERSION_URL`, `REPOSITORY_URL`, `RELEASE_BRANCH_URL`. Если репозиторий будет перенесён, обновите их и ссылки в README/документации.

## Проверка обновления вручную

```bash
cargo test --locked update
```

Юнит-тесты проверяют разбор версий, выбор релиза/ветки, формат SHA-256 и помощник замены бинарника. Сетевые тесты скачивания и поиска ассетов по тегу запускаются вручную:

```bash
cargo test update -- --ignored
```

Они требуют доступ к GitHub и опубликованному релизу v0.2.0. Сетевой сценарий целиком проверяется на реальном публичном релизе:

1. Соберите версию с `Cargo.toml` меньше опубликованной.
2. Запустите приложение с отдельным `BLAZAR_CONFIG_DIR` и `BLAZAR_DATA_DIR`.
3. Откройте «Настройки → Обновления».
4. Скачайте, установите и проверьте, что после перезапуска версия изменилась, а конфиг остался.

Для проверки помощника без сети можно использовать отдельный бинарник и `schedule_install`, но это не входит в автоматические тесты.

## Debug-переменные

Они нужны для проверок и создания скриншотов; в обычной работе не используются.

| Переменная | Назначение |
|---|---|
| `BLAZAR_SCREENSHOT=/path/file.png` | Сделать снимок окна и закрыться. |
| `BLAZAR_SCREENSHOT_DELAY_MS` | Задержка перед снимком. |
| `BLAZAR_DEMO_SPLIT`, `BLAZAR_DEMO_GRID` | Добавить сплит/сетку. |
| `BLAZAR_DEMO_LAYOUT=2top1\|grid\|split` | Демо-раскладка. |
| `BLAZAR_DEMO_MACRO` | Выполнить первый макрос. |
| `BLAZAR_DEMO_PALETTE` | Открыть палитру. |
| `BLAZAR_DEMO_MANAGER=connections\|keys` | Открыть менеджер. |
| `BLAZAR_DEMO_DASHBOARD` | Открыть дашборд. |
| `BLAZAR_DEMO_SFTP` | Открыть SFTP-панель. |
| `BLAZAR_DEMO_SIDEBAR` | Показать левую панель закладок/истории. |
| `BLAZAR_DEMO_HOST_INFO` | Показать правую панель информации о хосте. |
| `BLAZAR_DEMO_SETTINGS=general\|terminal\|dashboard\|updates\|hotkeys\|scripts` | Открыть вкладку настроек или окно скриптов. |
| `BLAZAR_DEMO_SESSIONS`, `BLAZAR_DEMO_DEPLOY` | Открыть сессии/мастер деплоя. |
| `BLAZAR_DEMO_UNSAVED=host` | Открыть незарегистрированный SSH-хост (для проверки отметки «не сохранён»). |
| `BLAZAR_DEMO_QUICK` | Открыть окно быстрого подключения. |
| `BLAZAR_DEMO_OPEN_SAVED=id` | Открыть сохранённую вкладку по id из `saved_tabs.json`. |
| `BLAZAR_NO_RESTORE`, `BLAZAR_RESTORE` | Управление восстановлением раскладки. |
| `BLAZAR_NO_WORKSPACE` | Не писать `workspace.json`. |

## Скриншоты

Не публикуйте снимки реального окружения. Для документации используйте изолированный профиль:

```bash
export HOME="$PWD/.dev-public/home"
export BLAZAR_CONFIG_DIR="$PWD/.dev-public/config"
export BLAZAR_DATA_DIR="$PWD/.dev-public/data"
export BLAZAR_SCREENSHOT="$PWD/.dev-public/shots/layout.png"
export BLAZAR_SCREENSHOT_DELAY_MS=3200
export BLAZAR_DEMO_LAYOUT=2top1
./target/release/blazar
```

Проверьте перед коммитом:

- в терминале нет вашего имени пользователя и hostname — задайте `PS1` в демо-конфиге;
- профили и хосты вымышленные (`*.example.invalid`);
- ключ сгенерирован специально для демо и лежит в отдельном `HOME`;
- в кадре нет путей `/home/<real-user>`, адресов VPN/стендов, токенов и публичных ключей из вашего `~/.ssh`;
- в `config.toml` демо-профиля не используются реальные алиасы из `~/.ssh/config` (`include_ssh_config = false`).

Папки `.dev`, `.dev-public` и `.team` в репозиторий не попадают — они в `.gitignore`.

## Релиз

1. Обновите версию в `Cargo.toml`.
2. Обновите `VERSION` (одна версия без `v`).
3. Добавьте запись в `CHANGELOG.md`.
4. Закоммитьте и протолкните `main`.
5. Поставьте аннотированный тег `vX.Y.Z` и протолкните его.
6. Переведите ветку `release` на тот же коммит.

```bash
git tag -a v0.3.0 -m "Blazar 0.3.0"
git push origin main v0.3.0
git branch -f release v0.3.0
git push --force-with-lease origin release
```

Тег запускает `.github/workflows/release.yml`: проверяет версии, гоняет тесты, собирает бинарник, создаёт `.sha256` и публикует GitHub Release. Приложение увидит новый релиз при следующей проверке.

`release`-ветка нужна для проверки «опубликован ли уже релиз»: если `VERSION` опережает последний Release, Blazar показывает предупреждение, но не пытается ставить неопубликованный бинарник.

## Стиль кода

- Держите изменения небольшими и по возможности изолированными.
- Не добавляйте сетевые вызовы в UI-поток.
- Для фоновых задач используйте `mpsc` и `ctx.request_repaint()`.
- Новые поля конфигурации должны иметь `#[serde(default)]` и значение по умолчанию, чтобы старые конфиги продолжали работать.
- Не логируйте пароли, токены, содержимое приватных ключей и полные команды с секретами.
- Тексты интерфейса — на русском; документация и комментарии также на русском.

## Ограничения

См. [FAQ](faq.md) и раздел ограничений в [README](../README.md). В частности, мышиные события не отправляются приложениям, нет SFTP/встроенного редактора, а онлайн-статус дашборда — это TCP-проверка, а не SSH-аутентификация.
