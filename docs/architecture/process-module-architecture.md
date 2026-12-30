# Процессные Модули И Их Контракты

Компонент — процесс, запущенный по записи `components.<id>`. Все его exports делят
жизненный цикл. Запрос указывает конкретный export парой `slot/module_id`.

| Версия | Что определяет |
|---|---|
| Component Runtime | Совместную работу exports в одном процессе, вложенные вызовы и общий перезапуск |
| Wire v1 | Формат сообщений JSON-RPC, адресацию и идентификаторы запросов в каждом направлении |
| Версия контракта слота | Данные, методы, обратные вызовы и способ выбора реализаций |

Точка подключения — `proteus-module-protocol::v1::ComponentBroker`. Он принимает wire v1.
[Обмен при запуске](#strict-multi-export-handshake) и [пример подключения модуля](modules.md#как-подключить-модуль).

## Главный Инвариант

Допустимые обращения к Core задают слот и контекст текущего вызова. Например, если
процесс предоставляет и инструмент, и workflow, при исполнении инструмента ему доступны
только методы слота `tool`. Код и внутренние данные процесса могут быть общими.
[Таблица прав по слотам](#authority-table).

## Слои Runtime

```text
AppConfig.components
  -> ModuleCatalog
  -> ProcessComponentLauncher (один на component)
  -> ProcessExportConfig / slot-specific adapter (один на export)
  -> ProcessExportClient
  -> Arc<ComponentBroker> (общий для workspace)
  -> ProcessTransport (frame reader + bounded writer + lifecycle)
  -> module stdin/stdout
```

- `proteus-process-host` знает child lifecycle, OS launch policy, framing и
  protocol-neutral duplex transport; slot, module id, callbacks и authority в
  нём отсутствуют.
- `proteus-module-protocol` знает component handshake, exact export set,
  authority, bidirectional RPC, cancel и terminal states, но не зависит от
  `proteus-core`.
- `proteus-core::process_adapters` переводит canonical slot traits в wire DTO
  и привязывает invocation-scoped callbacks к runtime.
- Процессный модуль реализует wire напрямую на любом языке или использует свои
  helpers.

`ProcessComponentLauncher` кэширует один broker на canonical workspace.
Поэтому два adapters одного component не запускают два одинаковых child
process. Другой workspace получает отдельный broker: относительный `cwd` и
module semantics не протекают между репозиториями. После сборки runtime
Core освобождает broker компонента, который понадобился только для discovery
отключённых инструментов. Описания инструментов остаются в каталоге, а запрос
схемы настроек при необходимости снова запускает компонент. Если тот же
компонент обслуживает выбранный slot или включённый инструмент, его broker
продолжает работать.

Параметр `components.<id>.release_when_idle = true` разрешает остановить
процесс компонента между обращениями. Дочерний stdio-сервер освобождает его
после ответа субагента. В HTTP-сессии, включая обычный чат Desktop, Core ждёт
15 секунд непрерывного простоя после работы. При первом открытии сохранённого
чата через HTTP Core сразу освобождает разрешённые процессы после сборки
сессии: для чтения истории их держать не нужно. Повторное открытие уже
живой сессии не сокращает срок. Новый ход, команда или отдельный вызов
инструмента начинает отсчёт заново после своего завершения. Broker и
привязки exports остаются в Core. Следующий вызов запускает новый процесс,
заново проверяет handshake и передаёт обычный запрос. Параметр по умолчанию
выключен. Включайте его только если все exports этого executable могут
продолжить работу без данных предыдущего процесса. При замене команды или
добавлении export проверьте это условие снова. Например, процесс, который
владеет живым терминалом, должен оставаться запущенным между ходами. Для
компонентов с export `session_storage` Core отклоняет этот параметр со
значением `true`: открытый снимок может принадлежать процессу хранилища
и оставаться доступным после завершения хода.

Для компонента с одними экспортами `model` параметр `http_model_idle_ms`
отдельно задаёт срок хранения процесса после хода в HTTP-сессии.
При первой проверке после 15 секунд простоя Core освобождает обычные
компоненты и модель сеанса, открытого только для чтения. После хода Core
оставляет модель до её срока, чтобы сохранить активное соединение между
запросами. Один таймер сессии отслеживает 15 секунд от последней
активности и срок модели от завершения последнего хода или команды.
Чтение квоты или каталога обновляет только первый срок. При смене периода результаты старого таймера теряют силу.
Сам процесс завершается только если у брокера нет запросов и callbacks.
Политика хранения оставляет прежней привязку сохранённого выбора модели.

`http_model_warm_limit` ограничивает только число простаивающих процессов
с `http_model_idle_ms` в одном HTTP-сервере. Учитывается выбранный экспорт
модели с тем же ключом исполнения, что и у каталога моделей: рабочий каталог,
компонент, окружение и настройки подключения. Разные лимиты при обновлении
профиля независимы. Если ключ вычислить нельзя, действует обычный срок.
Когда лимит включён, процессы других подключений, запущенные только для
чтения каталога, не претендуют на резерв после первого срока простоя.

Места занимают чаты с самыми поздними завершениями ходов или команд,
а не с самыми свежими запросами квоты. Вытеснение будит обработчик таймера
самого чата. Он заново проверяет период простоя под блокировкой приёма
запросов и просит брокер остановиться, только если тот свободен. Никто не
получает брокер, соединение или историю другого чата. Дочерние stdio-сессии
субагентов и работающие запросы не участвуют в распределении мест.

## Config И Identity

Launch задаётся один раз, exports — вложенной картой:

```toml
[components.reference-capabilities]
command = "proteus-reference-module"
args = []
cwd = "."
env_allowlist = ["OPTIONAL_TOKEN"]
env = { MODE = "local" }
handshake_timeout_ms = 30000
description = "Reference capability component"

[components.reference-capabilities.exports.tool.rg_search]
timeout_ms = 30000

[components.reference-capabilities.exports.context_provider.rg_search]

[components.reference-capabilities.exports.context_provider.skills]

[components.reference-capabilities.exports.tool."reference.tools"]

[components.reference-capabilities.exports.context.simple]

[module_config.context.simple]
search_provider = "rg_search"
max_search_results = 10
```

Разделение намеренное:

- `components.<component_id>` — host-owned executable и shared lifecycle;
- `exports.<slot>.<module_id>` — exact export identity и его timeout/description;
- `module_config.<slot>.<module_id>` — opaque object реализации;
- `[modules]` — выбор `module_id` для `select_one` slot; `hooks` — явный ordered список exports.

Пример выбора:

```toml
[modules]
context = "simple"

[tools]
enabled = ["search"]
```

`components` — map, поэтому config include/overlay может рекурсивно добавить
один export, не повторяя весь descriptor array. Duplicate `slot/module_id`
между любыми components, пустой component, неизвестный slot, не-object config,
unknown field и выбранный id без exact export являются build errors.

`component_id` задаёт topology и failure domain, но не priority, default
status или authority. Reference components — обычные явно выбранные образцы.

## OS Launch Policy

`components.<id>.sandbox` ограничивает OS-права всего child process отдельно
от slot-owned callback authority. Отсутствие поля означает `trusted`: процесс
работает с правами владельца. Opt-in `restricted` поддержан под Linux через
`/usr/bin/bwrap` и допускает ровно один configured export. Это проверяется
Core при validation; runtime не объединяет OS-grants нескольких exports.

Core передаёт process host strict launch spec: `read_only`, `read_write`,
`network` и `read_executable` (оба `false` по умолчанию). Пути разрешаются от
workspace; roots должны существовать, а `cwd` — покрываться grant. Process host создаёт отдельный root
с явными grants, `/proc`, `/dev` и временным `/tmp`; корень read-only.
Запись в host filesystem доступна через явные writable roots, private `/tmp` —
для временных данных; `/proc` и `/dev` сохраняют служебную семантику. Executable, runtime,
script/imports и workspace не монтируются автоматически. Только явный
`read_executable = true` разрешает host однократно выбрать executable по child
`PATH` и canonical `cwd`, закрепить inode и добавить read-only file mount.
Backend запускает выбранный абсолютный путь без повторного PATH lookup. Parent
directory, libraries, интерпретатор и resources не выводятся из executable.
Конечный symlink под явным read-only directory grant обрабатывается для ELF
через pinned canonical target с исходным логическим `argv[0]`; shebang script
в таком положении отклоняется. Для обычного destination и file-only grant
сохраняется логический путь. При `read_executable = true` host использует
canonical `cwd`; без pinning сохраняется configured логический путь.
Внутренний mount может вложиться в read-only grant, но любое пересечение с
writable source/destination запрещено; общая проверка пользовательских grants
не ослабляется. Pin inode не даёт immutable content snapshot. Environment очищается
до старта backend, worker получает только минимальный `PATH`, allowlist и
literal env. Ошибка setup или недоступный backend не допускают trusted fallback.

`network = false` отделяет IP-сеть от host. `true` разрешает host network
целиком; Unix sockets в разрешённых деревьях не фильтруются этим флагом.
Policy slot и `host.*` callbacks сохраняют прежнюю семантику: разрешённый
callback может выполнить host effect вне прямых OS-grants child. Launcher
ограничивает generation, а не OS-права отдельного invocation. Stdio MCP
использует тот же launcher при явном `tools.mcp_servers[].sandbox`: remote
tools сервера делят OS-права одной generation; требование одного component
export к ним не относится. MCP cancel/timeout завершает generation; component targeted cancel
сохраняет cooperative broker semantics. LSP, peers и Desktop extensions
сохраняют отдельные launch paths. Sandbox `shell-tool` не меняется.
Форма config и пример — в
[configuration.md](../guides/configuration.md#ограниченный-запуск-под-linux);
границы — в
[security-and-policy.md](../guides/security-and-policy.md#ограниченный-запуск-components-под-linux).

## Composition

```text
composition(slot contract) = select_one | ordered_many
```

Правило выбора хранится в таблице прав протокола и подтверждается отдельно для
каждого export при handshake. Для каждого слота оно приведено в
[таблице контрактов](modules.md#слоты-и-их-выбор).

Модуль не может изменить cardinality, сделать свой `module_id` особым или
объявить новый slot. Это изменение host contract.

## Типизированное семейство с одним методом

Для отдельного запроса и ответа хост может подключить
`proteus_module_protocol::UnaryProcessFamily`. Владелец контракта задаёт
типы запроса и ответа и один `UnaryProcessContract` со слотом, версией и методом.
Компонент, обслуживаемый через `proteus_module_sdk::run_unary_family`,
принимает один export с композицией `select_one` без обратных вызовов.
Фабрика проверяет ID реализации и конфигурацию при инициализации. Параллельные
вызовы могут использовать один обработчик. Отмена управляет ответом протокола,
сам синхронный обработчик не получает сигнала о прерывании.

Профиль выбирает реализацию из допущенного хостом семейства. Само объявление
export в профиле не создаёт контракт. Обычный запуск SDK сохраняет прежний
набор доступных слотов.

Если приложение добавляет своё семейство, оно передаёт один и тот же
доверенный набор дескрипторов в `AppConfig::load_with_unary_families`
и `ModuleCatalog::from_config_with_unary_families`. Запрещены повтор одного
слота и замена штатного или приватного контракта. План показывает фактически
допущенные методы и версию. `RuntimeRegistry::bind_unary_family` сверяет весь
контракт с типом клиента. Клиент связан с реестром выбранного поколения,
а отмена относится к отдельному вызову. Открытие истории использует то же
хранилище из переданного каталога и не запускает другие семейства.

Типы `ModelCapabilities` и `HostedToolKind` определены в
`proteus-model-contracts` и доступны также из `proteus-contracts`.
Для представления описаний инструментов у модели используйте
`CanonicalModelRequest::tool_definitions()`. Он возвращает заимствованные
поля по порядку без копирования описаний и без изменения формата Model/v1.

## Strict Multi-Export Handshake

Первое сообщение freshly spawned component — `initialize`. Host передаёт
полный набор bindings и opaque config каждого export:

```json
{
  "jsonrpc": "2.0",
  "id": "h:1:0",
  "method": "initialize",
  "params": {
    "protocol_version": "proteus.component/v1",
    "component_id": "reference-capabilities",
    "exports": [
      {
        "slot": "context_provider",
        "module_id": "rg_search",
        "contract_version": "v1",
        "composition": "ordered_many",
        "module_config": {},
        "host_features": []
      },
      {
        "slot": "tool",
        "module_id": "reference.tools",
        "contract_version": "v1",
        "composition": "ordered_many",
        "module_config": {},
        "host_features": []
      }
    ]
  }
}
```

Модуль подтверждает тот же exact set:

```json
{
  "jsonrpc": "2.0",
  "id": "h:1:0",
  "result": {
    "protocol_version": "proteus.component/v1",
    "component_id": "reference-capabilities",
    "exports": [
      {
        "slot": "context_provider",
        "module_id": "rg_search",
        "contract_version": "v1",
        "composition": "ordered_many",
        "module_features": [],
        "config_schema": { "fields": [] }
      },
      {
        "slot": "tool",
        "module_id": "reference.tools",
        "contract_version": "v1",
        "composition": "ordered_many",
        "module_features": [],
        "config_schema": null
      }
    ]
  }
}
```

Порядок exports не несёт смысла, набор должен совпасть точно. Missing, extra
или duplicate export, несовпадение component id/version/composition,
unoffered feature и unknown fields закрывают snapshot build до первого turn.
Handshake имеет отдельный timeout. Stdout содержит только compact
newline-delimited JSON-RPC; stderr дренируется отдельно.

### Описание Конфигурации Export

Поле `config_schema` обязательно в manifest каждого export. `null` явно
означает, что implementation не предоставляет описание; `{ "fields": [] }`
означает отсутствие настраиваемых параметров. Другой reader прежнего manifest
не поддерживается. Формат принадлежит общей process metadata boundary и не
добавляет module methods или callbacks.

`ModuleConfigSchema.fields` — упорядоченный список `ConfigField`:

```json
{
  "fields": [{
    "key": "enabled",
    "title": "Включено",
    "description": "Использовать эту возможность.",
    "value": { "type": "boolean" },
    "default": true,
    "required": false,
    "advanced": false,
    "unit": null
  }]
}
```

Основные поля `ConfigField` присутствуют; `default: null` означает отсутствие
явного default. `value.type` принимает `boolean`, `integer` (nullable
`minimum`/`maximum`), `number`, `string` (флаги `multiline`/`secret`), `enum`
(`options: [{value, title}]`), `array` (`items`), `object` (`fields`) и `json`.
Enum сохраняет тип исходного scalar value. Допускается до 16 уровней вложения.
Пустые/повторные keys, пустые/повторные enum options, неизвестные формы,
перевёрнутые диапазоны и defaults неверного типа отклоняются при handshake.

Необязательное `section: { "id": "network", "title": "Сеть", "description": "…" }`
объединяет соседние поля по смыслу. Без секции поле не содержит этот ключ.
`id` и `title` непустые; поля одной секции среди siblings повторяют одинаковую
metadata, иначе handshake отклоняется. Вложенные объекты имеют собственный scope.
Секция задаёт только представление: она не добавляет JSON nesting или сегмент
пути настройки. Порядок секций определяется первым появлением, порядок полей
внутри сохраняется. Полностью advanced-секцию клиент может сворачивать под её
названием, а в смешанной секции показывать дополнительные поля локально.

Broker сохраняет валидированный manifest текущего поколения; чтение metadata
не исполняет invocation. Config Builder получает описания через те же launchers
и brokers; initialization не даёт дополнительных прав и не меняет selection.
Описание задаёт представление, но не заменяет config validation implementation.

Bootstrap `list` и `invoke` tool export имеют разные бюджеты. По умолчанию list
ограничен 30 секундами, а invoke наследует `ToolSpec.timeout_ms` конкретного tool
(без него — 30 секунд) с запасом 1 секунду для settlement внешнего tool timeout.
Явный export timeout переопределяет protocol budget; nested invocation также
ограничена parent deadline. Все specs одного export используют тот же broker
и общий lifecycle, включая tools с разными timeout.

## Invocation Routing

JSON-RPC method остаётся методом slot contract, а `params` получает target
обёртку:

```json
{
  "jsonrpc": "2.0",
  "id": "h:1:7",
   "method": "provide",
  "params": {
    "export": { "slot": "context_provider", "module_id": "rg_search" },
    "lineage": {
      "root_invocation_id": "h:1:7",
      "parent_invocation_id": null,
      "depth": 0
    },
    "params": {
      "input": {
        "provider_id": "rg_search", "task": { "text": "needle", "cwd": "." },
        "metadata": { "text": "needle", "cwd": ".", "max_results": 10,
                      "use_case": "context", "starts_with": [], "ends_with": [] }
      },
      "attribution": { "execution_id": "00000000-0000-0000-0000-000000000001", "agent": null },
      "skills": { "disabled": [], "packages": [] }
    }
  }
}
```

Host сначала проверяет, что target входит в binding component, затем берёт
authority этого export и проверяет method. Callback dispatcher существует
только во время этого invocation: persistent component не может повторно
использовать context прошлого turn.

Callback request использует module wire id `m:<generation>:<sequence>` и
оборачивает payload в `{ "invocation_id": "h:...", "params": ... }`. Это
привязывает callback к активному parent invocation; module не может выбрать
authority по собственному `module_id`.

Во время ожидания допустимы:

- ровно один terminal response с matching id; responses разных invocation
  могут приходить не по порядку;
- `host.*` requests, разрешённые активному export;
- bounded `module.progress` / `module.activity` notifications;
- после cancel — cooperative terminal response либо generation reset по
  истечении grace period.

Unknown/reused/wrong-generation id, malformed envelope, forbidden callback,
invalid DTO и превышение limits являются fail-closed protocol errors.

### Грамматика Wire ID

ID имеет ровно три сегмента: `h:<generation>:<sequence>` для host и
`m:<generation>:<sequence>` для module. Числа — канонические десятичные `u64`:
без знака, пробелов и ведущих нулей, кроме самого `0`.

Rust host и модуль используют один
`proteus_module_protocol::v1::parse_wire_id`, возвращающий `WireId` с
`WireDirection`, generation и sequence. Parser сначала проверяет направление
и число сегментов, затем числовые значения. Так же выбирается диагностика,
если ID повреждён сразу несколькими способами.

Ноль допустим при разборе синтаксиса: initialize использует sequence zero.
Проверки ожидаемой стороны, текущей generation, допустимости нуля в конкретной
фазе и связи с активным invocation/lineage остаются у host или модуля.
Общий parser не принимает решений о routing, authority или lifecycle.

### Форма JSON-RPC Envelope

Rust host и модуль используют один
`proteus_module_protocol::v1::parse_component_frame`. Он возвращает
`ComponentFrame` и принимает только object с `jsonrpc: "2.0"`:

- request: ровно `jsonrpc`, строковый `id`, `method`, `params`;
- notification: ровно `jsonrpc`, `method`, `params`;
- success response: ровно `jsonrpc`, строковый `id`, `result`;
- error response: ровно `jsonrpc`, строковый `id`, `error` с typed
  `ProcessModuleRpcError`.

Неизвестные или отсутствующие поля и неоднозначные сочетания request/response
отвергаются. `method` обязан быть строкой, которая не пуста после `trim`;
проверка не изменяет само имя. Пустые имена отвергаются при разборе кадра на
обеих сторонах. `params` и `result` остаются opaque JSON: явный `null`
допустим для envelope и отличается от отсутствующего поля. Typed payload
валидируется отдельно по slot contract.

Разбор envelope не проверяет грамматику или роль ID, права метода,
порядок handshake, активность invocation и lifecycle. Эти проверки выполняются
в соответствующей фазе host или модуль после разбора общей формы кадра.

## Authority Table

| Slot | Contract | Module methods | Host callbacks |
|---|---|---|---|
| session_storage | v1 | `execute` | — |
| aggregate | v1 | `aggregate.calculate` | — |
| agent_coordination | v1 | `schedule_tasks` | — |
| domain_observer | v1 | `observe` | — |
| hook | v1 | `hook.invoke` | `host.model.complete`, `host.model.estimate_input`, `host.tools.execute` (по фазе invocation) |
| policy | v1 | `evaluate`, `evaluate_visibility` | — |
| context provider | v1 | `provide`, `catalog` | — |
| tool | v1 | `list`, `invoke`, optional `terminal` | `host.model.complete`, `host.tools.execute`, `host.conversation.read`, `host.conversation.snapshot` |
| context | v1 | `build` | `host.context.provide` |
| model | v1 | `describe`, `stream`, optional `catalog`, `quota`, `estimate_input` | `host.model.emit` (acknowledged canonical events) |
| workflow | v1 | `run` | runtime status, context, model, context preparation, history checkpoint, tool visibility/selection/execution, events |

Canonical source:
`crates/proteus-contracts/src/standard_process_authority.rs`. Изменение таблицы требует
DTO, adapter, protocol/conformance и swap evidence в одном commit.

Общие model/tool callbacks для hooks/tools и подготовка рабочей истории
описаны в [hook-tool-operations.md](hook-tool-operations.md). Отдельный
compactor slot/export удалён; стратегия выбирается hook export.

`tool/v1` возвращает из `list` definitions
`{ spec: ToolSpec, model_visible: boolean, user_command: ToolUserCommand | null }`.
Все поля обязательны, включая явный nullable `user_command`; bare ToolSpec и
старые versions не принимаются. `ToolUserCommand` содержит `name`, `description`
и подсказку `arguments`. Root name начинается с lowercase буквы и содержит только
`a-z`, `0-9`, `-`; дубли отклоняются. Tool должен принимать object
`{ arguments: string }`; registry проверяет этот binding. Команда появляется
только у enabled tool. `model_visible: false` исключает tool из model catalog;
повторная validation отклоняет попытку передать его модели, включая hook edits.
Invocation shape и ToolSpec provider boundary не меняются. Новый slot не нужен:
пользовательская команда проходит обычный tool execution path.

Оба read-only callbacks принимают пустой object без session/thread selectors:

- `host.conversation.read` возвращает snapshot текущего разговора и id
  единственного checkpointed assistant message с активным call id. Workflow может
  изменить execution args явным binding; source identity определяется call id.
- `host.conversation.snapshot` возвращает `{ session_id, conversation }` из
  активного invocation binding, без требования assistant call. Это подходит
  разговорной пользовательской операции вне Turn, но не делает conversation
  обязательной для обычного detached tool.

Прямые history writes отсутствуют; model/tool callbacks используют общий
auxiliary path с invocation-bound owner. Для conversation reads отсутствие
bound conversation/session, требуемого checkpoint или однозначной source
identity даёт явную ошибку; эти данные не обязательны model/tool callbacks.
Отмена прекращает разрешённую дочернюю работу. Обычные detached tools работают без history/model; одинаковые callback
права действуют для всех implementations, не объединяются с правами других exports.

`ToolSpec` содержит обязательный boolean `supports_parallel_tool_calls`,
независимый от `safety`. Он проходит через tool list, policy, selection hooks,
canonical model request, workflow/preparation hooks, journal schema v21 и config
snapshot v8. Rust
constructor задаёт `false`, модуль обязан передать поле в JSON явно. Selector
сохраняет зарегистрированное значение; несовпадение отклоняется. Старые
версии этих contracts и ToolSpec без поля не принимаются. Wire остаётся v1;
параллельность вызовов не меняет composition slot-а и его host authority.

`workflow/v1` принимает `runtime.permission_mode = "full_access"` как отдельное
авторазрешение вызовов с сохранением явных policy denials и независимых sandbox
ограничений. Прежний `auto` не меняет смысл. Модули с типизированным runtime
должны использовать текущий контракт.

`workflow/v1` возвращает из `host.tools.select` строгий
`ToolSelectionSnapshot { output, candidates }`. `output` — проверенный результат
selection hooks, `candidates` — созданные host пары `name`/`safety` из того же
policy-visible набора. Workflow определяет наличие скрытых tools без второго
полного `host.tools.visible`; реальные dynamic lookup и выполнение сохраняют
актуальные проверки policy. Это согласованное изменение host и modules: прежний
`workflow/v22` отклоняется на handshake, старой формы ответа больше нет.

`workflow/v1` использует обязательный `runtime.execution_id`, явные nullable
`runtime.conversation` и `runtime.model_ref`. Conversation содержит полный
набор session/thread/turn ids; частичная attribution не принимается. Standalone
invocation передаёт `conversation: null` и может передать пустую history.
`WorkflowInvocationContext::Execution` предоставляет execution-bound model,
context и tools без создания chat identity. `Agent` добавляет события чата,
steering и history recorder. Chat events и root history checkpoints без
разговорного контекста завершаются явной ошибкой. Context preparation
работает также с частной историей без модели и root checkpoint. Tool callbacks обоих
invocation modes используют один registry/policy/approval/safety path.
Ненастроенная модель отсутствует и в wire reference, и в ExecutionContext;
`host.model.complete/stream` возвращает явную ошибку, без fake adapter.

`workflow/v1` передаёт в `runtime` непрозрачный `intent: string | null` и
эффективный `permission_mode` запуска. Семантику имени определяет выбранный
workflow; неподдерживаемое намерение должно давать явную ошибку, а не обычный
запуск с проигнорированными параметрами. Поле не расширяет authority: host
связывает policy с тем же immutable admission snapshot. `TurnOpened.intent`
записывается в journal v15 и восстанавливается при replay.

Обязательное `runtime.model_context` содержит упорядоченные типизированные
факты предыдущих root turns этого thread: `usage { total_tokens, last_tokens }`,
`context_window_exceeded { max_input_tokens }` и `history_compacted`.
Соседние usage объединяются: `total_tokens` — сумма реальных input+output
этой группы, `last_tokens` — последний ответ. Успешный summary также даёт
реальный usage; overflow учитывается только для обычного model request с
известным окном. Ошибки auxiliary preparation не становятся обычным overflow.
Core восстанавливает факты из существующих model/history records, исключая
другие threads и detached/nested executions; replay берёт префикс до выбранного
`TurnOpened`. Без session store те же факты хранятся в памяти. Очистка истории
сбрасывает их. Смена модели сама по себе не удаляет предыдущие наблюдения.
Расчёт оценок и выбор compaction принадлежат workflow/preparation hook, а не Core.
Эта поверхность не записывает синтетические значения в provider `TokenUsage`.

Обязательное `runtime.interrupted_turns` содержит нейтральные факты
`{ turn_id, after_message_id }` об отменённых root turns с сохранённой историей.
Core восстанавливает их из journal либо памяти; выбранный workflow определяет
модельное представление. Changed compaction удаляет прежние факты даже при
сохранении anchor message. Replay получает факты на начало выбранного хода.
`coding.codex_loop` представляет их request-only маркером `<turn_aborted>`
из выбранного upstream; marker не становится новым принятым вводом пользователя.

`workflow/v1` возвращает strict terminal envelope: `status = "success"` с
`result: WorkflowOutput` либо `status = "error"` с `failure: WorkflowFailure`.
Ошибка алгоритма может содержать `history: WorkflowHistoryUpdate` — завершённые
`new_messages`, optional `history_replacement` и `compactions`; `model_failure`
сохраняет типизированную модельную причину, если она известна. Это обычный result
invocation, а protocol/transport failure остаётся ошибкой broker-а.

Core сохраняет явно возвращённую историю до `TurnSettled(Error)` через тот же
validator, что и успешный output: новые сообщения имеют роли assistant/tool
либо принадлежат доставленному Core steering; replacement требует changed
compaction и точного current user message либо typed цепочки его замен
через `user_message_replacements` с новыми ids. При ошибке допустим принятый
replacement без последующего ответа. Неподтверждённый staged preparation
candidate не возвращается через terminal/failure history; потерянный ACK
не отменяет durable commit и не разрешает заменить его stale копией. Core не создаёт `AgentOutput` для ошибки.
Отсутствующий `history` означает отсутствие возвращённых данных, а не отсутствие
side effects. Потеря модуля, cancel и timeout не восстанавливают его локальное
состояние. Эта граница одинакова для всех workflow exports.

`host.history.checkpoint` принимает `WorkflowHistoryCheckpoint`: cumulative
`history: WorkflowHistoryUpdate` относительно исходного input и ordered
`tool_results: Vec<WorkflowToolResultBinding>` и обязательный nullable
`preparation_target`. Для нового preparation target содержит host-owned
execution id и revision исходного snapshot; stale target отклоняется до commit.
Binding содержит `call_id`,
обязательный `execution_call: ToolCall`, заранее выделенные `message_id` и
`part_id`. Исходный call с этим `call_id` должен ровно один раз присутствовать
в conversation history и ещё не иметь результата. `execution_call.id` совпадает
с `call_id`, но имя и аргументы операции могут отличаться: преобразование
выбирает workflow, не переписывая ответ модели. Identities уникальны;
последующее исполнение должно точно совпасть с объявленным `execution_call`.
Registry, policy, approval и safety проверяют фактически выполняемую операцию;
binding сам по себе не даёт ей дополнительных прав. Replay сравнивает полный
execution binding даже при отсутствии последующего tool request.

Core валидирует update тем же history validator, вплетает доставленный steering
и подтверждает callback после durable checkpoint через
`WorkflowCheckpointAck { history, messages, revision }`. Для bound root это
фактически принятая canonical history, включая доставленные tool results и
steering; workflow заменяет локальную принятую копию этим ответом, сохраняя
request-only context отдельно. Для частной истории ACK имеет `revision: null`
и не создаёт root checkpoint. Новое сокращение history
требует нового changed compaction. Terminal output использует тот же cumulative
формат: подтверждённый prefix повторно не добавляется. Failure может вернуть
prefix без уже записанного tool result, потерянного при передаче ответа модулю;
такой результат сохраняется. Success не может опускать подтверждённый прогресс.

Для истории от 32 сообщений Core может записать только новые сообщения
через `Append`, если прежняя история совпадает, ревизия актуальна и нет
привязок результатов инструментов. При смене привязок, подготовке или
замене истории остаётся полная контрольная точка.

SDK объявляет `proteus/history_delta_v1` в метаданных процесса. Для
`workflow.run`, `model.stream` и входных сообщений хуков Core может начать
обмен с объекта `{"history_seed":[...]}` вместо массива. Следующий запрос
передаёт `history_base` с ID предыдущего вызова, `spans` и `added`.
Каждая тройка в `spans` задаёт позицию в новом массиве, позицию в старом
и длину. Диапазоны идут по порядку без пересечений. Пропуски заполняются
из `added`. Для совпадения проверяется всё сообщение, включая метаданные.

Одна база привязана к процессу и экспорту. SDK восстанавливает массив
в порядке получения запросов, до запуска параллельных обработчиков.
Обратные вызовы Workflow к модели и подготовке контекста могут ссылаться
только на историю своего запуска. После успешной подготовки следующей
базой становится её вход. Параллельный вызов может передать полные данные,
не ожидая другого вызова и не меняя его базу.

В ответе `working_context` и полной записи хука `before_model` повторяющиеся
сообщения ссылаются на вход. Для неизменённой записи хука доступно
подтверждение `compact_commit_ack` с проверкой SHA-256.

В `resume` и `read_committed_turn` Core
указывает в `history_reply_v1` ID имеющегося ответа той же сессии или
`null`. При промахе хранилище передаёт полную историю. Право записи и
проверка ревизии остаются у хранилища.

В `history_delta_v1` при оценке размера массива свыше 32 МиБ база не сохраняется.
Порог включения составляет 64 КиБ. Workflow начинает
с первого сообщения, чтобы охватить длинные цепочки инструментов.
После перезапуска нужна полная база.

### Ссылки и страницы истории

При запуске Core предлагает `proteus/history_ref_v1` со случайным массивом
из 16 байт на соединение. SDK возвращает его без изменений при согласовании.
Транспорт кодирует массив объектом с полями `history_ref` (новая ревизия),
`base` (предыдущая ревизия либо `null`), `spans` и `added`. Ревизия связывает
соединение, экспорт, вызов и упорядоченные отпечатки полных строк. Диапазоны
проверяются в обоих массивах, пропуски заполняются из `added`. Подтверждение
неизменённой подготовки ссылается на тот же вход. Внутренний индекс ограничен
262 144 строками. Там, где нужны тела, до 512 КиБ их расчётного веса на базу
хранится в виде объектов, остальное — во временных сегментах. При повторном
использовании строк `workflow`, `hook` и `model` могут оставить до 3,5 МиБ
компактного JSON на базу (строка до 512 КиБ). На все такие копии в процессе
отведено 12 МиБ, включая оценку накладных расходов. Данные соединений не
объединяются. Лимиты не включают индекс и память на обработку запроса.

Отправитель повторно использует отпечаток и вес только при точном совпадении
с содержимым в памяти. Чтение из временного файла всегда включает проверку
SHA-256. Ревизия и диапазоны на проводе от выбора места хранения не зависят.
Обычный обработчик получает JSON с восстановленным массивом.

До сериализации `workflow.run` Core может запросить выбор по ревизии и
идентичностям строк у единственного совместимого проекционного хука
(`hook.indexed_history.v1` и `workflow.history_refs.v1`). Пустой выбор с верной
ревизией запрашивает один прогрев: страницы до 256 строк и примерно 4 МиБ,
крупная строка отдельно. Затем хук повторяет выбор. Core проверяет диапазоны,
роли, якоря прерываний и пары инструментов. У скрытого сообщения остаются
идентификатор, роль и реквизиты вызова, `parts` пуст, в `metadata` только
`proteus/history_ref_v1` с SHA-256 исходной строки. Таблица подстановки живёт
в пределах исполнения. `RequireHistory` повторяет только вызов хука с исходными
телами. Хук обязан вернуть провайдеру разрешённые сообщения без ссылок.
Полная трассировка и несовместимые цепочки хуков используют обычный вход.

При `proteus.history_runs.v1` адаптеры могут свернуть подряд идущие ссылки
ещё до сериализации. Условия для Workflow — `workflow.history_refs.v1` и
`checkpoint_tail_v1`, для хука — `hook.indexed_history.v1` и
`hook_shared_context_messages_v1`. Согласование раздельное для каждого
экспорта. Строка серии сохраняет поля первой ссылки, но вместо строки SHA-256
в `proteus/history_ref_v1` содержит `{"run_v1": N, "first": "<sha256>"}`.
`N` — целое от 2 до 32 768. Одиночные ссылки остаются строками. Другие
сообщения, в том числе пользовательские и вставки контекста, передаются
как есть. Нельзя указать смещение: все ссылки нужно потребить ровно один
раз и в исходном порядке. При неверном якоре или длине операция отклоняется.

Для трёх запросов подготовки и модели адаптер Workflow сверяет все ссылки
с проекцией начала вызова. Core разворачивает серии **до** вызова обработчика;
для `checkpoint_input` с `opening: true` используется исходная проекция
начала вызова, только если совпали все ссылки и точный префикс в SDK.
Иначе передаются сообщения начала, а по квитанции восстанавливается только
хвост (`opening: false`). Упаковка не отменяет передачу изменений по
`history_delta_v1`/`history_ref_v1` даже для короткого входа хука.
Неизменённая подготовка возвращает то же представление, настоящая компакция —
полный результат. Для хука первый запрос передаёт построчные ссылки. Адаптер
хранит одну последовательность без тел на экспорт, привязанную к полному
`ExecutionAttribution` (не более 32 768 ссылок и 4 МиБ имён и ID вызовов).
Если после перезапуска или смены исполнения этой последовательности нет,
адаптер до запуска хука отвечает `RequireHistory`. Условия повтора и проверки
результата остаются прежними. Маркеры серий не входят в контракт реализации,
журнал и запрос провайдера.

Для первоначальной передачи ссылок Core и модуль могут дополнительно
согласовать страницы. Это две независимые возможности поверх условий для
серий соответствующего экспорта:

- `workflow.ref_pages.v1` — массив `history` метода `run` слота Workflow,
  только без продолжения (`runtime.continuation` отсутствует или `null`).
- `hook.ref_pages.v1` — массив `event.input.messages` в `hook.invoke`,
  только для `BeforeContext` с `reuse_input_messages: true`. Выход не изменён,
  его массив сообщений пуст. Если доступны и страницы, и `hook.compact_refs.v1`,
  Core выбирает страницы. Поля `compact_refs` и `ref_pages` взаимоисключающие.

Поле `ref_pages` в корне входа — полное число сообщений **после** распаковки,
включая обычные. Обычные сообщения остаются объектами на своих местах.
Каждая строка base64 (стандартный алфавит, с дополнением)
обозначает от 1 до 256 идущих подряд ссылок без тел. Для всего запроса
допускаются 32–32 768 ссылок, не более 4 МиБ имён и ID вызовов суммарно.

Внутри страницы подряд идут записи: UUID сообщения (16 байт в порядке UUID),
роль (байт: 0 — Assistant, 1 — Tool), фаза (байт: 0 — нет, 1 — commentary,
2 — final_answer), исходный SHA-256 (32 байта), затем `name` и `tool_call_id`.
Последние два поля — длина UTF-8 в байтах (u32 little-endian) и сами байты;
`0xffffffff` означает `null`, ноль — пустую строку. Объекты ссылок вперемешку
со страницами, неверные границы, роли, фазы, UTF-8 и несовпадение числа
строк отклоняются до вызова обработчика. ID могут повторяться: порядок сохраняется.

Без страниц ссылок хук может использовать прежнюю компактную форму. Если он
подтвердил `hook.compact_refs.v1` вместе с перечисленными выше возможностями
для серий, Core может передать в `hook.invoke` флаг `compact_refs: true`.
Он допустим только для `BeforeContext` вместе с `reuse_input_messages: true`:
выход не изменён, его массив сообщений пуст. В `event.input.messages` обычные
сообщения остаются объектами, а **все** ссылки передаются массивами
`[id, role, phase, name, tool_call_id, sha256]` на своих исходных местах.
Формат полей тот же, что у сообщения, включая `null`. Роли — только `Assistant`
и `Tool`, отпечаток — 64 строчных шестнадцатеричных знака. Как и для серий,
допустимы от 32 до 32 768 ссылок, суммарно до 4 МиБ имён и ID вызовов.

Получатель восстанавливает пустые `parts` и единственное поле метаданных
`proteus/history_ref_v1` до заполнения выходного массива и вызова хука.
Смешивать такие массивы с объектами-ссылками или маркерами серий нельзя.
Порядок строк, разбиение на страницы и проверка ревизии сохраняются.
Без `ref_pages` и `compact_refs` первая передача использует обычные объекты сообщений.

В `session_storage.paged_resume.v1` первая страница `resume` содержит состояние
и начало истории, последующие — продолжение той же ревизии. `resume_page`
связывает ответ с lease, смещением, общим числом строк и признаком `done`.
Страница ограничена 1 024 строками и 4 МиБ; для одной крупной строки действует
лимит записи 64 МиБ. Суммарно не более 512 МиБ и 262 144 сообщений. До проверки
последней страницы, уникальности ID и привязок результат не публикуется.

Для больших историй Core предлагает в `_meta` запроса `initialize` возможность
`proteus/history_chunks_v1: true`. SDK подтверждает её в `_meta` манифеста
только в ответ на предложение. Без подтверждения каждый RPC занимает один кадр.
Разбиение работает в обоих направлениях после кодирования дельт. Оно охватывает
историю Workflow и продолжений, подготовку контекста, обращения к модели,
контрольные точки, события хуков, результаты и чтение истории из хранилища.
Формат журнала и тело запроса к внешнему провайдеру не меняются.

Страницы `prime_history` и ответы `resume_page` уже ограничены отправителем.
Если весь RPC с обёрткой не превышает 4 МиБ + 64 КиБ, помещается вместе с
переводом строки в лимит кадра и проходит проверку веса JSON, отправитель
может передать его одним кадром без временных файлов. При превышении
любого из этих ограничений остаётся обычное разбиение. Обновлять обе стороны
одновременно не требуется.

Перед итоговым RPC идут подряд уведомления `$/proteus/historyChunk` с полями
`params.id` (ID этого RPC), `field` (номер массива с нуля в таблице `paths`
из `v1/history/chunks.rs`), `offset` (индекс первого сообщения) и `rows`.
Обычно `rows` — непустой массив. Если одно сообщение превышает лимит кадра,
`rows` содержит `start`, `total` в байтах и `text` — фрагмент компактного JSON
сообщения на границах UTF-8. Итоговый RPC содержит число предшествующих частей
`history_chunk_count`, а вместо каждого вынесенного массива — объект
`{"history_chunks": N}` с числом сообщений. Для базы или дельты выносится
сам массив `history_seed` или `added`.

Запись всей последовательности занимает одно место в очереди. До начала записи
её можно отменить целиком. Получатель проверяет ID, порядок полей, непрерывность
смещений и итоговые счётчики до разбора RPC. Разрыв соединения освобождает
незавершённую передачу. Целевой размер части — до 512 КиБ, отдельное сообщение
может занять больший кадр в пределах `transport.max_frame_bytes` с учётом `\n`.
Бюджет одной передачи — 512 МиБ и 65 536 кадров вместе с итоговым RPC;
для сборки действует также отдельная оценка памяти JSON. Очередь составных
записей Core делит 512 МиБ между обоими каналами одного процесса.
См. [диагностику по методам](../development/history-wire-tracing.md).

При согласованном `checkpoint_tail_v1` для обычного запуска от 32 сообщений
пустой массив `messages` с указанной ревизией без `history_replacement`
означает точное совпадение с исходной историей запуска плюс
`history.new_messages`. Адаптер возвращает Workflow полный список.
Если в подтверждении есть дополнительные результаты, Core передаёт его
целиком. Продолжения и частная история используют прежний формат.

При дополнительном согласовании `workflow.checkpoint_append.v1` тот же режим
доступен для любой непустой начальной истории без продолжения. Передаваемое
поле `checkpoint_append` содержит `base` (сначала `null`) и `proposed`.
Каждая такая метка — число `rows` и `digest`: SHA-256 последовательности
32-байтных `history_message_sha256` накопленных `history.new_messages`.
Начальная история и привязки инструментов в эту последовательность не входят.

При совпадении с последней квитанцией этого вызова в `history.new_messages`
отправляются только строки после `base`. Core сверяет основание с записью
хода до добавления строк. Обычная проверка, запись в журнал и учёт добавленных
во время работы сообщений сохраняются. Только при точном совпадении Core
возвращает `checkpoint_append` со значением `proposed`, ревизией и пустыми
`messages` и `history.new_messages`. SDK восстанавливает обе части из входа.
Иная квитанция не подтверждает основание. При изменении префикса отправляется
новая полная последовательность, при замене истории — обычная контрольная
точка. Чужое или устаревшее основание отклоняется без повтора операции.

При том же согласовании Workflow может передать `checkpoint_input` в
`host.context.prepare`, `host.model.stream.start` и `host.model.complete`.
В `base` указывается последняя квитанция этого вызова. Переданные сообщения
дополняются исходной **проекцией Workflow** (только при `opening: true`),
затем подтверждёнными строками текущего хода. Квитанция не даёт доступа к
нефильтрованной начальной истории. При несовпадении хвоста SDK использует
обычный запрос. При расхождении хранимой истории Core отклоняет ссылку.
Повторного вызова модели или автоматической перезаписи истории нет.

В ответе `host.context.prepare` поле `checkpoint_input: true` с пустым
`output.messages` заменяет только неизменённую последовательность входных
строк. SDK восстанавливает её из переданного запроса. Для изменённой
подготовки, включая уплотнение истории, возвращается обычный полный ответ.

Последующие root `ToolResultRecorded` для объявленных calls сами завершают
history binding в journal, до возврата результата workflow. Другие root tools,
child/detached facts и внутренние model calls не становятся conversation history
автоматически. Порядок bindings сохраняется при обратном порядке завершения
tools. Запрос без результата остаётся неизвестным исходом, повтор не выполняется.
`coding.codex_loop` и Python example используют checkpoints; callback доступен
всем implementations workflow slot с одинаковой authority.

## Session Storage

`session_storage/v1` — `select_one` export с единственным методом `execute`.
`ListCandidates` перечисляет descriptors по identity и файловым метаданным для
предварительного выбора чата. `List` сохраняет проверку canonical journal и
возвращает проверенные summaries. Кандидат сам по себе не разрешает execution.
`SessionStorageRequest` и `SessionStorageResponse` задаются в
`proteus-contracts::contracts::session_storage`. Host callbacks отсутствуют.
`local_path` и `record_location` в session descriptor служат для отображения и
диагностики. Доступ к records, metadata, blobs и кешам идёт через service.

Возможность `attachment_retention` согласуется отдельно в обе стороны.
`SessionStore::attachment_retention().await` вызывает для закрытой сессии
`InspectAttachmentRetention`. Проверенный ответ `Inspected` привязан к полному
идентификатору сессии, поколению и ревизии. Он содержит владельца данных,
SHA-256, размеры и основания удержания изображений без путей к файлам
вложений. Модуль учитывает историю до и после сжатия, записи модели,
сообщения в трассах хуков и квитанции загрузки. Изображения без установленного происхождения остаются
защищены. Отчёт не даёт права на удаление.

Прежний модуль v2 без этой возможности продолжает обслуживать обычные
запросы. Core возвращает `RetainAll` с причиной `Unsupported` без отправки
нового запроса. Занятая сессия, неизвестный ответ, повреждение либо потеря
связи также требуют сохранить все объекты. Перенос владельца требует
повторного открытия сессии по новому идентификатору доступа.

Необязательная возможность `delete_closed` позволяет удалить закрытую сессию
внутри указанного корня конфигурации. Модуль под исключительной блокировкой
проверяет идентификатор и поколение сессии, сохраняет квитанцию операции и
удаляет каталог без чтения журнала. Для открытой сессии Core сначала завершает
работу её runtime и удаляет каталог по уже удерживаемому writer lease.

Core назначает `operation_id`, timestamp и ожидаемую revision до отправки
`Commit`. Модуль атомарно сохраняет тот же id как journal `record_id` и
возвращает durable ACK с фактическим canonical record. `session_seq` считает
все факты, `history_revision` — изменения conversation history. Результат
инструмента может заполнить место в истории, закреплённое checkpoint, и увеличить
ревизию на один. Завершение хода может добавить несколько сохранённых эффектов.
Прямой ACK и ответ на сверку проходят одинаковую проверку исходной операции.
При утрате ACK
`CommitStatus` позволяет установить результат той же операции. При потере
поколения с `CancelGrace` и подтверждённом отсутствии записи Core получает
новый token writer lease. Типизированный `InvalidWriterLease` означает отказ
до записи. В этом случае Core получает новый token сразу. Если обе части
revision совпадают, Core один раз отправляет тот же `Commit` с исходными id,
timestamp и содержимым. Хук или инструмент повторно не вызывается. При
невыясненном исходе Core сообщает вид записи и результат запроса статуса.

Writer lease содержит token и generation. Read-only snapshot фиксирует session,
revision и hash committed prefix, поэтому пагинация и replay читают одну версию.
Expired handle требует нового открытия. Незавершённый append восстанавливает
writer. Read-only чтение сохраняет исходный журнал.

Core удерживает доступ к writer на время открытия текущего снимка и чтения
`ReadUsage`. Снимок остаётся на ревизии writer, пока модуль получает статистику.

При отмене Core сохраняет итог хода и сверяет историю по writer lease.
Промежуточная сверка до записи итога нужна, когда в текущий ход уже доставлены
сообщения из очереди. Так Core сохраняет их без дублей.

Для крупных записей `history_mutated`, `hook_invoked` и `model_request_recorded` стороны могут
согласовать `compact_commit_ack`. Если запись сохранилась без изменений,
ответ `committed_unchanged` содержит заголовок, ревизию и `entry_sha256`.
Core сверяет SHA-256 сериализованной записи и проверяет подтверждение как
обычно. При первой записи хранилище может использовать уже проверенный
хеш, если запись осталась без изменений. При повторе операции оно вновь
сверяет сохранённую запись. После удаления секретов или изменения путей
нужен полный ответ.

При дополнительном согласовании `commit_prefix_v1` запрос `commit` может
содержать объект `prefix` с полями `entry_sha256` и `references`.
Каждая пара в `references` задаёт исходную позицию с нуля и ID сообщения.
Хранилище восстанавливает эти сообщения по действующей аренде и ревизии,
затем сверяет SHA-256 всей записи. При несовпадении оно возвращает
`prefix_miss` до записи. Core повторяет полный запрос с тем же ID операции.
Без согласования сохраняется обычный обмен полными записями.

Опциональная возможность `display_projection` позволяет восстановить экран
чата одним строгим проходом по этому префиксу. `OpenDisplaySnapshot` возвращает
ограниченное производное состояние, а `ReadDisplayRecords` выдаёт страницы из
того же префикса, пропуская записи, которые нужны только проверке и replay.
В проекции допускается опускать уже отображённый общий префикс повторных
чекпоинтов одного хода. Номера записей на странице возрастают, между ними
допустимы пропуски. Core предпочитает экранную проекцию также после хода,
если зафиксированные записи не удалось добавить в кеш. Для модулей без этой
возможности и проекций, превышающих бюджет, остаётся обычный snapshot.
Продолжение сессии проверяется под writer lease.
`CompareExchangeSessionMetadata` сохраняет метаданные уже существующей сессии
под кратковременной блокировкой записи. Смена модели или effort в открытой
сессии использует этот вызов, если Core ещё не получил writer lease. Чтение
журнала остаётся частью продолжения сессии и записи событий.
Формат записи модуль выбирает самостоятельно. JSONL восстанавливает полные
типизированные записи для Core из сохранённых последовательностей сообщений.
При строгом проходе валидатор переиспользует успешную проверку идентификаторов
частей в блоках с одинаковым содержимым. Для истории отдельно проверяется,
что части блока относятся к диалогу. Проверки порядка записей, владельцев,
ходов и разрешений инструментов выполняются для каждой записи.
В пределах процесса хранилища проверенное состояние writer можно выгрузить
во временный файл и восстановить при совпадении журнала и внешних объектов.
На открытие проверенного снимка, строгий список сессий и вызовы, которые
могут восстанавливать состояние writer после выгрузки из памяти, Core отводит
до 60 секунд по умолчанию. Остальные вызовы хранилища получают 30 секунд.
Явный `timeout_ms` в экспорте хранилища задаёт предел для обеих групп.
При публикации указателя на последний принятый вызов инструмента кеш сохраняет
одну запись на имя инструмента. Полный список вызовов остаётся в transcript.

При обычном открытии сохранённого чата по HTTP модуль с возможностью
`display_tail` быстро сверяет источник сохранённой страницы либо читает
ограниченный хвост журнала. Хвост отображается без курсора архива.
Полное проверенное представление Core готовит в фоне и передаёт подписчикам
новым снимком. Чтение полной истории дожидается результата проверки.
Виджет контекста получает данные после проверенного снимка.
Список сессий по HTTP для таких модулей использует метаданные и доступные
заголовки проекций. Строгий каталог для аудита следует прежнему контракту.

При сохранении экранной проекции Core сохраняет архивные страницы transcript
группами: один неизменяемый объект кеша содержит до восьми страниц и не более
256 KiB в несжатом виде и в JSON тела группы. Крупная страница и каждая страница, затрагивающая
последние 50 строк, остаются отдельными объектами. При добавлении сообщений
уже сохранённые группы не перечитываются для переупаковки. Старую и текущую
историю читатель различает по заголовку запрошенной ревизии; он сверяет
SHA-256 объекта и запрошенных страниц. Утрата объекта означает промах кеша,
а не разрешение читать строки из другой ревизии.
Новые группы хранят каждую логическую страницу как отдельный DEFLATE-кадр в
base64. Размер тела группы не превосходит удвоенного размера её наименьшей
несжатой страницы; плохо сжимаемые страницы образуют меньшие группы или
сохраняются отдельно. Читатель по-прежнему загружает и проверяет целый объект,
но распаковывает лишь пересекающиеся страницы с ограничением на выходной размер.
Неподдерживаемая форма производного кеша отклоняется и перестраивается из
канонического журнала. Размер ответа клиенту, журнал и квоты storage от этой
группировки не меняются. Точный индекс идентичностей хранит UUID и хеши в
упакованном base64, произвольные CallId сохраняются без нормализации; прежняя
форма индекса также требует перестроения.

При открытии большого чата клиент может получить первую страницу раньше, чем
Core запишет индекс. Если ход завершился до публикации, проверочные данные
(идентификаторы и хеши, без текста сообщений) может забрать обработчик этого
хода. Он не ждёт окончания записи. Данные получает только один потребитель:
после передачи старая запись останавливается на границе страниц. Если запись
уже отклонена, невостребованные данные могут храниться во временном файле.
Для продолжения нужны точная исходная ревизия, неизменная начальная часть
истории и подтверждённые записи хода, которые не меняют старые строки. Тогда
Core публикует страницы уже для новой ревизии. Старый курсор по-прежнему
указывает на исходные строки. Если проверка не прошла или файл ещё не готов,
Core не ждёт фоновую запись и использует обычное восстановление из журнала.

Core удерживает выбранный storage service в течение runtime. Reload с изменённым
selection, launch descriptor или `module_config.session_storage` отклоняется.
HTTP server также проверяет эту привязку при открытии новых сессий из изменённого
профиля. Для смены хранилища запускается новый runtime/server с явным конфигом.
Бюджет больших кадров задаётся для component через
[`transport.max_frame_bytes`](../guides/configuration.md#process-components-и-exports).

## Model Stream В Workflow

`workflow/v1` предоставляет всем exports два callbacks:

- `host.model.stream.start(WorkflowCompleteModelRequest) -> { stream_id }`;
- `host.model.stream.next({ stream_id }) -> WorkflowModelStreamItem` с
  `type = message_completed | response | error` и соответствующим
  `message`, `response` или `failure`.

На invocation разрешён один активный cursor. Повторный start, чужой/погашенный
cursor и конкурентный next завершаются явной ошибкой. Terminal item гасит cursor;
выход, cancellation или потеря workflow освобождают pump и provider stream.
Success с неполученным terminal отклоняется. Прерванный незавершённый model
exchange не получает synthetic response.
`host.model.complete` остаётся самостоятельной операцией полного запроса,
в том числе для подготовки контекста; скрытого перехода между двумя операциями нет.

Core читает model stream независимо от tool callback, сохраняет model facts и
публикует UI deltas. Очередь до 64 completed items сохраняет порядок и создаёт
backpressure при медленном workflow. `next` — delivery без новых прав и без
расхода cumulative host-work budget; frame/pending/deadline limits действуют.
Никакой model item не запускает tool в Core автоматически.

`coding.codex_loop` подтверждает каждый completed item и запускает его calls,
не ожидая terminal и не блокируя чтение следующих items на исполнении tool.
Batch, у которого все эффективные tools имеют
`supports_parallel_tool_calls = true`, допускается к общему shared gate;
остальные получают exclusive gate в порядке поступления. Ожидающий
exclusive batch не пропускает последующие calls. Обычная batch semantics
внутри item сохраняется. Реализация принадлежит workflow-модулю и использует
конкурентные callbacks существующего контракта; новых host прав нет.
Результаты drain собираются в порядке calls, в том числе после ошибки stream.
Отмена останавливает активные host invocations и не допускает ожидающие calls
до исполнения. Ошибка одного tool callback не отменяет drain остальных.
Результаты сразу durable,
но workflow добавляет их в prompt после всех model items, также при Error.
Checkpoint может расширить model prefix и повторить прежние bindings с теми же
identities: Core переносит сохранённый result suffix за новый prefix. Удаление
результата или изменение binding запрещены; после drain результаты явно входят
в history, а bindings снимаются. Live и cold projection используют один алгоритм.

## Shared Lifecycle И Multiplexed Broker

Все exports component делят:

- один child process и handshake;
- один bounded multiplexed invocation broker;
- один duplex transport generation и stderr state;
- crash, protocol/resource failure и cancel-grace failure domain;
- reset и lazy restart.

Нижний `proteus-process-host` разделяет single-consumer frame
reader, data/control writer lanes и cloneable lifecycle. Concurrent callers
могут атомарно отправлять целые кадры; очереди ограничены количеством кадров,
их суммарными byte-бюджетами и per-frame пределом. Control frame не обгоняет
уже начатый data frame, но имеет приоритет над ещё не записанными data frames.
Child exit наблюдается отдельно от frame queue, а terminate прерывает blocked
read. Один reader маршрутизирует out-of-order terminal responses, callbacks и
live notifications по host-owned invocation records.

Byte-бюджет live notifications считает полный compact JSON payload тем же
serializer без промежуточного encoded buffer. Проверки envelope, метода,
generation и видимости invocation остаются до подсчёта; reservation — после
полного вызова serializer с прежней обработкой ошибок. Лимит учитывает UTF-8
bytes и JSON escaping, а не число символов. Permit удерживается до drop
notification, включая время после
извлечения из очереди; переполнение notification budget не блокирует terminal.

Idle broker и writer блокируются на общем revision/Condvar уведомлении:
enqueue, frame, completion, child exit и закрытие terminal receiver будят
ожидание; pending deadlines ограничивают время сна. Снимок revision берётся
до проверки очередей, чтобы не терять события между проверкой и ожиданием.
На Linux lifecycle ждёт pidfd и eventfd; portable monitor используется, если
ядро или платформа не поддерживает pidfd. Per-component потоки и failure
domains сохраняются; это не общий process/I/O pool.

Outbound byte admission целиком измеряет принадлежащий вызову `serde_json::Value`
до атомарного резервирования lane budget. Для compact JSON строк и контейнеров
считаются UTF-8 bytes, escape expansion и punctuation без генерации промежуточных
JSON fragments; числа форматируются самим `serde_json`. Это по-прежнему полный
обход, а не size hint и не ранняя остановка по quota. Receive accounting сохраняет
свой serializer counter. Data/control queues, framing callbacks и момент
освобождения permits не меняются: нет staging lane, partial reservations или
ожидания чужой сериализации. Sole writer затем сериализует принятый `Value`;
его активный JSON buffer сохраняется. Byte budgets ограничивают compact JSON,
а не полный RSS/allocator overhead процесса.

Initialize использует один `handshake_timeout_ms` для подготовки, записи
кадра и получения ответа; зависшая запись завершает конкретное поколение.
Лимит Content-Length headers действует во время накопления байтов, включая
общий бюджет строк. Полный newline-JSON frame, уже доступный в read buffer,
парсится прямо из него без промежуточной копии; разделённый между read chunks
frame по-прежнему накапливается в bounded buffer. Лимит включает newline,
а malformed frame потребляется до возврата прежней UTF-8/JSON ошибки.
При естественном завершении Unix leader lifecycle
останавливает принадлежащую ему группу до reaping, чтобы потомки с
унаследованными pipes не удерживали cleanup. Повторный terminate возвращает
terminal state без сигналов сохранённому PID.

Ids разделены на host `h:<generation>:<sequence>` и module
`m:<generation>:<sequence>`. Callback получает parent `InvocationRef`; если
ему нужен другой export, host открывает nested invocation с тем же root,
явным parent, bounded depth/count и deadline не длиннее parent. Direct
module-to-module dispatch и union authority отсутствуют.

Core не хранит protocol-specific lineage. Process adapter оборачивает callback
dispatcher в task-local scope: повторный вход в export того же exact broker
использует broker-owned parent, а вызов другого component остаётся root. Это
одинаково действует для async adapters и callback-free blocking policy traits.

Для tracked reference profile безопасный разрез такой:

```text
reference-workflow       workflow
        │ host.context/tools/compaction
        ▼
reference-context        context
        │ host.context.provide
        ▼
reference-capabilities   providers, policy, hooks, tools
```

Один и тот же `proteus-reference-module` может запускаться несколько раз
намеренно: это разные желаемые failure domains, а не transport workaround.
Exports с callback-связями разрешено объединять; component с одним export
также полностью валиден.

`ComponentBroker` обеспечивает:

- callback authority берётся из host-owned parent record, а dispatcher живёт
  только до terminal этой invocation;
- root admission, nested reserve, callback depth/pending count/id retention,
  notifications и writer queues ограничены;
- cooperative cancel адресен, а crash, corruption, resource failure или
  истёкший cancel grace завершают всё поколение с causal terminal causes;
- обход отменяемого дерева завершается до admission посторонних queued roots,
  поэтому сброс generation не оставляет устаревшие IDs внутри cancel-loop;
- synchronous callback-free `invoke_bootstrap` для catalog build закрывается
  после начала обычного async traffic; sync `policy` использует тот же broker
  через callback-free blocking invocation, а не второй runtime.

Runtime проверен Python-модулем с некорректными ответами в
`tests/broker_v1.rs` и реальным reference-модулем: nested callback входит в
другой export того же PID, а
targeted cancel сохраняет sibling и generation. Отдельный topology profile
`examples/configs/proteus.one-component.example.toml` и test
`topology_journal.rs` проводят полный process-backed workflow, параллельный
sibling, cancel, process tool и canonical replay; live run остаётся
на одном PID. Malicious
export общего trusted executable всё ещё может назвать id активного sibling:
correlation id не является secret capability и не создаёт sandbox внутри
process.

## Cancellation И Failure

`InvocationTerminal` сохраняет пять результатов export invocation:

- `Success(value)`;
- `ModuleError(rpc_error)`;
- `Canceled`;
- `TimedOut`;
- `ComponentLost(ProcessExit|Protocol|Resource|CancelGrace|Shutdown)`.

`ProcessExportClient` не схлопывает эти terminal classes в строку:
неуспешный terminal доходит до slot service boundary как downcastable
`ProcessInvocationError` с `ProcessInvocationFailure`. Slot contracts пока
сохраняют `anyhow::Result`, но Core может различить module failure, cancel,
timeout и конкретный класс component loss без парсинга display text.

Если при остановке reader монитор не смог узнать статус дочернего процесса,
broker сообщает `ComponentLost(Resource)` и записывает ошибку наблюдения в
`last_failure_reason`. Для `ProcessExit` нужен полученный статус выхода этого
поколения. Сам по себе этот статус не подтверждает корректность входных
данных и не служит разрешением на повтор запроса.

До постановки invocation в writer host повторно проверяет наблюдаемые
отмену, потерю async terminal receiver и deadline; эта проверка действует
также при продвижении queued roots. После блокирующего handshake потеря
receiver проверяется повторно, а недоставленный admission ACK не допускает
invocation к dispatch. Отмена queued parent сохраняет отмену её nested tree.
Успешная отправка ACK не доказывает, что caller уже получил handle.
Slot adapter проверяет отмену также во время ожидания admission, включая
handshake перезапущенного worker: caller освобождается, не ожидая handshake,
а закрытый terminal receiver предотвращает последующий dispatch запроса.

Adapters `workflow`, `tool`, `context` и `context_provider` ожидают
`CancellationToken::cancelled()` из уже связанного invocation scope без
периодического опроса. Для `HookHost`, который предоставляет только
`is_cancelled()`, сохраняется опрос раз в 10 мс; новый token или отдельный
источник authority ради оптимизации не создаётся. Обе формы используют один
admission/terminal path: после получения handle отмена отправляет control
request; после его подтверждения ожидается исходный terminal, а не локальный
синтетический `Canceled`. Ошибка control ACK сохраняет прежний error path.
Async slot adapter ожидает этот ACK через `InvocationCancelHandle::cancel_async`
на Tokio runtime с включённым time driver. Таймер ACK ограничен прежними 2 с
после enqueue; это не grace period и не доказательство завершения invocation.
Очередь, broker validation и точка отправки ACK не меняются. Timeout или drop
ACK waiter не отзывает уже принятый cancel; после успешного ACK по-прежнему
ожидается terminal. Синхронный `cancel` остаётся для sync callers и Drop guards;
в async flow не блокируйте executor ожиданием sync ACK.
При добавлении ожидания отмены используйте доступный wake source, сохраняя
проверку до encode/admission, закрытие pending receiver и владение terminal.

Проверка до dispatch не устраняет гонку с более поздней отменой. Если writer
ещё не забрал request, `cancel_before_write` может атомарно отменить запись.
После начала записи cancel/timeout не гарантирует отсутствие или rollback
эффектов module.

При cancel/timeout уже отправленной invocation host отправляет
`$/cancelRequest` и ждёт bounded grace period. Cooperative terminal завершает
только target invocation (и её nested descendants). Если grace истёк,
reset-ится **весь component**, потому что
неотвечающий trusted process является общим failure domain. Transport,
protocol и resource failure делают то же.
Следующая invocation любого export lazily запускает новый child и повторяет
полный exact-set handshake. В restricted режиме teardown/reset всей generation
завершает также её OS descendants, включая `setsid` descendants. Cooperative
terminal сохраняет generation: отмена target invocation и её nested protocol
invocations не доказывает завершение дочерних OS-процессов module. Sandbox
действует на generation целиком, а не на каждый invocation.

Текущий вызов никогда автоматически не retry-ится и не переключается на
другой module. Выбранная implementation также не fallback-ится к structural
absence: ошибка не должна молча менять semantics turn.

## Tool Safety

Workflow callback `host.tools.execute` / `execute_batch` возвращает request в
core. Tool export сначала отдаёт `ToolSpec` через `list`; host валидирует и
регистрирует его в `ToolRegistry`. При любом происхождении вызов идёт через:

```text
ToolRegistry
  -> schema/visibility
  -> ModeAwarePolicy
  -> ApprovalPolicy
  -> ApprovalTransport
  -> ToolSafety
  -> invoke
```

Component не задаёт execution/chat ownership. В `tool/v1` host передаёт
`ExecutionAttribution` из активного execution binding: `ExecutionId` обязателен,
а `SessionId`/`ThreadId`/`TurnId` существуют только как optional agent
projection. Detached execution проходит wire без fake chat identities.
Наличие tool и workflow exports в одном manifest не даёт workflow прямой
command-execution authority.

Дополнительно `invoke` получает mandatory `skills: SkillRuntimeSettings`:
`{ "disabled": [], "packages": [] }` допустим для сборки без навыков. Настройки
захватываются adapter-ом из той же immutable сборки, а не из mutable UI state.
`context/v1` принимает `{ task, attribution }`. `context_provider/v1` принимает
`provide` как `{ input: ProcessContextProviderInput, attribution: ExecutionAttribution,
skills: SkillRuntimeSettings }`. Callback `host.context.provide` передаёт только
provider input; host добавляет attribution/settings активной execution и
пересылает opaque `input.metadata` без изменения. Cancellation наследуется от
того же execution scope и адресуется активной provider invocation. Это не требует
conversation или model call и не даёт context доступа к tool execution.
Read-only `catalog` принимает `{ cwd, skills }`, возвращает `{ result: null }` либо
`{ result: { skills: [SkillDescriptor], warnings: [] } }`. Descriptor содержит
`id`, `name`, `description`, `path`, `source`, `enabled`; пустые/повторные identity
отклоняются. Каталог не предоставляет новых callbacks или execution authority.

## Structural Absence

Не каждый профиль выбирает каждый optional slot. Отсутствующий selection
создаёт host-owned neutral/fail-closed trait object, чтобы typed runtime graph
оставался полным. Это не module и не component export:

- identity/catalog entry отсутствуют;
- config/manifest/protocol отсутствуют;
- capability authority отсутствует.

Поэтому нет ложных ids `none`, `default`, `text` или `all_visible`. Явно
выбранный неизвестный id — ошибка.

## Reference Module И Внешние Примеры

`Proteus-modules/components/process-module` связывает tracked Rust implementations в
один executable, но initialize создаёт все exports, запрошенные конкретным
component binding. Reference-модуль не является standard/default pack и не
получает особых прав.

Python examples доказывают независимость wire от Rust:

- `examples/modules/search-process/search.py` (tool и context provider exports);
- `examples/modules/context-preparation-process/prepare.py`;
- `examples/modules/agent-worker/agent.py`.

JS/TS [`hook-process`](../../examples/modules/hook-process/README.md) использует
тот же wire v1 с несколькими `hook/v1` exports, concurrent invocations и
адресной отменой через `AbortSignal`. SDK и porting helpers находятся внутри
внешнего component; в Core нет language- или origin-specific пути исполнения.

Новый component проверяется CLI:

```bash
cargo run -p proteus-module-sdk --features conformance-cli --bin proteus-component-conformance -- \
  --component-id python-search \
  --export '{"slot":"tool","module_id":"python_rg","contract_version":"v1","module_config":{}}' \
  --probe-export tool/python_rg \
  --probe-method list \
  --probe-params 'null' \
  -- python3 examples/modules/search-process/search.py
```

`--export` повторяется для multi-export component. Conformance требует exact
handshake всего набора, даже если probe направлен только в один export.

## Необязательные возможности и metadata

Host предлагает `host_features` отдельно каждому export. Worker подтверждает
только поддерживаемое пересечение в `module_features`; отсутствие optional
feature допустимо, неизвестное или повторное подтверждение — ошибка handshake.
Функция не добавляет callbacks: authority по-прежнему задаёт slot и invocation.
В `model/v1` `describe` и `stream` составляют обязательное ядро;
`model.catalog.v1`, `model.quota.v1` и `model.input_estimate.v1` разрешают
соответствующие optional вызовы. `estimate_input` — локальная оценка
provider-owned Opaque parts, без inference или model/usage journal exchange.
Без подтверждения host не вызывает метод и возвращает отсутствие данных.
Связь method→feature задаётся общей таблицей slot contracts. Broker проверяет
acknowledgement именно текущего generation/export при admission, после lazy
restart и до создания invocation; отдельный предварительный manifest read не
разрешает вызов в другом поколении. Отсутствие подтверждения — typed admission
result без dispatch/reset: оно не ломает sibling exports или активный parent.
Только этот результат адаптер превращает в отсутствие optional metadata.
Подтверждённый метод может вернуть `null`, если сейчас данных нет; его ошибка
или неверный DTO остаются ошибкой и не превращаются в отсутствие поддержки.
Reference module подтверждает только предложенные ему возможности.

Корневые `initialize` params и component manifest допускают необязательный
`_meta: {"org.example/build": {...}}`. Ключи имеют форму `namespace/name`;
неизвестные значения сохраняются и не влияют на обязательное поведение,
routing или authority. Другие неизвестные поля по-прежнему отвергаются.
Добавлять обязательную семантику через `_meta` нельзя: ей нужен typed contract
либо согласованная optional feature. Это точки расширения текущего формата,
а не reader старых контрактов.

## Model Streaming

`model/v1` использует canonical DTO из `proteus-contracts::contracts::process_model`:

`CanonicalModelRequest.operation` выбирает `Complete` (обычный default) или
`Compact` (нативный checkpoint). Compact требует явного
`ModelCapabilities.supports_compaction`; unsupported операция отклоняется host
до model invocation. Это та же операция через существующие bound model callbacks
workflow, hook и tool, а не отдельный HTTP path или привилегия конкретного export.
Поэтому согласованный cut включает `workflow/v1`, `hook/v1` и `tool/v1`.
В `BeforeContext.model_capabilities` host сообщает описание выбранной модели;
отсутствие descriptor означает неизвестную capability, а не разрешение Compact.

`ContentPart::Opaque { format, data }` сохраняет упорядоченный блок ответа,
который нужен следующему запросу провайдера. Core хранит его как часть
разговорной истории без интерпретации и вывода текста. Provider encoder
проверяет поддерживаемый `format`, сохраняет `data` без изменений и явно
отклоняет чужой формат. Так зашифрованные блоки проходят stream, journal и
cold replay без provider-specific логики в Core.

Canonical `ToolSurface::WorkflowFunction` обозначает function handler
выбранного workflow. Model provider сериализует его как function, но host
registry не принимает такую surface для регистрации. Model boundary проверяет
schema, visibility policy и отсутствие совпадения с host tool name.
Это routing результата в workflow, а не дополнительная host authority:
делегированные операции используют обычный `host.tools.execute` с
зарегистрированным target и теми же policy/approval checks.

Descriptor, catalog, quota, capabilities, stream events и terminal DTO отклоняют неизвестные поля.

- `describe(ProcessModelDescribeRequest { model: ModelRef }) -> ProcessModelDescriptor`:
  стабильный adapter id export и capabilities/hosted tools конкретной модели.
  Host кэширует ответ по `(provider, model)` в пределах snapshot. Первый
  descriptor читается при сборке, последующие — через callback-free broker
  invocation с тем же deadline и host-routed reentrancy. Ошибка describe
  передаётся вызывающему коду; возможности другой модели не подставляются.
  При смене `ModelRef` execution binding заменяет provider-hosted tools
  через общий registry с повторной validation и policy checks.
- `catalog(null) -> Option<ModelCatalog>`: живые selection metadata данного
  provider export. `null` означает отсутствие discovery; `models = []` —
  успешный пустой каталог. Entries содержат `id`, `display_name`, `description`,
  `hidden`, `reasoning_efforts`, `default_reasoning_effort`. Имена и effort —
  строки, без provider-specific enum в Core; id и effort не могут быть пустыми
  или дублироваться, default должен входить в supported efforts.
  Вызов идёт после сборки через обычный deadline/cancellation path без host
  callbacks. Сетевые запросы, OAuth и cache принадлежат implementation.
  Catalog не меняет capabilities, instructions или authority snapshot и не
  является inference exchange в journal.
- `quota(null) -> Option<ModelQuotaSnapshot>`: сведения о квоте текущего
  provider export без inference. `null` означает отсутствие поддержки, а не
  безлимит. Snapshot содержит `observed_at` (Unix seconds получения данных),
  optional `plan`, `buckets` и optional `credits`. Bucket: непустой уникальный
  `id`, optional `name`, `allowed`, `limit_reached` и `windows`. Window: непустой
  уникальный в bucket `id`, конечный неотрицательный `used_percent`, optional
  положительный `duration_seconds` и optional `resets_at` (Unix seconds).
  Значение выше 100 сохраняется как перерасход; отсутствие окон/времени сброса
  не заполняется догадками. Credits: `available`, `unlimited`, optional строка
  `balance` в единицах провайдера. `observed_at` положительный, непустой `plan`,
  если он передан. DTO из `contracts::model_quota` отклоняют неизвестные поля;
  Core повторно валидирует snapshot на process boundary.
  Метод использует общий deadline/cancellation path, не принимает host callbacks
  и не создаёт model exchange в journal. Drop lookup отправляет cancel invocation.
  App-server отклоняет результат, если runtime snapshot сменился во время чтения.
  Кэш и HTTP принадлежат implementation; cache hit сохраняет исходный `observed_at`.
- `stream(ProcessModelInput { request, stream }) -> ProcessModelOutput`:
  один canonical request; `stream` выбирает streaming или complete режим
  реализации. Если provider поддерживает только SSE, complete собирает один
  SSE request в terminal без промежуточных events (`openai_codex`).
- До terminal модуль последовательно вызывает `host.model.emit` с
  `ProcessModelEvent { sequence, event }` и ждёт `null` ack. Нумерация с нуля,
  без пропусков; `Response` и `Error` через emit запрещены.
- `ReasoningDelta { message_id, text }` передаёт читаемые reasoning parts
  того же canonical item отдельным каналом; `Opaque` и подписи не отображаются.
  При нескольких читаемых reasoning parts поток использует тот же разделитель
  `\n`, что canonical reasoning projection. Анонимный `ReasoningSummaryDelta`
  остаётся summary/status без identity строки.
- `TextDelta { message_id, phase, text }` адресует canonical message id;
  optional `MessageCompleted { message }` завершает один item. Terminal
  Response сохраняет те же ids и typed phases. Provider без классификации
  передаёт `None`, а не выдуманную final phase.
- Terminal содержит точный `event_count` и `response`, `stream_error` либо
  `request_error`. Response полный: Core не восстанавливает его из дельт.

Оба error terminal и canonical stream error несут
`ModelFailure { kind, message, completed_messages }`. Обязательный
`completed_messages` содержит подтверждённые assistant messages до ошибки,
включая завершённые `ToolCall` parts, либо пустой массив. Это progress ошибочного
запроса, без synthetic `Response` и без выдуманных tool results.
Core собирает `MessageCompleted` независимо от presentation и проверяет роль,
идентичность сообщений, conversation scope, уникальность part ids, отсутствие
tool result parts, соответствие function/freeform/hosted surface запросу и
отсутствие повторных call ids в progress и request history. Повтор того же
completed message id с тем же содержимым идемпотентен и повторно не доставляется.
Terminal response обязан сохранить этот prefix по ids, порядку и содержимому;
Core переносит исходные part ids после повторного разбора provider output.
Изменение/исчезновение completed item — protocol error с прежним progress.
Дельты аргументов не
становятся вызовом. Workflow явно выбирает сохранение этого
progress. В `coding.codex_loop` сохраняется только output прямого model call,
а не внутренний summary неудачного preparation hook. Завершённые calls проходят общий
checkpoint/registry/policy/safety path до retry или terminal Error; Core сам
не исполняет tools из модельного progress.
Классы `context_window_exceeded`, `stream_disconnected`, `retryable`, `interrupted`,
`session_budget_exceeded`, `other` задают общую алгоритмическую границу. Вариант
`retryable` несёт `retry_delay_ms: integer | null` — рекомендацию задержки;
бюджет и решение о повторе принадлежат workflow/preparation hook. Provider implementation распознаёт
свои коды, остальные слои не разбирают текст. `host.model.complete` передаёт
этот DTO в JSON-RPC error `data` для workflow/hooks/tools; Rust helper сохраняет
его в `ProcessModuleError.model_failure`. Неизвестные поля и отсутствие
обязательных полей внутри `ModelFailure` отклоняются; обычная callback error
без модельной причины остаётся общей ошибкой. Broker wire остаётся v1.

`stream_disconnected` означает обрыв уже установленного потока до terminal
event; это причина, а не команда Core повторить запрос. OpenAI adapter
классифицирует так ошибки чтения SSE, таймаут ожидания целого SSE-события и EOF
без завершения, сохраняя остальные
ошибки данных и deadline отдельными. Codex workflow принимает решение о повторе
с подтверждённой историей; preparation hook сохраняет свою политику повторов.
Действуют `model/v1`, `workflow/v1`, `hook/v1`, `tool/v1` и journal schema v21,
без readers старых форм.
Передача `ToolCall` в существующем `CanonicalMessage` не меняет wire/storage DTO.

Journal schema v21 записывает `ModelMessageRecorded { exchange_id, message }`
до доставки completed item и сохраняет `kind`, текст и `completed_messages`
в записи ошибки модели. Ветвление workflow по типу ошибки прямого
model call воспроизводится без разбора текста. Это не запуск внутреннего
алгоритма подготовки: replay подставляет BeforeContext trace и проверенное
дочернее дерево операций, включая failure и unchanged результаты.
HTTP status и Retry-After в этот минимальный DTO пока не входят.

Canonical события не используют lossy `module.progress`. Host держит очередь
из одного события: медленный consumer замедляет модуль, события не теряются.
Emit разрешён только model export и только во время `stream`; он не вызывает
host work и не получает tool/model authority. `max_pending_callbacks_per_root`
ограничивает одновременно выполняемые callbacks всей root lineage, включая
stream delivery; `max_pending_callbacks` — callbacks всего component.
Completion, отмена или завершение parent освобождают занятое место. Число
последовательных callbacks за весь ход не ограничено этим бюджетом: длинный
workflow с tools, checkpoints и subagents не исчерпывает его уже завершённой
работой. Callback depth, frame и deadline limits продолжают действовать.
Callback ids сохраняются точными объединяемыми
диапазонами: `max_callback_id_ranges` ограничивает разреженность, а не длину
обычного потока; duplicate ids не забываются до смены generation.

Drop потока отменяет invocation. Отказ от ожидания admission также отменяет
оставшуюся работу через закрытый terminal receiver. Адресная отмена сохраняет
siblings; некооперативный модуль попадает под общий cancel-grace/reset.
Reference provider retries и SSE fallback остаются внутри model-pack и не
добавляются host adapter-ом. Canonical validation, usage/journal и execution
identity остаются в Core. Набор возможностей для `ModelRef` определяет
implementation через typed describe; Core не угадывает его по имени модели.

## Core-Owned Границы

Tracked reference crates — ordinary Rust libraries, линкуемые внутрь процессного модуля.

Все behavior implementations, включая model providers, используют process
exports. Core сохраняет canonical model service, execution binding и порядок
фиксации journal facts. Физическое хранение сессии делегируется выбранному
`session_storage/v1`; provider HTTP/SDK implementations находятся в model module.
Для subagents действует другой process contract: полный Proteus соединяется с
другим полным Proteus через root-owned `AgentControl`, а не становится
Component Runtime export-ом. Это не скрытый extension mechanism и не основание
возвращать native ABI. Подробнее: [subagents.md](subagents.md).

## Evidence Gates

Protocol tests, runtime swap и conformance реального модуля перечислены в
[каталоге проверок](../development/testing.md#process-и-modules).
Выбор focused или полного workspace gate определяется затронутой границей
по [матрице изменений](../development/testing.md#evidence-matrix).

## Не-Цели Component Runtime

- общая OS-изоляция всех launch paths, cgroups или resource quotas;
- independent OS authority нескольких exports в общем process;
- package manager/marketplace/signatures;
- remote/network transport;
- hot replacement внутри текущего turn;
- direct component-to-component calls в обход host и authority table;
- arbitrary hooks или general plugin-to-plugin imports;
- автоматическое согласование произвольных версий [форматов](../compatibility.md).

Эти возможности могут строиться только поверх slot contracts, явной
invocation authority и проверяемого lifecycle — без второго native path и без
исключений для конкретного component/module id.

## Typed Hook Chain

`hook/v1` имеет `composition=ordered_many`; host выбирает exact exports
по `modules.hooks` в порядке config snapshot. Wire input содержит typed event,
execution attribution и cwd; cancellation token остаётся host-only.
Input также содержит обязательный nullable `conversation`: для
conversation-bound before-model это read-only canonical history и model-context
observations; before-context получает bound snapshot/revision,
before-tool-selection получает optional bound snapshot; остальные
события/standalone передают `null`. Handler меняет только
event, не snapshot; история и доступ к модели не требуются общим операциям.
Если worker подтвердил `hook_shared_context_messages_v1`, хост передаёт
совпадающие сообщения `input` и неизменённого `output` одной копией.
Признак `reuse_input_messages` требует пустого массива `output.messages`.
Worker восстанавливает массив до вызова реализации и проверки ответа.
Снимок разговора, изменённый результат и полная запись в журнале сохраняются.
Лимит `transport.max_frame_bytes` применяется к каждому кадру, включая
части истории и ответы на callbacks.
Общие model/tool callbacks разрешены по actionable phase; lifecycle
notifications не запускают дочернюю работу. События: turn-start/end (best-effort notifications),
before-tool-selection (typed narrowing/reordering), before-context (typed preparation),
before-model (messages/instructions), before-tool (block/args), after-tool (output),
before-stop (bounded continuation того же root turn).
Каждый mutating response валидируется до следующего handler. Идентичность,
policy и effect status изменять нельзя. Pre-model/pre-tool failure не допускает
соответствующий effect; after-tool failure сохраняет actual tool result.

Hook process persistent и допускает concurrent invocation; нельзя хранить
execution state в единственном shared mutable поле. Reload меняет snapshot
атомарно, потеря component затрагивает все exports этого component; restart
не восстанавливает implementation-owned state автоматически.

### Completion Review И Workflow Continuation

`hook/v1` включает `tool_arguments { args }` к before-tool и
`continue_turn { reason }` к `before_stop`. Tool identity неизменна, изменённые
args валидируются после каждого export до policy/approval; journal хранит
исходный Requested и effective call в успешном trace/approval/resolution.
Rejected rewrite не достигает tool. Старый `hook/v1` не принимается.

Root вызывает `before_stop { task, history, output, attempt, continuation: null }`
после успешного workflow и сохранения кандидата. Первая непустая причина
завершает ordered chain. Максимум 8 продолжений в одном execution/turn,
в пределах прежнего outer timeout/cancellation. Уведомление `turn_settled`
остаётся best-effort и не возобновляет execution. Replay исполняет тот же root
review loop с записанными responses, без запуска hook executables.

`workflow/v1` требует nullable `runtime.continuation`. Значение содержит
`attempt`, `reason`, `current_user_message_id`, `history: WorkflowHistoryUpdate`.
При continuation input history включает прошлый кандидат и может заканчиваться
assistant/tool; текущий user определяется явным anchor. Output/checkpoints/
failure history остаются накопительными относительно исходного root input:
workflow сохраняет прошлые new_messages, replacement и compactions из seed,
добавляет новый прогресс и compaction evidence. Host повторно проверяет обычный
history contract. Причина также присутствует в runtime developer instructions.
Reference workflows и внешний Python example поддерживают эту поверхность.


### Интерактивный терминал существующего tool

Optional feature `tool_terminal/v1` расширяет `tool/v1`: новый slot и отдельный
HTTP-сервис модуля не создаются. SDK `ToolModule::supports_terminal_control`
включает feature только при согласованном `host_features`; обычные tool exports
работают без неё. `ToolModuleHost::supports_terminal_publish()` явно отличает
host без этой возможности; ошибки настоящего `publish_terminal` не игнорируются.

После spawn модуль вызывает `tool.publish_terminal` с descriptor
`{handle,title,tty,columns,rows}` до ожидания первого результата. `handle` приватен
для модуля. Core создаёт публичный UUID и связывает его с точным export client,
исходными cwd/attribution/skills и поколением worker. Метод `terminal_control`
получает `ProcessToolTerminalInput {request:{handle,action},context}`; действия
`read`, `input`, `resize`, `stop` типизированы в `contracts::tool_terminal`.
Поколение проверяет сам broker до `ensure_worker` и записи RPC: устаревший UUID
не может запустить новый worker или доставить ему старый пароль. Для управления
есть ограниченная резервная полоса admission, независимая от занятых root calls.

Input передаётся однократно в исходный stdin, без `execute_tool`, policy,
recorder, model message или canonical history. Input DTO намеренно не имеют
`Debug`. Закрытие view не посылает `stop`. Read использует отдельный cursor и
не забирает вывод у модели; `finished` означает выход процесса и завершение всех
readers, поэтому клиент дочитывает до `end_cursor`. Typed response `Unavailable`
обозначает истёкший handle и позволяет безопасно освободить registry без
интерпретации произвольных remote errors. Registry хранит максимум 32
привязки на session, вытесняет только завершённые/устаревшие привязки; если все
живы, новая регистрация отклоняется. Состояние PTY и пароли не восстанавливаются
из журнала. Ранний `ToolTerminalBound` и финальная metadata `tool_terminal`
содержат только публичный `{id,title,tty}` для интерфейса и cold history.
