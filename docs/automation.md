# Автоматизация: хуки, скрипты, макросы и триггеры

Blazar умеет выполнять действия до и после подключения, вводить команды в сессию, запускать пользовательские скрипты на хостах и реагировать на вывод. Важно различать, **где** выполняется действие:

| Механизм | Где выполняется | Что делает |
|---|---|---|
| `on_connect` | Внутри сессии (локальной или SSH) | Вводит команды как будто вы набрали их с клавиатуры. |
| `pre_connect`, `post_connect`, `pre_disconnect`, `post_disconnect` | Локально на машине, где запущен Blazar | Запускает `sh -c` сниппет. |
| `[[scripts]]` | В новой вкладке на выбранном хосте | Открывает сессию и вводит shell-команду. |
| `[[macros]]` | В активную сессию (или все панели вкладки) | Отправляет `raw`-байты и команды с задержкой. |
| `[[triggers]]` | Локально, по строкам вывода любой сессии | Уведомляет и/или запускает скрипт. |
| `notify-send` | Локально | Показывает desktop-уведомление. |

Все хуки и скрипты триггеров запускаются от вашего пользователя с вашими правами. Не добавляйте команды, которые не понимаете.

## Переменные окружения

| Переменная | Значение |
|---|---|
| `BLAZAR_EVENT` | `pre_connect`, `post_connect`, `pre_disconnect`, `post_disconnect` или `trigger`. |
| `BLAZAR_SESSION_ID` | Числовой ID сессии. |
| `BLAZAR_PROFILE` | Имя профиля. |
| `BLAZAR_KIND` | `ssh` или `local`. |
| `BLAZAR_HOST` | Хост SSH-профиля; для локального пусто. |
| `BLAZAR_USER` | Пользователь SSH; для локального пусто. |
| `BLAZAR_PORT` | Порт SSH; для локального пусто. |
| `BLAZAR_RECORDING` | Путь к файлу записи, если запись включена. |
| `BLAZAR_EXIT_CODE` | Код выхода процесса. Только в `post_disconnect`. |
| `BLAZAR_DURATION_MS` | Длительность сессии в мс. Только в `post_disconnect`. |
| `BLAZAR_MATCH` / `BLAZAR_LINE` | Строка, на которой сработал триггер. Только в скрипте триггера. |

Доступ к переменным — обычный shell: `$BLAZAR_HOST`, `${BLAZAR_HOST}`. Если строка может содержать пробелы, всегда берите её в кавычки.

## pre_connect

Выполняется до создания PTY, синхронно. Пока хук работает, окно ждёт. Ненулевой код отменяет сессию, а её ошибка попадает в «События». Удобен для:

- проверки предусловий (есть ли доступ к VPN, создан ли маркер, разрешено ли подключение);
- записи факта подключения;
- очистки временных файлов предыдущей сессии.

```toml
[profiles.hooks]
pre_connect = '''if [ "$BLAZAR_PROFILE" = "production" ] && [ ! -f "$HOME/.config/blazar/allow-production" ]; then
  printf "Создайте %s, чтобы разрешить production\n" "$HOME/.config/blazar/allow-production" >&2
  exit 1
fi'''
```

Многострочный TOML literal string задаётся тремя одинарными кавычками (`'''...'''`); переводы строк становятся частью shell-сниппета. В `config.toml` чаще удобнее однострочный вариант.

Хук не может изменить аргументы `ssh` задним числом. Для аргументов используйте `extra_args`, для команд внутри удалённой сессии — `on_connect`.

Пример записи факта подключения:

```toml
[profiles.hooks]
pre_connect = 'printf "%s %s %s\n" "$(date -Is)" "$BLAZAR_PROFILE" "$BLAZAR_HOST" >> "$HOME/.local/share/blazar/connect.log"'
```

## post_connect

Запускается в отдельном потоке после `on_connect_delay_ms`/`post_connect_delay_ms`. То есть к этому моменту SSH-соединение уже открыто, а `on_connect` ещё не начал вводить команды. Хук выполняется **локально**, не на удалённом сервере.

Если `post_connect` завершился с ненулевым кодом, `on_connect` не выполняется. Если уведомление необязательно, добавляйте fallback:

```toml
[profiles.hooks]
post_connect = 'notify-send "Blazar" "Подключено: $BLAZAR_PROFILE ($BLAZAR_HOST)" || true'
```

Уведомление требует `notify-send` (`libnotify-bin`) и доступной desktop-сессии. Для логирования:

```toml
[profiles.hooks]
post_connect = 'printf "%s connected %s\n" "$(date +%H:%M:%S)" "$BLAZAR_PROFILE" >> "$HOME/.local/share/blazar/connections.log"'
```

Если нужно выполнить команду **на удалённом хосте**, это не работа `post_connect`, а `on_connect`:

```toml
[[profiles]]
name = "production"
kind = "ssh"
host = "prod.example.com"
user = "deploy"
on_connect = ["cd /srv/app", "export APP_ENV=production"]
on_connect_delay_ms = 1500
```

`on_connect` вводит строки по очереди с задержкой 120 мс. Для медленного входа или входа по паролю увеличьте задержку. Если shell не успел показать приглашение, увеличьте `on_connect_delay_ms` и `post_connect_delay_ms`.

## pre_disconnect

Выполняется перед закрытием сессии и завершением PTY-процесса. Он запускается асинхронно и **не может отменить** закрытие. Используйте для:

- записи метки о запланированном закрытии;
- отправки уведомления;
- локальной фиксации состояния перед остановкой сервиса.

```toml
[profiles.hooks]
pre_disconnect = 'printf "%s %s closing\n" "$(date +%H:%M:%S)" "$BLAZAR_PROFILE" >> "$HOME/.local/share/blazar/connections.log"'
```

Для screen-сессии `pre_disconnect` выполняется при закрытии, но при отсоединении Blazar от screen — нет.

## post_disconnect

Запускается после выхода процесса. Получает `BLAZAR_EXIT_CODE` и `BLAZAR_DURATION_MS` — удобно для разбора аварийных завершений и сбора статистики.

```toml
[profiles.hooks]
post_disconnect = 'printf "%s %s exit=%s duration=%s ms recording=%s\n" "$(date +%Y-%m-%dT%H:%M:%S)" "$BLAZAR_PROFILE" "$BLAZAR_EXIT_CODE" "$BLAZAR_DURATION_MS" "$BLAZAR_RECORDING" >> "$HOME/.local/share/blazar/session-hooks.log"'
```

Если сессия была переведена в GNU screen и Blazar отсоединился, `post_disconnect` не выполнится: процесс ещё жив. Он выполнится, только когда сессия действительно завершится при подключённом Blazar.

## on_connect

Это список команд, которые Blazar вводит в сессию. `on_connect` не является локальным shell-хуком: строки попадают в терминал, как если бы вы набрали их сами. Удобно для:

- перехода в рабочий каталог;
- экспорта переменных окружения;
- запуска безопасных команд, не требующих интерактива.

```toml
[[profiles]]
name = "production"
kind = "ssh"
host = "prod.example.com"
user = "deploy"
on_connect = ["cd /srv/app", "export APP_ENV=production", "printf 'ready\\n'"]
on_connect_delay_ms = 1500
```

Не добавляйте в `on_connect` пароли и токены: они попадут в сырую запись терминала и могут оказаться в events.

## Скрипты для дашборда

`[[scripts]]` — команда, которая вводится в новую вкладку на выбранном хосте. На дашборде можно выбрать несколько скриптов и несколько хостов/группу.

```toml
[[scripts]]
name = "Проверка диска"
description = "df и крупнейшие каталоги"
command = "df -h; du -xh --max-depth=1 / 2>/dev/null | sort -h | tail"

[[scripts]]
name = "Сервис"
description = "systemd-статус и последние логи"
command = "systemctl status app.service --no-pager; journalctl -u app.service -n 100 --no-pager"
```

Если выбран локальный профиль, команда выполнится на вашей машине. Для SSH — после входа на хост.

Сценарий массовой проверки:

1. `Ctrl+Shift+D` — дашборд.
2. Отметьте «Проверка диска» и «Сервис».
3. Отметьте группу `production` или конкретные хосты.
4. «Запустить скрипты». Откроются вкладки, в каждой выполнится цепочка команд.

## Макросы

Макросы вызываются из палитры (`Ctrl+P`) и отправляются в активную сессию. При включённом синхронном вводе — во все панели активной вкладки.

```toml
[[macros]]
name = "Проверка сервисов"
description = "uptime, docker ps и последние логи"
commands = ["uptime", "docker ps", "journalctl -u app.service -n 100 --no-pager"]
delay_ms = 300
raw = ['\x03']
```

- `raw` отправляется первым, без `Enter`. Можно нажать `Ctrl+C` (`\x03`), передать `Escape` (`\e`) или стрелки.
- `commands` вводятся по очереди с `Enter`.
- `delay_ms` — пауза между элементами, минимум 30 мс. Для медленных сервисов увеличьте.
- В `raw` доступны `\xNN`, `\n`, `\r`, `\t`, `\e`, `\\`.

Пример отправки `Ctrl+C`, очистки и повторного запуска:

```toml
[[macros]]
name = "Перезапуск проверки"
description = "Остановить текущий вывод и запустить заново"
raw = ['\x03']
commands = ["clear", "make test"]
delay_ms = 300
```

Макрос не ждёт завершения команды: он только отправляет байты. Для проверки результата используйте запись сессии или триггеры.

## Триггеры

Триггер ищет regex в каждой строке вывода (после удаления ANSI), добавляет событие, при `notify = true` вызывает `notify-send`, а при `script` запускает локальный shell-скрипт в отдельном потоке.

```toml
[[triggers]]
name = "Ошибки сервиса"
pattern = '(?i)\b(error|panic|fatal|segfault)\b'
notify = true
script = 'printf "%s\n" "$BLAZAR_LINE" >> "$HOME/.local/share/blazar/errors.log"'
```

Что важно знать:

- `pattern` — синтаксис Rust `regex`; не используйте конструкции, которые срабатывают на каждой строке.
- Совпадение ищется в видимом тексте; длинные строки обрезаются до 1000 символов.
- `notify` требует `notify-send`; ошибки запуска уведомления не влияют на сессию.
- `script` получает `BLAZAR_MATCH` и `BLAZAR_LINE`. Он выполняется локально, даже если вывод пришёл с удалённого хоста.
- Вывод скрипта (до 50 строк) попадает в journal событий. Это может раскрыть содержимое логов — учитывайте при передаче экспорта.
- Для каждого совпадения создаётся отдельный поток; слишком частый pattern создаст нагрузку.

## Готовый комплексный сценарий

Файл [`examples/automation.toml`](../examples/automation.toml) содержит готовый пример: предохранитель для production, уведомления, лог подключений, скрипты для дашборда, макросы и триггеры.

Порядок проверки:

1. Скопируйте пример в отдельный конфиг и проверьте `BLAZAR_CONFIG_DIR`, чтобы не перезаписать основной.
2. Создайте маркер `~/.config/blazar/allow-production`, если хотите пройти `pre_connect` для production.
3. Убедитесь, что каталог `~/.local/share/blazar` существует (его создаёт Blazar).
4. Запустите Blazar, откройте «События» и подключитесь к тестовому хосту.
5. Проверьте `~/.local/share/blazar/session-hooks.log`, `connections.log` и `errors.log`.

## Проверка хуков вручную

Хуки — это обычный `sh -c`. Можно проверить команду вне Blazar:

```bash
BLAZAR_EVENT=post_disconnect \
BLAZAR_PROFILE=production \
BLAZAR_HOST=prod.example.com \
BLAZAR_EXIT_CODE=0 \
BLAZAR_DURATION_MS=4200 \
sh -c 'printf "%s exit=%s ms=%s\n" "$BLAZAR_PROFILE" "$BLAZAR_EXIT_CODE" "$BLAZAR_DURATION_MS"'
```

Помните, что в Blazar каталог данных создаётся с правами `700`; если запускаете команду от другого пользователя, лог может не открыться.

## Правила безопасности

- Хуки выполняются с вашими правами. Не копируйте сниппеты из интернета без понимания.
- Не пишите пароли/токены в `config.toml`, `on_connect`, макросы и события. Для SSH-паролей используйте `secrets.toml` или `ssh-agent`.
- Сырые записи сессий и экспорт evidence содержат ввод и вывод целиком. Не отправляйте их в публичные issue.
- `pre_connect` блокирует интерфейс, пока хук не завершится. Не делайте в нём долгие сетевые ожидания.
- Триггеры и `post_connect` работают асинхронно; не рассчитывайте на порядок событий в журнале.
- `notify-send` может отсутствовать; добавляйте `|| true`, если уведомление не обязательно.
