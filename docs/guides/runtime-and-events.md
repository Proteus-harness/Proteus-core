# Runtime И Events

Runtime состоит из `AgentRuntime`, long-lived `SessionState`, immutable-per-turn
`RuntimeSnapshot`, `RuntimeRegistry`, generic `ExecutionContext`,
chat-specific `AgentWorkflowContext`, event sink и session store. `Workflow`
выбирает agent algorithm; Core ведёт session/turn lifecycle и предоставляет
execution mechanisms.

## Режимы Запуска

Интерактивный REPL:

```bash
cargo run --bin proteus
cargo run --bin proteus -- --interactive
```

Для полноэкранного чата используйте `proteus --config codex tui`.
Команда запускает дочерний HTTP/SSE app-server и отдельный Rust-клиент
`proteus-tui`. Чтобы продолжить последний чат проекта, добавьте `-c` после `tui`.
[Подготовка клиента и клавиши](terminal.md).

Одна задача:

```bash
cargo run --bin proteus -- summarize project
cargo run --bin proteus -- --plan summarize project
cargo run --bin proteus -- --auto apply patch
cargo run --bin proteus -- --permission-mode normal summarize project
```

Диагностика окружения без запуска turn'а:

```bash
cargo run --bin proteus -- init coding
cargo run --bin proteus -- doctor
```

Диагностический повтор сохранённого model request без workflow:

```bash
cargo run --bin proteus -- --config codex replay prompt \
  "/path/to/session-dir-or-journal.jsonl" \
  [--exchange-id <id>] [--allow-hosted-tools] [--json]
```

`init [coding|codex|full|safe]` создаёт TOML profile в default config file
(`~/.config/Proteus-harness/configs/config.toml`) или в путь, переданный через
`--config` (явный `.json` получает JSON). Если `--config <name>` передан как bare name, init пишет строгий
named config `<name>.config.toml` в default config dir. `coding`, `codex` и
`full` включают real-provider coding profile с reference process tools после
`./install.sh`, `safe` использует fake model.

`doctor` проверяет default/explicit config, process components/exports и
доступность их команд, выбранные module ids, активный model provider, наличие секрета
провайдера, внешние команды вроде `rg`, runtime timeout'ы, event log path и
tool registry. Для inventory `doctor` может запускать выбранные model/tool
components и выполнять bootstrap `describe`/`list` и handshake; model request
или behavioral turn он не делает. Остальные selections проверяются
декларативно; полный strict handshake всех exports проверяет conformance gate.

Явный рабочий каталог:

```bash
cargo run --bin proteus -- --cwd /path/to/project summarize project
```

Headless app-server для внешнего UI:

```bash
cargo run -- server stdio
cargo run -- server http --port 8787
```

`server stdio` читает JSONL-команды из stdin и пишет JSONL-события/ответы в stdout. Это транспортный слой в `crates/proteus-core/src/app_server/stdio.rs` поверх `crates/proteus-core/src/app_server.rs`, а не новая runtime-логика.
Без флагов `server stdio` возобновляет последнюю workspace session; `--new-session` принудительно стартует свежую (так subagent process runner запускает детей), `--resume-session <dir>` возобновляет конкретную. Флаги взаимоисключающие. Для дочернего процесса runner передаёт `--parent-session-id <UUID>`; этот аргумент допустим только вместе с `--new-session server stdio`. Непосредственный родитель сохраняется в необязательном `parent_session_id` файла `session.json` и в кратком каталоге сессий. Resume, ClearHistory и NewSession сохраняют эту связь; повторно использовать idle-процесс можно только внутри той же родительской сессии, роли и workspace. Обычный запуск последней сессии пропускает дочерние сессии.
Обычный one-shot и line-oriented REPL сами запускают локальный
`server stdio`: product turns больше не строят `AgentRuntime` в CLI. Финальный
`AgentOutput`, progress, approval и typed user-input проходят JSONL protocol,
а терминальное форматирование принадлежит клиенту. Для сохранения прежней
session-семантики product client запускает свежую session, если пользователь
явно не передал `--resume-session`.
`server http` поднимает HTTP/SSE transport в
`crates/proteus-core/src/app_server/http.rs` поверх той же границы. Loopback
может работать без token для local debug; любой non-loopback bind без непустого
token отклоняется до запуска runtime и bind.

Для process supervisor предусмотрен `server http --port 0 --ready-stdout`:
после сборки runtime и фактического bind сервер печатает и flush-ит одну JSON
строку `{"type":"http_ready","origin":"http://127.0.0.1:<port>"}`. Остальные
строки stdout остаются диагностикой; credential в readiness не входит.
В этом режиме supervisor может передать абсолютный каталог нужной вкладки в
`PROTEUS_HTTP_PREFERRED_SESSION`: Core сначала пытается открыть её вместо
последней сессии workspace. При недоступном адресе действует обычный выбор
последней непустой сессии проекта либо новой. Сохранённая сессия другого
проекта не меняет `/bootstrap.cwd` или workspace нового чата без источника.
Явные `--resume-session` и `--new-session` имеют приоритет. Без
`--ready-stdout` переменная не участвует в выборе.
Supervisor передаёт `--token` и нужные `--allow-origin` явно; для проверки
и завершения есть `/bootstrap` и authenticated `POST /shutdown`.
[Приложение](https://github.com/Proteus-harness/Proteus-desktop/blob/main/README.md) запускает сервер с собственным
token и завершает его сигналом группе процессов; при аварийном выходе клиента
сервер получает `SIGTERM` через `PR_SET_PDEATHSIG`.

## ACP Для Редакторов

```bash
proteus --config codex server acp
# из checkout после cargo build -p proteus-core -p proteus-reference-module:
target/debug/proteus --config /absolute/path/to/config.json server acp
```

`server acp` реализует стабильный **Agent Client Protocol v1** через официальный
Rust SDK `agent-client-protocol = 2.1.0`. Версия SDK отличается от wire
`protocolVersion = 1`; draft v2 и unstable features не включены. Transport —
UTF-8 JSON-RPC 2.0, один JSON на строку stdin/stdout. stdout содержит только
протокол, диагностика идёт в stderr. Реализация находится в `app_server/acp/`
поверх `AgentAppServer`; modules, tools, policy и model выбираются обычным config.

Пример [custom agent в Zed](https://zed.dev/docs/ai/external-agents#custom-agents)
для установленного Proteus в `settings.json`:

```json
{
  "agent_servers": {
    "proteus": {
      "type": "custom",
      "command": "/absolute/path/to/proteus",
      "args": ["--config", "codex", "server", "acp"],
      "env": {}
    }
  }
}
```

Укажите абсолютный путь к исполняемому файлу; для собственной сборки вместо
`codex` можно передать абсолютный путь к config. Provider credentials/OAuth и
model settings настраиваются в Proteus до запуска, отдельного ACP login нет.
После добавления выберите Proteus в меню нового agent thread. Внешний UI Zed
не входит в automated gate; wire integration проверяется настоящим stdio
процессом с локальными process modules.

| Surface | Поведение |
|---|---|
| `initialize` | Handshake v1, описание агента и capabilities; до него session methods отклоняются |
| `session/new` | Свежая независимая Proteus session; `cwd` — существующий абсолютный каталог из запроса, `mcpServers` добавляются только в config этой сессии |
| `session/prompt` | Text и resource links, один активный prompt на session; независимые sessions могут выполняться одновременно |
| `session/update` | Текст и reasoning, начало/результат tool calls; completed message дополняет streamed prefix, не дублирует его |
| `session/request_permission` | `allow_once` / `reject_once` через действующий ApprovalTransport; отменённый/неверный ответ не разрешает исполнение |
| `session/cancel` | Отмена текущего run; после settlement и последних updates исходный prompt получает `stopReason: cancelled` |
| `session/set_mode` | `plan`, `normal`, `full_access` — permission modes Proteus (`auto` принимается как прежний режим); смена во время активного prompt отклоняется |
| `session/set_config_option` | Селекторы `model`, `reasoning_effort`, `mode`; полный обновлённый список возвращается в response и `config_option_update` |
| `session/update: plan` | Успешный tool result с metadata `plan: [{step, status}]` отображается как план; статусы `pending`, `in_progress`, `completed`, пустой список очищает план |
| EOF/ошибка transport | Все sessions отменяют активные runs и дожидаются записи terminal state |

`session/new` возвращает стандартные [ACP config options](https://agentclientprotocol.com/protocol/v1/session-config-options):
режим прав, модель и доступные уровни рассуждений. Выбор использует тот же
provider-owned catalog и runtime settings, что HTTP/stdio. Скрытые модели не
предлагаются, кроме уже выбранной. Смена модели сразу обновляет доступные efforts
и их выбранное значение; `Default` (`_default`) убирает явный effort, `none`
отключает рассуждения вместе с summary/budget. Если модель не предоставляет
efforts, отдельный селектор рассуждений не публикуется.
Wire values конкретных уровней имеют вид `effort:<provider value>`, чтобы
произвольный provider effort не конфликтовал с `Default`.

Без model discovery список моделей берётся из профилей того же provider в
config, уровни — из `reasoning_efforts`, настроенного default и текущего значения.
Это не полный список моделей удалённого proxy; одну настроенную модель меню
покажет одним вариантом. При ошибке live catalog модельные селекторы не
подменяются конфигом, причина выводится в stderr. Все изменения относятся к
текущей сессии, не переписывают config и отклоняются до завершения активного
ACP prompt. Неизвестные ids/values и неверный тип значения возвращают ошибку
до изменения настроек. `mode` и `session/set_mode` синхронизированы.

План проецируется только из metadata успешного результата tool, после обычного
policy/tool execution path. Он не зависит от имени tool или module id;
невалидная presentation metadata не превращает успешный tool в ошибку.
ACP priority для всех шагов — `medium`: исходный plan не задаёт приоритетов.

Resource link передаётся модели как имя и URI, без скрытого чтения файла или
загрузки URL. Editor stdio MCP проходит тот же discovery, `ToolRegistry`,
`ToolSafety` и policy, что `tools.mcp_servers`; env берётся из переданного
descriptor, имена серверов не могут повторять config или друг друга.
Agent не вызывает client `fs/*` и `terminal/*`: используются tools выбранной
сборки и её рабочий каталог, несохранённые буферы редактора отдельно не читаются.

Не заявлены `session/load`, list/resume/fork, images/audio/embedded resources,
HTTP/SSE MCP и authentication methods. Неподдержанный
метод возвращает JSON-RPC error; неподдержанный prompt block отклоняется до
admission. Structured `request_user_input` выводит явное сообщение о недоступной
форме и получает пустой ответ через существующий transport, чтобы не ждать
таймаута. Это не полноценный question UI; ответы на формы через ACP не реализованы.
История выполненных turns сохраняется обычным journal и доступна другим
Proteus clients. Пустая сессия без turn не материализует journal на диске.
`--new-session`, `--resume-session`, `--interactive` для ACP запрещены: lifecycle
задаёт клиент. CLI `--cwd` не заменяет обязательный `session/new.cwd`.

При потере runtime events адаптер отменяет run и возвращает ошибку: append-only
ACP stream не восстанавливается слепым повторением app-server snapshots.
Правила протокола: [session setup](https://agentclientprotocol.com/protocol/v1/session-setup),
[prompt/cancel](https://agentclientprotocol.com/protocol/v1/prompt-turn).

## Slash-команды

Построчный REPL, TUI и приложение используют общий каталог выбранной сборки.
В TUI нажмите `Ctrl+P` для поиска по командам клиента и Core. При вводе `/`
появляются подсказки. Модели доступны по `Ctrl+X`, затем `M`. В приложении
`/` открывает подсказки; стрелки выбирают команду, Tab дополняет имя, Escape
закрывает список. Enter дополняет неполное имя, а полную команду отправляет.
`//текст` отправляет буквальное `/текст` агенту. Неизвестная команда даёт ошибку,
а не превращается в запрос модели.

```text
/help
/status
/history
/clear
/usage
/remember [preference|fact] <content>
/model [MODEL]
/mode [normal|plan|full_access]
```

Это host-owned служебные команды: они используют существующие backend операции,
без Workflow и model call. `/help` показывает актуальный каталог, `/status` —
config summary, `/history` — длину live history, `/usage` — расход. `/model` и
`/mode` без аргумента показывают состояние, с аргументом меняют его.
`/clear` очищает live history projection и, если подключён `SessionStore`,
append-ит canonical empty replacement в journal. `/remember` запускает
отдельную top-level execution на стороне app-server,
атомарно bind-ит enabled `remember_fact` через `BoundTools` и минует Workflow.
Запись проходит обычные policy/approval/safety, cancellation и tool journal;
отдельного memory service bypass нет. Первое слово
интерпретируется как kind (`preference` или `fact`), остаток идёт как content.
Если первое слово не распознано — всё считается `fact`.

Каталог также содержит команды enabled tools и profile prompt-команды:

- **Tool**: module-owned команда вызывает зарегистрированный tool с
  `{"arguments":"остаток строки"}` через обычные policy, approval, safety,
  cancellation и execution recorder. Она не создаёт chat Turn и требует idle
  session в app-server. На время исполнения обычный Send и вторая module-команда
  отклоняются; остановка использует тот же active run. Регистрация команды не
  даёт новых host прав и не делает tool доступным модели.
- **Prompt**: конфигурация разворачивает `$ARGUMENTS` в текст; CLI/приложение
  отправляют результат обычным Send с текущими model/mode. Это один обычный ход,
  не скрытый дополнительный model call. [Настройка](configuration.md#prompt-команды).

`command_catalog` и `execute_command { text }` доступны через stdio и
`POST /request` с выбранной session. Ответ исполнения — typed `display { text }`
либо `prompt { text }`. Сам `Send` не разбирает slash: API caller может передать
любой буквальный текст. `/exit` и `/quit` остаются локальными командами CLI,
не backend-командами; их имена зарезервированы и не могут быть profile/tool
командами. Алиаса `/reset` нет. Пустой результат prompt expansion отклоняется
до отправки и сохраняет черновик.

В приложении вывод `display` показывается как локальное служебное сообщение,
не записывается в разговор и не отправляется модели; tool effects сохраняются
отдельно в canonical journal. Ошибка сохраняет черновик. Slash-команды пока
текстовые: прикреплённые изображения нужно отправить отдельно, они не теряются.

## Event Log

По умолчанию config задаёт относительный путь:

```text
.proteus/events.jsonl
```

Путь настраивается через:

```json
{
  "event_log": {
    "path": ".proteus/events.jsonl"
  }
}
```

Если runtime знает путь config-а, относительный `event_log.path` считается от
config store root, то есть рядом с `sessions`. Для default layout
`~/.config/Proteus-harness/configs/config.toml` путь `.proteus/events.jsonl` превращается в:

```text
~/.config/Proteus-harness/.proteus/events.jsonl
```

Если config path неизвестен, fallback остаётся старым: путь считается от
рабочей директории (`cwd`).

Event log является трассой runtime-событий. Каждая JSONL-строка содержит `EventEnvelope`, а не голый `Event`:

```text
schema_version
event_id
session_id
thread_id
turn_id
seq
timestamp_ms
event
```

`EventEmitter` создаёт envelope один раз перед fan-out, поэтому durable JSONL log и live sinks получают один и тот же `event_id`, `seq` и timestamp для одного logical event. `turn_id = null` используется для событий уровня session, например `SessionStarted`. Это событие несёт `session_id`, `cwd`, а также startup metadata для клиентов: активную `model` и `session_dir`, если session store подключён.

По умолчанию `event_log.persist_deltas = false`: streaming delta events
(`AssistantTextDelta`, `AssistantReasoningTextDelta`, `AssistantToolArgsDelta`,
`AssistantReasoningDelta`)
не пишутся в durable JSONL, но продолжают идти в live broadcast sinks для UI.
Текущая форма `EventEnvelope` имеет `schema_version = 2`.
Envelope создаётся до фильтрации, поэтому durable log может иметь
non-contiguous `seq`. `seq` относится к полному runtime event stream, а не
только к persisted subset.

`AssistantReasoningDelta` передаёт анонимный summary/status провайдера.
Читаемые reasoning/thinking parts используют отдельный канал:
`ModelStreamEvent::ReasoningDelta {message_id,text}` превращается в
`AssistantReasoningTextDelta` с canonical `message_id` и UTF-8 byte `offset`.
`AssistantReasoningMessageCompleted` содержит полный подтверждённый текст;
он заменяет накопленный live prefix и не повторяется для того же item при
terminal response. Если invocation уже опубликовал анонимный summary, Core
не связывает его по тексту с canonical item и не отправляет дополнительный
completed-readable event для item без идентифицированных reasoning delta.
Это сохраняет один ACP thought stream; identified reasoning по-прежнему
получает completion, а terminal-only readable reasoning — отдельный канал.
Cold history независимо показывает canonical readable parts. Подписи, encrypted/redacted данные остаются `Opaque` и
в этот канал не попадают. Core не разбирает metadata конкретного провайдера.

Сами дельты без `persist_deltas = true` не восстанавливаются после restart,
но читаемые `ContentPart::Reasoning`/`ReasoningSummary` остаются в canonical
history. Live `/history` и cold transcript показывают их отдельной строкой
`role="reasoning"`, не смешивая с обычным assistant-ответом. Все reasoning
parts одного item объединяются; identity строки включает `(message_id,role)`,
поскольку reasoning и ответ могут принадлежать одному canonical message.

Terminal OpenAI Responses сохраняет ordered assistant items и typed
`MessagePhase` (`commentary`/`final_answer`) в canonical response, history и
journal. Live `AssistantTextDelta` несёт canonical `message_id`, optional
typed `phase` и UTF-8 byte `offset` внутри текста сообщения.
`AssistantMessageCompleted` передаёт полный текст того же item и его фазу;
повтор на terminal Response обновляет item по id, не создаёт дубль.
Событие завершения item не означает завершения turn.

Если после завершённых assistant items поток модели возвращает ошибку,
`coding.codex_loop` сохраняет эти сообщения через failure progress. Они остаются
в cold history и следующем запросе к модели с теми же ids и phases.
Завершённые tool calls из этого progress workflow исполняет через обычные
checkpoint/approval/safety до следующего запроса, включая перехват shell → patch.
При отключённых retries calls также обрабатываются, а ход завершается исходной
ошибкой модели. Неполные аргументы не исполняются; повтор завершённого item
с тем же id не создаёт второй вызов.
Для `StreamDisconnected` workflow продолжает тот же ход: подтверждает progress
checkpoint-ом, ждёт backoff и повторяет model request с этой историей.
Каждая попытка — отдельный journal model exchange. Исчерпание бюджета или
неповторяемая ошибка завершают ход как `Error`. Незавершённые текстовые дельты
не становятся history. После внешней отмены или crash workflow не возобновляется
автоматически; уже подтверждённые checkpoints остаются доступны.

В профилях Pi и OpenCode инструменты исполняются после окончательного ответа
модели. При обрыве стрима workflow повторяет только текущий запрос, передавая
уже принятые сообщения и результаты инструментов. Каждая попытка имеет свой
model exchange. Незавершённые аргументы инструмента отбрасываются. У адаптера
Pi потеря сокета и преждевременный конец потока распознаются до обработки
ошибки workflow. Для `pi_loop` предусмотрены три повтора с задержками 2, 4
и 8 секунд. `opencode_loop` использует расписание OpenCode с общим пределом
в десять повторов. Отмена прерывает ожидание; общий deadline хода действует
на все попытки.

Два запроса инструмента с одним `call_id` проходят допуск только один раз.
В сессии идентификатор сохраняет журнал. При работе без журнала runtime хранит
принятые идентификаторы до конца текущего хода, включая период после компакции.
Проверка выполняется перед запуском инструмента и охватывает одновременные вызовы.

Запись результата связывает действие с его `call_id`. После перезапуска
`--resume-session` открывает сохранённую историю для следующего пользовательского
хода. Если внешний процесс успел изменить состояние до записи подтверждения
эффекта, исход проверяют по самому состоянию. Новый вызов с новым идентификатором
может намеренно повторять прежнюю команду.

App transcript экспортирует `message_id` и `phase`; live progress и cold
history сохраняют раздельные commentary/final items. Клиент объединяет
перекрывающиеся /history и SSE ranges по id/offset, а не совпадению текста.
Если provider не классифицирует сообщения, `phase = null`: клиент не
угадывает фазу. Ответ без стриминга проходит тот же item-completion путь.

## Хуки Выполнения

Opt-in `modules.hooks` задаёт упорядоченную цепочку process exports `hook/v8`.
Core вызывает её в восьми точках: `turn_started`, `before_tool_selection`,
`before_context`, `before_model`,
`before_tool`, `after_tool`, `before_stop`, `turn_settled`. Это общая execution boundary: model/tool hooks
действуют также в host callbacks внешнего workflow и при detached tool calls.
Отдельный workflow не обязан повторять их wiring.

В поставляемых профилях Codex и OpenCode хуки сжатия получают
`before_context`, а хуки инструкций модели — `before_model`. Это сохраняет
порядок обработчиков и убирает передачу контекста на заведомо пустые вызовы.

В `[modules.hook_events]` можно задать список событий для конкретного id из
`modules.hooks`. Например, `pi_compact = ["before_context"]` оставляет этому
обработчику только подготовку контекста. Обработчик без списка получает все
события. Core сохраняет подписки в снимке конфигурации хода, чтобы replay применял
тот же порядок и состав обработчиков.

`HookInput.conversation` — nullable read-only snapshot с историей, ревизией и
наблюдениями о контексте. Core читает его для `before_model`, `before_context`
или `before_tool_selection`, когда подписанный обработчик запрашивает снимок.
Для привязки подготовки к ревизии остальным обработчикам достаточно номера
ревизии. По умолчанию журнал сохраняет решения и ошибки без дополнительного
снимка. Для полной трассировки используйте `PROTEUS_HOOK_TRACE=full`. Чтение
ранее записанных полных трасс поддерживается.

`before_model` разрешает заменить только messages/instructions запроса, сохраняя
model, tools, attribution и параметры. После каждого вклада проверяются
canonical identities и capabilities; изменение содержимого существующего
canonical part требует нового `part_id`. `before_tool` выполняется после
проверки аргументов и может остановить вызов с непустой причиной; первая
блокировка завершает цепочку. `tool_arguments` заменяет args без изменения
id/name/surface; новые args повторно валидируются, policy и approval видят
эффективный вызов, исходный Requested остаётся в журнале. В журнале это `HookBlocked`, после неё tools
не запускаются. Разрешение самого hook не заменяет policy/approval/safety path.
`after_tool` меняет только `output`, сохраняя status, error, identity и metadata;
общий лимит вывода runtime применяется и после hook.

`before_stop` — root review успешного кандидата. `continue_turn` с причиной
возобновляет тот же workflow/turn с предыдущей историей и developer instruction;
лимит 8, timeout общий. Кандидат сохраняется до review, финальный `TurnFinished`
приходит только после принятия. Ошибка reviewer сохраняет прогресс, но turn
завершается Error; cancellation/timeout сохраняют фактическую историю.

Перед следующим effect журнал записывает `HookInvoked`: исходный event,
ordered steps с accepted response/error и итоговый event. Ошибка до model/tool
останавливает execution без соответствующего effect. Ошибка после tool
сохраняет фактический исходный результат инструмента и завершает execution
явной ошибкой. Для активной hook chain `ToolEffectRecorded` фиксирует raw result до
ожидания after-tool handler; `ToolResultRecorded` затем фиксирует final result.
При interruption без final история и transcript используют известный raw
outcome. После settlement он доступен следующему turn в живой сессии, включая
runtime без session store. Raw tool result также содержится во входе завершённого hook trace, поэтому
replay не применяет output contribution дважды и не повторяет инструмент.

`turn_started` и `turn_settled` уведомляют обработчики о ходе. Хост сохраняет ошибку
отдельного обработчика в hook trace и продолжает цепочку. Для `turn_settled`
у всех обработчиков вместе есть 5 секунд, в том числе после отмены или тайм-аута
основной работы. Когда срок истёк, хост отменяет текущий вызов и даёт адаптеру
до 500 мс на завершение. Ошибка тайм-аута попадает в trace, остальные обработчики
пропускаются. Затем хост записывает исходный результат хода в `TurnSettled`.
Ожидание подтверждения записей хранилищем учитывается отдельно.

У каждого process export также действует его `timeout_ms`. По умолчанию это
срок workflow плюс 1000 мс или 30000 мс при отключённом тайм-ауте workflow.
Состав и порядок обработчиков определяет snapshot хода.

Журнал связывает дочерние model/tool records с вызвавшим hook/tool. Для
`BeforeContext` сохраняются также
failed и unchanged результаты, которым не нужен changed checkpoint.
Hook traces доступны через [`GET /analysis`](inspect.md#анализ-сохранённого-хода).
Пример подключения хуков —
[`hooks.config.toml`](../../examples/configs/hooks.config.toml).

## Файлы Сессии И Durable Snapshots

Если runtime запущен с config path, рядом с config root создаётся дерево
`sessions/<workspace>/<session>/` (подробно про layout, resume и lifecycle —
раздел «Session Store» ниже). Source of truth — `journal.jsonl`, где одна
строка является строгим record schema v21 с `record_id`, монотонным
`session_seq`, timestamp, mandatory session id, optional execution/thread/turn
ids, `kind` и payload. `TurnOpened`, context, model и tool facts требуют
`ExecutionId`; history/settlement остаются chat facts без execution owner.
Detached execution facts имеют execution id, но не выдумывают thread/turn.

Journal фиксирует `turn_opened`, typed `hook_invoked`, revisioned `history_mutated`,
пару `context_request_recorded` / `context_response_recorded`, точные shaped
model request/completed items/terminal response, tool request/approval/resolution/result и
`turn_settled`. Conversation history для resume получается fold-ом
`history_mutated`; request-scoped context в неё не попадает. Compaction пишет
append-only replacement с lineage и не удаляет исходные records.

App-server строит reconnect/cold transcript из того же journal. Root
`turn_settled` со статусом `error`, `canceled` или `timeout` проецируется в
terminal system message `AppServer <status>: ...` (`AppServer error: ...`,
`AppServer canceled: ...`, `AppServer timeout: ...`): непустой сохранённый
`error` имеет приоритет, иначе используется status-specific fallback.
Приложение показывает такую запись как итог хода: ошибку — красной карточкой
с текстом, таймаут — предупреждением, остановку — приглушённой пометкой. Пока turn жив,
эта запись не проецируется поверх in-memory progress, поэтому live event и
durable readback не создают две одинаковые ошибки.

Payload до 256 KiB хранится inline. Более крупный JSON до 64 MiB выносится в
`blobs/<sha256>.json`; при чтении проверяются путь, размер и SHA-256. Оборванная
последняя JSONL-строка отбрасывается и удаляется перед следующим append, а
corruption в середине файла завершает load ошибкой. Sensitive JSON keys
редактируются до записи.

`config_snapshot.json` — последний turn/persist snapshot resolved runtime
config для этой сессии. Текущая `schema_version = 8`; неизвестные и старые
формы отвергаются без compatibility reader-а. `active_provider`, если задан,
содержит id точного профиля из `providers`.
При его отсутствии сборка не создаёт model adapter; обращение к модели
завершается явной ошибкой. Наличие невыбранных provider profiles само по себе
не включает модель.
Snapshot перезаписывается при открытии существующей сессии и при принятии user
message. В snapshot входят profile name, active provider, актуальные model/ref
и reasoning config, выбранные module ids, список зарегистрированных tools с
source/spec, `agent_control_surface`, default permission mode и
`approval_available` — фактическая возможность transport запросить approval.
Она влияет на policy visibility tools с решением Ask и сохраняется для replay. Каждый
`turn_opened` дополнительно содержит snapshot того же
`RuntimeSnapshot`/`ModuleEpoch`. Private admission Core один раз атомарно
захватывает assembly snapshot вместе с effective `model_ref`, reasoning и
permission mode и фактической approval availability в immutable
`ExecutionAdmissionSnapshot`; Turn journal, model
binding, policy и Workflow используют только эти значения до settlement.
При сборке journal snapshot Core копирует сохранённые metadata и сразу
подставляет admitted settings и свежий список tools. Старые схемы tools перед
заменой не копируются. `Tool::spec()` и `model_visible()` по-прежнему читаются
для текущего registry при каждом admission; schema v8, timestamp сохранённой
конфигурации и правила выбора прав остаются прежними. Локальный release probe
этого участка: `scripts/test.py -p proteus-core --lib --release snapshot_refresh_cost
-- --ignored --nocapture --test-threads=1`; он сравнивает refresh snapshot, а
не время всего хода или FPS приложения.
`AgentRuntime::execute_tool`, включая app-server `/remember`, использует тот же
capture primitive и удерживают selected capability до terminal result. Поэтому concurrent `/model`, `/mode`, `/effort`,
`/reasoning` или reload относятся уже к следующей execution и не создают смесь
старого registry с новыми overrides.

В памяти `RuntimeSnapshot` дополнительно держит неизменяемый `AssemblyPlan`
рядом с созданным из него `RuntimeRegistry`. Начальная сборка и reload передают
их только единым `PreparedAssembly`, поэтому diagnostics не могут увидеть
новый план со старым registry. Сам план не дублируется в canonical journal:
replay использует компактный `SessionConfigSnapshot` schema v8 с точными module
ids и зарегистрированными tools, включая их `supports_parallel_tool_calls`.

`RuntimeSnapshot` — snapshot assembly/configuration, а не checkpoint
вычисления. Он не содержит program counter, stack или suspended Workflow
future и не позволяет продолжить оборванный call после crash. Текущий Turn
удерживает один coherent snapshot до завершения; реализованный
`ExecutionContext` bind-ится из него один раз. Top-level operations bind-ят
`BoundTools` ровно один раз, но не создают `ExecutionContext`.

Если у runtime есть `SessionStore`, top-level tool operation пишет canonical
`ToolCallRecorded`/`ToolResultRecorded` с одним `execution_id` и без
`thread_id`/`turn_id`. Она не пишет `TurnOpened`, `HistoryMutated` или
`TurnSettled`, не меняет conversation history и не испускает fake Turn events.

Полный формат и границы replay описаны в
[canonical-turn-data.md](../architecture/canonical-turn-data.md).

Ключевые события текущего workflow:

- `SessionStarted`;
- `TurnStarted`;
- `TaskReceived`;
- `ContextBuilt`;
- `ModelRequestPrepared`;
- `ModelResponseReceived`;
- `TokenUsageUpdated`;
- `ToolCallRequested`;
- `ApprovalRequested`;
- `ApprovalResolved`;
- `ToolFinished`;
- `SubagentStarted`;
- `SubagentSessionBound`;
- `SubagentFinished`;
- `TurnFinished`;
- `Error`.

`apply_patch` фиксируется обычным `ToolFinished`, как любой другой process tool;
отдельного patch event path нет.

Запись памяти через `remember_fact`, в том числе `/remember`, фиксируется
обычными tool facts/events с host-owned attribution/cancellation. Автоматическое
чтение — context provider; фоновой post-turn записи и отдельного memory event
path нет.

`SubagentStarted` и `SubagentFinished` описывают live-работу process peer-а:
роль, краткое описание, статус, число итераций и
`child_thread_id`. Эти события приходят в envelope родительского `thread_id`,
потому что пользовательский turn остаётся родительским. Tool-события
дочернего Proteus (`ToolCallRequested`, `ToolCallResolved`, `ApprovalRequested`, `ToolFinished`)
приходят отдельными envelope с `thread_id = child_thread_id`. Streaming
text-дельты peer-а process bridge наблюдает только для partial summary при
cancel/timeout и не пере-эмитит в root event stream. Дополнительно и
`TurnProgress`, и интерфейс приложения фильтруют `AssistantTextDelta` по `thread_id`
хода — дельты чужих threads в основной текст не подмешиваются.

`SubagentStarted` ещё не обещает доступную durable session. После
authoritative `SessionStarted` ребёнка и начала readable turn runner публикует
`SubagentSessionBound { child_thread_id, session_id, session_dir }`. Поле
`AppTranscriptSubagent.session` содержит typed ref; при отсутствии binding
оно остаётся `None`. Результат `task` сохраняет ref в
`ToolResult.metadata.subagent_session` без копирования истории ребёнка.
Все facade поколения (`task`, `spawn_agent`, idle `followup_task`) также
сохраняют immutable `SubagentSessionBoundRecorded` в canonical journal с
явным `source_call_id` исходного вызова. Fact допускается после settlement
parent turn; cold display projection восстанавливает ссылку непосредственно
на строке исходного tool. Диагностический event log для этого не читается,
`wait_agent` не является условием доступности ссылки. Завершённый tool call
`spawn_agent` означает успешный запуск, а не завершение самого ребёнка.
Поздний binding в idle parent запускает одно coalesced обновление completed
read cache: одновременно работает не больше одной проекции и одного pending
повтора. Обновление проверяет исходный baseline и отсутствие нового active
run; частичный следующий turn не попадает в completed history. Polling
истории и дополнительный child runtime для этого не создаются.
Просмотр выполняется readonly через `/history/page?session_dir=...`; запускать
второй writer/resume поверх работающего child runtime не требуется.

Основной интерфейс показывает субагента компактной строкой со статусом,
ролью и описанием. При task surface `SubagentStarted` связывает строку с
вызовом `task`; при collaboration surface — с `spawn_agent` или terminal
`followup_task`. Начальный queued state не содержит session link. После
`SubagentSessionBound` строка открывает readonly историю ребёнка в соседней
панели. Полная история и список вложенных tools не дублируются в родителе.

Collaboration child может жить дольше родительского turn-а: окончание
`spawn_agent` завершает только tool call, а фоновая строка принимает lifecycle
события до `SubagentFinished`. Terminal `followup_task` возобновляет тот же
`child_thread_id` и ту же durable session. Вложенные tool-события используют
`EventEnvelope.thread_id = child_thread_id`; summary foreground-ребёнка
остаётся обычным `ToolResult` вызова `task`. Collaboration completion приходит
через `wait_agent`, а `list_agents` хранит retained status без terminal payload.

`task` возвращает успешный `ToolResult` только для lifecycle `completed`.
Любой другой статус, включая `unknown`, виден в error-тексте вместе с
предупреждением о возможной неполноте summary и уже выполненных действиях.
Partial summary, доступный `task_id` и сведения о worktree остаются в том же
error-поле, чтобы model-facing `text_or_status()` не скрыл их при выборе error.
Это не утверждение об откате действий и не команда автоматически повторять
задачу. Typed status и ссылки на child session сохраняются в metadata.
Общий output/error budget продолжает действовать и может усечь этот текст.

Вызовы `send_message` и running `followup_task` попадают в bounded адресный
mailbox process peer-а. Runner передаёт typed envelope persistent peer-у через
stdio на границе app-server turn-а. Если успешный terminal response обогнал
принятое сообщение, adapter продолжает ту же logical generation следующим
peer turn; явный cancel вместо этого закрывает очередь и имеет приоритет.
`followup_task` для idle terminal record запускает resume по прежнему task id.

Role timeout включает ожидание startup identity, начальную запись stdin и
`NewSession` при fresh reuse; resume по `task_id` сохраняет прежнюю session.
Fresh task получает новую durable session в том же OS process: прежняя история
не очищается и остаётся доступна для просмотра. Cancel grace
включает отправку `Cancel`. Прерванный JSONL write завершает peer и лишает его
resumable binding. Резервации pending, resume и facade Starting принадлежат
guards до передачи detached execution/monitor: drop ожидающего spawn не
оставляет вечный занятый слот.

Для reload посреди turn app-server держит `SubagentStarted`/`SubagentSessionBound`/`SubagentFinished`
и вложенные child tools в `TurnProgress.snapshot()`. `/history` отдаёт это как
опциональное поле `subagent` у transcript message. Клиент сливает его с
соответствующей строкой facade tool. Committed display добавляет к исходному
tool row `child_thread_id` и `subagent_session` из canonical binding fact;
foreground `task` сохраняет тот же ref в `ToolResult.metadata`. Вложенная
child history в родителе не хранится.

Collaboration background cards app-server держит отдельно от progress текущего
parent turn: следующий `TurnStarted` и `TurnFinished` их не очищают, а snapshot
ограничивает число карточек, nested tools и размер tool payload. Это live
process-resident UI state, не durable transcript: restart app-server-а не
восстанавливает collaboration handles или незавершённые background cards.
Вызов `task` является обычным registry tool. `ToolCallRequested`, approval
events и `ToolFinished` испускает `ToolOrchestrator`; workflow и UI не создают
для него synthetic lifecycle.

Статус tool-карточки в `/history` терминализуется на границах: в committed
history `ToolCall` без парного `ToolResult` отдаётся как `interrupted`
(история пишется в конце хода — «running» там означал бы вечный спиннер у
клиента), живые бегущие вызовы приходят только из `TurnProgress`-хвоста.
Симметрично интерфейс приложения на `TurnOutput`/`Error`/`Shutdown` закрывает все ещё
нетерминальные tool- и subagent-карточки статусом «прервано»: терминальное
событие после конца хода уже не придёт (пропущенный `ToolFinished`, обрыв
SSE между `/history` и подпиской).

`TokenUsageUpdated` испускается workflow module после каждого model request.
Событие содержит оценку input tokens по категориям (`instructions`, `messages`,
`context`, `tool_calls`, `tool_results`, `files`, `patches`, `tool_schemas`) и
фактический `TokenUsage`, если provider adapter вернул usage.
`TokenUsageSnapshot.source` явно различает `estimated`, `provider` и `mixed`; в
штатном workflow это обычно `mixed`, то есть provider totals плюс локальная
оценка категорий. Каждая `TokenUsageCategory` может иметь optional `source`.
Категории с `source = "estimated"` входят в `estimated_input_tokens`;
provider-only строки вроде `provider_cache_read` и `provider_cache_write`
показывают usage telemetry провайдера и не увеличивают локальную оценку prompt
input. Provider usage является source of truth для фактических input/output
tokens и может включать детали вроде cache read/write и reasoning tokens.
Category breakdown остаётся оценкой для UI и исследования context budget; он не
является provider billing source of truth.

Canonical `TokenUsage.input_tokens` включает весь вход модели; cache read/write
поля описывают его части и повторно к `total_tokens` не прибавляются.
Для Anthropic adapter складывает provider `input_tokens`, `cache_read_input_tokens`
и `cache_creation_input_tokens`, согласно
[формату usage](https://platform.claude.com/docs/en/build-with-claude/prompt-caching#tracking-cache-performance).
При SSE начальные значения берутся из `message_start`, а `message_delta`
обновляет только присутствующие счётчики: cumulative output заменяет прежнее
значение, не суммируется с ним. JSON и SSE возвращают одинаковые totals.

Anthropic `stop_reason = "model_context_window_exceeded"` обозначает
[ответ, ограниченный контекстным окном](https://platform.claude.com/docs/en/build-with-claude/handling-stop-reasons#model_context_window_exceeded).
В JSON и SSE он преобразуется в `FinishReason::Length`. Текущий canonical
validator отвергает такой незавершённый ответ; это не отказ входного запроса
`ModelFailureKind::ContextWindowExceeded` и не основание для его автоматического
повтора или compaction.

Новый `CanonicalModelRequest` по умолчанию оставляет `max_output_tokens`
пустым. При подготовке запроса `RequestShaper` использует максимум выбранной
модели, если адаптер его объявил. Workflow может явно запросить меньший бюджет.
Преобразование в HTTP зависит от провайдера. Например, ChatGPT Codex опускает
поле лимита в Responses API. Журнал хранит подготовленный запрос с фактическим
лимитом, в том числе для воспроизведения старых сессий.

Provider prompt cache не является локальным response-cache. Workflow выставляет
`CanonicalModelRequest.cache`, `RequestShaper` оставляет hints только если
активный adapter заявил `supports_cache_hints`, а provider adapter переводит их
в свой API. Provider-neutral `CacheHints.routing_key` задаёт стабильный
namespace запроса без provider wire-знания в workflow. OpenAI adapter переводит
его в request-level `prompt_cache_key` (если provider config не задал явный
override) и при необходимости добавляет `prompt_cache_retention`; стандартный
workflow использует routing key `proteus:session:<session_id>`. Сам key не
гарантирует hit: OpenAI отдельно сопоставляет фактический prefix, поэтому
tools/instructions должны сохранять
общую начальную часть. Workflow размещает заново собранный ephemeral context
перед persistent conversation: при неизменном context следующий turn дописывает
новые сообщения в конец provider-visible input, а не вставляет их перед
cacheable context. Изменение самого workspace context ожидаемо начинает новый
совпадающий prefix. Anthropic получает explicit `cache_control` на
system/tools prefix; top-level automatic cache-control используется только как
fallback, если стабильного prefix breakpoint нет. Runtime никогда не возвращает
старый model response из локального cache:
кэш влияет только на provider-side стоимость/latency и отражается в usage
полях вроде `cached_input_tokens` / `cache_creation_input_tokens`.

Отчёт расхода `GET /usage` строится из canonical journal: каждый
`ModelRequestRecorded` — отдельная строка, парный `ModelResponseRecorded`
добавляет provider usage или ошибку. Повторы и auxiliary exchanges этой session
включены в отчёт; внутренние HTTP-попытки provider adapter-а и отдельные peer
sessions не выдаются за запросы текущего журнала. Отсутствующие сведения о
токенах у ошибочного или незавершённого запроса означают неизвестный расход.
Оценка размера history не подменяет эти данные. `TurnSettled` отмечает отмену
или timeout незавершённых exchanges.

Живой writer обновляет компактную проекцию только после успешной durable записи.
Чтение cold session заново валидирует журнал, не захватывает write ownership,
не исправляет хвост и не меняет файлы. Проекция не содержит prompts, ответов и
аргументов tools. Цены и суммирование по всему чату принадлежат клиенту:
[расширение «Объём сессии»](https://github.com/Proteus-harness/Proteus-desktop-extensions/blob/main/README.md) использует
один публичный snapshot. Тарифы не входят в Core или model contract.

`GET /context?session_dir=<path>` возвращает diagnostic context map для
выбранной session. Это debug/observability surface, а не отдельный источник
runtime truth: фактические totals берутся из `TokenUsage` provider-а, если они
есть, а локальные категории (`instructions`, `messages`, `context`,
`tool_calls`, `tool_results`, `files`, `patches`, `tool_schemas`) остаются
оценкой состава prompt. Provider prompt cache telemetry в этой карте означает
provider-side reuse или creation prompt-prefix/cache entries, а не локальное
переиспользование ответа; такие строки помечаются `source = "provider"`.
Для live session карта использует последний runtime snapshot; после resume или
для cold session она восстанавливается из durable event log, а если usage events
нет - деградирует до оценки по history/event log без provider-only полей.

`GET /context?session_dir=<path>&view=usage` возвращает только объект с полем
`latest_usage` для индикатора окна контекста. Он использует ту же телеметрию,
что и полная карта, без чтения и суммирования истории разговора. Поле равно
`null`, если замеров ещё нет или сессия показывает предварительную историю.

`HistoryCompactionStarted`, `HistoryCompactionCompleted` и
`HistoryCompactionFailed` испускаются вокруг host capability
`prepare_context_json` (`host.context.prepare`). Completed содержит `HistoryCompactionReport`: было ли
реальное изменение, сколько сообщений/tokens было до и после, какой threshold
сработал, источник summary и metadata конкретной preparation strategy. При
`changed = true` в чате появляется отдельная system-строка; по завершении хода
запись восстанавливается из подтверждённой мутации истории, а не дублируется
из журнала событий. Нулевые изменения заметку не создают.

## App Server Boundary

`crates/proteus-core/src/app_server.rs` отделяет UI-клиенты от `AgentRuntime`. Клиент работает с `AppServerHandle`, подписывается на `AppServerEvent` и отправляет команды через transport. Сейчас реализованы локальный `stdio` transport в `crates/proteus-core/src/app_server/stdio.rs` и HTTP/SSE transport в `crates/proteus-core/src/app_server/http.rs`; DTO лежат в `proteus-contracts::app_protocol` и re-export'ятся через `crates/proteus-core/src/app_server.rs`. ACP v1 уже реализован поверх той же app-server границы; будущие socket-клиенты также должны использовать её.

Устройство окна клиента — вкладки, панели и расширения — описано в
[руководстве приложения](https://github.com/Proteus-harness/Proteus-desktop/blob/main/README.md).

События app-server:

- `SessionSnapshot` — согласованные transcript и execution при подключении, resync и завершении;
- `ExecutionUpdated` — принятая root-цепочка, запрос отмены или подтверждённое завершение;
- `PendingRequestsUpdated` — полное версионное состояние очереди и интерактивных запросов;
- `Runtime` - проброшенный runtime `EventEnvelope`;
- `UserMessageSubmitted` - пользовательская команда принята;
- `TurnOutput` - итоговый `AgentOutput`;
- `ApprovalRequested` - tool approval ждёт решения UI-клиента;
- `ApprovalResolved` - approval закрыт;
- `UserInputRequested` - tool `request_user_input`/`AskUserQuestion` ждёт
  typed ответа UI;
- `UserInputResolved` - pending user-input request закрыт;
- `ModulesReloaded` - опубликован новый runtime snapshot после reload tools;
- `SessionActivityUpdated` - изменилось running/pending состояние live session;
- `Error` - ошибка app-server/runtime;
- `EventStreamLagged` - broadcast stream потерял события и клиенту нужна
  пересинхронизация;
- `Shutdown` - процесс/сессия закрывается.

`ApprovalRequested` несёт `AppApprovalRequest`: `approval_id`, исходный
`ToolCall`, `cwd`, человекочитаемый `reason`, optional `tool_spec` и optional
`preview`. `preview` является UI-метаданными, а не новым contract-ом
исполнения. Клиент может показать affected files, diff/body или shell command
до approve/deny, но показанный здесь registered tool всё равно исполняется
через `ToolRegistry`, `ApprovalPolicy`, `ToolSafety` и validation самого tool.
Facade-tool `task` следует тому же пути; отказ approval завершается error
`ToolResult` до запуска ребёнка или создания worktree.

App-server генерирует `preview` для трёх approval UX:

- `apply_patch` - `kind = "patch"`, affected files из internal patch format и
  body с patch/diff;
- `write_file` - `kind = "write_file"`, affected target file и body с новым
  content или простым overwrite diff, если файл уже существует;
- `shell` - `kind = "command"`, command body и cwd/cache metadata.

Поле optional: при отсутствии `preview` клиент показывает исходный call и
reason. Preview не является источником разрешений или заменой server-side
проверок.

Команды `server stdio`:

```json
{"id":"1","type":"send","text":"summarize project"}
{"id":"2","type":"clear_history"}
{"id":"new","type":"new_session"}
{"id":"3","type":"approval","approval_id":"...","approved":true,"note":null,"cache":"workspace_write"}
{"id":"4","type":"cancel","target_id":"1"}
{"id":"5","type":"shutdown"}
```

Каждая строка stdout является либо `event`, либо `response`. Первый `send`
запускает transport run с root turn асинхронно, поэтому UI может отправить
`approval`, `cancel` или следующий `send`, пока run работает. Следующий `send`
той же session получает немедленный receipt с `queued = true`, `message_id`,
domain `active_turn_id` и `queued_count`; его текст уже принадлежит
runtime-очереди, а не transport task. `cancel.target_id` ссылается на `id`
исходного активного `send`: transport сигналит execution cancellation, после
чего runtime закрывает root-цепочку и её ещё не доставленную очередь.

При публикации завершения новый `send` ждёт освобождения steering reservation
без удержания admission mutex. После ожидания сервер заново проверяет закрытие
сессии, активную команду и run id; terminal events предыдущего хода публикуются
раньше echo следующего сообщения. `cancel` и shutdown остаются доступны во время
этого ожидания.

Прямой `remember { kind, content }` также исполняется асинхронно и принадлежит
отдельной записи session run registry, сохраняя возможность исполнения параллельно
основному ходу без замены его active run. Его request `id` доступен как
`cancel.target_id`; ответы `approval`/отказ читаются тем же stdio connection во время исполнения. Shutdown
отменяет операцию и ждёт её settlement, а `new_session` отклоняется до окончания
операции и её response task. Одновременно допускаются не более 32 standalone
операций на сессию, превышение отклоняется до runtime admission. Вызов сохраняет
detached tool attribution и не создаёт разговорный Turn.

`new_session` — только stdio connection control для idle run/command stream.
Успешный response содержит `{ session_id, session_dir }` и следует после
`SessionStarted` новой session. Старый bridge stop/join предшествует shutdown;
ошибка rotation после закрытия старого runtime завершает connection. HTTP
использует собственный session API и отклоняет этот stdio control.

HTTP/SSE transport:

- `GET /usage` — расход по canonical model exchanges текущей session;
  `GET /usage?session_dir=<path>` читает выбранную live или cold session.
  Во время восстановления открытой сессии запрос ждёт общий снимок истории
  и использует подготовленный вместе с ним отчёт о расходе.
  Для автоматического обновления виджетов оба пути принимают `source=cache`.
  В открытой сессии этот режим читает последний опубликованный отчёт даже
  во время нового хода, не обращаясь к журналу или writer. Пока после завершения
  хода публикуется новый отчёт, ответ — `null`, чтобы виджет повторил запрос.
  Для закрытой сессии готовый отчёт проверяется по текущему источнику.
  `GET /usage/latest?session_dir=<path>` использует ту же сессию и возвращает
  только завершённый direct-запрос с самым поздним временем окончания
  (при равенстве берётся последний в журнале), в `requests` из 0–1 записей.
  Можно передать пару `provider` и `model`. В записи только модель, статус,
  origin, времена начала и окончания и выходные токены при наличии usage.
  При отсутствии снапшота ответ `null`, как у `/usage`.
  `SessionUsageSnapshot` содержит session id, revision, последний turn id и
  запросы в порядке начала: exchange/turn ids, model ref, direct/auxiliary
  origin, время начала и окончания, статус, finish reason, provider TokenUsage,
  количество сообщений и tools, reasoning effort и лимит выхода. Тексты
  prompts, ответов и tool arguments в отчёт не входят. Та же surface доступна
  через `AppServerHandle::usage_snapshot` и stdio/`POST /request` команду
  `usage_summary`. `null` означает runtime без canonical journal.

`GET /config` включает `session_settings`: серверные описания `{id, name,
category, control}`. У select `control = {type: "select", value, options}`,
каждый option содержит `{value, name, description}`. `category` — подсказка UI,
не enum полномочий. Новые id не требуют изменения общего клиента. Неизвестный
тип контрола пропускают при отображении и сохраняют при передаче данных;
известные формы и обязательные поля остаются строгими.
`POST /session/setting` принимает `{id, session_dir, setting: {id, value}}`,
проверяет значение по актуальному описанию и возвращает обычный command
response с полным `output.config`. С параметром `?catalog=local` ответ
использует локальный профиль и последние полученные каталоги из кэша Core.
`output.catalog_pending: true` означает, что каталога выбранного подключения
ещё нет в кэше. Каталоги переиспользуются при одинаковой конфигурации
подключения и workspace, включая новые чаты. Пять минут определяют свежесть
каталога для запросов обнаружения. Уже известные модели и уровни можно выбрать
по последнему полученному каталогу, а для неизвестного значения выполняется
обычная проверка с обновлением по необходимости. Пока каталог подключения
загружается впервые, модели из профиля доступны по проверкам самого адаптера.
Фоновое обнаружение каталога активной модели через `GET /config` получает
до 25 секунд с учётом меньшего настроенного лимита модуля. Локальный ответ
`GET /config/local` и проверка выбора модели имеют собственные сроки.
Сейчас доступны `mode`, `model` и
`reasoning_effort` (`_default` снимает явный effort; остальные value имеют
форму `effort:<имя>`). ACP проецирует тот же список и использует тот же setter.
Для `reasoning_effort` также принимается объект
`{model: {provider, model}, if_unset: "effort:<имя>"}`. Core применяет его
в текущем runtime сессии, если модель совпадает, effort ещё не задан и этот
уровень доступен в последнем каталоге модели без объявленного default.
Такой выбор действует только в текущем runtime. Уровень по умолчанию выбирает клиент.
Для `model` клиент может передать объект `{provider, model}`, используя
`provider` и `name` записи из `model_options`. Core проверяет подключение и
модель по каталогу выбранного провайдера или по профилю при отсутствии
каталога. При смене провайдера Core пересобирает адаптер и сохраняет выбор
для адресованной сессии. Строковое значение выбирает модель текущего
провайдера по вариантам `session_settings`.
В открытой сессии при возврате к модели Core восстанавливает её прежний
effort, если каталог подключения допускает этот уровень.
При открытии сессии Core восстанавливает сохранённую модель по привязке к
профилю, описанию адаптера и уже доступному свежему каталогу. Если каталога
ещё нет, его загрузка не входит в обычный путь открытия чата.

HTTP app-server владеет реестром живых sessions, а выбранный чат принадлежит
конкретному клиентскому окну. Глобальной «текущей session» в HTTP API нет.
Все сессионные GET, включая `/events`, `/config`, `/config/local`, `/model/quota`,
`/config/builder`, `/inspect/*`, `/pending`, `/history`, `/conversation`, `/context`, `/usage`
и `/sessions/current`, требуют query `?session_dir=<URL-encoded path>`.
Ниже пути этих endpoint-ов сокращены; отсутствие адреса является ошибкой,
а не выбором session по умолчанию. HTTP launch требует настроенного session
store; stdio остаётся привязанным к одной session при запуске процесса.

- `GET /health` - healthcheck;
- `GET /bootstrap` - server-scoped `{session_dir, cwd}`: фиксированная подсказка
  session и workspace при старте. Создание и открытие других sessions её не
  меняет; после удаления стартовой session `session_dir` становится `null`.
  Клиент сам сохраняет свой выбор и при необходимости создаёт новую session;
- `GET /events` - SSE stream, где `data:` содержит JSON `StdioOutput::Event`.
  Подписка сначала получает `PendingRequestsUpdated` и `SessionSnapshot`, затем
  события после сессионного снимка. Runtime-события доставляются через bounded
  broadcast ring. При отставании сервер посылает `EventStreamLagged`, затем новый
  `SessionSnapshot` и отбрасывает уже включённые в него события. Интерфейс приложения заменяет
  локальный хвост по снимку в потоке; отдельный `/history` при reconnect
  не выполняется. Для сохранённых сессий baseline содержит последние 50
  завершённых строк и текущий live progress. `snapshot.history` задаёт
  `revision`, `before` и необязательный `base {revision, common_prefix}`;
  `before = 0` означает отсутствие более ранних строк. `base` подтверждает
  неизменившийся префикс предыдущей проекции по SHA-256 каждой строки:
  клиент может сохранить ранее загруженные строки и позицию прокрутки.
  При холодном открытии большого чата Core может сразу отдать проверенный хвост
  и записать индекс в фоне. До окончания записи прокрутка с той же ревизией
  читает строки проверенного снимка, в том числе при одновременном добавлении сообщений.
  При неизвестной базе или изменении префикса клиент заменяет окно. Завершённый transcript проецируется из проверенного журнала
  при подключении runtime и завершении исполнения, затем кэшируется вместе
  с актуальным live progress. Чтение журнала выполняется в blocking worker
  вне блокировок admission и доставки событий. Полный DTO снимка собирается
  вне блокировки session view; публикация повторно проверяет его sequence.
  Ошибка проекции сохраняется как ошибка снимка. Pending обновляется своей
  версионной подпиской;
- `GET /config` возвращает config summary адресованной session, включая её
  `session_dir`. `model_options` содержит варианты настроенных подключений.
  Пара `provider` и `name` однозначно задаёт модель. Для подключения без
  каталога используются именованные модели профиля. Ошибка чтения каталога
  другого подключения оставляет доступными варианты рабочих подключений.
  Для подключения с ошибкой чтения сохраняются известные варианты из снимка
  или модели, указанные в профиле.
  Чтение каталогов остальных провайдеров выполняется параллельно, до четырёх
  подключений одновременно, с общим пределом ожидания в шесть секунд.
- `GET /config/local` возвращает тот же summary без обращений к провайдерам.
  Текущая модель, reasoning, права и варианты из профиля доступны сразу.
  Для известных подключений меню и уровни reasoning доступны из последнего
  сохранённого каталога в пользовательском кэше `proteus/model-catalog-v1`.
  Снимок связан с workspace и конфигурацией конкретного подключения, содержит
  только описание моделей и уровней и обновляется после успешного обнаружения.
  Клиент запрашивает свежий каталог в фоне. При ошибке обновления ранее
  доступные варианты остаются в меню.
- `GET /config?catalog=active&session_dir=<path>` запрашивает каталог текущего
  провайдера. Для остальных подключений ядро возвращает последние известные
  варианты из своего кэша или модели из профиля. Клиент использует каждый
  снимок целиком, включая список доступных уровней reasoning.
- `GET /workspace/list?session_dir=<path>&path=<relative>` — каталог проекта
  адресованной live-сессии: `path`, `entries` (`name`, `path`, `kind`) и `truncated`.
  Максимум 1000 элементов, каталоги идут первыми. `kind` различает `directory`,
  `file`, `symlink`, `special`. Для корневого списка может быть указано поле
  `workspace_path` с каноническим абсолютным путём рабочей папки.
- `GET /workspace/file?session_dir=<path>&path=<relative>` — предпросмотр:
  `path`, размер `size` в байтах, `kind: text | binary | too_large`, `text` либо
  `null`. Текст — UTF-8 без NUL, максимум 512 КиБ. Все `/workspace/*`
  endpoints требуют обычной HTTP-аутентификации и явного `session_dir`
  (в query у GET, в JSON body у POST) живой сессии; корень — её cwd.
  Абсолютные пути, `..`, неизвестные query/body fields и выход через ссылку
  за пределы проекта отклоняются с HTTP 400 `{ok: false, error}`. Это API
  клиента, а не agent tools: ToolRegistry и approval здесь не участвуют.
- `GET /workspace/search?session_dir=<path>&q=<text>` — нечёткий поиск по
  путям файлов и каталогов всего проекта. В Git-репозитории кандидаты —
  отслеживаемые и неигнорируемые неотслеживаемые файлы (`git ls-files`
  с `--exclude-standard`) и их каталоги. Вне репозитория поиск включает
  пустые каталоги и обходит до 50 000 элементов без перехода по ссылкам
  и без `.git`. Каждое слово `q` должно совпасть с путём. Совпадение в
  имени ранжируется выше. Ответ: `query`,
  до 200 `entries` (`name`, `path`, `kind: file | directory`) по убыванию
  релевантности и `truncated`. Пустой `q` и лишние поля отклоняются.
- Git-панель клиента. Git запускается как `git` CLI в cwd сессии с
  `--literal-pathspecs`, без унаследованных `GIT_DIR`/`GIT_WORK_TREE`/
  `GIT_INDEX_FILE`, с `GIT_OPTIONAL_LOCKS=0`, пустым stdin, `core.editor=true`/
  `GIT_EDITOR=true`, `GIT_TERMINAL_PROMPT=0` и непереведёнными сообщениями
  (`LANGUAGE=C`). Stdout ограничен 512 КиБ, stderr — 4 КиБ. Ошибка Git
  возвращается как HTTP 400 с обрезанным stderr в `error`. Hooks не
  отключаются (кроме явного `no_verify` у commit). Запросы адресуют только
  cwd сессии; область репозитория выше cwd не показывается, но коммиты,
  история, ветки и синхронизация с remote относятся ко всему репозиторию.
  - `GET /workspace/changes?session_dir=<path>&view=summary` — сводка для
    Git-бейджа с полями `repository, branch, detached_head, upstream, ahead,
    behind, count, truncated`. Число изменённых путей ограничено тем же
    пределом, что и список панели. Для detached HEAD возвращается короткий hash.
  - `GET /workspace/changes/refs?session_dir=<path>` — `{refs_revision}`: та же версия ссылок, что в полном статусе, без обхода файлов; вне Git-репозитория `null`.
  - `GET /workspace/changes/paths?session_dir=<path>` — `{repository, entries, truncated}`.
    Записи содержат только `{path, status}` для подсветки дерева. Область и
    лимиты такие же, как у полной выдачи; статистика diff и ревизии не вычисляются.
  - `GET /workspace/changes?session_dir=<path>` — `{repository, branch,
    head, refs_revision, upstream, ahead, behind, added, deleted, entries, truncated}`.
    `branch` — имя текущей ветки или `null` при detached HEAD и вне
    репозитория. Поле `head` содержит `{short, summary, hash?}` или `null` без
    коммитов. Полный идентификатор `hash` доступен, когда Git передал его
    в том же снимке статуса. Клиент может использовать его для проверки
    актуальности сообщения перед исправлением коммита.
    `refs_revision` — непрозрачный токен текущего HEAD и полного набора refs,
    либо `null` вне репозитория. Создание, удаление или перемещение любого ref
    меняет токен даже при прежнем HEAD; упаковка неизменных refs его не меняет.
    Клиент использует его для обновления веток и декораций истории.
    `upstream` — upstream ветки или `null`; `ahead`/`behind` — 0 без upstream.
    Каждая запись: `{path, original, status, staged, unstaged, added,
    deleted, revision}`; `path` относительно cwd, `original` — источник staged rename
    внутри cwd или `null`. `staged` (индекс против HEAD) и `unstaged` (рабочее
    дерево против индекса) — `null | added | modified | deleted | renamed |
    untracked | conflict`: неотслеживаемый файл даёт `staged: null, unstaged:
    "untracked"`, конфликт — `conflict` с обеих сторон. `status` сводит обе
    стороны в одно значение с приоритетом `conflict`, `untracked`, `renamed`,
    `deleted`, `added`, `modified`. Источник — `git status --porcelain=v2
    --branch -z --untracked-files=all --ignore-submodules=all`; максимум 1000
    записей. `added`/`deleted` записи — число добавленных/удалённых строк
    рабочего дерева против HEAD (staged и unstaged вместе; без коммитов —
    против пустого дерева) по одному `git diff --numstat -M HEAD`;
    у неотслеживаемого текстового файла все строки считаются добавленными
    (файл до 512 КиБ, суммарно до 4 МиБ на снимок). Бинарный или
    непосчитанный файл даёт `null`. Верхние `added`/`deleted` — суммы
    непустых значений записей. `revision` — непрозрачная строка версии
    источника diff либо `null`, если metadata недоступна. Она объединяет полный
    HEAD, mode/OID/stage индекса именно этого пути и filesystem metadata
    (тип, размер, mtime; на Unix также inode/ctime/mode). Это stat-based ключ
    инвалидации, не криптографический hash содержимого; гарантии зависят от
    точности metadata файловой системы. Переиндексация другого файла не меняет
    эту версию. Клиент сравнивает её только на равенство и сохраняет кэш
    неизменившихся путей; совпадение status/числа строк само по себе не означает
    неизменность исходника.
  - `GET /workspace/diff?session_dir=<path>&path=<relative>` — `{path, kind,
    patch, revision}`: рабочее дерево против HEAD (без коммитов и для неотслеживаемых —
    против пустого файла), `kind: text | binary | too_large | unavailable`,
    `patch` — unified diff либо `null`. `revision` использует тот же ключ,
    что запись `changes`; HEAD, index stages и metadata проверяются до и после
    построения patch. При изменении источника во время чтения возвращается
    `revision: null`: результат можно показать, но нельзя сохранить в кэше.
  - `POST /workspace/stage`, `/workspace/unstage`, `/workspace/discard` с body
    `{session_dir, paths: [<relative>], all?: bool}`: либо непустой `paths`,
    либо `all: true` (все изменения под cwd), но не оба. Пути проверяются
    как у `diff`, удалённые файлы допустимы. `stage` — `git add -A -- <paths>`.
    `unstage` возвращает индекс к HEAD (`git restore --staged`, без коммитов —
    `git rm --cached`) для выбранных записей со staged-стороной, вместе с
    источником rename. `discard` восстанавливает индекс и рабочее дерево
    отслеживаемых записей из HEAD (новые staged-файлы удаляются; без коммитов —
    `git rm -f`) и удаляет файлы, которые status сообщает неотслеживаемыми;
    игнорируемые файлы, вложенные репозитории и цели ссылок не трогаются.
    `unstage`/`discard` отказываются работать по усечённому списку изменений.
    Ответ — свежий снимок как у `GET /workspace/changes`.
  - `POST /workspace/commit` с body `{session_dir, message, amend?: bool,
    signoff?: bool, no_verify?: bool, all_tracked?: bool}` — `git commit -m`
    по содержимому индекса; `amend` добавляет `--amend`, `signoff` —
    `--signoff`, `no_verify` — `--no-verify` (hooks `pre-commit`/`commit-msg`
    пропускаются). `all_tracked` сначала индексирует все изменения
    отслеживаемых файлов под cwd (`git add -u -- .`); при отказе коммита
    индекс остаётся таким. Пустое после trim сообщение и коммит без staged
    изменений (не amend) отклоняются (`nothing is staged to commit`). Ответ:
    `{commit: {short, summary}, changes: <как GET /workspace/changes>}`.
  - `POST /workspace/uncommit` с body `{session_dir}` — `git reset --soft
    HEAD~1`: изменения последнего коммита возвращаются в индекс. Без
    родителя у HEAD — HTTP 400. Ответ — снимок `changes`.
  - `GET /workspace/branches?session_dir=<path>` — `{current, branches,
    truncated}`: `current` — текущая локальная ветка или `null`, `branches` —
    до 1000 локальных веток `{name, upstream, last_commit_time,
    last_commit_summary, author}` (время — unix seconds, `author` — автор
    последнего коммита) от недавних коммитов к старым; один `for-each-ref`.
  - `POST /workspace/checkout` с body `{session_dir, branch, create?: bool}` —
    `git switch` на существующую локальную ветку; с `create: true` — новая
    ветка от HEAD (`git switch -c`), уже существующая ветка или имя, не
    прошедшее `git check-ref-format --branch`, отклоняются. Неизвестная
    ветка или отказ Git из-за локальных изменений — HTTP 400. Ответ — снимок
    `changes`.
  - `GET /workspace/log?session_dir=<path>&limit=<1..500>&skip=<n>&all=<true|false>`
    — `{head, entries, has_more}`: `head` — полный hash HEAD или `null`;
    `entries` — до `limit` (по умолчанию 50) коммитов после пропуска `skip`
    (по умолчанию 0), каждый `{hash, short, parents, summary, author, email,
    time, refs}`: `parents` — полные hash родителей по порядку, `time` —
    unix seconds коммита, `refs` — `[{name, kind}]` с `kind: head | branch |
    remote | tag` (`HEAD` идёт как `{name: "HEAD", kind: "head"}`, имена без
    префиксов `refs/heads/`, `refs/remotes/`, `refs/tags/`). По умолчанию
    обходится история HEAD; `all=true` добавляет все локальные и удалённые
    ветки и теги в порядке `--date-order` (родители после потомков) для
    графа коммитов. Если у текущей ветки ещё нет коммита, `head` остаётся
    `null`, но `all=true` показывает историю остальных веток и тегов.
    `has_more` сообщает, что за страницей есть ещё коммиты;
    следующая страница — `skip + entries.length`. Без коммитов и вне
    репозитория `entries` пуст.
  - `GET /workspace/commit?session_dir=<path>&hash=<hex>` — `{hash, short,
    summary, body, author, email, time, parents, prefix, files,
    files_truncated, patch, truncated}`: `hash` — 4–64 шестнадцатеричных
    символа (сокращение должно быть однозначным), иначе HTTP 400. Diff
    строится против первого родителя (корневой коммит — против пустого
    дерева), с поиском rename. Пути `files` и `patch` относятся к корню
    репозитория, а не к cwd; `prefix` — положение cwd в репозитории (`""`
    или `sub/`). `files` — до 1000 записей `{path, original, status, added,
    deleted}`, `status: added | modified | deleted | renamed`, `original` —
    источник rename или `null`, бинарные файлы дают `added`/`deleted: null`.
    `patch` — unified diff не более 512 КиБ, обрезанный по границе строки с
    `truncated: true`.
    Для карточки коммита один заголовок `X-Proteus-Commit-View: inspector-v1`
    выбирает ответ `{commit_summary}`. В нём находятся метаданные и список
    файлов из полной выдачи за исключением полей `patch` и `truncated`.
    Сервер пропускает сборку общего diff. Патч выбранного файла доступен
    через `/workspace/commit/diff`.
  - `GET /workspace/commit/diff?session_dir=<path>&hash=<hex>&path=<repo-relative>`
    — `{path, kind, patch, revision: null}` как у `/workspace/diff` для одного файла
    коммита (против первого родителя); `path` относительно корня репозитория,
    без `..`. Файл, не изменённый в коммите, даёт `kind: "unavailable"`.
  - `POST /workspace/fetch` `{session_dir}`, `/workspace/pull`
    `{session_dir, rebase?: bool}` и `/workspace/push` `{session_dir,
    force?: bool, set_upstream?: bool}` — сетевой обмен с remote. `fetch` —
    `git fetch`; `pull` — `git pull --no-edit`, с `--rebase` при
    `rebase: true`, `--no-rebase` при `false` и по настройке репозитория
    без поля. `push` — `git push` текущей ветки, `force` добавляет
    `--force-with-lease`; `set_upstream` для ветки без upstream публикует её
    `git push --set-upstream <remote> HEAD`, где remote — `remote.pushDefault`,
    иначе `origin`, иначе единственный remote. Git не задаёт вопросов
    (`GIT_TERMINAL_PROMPT=0`); если ни `GIT_SSH_COMMAND`/`GIT_SSH`, ни
    `core.sshCommand` не заданы, используется `ssh -o BatchMode=yes`.
    Остальное окружение сервера (включая `SSH_AUTH_SOCK`) сохраняется.
    Процесс прерывается через 120 с. Ошибка — HTTP 400 со stderr Git.
    Ответ — снимок `changes` (с обновлёнными `ahead`/`behind`).
  - `POST /workspace/stash` с body `{session_dir, message?: string,
    staged_only?: bool}` — `git stash push -- .` для изменений под cwd:
    по умолчанию с неотслеживаемыми файлами (`--include-untracked`), при
    `staged_only: true` — только индекс (`--staged`). Если stash не создан —
    HTTP 400 `no local changes to stash`. `POST /workspace/stash/pop`
    `{session_dir}` — `git stash pop`; без stash или при конфликте —
    HTTP 400. Ответ обоих — снимок `changes`.
  - `POST /workspace/ignore` с body `{session_dir, paths: [<relative>],
    target: "gitignore" | "exclude"}` — дописывает для каждого пути
    шаблон `/<путь от корня репозитория>` (с экранированием `*?[\` и
    конечного пробела) в `.gitignore` корня рабочего дерева или в
    `.git/info/exclude` (`git rev-parse --git-path info/exclude`). Уже
    присутствующие строки не дублируются. Ответ — снимок `changes`.
- Файловые операции панели проекта (без Git): `POST /workspace/create`
  `{session_dir, path, kind: "file" | "directory"}` создаёт пустой файл или
  каталог вместе с недостающими родителями; существующий путь — HTTP 400.
  `POST /workspace/rename` `{session_dir, from, to}` перемещает элемент,
  существующий `to` не заменяется, каталог нельзя переместить в себя.
  `POST /workspace/delete` `{session_dir, paths: [<relative>]}` удаляет
  файлы, ссылки и каталоги рекурсивно; все пути проверяются до удаления,
  несуществующий путь — HTTP 400. Пути относительны cwd сессии: корень,
  `..`, абсолютные пути и выход через ссылку в родительском каталоге
  отклоняются; сама конечная ссылка удаляется или переименовывается как
  ссылка, без перехода по ней. Ответ — `{ok: true}`.
- `GET /model/quota` — provider-neutral `ModelQuotaSnapshot` текущего model
  export или JSON `null`, если чтение квоты не поддержано. Требует обычной
  авторизации app-server. Ошибка lookup/validation возвращает HTTP 502 с
  `error`; отсутствие данных не превращается в 100% или безлимит. Snapshot
  содержит момент получения данных провайдером, группы и окна с процентом
  использования, длительностью и временем сброса, optional plan/credits.
  Optional `window.amount {used, limit, unit}` передаёт абсолютные значения
  в единицах провайдера. `bucket.informational = true` обозначает дополнительный
  ресурс, применимость которого к активной модели неизвестна. Его остаток
  показывается отдельно от доступной модели квоты. `notices` содержит пояснения
  провайдера о частично недоступных данных, например доступе к бюджетам.
  Это discovery без turn, tools и inference exchange; подробный DTO описан в
  [model contract](../architecture/process-module-architecture.md#model-streaming).
- `GET /config/builder` - snapshot selectable modules/tools, provider connections и именованных моделей и
  текущих значений Config Builder;
- `GET /config/storage-launch?session_dir=<path>` возвращает формат новых
  чатов для работающего HTTP-агента и следующего запуска
  (`module_id`, `current_new_conversations`, `next_new_conversations`,
  `stale`, `revision`). При `stale=true` сохранённое намерение относится
  к другой привязке хранилища и игнорируется.
- `POST /config/storage-launch?session_dir=<path>` принимает только
  `expected_revision` из ответа GET и логическое поле `new_conversations`.
  Текущее значение отменяет ожидающее изменение. Успех возвращает новый
  снимок. При HTTP 409 следует перечитать состояние и дать пользователю
  повторно сделать выбор. Запрос не меняет активные чаты или содержимое
  профиля и не перезапускает агент. См. [настройку новых чатов](configuration.md#формат-новых-чатов-в-desktop).
- `GET /inspect/plan` - безопасная JSON projection точного `AssemblyPlan`
  текущего module epoch;
- `GET /inspect/topology` - JSON `TopologySnapshot` для diagnostics UI;
- `GET /inspect/topology.runtime` - короткий runtime path из того же snapshot;
- `GET /inspect/topology.runtime.mmd` - короткая Mermaid runtime-схема;
- `GET /inspect/topology.map` - полный diagnostic graph из того же snapshot;
- `GET /inspect/topology.mmd` - Mermaid export/debug view из того же snapshot;
- `GET /sessions` - durable session summaries из config store с optional
  live `activity` для sessions, открытых в текущем app-server process;
- `GET /sessions/current` - тот же список, ограниченный workspace явно адресованной session;
- `GET /pending` - snapshot pending approval/user-input запросов и ещё не
  доставленных root steering messages выбранной session для восстановления UI
  после initial load или SSE reconnect;
- `POST /request?session_dir=<path>` - generic `StdioRequest` для указанной
  live session, ответом является `StdioOutput::Response`;
- `GET /history` - transcript указанной live или cold session без обязательного
  cold resume; чтение и проекция журнала cold session выполняются в blocking worker;
- `GET /conversation` - read-only `ConversationView/v1` указанной live или cold
  session с полной текущей canonical conversation; не запускает resume или turn.
  Envelope содержит `schema_version: 1`, `source: {harness: "proteus", version,
  session_id, revision}`, `projection: "conversation"` и `conversation` —
  существующий `ConversationSnapshot {revision, messages, model_context}`.
  `source.version` — версия производителя Core; обе revision взяты из одного
  snapshot и относятся к изменениям истории, это не SSE cursor и не номер записи
  журнала. Наблюдения `model_context` могут обновляться без новой revision истории;
  revision не является ключом кеша всего ответа. `messages` сохраняет
  порядок, canonical message/part IDs, provenance/scope, phase, мультимодальные
  ссылки, исходные аргументы tool calls, полный `ToolResult` и metadata.
  Проекция ограничена текущей историей после compaction: заменённые сообщения,
  весь execution journal/replay и незакреплённые streaming deltas не включены.
  Содержимое не усекается и не сводится к тексту. Cold чтение восстанавливает
  history и model-context observations из одного journal projection в blocking
  worker; live чтение использует существующий `ConversationReader` snapshot.
  Endpoint доступен всем HTTP-клиентам через обычные token/origin проверки и
  обязательный `session_dir`; отдельные права исполнения, hook события и импорт
  истории этим API не добавляются;
- `GET /context` - diagnostic context map указанной session с fallback из
  event log/history и без обязательного cold resume; чтение и анализ журнала
  вынесены в blocking worker;
- `POST /send` - запускает turn и держит HTTP request до финального
  `AgentOutput`; если root turn уже активен, сразу возвращает queued receipt;
- `POST /send-async` - принимает turn или steering message без ожидания
  финального ответа; started response несёт transport `run_id`, queued receipt
  — `request_id` и domain `active_turn_id`, а progress, `TurnOutput` или
  `Error` приходят через `GET /events`;
- `POST /queue/edit` - меняет `text` сообщения с указанным `message_id`, пока
  оно находится в очереди или среди черновиков; `POST /queue/delete`
  удаляет его. После отмены или ошибки недоставленные сообщения остаются
  в `queued_user_messages` с `retained: true` до явного действия в живой
  сессии. `POST /queue/resend` запускает новый ход с выбранным черновиком
  и его вложениями в свободной сессии. Все три принимают `message_id`,
  необязательный `id` и обязательный `session_dir` в JSON body. Через stdio
  или `POST /request` доступны `edit_queued_message` и `delete_queued_message`;
- `POST /send`, `/send-async`, `/mode`, `/model`, `/reasoning`, `/effort`
  требуют `session_dir` в JSON body;
- `POST /cancel`, `/approval`, `/user-input`, `/clear`, `/reload-tools`,
  `/config/builder` требуют query `?session_dir=<path>`.
  Cancel и ответы на pending запросы действуют только внутри этой session;
- `POST /config/builder` - сохраняет выбор Config Builder и перед записью
  профиля добавляет заменяемое состояние в историю; настройки отображения
  хранятся в клиенте и не имеют backend endpoint;
- `POST /resume` - обеспечивает наличие live runtime указанного в body
  `session_dir`, возвращая `SessionOpened {session_dir, workspace_path, activity}`. Не меняет
  выбор других клиентов и не отменяет running turns. Если каталог провайдера
  успешно получен и в нём исчезла модель из отдельной конфигурации этой сессии,
  Core сбрасывает только эту конфигурацию и открывает чат с прежней моделью
  основного провайдера или моделью профиля. История и общий последний выбор
  модели сохраняются;
- `POST /new-session` - регистрирует новый пустой runtime и возвращает его
  `SessionOpened {session_dir, workspace_path, activity}`. Optional `source_session_dir` в body
  явно выбирает live session, от которой берутся workspace и конфигурация;
  приложение передаёт свой выбранный чат. Новый чат получает последний
  вручную выбранный в профиле режим разрешений. При отсутствии сохранённого
  режима он наследует режим исходного чата или берёт значение из профиля.
  Сохранённый выбор применяется, пока режим профиля совпадает с тем, который
  действовал при выборе.
  Новый чат получает последнюю пару «модель и effort» профиля, включая выбор
  другого провайдера через меню. При переключении Core подставляет последний
  явно выбранный effort для этой модели и провайдера, если он поддерживается.
  Открытые чаты сохраняют собственные настройки до следующего выбора в них.
  Без этого поля используется стартовая конфигурация и workspace сервера.
  Optional `workspace` (существующая папка) задаёт workspace новой сессии,
  так клиент открывает чат в другой папке без перезапуска сервера.
  Создание не меняет выбор других окон и не отменяет фоновые turns;
- `POST /delete-session` - удаляет указанную durable session и отменяет только
  связанную с ней live работу. Возвращает `{deleted}` и не создаёт замену:
  дальнейший выбор делает клиент;
- `POST /shutdown` - server-scoped завершение процесса без body.

`/health`, `/bootstrap`, `/sessions`, `/new-session` и `/shutdown` относятся
к серверу. `/resume` и `/delete-session` адресуют session через JSON body.

Ответ `SessionOpened` содержит точный workspace уже открытой сессии: клиент
может передать его файловым панелям и терминалу до загрузки каталога сессий
или конфигурации. Путь берётся из live runtime без дополнительных чтений
истории. Ответ не запрашивает каталог моделей. Для первого отображения
клиент читает `/config/local`, затем `/config?catalog=active`. Полный `/config`
дополняет варианты других подключений в фоне. Локальный снимок содержит
варианты из конфигурации и уже известных каталогов. При смене настроек клиент
отбрасывает ответ более раннего запроса. Ожидание провайдера не задерживает
открытие сессии и доступ к локальным настройкам и `/config/builder`.

При восстановлении live runtime история и начальный UI transcript строятся
из строго проверенного complete prefix журнала. Общий `JournalReadSnapshot`
удерживает открытый файл и границу префикса; typed folds обрабатывают по одной
записи. Отдельного постоянного кэша raw records runtime не хранит.
Автоматический выбор последней сессии сначала сортирует кандидатов по metadata
журнала, затем проверяет их до первой совместимой непустой истории. Проверенная
проекция передаётся построителю view, а её компактная сводка прогревает обычный каталог
при неизменном fingerprint. Поиск не разбирает все старые сессии ради одного
кандидата; выбранный snapshot не проходит вторую полную strict validation
ради создания runtime. Renderer делает повторные проходы по его префиксу.

`/sessions` и `/sessions/current` сериализуют единый contract DTO
`AppSessionSummary`.
`SessionStore` заполняет durable поля (`session_id`, workspace, count, preview
и timestamp), а HTTP control-plane только накладывает live `activity`. Ещё не
materialized live session строится через тот же DTO, поэтому transport не
поддерживает отдельную JSON-форму summary.

Live `activity` в session summary и `SessionActivityUpdated` содержит
`status`, `running_runs`, `running_run_ids` и pending counters. Эти ids являются
адреса отмены root-цепочек app-server, а не domain `TurnId`. Activity нужна
для sidebar и предварительного отображения выбранной session. Источником
состояния активного чата служат `SessionSnapshot.execution` и `ExecutionUpdated`;
запоздалый `/config`, `/resume` или sidebar event не завершает активный запуск.

HTTP `send` держит request до завершения turn'а и параллельно публикует
progress/final события через `/events`. `cancel.target_id` ссылается на `id`
исходного `send` и сигналит тот же turn-level `CancellationToken`; запрос
отмены должен по-прежнему адресовать session этого `send`, даже если окно
уже показывает другой чат.
`send-async` возвращает acceptance/protocol response сразу после постановки
root turn-а или сообщения в очередь; его завершение не возвращается вторым
HTTP-ответом и наблюдается через SSE (`ExecutionUpdated` и `SessionSnapshot`).
После записи результата предыдущего хода Core публикует его статус и может
подтвердить следующий запрос, пока обновляется кэш истории. Новый запуск ждёт
обновления предыдущих строк в фоновой задаче. Уже принятое сообщение остаётся
видимым при замене этих строк.
При первом запуске после восстановления сессии задача исполнения ждёт
завершения уже запущенного обновления сохранённой истории. Страницы получают
свою проверенную ревизию до записи первого нового хода. При ошибке обновления
исполнение по-прежнему проверяет канонический журнал под writer lease.
Для текстового ввода cold resume не задерживает это подтверждение: input и
intent проверяются, а immutable execution snapshot фиксируется до acceptance;
строгая проверка журнала под writer lease выполняется в задаче исполнения до
новых canonical записей и workflow. Acceptance означает принятие к подготовке,
а не durable commit. Ошибка восстановления завершает запуск через `Error` и
`ExecutionUpdated`; ещё не записанные prompt и оставшиеся сообщения bounded
очереди сохраняются по порядку временными строками в live snapshot до следующей
отправки или очистки. Для queued строк сохраняются ids и images, учтены edit и
delete до завершения подготовки; после переноса они уже не pending. Эти строки
не добавляются в cold history.
Подготовка image attachments по-прежнему получает writer lease до записи bytes.
Прямой `AgentRuntime::run` сохраняет проверку resume до reservation.
`TurnOutput`/`Error` остаются уведомлениями о результате, а не отдельным
источником состояния ленты. В одной
session выполняется одна root-цепочка, но последующие `Send` принимаются в её
bounded runtime-очередь. Разные sessions по-прежнему работают параллельно.
`POST /request` сохраняет stdio-compatible команды, но HTTP transport требует
явный `session_dir` в query.
Pending approval/user-input живут в app-server до ответа UI, timeout, cancel,
delete или shutdown. Если SSE connection оборвался до доставки
`ApprovalRequested`/`UserInputRequested`, новый клиент восстанавливает карточки
из начального `PendingRequestsUpdated` или версионного `/pending` без повторного
запуска turn'а.
После `/resume` интерфейс приложения открывает новый SSE connection к выбранной session.
Turns старой session продолжают работать в фоне в том же app-server process;
sidebar получает `SessionActivityUpdated`, а pending approval/user-input старой
session можно увидеть и закрыть после переключения обратно. Явная отмена
остаётся через `/cancel`, а удаление session отменяет только работу этой
session.
При переключении интерфейс приложения закрывает старый SSE connection, выполняет
`/resume`, затем подключает stream и получает историю в `SessionSnapshot`.
Поздние ответы и события старого выбора отбрасываются по generation окна.
Накопленные текстовые дельты сбрасываются при смене сессии; отложенный таймер
старого буфера не может дописать текст в новый чат. Если `/resume` завершается
ошибкой, клиент возвращает последнюю успешно открытую сессию и переподключается к её истории,
сохраняя черновик. Причина ошибки остаётся в уведомлении после восстановления
подключения. Несколько быстрых переключений не заменяют этот выбор промежуточной
сессией, а запоздавшая ошибка предыдущего выбора не переключает текущий чат.

### История И Выполнение В Подписке

`AppSessionSnapshot` содержит `session_id`, `stream_id`, `seq`, `transcript` и
`execution`, а также `root_thread_id` для фильтрации дочерних text events
после reconnect. Его `seq` относится к сессионному потоку и независим от pending
revision, хотя `stream_id` у этих двух представлений общий. HTTP/SSE и stdio
используют одну подписку. Сервер берёт снимок под тем же lock, под которым
обновляет live projection и нумерует события; после снимка отдаёт только события
с большим номером. Клиенту не нужно склеивать ответ `/history` с параллельными
deltas. `/history` остаётся самостоятельным чтением live/cold transcript.

Строка `AppTranscriptMessage` передаёт `timestamp_ms`: время первого появления
её canonical identity в journal, в Unix milliseconds. При замене истории и
compaction удержанные message/part ids сохраняют исходную дату; завершение,
повторный checkpoint и открытие чата её не обновляют. Tool-карточка сохраняет
дату первого записанного call, а не результата. Пока строка ещё принадлежит
live progress, используется время создавшего её события; после settlement
источник — первое durable событие (`ModelMessageRecorded`, response или history).
Stream-дельты не записываются в journal, поэтому точное время первой дельты
задним числом не восстанавливается. Неизвестная дата остаётся `null`, без
подстановки времени файла или открытия. Клиент показывает локальные дату и время.
Старый disposable read-index пересоздаётся по новой версии формата; canonical
journal не изменяется.

Runtime EventSink обновляет live progress непосредственно при публикации
события, без промежуточной очереди с потерями. Пока root turn не подтверждён,
его часть transcript целиком принадлежит live projection; завершённые ходы
восстанавливаются из canonical journal. `TurnFinished` или runtime `Error`
сами по себе не очищают progress: app-server заменяет его после завершения
runtime и записи settlement. При переполнении клиентского ring подписка
повторяет получение снимка, а не пытается восстановить потерянные deltas.

Один app-server run может выполнять несколько root turns из очереди follow-up.
Перед `TurnStarted` следующего root turn сервер обновляет завершённый префикс
из уже подтверждённой истории, включая ограниченную страницу и её cursor для
persisted session. Проекция выполняется вне lock сессионного представления;
замена префикса, сброс предыдущего live progress и публикация `TurnStarted`
атомарны для подписки. Поэтому reconnect во время follow-up сохраняет ответ
предыдущего turn, доставленный ввод и текущий partial answer без дубликатов.
Первый `TurnStarted` использует префикс, подготовленный при подключении runtime.

`app_server/runs.rs` владеет admission, адресом запуска и его cancellation token
для обоих транспортов. `execution.active` содержит `run_id` и статус `running`
или `cancel_requested`; `execution.last` хранит последний завершённый запуск со
статусом `success`, `error`, `canceled` или `timeout` и причиной ошибки.
Запрос отмены только сигналит token и публикует `cancel_requested`. Он не
удаляет run и не формирует фиктивный ответ на исходный `send`. После
подтверждённого завершения отмены runtime сервер публикует `canceled` сразу.
История ещё может обновляться из журнала, а следующий `send` ждёт освобождения
reservation. Shutdown тоже дожидается обновления. Ошибка записи самого
settlement отображается как `error`.
Новый ввод во время `cancel_requested` получает явный отказ до добавления
в очередь. Клиент может сохранить черновик и отправить его после завершения
отмены.
Очистка истории принимается только без активного run под тем же admission lock;
во время работы, включая `cancel_requested`, команда возвращает явную ошибку.
Shutdown закрывает admission и ждёт завершения runtime; удаление session
выполняется после этого, чтобы поздний settlement не восстановил удалённые файлы.
Resume и удаление сериализуются по каноническому пути одной session, включая
ещё не созданный каталог и путь к её `journal.jsonl`. Ожидание settlement
этой session не блокирует создание, resume или удаление других sessions.
Принятая операция удаления принадлежит серверу: отключение её HTTP-клиента
не прерывает settlement и не освобождает путь до окончания удаления данных.
Событие `Shutdown` в адресном session stream завершает только эту сессию;
оно не означает остановку общего HTTP-процесса.

Закрытие окна или потеря сети не отменяет работу. Интерфейс приложения сохраняет занятость до
состояния сервера; запоздалый HTTP-ответ `/cancel` не снимает её с нового run.
При перезапуске backend live execution создаётся заново; durable transcript
восстанавливается из journal, а незавершённый процесс не запускается повторно.

### Согласование Очереди И Подтверждений

`AppPendingRequests` — полный snapshot `approvals`, `user_inputs` и
`queued_user_messages` с обязательными `session_id`, `stream_id` и `seq`.
`stream_id` создаётся заново при запуске live app session, включая cold resume
того же `session_id`; `seq` монотонен только внутри этого stream.
Это версия pending projection, а не history, config или состояния завершения turn.

Общая для HTTP и stdio подписка `AppSubscription` сначала возвращает
`PendingRequestsUpdated { snapshot }`, затем обновления той же формы.
Подписка регистрируется до получения начального снимка. Для pending хранится
одно последнее полное значение: медленный клиент может пропустить номера
`seq`, но очередной snapshot содержит всё состояние. Runtime deltas сохраняют
отдельный bounded broadcast с `EventStreamLagged` и новым сессионным снимком.

App-server присваивает pending revision и публикует snapshot под одним lock.
Каналы ответа approval/user-input хранятся отдельно; удаление запроса отражается
в projection до ответа HTTP-команды. Watcher закрытого requester-а тоже
публикует удаление; отключение клиентского окна не считается решением человека.
Runtime публикует состояние очереди под её mutation lock через `watch`, включая
edit, delete, delivery, follow-up и очистку при отмене. `/pending` синхронизирует
это последнее значение перед чтением. Проекция не восстанавливает очередь из
потенциально запоздавших или потерянных `Steering*` events.

В интерфейсе приложения начальный snapshot stream задаёт `(session_id, stream_id)`. После этого
клиент применяет snapshot из SSE или `/pending`, только если его `seq` больше
уже применённого. Каждый SSE open меняет локальное поколение чтений: ответы
от предыдущего подключения отбрасываются даже при совпадающем session path.
Ответ `/pending` не может самостоятельно сменить stream. Алгоритм находится
в `proteus-client-common::pending::PendingCursor` и не зависит от UI-фреймворка.

`ApprovalRequested`/`Resolved`, `UserInputRequested`/`Resolved` и `Steering*`
сохраняют значение уведомлений о произошедших действиях. Интерфейс приложения использует их для
прочего отображения, но списки pending обновляет только из versioned snapshot;
поздние ответы команд также не восстанавливают строки очереди.

## Session Store

Если runtime знает путь пользовательского конфига, он создаёт session store
рядом с config home (состав файлов внутри session directory — раздел «Файлы
Сессии И Durable Snapshots» выше). Для default layout
`~/.config/Proteus-harness/configs/config.toml` session store живёт в
`~/.config/Proteus-harness/sessions`. Пустой старт app-server не создаёт session
directory: она материализуется при первом canonical record (`turn_opened`).
Поэтому repeated refresh/start UI не засоряет список пустыми sessions.

```text
<config-dir>/sessions/<encoded-workspace>/<10-digit-id>/session.json
<config-dir>/sessions/<encoded-workspace>/<10-digit-id>/journal.jsonl
<config-dir>/sessions/<encoded-workspace>/.<10-digit-id>.write.lock
<config-dir>/sessions/<encoded-workspace>/<10-digit-id>/config_snapshot.json
<config-dir>/sessions/<encoded-workspace>/<10-digit-id>/blobs/<sha256>.json
```

`.<10-digit-id>.write.lock` — постоянный lock-файл рядом с каталогом сессии,
а не признак живого owner сам по себе. При первой записи process берёт на нём
exclusive advisory lock до материализации session directory и держит до конца
writer lifetime; конкурентный writer той же session отказывает до изменения
её файлов. `SessionStore` одной canonical session разделяют writer; реестр хранит
только слабые ссылки. После закрытия последнего store и завершения всех
допущенных blocking-транзакций освобождаются проверенная history и lock.
Повторное открытие во время уничтожения прежнего writer ждёт освобождения
его lock; другие sessions этим ожиданием не задерживаются. Отмена ожидающего
caller не обрывает commit/rollback и не передаёт writer новому store раньше времени.
ОС также освобождает владение при закрытии process, включая crash/kill, после
чего другой writer может продолжить с проверенного cold state. Обычные
`history`, inspect и replay lock не берут и файл не удаляют.

Удаление собственной live session сначала закрывает admission и ждёт settlement,
затем выводит прежний writer из обращения и удерживает его OS lease до физического
удаления каталога. Оставшиеся handles этого writer больше не могут читать его
write-state или писать и заново создавать сессию. Постоянный lock-файл остаётся
снаружи каталога; удаление по одному пути не заимствует lease другого runtime.

Пример:

```text
/home/alice/.config/Proteus-harness/sessions/home|alice|game/1234567890/journal.jsonl
```

`encoded-workspace` строится из canonical path рабочего каталога:

- path components соединяются через `|`;
- буквы, цифры, `-`, `_` и `.` сохраняются, включая кириллицу;
- пробелы, `|`, `%` и другие символы кодируются обратимыми uppercase
  percent-escape последовательностями (`моя игра` → `моя%20игра`);
- корневой workspace `/` кодируется как `%2F`.

Имя самой session directory не дублирует имя workspace и дату: workspace уже
находится в parent directory, а время создания/изменения берётся из metadata
файловой системы. Новая session получает 10-значный numeric basename,
детерминированный из внутреннего UUID; полный `SessionId` сохраняется в
`session.json` schema v4 вместе с `journal_schema_version = 21`. Перед записью runtime
проверяет metadata, поэтому коллизия коротких имён завершается ошибкой и не
смешивает histories.

Reader принимает только basename из 10 ASCII-цифр с обязательным
`session.json` schema v4 и journal schema v21. UUID-basename directories,
прежние session/journal schemas и неизвестные wire/storage формы
отвергаются явно: pre-release cutover не содержит legacy decoder или dual-read.
Обычный каталог и автоматический выбор последней session пропускают
несовместимые или нечитаемые отдельные сессии, записывая причину в диагностический
лог. Ошибки доступа к самому каталогу остаются явными. Такие session directories
не показываются в обычном
списке, остаются на диске без изменений и не блокируют создание новой session.
Удалять или вручную перемещать историю при смене схемы не требуется.
Непосредственное чтение журнала, audit и replay сохраняют полную строгую проверку;
каталог не конвертирует records и не переписывает номера версий.

На Unix обычный каталог хранит ограниченный кеш сводок в памяти процесса.
Повторный просмотр неизменённых сессий проверяет metadata файлов вместо
повторного чтения JSONL и восстановления всей истории. Изменение `session.json`,
журнала или blob-файлов меняет версию источника; проверяются размер, inode, mtime и
ctime с наносекундами. Изменившийся во время строгого чтения снимок не кешируется.
Кеш ограничен 512 сессиями и 8192 файловыми отметками; каталоги с более чем
256 blob-файлами обходят memory cache. Ошибки не кешируются. Workspace проверяется
и при попадании в кеш. HTTP выполняет чтение каталога через blocking pool,
не занимая поток async-обработчика файловым I/O.
В session directory дополнительно сохраняются `.read-summary.sqlite` и
`.read-view.sqlite`. Сводка, расход, context statistics, canonical conversation,
UI transcript и model-context observations читаются независимо. Сообщения и
observations хранятся отдельными строками с ключом позиции и SHA-256 payload;
чтение одной страницы не декодирует остальные сообщения. Каждая запись
ограничена 64 MiB; fingerprint допускает до 8192 blob-файлов источника.
SQLite page cache ограничен 2 MiB на открытое соединение, mmap отключён.
Индекс содержит версию формата, journal schema и общую версию источника.

Это атомарно заменяемые read snapshots: сборка идёт транзакцией во временный
SQLite-файл с правами 0600, `journal_mode=DELETE` и `synchronous=FULL`, затем
файл устанавливается через rename после повторной проверки источника.
Постоянные WAL/SHM для такого индекса не нужны. Это отличается от append-writer
из эксперимента SQLite/Turso. Повреждённый индекс пересобирается из журнала;
производные файлы можно удалить. Старые JSON read-cache не читаются.
Schema и содержимое канонического журнала не меняются. Версию read-cache нужно
увеличивать при изменении смысла проекции, даже без изменения DTO.

При совпадении версии app-server resume сразу использует сохранённые данные.
При расхождении он показывает последнее корректно сохранённое содержимое,
а проверку и обновление выполняет в фоне, публикуя replacement session snapshot.
Устаревшая сводка не помечается актуальной в memory cache. Фоновое обновление
не захватывает writer lease и не затирает завершившийся за это время новый turn.
Сводки закрытых сессий обновляет дедуплицированная очередь: до двух workers и
128 ожидающих задач. После сохранения клиент получает глобальное SSE-событие
`session_catalog_updated` и перечитывает список. Устаревшая пустая проекция
не исключает последнюю сессию из автозагрузки: другой клиент мог её наполнить.
Успешная очистка и завершение turn сохраняют новую проекцию сразу.
Повреждённый или несовместимый кеш отбрасывается с переходом к строгой проекции.
На платформах без Unix fingerprint сохраняется прямое строгое чтение.

Полная SQLite-проекция обновляет только изменённые строки и удаляет лишний суффикс.
В этом пути неизменённые строки проверяются по содержимому и checksum без нового
Rust payload-буфера; полный обход и хеширование сохраняются. Повреждённая база или
длительный reader приводят к атомарной замене проекции. Постоянный disposable
`.read-view.lock` согласует обновление и замену: открытие reader фиксирует
поколение под shared lock, replacement использует exclusive lock. Поэтому
очистка rollback journal после сбоя не открывает читателю смешанное поколение.

При завершении turn app-server дополнительно использует инкрементальный путь.
Вместе со строками сохраняется checkpoint проекции: точная граница complete
prefix JSONL, последний `session_seq`, SHA-256 префикса и привязка к header
сохранённого поколения. Следующее обновление сначала полностью и строго
проверяет канонический журнал, включая все старые blobs. Только после этого
renderer проверяет независимость новых фактов от сохранённого transcript.
Для обычного нового turn и workflow checkpoint без compaction допускается
добавление строк: сохранённая canonical history должна остаться точным
префиксом checkpoint. Её сообщения сверяются потоковыми SHA-256, взятыми из
валидатора на прежней границе; повторённый префикс не рендерится заново.
Его parts должны быть уже явно зафиксированы прежними `HistoryMutated.messages`:
первый явный commit неявно захваченного tool result требует полной проекции,
поскольку способен сделать видимым более ранний model response.
Старые display rows не декодируются и не сериализуются целиком. Обновлённые
conversation/transcript rows, usage/context, header и новый cursor публикуются
одной SQLite-транзакцией с повторной проверкой источника и поколения.

Поздняя ссылка на старый message/part/call/turn, citation, replacement,
compaction, неподходящий checkpoint или отказ публикации используют полную
проверенную проекцию. При отказе кеша результат остаётся доступен из памяти.
Отметки времени, visibility и tool lifecycle сохраняют прежний смысл; SQLite
не разрешает восстановление execution state. Этот путь сокращает display work,
но не обещает O(хвост) всей операции: строгая проверка, временные индексы
идентичностей, usage и context statistics по-прежнему зависят от истории.

При построении transcript строки до последнего видимого `Replace` без compaction
не восстанавливаются: эта запись полностью сбрасывает display rows и dedup state.
`Replace` текущего live turn не является такой границей, а compaction сохраняет
прежнюю display history. Проверка журнала, root/tool visibility, final results и
первые даты message/part/call по-прежнему охватывают все records, включая пропущенный
render-префикс. Это сокращение replay после очистки/замены, не incremental disk
recovery и не новый источник истины; при отсутствии границы replay начинается с нуля.
После такой границы индекс дат удерживает только message/part identities исходных
сообщений replay-суффикса; первые даты по-прежнему ищутся во всём журнале. Call dates
остаются глобальными, в том числе при совпадении id с hosted card. Отдельной полной
копии wanted identities нет.
Usage и model context сворачиваются при строгом чтении. После его успеха renderer
делает несколько проходов по тому же префиксу: сохраняет compact visibility/date
indexes, затем строит строки. Каждый payload освобождается до следующей записи;
raw records всего журнала одновременно не удерживаются. Повторные display-проходы
не гидратируют hook/request/context payload, не нужные transcript. Canonical history
перемещается в read model без второй копии. Summary по-прежнему читает workspace
identity и timestamp файла после rendering. Выходные строки, текущая история,
validation indexes и одна большая запись остаются реальными затратами памяти;
это не фиксированный предел RAM и не утверждение об ускорении без замера.
Каждый повторный проход сверяет SHA-256 зафиксированного JSONL-префикса перед
успешным завершением; замена файла по path или новый append не расширяют snapshot.
Ошибка любого прохода не публикует частично построенные строки.
История, состоящая только из history mutations и открытия/завершения ходов,
рендерится за два прохода, если нет видимого hard reset или hosted activity.
Остальные журналы сохраняют общий путь. Индекс подтверждённых частей строится
только при наличии model response с частями после границы replay; при этом
подтверждения по-прежнему ищутся во всём зафиксированном префиксе.

Внутри одного rendering временный lookup `call_id -> последняя строка` обновляется
при добавлении каждой tool/hosted card и сбрасывается вместе с display rows.
Поздний result и resolution находят карточку без обратного прохода по всем строкам;
при повторном id обновляется последняя карточка, как и прежде. Lookup не хранится
в session/cache, не меняет timestamp и не подменяет поиск карточки для citation:
тот по-прежнему учитывает актуальные `name` и `metadata.provider_hosted`.
Дополнительная память пропорциональна числу различных tool id текущего rendering;
это не incremental projection между чтениями и не измеренный runtime-выигрыш.

Холодные HTTP `/history`, `/conversation`, `/context` и `/usage` используют
одну свежую read-проекцию, не создавая runtime сессии и не получая writer lease.
При несовпадении версии эти запросы строго пересчитывают и сохраняют проекцию;
устаревший display cache не выдаётся как актуальный read-only ответ.
`/usage` и `/context` читают отдельные компактные секции индекса без текстов
истории; при отсутствии свежей секции остаётся строгое чтение журнала.

У последней строки завершённого хода в истории и снимках может быть поле
`turn_metrics`. В `models` перечислены пары `provider` и `model` из запросов
корневого потока в порядке завершения, без повторов. Прямые вызовы связываются
с ответами по `exchange_id` в той же ревизии. Дочерние потоки, вспомогательные
вызовы и неуспешные запросы в расчёт не входят. Клиент считает скорость за ход
по формуле `1000 × output_tokens / elapsed_ms`. Числитель суммирует выходные
токены провайдера, знаменатель складывает длительности запросов, включая
ожидание первого токена. Паузы между вызовами на результат не влияют.
Если хотя бы у одного успешного вызова нет счётчика либо длительность
неположительна, оба итога равны `null`. Предварительный хвост без проверенного
журнала может получить эти сведения после фонового обновления. Формат
проекции 3 восстанавливает их при чтении старой сессии без изменения журнала.

`GET /history/page?session_dir=...` возвращает `{revision, start, total,
messages, base}`. По умолчанию страница содержит до 50 строк. Параметр
`limit` принимает целые значения от 1 до 100. Для предыдущей страницы
Desktop запрашивает `before=<start>&revision=<revision>&limit=100`.
Размер начального снимка и блоков на диске при этом не меняется.
Позиции относятся только к указанной
ревизии: сервер отвергает несовпадение вместо смешивания страниц. Известная
клиенту завершённая ревизия остаётся пригодной для просмотра во время нового
turn, пока её индекс не заменён. Полный `/history` сохраняет прежнюю семантику.
Страница без `revision` проверяет источник после чтения хешированных строк.
В Unix при одновременном холодном чтении `/conversation` и `/history/page`
без заданной ревизии Core по очереди восстанавливает проекцию одной сессии.
Ожидавший запрос повторно проверяет свой раздел кэша и использует его,
если первый запрос успел сохранить актуальные данные.
Если указатель HEAD отстал, но именной индекс текущего источника уже записан,
сервер читает страницу из этого индекса и снова проверяет источник. Утрата
самого HEAD не добавляет предварительного открытия снимка к холодному чтению.
При отсутствии пригодного индекса полный `/history` и страничное чтение
делают одну попытку строгой проекции. Явно запрошенную ревизию разрешено
восстановить только при совпадении fingerprint канонического источника до и
после чтения; новые строки не выдаются под старой ревизией. При невозможности
сохранить производный индекс проверенный результат возвращается из памяти,
без цикла повторов.

`GET /history/turns?session_dir=...&revision=...` возвращает
`{revision, total, user_rows}` для навигации по ходам. `user_rows` содержит
отсортированные номера строк пользователя с нуля по всей указанной ленте.
Ответ не содержит текстов, результатов инструментов и вложений. При первом
запросе Core извлекает позиции из проверенных страниц и сохраняет компактный
индекс. Запрос не читает канонический журнал для восстановления утраченной
проекции. Если ревизия недоступна, клиент может обновить снимок.

`POST /resume/stream` принимает тот же запрос, что и `POST /resume`, и
возвращает NDJSON. Перед обязательным `finished` с обычным ответом команды
может прийти одна запись `history` с каноническим путём сессии и страницей
её хвоста. Core отправляет эту страницу, если к моменту открытия есть
проверенная ревизия ленты. При отсутствующей или отставшей проекции
хранилище с поддержкой быстрого хвоста может открыть сессию с
предварительными строками в `/events`, пока Core сверяет журнал в фоне.
Эти строки приходят без курсора проверенной истории. В хвосте из текстовых
добавлений с пакетом от 100 сообщений Core формирует только последние 50
видимых строк, учитывая первые даты и повторные идентификаторы частей по
всему полученному хвосту. При фоновом обновлении Core может хранить проверенные
канонические сообщения и строки для показа в компактной форме. Перед заменой
предварительных строк Core завершает попытку сохранения и читает страницу
точной ревизии. Если страница недоступна, он возвращает полный проверенный вид.
Успешный `finished` подтверждает, что сессия доступна для команд и подключения
к `/events`.

`GET /history/cached-tail?session_dir=...` читает последнюю сохранённую
страницу из индекса без проверки актуальности. Если страницы нет или
она повреждена, возвращается `null`. Эту страницу можно показать до первого
снимка сессии. Запрос не открывает журнал и не сверяет его текущую ревизию.
Клиент заранее догружает страницы при приближении к краю окна в обе стороны.
Окно просмотра удерживает до 200 строк с бюджетом payload 8 MiB; видимые строки
и одна страница остаются целыми, даже когда они превышают бюджет. Дальний край
вытесняется, а обратная прокрутка читает его снова. Текущий хвост с live-событиями
хранится отдельно; текущий turn остаётся целиком до settlement. Переход к
последним сообщениям и отправка возвращают live-хвост. Смена ревизии сохраняет
только подтверждённый префикс, ответы от старого запроса игнорируются.

`GET /history/tool-state?session_dir=...&name=...` возвращает
`{revision, tool}`: последний принятый top-level tool с точным именем во всей
проверенной display-проекции, независимо от окна клиента. `tool` содержит только
`call_id`, `name`, `status`, `args`, `effective_args`; отсутствие совпадения
обозначается `null`. Для `update_plan` учитываются только завершённые вызовы
со статусом `done`. Для остальных инструментов пропускаются `failed` и `denied`.
Пустые и не подходящие потребителю аргументы принятой строки остаются авторитетными.
Индекс хранит одну компактную запись на имя tool и обновляется вместе с full-save
или подтверждённым append. У старого актуального display cache он достраивается
построчно без загрузки conversation или полного transcript в память. Каждый
ответ проверяет fingerprint канонического источника до и после чтения.
Этот endpoint сам не восстанавливает canonical projection и не открывает runtime:
при отсутствии актуального проверенного display возвращается HTTP 409 с просьбой
обновить history snapshot, а не ложное `tool: null`. Повтор нужен после нового
snapshot/revision; периодический опрос не требуется. Отсутствующее/пустое `name`,
control characters и некорректные query parameters возвращают HTTP 400.

Открытие сохранённой app-server session читает из SQLite только metadata, usage
и последнюю страницу transcript. Canonical conversation и model context не
материализуются в idle runtime. Читатели актуальной conversation и полного
read model отклоняют уже устаревшую generation до декодирования payload;
запрос страницы с другой revision также отклоняется до чтения строк.
Явно запрошенная прежняя revision и stale display остаются доступны до
замены кеша. Повторная проверка source после чтения сохраняется: append во
время декодирования не делает результат актуальным.
При отсутствии индекса первичная строгая
проекция потоково проверяет полный журнал; её временный пик не ограничен размером
страницы, но не включает сумму всех старых распакованных payload. Перед исполнением runtime восстанавливает execution state
под writer lease. После settlement всей цепочки root/follow-up или clear
декодированная история и writer validation cache освобождаются. OS writer lease
и identity остаются у session до её закрытия; повторное продолжение снова
валидирует журнал с тем же lease.

Telemetry для `/context` читается построчно и кешируется отдельно от текущей
истории и activity. Кеш ограничен 16 event logs, 128 записями и 8 MiB
сериализованных данных, максимум 1 MiB на запись. Изменение inode, размера,
mtime или ctime исходного файла инвалидирует запись; непостоянный снимок не
кешируется. Текущие activity и diagnostics вызывающей стороны не замораживаются.

Read-cache не является источником состояния для исполнения: перед первым Send,
module command или clear после cached resume runtime получает существующий OS
writer lease, полностью проверяет журнал и восстанавливает canonical history,
revision, interruptions и model context. Продолжение на подменённом или устаревшем
контексте кеша исключено; при ошибке исходного журнала model/tool не запускаются.
Обычный audit/replay всегда читает исходные записи, даже при наличии кеша.
Декодирование payload использует конкретный DTO выбранного `JournalKind`,
без повторной упаковки полного JSON в tagged envelope.
Blob payload после проверки размера и SHA-256 читается сразу в этот DTO,
без промежуточного дерева `serde_json::Value`; inline payload использует ту же
таблицу типов и те же правила валидации.
Проверка известных `part_id` сравнивает содержимое, но сохраняет копию только новой части;
неизменившиеся части не копируются заново на каждом model request.

Чтения только производных данных — `load_messages`, холодные fallback-и
`conversation_snapshot`, `usage_snapshot`, `history_revision` и сводки каталога —
применяют тот же строгий валидатор построчно, без отдельного накопления всех
`JournalRecord`. Usage и model context сворачиваются только там, где нужны
результату; canonical history и необходимые validation indices остаются в памяти.
После первой semantic error чтение всё равно проверяет оставшиеся полные записи
и blobs: более поздняя ошибка parse/hydration сохраняет прежний приоритет.
Это не обход validation, writer lease или source rechecks. Raw inspection/replay
по явному запросу по-прежнему могут получать полные records. Read-model renderer
получает повторяемый источник только после успешной полной validation.
Удаление промежуточного Vec не задаёт общий предел памяти и не является замером RSS.

Кандидат следующего append использует структурно разделяемые индексы и
copy-on-write history/payloads. Изменения кандидата изолированы до успешного
`sync_data`; ошибка validation или записи не изменяет committed state.
Под OS writer lease каждый ход один раз читает revision и interruptions из
этой проверенной проекции. Та же выборка задаёт базовую ревизию в
`TurnOpened` и передаёт список interruptions в Workflow. При завершении
хода сверка history и числа уже
подтверждённых compaction checkpoints использует то же committed state,
включая checkpoint с потерянным ACK. Полный журнал с прошлыми model requests
и tool outputs повторно не разбирается в async-потоке; счётчик compactions
обновляется вместе с durable history mutation и восстанавливается при replay.

При заполнении объявленного checkpoint result binding валидатор знает точную
позицию единственного вставленного сообщения. Стабильность его parts проверяется
по общему индексу `known_parts`, включая identities из model/hook trace; уже
проверенные неизменные payloads history повторно не хешируются. Полная проверка
уникальности активных message/part IDs остаётся перед этой сверкой: более поздний
history append мог занять зарезервированный ID. Это локальное переиспользование
проверенного состояния writer/replay, а не доверие к display cache и не обход
строгой валидации входящих history mutations.

Факты model context также обновляются после каждого durable append без хранения
текстов запросов. `TurnOpened` фиксирует отдельный prefix snapshot: поздние
responses и последующий clear не меняют context уже принятого хода. Начало
следующего хода получает этот snapshot writer-а вместо чтения всех старых
model requests; cold resume и replay используют ту же обработку событий.
После завершения хода app-server перестраивает transcript/read-index из
канонического журнала на blocking worker. Transcript читает canonical parts
по ссылке: повторные и скрытые части отбрасываются без копирования их payloads;
owned данные создаются для выходных строк. Дедупликация и порядок частей не
меняются, дата сообщения вычисляется по исходным identities до фильтрации.
Когда временные records, JSON и
conversation этого построения уже освобождены, Linux/glibc получает один
`malloc_trim(0)`: свободные страницы возвращаются ОС вместо удержания пиков
в allocator arenas. Это не меняет live allocations или writer state и не
запускает фоновый таймер; на остальных платформах этот hint отсутствует.
Холодная инициализация writer по-прежнему восстанавливает его на blocking worker.
Её строгий проход сохраняет готовое validation state для следующих append и
возвращает компактный `JournalResumeState`: текущую историю, revision,
interruptions, usage, model context и последний history turn. Writer остаётся
владельцем validation history; runtime получает одну необходимую копию и
принимает её move. Старые request/hook/checkpoint payload не передаются runtime;
повторного применения всех записей ради writer нет.

Workspace задаётся именем внешней `<encoded-workspace>` directory. Resume
декодирует этот parent до создания runtime services, event log sink и tool
registry. Поэтому перенос session directory под другой encoded workspace или
переименование внешней папки меняет cwd при следующем cold resume; активную
session во время записи перемещать нельзя. Target workspace обязан
существовать, а имя — быть canonical encoding его пути. Runtime builder
получает identity и workspace из уже проверенного `SessionStore`; поле
`workspace_path` в `session.json` schema v4 сохраняется как часть
формата, но authoritative workspace остаётся encoded parent directory. Caller
передаёт только session directory и новый `ThreadId`.

## History

`AgentRuntime` разделяет runtime services и session state. Runtime services
держат cwd, registry, event emitter, approval transport и permission mode.
`SessionState` держит `SessionId`, `ThreadId`, `run_lock`, in-memory history,
optional session store и bounded root-steering queue.

Session state держит активную history projection в памяти во время исполнения.
Для persisted session после settlement она выгружается. `AgentRuntime::history()`
теперь возвращает `Result<Vec<CanonicalMessage>>`: явное чтение idle session
загружает snapshot с диска, передаёт ошибку вызывающей стороне и не закрепляет
полную историю в runtime. `conversation_snapshot()` сохраняет согласованные
revision, messages и model context. In-memory session без store сохраняет историю
в памяти. После обычного turn
runtime добавляет `history_mutated/append`. Если workflow вернул
`HistoryCompactionReport` с `changed = true`, runtime заменяет in-memory history
и добавляет `history_mutated/replace` с полной compacted projection и lineage.
Старые records остаются в journal, но resume fold получает короткую историю.

Conversation history хранит persistent сообщения: user prompts, ordered
assistant messages и tool results, которые нужны для продолжения диалога.
Несколько model output items не склеиваются: их порядок и optional
`CanonicalMessage.phase` сохраняются для следующего request, resume и cold
transcript. `ContentPart::Context` из `ContextBuilder` добавляется только в
model request текущего turn и не дописывается в runtime history/session store.
User prompt текущего turn сохраняется в in-memory history и journal
сразу после `TurnStarted`, до вызова workflow. Поэтому если workflow,
provider, tool loop или процесс падает позже, принятый prompt не пропадает из
resume/history. Workflow получает input history, который уже заканчивается
этим сохранённым user message, и возвращает только `new_messages` текущего
turn-а с ролями assistant/tool. Для обычного turn runtime дописывает этот
suffix без повторной передачи user prompt. Changed compaction дополнительно
возвращает `history_replacement`: compacted persistent snapshot обязан сохранить
точный current user message вместе с его id либо его явно объявленное сокращённое
представление. `HistoryCompactionReport.user_message_replacements` связывает
`source_message_id` с новым `replacement_message_id`; цепочка нескольких
compactions должна завершаться сохранённым conversation user message с provenance
`Compactor`. Изменение содержимого под исходным id запрещено. Оригинал остаётся
в admission record журнала и пользовательском transcript; model history и cold
resume используют сокращённое представление. Runtime атомарно заменяет историю
этим snapshot-ом и затем дописывает `new_messages`.

`workflow/v23` также позволяет вернуть `WorkflowFailure` с накопленным history
update. Core проверяет и сохраняет его до settlement со статусом `Error`.
`coding.codex_loop` использует этот путь: если tool завершился, а следующий
model call упал, новый turn получает прежний call/result и после перезапуска
runtime. Если до ошибки пришли завершённые assistant messages, workflow также
сохраняет их из `ModelFailure.completed_messages`. Внутренние summary messages
ошибочного preparation hook не включаются в этот progress. Принятый replacement
после compaction можно сохранить без нового ответа; staged candidate, который
checkpoint отклонил или не подтвердил, через failure update не публикуется. Автоматического повтора tool или продолжения workflow с места падения
этот механизм не выполняет.

При обычном `ContextWindowExceeded` текущий turn остаётся `Error`.
`coding.codex_loop` учитывает сохранённое заполнение известного окна при
preflight следующего turn, в том числе после cold resume. Последний реальный
usage успешного предыдущего ответа также участвует в этой оценке. Если оценка достигает
текущего порога hook `codex_compact`, summary выполняется перед обычным model request.
Pre-turn summary получает только старую историю; текущий принятый ввод
добавляется после сжатия без изменения текста и id.
Неизвестное окно само по себе не включает принудительное сжатие. Это отдельная
оценка контекста: provider usage и стоимость не увеличиваются из-за ошибки.
Подробности и граница parity — в [Codex baseline](../development/codex-baseline.md).

`host.context.prepare` запускает ordered `BeforeContext` chain на безопасной
границе, когда model stream закрыт и результаты предыдущего tool batch известны.
Hook видит материал и предыдущий проверенный candidate; модель для подготовки
не обязательна. Conversation-bound результат имеет host-owned execution/revision
target. Workflow хранит proposal отдельно до `host.history.checkpoint`;
`WorkflowCheckpointAck` возвращает фактические accepted messages и revision,
включая host-added результаты. Workflow принимает ACK как свою локальную
working history, сохраняя request-only context отдельно. Stale revision даёт
явную ошибку, без rebase или повторного запуска effects. Частная подготовка
без root target не создаёт conversation checkpoint. Потерянный ACK после commit
не отменяет принятую историю; cold read возвращает durable snapshot.

Workflow может раньше подтвердить progress через `host.history.checkpoint`.
В `coding.codex_loop` это происходит для каждого completed model item, включая
calls при открытом stream, после changed compaction и перед повтором оборванного
stream. Model IO и UI deltas продолжаются во время исполнения tool. Результаты
добавляются в следующий prompt после model items; промежуточный checkpoint
расширяет model prefix с прежними bindings, сохраняя durable result suffix.
Если предыдущий ACK уже вернул часть результатов, следующий checkpoint сохраняет
их точные canonical messages в своём prefix и объявляет bindings только для ещё
ожидаемых результатов. Core переносит оставшийся durable suffix отдельно:
частичный ACK не требует повторной регистрации завершённого вызова.
Временные lookup-индексы checkpoint строятся заново для его snapshot и не
подменяют ordered bindings: повторный history call остаётся неоднозначным,
уже существующий result запрещает новый binding, а перенос требует полного
равенства binding и canonical message. Индекс по message id сохраняет первое
совпадение, как последовательный поиск; порядок suffix задаётся bindings,
не порядком hash map. Индексы не сохраняются в journal или между checkpoints.
Выбранный результат tool попадает
в history вместе с `tool_result_recorded`; потеря ответа между Core и workflow
его не удаляет. Подтверждённый результат сохраняется и при Cancel, внешнем
workflow timeout или инфраструктурной ошибке следующего tool в том же batch,
даже если workflow не получил весь вектор результатов. Статус turn при этом
остаётся `Canceled`, `Timeout` или `Error`. Resume сохраняет эти данные при
аварийном завершении процесса, даже если `TurnSettled` не был записан.
Неподтверждённые model/tool facts не используются для угадывания workflow history.

Завершённая отмена с сохранённой историей также даёт нейтральный workflow-факт
`interrupted_turns { turn_id, after_message_id }`. Core восстанавливает его из
settlement/history records и не создаёт текст от имени пользователя.
`coding.codex_loop` добавляет в модельный request upstream `<turn_aborted>`;
маркер имеет стабильную identity и не попадает в обычную durable conversation.
Changed compaction удаляет прежние interruption facts, даже если anchor message
сохранился. Warm turn, cold resume и replay следующего поддержанного terminal
используют одинаковую проекцию.

Если workflow преобразует вызов модели, checkpoint явно связывает исходный
call с `execution_call` с тем же id. Например, Codex-loop проводит shell-команду
`apply_patch` через целевой patch tool: history и следующий model request
сохраняют исходный shell call, tool lifecycle и approvals показывают реальный
`apply_patch`. Core не разбирает shell-команды. Изменение заявленной операции
после checkpoint отклоняется; replay проверяет ту же связь.

Если side effect произошёл, но result не записан, journal сохраняет неизвестный
исход. `coding.codex_loop` при формировании следующего request добавляет для
такого function или freeform custom call prompt-only output `aborted`. Это
нормализация запроса, а не запись
успешного/неуспешного результата tool в history. В transcript карточка остаётся
`interrupted`. Runtime не переисполняет прошлые calls и не продолжает workflow
с его старого program counter.

`SessionId` и `ThreadId` по умолчанию создаются при построении `AgentRuntime`.
Builder умеет принять existing ids через `with_session_ids` или открыть
существующую session directory через `resume_from_session_dir`. При resume
runtime восстанавливает cwd из имени parent workspace directory, fold-ит
`journal.jsonl` в in-memory history и следующие turns добавляют новые records.

Во внешнем UI resume picker является app-client командой, а не visual-layer
логикой. HTTP app-server отдаёт список sessions через `GET /sessions`,
открывает live runtime через `POST /resume` и отдаёт transcript по
`GET /history?session_dir=<path>`. Выбранный чат хранит клиент; начальную
подсказку возвращает `/bootstrap`. Перезагрузка окна не меняет выбор других
клиентов. HTTP app-server держит несколько live `AgentRuntime` handles:
каждое SSE-подключение явно адресует одну session и получает её полный stream,
а также `SessionActivityUpdated` фоновых sessions для sidebar. Сам
`AgentRuntime` остаётся session-scoped.
При старте HTTP/STDIO app-server без явного `--resume-session` runtime
автоматически открывает последнюю непустую resumable session текущего
workspace. Если таких sessions нет, создаётся новый in-memory session id, но
каталог на диске появится при первом turn. `/new-session` регистрирует новый
адресуемый черновик. HTTP-клиент может менять его настройки в памяти и получать
SSE до отправки первого сообщения. Первый turn переносит настройки в сохранённую
сессию, после чего она доступна в каталоге `/sessions`.
Глобальный CLI `--new-session` одинаково выбирает новую сессию для HTTP и
stdio; сочетание с явным `--resume-session` отклоняется.
Клиент может читать директории из
`<config-root>/sessions/<encoded-workspace>/`, фильтровать список по
conversation title/branch/session id и затем перезапускать или переподключать
transport с `--resume-session <session-dir>`. Runtime вызывает
`resume_from_session_dir`, валидирует весь journal и продолжает append в эту же
session directory. Путь прямо к `journal.jsonl` трактуется как указание на
parent session directory.

CLI тоже принимает `--resume-session <session-dir-or-journal.jsonl>` для
single-turn и interactive mode; это тот же runtime builder path, без отдельной
client-side slash-команды.

Каждый исходный `run()` создаёт новый `TurnId`; автоматический follow-up из
очереди получает следующий `TurnId` той же root-цепочки. Каждый такой Turn
создаёт distinct `ExecutionId` и минимальный `ExecutionScope`, владеющий его
cancellation token. `run_lock` живёт в
`SessionState` и не даёт двум turns одной session одновременно читать и
перезаписывать history. Разные sessions имеют разные `SessionState`, поэтому
HTTP app-server может вести их turns параллельно без обхода runtime lock.
Ключи live sessions и locks session store нормализуются через canonical
session directory. Для ещё не созданного каталога нормализуется ближайший
существующий предок и оставшийся путь; опубликованный путь сразу абсолютный
и не меняется после первой записи. Read-only lookup не создаёт каталоги.
Это убирает ситуации, где один и тот же `journal.jsonl`
открыт через разные path spellings и два runtime handles параллельно пишут в
один journal без общего lock.

При обычном построении runtime новая session directory создаётся заново, если
session store подключён. Для восстановления нужно явно передать путь к старой
session directory.

## Prompt Replay

Команда `replay prompt` открывает session тем же строгим reader-ом, что resume
и `eval report`, валидирует весь journal и извлекает сохранённый
`model_request_recorded` после `RequestShaper`. Путь может указывать на session
directory или прямо на `journal.jsonl`.

Правило выбора fail-closed: явный `--exchange-id` должен существовать и иметь
terminal `model_response_recorded`; без id разрешён только journal с одним
завершённым exchange. При нескольких exchanges команда требует id и печатает
доступные значения. Request без response остаётся interrupted exchange и не
трактуется как пустой ответ.

Replay строит model adapter из указанного config profile и передаёт ему
сохранённый `CanonicalModelRequest` без повторного context building,
preparation, selection hooks или shaping. `ModelService`, workflow, tool registry
и `ToolOrchestrator` в execution path не входят. Поэтому local tool calls из
нового ответа не исполняются: команда завершает provider call и перечисляет их
в отчёте. `ModelRef` не переписывается, поэтому recorded/replay model совпадают;
конкретный выбранный transport показывается полем `replay_adapter`.

Provider-hosted tools потенциально выполняются внутри provider call, поэтому
request с ними по умолчанию отклоняется до обращения к adapter-у. Флаг
`--allow-hosted-tools` является явным согласием отправить исходный request с
этими tools без фильтрации. Исходный journal всегда остаётся read-only; durable
durable хранилища replay runs сейчас нет.

Human report и JSON schema v2 (`--json`) содержат обязательные
execution/exchange ids, optional session/thread/turn ids, recorded/replay
model, adapter, оба outcome и usage, text equality,
число local tool calls, hosted activities и citations, а также длительность
adapter call. Несовпадение текста не меняет exit status само по себе:
генерация может быть недетерминированной. Это prompt replay одного provider
call, а не live rerun tools.

### Root-Session Steering

Если пользователь отправляет сообщение во время активного root turn-а,
`AgentRuntime` атомарно кладёт его в FIFO-очередь session state. Очередь
ограничена 32 сообщениями, 512 KiB суммарного UTF-8 текста и 256 KiB на одно
сообщение. Переполнение и пустой текст завершаются явной protocol error без
legacy fallback.

App-server готовит вложения по порядку входящих отправок. Пока хранилище
принимает вложение, реестр исполнения доступен для отмены текущего turn-а.
После подготовки App-server повторно проверяет, может ли принять сообщение.

Runtime оборачивает выбранный `Model` turn-scoped декоратором, не меняя
`Workflow` contract. Ответ модели с tool calls открывает одну delivery
boundary: перед следующим обычным model call декоратор забирает одно сообщение
и добавляет его как canonical `MessageRole::User`. Очередь остаётся FIFO и
доставляется one-at-a-time. Вспомогательные model calls hooks/tools имеют
typed origin `auxiliary` и не потребляют root steering boundary. Если после settlement подходящего следующего model call не было,
первое сообщение становится новым follow-up turn; остаток повторяет тот же
алгоритм.

Доставка не обходит `ToolRegistry`, `ApprovalPolicy` или `ToolSafety`: она
меняет только следующий model request, а все tool calls после него проходят
обычный orchestration path. Workflow host видит динамический
`queued_user_messages`, но не может извлекать сообщения или управлять
очередью. Только точные `MessageId`, созданные runtime, разрешены как
дополнительные user messages в workflow output; произвольный generated user
suffix по-прежнему отклоняется history validator-ом.

Runtime пишет `SteeringQueued` и `SteeringDelivered` в обычные
`EventEnvelope` с session/thread/turn/seq. `SteeringDelivered.kind` различает
`steering` и `follow_up`; `images` содержит canonical image refs для live и
reconnect проекции. Доставленный ввод сохраняется как user history; если
provider или workflow падает уже после доставки, runtime всё равно дописывает
это user message в session store. При наличии валидного failure history update
оно сохраняется вместе с завершёнными assistant/tool messages; если следующий
model call упал без ответа, уточнение остаётся после выполненных шагов.
Не доставленный хвост при cancel/error очищается вместе с root
цепочкой.

Ожидающее сообщение можно изменить или удалить через app-server. Редактирование
сохраняет `MessageId` и FIFO-позицию, повторно проверяет лимиты текста и общих
байтов очереди. Изменение и извлечение для доставки используют один mutex:
если сообщение уже извлечено, команда завершается ошибкой и не создаёт его
повторно. События `SteeringEdited { message_id, text, queued_count }` и
`SteeringRemoved { message_id, queued_count }` отражают эти действия в event log.
Если запись такого события завершается ошибкой, отправка, изменение или
удаление, уже применённые к очереди, подтверждаются клиенту. Runtime пишет
предупреждение, а клиент получает состояние очереди из pending snapshot.
Модель и canonical history получают только окончательный доставленный текст;
удалённое сообщение не становится user history.

Terminal app event публикуется до снятия finalization gate session. Поэтому
новый `Send` не может стартовать в узком окне между settlement старого turn-а
и его `TurnOutput`/`Error` и затем быть ошибочно очищен старым событием. Интерфейс приложения
показывает server-owned очередь над композером по версионированным pending
snapshots (`/pending`); `Steering*` остаются фактами event log и не заменяют
снимок очереди. После reconnect согласованные transcript и execution
восстанавливаются из `SessionSnapshot`, без отдельного `/history` запроса.

## Workflow Loop

Обычный request проходит две вложенные ownership-зоны. Core владеет
reservation, durable lifecycle и history, а selected Workflow — конкретным
agent algorithm.

Core path:

1. app-server создаёт transport request id; `SessionSteering::reserve`
   отдельно создаёт domain `TurnId` до spawned task и `run_lock`;
2. direct `AgentRuntime::run` сначала берёт `run_lock`, затем резервирует Turn;
3. `run_one_turn` проверяет reservation и через private admission атомарно
   захватывает один `ExecutionAdmissionSnapshot` (`RuntimeSnapshot` + effective
   model/reasoning/mode) вместе с новым `ExecutionScope`, гарантирует
   `SessionStarted` и пишет journal `TurnOpened` из того же capture;
4. Core испускает `TurnStarted`, затем durable append-ит accepted user message;
5. Core bind-ит `ExecutionContext` из captured immutable state, оборачивает его
   в `AgentWorkflowContext`, подменяет model
   steering-wrapper-ом и вызывает selected `Workflow::run`;
6. после `WorkflowOutput` либо `WorkflowFailure` с history update Core
   валидирует replacement/suffix, записывает mutation и фиксирует
   соответствующий `TurnSettled`;
7. недоставленное queued сообщение может открыть follow-up с новым domain
   `TurnId` в той же `run_reserved_chain`.

Baseline `coding.single_loop` экспортируется `proteus-reference-module` из
crate `coding-workflow`. Внутри шага 5 он через process workflow callbacks:

1. испускает `TaskReceived`;
2. вызывает `ContextBuilder::build` и испускает `ContextBuilt`;
3. собирает `CanonicalModelRequest` из persistent conversation и ephemeral
   context текущего Turn;
4. вызывает `ModelService`, который shape-ит provider-neutral request,
   исполняет provider call и fail-closed проверяет terminal response;
5. испускает usage/model events и при наличии tool calls вызывает agent-адаптер
   `ToolOrchestrator`, который делегирует единый registry/policy/approval/
   safety execution path в `BoundTools`;
6. добавляет `ToolResult` и повторяет model call до финального ответа или
   лимита rounds;
7. при исчерпании лимита делает final model call без tools;
8. возвращает `WorkflowOutput` и испускает workflow event `TurnFinished`.

`TurnFinished` является событием controller behavior и отсутствует на части
failure paths. Durable terminal source of truth — Core-owned journal record
`TurnSettled(Success/Error/Canceled/Timeout)`.

Успешный `Model::stream` обязан закончиться полным canonical
`Response`: дельты нужны для live UI, но generic `ModelService` не собирает из
них отсутствующий или пустой финальный ответ. Provider-specific восстановление
остаётся в adapter-е. Например, OpenAI adapter дополняет пустой
`response.completed` из `response.output_item.done` или уже полученных
`response.output_text.delta`; stream без terminal `Response`/`Error` считается
ошибкой adapter-а.

Лимит tool rounds в `coding.single_loop`: `8`. При достижении лимита workflow больше не исполняет tools в текущем turn и просит модель сформировать финальный ответ с пустым списком tools.

`coding.plan_execute_review` - staged workflow для экспериментов и более
сложных задач. Quickstart-профиль по умолчанию использует
`coding.single_loop`, чтобы обычный чат и простые coding-запросы не проходили
через лишние plan/execute/review model calls.

`coding.codex_loop` - экспериментальный strict Codex-shaped workflow.
Он использует тот же event/runtime contract, но ведёт один Codex-shaped
model/tool loop: model request с tools, tool execution через workflow host,
следующий model request с обновлённой историей. Первый response без tool calls
завершает sampling; все его ordered assistant messages сохраняются, а
последнее непустое сообщение становится финальным ответом. Отдельного forced
final request без tools нет;
внутреннего лимита tool rounds нет, а пустой финальный ответ не подменяется
последним tool result.

`coding.codex_loop` не подменяет пустой финальный assistant-message последним
`ToolResult`; packaged профили сразу используют strict loop.

`coding.plan_execute_review` держит plan-фазу только внутри текущего turn:
plan response участвует в execute/review model context, но не пишется в
persistent history projection. В историю сохраняются пользовательское
сообщение, tool results, execute draft/final assistant messages и итоговый
review answer.

`coding.project_check` не является model/tool loop. Его Rust-controller сам
задаёт последовательность `git_status -> list_dir -> shell`, выбирая одну из
фиксированных команд: `cargo test`, `npm test`, `python -m pytest` или
`go test ./...`. При passing test он возвращает output с
`project_check.status = passed` и `model_calls = 0`. При command failure с
exit metadata выполняется один model request без tools; unsupported marker и
policy/tool failure завершаются без model call.

`project_check.status = failed|unsupported|blocked` является domain outcome
успешно завершившегося controller-а, поэтому durable runtime settlement
остаётся `TurnSettled(Success)`. Ошибка самого workflow/model callback даёт
обычный `TurnSettled(Error)`. Tool outputs сохраняются как отдельные journal
facts, но controller не обязан добавлять их в conversation history.

Если approval требуется, `ToolOrchestrator` отправляет запрос через
`ApprovalTransport`. CLI single-run и line REPL спрашивают пользователя в
терминале; app-server transport публикует approval request и ждёт ответ
UI-клиента. App-server может ограничивать ожидание через
`app_server.approval_timeout_ms`: ненулевой timeout или shutdown закрывает
pending approval как отказ. По умолчанию approval timeout отключён, чтобы
интерактивный UI ждал явного решения пользователя.

Approval cache находится в transport-слое текущей runtime session. Если UI
ответил `cache = "exact_call"`, следующий identical request с тем же `cwd`, tool
name и canonical JSON args будет approved без нового pending app-server request.
`cache = "exact_command"` использует тот же exact key, но даёт UI отдельный
command-level label для shell/process approvals. Если UI ответил
`cache = "workspace_write"`, следующие requests того же workspace-scoped write
tool в том же `cwd` будут approved независимо от args; core принимает этот
scope только для tools, которые явно opt-in через `ToolSpec.metadata.approval`.
Этот cache не пишется в session journal и не восстанавливается при resume.

Ближайшая продуктовая цель внешних UI-клиентов - быть местом контроля turn
state: interrupt/cancel, approval queue с подсказочным preview,
tools/model/doctor/events и export views. Эти команды должны оставаться
клиентским слоем поверх runtime/app-server boundary, а не переносить business
logic в visual layer.
Режимы прав `plan`, `normal` и `auto` исполняются Core `ModeAwarePolicy`.
`/mode` меняет default сессии для следующих запусков. Отдельный запуск можно
отправить через `/send`, `/send-async` или stdio `send` вместе с `options`:

```json
{"type":"send","id":"plan-1","text":"Спланируй изменение","options":{"intent":"planning.start","permission_mode":"plan"}}
```

Для HTTP `/send` и `/send-async` вместо `type` передаётся `session_dir`.
`options` без параметров означает обычное сообщение. `permission_mode` — override
только этого запуска; он не записывается в default сессии. Admission фиксирует
весь эффективный runtime snapshot до фонового старта: registry, model, reasoning
и права. Follow-up из очереди в рамках того же запуска наследует этот snapshot
и намерение, хотя получает собственные TurnId/ExecutionId. Обычное сообщение
может стать steering; непустые параметры запуска при занятой сессии явно
отклоняются, чтобы не потерять их при доставке как текста.

`intent` — непрозрачное для Core имя действия выбранного workflow. Core не
составляет инструкции планирования и не выбирает алгоритм по этому имени.
`coding.single_loop` и `coding.codex_loop` обрабатывают:

| Intent | Права запуска | Поведение coding-workflow |
|---|---|---|
| `planning.start` | `plan` | Интервью по исходному тексту, чтение контекста и поэтапный план |
| `planning.revise` | `plan` | Исходный текст используется как замечание к последнему плану |
| `planning.execute` | `normal` или `auto` | Выполнение согласованного плана; при неактуальном или недостаточном плане — объяснение проблемы |

Инструкции принадлежат coding-workflow и добавляются как developer instructions;
каноническое user message сохраняет исходный текст. Это явные действия приложения,
а не заявление о совпадении planning UX с upstream Codex. Вызов без intent
сохраняет обычный алгоритм выбранного loop. Неверное имя или несовместимые права
дают ошибку до context/model/tools. `coding.project_check`,
`coding.plan_execute_review` и Python example не поддерживают эти действия и
явно их отклоняют; другой workflow может реализовать собственные намерения.

Интерфейс приложения отправляет каждое действие одним запросом, без предварительного `/mode`.
`Уточнить`, `Выполнить` и `Выйти` показываются после подтверждённого успешного
planning-запуска. Live `AppRun.options` содержит намерение и эффективные права;
snapshot восстанавливает карточку после переподключения независимо от default
режима сессии. `Выйти` скрывает карточку в данном окне и возвращает обычный
режим без запуска turn. Journal `TurnOpened.intent` вместе с эффективным
config snapshot сохраняет входы хода для диагностики.
Если модель вызывает tool `request_user_input` или alias `AskUserQuestion`,
app-server публикует `AppServerEvent::UserInputRequested`, UI показывает
пошаговую карточку в transcript с question tabs для
вопросов/single-choice/`multiSelect`/custom answers и отвечает через
`StdioRequest::UserInput`. Sidebar не рендерит transcript preview и остаётся
metadata/control surface, но получает `SessionActivityUpdated` для running и
pending фоновых чатов. Transcript автоматически прокручивается вниз,
composer может поставить следующий prompt в очередь во время running turn,
layout sizes сохраняются в browser `localStorage`, Markdown дополнительно
обрабатывается MathJax для LaTeX delimiters, а running turn без pending input
отображается compact working indicator. Turn остаётся
открытым, а workflow получает typed `ToolResult` с ответами. После обычного
plan `TurnOutput` UI может открыть
chooser для execute/revise/dismiss.
История сообщений приложения держит sticky-bottom только пока пользователь не скроллит вверх:
upward wheel/scroll отключает прилипание, повторное автоприлипание происходит
только при реальном возврате к нижней границе. Положение читаемого текста
сохраняется через видимый якорь виртуального окна строк. История остаётся
в состоянии клиента, а DOM содержит область просмотра с запасом; переход
к отсутствующему в DOM сообщению сначала монтирует нужные строки. Во время
streaming неизменившиеся Markdown-блоки сохраняют DOM и очищенный HTML.
Streaming assistant text рендерится через тот же Markdown
pipeline, что и завершённое сообщение. После Markdown, MathJax fragments и
code-block decorations итоговый HTML очищается sanitizer-ом; разрешённый raw HTML
сохраняется, а URL schemes вне allowlist не остаются активными в `href`/`src`.
MathJax запускается только после
окончания streaming turn, чтобы не перестраивать формулы на каждый token/delta.
Ненулевой `app_server.approval_timeout_ms` закрывает pending user-input request
пустым `UserInputResponse`; значение `0` отключает этот timeout и ждёт ответ
пользователя до cancel или shutdown. Как и approvals, pending user inputs
атрибуцированы и per-request scoped: `UserInputRequest.origin` несёт
`RequestOrigin` (`ExecutionId` + optional thread/turn + метка роли субагента),
`UserInputRequest.seq` — порядок очереди. App-server назначает собственный
непрозрачный `request_id` каждой записи, независимо от локального tool call ID.
Клиент отвечает по ID из `UserInputRequested`, не вычисляет его из call ID и
не переиспользует его в следующем turn. Process bridge возвращает ответ по
исходному ID дочернего app-server-а; совпадающие локальные IDs разных peers
не объединяют их pending requests. Watcher app-server-а убирает запись, когда запросивший
умирает (cancel turn-а), не трогая pending user inputs других turn-ов;
blanket-resolve остаётся только на shutdown (см.
`docs/guides/security-and-policy.md`).
`header` каждого вопроса является коротким UI-chip/tab label; UI может
использовать эти labels в строке прогресса (`Language`, `Stack`, `Deploy`, ...),
но не решает сам, какие вопросы задавать. Это остаётся ответственностью
workflow/model через typed tool-call.
Основной интерфейс показывает компактные selectors для `PermissionMode`, model name,
reasoning on/off и `reasoning.effort` в строке composer actions, рядом с
отправкой запроса. `POST /model` меняет имя модели в текущем provider adapter
для следующих turns. `POST /reasoning` включает/выключает reasoning config,
а `POST /effort` меняет только `ReasoningConfig.effort` и сохраняет остальные
reasoning-поля из runtime config (`summary`, `budget_tokens`). UI получает
список `reasoning.effort_options` из `GET /config`; `auto` означает не
переопределять effort поверх config.

`StdioRequest::ReloadTools` и HTTP `POST /reload-tools` перечитывают `tools.*`
из config path, заново строят `AssemblyPlan`, process catalog,
component tools и MCP discovery, затем публикуют один новый `PreparedAssembly` внутри
`RuntimeSnapshot`. Остальные `modules.*`, provider и runtime settings остаются
как в текущем app-server snapshot. Component declarations и `module_config`
тоже сохраняются: `reload-tools` переключает tools уже объявленных exports,
а добавление component или изменение его запуска требует полной публикации
профиля через Config Builder или file refresh. Уже running turn держит старый snapshot; new turns берут
новый. Клиент получает `AppServerEvent::ModulesReloaded { old_epoch,
new_epoch, tool_names }`, а `GET /config` / `ConfigSummary` возвращает
`module_epoch`. Это reload control-plane: новый snapshot получает свои MCP
host-процессы, но это не общий `reload_modules`.

Сессия и её план исполнения могут использовать один неизменяемый экземпляр
базового профиля. Переопределения модели или режима получают собственный
эффективный профиль. Для сравнения версий наблюдатель хранит SHA-256
конфигурации и метаданных пакетов.

File refresh проверяет метаданные исходных файлов каждые 300 мс. Полный
разбор профиля и fingerprint пакетов выполняются после изменения входов
или по достижении 3 с с последней semantic scan; повторное чтение
стабилизирует редакторские сохранения. Это предварительный scheduling
tradeoff, а не гарантированный deadline.
Пути includes, каталоги overlays и файлы instructions собирает тот же loader;
отдельного парсера watcher не имеет. Учитываются также `plugin.json`,
`mcp.json`, отсутствующие входы для восстановления после ошибки и замена
файла через rename. Периодическая semantic scan обнаруживает и изменения,
сохранившие metadata; watcher использует тот же loader.

В Linux/glibc executable `proteus` до создания Tokio workers задаёт максимум
две malloc-арены: это уменьшает удержание свободной памяти при множестве
процессов и потоков. Явные `MALLOC_ARENA_MAX` и
`GLIBC_TUNABLES=glibc.malloc.arena_max=...` сохраняют приоритет.

`POST /config/builder` публикует новый assembly, смену provider model и
permission mode одной записью runtime state. Уже admitted Turn продолжает
использовать прежний полный capture; следующий Turn видит новую комбинацию
целиком.

Минимальный request contract:

```json
{
  "type": "event",
  "event": {
    "type": "user_input_requested",
    "request": {
      "request_id": "f4e9ccda-57c6-4a7f-b104-ed0135286ecb",
      "title": "Telegram bot",
      "questions": [
        {
          "id": "approach",
          "header": "Approach",
          "question": "Какой подход использовать?",
          "is_other": true,
          "multi_select": false,
          "options": [
            {
              "label": "minimal",
              "description": "минимальная реализация без лишней инфраструктуры",
              "preview": "опциональный markdown-preview для клиентов, которые умеют его показывать"
            }
          ]
        }
      ]
    }
  }
}
```

UI не знает domain-specific options; модель формирует вопросы через
`request_user_input`/`AskUserQuestion`, а клиент рендерит только generic
single-choice, multi-choice и custom форму. Это повторяет границу Claude/Codex:
вопрос-ответ является tool/event round-trip, а approval финального плана
остаётся отдельным UI-действием.

`permissions.mode = "plan"` не запрашивает approval и не даёт исполнять write/shell/network tools. `permissions.mode = "auto"` пропускает `ReadOnly` и `WritesFiles` без approval, но запрещает shell/network/dangerous tools.

`ToolSpec.timeout_ms` исполняется в `ToolOrchestrator`. При timeout он пишет failed `ToolResult` с `metadata.timed_out = true`; длинные outputs/errors обрезаются до общего лимита orchestrator-а (`200_000` bytes по умолчанию) с visible truncation marker и metadata о фактическом размере. Стандартные file/search/git tools задают `timeout_ms = 60000`, а shell tool задаёт `timeout_ms = 600000`, потому что тесты, сборки и генерация артефактов часто занимают больше старых 5-30 секунд.

`runtime.workflow_timeout_ms` ограничивает весь workflow turn и освобождает
runtime lock при зависшем workflow. При timeout runtime также сигналит
turn-level cancellation token. `ExecutionScope` внутри `ExecutionContext`
передаёт этот token в tools, а process workflow host проверяет его перед/во
время callbacks
(`build_context`, `complete_model`, `execute_tool`, `emit_event`). Process
session отправляет cancel и после bounded grace reset-ит/останавливает child;
следующая invocation может запустить новый процесс модуля, но текущий turn не retry-ится.

`runtime.model_timeout_ms` исполняется в `BoundModel`: единый deadline охватывает
запуск запроса и чтение model stream, включая provider retry/backoff. При его
истечении journal получает terminal model error того же exchange, root turn
завершается как `Error`, а выполненные tools сохраняются. Внешний Cancel
и workflow timeout остаются отдельными путями settlement `Canceled`/`Timeout`.

`runtime.model_timeout_ms = 0` отключает timeout одного model request,
`runtime.workflow_timeout_ms = 0` отключает timeout всего workflow turn.
Дефолты: 3 часа на model request и 4 часа на workflow turn. UI-клиент может
показывать секундомер ожидания, пока turn находится в `thinking` /
`calling model`.


### Терминал команды агента

`AppTranscriptTool.terminal` — optional `{id,title,tty}`; событие
`ToolTerminalBound {call_id,terminal}` делает ссылку доступной до окончания
`invoke`. Финальная `ToolResult.metadata.tool_terminal` сохраняет ссылку для
истории; после перезапуска worker ссылка остаётся видимой, но live control уже
недоступен. UUID другого активного session не принимается.

В разрешённых вложенных `tool → tool` и `hook → tool` вызовах та же execution
binding передаёт публикацию терминала и события строки инструмента. Ссылка
привязана к `call_id` самого вложенного вызова, а не внешнего инструмента;
строка появляется до terminal binding и завершается собственным результатом.
Сохраняются исходная attribution, policy/approval, lineage и дочерняя отмена.
Lifecycle hooks и фазы `before_tool`/`after_tool` по-прежнему не могут запускать
вложенные tools. Host без terminal capability возвращает обычный tool output
без терминала.

После завершения хода UI восстанавливает вложенные строки из journal lifecycle
инструмента, даже если workflow вернул только собственные canonical parts.
Это не добавляет вложенные вызовы или вспомогательный model text в историю,
передаваемую модели. Незавершённый вызов показывается как `interrupted` без
придуманного результата. Ссылка терминала восстанавливается только из записанной
metadata результата, а не из раннего события публикации.

- `GET /terminals/read?session_dir=<absolute>&id=<uuid>&cursor=<u64>&max_bytes=<1..65536>&wait_ms=<0..1000>`
  возвращает `{type:"read",snapshot:{start_cursor,next_cursor,end_cursor,
  data_base64,gap,finished,exit_code,tty,columns,rows}}`. `cursor` optional.
  При `gap=true` старые байты уже вытеснены из кольцевого буфера; клиент начинает
  отображение с `start_cursor`. Даже при `finished=true` нужно дочитать до
  `end_cursor`.
- `POST /terminals/input` с `{session_dir,id,data_base64}` — максимум 64 КиБ
  декодированных байтов; без автоматических повторов, поскольку результат
  доставки после разрыва соединения может быть неизвестен.
- `POST /terminals/resize` с `{session_dir,id,columns,rows}` — 2..1000 columns,
  1..500 rows.
- `POST /terminals/stop` с `{session_dir,id}` — явная остановка процесса.

Успешные управляющие операции возвращают `{type:"accepted"}`; `{type:"unavailable"}`
означает, что исходная запись модуля уже удалена или истекла. Требуется обычный
app-server session token. Операции обращаются только к live registry и не
выполняют модельный tool call. Закрытие вкладки оставляет команду работающей.
Для программ, которым нужен controlling terminal (например `sudo` с вводом
пароля), исходный `exec_command` должен быть запущен с `tty:true`. Режим
`tty:false` по умолчанию и существующие права запуска не меняются.


### Текущий режим поведения и сохранение профиля

Session setting `behavior_mode` хранит только ID режима и явный permission
выбор в `behavior-selection.json` текущей сессии. Определение берётся из
текущего агентского конфига; файл профиля и shared last-choice не меняются.
При удалении выбранного ID сохранение сначала атомарно записывает session
tombstone, затем сохраняет профиль и публикует runtime. Ошибка записи metadata
предотвращает source commit; обычная ошибка source commit восстанавливает
точные прежние bytes metadata. Ошибка самого rollback возвращается вместе с
исходной ошибкой. Эти операции удерживают session writer lease и общий lock
перехода настроек. Это не crash-атомарная транзакция двух файлов: обрыв между
ними может консервативно сбросить режим раньше сохранения профиля. Он не
воскрешает удалённый режим после undo, повторного создания ID или reconnect.
Description-only inventory для редактора остаётся доступным независимо от
текущего callable-tool allowlist; выполнение использует только ограниченный
registry, включая direct и nested вызовы.
