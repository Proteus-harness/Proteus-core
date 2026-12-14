# Proteus Core

<img src="https://raw.githubusercontent.com/Proteus-harness/Proteus-desktop/main/assets/proteus-logo.svg" width="112" height="112" alt="Логотип Proteus">

Proteus — конструктор ИИ-агентов на Rust. В профиле можно заменить модель,
порядок выполнения задачи, инструменты, правила доступа или хранилище чатов.
Core читает профиль, запускает модули отдельными процессами, проверяет
разрешения и ведёт историю. Здесь же находятся CLI, сервер для клиентов
и публичные контракты модулей.

Для работы в окне начните с [Proteus Desktop](https://github.com/Proteus-harness/Proteus-desktop).
Для своего агента посмотрите [готовый профиль](configs/config.toml)
и [справочник настроек](docs/guides/configuration.md).

## Установка CLI

Для Linux x86_64 нужны Git, [Rust](rust-toolchain.toml), Python 3.11+,
компилятор C, LLD и ripgrep. Установщик готовит также Pi и OpenCode,
поэтому нужны Node.js 22.19.0+ и npm в `PATH`.

```bash
git clone https://github.com/Proteus-harness/Proteus-core.git
cd Proteus-core
./install.sh
export PATH="$HOME/.local/bin:$PATH"
proteus --config examples/configs/proteus.example.toml "Покажи пример ответа"
```

Ответ `Fake final answer.` означает, что Core запустил модули и получил ответ
тестовой модели. Ключ API для этой проверки не нужен.
Есть и [вариант без установки и Node.js](docs/guides/cli-build.md).

Установщик берёт [модули](https://github.com/Proteus-harness/Proteus-modules)
из `PROTEUS_MODULES_SOURCE`, затем из соседней папки `../Proteus-modules`.
Если оба источника отсутствуют, он скачивает ревизию из [repositories.json](repositories.json).
Готовая сборка доступна через `~/.proteus/current`. Именованные профили в
`~/.config/Proteus-harness/configs/` при повторной установке сохраняются.
[Совместимость версий](docs/compatibility.md) · [Перенос настроек](docs/guides/second-pc-bootstrap.md).

## Выбор модели и запуск

В основном профиле выбрана GPT-6.3 Astra через подписку ChatGPT. Для файлов
агент использует Bash. Он может [управлять рабочим контекстом](docs/guides/configuration.md#рабочий-контекст)
и возвращаться к результатам из прошлых чатов этого проекта.

```bash
proteus-model-pack-module auth openai_codex login
cd /path/to/project
proteus "Расскажи о структуре проекта"
```

Для [OpenCode Go](docs/guides/configuration.md#opencode-go) выберите модель
`cheap` в основном профиле или один из профилей `codex`, `pi`, `opencode`.
У `codex-subscription` свои инструкции и инструменты Codex.

Без текста запроса `proteus` открывает построчный чат. Для `proteus tui`
нужен [отдельный терминальный клиент](docs/guides/terminal.md).
В Linux-сборке Desktop он уже есть. Команда `proteus tui -c` продолжает
последний чат проекта.

```bash
proteus --config codex inspect plan                 # Состав профиля без запуска модулей
proteus --config codex doctor                       # Диагностика
proteus --config codex modules list                 # Подключённые модули
proteus --config codex tools list                   # Доступные инструменты
proteus --config codex inspect topology --format map
proteus --config codex server acp                   # Подключение редактора
```

По умолчанию программы из профиля работают с правами пользователя.
Проверяйте команды запуска чужих модулей. [Ограничения под Linux](docs/guides/security-and-policy.md#ограниченный-запуск-components-под-linux)
включаются для отдельных процессов.

## Свой модуль

Слот описывает, какие данные Core передаёт модулю и какой результат ждёт.
Например, поиск можно вызвать как инструмент `tool` или подключить как
`context_provider`, чтобы добавлять данные перед обращением к модели.
Один процесс может реализовать оба слота.

- [Поиск на Python](examples/modules/search-process/README.md) и [профиль для запуска](examples/configs/proteus.process-search.example.toml).
- [Модуль на Rust](examples/modules/rust-tool/README.md) и [справка по SDK](docs/guides/rust-module-sdk.md).
- [Каталог слотов](docs/architecture/modules.md) и [протокол обмена](docs/architecture/process-module-architecture.md).

## Локальная сборка с Forge

Для сборки только Core достаточно `cargo build --locked --release -p proteus-core`.
Для экспериментов с Forge используйте `./scripts/with-forge cargo build --locked --release -p proteus-core`.
[Установка Forge и проверка сборки](docs/guides/cli-build.md#сборка-с-forge).

[Вся документация](docs/README.md) · [Принципы разработки](AGENTS.md) ·
[Проверки](docs/development/testing.md) · [Безопасность](SECURITY.md) · [Лицензия MIT](LICENSE)
