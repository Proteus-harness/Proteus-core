# Proteus Harness

<img src="https://raw.githubusercontent.com/Proteus-harness/Proteus-desktop/main/assets/proteus-logo.svg" width="112" height="112" alt="Логотип Proteus">

Proteus — конструктор ИИ-агентов на Rust. Агент собирается из модулей,
подключённых к слотам: можно выбрать алгоритм выполнения задач, модель,
поиск, память, правила работы с инструментами и обработку истории.

```text
Агент → слоты → модули
```

Слот задаёт контракт поведения. Модуль реализует этот контракт и запускается
в отдельном процессе; один модуль может обслуживать несколько слотов.
Core отвечает за сборку, выполнение запросов, разрешения и сохранение истории.
Модули можно писать на любом языке, поддерживающем общий протокол обмена.

Для Rust доступен experimental
[SDK процессных модулей](docs/guides/rust-module-sdk.md) и
[самостоятельный tool starter](examples/modules/rust-tool/README.md).
SDK не требует зависимости от Core runtime или reference implementations.

Поставляются готовые профили и примеры модулей. Один из рабочих примеров —
сборка с циклом выполнения задач, близким к Codex. Собственные алгоритмы
и сочетания модулей — основное назначение Proteus.

Основная experimental-сборка владельца хранится в [самодостаточном config.toml](configs/config.toml):
все слоты, подключения процессов, модель, policy и read-only роль explore описаны в нём,
включая тексты инструкций. Запуск:
`proteus --config /path/to/config.toml --cwd /path/to/project`.
Фрагменты и отдельные role configs для этого варианта не нужны;
[формат и перенос](docs/guides/configuration.md#самодостаточный-конфиг-агента).
Профили Pi и OpenCode также поставляются одним файлом и используют тот же
Go preset `cheap`, сохраняя собственные workflow/tools/prompts/compaction.
`codex`, `pi` и `opencode` — отдельные reference-сборки; изменения default
не меняют их состав. Сейчас default использует Codex-shaped slots.
Для coding-делегирования с отдельным worktree выбирайте `codex-task`.

Развитие идёт через существующие слоты и замену их реализаций. Workflow уже
может работать без чата и модели. Публичного входа произвольной предметной
задачи с сохранением её исхода пока нет. Более общее устройство вводится под
конкретную потребность; задел и ограничения описаны в
[execution-runtime.md](docs/architecture/execution-runtime.md).

Текущая поставка — `0.1.0-alpha.3`, experimental. Версия фиксирует исходники
и состав поставки; форматы конфигурации, API, SDK и истории могут меняться
между alpha-выпусками. Подробное состояние и ограничения
собраны в [scope.md](docs/product/scope.md).

Карточка инструмента субагента копирует только сохраняемый UTF-8-префикс
результата: обрезка уже выделенной полной строки оставляла её большую capacity.
Исправление перенесено из [PR #78](https://github.com/Qweasd123tg/proteus-modules-dot/pull/78)
репозитория `proteus-modules-dot`, ревизия
`450238e59688980180b22154706e1543f24c84df`. Это ограничивает дополнительную
копию карточки, не размер полного результата в канонической истории.

## Возможности

- **Изображения во входе:** текст и фотографии в одном сообщении, миниатюры
  в приложении и сохранение вложений вместе с сессией. Модель должна явно
  поддерживать изображения; см. [вход с изображениями](docs/guides/images.md).
- **Сборка агента из модулей:** выполнение задач, модель, поиск, память,
  контекст, правила разрешений, изменение файлов и сжатие истории.
- **Работа с моделями:** OpenAI, совместимые API, Anthropic и подключение
  подписки ChatGPT через OAuth; для локальных примеров есть `fake`.
- **Инструменты и обработчики:** единые проверки разрешений, выбор доступных
  инструментов и упорядоченные обработчики слота `hook`.
- **История работы:** сохранение сессий, продолжение задач, журнал событий
  и воспроизведение записанных запусков в поддерживаемых сценариях.
- **Сотрудничество агентов:** делегирование задач другим локальным экземплярам
  Proteus, сообщения и адресная отмена.
- **Основное приложение:** чат, проекты, настройки и диагностика в одном окне.
- **Расширения клиента:** значки, панели, вкладки документов и страницы
  настроек, в том числе внешние программы без пересборки приложения.
- В **терминале** доступны полноэкранный чат `proteus tui`, построчный REPL
  и разовые задачи. Редакторы могут подключаться по Agent Client Protocol (ACP).
- **Задачи без модели:** отдельные алгоритмы, например проверка проекта,
  могут выполняться без обращения к языковой модели.

## Репозитории И Запуск

| Репозиторий | Ответственность |
|---|---|
| **Proteus-core** (этот) | Ядро, публичные контракты, запуск модулей и HTTP/SSE-сервер для Desktop |
| [Proteus-modules](https://github.com/Proteus-harness/Proteus-modules) | Реализации по слотам и reference executable |
| [Proteus-desktop](https://github.com/Proteus-harness/Proteus-desktop) | Приложение GPUI и общие правила клиента |
| [Proteus-tui](https://github.com/Proteus-harness/Proteus-tui/tree/proteus) | Терминальный интерфейс OpenCode на Rust и OpenTUI для Proteus Core |
| [Proteus-desktop-extensions](https://github.com/Proteus-harness/Proteus-desktop-extensions) | Поставляемые по умолчанию процессные расширения приложения |

Для полной установки CLI на Linux x86_64 нужны Rust, Git, Python 3.11+,
компилятор C и линкер LLD. Скрипт `./install.sh` всегда готовит Pi и OpenCode,
поэтому проверяет наличие `node` и `npm` в `PATH`. Pi требует системный Node.js
22.19.0 или новее, а OpenCode запускается со своей копией Node.js. Для сборки
только Core или запуска [примера с моделью `fake`](examples/configs/proteus.example.toml)
с модулями, собранными через `--bundle` без `--node-runtimes`, Node.js и npm не нужны.

Штатным профилям нужно хранилище `conversation`. Для новой установки явно
выберем совместимую ревизию Modules, чтобы не использовать устаревшую копию:

```bash
git clone https://github.com/Proteus-harness/Proteus-core.git &&
  cd Proteus-core &&
  git clone --no-checkout https://github.com/Proteus-harness/Proteus-modules.git target/example-modules &&
  git -C target/example-modules checkout --detach a7728b7aae8f569a241da85e01edeec5c035503c &&
  PROTEUS_MODULES_SOURCE="$PWD/target/example-modules" ./install.sh
```

Установщик собирает harness и самостоятельные `proteus-<id>-module` из
Proteus-modules, затем атомарно публикует их в `~/.proteus/current`.
Команды `proteus` и `proteus-model-pack-module` устанавливаются в `~/.local/bin`;
общий `proteus-reference-module` остаётся тестовым fixture и в поставку не входит.
Исходники модулей выбираются через `repositories.json`:
сначала явный `PROTEUS_MODULES_SOURCE`, затем соседний checkout
`../Proteus-modules` или загрузка зафиксированной ревизии в
`target/sources/modules`. `CARGO_TARGET_DIR`
поддерживается. Для одной сборки harness достаточно `cargo build --release -p proteus-core`.

### Локальная сборка с Forge

[Forge v0.1.4](https://github.com/0xtlt/forge/releases/tag/v0.1.4) заменяет
бэкенд кодогенерации `rustc`, но сохраняет Cargo и `Cargo.lock`. В этом режиме
используется Rust 1.100.1. Обычные команды Cargo и CI не меняются.
Экспериментальный режим проверяется на Linux x86-64.

Из корня Core:

```sh
./scripts/with-forge cargo build --locked --release -p proteus-core
./scripts/with-forge ./scripts/test.py -p proteus-core --test cli_dispatch
./scripts/with-forge ./install.sh
```

Обёртка использует локальный пилот из `.local/forge-pilot`, если он есть.
Без него установите указанную версию по инструкции Forge в `~/.forge` и
установите Rust 1.100.1 через `rustup`. Для других путей можно передать
`FORGE_HOME`, `FORGE_CARGO` и `FORGE_RUSTC`. Результаты хранятся в
`target/forge-v0.1.4` (или в явно заданном `CARGO_TARGET_DIR`). Обёртка
поддерживает прежний пилот 0.1.3 с его каталогом `target/forge`. Forge может оставить
часть крейтов на LLVM; причины он пишет в журнал сборки.
При установке этот режим действует и на сборку модулей. Для сборки из рабочего
checkout задайте `PROTEUS_MODULES_SOURCE` абсолютным путём.
Для portable-поставки на Forge используйте
[режим сборки Desktop](https://github.com/Proteus-harness/Proteus-desktop/blob/main/BUILDING.md#сборка-с-forge).

### Запуск из терминала

```bash
proteus-model-pack-module auth openai_codex login
cd /path/to/project
proteus --config codex-subscription "Расскажи о структуре этого проекта"
```

Профили и prompts из `configs/` устанавливаются вместе с `proteus`.
Пользовательские настройки и авторизация остаются в прежних местах.
Для полноэкранного чата запустите **`proteus tui`** или `proteus --config codex tui`.
Команда использует нативный клиент `proteus-tui` из Linux-поставки. При отдельной
сборке укажите его путь через `PROTEUS_TUI_CLIENT`.
`proteus tui -c` продолжает последний чат проекта. Внутри чата `Ctrl+P` открывает
команды, `Ctrl+X`, затем `L` — историю, `Ctrl+X`, затем `M` — модели.
[Установка клиента, клавиши и очередь](docs/guides/terminal.md).
`proteus` без запроса сохраняет построчный интерактивный режим.
При разовом запросе полученный ответ печатается перед остановкой локального
app-server; ошибка его завершения сохраняет ответ в stdout и ненулевой exit code.

Приложение собирается в репозитории
[Proteus-desktop](https://github.com/Proteus-harness/Proteus-desktop#portable).
Для первой полной поставки выполните `python3 scripts/portable.py --full`.
Готовая папка включает harness, самостоятельные модули и расширения и работает
без исходных checkout. Для обновления только Desktop используйте
`python3 scripts/portable.py --no-archive`: остальные компоненты берутся из
готовой поставки `build/Proteus` или явно указанного `--base PATH`.
Выбор компонентов описан в [BUILDING.md](https://github.com/Proteus-harness/Proteus-desktop/blob/main/BUILDING.md).

Для Linux есть отдельный рабочий профиль `restricted` с частичной изоляцией:
`proteus --config restricted` или `./proteus-native /path/to/project --config restricted`
из portable. Он сохраняет подписку, tools и роли; ограничения применяются
к шести выбранным процессам, а не ко всему агенту. Нужны рабочий `/usr/bin/bwrap`,
user namespaces и явные runtime-пути. Покрытие и подготовка описаны в
[руководстве конфигурации](docs/guides/configuration.md#рабочий-linux-профиль-restricted).
Обычный запуск и профиль `codex` используют доверенную сборку с OpenCode Go;
`restricted` остаётся отдельным подписочным примером с частичной изоляцией.
Для stdio MCP ограничения включаются отдельно в `tools.mcp_servers[].sandbox`:
весь сервер получает явные filesystem/network grants, независимо от количества
его tools. Пример — в [разделе MCP](docs/guides/configuration.md#mcp).

Авторизация и собственные профили — в
[руководстве конфигурации](docs/guides/configuration.md).

## Подключение Своего Модуля

Конфигурация выбирает реализацию слота и описывает запуск предоставляющего
её модуля. Например, фрагмент подключения поиска на Python:

```toml
[modules]
context = "simple"

[tools]
enabled = ["search"]

[components.python-search]
command = "python3"
args = ["/path/to/search.py"]

[components.python-search.exports.tool.python_rg]
timeout_ms = 60000

[components.python-search.exports.context_provider.python_rg]

[components.reference-context]
command = "proteus-context-pack-module"

[components.reference-context.exports.context.simple]

[module_config.context.simple]
search_provider = "python_rg"
```

`components` содержит команды запуска, `exports` — доступные реализации
слотов. `modules` выбирает single-selection реализацию, `tools.enabled` — tools,
а настройки context — providers для автоматического чтения. Отдельных слотов
поиска, памяти и patch нет: явные действия — tools, автоматическое чтение —
context providers. Внутренние настройки
алгоритма задаются в `module_config.<slot>.<module_id>`.

Один процесс может предоставлять несколько слотов. Их вызовы управляются
Core, а разрешённые операции определяются контрактом активного слота
и условиями вызова.

Готовый [пример поиска на Python](examples/modules/search-process/README.md)
и [полный профиль](examples/configs/proteus.process-search.example.toml)
показывают подключение внешней программы. [Поиск на tgrep](examples/modules/tgrep-search/README.md)
заменяет только tool `search`, сохраняя существующие контракты.
Контракты и порядок добавления
модуля описаны в [modules.md](docs/architecture/modules.md).

## Полезные Команды

После установки:

В построчном REPL и приложении `/help` показывает общий каталог команд.
В полноэкранном терминале нажмите `Ctrl+P` или наберите `/`. В каталог Core
входят `/status`, `/history`, `/clear`, `/usage`, `/model`, `/mode`, команды
модулей и профиля. В приложении `/` открывает
подсказки; `//текст` отправляет буквальный `/текст` агенту.
[Семантика и настройка](docs/guides/runtime-and-events.md#slash-команды).

```bash
# Проверить настройки и команды запуска
proteus --config codex doctor

# Посмотреть доступные модули и инструменты
proteus --config codex modules list
proteus --config codex tools list

# Посмотреть выбранную сборку до запуска модулей
proteus --config codex inspect plan

# Посмотреть схему подключений
proteus --config codex inspect topology --format map

# Подключить агент к редактору по ACP
proteus --config codex server acp
```

### Запуск из исходников без установки

[Пример с локальной моделью `fake`](examples/configs/proteus.example.toml)
задаёт команды восьми отдельных модулей, включая хранилище `conversation`.
Ключ API не нужен. Для сборки нужны Rust, Git, Python 3.11+ и компилятор C.
На Linux x86_64 также нужен линкер LLD.

Из корня Core один раз получите совместимую версию модулей в новую папку:

```bash
git clone --no-checkout https://github.com/Proteus-harness/Proteus-modules.git target/example-modules &&
  git -C target/example-modules checkout --detach a7728b7aae8f569a241da85e01edeec5c035503c
```

Соберите Core и комплект модулей. Если у вас уже есть исходники Modules
этой ревизии, пропустите клонирование и подставьте их путь в `PROTEUS_MODULES_SOURCE`.

```bash
cargo build --locked -p proteus-core --bin proteus --target-dir target &&
  PROTEUS_MODULES_SOURCE="$PWD/target/example-modules" \
    python3 scripts/build_module.py --bundle target/example-runtime &&
  PATH="$PWD/target/example-runtime/bin:$PATH" \
    ./target/debug/proteus --config examples/configs/proteus.example.toml "Покажи пример ответа"
```

В ответе ищите `Fake final answer.`

Без `--bundle` команда `python3 scripts/build_module.py --target-dir target`
собирает только `proteus-reference-module` для [тестов](docs/development/testing.md).
Он не заменяет модули из примера.

### Тестовые Длинные Чаты

Генератор создаёт отдельную синтетическую сессию в указанной папке рабочего
проекта, не вызывая модель и инструменты. Сообщения имеют разную высоту,
последний ответ содержит блок кода на 1000 строк. Каждый запуск создаёт новый
чат; существующие сессии не меняются:

```bash
cargo run --locked --release -p proteus-core --example native_scroll_fixture -- \
  "$HOME/.config/Proteus-harness" /absolute/workspace 5000
```

Для большого чата укажите `50000`. Запись идёт порциями по 1000 сообщений,
после неё генератор полностью сверяет сохранённую историю. Для проверки
короткого свёрнутого хвоста используйте `216 --folded-tail`: последние
100 canonical сообщений превращаются в 50 строк инструментов, сворачиваемых
клиентом в один заголовок. Счётчик строк интерфейса отличается от canonical.

Для проверки параметров инструментов и встроенного diff используйте
`12 --tool-details` (минимум 12 canonical сообщений). Этот режим содержит
два `exec_command` с разными `cmd`, `cwd`, `timeout`, длинный многострочный
параметр, неизвестный инструмент с вложенным Unicode JSON и `apply_patch`
с двумя файлами и 176 строками patch. Три вводных сообщения идут перед
четырьмя вызовами: они образуют одну цепочку с повторяющимся `exec_command ×2`.
`ROWS` остаётся точным:
большее значение добавляет текстовые сообщения перед этими примерами.
Вызовы и результаты только записываются в canonical history; команды и patch
не исполняются. `effective_args` этот fixture не имитирует: это отдельный
runtime-факт исполнения, отсутствующий в canonical сообщениях.

```bash
cargo run --locked --release -p proteus-core --example native_scroll_fixture -- \
  "$PWD/target/verification/tool-details/config" \
  "$PWD/target/verification/tool-details/workspace" 12 --tool-details
```

Для произвольного синтетического ответа используйте `2 --content FILE.md`:
последнее сообщение ассистента берётся побайтно из UTF-8 файла, остальные
строки сохраняют обычный корпус разной высоты. Это позволяет держать native
Markdown/Mermaid/JSON fixtures рядом с клиентом и не редактировать journal вручную.
Все режимы сверяют сохранённую историю с исходными typed сообщениями.

## Структура Репозитория

| Каталог | Содержимое |
|---|---|
| `crates/` | Core, контракты модулей, протокол обмена и управление процессами |
| `configs/` | Профили, их общие фрагменты и инструкции |
| `examples/` | Примеры конфигурации, внешних модулей и сервера MCP |
| `docs/` | Руководства, архитектура и описание проекта |

## Документация

- [Замысел проекта](docs/product/spec.md), [текущее состояние](docs/product/scope.md)
  и [план развития](docs/product/roadmap.md).
- [Настройка моделей и профилей](docs/guides/configuration.md).
- [Приложение и расширения клиента](https://github.com/Proteus-harness/Proteus-desktop/blob/main/README.md).
- [Слоты и модули](docs/architecture/modules.md),
  [архитектура](docs/architecture/architecture.md) и
  [протокол модулей](docs/architecture/process-module-architecture.md).
- [Инструменты и разрешения](docs/guides/security-and-policy.md).
- [История, события и подключение к редакторам](docs/guides/runtime-and-events.md).
- [Разработка и выбор проверок](docs/development/testing.md).

Полный [указатель документации](docs/README.md) помогает найти нужную тему.
Правила работы с кодом — в [AGENTS.md](AGENTS.md).
