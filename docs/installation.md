# Установка

Blazar — один исполняемый файл. Он не требует демона, базы данных и облачного аккаунта.

## Требования

- Linux x86_64, Ubuntu 22.04 или новее (релизные сборки делаются на Ubuntu 22.04, нужна glibc 2.35+).
- Сессия Wayland или X11. Поддерживаются программные рендереры Mesa (`llvmpipe`), поэтому Blazar работает и в виртуальных окружениях.
- `ssh` и `ssh-keygen` из пакета `openssh-client` — для SSH-подключений и работы с ключами.
- `notify-send` из `libnotify-bin` — только для desktop-уведомлений триггеров.
- GNU `screen` — только для опции «Сохранять сессии через screen».
- `tic` из `ncurses-bin` — обязателен для прокрутки вывода screen-сессий: без него Blazar предупреждает в «Настройки → Терминал», что screen-scroll недоступен.
- Rust stable (edition 2024) — только при сборке из исходников.

Для запуска не нужны `-dev`-пакеты X11/Wayland: библиотеки подключаются во время работы. На обычном Ubuntu с графической сессией уже есть всё необходимое.

## Готовый бинарник

Скачайте последнюю версию со страницы [Releases](https://github.com/HomeworkTester/blazar/releases/latest). В релизе лежат:

- `blazar-x86_64-unknown-linux-gnu` — бинарник;
- `blazar-x86_64-unknown-linux-gnu.sha256` — контрольная сумма.

Установка в текущего пользователя:

```bash
TAG=v0.4.0   # замените на нужный тег

mkdir -p ~/.local/bin
curl -fLO "https://github.com/HomeworkTester/blazar/releases/download/$TAG/blazar-x86_64-unknown-linux-gnu"
curl -fLO "https://github.com/HomeworkTester/blazar/releases/download/$TAG/blazar-x86_64-unknown-linux-gnu.sha256"
sha256sum -c blazar-x86_64-unknown-linux-gnu.sha256
install -m 0755 blazar-x86_64-unknown-linux-gnu ~/.local/bin/blazar
```

Иконка и `.desktop`-файл, чтобы Blazar появился в меню приложений:

```bash
mkdir -p ~/.local/share/icons/hicolor/scalable/apps ~/.local/share/applications
curl -fLo ~/.local/share/icons/hicolor/scalable/apps/blazar.svg \
  "https://raw.githubusercontent.com/HomeworkTester/blazar/release/assets/blazar.svg"
cat > ~/.local/share/applications/blazar.desktop <<EOF
[Desktop Entry]
Type=Application
Name=Blazar
Comment=Терминал с SSH-профилями, хуками, макросами и записью evidence
Exec=$HOME/.local/bin/blazar
Icon=blazar
Terminal=false
Categories=Development;TerminalEmulator;
StartupNotify=true
EOF
```

Проверьте, что `~/.local/bin` есть в `PATH`, и запустите:

```bash
blazar
```

## Сборка из исходников

```bash
git clone https://github.com/HomeworkTester/blazar.git
cd blazar
./scripts/cargo.sh build --release
./scripts/install.sh
```

`scripts/install.sh` сам запускает релизную сборку и устанавливает:

- бинарник — в `~/.local/bin/blazar`;
- иконку — в `~/.local/share/icons/hicolor/scalable/apps/blazar.svg`;
- `.desktop` — в `~/.local/share/applications/blazar.desktop`.

Другой каталог для бинарника:

```bash
BIN_DIR="$HOME/bin" ./scripts/install.sh
```

Если Rust ещё не установлен:

```bash
curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh -s -- -y
source "$HOME/.cargo/env"
```

## Первый запуск

Blazar создаёт:

- `~/.config/blazar/config.toml` — настройки и профили;
- `~/.config/blazar/secrets.toml` — пароли, если выбран вход по паролю;
- `~/.local/share/blazar/` — записи сессий, историю, раскладку, события и обновления.

Каталоги создаются с правами `700`, логи и служебные файлы — `600`. При первом запуске конфиг содержит закомментированные примеры. Полное описание — в [документации по конфигурации](configuration.md).

## Обновление

Blazar сам проверяет GitHub Releases при запуске и каждые 3 часа. Если бинарник установлен в `~/.local/bin`, кнопка «Установить и перезапустить» в «Настройки → Обновления» заменит файл и перезапустит приложение. Конфигурация и настройки сохраняются.

Если Blazar установлен в `/usr/local/bin` или `/opt`, автоматическая замена может быть недоступна из-за прав. В этом случае обновите бинарник вручную или ставьте Blazar в пользовательский каталог. Подробнее — [docs/updates.md](updates.md).

## Удаление

```bash
rm -f ~/.local/bin/blazar
rm -f ~/.local/share/applications/blazar.desktop
rm -f ~/.local/share/icons/hicolor/scalable/apps/blazar.svg
```

Конфиг, пароли, история и записи остаются, пока вы не удалите:

```bash
rm -rf ~/.config/blazar ~/.local/share/blazar
```

Если заданы `BLAZAR_CONFIG_DIR` или `BLAZAR_DATA_DIR`, удалите каталоги из этих переменных.
