# Модули

Слот определяет, какие данные принимает реализация и какие операции ей доступны.
Модуль — запускаемая программа, которая предоставляет одну или несколько реализаций.
Они делят процесс, а права каждого вызова определяются выбранным слотом и контекстом.

Для настройки начните с [таблицы слотов](#слоты-и-их-выбор) и [примера подключения](#как-подключить-модуль).
Для реализации обмена по wire v1 см. [процессный протокол](process-module-architecture.md).

## Хранение Сессий

Выбранный `session_storage/v1` хранит canonical journal, blobs, metadata и
перестраиваемые кеши. Core назначает identity операции и порядок фактов,
проверяет ответы и продолжает исполнение после durable ACK. Формат файлов,
транзакции, writer leases и физическое восстановление принадлежат модулю.
Общие journal DTO находятся в `proteus-contracts`; чистые правила validation,
redaction и проекций — в `proteus-session-semantics`.

У storage export один метод `execute` с typed operations и пустой набор
host callbacks. Он обслуживает записи и чтения по fixed-prefix snapshots,
включая историю до checkpoint и состояние для resume. Workflow и hook
передают изменения через свои текущие callbacks, а Core фиксирует их через
выбранный storage service.

Штатный `proteus-session-storage-module` предоставляет `conversation`.
Без выбранного `modules.session_storage` история остаётся в памяти.
Пример профиля приведён в [configuration.md](../guides/configuration.md#хранение-сессий).

## Словарь

- **Слот** — контракт поведения: например, `model` или `workflow`. Обычно
  выбирается одна реализация (`select_one`); для отдельных слотов допускается
  несколько в заданном порядке (`ordered_many`).
- **Модуль** — запускаемая программа, которая предоставляет реализации одного
  или нескольких слотов. Алгоритмы остаются внутри неё.
- **`module_id`** — имя реализации конкретного слота, например `rg_search`
  для `tool`. Это не имя процесса.
- **`components.<id>`** — запись запуска модуля в текущем конфиге. Она задаёт
  программу и общий жизненный цикл её реализаций.
- **`exports.<slot>.<module_id>`** — запись о том, какую реализацию слота
  предоставляет этот модуль. Для неё задаются параметры вызова.
- **Модуль в настройках приложения** — настроенный `component` на странице
  «Подключения → Modules». Это тот же внешний модуль, не новый loader и не
  расширение UI. Пакеты Agent Plugins показаны отдельно, на странице Packages.
- **Пак инструментов** — tools одного export `tool/<module_id>`. Один модуль
  может содержать несколько паков и реализации других слотов. Групповое
  включение меняет только `tools.enabled`, не права и не жизненный цикл процесса.
- **`module_config.<slot>.<module_id>`** — настройки самой реализации;
  Core передаёт их модулю, не разбирая содержимое.
- **Reference-модуль** — поставляемый пример и проверочная реализация без
  особых прав.

Если слот не выбран, Core применяет описанное ниже поведение для его
отсутствия. Это не скрытый модуль.

## Слоты И Их Выбор

| Слот | Правило выбора | Где выбирается | Процессный контракт | Примеры имён |
|---|---|---|---|---|
| `session_storage` | `select_one` | `modules.session_storage` | да, `session_storage/v1` | `conversation` |
| `aggregate` | `select_one` | [`app_server.standalone_operations.aggregate`](execution-runtime.md#выбор-вычислителя-и-смена-поколения) | да, `aggregate/v1` | `numbers` |
| `agent_coordination` | `select_one` | `agent_control.coordinator` | да, `agent_coordination/v1` | `serial_queue` |
| `domain_observer` | `ordered_many` | `app_server.standalone_operations.observers` по точке | да, `domain_observer/v1` | `audit`, `metrics` |
| `hook` | `ordered_many` | `modules.hooks` (явный порядок) | да, `hook/v1` | `hook.instructions`, `hook.output_budget`, `codex_compact`, `tool_selection.dynamic` |
| `workflow` | `select_one` | `modules.workflow` | да | `coding.single_loop`, `coding.codex_loop`, `coding.plan_execute_review`, `coding.project_check` |
| `context` | `select_one` | `modules.context` | да, `context/v1` | `simple`, `repo_aware`, `codex_context` |
| `policy` | `select_one` | `modules.policy` | да | `allow_all`, `ask_write`, `codex_policy`, `opencode_policy` |
| `tool` | `ordered_many` | предоставленные реализации + `tools.enabled` | да, `tool/v1` | `reference.tools` и узкие варианты |
| `context_provider` | `ordered_many` | предоставленные реализации + настройки контекста | да, `context_provider/v1` | `skills`, `rg_search`, `jsonl_memory`, `sqlite_memory` |
| `model` | `select_one` | активный профиль модели | да, `model/v1` | `fake`, `openai`, `openai_compatible`, `openai_codex`, `anthropic` |

`select_one` означает одну выбранную реализацию, `ordered_many` — несколько
реализаций с заданным порядком. Все перечисленные слоты, включая `model`,
используют процессный контракт. Управление другими агентами в таблицу не
входит: им владеет Core, это не выбираемый слот.

Пользовательские slash-команды модуля — contributions существующего `tool/v1`,
не новый slot. `list` возвращает tool definitions с явным `model_visible` и
nullable `user_command`; `tools.enabled` выбирает и эту поверхность.
User-only tools не видны модели, но вызываются пользователем через ту же registry,
policy/approval/safety/cancellation. Команда не получает authority соседнего hook
или workflow export. [DTO и callbacks](process-module-architecture.md#authority-table),
[каталог и исполнение](../guides/runtime-and-events.md#slash-команды).

Собственные tools подключаются одним путём: explicit component `tool/v1`
export и выбор имён в `tools.enabled`. Отдельного configured script executor
или автозагрузки tool manifests нет. MCP остаётся внешним протоколом с
server-level enable/discovery и тем же общим registry/policy/approval path;
[правила настройки](../guides/configuration.md#tools).

Core сохраняет владельца process tool как typed `ProcessToolOwner`:
`component_id` и `module_id` берутся из активного configured export, а не из
имени, категории, tags или утверждения самого tool. Этот provenance доступен
в topology и Config Builder и не меняет policy/approval/slot authority.
Builder отдельно показывает обнаруженные выключенные tools; в исполняемый
`ToolRegistry` и набор кандидатов модели они не попадают.

### Описание Настроек

Каждый process export может вернуть `config_schema` в manifest initialization.
Это typed `ModuleConfigSchema` из `proteus-contracts`: порядок полей, понятные
подписи, пояснения, типы значений, defaults и ограничения. Описание принадлежит
implementation; reference crates держат его рядом с собственной config semantics.
Core переносит описание в Config Builder, а приложение строит общую форму.
Особых таблиц параметров для reference module ids в Core и UI нет.

Описание не меняет slot authority, composition, выбор implementation или правила
сохранения. `null` означает отсутствие формы, пустой `fields` — отсутствие
настраиваемых параметров. Значения по умолчанию показываются без записи в
`module_config`; итоговую конфигурацию проверяет сам модуль при сборке.
Wire shape и правила validation — в
[process-module-architecture.md](process-module-architecture.md#описание-конфигурации-export).

## Rust SDK

Для внешнего Rust executable доступен experimental
[`proteus-module-sdk`](../guides/rust-module-sdk.md). Он обслуживает текущий
wire v1, предоставляет typed tool/v1 adapter и invocation-scoped host bridges.
[Самостоятельный starter](../../examples/modules/rust-tool/README.md) собирается
без исходников Proteus-modules. Слоты, authority и конфигурация подключения
остаются теми же; это worker library, а не второй путь исполнения.

## Как Подключить Модуль

В примере память предоставляется как tools и источник контекста. Запись
`components` указывает программу, `exports` объявляет реализации существующих
слотов, а `module_config` передаёт каждой её настройки:

```toml
[modules]
context = "simple"

[tools]
enabled = ["remember_fact", "recall_memory"]

[components.reference-memory]
command = "proteus-reference-module"

[components.reference-memory.exports.tool.sqlite_memory]
timeout_ms = 30000

[components.reference-memory.exports.context_provider.sqlite_memory]

[components.reference-memory.exports.context.simple]

[module_config.context.simple]
memory_provider = "sqlite_memory"

[module_config.tool.sqlite_memory]
path = ".proteus/memory.sqlite"

[module_config.context_provider.sqlite_memory]
path = ".proteus/memory.sqlite"
```

Правила:

1. Для слота с `select_one` имя в `[modules]` должно совпадать с объявленной
   реализацией.
2. Пара `slot/module_id` должна быть уникальной во всей конфигурации.
3. В записи `components` обязательны имя, `command` и хотя бы одна
   объявленная реализация слота.
4. `cwd` отсчитывается от рабочего каталога проекта. Переменные окружения
   дочернего процесса очищаются.
5. `env_allowlist` копирует только перечисленные переменные окружения
   родительского процесса.
6. `env` задаёт значения напрямую и имеет приоритет над `env_allowlist`.
7. Настройки реализации задаются только в
   `module_config.<slot>.<module_id>` и должны быть объектом.
8. Неизвестные поля конфигурации и протокола вызывают ошибку.
9. Реализации нескольких слотов в одном процессе делят его жизненный цикл,
   но доступные операции определяются отдельно для каждого вызова.

`examples/configs/proteus.one-component.example.toml` показывает модуль,
который предоставляет несколько связанных реализаций в одном процессе. Проверка
подтверждает общий процесс, вложенные вызовы, адресную отмену и сохранение
истории выполнения. Модуль с одной реализацией работает по тем же правилам.

Имена `default`, `none`, `process` и `all_visible` не имеют специального смысла.
Если слот с `select_one` не нужен, его не указывают в `[modules]`.

## Подтверждение Подключения

| Где остановилось | Что проверить |
| --- | --- |
| Подготовка запуска | Сверьте выбранный экспорт в [плане сборки](../guides/inspect.md#cli) с `components.<id>.exports.<slot>.<module_id>`. `inspect plan` не запускает процессы модулей. |
| Запуск процесса | Если диагностика подтверждает, что процесс не был создан, проверьте причину отказа: например, путь к программе или рабочий каталог. Обмен `initialize` ещё не начался. |
| Начальный обмен `initialize` | Модуль должен подтвердить идентификатор компонента и весь набор exports, включая версии контрактов и правила выбора. Несовпадение прерывает всё подключение, а не только один экспорт. [Пример запроса и ответа](process-module-architecture.md#strict-multi-export-handshake). |
| Вызов метода | Если модуль ответил ошибкой на вызов метода, проверяйте саму операцию и её входные данные. Если операция запускает дочерний процесс, его сбой не означает, что не запустился модуль. |

## Slots По Назначению

SDK передаёт реализации идентификатор вызова, сигнал отмены и доступный
бюджет времени, если обе стороны поддерживают этот формат. Контекст не
предоставляет callback-операций. Провайдер поиска останавливает свой
`rg` при отмене. Брокер сохраняет аварийное завершение неотвечающего worker.

### Hooks

Хук перед моделью может вернуть `model_instructions`, чтобы передать только
инструкции. Замена сообщений по-прежнему использует `model_context`.
Хуки, которые объявляют `hook.no_conversation.v1`, не получают отдельный
снимок разговора. Rust SDK принимает типизированный вклад хуков; обмен между
процессами остаётся JSON.

`hook/v1` — typed contributions на host-owned точках `turn_started`,
`before_tool_selection`, `before_context`, `before_model`, `before_tool`,
`after_tool`, `before_stop`, `turn_settled`. `modules.hooks` задаёт порядок;
пустой список отключает contributions. Actionable phases получают общие
execution-bound model/tool callbacks; lifecycle notifications не запускают
дочернюю работу. Component задаёт общий lifecycle, authority одинаковая для
каждого handler.

Перед model разрешена замена только messages/instructions; перед tool —
block или замена args без изменения id/name/surface; после tool — только output.
Новые args проходят общую validation до policy/approval; raw_arguments снимается. Host повторно
валидирует каждый response. Ошибка before-model/before-tool останавливает
соответствующий side effect. After-tool не отменяет совершившийся эффект:
фактический result сохраняется, ошибка hook завершается явно. Уведомления
turn-start/turn-end best-effort. Cancellation и deadline адресуются отдельной
invocation; state после reload/restart принадлежит реализации, host его
автоматически не восстанавливает. Canonical journal записывает решения,
ошибки, проверки перед запуском инструмента, доставку `turn_settled` и вызовы
с дочерними model/tool records. Родительская трасса связана с дочерними записями
через owner attribution. `Continue` и диагностика подготовки без изменения
сообщений и дочерних операций применяются в текущем ходе без записи всего
входного контекста. `PROTEUS_HOOK_TRACE=full` включает полную запись вызовов
и снимков, которые запрашивают обработчики.

При согласованном `hook.request_projection.v1` итоговый запрос модели
служит записью результата простой фильтрации контекста.
[Условия и полная диагностика](hook-tool-operations.md#материал-подготовки-и-размер-трассы).

`before_stop` проверяет успешный кандидат root turn. `continue_turn` с
непустой причиной запускает тот же workflow, сохраняя историю и идентичность
turn; причина передаётся developer instruction и `runtime.continuation`.
Первое решение продолжить завершает chain. Лимит — 8 продолжений; общий
workflow timeout не сбрасывается. Кандидат checkpoint-ится до review, финальное
UI-событие публикуется после принятия. Ошибка reviewer — явный Error с сохранённым
прогрессом; Canceled/Timeout подтверждаются settlement и cold history.

Внешний [`hook-process`](../../examples/modules/hook-process/README.md)
предоставляет JS/TS SDK и явные обёртки для переноса отдельных Pi/OpenCode
handlers и PreToolUse/Stop commands Codex/Claude. Он экспортирует обычный
`hook/v1` с тем же contract и общими model/tool callbacks. Upstream lifecycle
или неподдержанные actions не эмулируются; различия описаны рядом с примерами.

DCP отложен в
[Proteus-modules/research/dcp](https://github.com/Proteus-harness/Proteus-modules/tree/main/research/dcp).
Штатные профили и поставка его не подключают. Общие hook/tool contracts
остаются доступными самостоятельным процессным модулям.

### Workflow

Определяет порядок действий; разговорный agent loop — одно из применений.
Контракт допускает standalone и conversational invocation; необходимость модели
определяет реализация workflow. Через callbacks может запросить runtime status,
context, model completion/stream, compaction, visible/selected tools,
tool execution и event emission. Session ids, approvals, tool ownership и
journal остаются host-owned.

Reference `coding.single_loop`, `coding.plan_execute_review` и
`coding.codex_loop` сохраняют compaction и промежуточную историю через общий
checkpoint contract до выполнения tools и после получения результатов.
Ошибка следующего model/preparation call не удаляет завершённые действия;
отмена оставляет подтверждённые результаты в cold history.
`coding.plan_execute_review` переносит реальный model usage между фазами для
триггера preparation hook и сбрасывает старый замер после сжатия.
Deferred `proteus_tool_call` сохраняет исходный call id и точный результат
целевого tool: checkpoint объявляет реальные name/args, а model history
сохраняет внешний вызов. Дополнительного внутреннего call id и remap metadata нет.
Для workflow-owned discovery/delegation используется typed
`ToolSurface::WorkflowFunction`: provider передаёт её как обычный function call,
а результат формирует выбранный workflow. Она не регистрируется как host tool,
не может перекрыть зарегистрированное имя и проходит visibility policy.
Делегированный эффект по-прежнему исполняется через общий registry/approval path.
Plan-фаза ограничивает и выбранные tools, и comparison candidates до read-only
перед включением discovery, чтобы replay не создавал ложные скрытые tools.

Именованные действия `planning.start`, `planning.revise`, `planning.execute`
реализованы в coding-workflow для `coding.single_loop` и `coding.codex_loop`.
Они используют общий `runtime.intent` и проверяют эффективный
`runtime.permission_mode`; Core не знает их инструкций. Подробности и команды —
в [runtime-and-events.md](../guides/runtime-and-events.md).

`workflow/v1` возвращает success с `WorkflowOutput` либо error с
`WorkflowFailure`. Ошибка может явно вернуть выполненную часть истории через
`WorkflowHistoryUpdate`; Core проверяет её и сохраняет до terminal `Error`.
`coding.codex_loop` использует этот путь после сбоя model call, включая
завершённые assistant messages из `ModelFailure.completed_messages` прямого
запроса. Ошибка preparation не добавляет внутренний summary в history. Это общий
contract для любых workflow implementations, а не восстановление локального
состояния потерянного модуля. Дополнительно `host.history.checkpoint` позволяет
явно подтвердить промежуточную history и выбрать calls, результаты которых Core
должен включать в неё при записи journal. Callback доступен всем workflow exports;
его используют `coding.codex_loop` и Python example. Без checkpoint внутренние
model/tool facts по-прежнему не превращаются в conversation history автоматически.

Общий `Model::complete` принимает terminal `Response` без реконструкции deltas
и возвращает terminal `Error` как исходный typed `ModelFailure`, сохраняя причину,
retry metadata и завершённые messages. Настоящий EOF без terminal остаётся
отдельной ошибкой. Обёртки bound model и model service используют тот же fold.

`host.model.stream.start/next` дают invocation-scoped cursor и ordered completed
items до terminal. Core владеет IO, UI deltas и cancellation; workflow выбирает
checkpoint и исполнение calls. `coding.codex_loop` исполняет завершённый call
при открытом stream, а его результат добавляет в prompt после всех model items.
Calls из разных items с явным `ToolSpec.supports_parallel_tool_calls = true`
исполняются параллельно. Признак относится к эффективному tool после адаптации
call (например shell → `apply_patch`) и не выводится из `ToolSafety`.
Остальные ждут предыдущие calls и удерживают следующие до своего
завершения; batch policy/safety остаётся общей. Drain сохраняет порядок calls,
даже если результаты завершились в другом порядке или stream оборвался.
Повторные items не повторяют эффект. Terminal не может изменить принятый item.

Повтор оборванного stream выбирает `coding.codex_loop` по общей причине
`StreamDisconnected`. Module config `stream_max_retries` задаёт число повторов
после первой попытки (5 по умолчанию, максимум 100, `0` отключает).
OpenAI adapter возвращает эту причину также при истечении
`stream_idle_timeout_ms` — ожидания целого SSE-события. Настройка и таймер принадлежат model
implementation; workflow получает общий cause и не разбирает текст ошибки.
Перед backoff workflow подтверждает completed progress checkpoint-ом и
дополняет им следующий model request. Если ошибочный sample содержит завершённые
tool calls, workflow сначала выбирает их checkpoint-ом, исполняет через тот же
путь, что calls успешного ответа, и добавляет результаты. Это происходит и
при отключённых retries или неповторяемой ошибке; исходный sample остаётся Error.
Частичные дельты не становятся history,
а уже завершённые tools не запускаются заново. Другие workflows самостоятельно
определяют реакцию на этот cause; Core не содержит retry loop или веток по id.

Checkpoint связывает исходный call в history с явно объявленным
`execution_call`. В `coding.codex_loop` этот общий contract используется для
перехвата `shell`/`exec_command` с командой `apply_patch`: модуль разбирает
команду, Core проверяет и исполняет целевой tool. Другие workflows получают
исходную shell-команду без скрытой подмены в Core; Python example объявляет
исполнение без преобразования. Подмена module не требует имени Codex в host.

`coding.project_check` — reference code-heavy controller на том же
`workflow/v1`. Он детерминированно вызывает `git_status`, определяет project по
root marker, запускает фиксированную test command и, если модель настроена, обращается к ней только
один раз для объяснения failed test. Success path не вызывает model, context
или context preparation. Это architecture probe, не default workflow и не special
authority: direct process execution внутри него отсутствует, каждый tool
проходит общий host safety path.
Completion review повторно запускает проверки в том же turn; каждая попытка
получает собственные tool call ids, а final history сохраняет ответы всех попыток.

### Context И Context Provider

Workflow получает execution-bound context builder. Прямой `ctx.context.build`
и callback `host.context.build` записывают точный `AgentTask` и outcome через
общий recorder, до запуска builder и до возврата результата соответственно.
Outcome содержит весь `ContextBundle` или исходную ошибку с цепочкой causes.
Attribution фиксирует host; wrapper проверяет её вместе с execution identity,
timeout и cancellation. Detached workflow не требует модели или чата.
Диагностическое построение вне workflow использует исходный builder и не
создаёт workflow journal facts. Process contracts `context/v1` и
`context_provider/v1` сохраняют прежние DTO и authority.

`ContextChunk.render_mode` — обязательное typed поле: `source_annotated`
добавляет `Context from <source> (<path>):\n` (path необязателен), `verbatim`
передаёт `content` дословно. Rust-конструктор `ContextChunk::new` выбирает
`SourceAnnotated`; JSON/process input обязан указать режим явно. Неизвестный,
null или отсутствующий режим — ошибка, metadata остаётся непрозрачной.
`codex_context` помечает project instructions и environment как `Verbatim`.
Reference OpenAI/Anthropic используют общий форматтер; новый provider должен
сохранить эту семантику при своём преобразовании request.

Context builder получает только callback `host.context.provide`. Provider —
отдельный `ordered_many` contract без callbacks; он возвращает structured
`ContextChunk`, а не текст tool result. Reference `skills` возвращает docs-on-disk
skill context; `rg_search`, `jsonl_memory` и `sqlite_memory` — результаты поиска
и чтения памяти. Core пересылает opaque `input.metadata` без интерпретации:
reference context передаёт там canonical `SearchQuery` либо `MemoryQuery`.

`context/v1` получает task и обязательную `ExecutionAttribution`.
Host связывает каждый provider request с той же attribution, skills и cancellation
активной execution; conversation и model call для этого не требуются.
В `simple`, `repo_aware` и `codex_context` автоматическое чтение задаётся
`search_provider` / `memory_provider` в config самого context export. Без
соответствующего id оно отключено. Provider ids не выбираются по имени tool;
context не получает `host.tools.execute` или права на запись памяти.

Замена `codex_context` на `repo_aware` проходит через тот же `context/v1`.
Предварительный поиск выполняется callback-ом к явно указанному context provider.
Настройки provider задаются в config выбранной реализации, как описано в
[configuration.md](../guides/configuration.md).

### Policy

`policy.visibility_batch.v1` объединяет список видимости в один вызов.
Отказ транспорта сообщается отдельно от решения политики. Вызов инструмента
по-прежнему проходит проверку фактических аргументов и выданных разрешений.

Выполняет `evaluate` и `evaluate_visibility`. Permission mode оборачивает
выбранную policy в core, поэтому module не может обойти plan/normal/auto
семантику.

### Подготовка Контекста Через Hooks

Workflow вызывает host.context.prepare; выбранные hooks обрабатывают BeforeContext.
ContextPreparationInput содержит материал messages и nullable request template,
оценки, окно и причину. Host привязывает nullable execution/revision target.
Output передаёт messages, changed, explicit user derivations и typed diagnostics.
Workflow сохраняет candidate отдельно и принимает его только по checkpoint ACK;
ACK возвращает фактическую accepted history. Stale revision отклоняется.

Codex strategy выбирается `hook/codex_compact` в modules.hooks; настройки принадлежат
module_config.hook.codex_compact. Python suffix использует тот же contract без модели.
Отдельного compactor slot/export/adapter нет. Семантические reports и provenance
Compactor сохраняют происхождение сжатия, но не дают особую authority.
Подробности, ordered composition и replay — в
[hook-tool-operations.md](hook-tool-operations.md).

### Отбор Tools Через Hooks

Workflow вызывает `host.tools.select` до подготовки контекста и model sampling.
Host собирает policy-visible candidates и создаёт `BeforeToolSelection` с
immutable `ToolSelectionInput` и начальным `ToolSelectionOutput` из всего набора.
Это операция workflow host, не выбираемый behavior slot.

Ответ host — `ToolSelectionSnapshot { output, candidates }`: `output` сохраняет
контракт hook, а `candidates` содержит только name/safety исходного разрешённого
набора. Сводка принадлежит host и позволяет workflow обнаружить наличие скрытых
tools без повторного запроса полного каталога. Она действует для одного отбора;
новые selection и явные dynamic lookup не используют устаревший кэш visibility.

Input содержит task/cwd, nullable query/max_tools/reason/phase и candidates.
Hook возвращает Continue либо `ToolSelection { output }`: каждый contribution
может только сузить или переупорядочить предыдущий output.tools. Полные specs
должны точно совпадать с предыдущим набором и исходными candidates; дубликаты,
новые tools и изменения schema/safety/surface/timeout/parallel permission
отклоняются. Удалённый предыдущим handler tool не возвращается поздним handler.

`tool_selection.dynamic` — обычный hook с эвристикой Proteus для stable hot set,
phase filtering и optional explicit query. Он не объявляет совместимость с
upstream Codex tool search. Без этого hook сохраняется весь разрешённый набор.
Workflow может предоставить поиск/описание/вызов скрытых tools через свои
`proteus_tool_*` operations; скрытие schema не меняет permission исполнения.
Перед model request и фактическим tool call host снова проверяет registry/policy.

Отбор не требует модели или conversation. Журнал сохраняет точную типизированную
трассу, включая пустую цепочку. Её можно читать без запуска отбора. Подробности — в
[hook-tool-operations.md](hook-tool-operations.md).

### Tool

В `[tools.owners]` для имени из `tools.enabled` можно указать
`{ component_id = "file-tools", module_id = "file_tools" }`.
Когда владельцы указаны для всех выбранных процессных инструментов, при
запуске опрашиваются только их providers. Остальные пакеты проверяются
при открытии каталога настроек. Для старого профиля с именами без владельца
Core ищет среди объявленных пакетов и явно сообщает о неоднозначном выборе.

Tool export сначала отвечает на `list`, затем host регистрирует
возвращённые `ToolSpec`. `invoke` получает canonical `ToolCall`, cwd и
host-owned `ExecutionAttribution`: обязательный `ExecutionId` и optional
`AgentTurnAttribution`. Detached execution не изобретает chat identities.
Любой вызов всё равно проходит
`ToolRegistry`, policy, approval и safety.

Копии `ToolRegistry`, создаваемые при привязке execution и вложенного tool host,
разделяют таблицы зарегистрированных инструментов и кэшей схем. При успешной
регистрации нового инструмента таблицы копируются только для изменяемого
экземпляра. Это не кэш полномочий: `Tool::spec()` остаётся актуальным при каждом
обращении, а аргументы, visibility, policy и approval проверяются как прежде.
Перерегистрация сохраняет существующий ограниченный кэш компиляции схемы;
изменившаяся схема не заменяется старой. Стоимость этой границы измеряет
[синтетический стенд привязки tools](../../examples/performance/tool-registry/README.md).

При попадании в кэш схемы сравниваются без сериализации числовых узлов в
временные строки. Сравнение сохраняет порядок объектов, различие целых и
дробных представлений, знак нуля и точную числовую запись при включённом
`serde_json/arbitrary_precision`. Изменение этих данных по-прежнему требует
нового валидатора, чтобы сохранить диагностику текущей схемы. Стоимость
проверки прогретого кэша измеряет
[стенд валидации tools](../../examples/performance/tool-validation/README.md).

Для планирования `host.tools.execute_batch` Core запрашивает свежие specs и
visibility только для различных имён из самой пачки, в порядке имён. Повтор
имени использует тот же снимок scheduling metadata внутри пачки; следующая
пачка заново проверяет spec и visibility. Полное discovery по-прежнему проверяет
весь выбранный каталог. Неизвестные, user-only и policy-hidden инструменты
не получают parallel scheduling; последовательные вызовы разделяют группы,
а `task` сохраняет отдельную проверку роли. Каждый вызов независимо проходит
обычные validation, policy, approval, timeout, cancellation и запись результата.
Запрос visibility для неиспользуемого имени больше не задерживает эту пачку.

`reference.tools` агрегирует:

- file tools: `read_file`, `read_many_files`, `list_dir`, `find_files`,
  `grep`, `write_file`, `edit_file`;
- git: `git_status`, `git_diff`;
- shell: `shell` и lifecycle unified exec;
- plan: `update_plan`;
- skills: `skill`;
- Rust LSP: `lsp_diagnostics`;
- policy grant request: `request_permissions`.

Для узкого профиля тот же модуль принимает selectors `file_tools`,
`git_tools`, `shell_tools`, `plan_tool`, `skill_tool`, `rust_lsp` и
`policy_tools`. Они используют тот же `tool/v1` contract; selector не
меняет authority.

`tool/code_mode` из отдельного пакета `code-mode` исполняет JavaScript и
делегирует вызовы через уже существующий invocation-bound `host.tools.execute`.
Это orchestration tool без нового slot или callback authority. Скрипт получает
результаты как данные и явно печатает итог; Core сохраняет дочерние facts для
journal/replay. Sibling callbacks одного invocation учитывают зарегистрированное
`supports_parallel_tool_calls`; отдельный gate каждого поколения детей сохраняет
вложенные вызовы без reentrant deadlock. Подключение — через
[основной `config.toml`](../../configs/config.toml), API и бюджеты принадлежат
[реализации](https://github.com/Proteus-harness/Proteus-modules/tree/main/tool/code-mode).

`apply_patch` предоставляется отдельным export `tool/direct_patch` или
`tool/codex_patch`, не входит в агрегат `reference.tools` и не имеет собственного
слота. Оба exports объявляют одно имя `apply_patch`; подключайте только один,
иначе registry отклонит дубликат. Включение задаётся обычным `tools.enabled`.
Вызов принимает opaque текст в `args.patch` (function) либо `args.input`
(freeform), возвращает `ToolResult` и проходит общий policy/approval/safety path.
Tool implementation проверяет `workdir` относительно workspace вызова.
`direct_patch` применяет внутренний Proteus format транзакционно;
`codex_patch` повторяет parser, context matching и последовательное применение
pinned Codex. Синтаксис задают profile instructions; Core его не разбирает.
Граница и provenance — в
[UPSTREAM.md](https://github.com/Proteus-harness/Proteus-modules/blob/main/tool/codex-patch/UPSTREAM.md).
Поиск и память также не имеют собственных слотов:

`rg_search`, `jsonl_memory` и `sqlite_memory` ниже — имена implementations,
не search/memory slots. Модель видит имена tools `search`, `remember_fact`
и `recall_memory`; автоматический контекст использует отдельный provider export.

- `tool/rg_search` предоставляет `search` (`ReadOnly`, parallel). Structured
  chunks находятся в `ToolResult.metadata.chunks`; алгоритм использует ripgrep.
  `starts_with` — строковый фильтр относительного пути, а не обязательный
  существующий root; начальный `./` не влияет на совпадение. Имя файла, включая
  двоеточия, сохраняется. Лимит применяется после фильтров и считает совпадения,
  не служебные записи rg. Нет совпадений — успешный пустой результат; ошибка
  regex или запуска — ошибка invocation. Внешний пример:
  `examples/modules/search-process/search.py`.
- `tool/jsonl_memory` и `tool/sqlite_memory` предоставляют `remember_fact`
  (`WritesFiles`) и `recall_memory` (`ReadOnly`, parallel). Read result сохраняет
  canonical `MemoryItem` в `metadata.items`; `limit = 0` возвращает пустой список.
  JSONL читает первые substring-совпадения, SQLite использует FTS. Некорректная
  JSON metadata в SQLite — явная ошибка без подмены на `null`.
- Эти exports не входят в `reference.tools`. Выбирайте одну реализацию для
  каждого имени tool; дубликаты отклоняются общей registry validation.

Альтернативный внешний `tool/tgrep_search` предоставляет тот же `search`
с индексируемым backend без context provider и изменений Core/DTO.
[Подключение и проверки](../../examples/modules/tgrep-search/README.md).

Одна implementation может также предоставить одноимённый `context_provider`
export для автоматического чтения. Общий алгоритм/хранилище остаётся внутри
implementation, без прямых вызовов между exports и объединения authority.
Tool и provider имеют отдельные config; для общей памяти задайте одинаковый
`path` обоим exports. `/remember` вызывает enabled `remember_fact` через обычный
top-level tool path с policy/approval, cancellation и journal.

Host-owned `SkillRuntimeSettings` поступают каждому tool invocation и context
provider из immutable сборки. `context_provider/v1` содержит read-only метод
`catalog` с `cwd` и settings: результат — `null` либо валидированный `SkillCatalog`.
Чтение не требует conversation/model, не добавляет callbacks и не меняет
composition. Discovery и загрузка навыка принадлежат implementation; Core только
передаёт selection и проецирует metadata для управления. Локальный Agent Plugin
предоставляет входы существующим skills/MCP границам, не новый slot или loader ABI.

### Model

`describe` описывает локально известные возможности. Бюджет метаданных
ограничен пятью секундами и действует отдельно от генерации. Сетевое
обновление каталога выполняется через `catalog`.

`model.session_options.v1` добавляет описанные модулем select-настройки чата.
Core проверяет значение по вариантам выбранной модели, хранит только
пользовательский выбор и передаёт эффективные значения в
`metadata["proteus/model_session_options"]` запроса активной модели.

`model.catalog.v1`, `model.quota.v1` и `model.input_estimate.v1` согласуются
per-export через handshake;
без подтверждения Core не вызывает optional метод. Feature не расширяет
callback authority. Живой `catalog` возвращает provider-neutral список моделей и допустимых effort
для каждой модели. Отсутствие discovery (`null`) отличается от пустого каталога
и ошибки. `openai_codex` получает его самостоятельно через ChatGPT OAuth;
Core не обращается к provider HTTP и не знает имён моделей.

Метод `quota` этого же slot возвращает provider-neutral snapshot квоты или
`null`, если implementation его не предоставляет. Он доступен через публичный
`GET /model/quota` независимо от UI. `openai_codex` проецирует окна, группы и
кредиты ChatGPT в этот DTO внутри своего адаптера; API-key implementations
и fake возвращают `null`. Имена exports и происхождение модуля не меняют contract.

Общий `model/v1` contract: `describe` возвращает неизменяемые adapter id,
capabilities и hosted tools; `stream` принимает canonical request и флаг
provider streaming. Дельты доставляются через acknowledged `host.model.emit`,
полный response/error — отдельным terminal result. Порядок, backpressure и
отмена принадлежат host adapter, provider HTTP/SDK — реализации.

Reference implementations находятся в `Proteus-modules/model/model-pack` и
линкуются в процессный модуль, не в Core. `providers.<name>.provider` выбирает
export id,
`module_config.model.<id>` передаётся реализации без разбора provider schema.
Reference-модуль требует в нём `implementation`; export id не обязан совпадать
с implementation, поэтому один provider можно подключить несколько раз.
Core сохраняет `ModelService`, `BoundModel`, canonical validation и порядок
journal facts; запись выполняет выбранный `session_storage`.
Одинаковый contract действует для arbitrary external ids и reference ids;
встроенной модели, включая `fake`, нет.

`openai_codex` использует ChatGPT OAuth и подписочный Codex Responses backend.
Credentials, browser/device login и refresh принадлежат model-pack; команды
управления вызываются у executable `proteus-model-pack-module auth openai_codex`.
Это локальная management surface поставляемого component, не новый host method
или slot. Core, workflow и tool authority не различают способ оплаты модели.
`stream=false` собирает один provider SSE в terminal response. Хранилище,
конкурентный refresh и отличия от upstream описаны в
[model-pack/UPSTREAM.md](https://github.com/Proteus-harness/Proteus-modules/blob/main/model/model-pack/UPSTREAM.md).

### Agent Control

Root-owned `AgentControl` запускает `proteus server stdio` по profiles из
top-level `[agent_control]`; внутреннего child model/tool loop в Core нет.
`agent_control.surface = task | collaboration | none` задаёт model-facing
tools. `task` и collaboration являются двумя facade над одним экземпляром
service. `ModuleKind::Subagent`, `modules.subagent` и catalog implementation
удалены; текущий статус описан в [subagents.md](subagents.md).

## Structural Absence

Если selection отсутствует, registry подставляет host-owned neutral/fail-closed
объект. Он нужен, чтобы runtime имел полный typed graph, но:

- не имеет `module_id`;
- не появляется в catalog;
- не читает `module_config`;
- не получает special callbacks;
- не используется как fallback после ошибки выбранного component export.

Это принципиально отличает отсутствие реализации от «стандартного модуля».

## Reference Process Module

`proteus-reference-module` содержит behavior selectors и model implementations
и может подтвердить несколько exports одного component. Он использует тот же
protocol, что внешний процессный модуль. Его Rust helper traits в
`proteus-contracts::process_module` действуют только внутри executable и не
являются host ABI.

Проверка всех identities:

```bash
cargo test -p proteus-reference-module --test conformance
```

Тест выполняет не только handshake: он вызывает реальные file/search/patch/
memory/policy/context/preparation/workflow paths, включая callbacks.

## Единый Образец Реализации

Общие данные и правила взаимодействия имеют одного владельца. Алгоритмы
разных реализаций остаются самостоятельными, даже если они находятся в одной
программе или каталоге. Так изменение одного алгоритма не заставляет менять
соседний, а общие данные не расходятся между сторонами протокола.

Правила процессной границы поддерживаются в одном месте:

- форматы данных, версии и имена методов принадлежат `proteus-contracts`;
- стандартные контракты, правила выбора и разрешённые обратные вызовы собраны в
  `proteus_contracts::standard_process_authority::PROCESS_CONTRACT_AUTHORITIES`.
  Core передаёт эту таблицу при создании связи; транспорт не выбирает правила за хост;
- реализация слота ищется через `ProcessComponentBinding::export`, а параметры
  запуска остаются в конфигурации Core;
- имя и версия в каталоге берутся из проверенной записи реализации, без
  повторного определения версии по типу записи;
- адаптеры используют общий `ProcessExportClient`; разбор и формирование
  обратных вызовов находятся в `process_adapters::host_rpc`.

Для общих протокольных правил действует следующий образец:

| Правило | Владелец и источник | Пример использования | Проверка |
|---|---|---|---|
| Имя слота в каталоге | `proteus_contracts::domain::ModuleKind::as_str` | `slot::MODEL` получает строку от `ModuleKind::Model`; конфигурация и описание связей используют тот же источник | `module_swap`, `config_profiles` |
| Формат идентификатора сообщения | `proteus_module_protocol::v1::parse_wire_id` | Core и Rust-модуль используют общий разбор; `h:1:0` — `initialize`, `m:1:1` — обратный вызов модуля | `v3::wire_id`, `broker_v1`, проверка модуля |
| Форма сообщения JSON-RPC | `proteus_module_protocol::v1::parse_component_frame` | Core и Rust-модуль получают `ComponentFrame` с запросом, уведомлением или ответом; содержимое запроса сохраняется без изменений | `v3::frame`, `broker_v1`, проверка модуля |

`ModuleKind` описывает виды записей каталога, но не все процессные контракты и
не правила выбора. Например, слот `context_provider` имеет процессный
контракт, хотя отдельного варианта `ModuleKind` для него нет. Общий разбор
идентификатора проверяет его форму; принимающая сторона затем проверяет
направление, принадлежность текущему запуску, допустимость нуля и связь с текущим
вызовом. Общий разбор сообщения проверяет форму, обязательные поля и непустое
имя метода. Допустимость метода, состояние вызова, отмену и завершение
проверяет принимающая сторона.

Вспомогательный код модуля использует общий тип данных напрямую, если передаёт
те же данные через ту же границу. Например, `context-pack`, `skill-pack`,
процессный модуль и адаптер Core используют один `ProcessContextProviderInput`.
Отдельный тип нужен, когда данные различаются: `ContextBuilderModuleInput`
содержит настройки реализации, которых нет в `ProcessContextInput`.
Не следует повторять одинаковые поля или возвращать удалённые имена типов.

Для `PolicyModule` процессный модуль и реализации используют
`PolicyModuleInvocationContext` и `PolicyModuleVisibilityContext` из
`proteus-contracts::process_module`. Эти типы описывают внутренний обмен Rust
и несут настройки реализации; внешние `ProcessPolicyEvaluateInput` и
`ProcessPolicyVisibilityInput` задают данные протокола слота `policy/v1`.
Общие типы описывают данные, а разбор настроек и принятие решения остаются за
каждой реализацией правила.

Критерий чистки — самостоятельность реализации: изменение её алгоритма в
рамках действующего контракта не требует правок другой реализации. Общий
каталог, библиотека или процесс не делают разные алгоритмы одной
ответственностью. Стандартизируются контракты, данные и правила обмена;
внутреннее устройство алгоритма остаётся решением его автора.

Общую вспомогательную функцию выделяют, когда у поведения один владелец и
одинаковый смысл. Небольшое повторение разбора данных или вызова `build_json`
в независимых реализациях допустимо. Перед объединением нужно проверить,
не начнёт ли изменение настроек одного модуля скрыто менять другой. Совпадение
полей разных типов данных ещё не означает, что они описывают одну границу.

Адаптер слота сохраняет маршрутизацию вызовов, условия текущего вызова,
отмену, ограничения по времени и различия в ошибках. `workflow` передаёт
готовый `ModelFailure` в данные ошибки RPC. Общие model callbacks hook/tool
передают тот же typed failure через `OperationHost`, сохраняя invocation owner.
В reference-модуле `model_aware_call` упаковывает обратные вызовы workflow,
hook и tool в JSON и восстанавливает `ModelFailure` из данных ошибки. Для обратных вызовов
`context` используются обычные ошибки; совпадение формата JSON не повод
изменять их смысл.

В исходниках отдельно держат DTO/contract, подключение и dispatch, сам
алгоритм и крупные tests. Маленький связный adapter может оставаться одним
файлом; универсальный framework или обязательное число файлов не требуются.
При чистке выбирается существующий канонический тип/helper, все consumers
переводятся на него, а повторное объявление удаляется в том же изменении.
Проверки выбираются по [матрице](../development/testing.md#evidence-matrix),
включая conformance и swap при изменении process boundary.

### Как Проследить Один Вызов

Пример — вызов `search` для выбранного export `tool/rg_search`.
Эти файлы показывают путь от общего slot до конкретного алгоритма:

| Шаг | Где смотреть | Ответственность |
|---|---|---|
| Контракт слота | [tool.rs](../../crates/proteus-contracts/src/contracts/tool.rs) и [process_slots.rs](../../crates/proteus-contracts/src/contracts/process_slots.rs) | Общий `tool/v1` принимает `ToolCall` и возвращает `ToolResult`; canonical `SearchQuery` принадлежит [domain/search.rs](../../crates/proteus-contracts/src/domain/search.rs), не отдельному slot. |
| Подключение выбранного export | [components.rs](../../crates/proteus-core/src/core/module_catalog/components.rs) и [tool.rs](../../crates/proteus-core/src/process_adapters/tool.rs) | Catalog регистрирует process tool provider; `list` обнаруживает `search`, `tools.enabled` включает его. Generic adapter вызывает `invoke`. |
| Вызов компонента | [client.rs](../../crates/proteus-core/src/process_adapters/client.rs) и [broker.rs](../../crates/proteus-module-protocol/src/v1/broker.rs) | `ProcessExportClient` передаёт typed запрос и ссылку на export в `ComponentBroker`; broker управляет вызовом и общим process lifecycle компонента. |
| Выбор export внутри модуля | [dispatch.rs](https://github.com/Proteus-harness/Proteus-modules/blob/main/components/process-module/src/dispatch.rs) и [exports.rs](https://github.com/Proteus-harness/Proteus-modules/blob/main/components/module-runtime/src/exports.rs) | Процессный модуль находит export по `slot/module_id`, проверяет метод и выбирает tool по `call.name`; результат упаковывается в `ProcessToolInvokeResponse`. |
| Алгоритм reference-модуля | [rg-search/src/tool.rs](https://github.com/Proteus-harness/Proteus-modules/blob/main/context_provider/rg-search/src/tool.rs) и [lib.rs](https://github.com/Proteus-harness/Proteus-modules/blob/main/context_provider/rg-search/src/lib.rs) | Adapter формирует `SearchQuery` из args/cwd; `run_rg` выполняет поиск. [provider.rs](https://github.com/Proteus-harness/Proteus-modules/blob/main/context_provider/rg-search/src/provider.rs) использует тот же локальный алгоритм для чтения контекста. |

Один configured component может содержать несколько exports и общий процесс,
но каждый вызов указывает конкретный export. Алгоритм `rg` можно заменить
другой реализацией того же tool/provider contract и выбрать её export в config
без изменения core или соседних modules.

При сборке каталога ошибка запуска или `list` одного tool export указывается
в диагностике этого компонента. Core собирает рабочий набор из найденных
инструментов. Если выбранное имя так и не найдено, сборка останавливается и
указывает имя инструмента и ошибки обнаружения. Обнаруженные дубли имён
по-прежнему считаются неоднозначной конфигурацией.

## Как Добавить Модуль

1. Найти slot contract в `proteus-contracts`.
2. Проверить authority в `proteus-contracts/src/standard_process_authority.rs`.
3. Реализовать executable без зависимости от `proteus-core`.
4. Добавить component export и explicit selection.
5. Пройти component conformance и slot boundary test.
6. Для заменяемого behavior добавить swap evidence.
7. Обновить этот документ и [configuration.md](../guides/configuration.md).

Если нужного process contract ещё нет, сначала проектируется весь slot. Нельзя
добавлять one-off builtin, dylib или исключение по `module_id`.
