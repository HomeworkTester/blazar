# Конфигурация

Blazar хранит настройки и пользовательские сущности в TOML-файле. Каталог можно переопределить переменными окружения.

## Файлы и каталоги

| Что | Путь по умолчанию |
|---|---|
| Конфигурация | `~/.config/blazar/config.toml` |
| Резервная копия конфига | `~/.config/blazar/config.toml.bak` |
| Пароли подключений | `~/.config/blazar/secrets.toml` |
| Каталог данных | `~/.local/share/blazar/` |
| Записи сессий | `~/.local/share/blazar/recordings/` |
| История сессий | `~/.local/share/blazar/sessions.json` |
| Раскладка | `~/.local/share/blazar/workspace.json` |
| События | `~/.local/share/blazar/events/events-YYYY-MM-DD.log` |
| Evidence | `~/.local/share/blazar/evidence/` |
| Обновления | `~/.local/share/blazar/updates/` |

Переменные окружения:

- `BLAZAR_CONFIG_DIR` — свой каталог конфигурации;
- `BLAZAR_DATA_DIR` — свой каталог данных.

Если переменная не задана, используются `XDG_CONFIG_HOME`/`XDG_DATA_HOME`, затем `~/.config` и `~/.local/share`.

При первом запуске создаётся `config.toml` с закомментированными примерами. Приватные каталоги создаются с правами `700`, логи и служебные файлы — `600`.

## Синтаксис и правила

- Файл — обычный TOML. Массивы профилей, скриптов, макросов и триггеров задаются как `[[profiles]]`, `[[scripts]]`, `[[macros]]`, `[[triggers]]`.
- `groups`, `scripts`, `macros`, `triggers` и `profiles` — ключи верхнего уровня. В TOML они должны идти **до первой таблицы** (`[general]`, `[theme]`, `[[profiles]]`).
- Строки в одинарных кавычках (`'...'`) — literal strings: `\n` внутри них остаётся двумя символами и удобен для `printf`, regex и shell-сниппетов. В двойных кавычках `\n` станет переводом строки.
- Неизвестные поля игнорируются десериализатором; опечатка в имени необязательного поля может остаться незамеченной.
- При ошибке разбора Blazar показывает диалог с путём, текстом ошибки и timestamp-резервной копией (`config.toml.broken-...`), запускается с настройками по умолчанию и блокирует запись конфигурации из UI до подтверждения. Те же правила действуют для `secrets.toml`, `workspace.json`, `saved_tabs.json` и `sessions.json`.
- Менеджеры сохраняют файл целиком. Комментарии в `config.toml` при сохранении из интерфейса теряются; перед сохранением остаётся `config.toml.bak`. Если комментарии важны, правьте файл вручную.

## Общие настройки

```toml
[general]
shell = ""
font_size = 14.0
ui_font_size = 13.0
scrollback = 10000
log_max_lines = 10000
post_connect_delay_ms = 1200
include_ssh_config = true
ssh_config_path = "~/.ssh/config"
record_by_default = true
show_events = false
restore_workspace = true
persistent_sessions = false
start_maximized = true
show_sidebar = false
show_host_info = false
secrets_backend = "auto"
terminal_syntax_highlighting = true
output_syntax_highlighting = true
paste_guard = true
script_timeout_secs = 60
notify_on_finish = false
notify_on_finish_secs = 10
update_check_enabled = true
terminal_font_family = ""
key_bindings = {}
dashboard_refresh_secs = 15
dashboard_show_latency = true
dashboard_show_sessions = true
dashboard_show_cpu = true
dashboard_show_ram = true
dashboard_show_memory = true
```

| Поле | По умолчанию | Описание |
|---|---|---|
| `shell` | `""` | Оболочка для локальных профилей. Пусто — `$SHELL`, затем `/bin/bash`. |
| `font_size` | `14.0` | Размер шрифта терминалов по умолчанию (отдельную панель можно менять Ctrl+колесом). |
| `ui_font_size` | `13.0` | Размер системных шрифтов интерфейса (поддерживаемый диапазон 11–18). |
| `scrollback` | `10000` | Количество строк истории на панель. |
| `log_max_lines` | `10000` | Максимум строк в одном файле лога сессии. |
| `post_connect_delay_ms` | `1200` | Задержка перед `post_connect` и `on_connect`, если для профиля не задана своя. |
| `include_ssh_config` | `true` | Совместимый флаг. При сохранении из UI синхронизируется с `ssh_config_path`. |
| `ssh_config_path` | `"~/.ssh/config"` | Путь к ssh_config. Пусто — `Host`-алиасы не добавляются. |
| `record_by_default` | `true` | Писать ли лог каждой сессии по умолчанию. |
| `show_events` | `false` | Открывать панель событий при старте. |
| `restore_workspace` | `true` | Восстанавливать вкладки и панели при следующем запуске. |
| `persistent_sessions` | `false` | Запускать панели в GNU `screen`, чтобы продолжать их после закрытия Blazar. Screen-клиент отключает alternate screen, поэтому вывод остаётся в scrollback Blazar. |
| `start_maximized` | `true` | Открывать окно развёрнутым на весь экран (не полноэкранный режим; системная панель и док остаются видны). |
| `show_sidebar` | `false` | Показывать сворачиваемую левую панель закладок и истории. |
| `show_host_info` | `false` | Показывать сворачиваемую правую панель информации о хосте. |
| `secrets_backend` | `"auto"` | Где хранить пароли: `auto` (OS keyring через `secret-tool`, fallback `secrets.toml`), `file` или `keyring`. |
| `terminal_syntax_highlighting` | `true` | Подсвечивать shell-команды в терминале; работает локально, в SSH и внутри GNU `screen`. |
| `output_syntax_highlighting` | `true` | Отдельная подсветка вывода и логов (время, уровни, теги, JSON, числа, `key=value`, IP/URL и др.); в полноэкранных приложениях не применяется. |
| `paste_guard` | `true` | Подтверждать многострочную вставку и вставку при включённом синхронном вводе. |
| `script_timeout_secs` | `60` | Таймаут одного скрипта в групповом прогоне. |
| `notify_on_finish` | `false` | Уведомлять `notify-send` о завершении долгой команды в неактивной панели. |
| `notify_on_finish_secs` | `10` | Порог длительности для уведомления. |
| `update_check_enabled` | `true` | Автоматически проверять обновления; при `false` сеть не используется до ручной проверки. |
| `terminal_font_family` | `""` | Путь к `.ttf`/`.otf` или имя установленного моноширинного семейства; пусто — встроенный шрифт. |
| `key_bindings` | `{}` | Ремап горячих клавиш: действие → сочетание, например `new_tab = "Ctrl+Shift+T"` (действия: `new_tab`, `close_tab`, `next_tab`, `prev_tab`, `palette`, `dashboard`, `settings`, `manager`, `keys`, `sessions`, `export`, `broadcast`, `search`, `split_four`). |
| `dashboard_refresh_secs` | `15` | Период автообновления статусов на дашборде. |
| `dashboard_show_latency` | `true` | Показывать задержку сети на плитках хостов. |
| `dashboard_show_sessions` | `true` | Показывать активные и сохранённые сессии. |
| `dashboard_show_cpu` | `true` | Показывать загрузку CPU. |
| `dashboard_show_ram` | `true` | Показывать использование RAM. |
| `dashboard_show_memory` | `true` | Показывать свободную и общую память. |

## Тема

```toml
[theme]
name = "dracula"   # dracula | one-dark | nord | ubuntu | solarized-light | github-light | graphite
```

Тема меняется в «Настройки → Общие», а также через «Меню → Настройки → Тема: следующая». Тёмные темы: Dracula, One Dark, Nord, Ubuntu, Graphite; светлые: Solarized Light, GitHub Light. Graphite — плотная графитовая тема с фиолетовым акцентом и зелёным статусом. Тема Ubuntu повторяет оформление терминала Ubuntu: фон `#300A24`, палитра Tango, оранжевый акцент Yaru, плоские кнопки заголовка, круглые кнопки управления окном и оранжевая линия у активной вкладки.

## Профили

```toml
[[profiles]]
name = "production"
kind = "ssh"
host = "prod.example.com"
user = "deploy"
port = 22
identity = "~/.ssh/id_ed25519"
extra_args = ["-J", "bastion"]
group = "production"
on_connect = ["cd /srv/app"]
on_connect_delay_ms = 1500
record = true
auth = "key"

[profiles.hooks]
pre_connect = 'echo "pre $BLAZAR_PROFILE" >> /tmp/blazar-hooks.log'
post_connect = 'notify-send Blazar "Подключено: $BLAZAR_HOST"'
pre_disconnect = 'echo "closing $BLAZAR_PROFILE" >> /tmp/blazar-hooks.log'
post_disconnect = 'printf "exit=%s ms=%s\n" "$BLAZAR_EXIT_CODE" "$BLAZAR_DURATION_MS" >> /tmp/blazar-hooks.log'
```

| Поле | Описание |
|---|---|
| `name` | Имя профиля. Должно быть уникальным; отображается во вкладках и дашборде. |
| `kind` | `ssh` или `local`. |
| `host` | SSH-алиас из `~/.ssh/config` или hostname. Для `local` игнорируется. |
| `user` | Пользователь SSH. Необязательно. |
| `port` | Порт SSH. Необязательно. |
| `identity` | Путь к приватному ключу. Необязательно. |
| `extra_args` | Дополнительные аргументы, передаваемые `ssh` как массив. |
| `shell` | Оболочка локального профиля. |
| `cwd` | Рабочий каталог локального профиля. |
| `env` | Карта дополнительных переменных окружения процесса. |
| `hooks` | Таблица `pre_connect`, `post_connect`, `pre_disconnect`, `post_disconnect`. |
| `on_connect` | Массив команд, которые вводятся в сессию после задержки. |
| `on_connect_delay_ms` | Своя задержка для профиля; переопределяет `post_connect_delay_ms`. |
| `record` | `true`/`false` — писать ли сессию; отсутствие — как в общих настройках. |
| `group` | Группа для дашборда. |
| `auth` | `key` (ключ/agent) или `password`. |
| `color`, `tags` | Зарезервированные поля текущего формата; не влияют на интерфейс. |

Пароль не хранится в `config.toml`: при `auth = "password"` он лежит в `secrets.toml` и подмешивается при загрузке. Пустое поле пароля означает, что `ssh` спросит его в терминале.

Импортированные из `~/.ssh/config` алиасы доступны для запуска, а в менеджере подключений их можно явно зарегистрировать как обычный профиль кнопкой «Зарегистрировать <алиас>». Без этого они не входят в дашборд/группы.

### env

```toml
[[profiles]]
name = "staging"
kind = "ssh"
host = "staging.example.com"
env = { TERM = "xterm-256color", APP_ENV = "staging" }
```

## Хуки

```toml
[profiles.hooks]
pre_connect = '...'
post_connect = '...'
pre_disconnect = '...'
post_disconnect = '...'
```

Хуки — shell-сниппеты, выполняемые **локально** (`sh -c`) с переменными окружения Blazar. Подробная семантика, переменные и рецепты — в [docs/automation.md](automation.md).

Кратко:

- `pre_connect` запускается до создания PTY и блокирует интерфейс на время выполнения. Ненулевой код отменяет подключение.
- `post_connect` запускается после задержки. Если он завершился ошибкой, `on_connect` не выполняется.
- `pre_disconnect` запускается перед закрытием сессии; его ошибка не отменяет закрытие.
- `post_disconnect` запускается после выхода процесса, когда известны `BLAZAR_EXIT_CODE` и `BLAZAR_DURATION_MS`.

Для screen-сессий при повторном подключении `pre_connect`/`on_connect` пропускаются. При отсоединении Blazar от screen `post_disconnect` не выполняется, пока сессия продолжает жить.

Blazar запускает screen с terminfo без alternate screen, чтобы история вывода оставалась в scrollback терминала и листалась колесом мыши.

Поле `id` Blazar добавляет каждому профилю автоматически при первом запуске; оно используется в `workspace.json`, `saved_tabs.json` и `sessions.json`, чтобы переименование профиля не ломало восстановление. Если профиль удалён, его панель не подменяется локальной оболочкой.

## Скрипты

```toml
[[scripts]]
name = "Uptime"
description = "Время работы хоста"
command = "uptime"
pinned = true
```

| Поле | Описание |
|---|---|
| `name` | Название в дашборде, палитре и быстрых командах. |
| `description` | Подсказка. |
| `command` | Shell-команда, вводимая в выбранный терминал или на группу хостов. |
| `pinned` | Показывать скрипт в нижней строке быстрых команд (по умолчанию `false`). |

Скрипты запускаются из окна «Скрипты» в любую запущенную панель: откройте окно кнопкой «Скрипты» рядом с «События» или из меню, выберите терминал и отметьте нужные скрипты. Список скриптов по умолчанию свёрнут; раскрывайте отдельные строки для редактирования или используйте «Развернуть все».

С дашборда скрипты запускаются на одном хосте, группе или выбранных хостах — открывается сводная таблица результатов «хост × скрипт» (exit code, длительность, таймаут, лог), вкладка на хост не открывается. Параллелизм ограничен 8 задачами; результаты можно сохранить в JSON. В окне «Скрипты» команды по-прежнему можно отправить в выбранный терминал по порядку.

## Макросы

```toml
[[macros]]
name = "Проверка сервисов"
description = "uptime, docker ps и последние логи"
commands = ["uptime", "docker ps", "journalctl -u app.service -n 100 --no-pager"]
delay_ms = 300
raw = ['\x03']
```

| Поле | Описание |
|---|---|
| `name` | Название в палитре. |
| `description` | Подсказка. |
| `commands` | Команды, которые вводятся с `Enter`. |
| `raw` | Сырые байты без `Enter`; отправляются **до** `commands`. |
| `delay_ms` | Задержка между элементами (минимум 30 мс). |

В `raw` понимаются последовательности `\xNN`, `\n`, `\r`, `\t`, `\e`, `\\`. Макрос отправляется в активную сессию, а при включённом синхронном вводе — во все панели активной вкладки.

## Триггеры

```toml
[[triggers]]
name = "Ошибки"
pattern = '(?i)\b(error|panic|fatal)\b'
notify = true
script = 'printf "%s\n" "$BLAZAR_LINE" >> /tmp/blazar-errors.log'
```

| Поле | Описание |
|---|---|
| `name` | Имя триггера в событиях. |
| `pattern` | Регулярное выражение Rust `regex`. |
| `notify` | Показать desktop-уведомление через `notify-send`. |
| `script` | Локальный shell-скрипт, запускаемый в отдельном потоке. |

ANSI-последовательности вырезаются перед сопоставлением. Длинные строки обрезаются до 1000 символов для события и для `BLAZAR_LINE`. Скрипт получает `BLAZAR_MATCH` и `BLAZAR_LINE` с найденной строкой. Слишком широкий regex создаст много событий и потоков — не используйте конструкции, которые дают ложные срабатывания на каждом prompt.

## Secrets

```toml
# ~/.config/blazar/secrets.toml, chmod 600
[passwords]
production = "secret-value"
```

Файл формируется Blazar автоматически, если в профиле выбран `auth = "password"` и задан пароль. Не коммитьте его и не копируйте в чаты. Значение хранится в открытом виде: это осознанный компромисс локального инструмента; для продакшена предпочтительнее `ssh-agent`.

## Полный пример

```toml
groups = ["production", "staging"]

[general]
shell = ""
font_size = 14.0
ui_font_size = 13.0
scrollback = 10000
log_max_lines = 10000
post_connect_delay_ms = 1200
include_ssh_config = true
ssh_config_path = "~/.ssh/config"
record_by_default = true
show_events = false
restore_workspace = true
persistent_sessions = false
start_maximized = true
show_sidebar = false
show_host_info = false
secrets_backend = "auto"
terminal_syntax_highlighting = true
output_syntax_highlighting = true
paste_guard = true
script_timeout_secs = 60
notify_on_finish = false
notify_on_finish_secs = 10
update_check_enabled = true
terminal_font_family = ""
key_bindings = {}
dashboard_refresh_secs = 15

[theme]
name = "dracula"

[[profiles]]
name = "Локальная оболочка"
kind = "local"

[[profiles]]
name = "production"
kind = "ssh"
host = "prod.example.com"
user = "deploy"
group = "production"
on_connect = ["cd /srv/app"]

[profiles.hooks]
pre_connect = 'echo "open $BLAZAR_PROFILE" >> /tmp/blazar-hooks.log'
post_connect = 'notify-send Blazar "Подключено: $BLAZAR_HOST"'
post_disconnect = 'echo "close $BLAZAR_PROFILE exit=$BLAZAR_EXIT_CODE" >> /tmp/blazar-hooks.log'

[[scripts]]
name = "Uptime"
description = "Время работы"
command = "uptime"

[[macros]]
name = "Статус"
description = "Состояние сервиса"
commands = ["systemctl status app.service --no-pager"]
delay_ms = 250

[[triggers]]
name = "Ошибки"
pattern = '(?i)\b(error|panic|fatal)\b'
notify = true
script = 'printf "%s\n" "$BLAZAR_LINE" >> /tmp/blazar-errors.log'
```

Дополнительные готовые примеры: [`examples/config.toml`](../examples/config.toml) и [`examples/automation.toml`](../examples/automation.toml).

## Что происходит при сохранении

- Настройки из «Настройки → Общие/Скрипты» применяются к текущему окну; другие окна должны открыть новое окно или перезапуститься.
- Менеджер подключений сохраняет `config.toml` и `secrets.toml` сразу после «Сохранить».
- Тема сохраняется при переключении.
- Раскладка сохраняется в `workspace.json` при изменении команд и в `on_exit`; история сессий — в `sessions.json`.
- Обновление Blazar не изменяет ни один из файлов конфигурации и данных.
