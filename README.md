<div align="center">
  <img src="assets/banner.svg" alt="Blazar — нативный терминал для Ubuntu" width="100%">
</div>

<div align="center">

[![GitHub release](https://img.shields.io/github/v/release/HomeworkTester/blazar?style=flat-square&label=release&color=5B8CFF)](https://github.com/HomeworkTester/blazar/releases/latest)
[![CI](https://img.shields.io/github/actions/workflow/status/HomeworkTester/blazar/ci.yml?branch=main&style=flat-square&label=CI)](https://github.com/HomeworkTester/blazar/actions/workflows/ci.yml)
[![License](https://img.shields.io/github/license/HomeworkTester/blazar?style=flat-square&color=3FB950)](LICENSE)
[![Rust](https://img.shields.io/badge/Rust-2024-orange?style=flat-square&logo=rust&logoColor=white)](https://www.rust-lang.org/)
[![Ubuntu](https://img.shields.io/badge/Ubuntu-22.04%2B-E95420?style=flat-square&logo=ubuntu&logoColor=white)](#установка)

</div>

**Blazar** — локальный QA-терминал для Linux-стендов: SSH-профили и группы хостов, групповые прогоны скриптов с результатом pass/fail, запись сессий и evidence-пакет для баг-репорта. Один бинарник на Rust, без Electron, аккаунта, облака и телеметрии.

Это не замена универсальному терминалу вроде Ghostty/Kitty: Blazar силён там, где нужно подключиться к стенду, прогнать проверку на группе хостов и приложить доказательства. Не для: SFTP, облачных аккаунтов, мобильных платформ и Windows/macOS.

![Blazar: раскладка «2 сверху + 1 снизу»](docs/screenshot.png)

## Возможности

| | |
|---|---|
| **Раскладки** | Вкладки со сплитами вправо/вниз, сетка 2×2, пресет «2 сверху + 1 снизу», drag&drop вкладок и панелей, сохранение вкладок, кастомные имена. |
| **SSH-подключения** | Профили с ключом/агентом или паролем, `ssh`-аргументы, `on_connect`, группы, хуки и запись. |
| **SFTP** | Файловый менеджер в том же окне рядом с терминалом: локальная и удалённая панели, листинг, upload/download файлов и каталогов, очередь с отменой, перезапись с подтверждением, mkdir/rename/delete/chmod, та же аутентификация и host-key policy, что у терминала. |
| **Рабочее место** | Сворачиваемая левая панель закладок и истории, правая панель информации о хосте (ID, лог, CPU/RAM/диск, процессы), нижняя строка закреплённых быстрых команд, тема Graphite, импорт профилей из JSON/CSV/PuTTY/XShell/INI и явная регистрация SSH-алиасов. |
| **Ключи SSH** | Просмотр и генерация `ed25519`, привязка ключа к подключениям, массовое развёртывание через `ssh-copy-id`. |
| **Дашборд** | Полноценный экран по умолчанию: TCP-статусы (без локальной оболочки в счётчиках), задержка, CPU/RAM/память, активные и сохранённые сессии, фильтры, история подключений и запуск скриптов. |
| **Автоматизация** | Shell-хуки `pre_connect` / `post_connect` / `pre_disconnect` / `post_disconnect`, макросы, regex-триггеры, `notify-send`. Скрипты запускаются в выбранном терминале или на группе хостов с результатом pass/fail, exit code, таймаутом и логом. |
| **Сессии** | История сессий, логи с датой и временем, восстановление вкладок/панелей, опциональное продолжение через GNU `screen`. |
| **Evidence** | Записи терминалов, метаданные, все события `events-*.log`, manifest с SHA-256 файлов и контекстом; экспорт одним каталогом с предупреждением о секретах. |
| **Обновления** | Проверка при запуске и каждые 3 часа, установка из GitHub Release с проверкой SHA-256 и перезапуском. |
| **Интерфейс** | Русский UI, 7 тем (5 тёмных, 2 светлые) с контрастом WCAG AA, поиск по scrollback (`Ctrl+Shift+F`), редактор shell-команд с подсветкой, отдельная подсветка команд и вывода (в полноэкранных приложениях не применяется), моноширинный шрифт по выбору, развёрнутый на весь экран режим без системного заголовка, палитра команд и настройки без правки TOML. |

## Установка

Готовый бинарник для Linux x86_64 лежит на странице [Releases](https://github.com/HomeworkTester/blazar/releases/latest). Или соберите и установите из исходников:

```bash
git clone https://github.com/HomeworkTester/blazar.git
cd blazar
./scripts/install.sh
blazar
```

`install.sh` собирает релизную сборку и ставит бинарник, иконку и `.desktop` в `~/.local/`. Нужны Rust, `ssh`, `ssh-keygen`; `notify-send` — для уведомлений, GNU `screen` — для постоянных сессий, `tic` (ncurses-bin) — обязателен для прокрутки вывода screen-сессий (без него Blazar предупредит в настройках). Подробнее — в [руководстве по установке](docs/installation.md).

## Быстрый старт

1. `Ctrl+Shift+H` — добавить SSH-подключение (или скомпоновать профиль в `config.toml`).
2. `Ctrl+Shift+D` — открыть дашборд, увидеть статусы хостов и запустить скрипты.
3. `Ctrl+Shift+K` — посмотреть ключи, сгенерировать новый или развернуть его на хосты.
4. `Ctrl+P` — вызвать палитру: профили, макросы, действия и сессии.
5. `Ctrl+,` — настройки, справка по клавишам и обновления.

## Документация

| Документ | Что внутри |
|---|---|
| [Установка](docs/installation.md) | Готовый бинарник, сборка из исходников, требования, первый запуск, удаление. |
| [Руководство пользователя](docs/user-guide.md) | Как пользоваться интерфейсом: вкладки, панели, подключения, ключи, дашборд, сессии, события и evidence. |
| [Конфигурация](docs/configuration.md) | Все поля `config.toml`, пути, `secrets.toml`, примеры и правила TOML. |
| [Автоматизация](docs/automation.md) | Пред- и пост-скрипты, `on_connect`, макросы, триггеры, скрипты для терминалов и хостов и готовые сценарии. |
| [Обновления](docs/updates.md) | Как работает автопроверка, как установить новую версию, как сохранить настройки, разбор ошибок. |
| [Разработка](docs/development.md) | Архитектура, сборка, тесты, скриншоты и релизный процесс. |
| [FAQ](docs/faq.md) | Частые вопросы и ограничения. |
| [История изменений](CHANGELOG.md) | Что изменилось в релизах. |

Пошаговые примеры конфигурации — в [`examples/config.toml`](examples/config.toml) и [`examples/automation.toml`](examples/automation.toml).

## Скриншоты

<table>
  <tr>
    <td width="50%"><img src="docs/manager.png" alt="Менеджер подключений"></td>
    <td width="50%"><img src="docs/keys.png" alt="Ключи SSH"></td>
  </tr>
  <tr>
    <td><img src="docs/dashboard.png" alt="Дашборд групп и хостов"></td>
    <td><img src="docs/palette.png" alt="Палитра команд"></td>
  </tr>
</table>

> На всех изображениях — вымышленные профили (`production`, `staging`), домены `*.example.invalid` и демонстрационный ключ. Реальные ключи, пароли, имена пользователей и адреса хостов в репозиторий не попадают.

## Пред- и пост-скрипты

Хуки выполняются **локально** на вашей машине и получают окружение Blazar:

```toml
[[profiles]]
name = "production"
kind = "ssh"
host = "prod.example.com"
user = "deploy"
group = "production"

[profiles.hooks]
pre_connect = 'if [ "$BLAZAR_KIND" = "ssh" ]; then command -v ssh >/dev/null || { echo "Не найден ssh" >&2; exit 1; }; fi'
post_connect = 'notify-send Blazar "Подключено: $BLAZAR_PROFILE ($BLAZAR_HOST)"'
post_disconnect = 'printf "%s exit=%s duration=%s ms\n" "$BLAZAR_PROFILE" "$BLAZAR_EXIT_CODE" "$BLAZAR_DURATION_MS" >> "$HOME/.local/share/blazar/connections.log"'
```

`pre_connect` с ненулевым кодом отменяет сессию. `post_connect` запускается после задержки, `post_disconnect` получает код выхода и длительность. Внутри сессии выполняются `on_connect`-команды, а команды с макросами и сценарии работы с ошибками разобраны в [документации по автоматизации](docs/automation.md).

## Обновления

Проверка обновлений встроена и по умолчанию включена (её можно отключить в настройках; ручная проверка остаётся доступной):

- при запуске и далее раз в 3 часа Blazar смотрит последний стабильный **GitHub Release** и `VERSION` в ветке **`release`**;
- если GitHub API недоступен или исчерпан лимит анонимных запросов, версия берётся из ветки `release`, а наличие релиза проверяется по URL тега;
- при наличии новой версии на кнопке настроек появляется бейдж, а в меню — «Обновления · доступно vX.Y.Z»;
- установка скачивает `blazar-x86_64-unknown-linux-gnu`, сверяет SHA-256, ждёт штатного закрытия приложения, заменяет бинарник и перезапускает Blazar;
- `~/.config/blazar` и `~/.local/share/blazar` не изменяются. Старый бинарник сохраняется как `blazar.bak`.

Подробности, ручной сценарий и troubleshooting — в [docs/updates.md](docs/updates.md).

## Разработка

```bash
./scripts/cargo.sh build --release   # сборка
./scripts/cargo.sh test              # тесты
./scripts/cargo.sh clippy --all-targets
./scripts/cargo.sh fmt
```

Нужен Rust (edition 2024) и системные `ssh`, `ssh-keygen`. Терминальное ядро — `alacritty_terminal`, интерфейс — `egui`/`eframe` (wgpu). Устройство проекта описано в [docs/development.md](docs/development.md).

## Безопасность

- Пароли SSH-подключений хранятся отдельно в `~/.config/blazar/secrets.toml` с правами `600` и никогда не пишутся в `config.toml`.
- Записи сессий и exports содержат весь вывод терминала, включая возможные секреты. Храните их как логи.
- Хуки и скрипты — это исполняемые локальные команды. Читайте их перед добавлением в конфиг.
- Blazar не отправляет телеметрию и не загружает конфигурацию в сеть. Проверка обновлений — анонимный HTTPS-запрос к публичному GitHub API.

Если нашли уязвимость, пожалуйста, не публикуйте секреты в issue — см. [SECURITY.md](SECURITY.md).

## Участие

См. [CONTRIBUTING.md](CONTRIBUTING.md). Для изменений в интерфейсе приветствуются обезличенные скриншоты и описание проверки в GUI.

## Лицензия

[MIT](LICENSE) © 2026 Artem Berkovskiy.
