# Security И Policy

Текущий security path зарегистрированных tools держится на четырёх уровнях:

1. tools объявляют `ToolSafety`;
2. `PermissionMode` оборачивает configured `ApprovalPolicy` в mode-aware policy;
3. execution-bound `BoundTools` спрашивает `ApprovalPolicy` отдельно для visibility и execution;
4. сами tools проверяют workspace/path ограничения.

`ToolRegistry` проверяет `input_schema` при регистрации. Перед execution и
после каждого hook-переписывания аргументы проверяются общим JSON Schema
validator: включая optional/nested properties, items, enum, ограничения,
composition и локальные `$ref`. Неверные аргументы получают
`ValidationFailed` до approval и side effect. Некорректная schema или ссылка
на внешний schema resource — ошибка; HTTP/file retrieval отключён.
Dialect выбирается по `$schema`; стандартные annotation keywords не задают
дополнительных ограничений. Ошибка аргументов показывает JSON Pointer и
условие schema, без вывода самого ошибочного значения.

Зарегистрированный tool владеет одним кешем скомпилированной schema. Клоны
registry и повторный отбор той же tool identity используют этот кеш, но
`Tool::spec()` по-прежнему читается заново: изменившаяся `input_schema`
сравнивается целиком с сохранением порядка обхода объектов (включая вложенные)
и представления чисел, затем компилируется offline при изменении. Это сохраняет
текущий порядок diagnostics при `serde_json/preserve_order`. Неуспешная
компиляция не использует предыдущую schema. Кеш хранит только текущий вариант,
а не историю schemas; отдельная регистрация получает отдельный кеш.
Аргументы (включая authoritative `raw_arguments`), hooks, policy и approval
проверяются для каждого вызова, их результаты не кешируются. Самостоятельные
validation helpers без registry сохраняют прежнюю проверку без кеша.

`workflow_function` явно обозначает локальный handler выбранного workflow.
Model boundary проверяет его schema и visibility policy и запрещает shadowing
host tool names; `ToolRegistry` отвергает регистрацию такой surface как host
tool. Объявление не даёт права на IO: каждый делегированный host вызов проходит
обычную registry/schema/policy/approval проверку. Core не делает исключений по
именам discovery handlers или `module_id`.

Facade-tool `task` проходит тот же путь
`execute_agent_tool -> BoundTools -> ToolRegistry -> mode-aware
ApprovalPolicy -> Tool::invoke`;
worktree для пишущей роли создаётся только после разрешения. Остальные current
gaps перечислены в разделе «Известные Ограничения Текущей Реализации».

Worktree-вызов `task` передаёт подготовку и решение о сохранении checkout
одному владельцу. Исчезновение foreground waiter отменяет только token этого
tool-вызова. Если после подготовки отмена уже наблюдается перед dispatch,
незапущенный resume возвращает idle record, а новый checkout проходит cleanup.
После dispatch наблюдаемая при финализации отмена, неуспешный child result или
ошибка сохраняют checkout даже без изменений: terminal child turn не
доказывает завершение effects его process-tool workers. Resume атомарно
забирает существующий record; второй параллельный resume отклоняется до
dispatch. После terminal result record возвращается лишь при явном
`resumable=true`; непрозрачная ошибка не даёт такого доказательства.

Обычный успешный вызов допускает Git-проверку cleanup, но helper повторно
наблюдает token после readonly inspections непосредственно перед каждой
mutation: `worktree remove`, `worktree prune` и `branch -d`. Наблюдаемая отмена
пропускает ещё не начатые mutations; она не останавливает и не откатывает уже
запущенную Git-команду. Между проверкой и запуском остаётся гонка; это не
атомарное исключение отмены и не гарантия отсутствия всех writers. Если checkout
уже удалён или отсутствовал, а ветка сохранена, результат явно сообщает об
этом. Отсутствующий checkout не возвращается в resume map, и facade не выдаёт
его `task_id` для продолжения. Незапущенная свежая подготовка намеренно проходит
cleanup независимо от отменённого token. Сохранённые
checkout/branches требуют места на диске и ручной проверки/удаления, даже если
они чистые. Это process-resident владение, не durable восстановление после
crash и не продление deadline foreground tool.

Этот документ описывает текущую реализацию и её границы. Более гибкая общая
модель прав остаётся отдельной работой; opt-in launch policy components
не заменяет остальные уровни защиты.

Для reporting, поддерживаемой линии и короткой trust-boundary сводки
используйте корневой [SECURITY.md](../../SECURITY.md). По умолчанию process component
считается доверенным executable: strict protocol ограничивает его callbacks в
host, но не прямые OS-действия процесса. Opt-in Linux launch policy описана в
[«Ограниченный Запуск Components Под Linux»](#ограниченный-запуск-components-под-linux).

У Proteus нет универсального OS sandbox для всех tools. Текущая защита держится на
workspace boundary, safety classes, permission mode и approval policy; для
process tool module `shell-tool` дополнительно использует
bwrap-песочницу (см. «Exec Sandbox В shell-tool» ниже). Общий network gate,
protected paths и secrets policy являются следующими слоями, а не заменой
текущего `BoundTools` safety path.

## Доверенные Process Components

Каждый `[components.<id>]`, у которого snapshot строит используемый export,
запускает настроенный локальный executable. Его exports реализуют module slots, но component сам
не является model-callable tool: `ToolSafety`, approval policy и shell sandbox
не оборачивают child process. Без явного `sandbox.mode = "restricted"` worker
работает с правами самого Proteus; в таком режиме нельзя подключать недоверенную
команду. Ограниченный запуск требует отдельно настроенных OS-grants и не меняет
callback authority. Выбор делается
реальным `module_id`, а не служебным id `process`.

Несколько exports одного component делят те же ambient OS-права и process
state. Protocol-visible authority при этом не объединяется: host разрешает
callback только по активному export. Это защищает control plane от случайного
или ошибочного вызова, но не изолирует private code внутри доверенного binary.

При этом tool callback из process Workflow не получает исключения: методы
`host.tools.execute`/`host.tools.execute_batch` возвращаются в core и проходят
обычный `BoundTools -> ToolRegistry ->
mode-aware ApprovalPolicy -> Tool::invoke`. Worker не задаёт
`ExecutionAttribution` и не может выдать себе
execution grants; attribution и cancellation берутся из текущего host
invocation context. Для agent execution attribution содержит chat projection,
для detached execution — только `ExecutionId`.

Host очищает parent environment и передаёт только минимальные runtime variables,
явный `env_allowlist` и literal `env`. Строгий handshake защищает от ошибочно
подключённого executable и exact export set, но не является sandbox или
границей доверия.

## Rust LSP Process Boundary

`lsp_diagnostics` является model-callable tool, поэтому, в отличие от process
module, всегда проходит `BoundTools -> ToolRegistry -> ApprovalPolicy`.
Он помечен `RunsCommands`: `rust-analyzer` и запускаемые им Cargo/toolchain
компоненты не являются чистым чтением и после approval работают с правами
Proteus, без bwrap-песочницы `shell-tool`. Process environment очищается;
передаются `PATH` и ограниченный набор `HOME`/Cargo/Rustup переменных, нужный для
поиска toolchain. Путь документа отдельно ограничен существующим `.rs` внутри
workspace, включая canonical symlink check. Подменять отсутствующий
`rust-analyzer` неявным `cargo check` запрещено.

## App-Server HTTP Boundary

`proteus server http` предоставляет локальный API приложения и проверочных
стендов. Держите bind только на `127.0.0.1` и не экспонируйте порт в сеть:
HTTP endpoints умеют отправлять prompts, approvals, typed input, cancel,
reload-tools, history/resume, inspect topology diagnostics и shutdown.

У прямого запуска `proteus server http` token auth по умолчанию выключен только
для loopback bind; включить его можно через `--token <token>`. Любой
non-loopback bind требует непустой token и отклоняется до запуска runtime и
`bind`, если auth не включён. Приложение запускает сервер на свободном
loopback-порту с отдельным случайным токеном; команды CLI из `install.sh`
передают аргументы бинарнику напрямую.

Для [полноэкранного чата](terminal.md) команда `proteus tui` запускает
`server http --managed-stdio` и клиент `proteus-tui`. Сервер получает
одноразовый токен через stdin и слушает `127.0.0.1` на порту, назначенном ОС.
Закрытие канала stdin останавливает сервер. Адаптер в `proteus` обращается
к нему с этим токеном. Клиент подключается к адаптеру на другом порту
`127.0.0.1` и использует отдельный пароль HTTP Basic для запросов и SSE.
Пароль передаётся через окружение процесса клиента. Указывайте в
`PROTEUS_TUI_CLIENT` только доверенный исполняемый файл.

Когда token-mode включён, session token требуется для любого HTTP endpoint,
кроме preflight `OPTIONS` и `GET /health`; правило применяется централизованно
и не зависит от ручного списка routes. Для SSE допустим query token, потому что
browser `EventSource` не выставляет произвольные headers; для обычных `fetch`
requests используется `Authorization: Bearer <token>`. Raw token не печатать в обычные logs и не
класть в `localStorage`. Приложение держит token в памяти: обычно оно само
запускает сервер со случайным token, а при подключении через `--origin`
принимает только локальный HTTP(S) origin (`localhost` или loopback IP) без
path/query, userinfo и fragment. Внешние расширения клиента получают адрес и
token сервера в сообщении `hello`.

Direct CLI и HTTP server boundary fail-closed связывают non-loopback bind с
обязательным token: например, `--host 0.0.0.0` или `--host ::` без `--token`
завершаются ошибкой. CORS/`Origin` не заменяют auth; наличие token также не
превращает app-server в production-ready public service.

Допустимые CORS origins задаются явно через `--allow-origin`. По умолчанию
список пуст; приложение передаёт origin своей оболочки и dev-сервера 1430.
Запросы без `Origin` от CLI/curl принимаются при выполнении правил auth.
Wildcard CORS применяется только к публичному `/health`.

## ToolSafety

Поддерживаемые классы:

- `ReadOnly`;
- `WritesFiles`;
- `RunsCommands`;
- `Network`;
- `Dangerous`.

`ToolSpec` обязан описывать safety class. Policy не должна гадать по имени tool, если можно использовать `ToolSafety`.

## PermissionMode

`permissions.mode` задаёт режим доступа:

- `plan` показывает и исполняет только `ReadOnly` tools;
- `normal` использует правила выбранной `ApprovalPolicy` и `ApprovalTransport`;
- `full_access` автоматически разрешает вызовы любых `ToolSafety`, если policy не вернула `Deny`;
- `auto` — прежний отдельный режим для сохранённых конфигураций и клиентов: разрешает `ReadOnly` и `WritesFiles` без approval, но запрещает `RunsCommands`, `Network` и `Dangerous`.

Поставляемый `configs/config.toml` в `normal` запрашивает подтверждение
для Bash и веб-запросов. В режиме песочницы `exec_command` может также записать
черновик памяти в `work/` текущей сессии. Индекс и архив проекта подключаются
для чтения. Права на команды по-прежнему задаёт политика профиля. Codex, Pi и OpenCode reference profiles
сохраняют свои правила. UI предлагает `plan`, `normal`, `full_access`;
`auto` отображается только как текущее legacy значение и никогда не повышается
до полного доступа. Режим не выдаёт sandbox grants и не изменяет OS launch
ограничения components, stdio MCP или shell.

Codex-профиль по умолчанию использует `normal`. Его prompt предлагает выполнять
применимые проверки в рамках задачи; отдельное разговорное подтверждение
проверок, разрешённых policy, не требуется. Реальный `Ask` по-прежнему проходит
через approval transport. В `auto` обычные tests/lint через `shell` или
`exec_command` недоступны: prompt требует указать невыполненные проверки,
а не обещать их запуск. Задача на тестирование сама по себе не меняет права.

Runtime применяет режим через `ModeAwarePolicy` на границе сборки execution
binding. Для Turn policy входит в `ExecutionContext`, а
`AgentRuntime::execute_tool` bind-ит тот же frozen mode напрямую в detached
`BoundTools`. `BoundTools` не знает про конкретные режимы и делегирует
visibility/execution одному `ApprovalPolicy`; agent adapter эту decision не
обходит. Композиция
deny-monotonic: явный `Deny` выбранной policy (или structural deny при её
отсутствии), а также deny-правило `codex_policy`/`opencode_policy` остаётся
`Deny` в любом режиме, включая `full_access`. `plan`, `auto` и `full_access`
могут снять только `Ask` для разрешённого режимом safety class; их
собственные запреты по `ToolSafety` по-прежнему являются верхней границей.

CLI может переопределить config через `--plan`, `--auto` или
`--permission-mode plan|normal|full_access|auto`. Внешние UI-клиенты могут переключать
режим для следующих turns через `StdioRequest::SetPermissionMode`.
Переключение не меняет config-файл и не перезапускает app-server. В client-side
plan flow UI может просить модель вернуть staged read-only plan, а после ответа
предлагать execute/revise/dismiss; enforcement read/write/shell/network
ограничений остаётся в core policy. Если workflow возвращает
`metadata.ui.plan_intake`, UI показывает generic form для уточняющих выборов;
эти ответы являются обычным следующим user turn и не дают обхода
`ModeAwarePolicy`.

## Параллельное Исполнение Tools

`ToolSpec.supports_parallel_tool_calls` — отдельное разрешение scheduling.
При `true` соседние вызовы могут перекрываться; при `false` вызов ждёт
предыдущие и удерживает следующие до завершения. `ToolSafety` продолжает
определять policy/approval: командный tool может поддерживать параллельность,
а `ReadOnly` — требовать последовательного запуска.

Общий host batch и streamed calls `coding.codex_loop` используют этот признак.
Вложенные `host.tools.execute` одного tool invocation разделяют собственный
gate: разрешённые parallel calls могут перекрываться, последовательный call
ожидает предыдущие и удерживает следующие, включая ожидание policy/approval.
Ожидание gate прерывается отменой родителя. Каждый дочерний tool получает
отдельный gate для своих детей, поэтому последовательный родитель может
ожидать вложенный вызов без блокировки на собственном разрешении.
`BeforeToolSelection` сохраняет зарегистрированное значение, включая запрет; менять
его при отборе нельзя. Provider-hosted tools исполняются провайдером и не
участвуют в локальном gate. Root-owned `task` сохраняет отдельную семантику
группы: совместный запуск детей требует подходящих `AgentProfile` с
`parallel_safe` и `isolation = none`; общий признак не заменяет эту проверку.

Reference `exec_command` / `write_stdin`, file read/search/list, git reads и
`skill` явно разрешают параллельность. `shell`, file write/edit,
`update_plan`, `request_permissions` и `lsp_diagnostics` — последовательные.
Process tools `search`, `recall_memory` и workflow-owned search/describe также разрешают её;
остальные facades используют исходное `false`.

## Основные Tools

| Tool | Safety | Поведение |
|---|---|---|
| `apply_patch` | `WritesFiles` | process tool применяет workspace-scoped patch выбранным алгоритмом |
| `remember_fact` | `WritesFiles` | process tool сохраняет preference/fact в module-owned SQLite/JSONL |
| `recall_memory` | `ReadOnly` | process tool возвращает memory items, включая structured `metadata.items` |
| `search` | `ReadOnly` | process tool выполняет поиск и возвращает structured `metadata.chunks` |
| `request_user_input` / `AskUserQuestion` | `ReadOnly` | запрашивает typed ответ через `UserInputTransport`; второй id — provider-compatible alias |
| `task` | `WritesFiles` | foreground subagent facade; может запустить writing/worktree роль и потому проходит write approval boundary |
| `spawn_agent` | `WritesFiles` | экспериментальный async subagent spawn; роли `parallel_safe` и опциональный `shared_editor` без worktree; сохраняет консервативный safety floor |
| `send_message` / `followup_task` | `WritesFiles` | сообщение способно направить активный child tool loop, а follow-up — запустить resumable turn; оба сохраняют тот же консервативный approval boundary |
| `list_agents` / `wait_agent` / `interrupt_agent` | `ReadOnly` | session-owned collaboration control без прямой записи workspace; `interrupt_agent` меняет только lifecycle принадлежащего session ребёнка |

File I/O (`read_file`, `write_file`, `list_dir`, `grep`, `find_files`,
`read_many_files`), git helpers (`git_status`, `git_diff`) и `shell` вынесены
из ядра в process modules `file-tools`, `git-tools` и `shell-tool`
соответственно. Добавьте `tool/reference.tools` component export и нужные имена
в `tools.enabled`. Safety
каждого process tool декларируется в его `ToolSpec` и проверяется тем же
механизмом, что и core facade tools.

`read_many_files.max_bytes_total` ограничивает весь текстовый output, включая
заголовки файлов и разделители; `total_returned_bytes` равен его размеру в UTF-8.
При отсутствии enabled `remember_fact` `/remember` возвращает ошибку:
memory action не получает отдельного обходного пути.

`grep` и `find_files` различают пустой результат ripgrep (exit code 1) и
ошибку поиска (например, неверный regex/glob, exit code 2). Ошибка передаётся
в tool result с диагностикой; `(no matches)` означает успешный поиск без
совпадений. Достижение заданного лимита результатов штатно обрывает поиск.

REPL и app-server `/remember` вызывают `remember_fact` через top-level tool
execution admission. Tool должен быть включён; policy/approval, permission mode,
safety, cancellation, attribution и journal применяются без исключений.
Например, plan mode запрещает эту запись, как другие `WritesFiles` tools.
Автоматическое чтение памяти и поиска использует отдельные context provider
exports, без callbacks или tool execution authority. Их данные возвращаются
как `ContextChunk`, не извлекаются из human-readable output tools.

Process tool names валидируются при регистрации: пустое имя и duplicate между
modules отклоняются. Если явно включённый process tool совпал с
core facade или MCP tool, сборка registry завершается ошибкой конфигурации;
приоритет или silent skip не применяются.

Subagent facade выбирается полем `agent_control.surface`. В режиме
`task` регистрируется только `task`; в `collaboration` — базовые
`spawn_agent`, `list_agents`, `wait_agent`, `interrupt_agent`, `send_message`
и `followup_task`; `none` не
регистрирует ни одну поверхность. Это реальные registry tools, а не workflow
side-channel, поэтому mode-aware visibility, approval, timeout и result bounds
остаются обязательными.

Collaboration control скоупится по `SessionId`: path `/root/<task_name>` нельзя
адресовать из другой session. По умолчанию запуск допускает только явно `parallel_safe`
роль без worktree isolation. Исключение — явно выбранный `agent_control.shared_editor`:
одна непараллельная роль с одним процессом в общем workspace и собственной
политикой подтверждений. Дочерний toolset лишён всех subagent facade
tools, поэтому nesting в первом slice невозможен. Records и terminal payloads
bounded, active records не вытесняются; состояние process-resident и теряется
при restart. `send_message` и `followup_task` доступны у локального stdio
process control plane, но не переносят grants: envelope меняет только
history адресата, а его tools продолжают проходить собственные registry,
policy и safety. Fork, прямой peer mesh и worktree spawn в этом режиме
не реализованы.

Обнаруженные через `tools.mcp_servers` tools считаются command execution boundary. Даже
если config укажет `ReadOnly` или `WritesFiles`, runtime поднимает effective
safety до `RunsCommands`, поэтому такие tools не видны и не исполняются в
`plan` и запрещены в `auto`.

Process-based built-in tools читают stdout/stderr через bounded reader: модуль
сохраняет только первые bytes лимита и дочитывает остаток без накопления в
памяти. После этого `BoundTools` всё равно применяет общий output
truncation перед событием `ToolFinished` и передачей результата модели. Лимит
на каждое поле — `200_000` bytes; при обрезке `output`/`error` сохраняются
начало и конец с явным marker вместо середины. Metadata получает `output_truncated` /
`error_truncated`, original byte count и `max_output_bytes`.

Для `mcp` один host tool всегда мапится на один фиксированный remote MCP tool
из результата `tools/list`. Model args не могут переопределить
remote tool name; это сохраняет связь между `ToolSpec`, policy decision и
фактическим downstream вызовом.
Объявленный сервером `outputSchema` сохраняется в
`ToolSurface::Function.output_schema` вместе с input schema. Отсутствие или
`null` остаётся отсутствием схемы; host не выводит её из образца данных.
Это описание результата инструмента, а не `response_format` ответа модели
и не проверка полноты пользовательской задачи. MCP adapter не валидирует
`structuredContent` по этой схеме: `ok: true` отражает отсутствие `isError`,
а соответствие полей и предметные постусловия проверяет вызывающий код.

MCP handshake и multiplexed request routing выполняет `rmcp`; запуск процесса,
framing и receive limits остаются в protocol-neutral `ProcessTransport`.
При отмене, timeout или drop invocation future текущая generation configured
MCP server завершается целиком, включая остальные незавершённые запросы к ней.
При явном `tools.mcp_servers[].sandbox.mode = "restricted"` сервер запускается
через общий process host с filesystem/network grants, а teardown generation
завершает её OS descendants. Несколько remote tools одного MCP server делят
этот OS-доступ; ограничение одного component export на них не распространяется.
Без `sandbox` сервер остаётся trusted. Пример и поля — в
[configuration.md](configuration.md#mcp). Sandbox не понижает effective safety
MCP tools и не заменяет approval path.
Перед завершением client ограниченно по времени пытается отправить
`notifications/cancelled`; доставка не гарантируется. Новый процесс с новым
handshake создаётся только при следующем явном вызове, без автоматического
повтора failed invocation. `isError` от tool и обычная JSON-RPC error при
здоровом соединении не считаются transport failure и сами по себе не
перезапускают процесс.

Persistent stdio transport дополнительно ограничивает receive backlog reader
queue по числу кадров и суммарному compact-JSON размеру (по умолчанию
256 кадров / 32 MiB), а framing отдельно ограничивает размер одного wire
frame. Sequential `ProcessHost` facade включает ещё не drained JSON-RPC
notifications в тот же budget; MCP dispatch notifications выполняет `rmcp`,
без этой дополнительной очереди facade. При исчерпании transport budget reader
останавливается с явной ошибкой; он не продолжает накапливать невостребованные
кадры.

Process modules и обнаруженные MCP servers
используют одну fail-closed environment policy из `ProcessSpec`. На Unix по
умолчанию наследуется только `PATH`; Windows дополнительно сохраняет
необходимые system/process/temp variables. Все эти config-пути принимают
`env_allowlist = ["TOKEN_NAME"]` для scoped копирования значения из parent и
`env = { NAME = "value" }` для literal child-only значений. Literal перекрывает
allowlisted parent value. `HOME`, cloud/API tokens, proxy variables и agent
sockets автоматически не передаются. Для credentials предпочтителен allowlist,
чтобы secret value не попадал в config-файл.

### Чтение страницы по ссылке

`web_fetch` выполняется на компьютере пользователя через отдельный процесс
`proteus-web-fetch-module`. В основном профиле и в `opencode-go` инструмент
отнесён к сетевым операциям. В обычном режиме `codex_policy` запрашивает
подтверждение в основном чате. В поставляемом `config.toml` обе дочерние
роли (`explore` и `editor`) могут читать публичные страницы без подтверждения:
в их `codex_policy` только `web_fetch` перенесён из `ask_before` в `allow`.
Это разрешение не распространяется на команды и другие сетевые инструменты.
Обе роли наследуют режим хода: `plan` и `auto` блокируют сетевые вызовы,
явный `deny` сохраняет силу. Для чтения документации достаточно поля `url`.

```json
{"url":"https://doc.rust-lang.org/book/","format":"markdown","limit":4000}
```

По умолчанию возвращается Markdown. Доступны также `text` и `html`.
Продолжайте чтение длинной страницы, передав значение `next_offset` в поле
`offset` следующего запроса. Содержимое сайта приходит извне и может содержать
недостоверные сведения и инструкции. Для вызова не передавайте секреты в URL.

Для подключения к собственному профилю добавьте `"web_fetch"` в существующие
списки `tools.enabled` и `module_config.policy.codex_policy.ask_before`.
Подключите компонент и укажите владельца инструмента в существующей секции
`tools.owners`.

```toml
[components.web-fetch]
command = "proteus-web-fetch-module"
release_when_idle = true

[components.web-fetch.exports.tool.web_fetch]

[tools.owners]
web_fetch = { component_id = "web-fetch", module_id = "web_fetch" }
```

Провайдерский `web_search` выполняет поиск по запросу на стороне провайдера.
Его возможности и разрешения задаются отдельно.

### Provider-hosted tools

`web_search` и `file_search` OpenAI Responses регистрируются как виртуальные
registry tools с source `provider_hosted:openai.responses`, surface
`ProviderHosted` и обязательным `ToolSafety::Network`. Они проходят те же
duplicate-name и visibility checks, но выполняются OpenAI внутри model request,
а не локальным `Tool::invoke`.

Из-за этой временной границы per-call approval после выбора модели невозможен:

- `PolicyDecision::Allow` добавляет hosted tool в model request;
- `Ask` и `Deny` скрывают его, даже если UI умеет показывать approvals;
- `plan`/`auto` скрывают его по network safety;
- случайный local/deferred вызов возвращает ошибку без side effect;
- provider response с function/custom call под именем hosted tool отклоняется
  protocol validator-ом: допустим только canonical `HostedToolActivity`.

Таким образом, policy pre-authorizes саму возможность provider-side доступа к
сети или vector store. Локальная shell sandbox и approval после получения
`web_search_call` эту операцию защитить уже не могут. Hosted tools не нужно
указывать в `tools.enabled`; operator включает их в provider config и отдельно
разрешает canonical имена в выбранной policy.

## Workspace Boundary

`apply_patch` — обычный process tool, включая алгоритм применения patch.
Reference exports `tool/direct_patch` и `tool/codex_patch`
получают рабочий каталог вызова. Необязательный `workdir` у `apply_patch`
задаёт существующий каталог внутри workspace; относительный путь разрешается
от workspace, отсутствие параметра выбирает workspace. Обе tool implementations
отклоняют каталог вне этой границы. Модули
канонизируют `cwd` и проверяют target path. `codex_patch` принимает относительный
путь либо абсолютный путь внутри выбранного `workdir`; `direct_patch` сохраняет
только относительные target paths. Обе реализации отклоняют parent traversal и
symlink-escape; конечный symlink запрещён для Add/Update/Delete и обеих сторон
Move, даже если он указывает обратно внутрь workspace. `BoundTools` не
делает workspace-санитизации за process tool — это обязанность выбранной
реализации.

`direct-patch` принимает только bare `@@` внутреннего формата; positional
unified headers вида `@@ -line,count +line,count @@` отклоняются до изменения
файлов. Все операции сначала проигрываются в памяти, включая последовательные
операции над одним путём. После полного preflight новые версии записываются во
временный каталог внутри workspace и устанавливаются через rename. Ошибка
commit запускает rollback исходных файлов; если сам rollback неполон, module
возвращает явное сообщение `workspace may be partially modified` с ошибками
восстановления и сохраняет recovery-файлы.

Reference `codex-patch` выбран в Codex-family profiles. Он принимает `@@ context`,
ищет chunks с pinned порядком exact/whitespace/Unicode matching и трактует
`*** End of File` как привязку chunk к концу файла. Перед записью проверяются
все операции; повторный source path запрещён, Add и Move могут перезаписать
существующий destination. Применение повторно читает файлы в порядке hunks;
ошибка записи сохраняет уже сделанные изменения без rollback. Summary группирует
пути как `A`/`M`/`D`. Подробная граница default file-update mode и provenance:
[codex-patch/UPSTREAM.md](https://github.com/Proteus-harness/Proteus-modules/blob/main/tool/codex-patch/UPSTREAM.md).

В Go-профиле `codex` model-facing форма `apply_patch` — function tool с `patch`.
Подписочный `codex-subscription` выбирает native freeform. Базовые инструкции
отображают форму выбранного ToolSpec; закреплённые upstream templates сохраняются.
Явно настроенный freeform custom tool всё равно проходит
через тот же `BoundTools`, `ApprovalPolicy` и process tool adapter.

`coding.codex_loop` распознаёт поддержанные формы shell-команды `apply_patch`
и явно передаёт её через целевой tool. Исходный `shell`/`exec_command` должен
присутствовать в model request; преобразование не делает скрытый исходный tool доступным.
Целевой `apply_patch` проходит собственные registry/policy/approval/safety
проверки. Его запрет, отсутствие или ошибка не приводят к повтору через shell.
Рабочий каталог исходного вызова сохраняется в аргументах целевого tool;
ошибочный `workdir` не заменяется корнем workspace.
Связь исходного вызова с операцией сохраняется в checkpoint, исходный model call
не меняется. Другие workflows такого преобразования автоматически не получают.

Tools из текущих reference modules `file-tools` (`read_file` / `write_file` / `list_dir` /
`grep` / `find_files` / `read_many_files`), `git-tools` (`git_status` /
`git_diff`) и `shell-tool` применяют свои
собственные проверки workspace-boundary. Core не гарантирует эту проверку за
implementations — это обязанность автора module.
Reference tool implementations должны использовать общий `workspace_path`
для проверки read paths и
`proteus_contracts::tool_support::workspace_file_for_write` для записи.
Write helper возвращает открытый `WorkspaceFile`, а не разрешение позднее
открыть проверенную строку пути. Запись выполняется через его `Write`;
`path()` предназначен только для диагностики. Unix открывает компоненты
относительно directory handles без следования symlink, Linux дополнительно
использует `openat2` с `BENEATH | NO_SYMLINKS`. Неподдерживаемый host получает
явную ошибку вместо менее строгого fallback. После process-only cutover
одинаковый Tool invocation contract не отменяет implementation-local path
validation или host policy.
`write_file` создаёт недостающие parent directories относительно доверенных
directory handles после лексической проверки пути и запрета `..`.

Reference `read_file` имеет независимые от параметров пределы: 2 MiB текста
ответа и одной строки, 16 MiB просматриваемого входа для диапазона. После
достижения `limit` остаток не читается ради `total_lines`; без наблюдаемого EOF
поле остаётся `null`, а ответ явно сообщает усечение и его причину.

ReadOnly `git_status` / `git_diff` и HTTP workspace Git reads вызывают общий
`proteus_contracts::git_support::protect_readonly_git`. Если effective filter
attribute файла совпадает с configured executable `clean` или `process`,
чтение явно отклоняется до исполнения драйвера. Это сохраняет смысл diff:
ответ не подменяется незаметно нефильтрованным содержимым. Неиспользуемый
исполняемый драйвер или неизвестный ненастроенный filter не запрещают чтение.
Исполнение необходимого драйвера должно проходить отдельную операцию с
соответствующими полномочиями. Отключение fsmonitor, external diff и textconv
само по себе clean/process filters не отключает.

## ask_write

`ask_write` экспортируется reference worker-ом из `policy-pack`; core применяет
его через обычный process `ApprovalPolicy` slot без исключений по id.

`ask_write` принимает решение в таком порядке:

1. если tool name в `allow`, разрешить;
2. если tool name в `ask_before`, запросить approval;
3. если `ToolSafety::ReadOnly`, разрешить;
4. если `ToolSafety::Dangerous`, запретить;
5. если `WritesFiles`, `RunsCommands` или `Network`, запросить approval;
6. если tool неизвестен, запретить.

Пример:

```json
{
  "module_config": {
    "policy": {
      "ask_write": {
        "ask_before": ["apply_patch", "remember_fact"],
        "allow": ["search"]
      }
    }
  }
}
```

Важно: решение `ask_write` без ослабления применяется в
`permissions.mode = "normal"`. В `plan`/`auto`/`full_access` его `Deny` сохраняется, а `Ask`
может быть снят только для разрешённого режимом safety class. CLI single-run и
line REPL имеют интерактивный `ApprovalTransport`. Если итоговая policy
возвращает `Ask`, `BoundTools` пишет `ApprovalRequested`, ждёт ответ
transport, затем пишет `ApprovalResolved` и исполняет tool только при
`approved: true`.

Runtime оборачивает выбранный transport в session-level approval cache. Cache
используется только если approval response явно вернул cache scope:

- `none` — не кэшировать;
- `exact_call` — ключ `cwd + tool name + canonical JSON args`;
- `exact_command` — command-shaped exact call для shell/process UX, ключ тот же
  что у `exact_call`;
- `workspace_write` — широкий cache для workspace-scoped write tools, ключ
  `cwd + tool name`; принимается только если `ToolSpec.metadata.approval`
  явно содержит `workspace_write`;
Ключ кеша дополнительно включает `thread_id` запросившего из
`ApprovalRequest.origin`: approve, выданный одному исполняющему контексту
(main loop или конкретный запуск субагента), не переиспользуется другим.
Main thread стабилен на всю сессию, поэтому для основного цикла кеш работает
как раньше; субагентный child-thread живёт один запуск — его approvals
истекают вместе с ним. Запросы без origin образуют собственный bucket.

Core санитайзит слишком широкие scopes: shell/command/network/dangerous tools
не получают broad cache, а неподходящий `workspace_write` понижается до
`exact_call`. При повторном использовании широкого разрешения Core снова
проверяет актуальные safety и opt-in инструмента: смена определения после
reload не позволяет применить прежний broad grant к неподходящему вызову.
Неизвестный wire scope отклоняется с явной decode-ошибкой
общего `ApprovalCacheScope`. Cache хранится только в памяти текущего
runtime/session и не переживает restart или `resume_from_session_dir`.
`ToolSpec.metadata.approval.cache.disabled = true` полностью выключает cache
для конкретного tool-а. `request_permissions` выставляет этот generic opt-out:
его approval не читается из cache и не записывается туда даже внутри одного
turn. Каждый вызов снова проходит через реальный transport, иначе cached
approval из прошлого turn мог бы без нового согласия выпустить новый
turn-scoped grant.

App-server approval request может содержать optional `preview` для UI. Это
подсказочные метаданные: они помогают клиенту показать, что будет одобрено, но не
меняет execution semantics. Safety boundary остаётся прежней:
`ToolRegistry` выбирает зарегистрированный tool, mode-aware `ApprovalPolicy`
принимает visibility/execution decision, `ToolSafety` задаёт нижний safety
floor, а сам tool выполняет validation и workspace/path checks перед действием.

Текущий WIP preview покрывает три частых approval сценария:

- `apply_patch` - affected files и patch/diff body из JSON `patch` или
  freeform `input`;
- `write_file` из `file-tools` - affected file и content/diff body;
- `shell` из `shell-tool` - command body, cwd и command-oriented metadata.

UI не должен использовать `preview` для обхода `ask_before`, cache sanitation,
workspace boundary или аргументной validation. Если `preview` отсутствует,
approval остаётся валидным и должен рендериться через обычные `ToolCall`,
`reason`, `cwd` и `tool_spec`.

Preview `write_file` читает только небольшой обычный UTF-8 файл. FIFO, устройства,
большие и нетекстовые файлы получают явную причину пропуска diff; ожидание
предпросмотра не должно блокировать следующие подтверждения.

Tool-карточка сохраняет `args` исходного запроса; `effective_args` отражает
допущенные к исполнению аргументы после hooks и policy. Live-проекция получает
host-owned `ToolCallResolved`, cold-проекция — canonical `Resolved` record.
Краткое описание использует параметры исполнения; оба полных JSON доступны
в раскрываемых блоках.

Карточка подтверждения в приложении начинается с самого действия: «Команда
`ls -la`», «Запись config.toml». Ниже — полный рабочий каталог, причина policy и
preview действия. Если действие названо или есть preview, исходные параметры
находятся в раскрываемом блоке; иначе они видны сразу. Все affected files
доступны в карточке. Повторное разрешение выбирается отдельной кнопкой, а не
заранее выбранным значением: «Разрешить» — один раз (`cache=none`), «Разрешать
этот вызов» — `exact_call`, «Разрешать эту команду» — `exact_command`,
«Разрешать запись в проекте» — разрешённому для tool-а `workspace_write`.
Подсказка кнопки поясняет, что разрешение относится к запросившему агенту и
текущему runtime сессии. Отказ всегда отправляет `approved=false, cache=none`.
В ленте ошибки, отказы и прерывания tools имеют текстовый статус; успешные
вызовы сохраняют компактную строку. Полный JSON вызова доступен в деталях.

Headless runtime без approval transport отказывает `Ask`. App-server transport
публикует `ApprovalRequested` и ждёт ответ UI-клиента через `approval`.
Pending request хранится в app-server и доступен через
`GET /pending?session_dir=<path>`, поэтому
краткий SSE reconnect не отклоняет approval сам по себе. HTTP-ответ через
`POST /approval?session_dir=<path>` должен адресовать ту же session: request id
другой session не разрешается. То же правило действует для `/user-input`. Если клиент не
ответил до ненулевого `app_server.approval_timeout_ms`, app-server отклоняет
approval и очищает pending request. При дефолтном значении `0` timeout
отключён, и интерактивный prompt ждёт пользователя до ответа, cancel или
shutdown. При shutdown app-server отклоняет все pending approvals.

Очередь pending approvals атрибуцирована и per-request scoped:

- `ApprovalRequest.origin` несёт `RequestOrigin`: mandatory `execution_id`,
  optional agent projection `thread_id`/`turn_id` и optional `label` —
  субагентный runner ставит туда имя роли через
  `AgentWorkflowContext.thread_label`. Само поле origin в
  `AppApprovalRequest` остаётся optional для transport-level запросов, но при
  наличии использует только актуальную execution-owned wire shape.
- `AppApprovalRequest.seq` — монотонный порядковый номер очереди; `GET
  /pending` и интерфейс приложения сортируют pending approvals по нему, а не по
  случайному UUID.
- Каждый pending approval привязан watcher-ом к своему запросившему: если
  `BoundTools` дропает approval future (cancel turn-а, timeout субагента),
  запись удаляется и клиентам уходит `ApprovalResolved {approved: false}`.
  Поэтому cancel одного turn-а больше не отклоняет pending approvals других
  конкурентных turn-ов; blanket-deny остаётся только на shutdown.
- Терминальный transport CLI сериализует конкурентные prompts mutex-ом и
  печатает `from: subagent '<role>'` для запросов дочерних циклов; интерфейс приложения
  показывает бейдж роли на approval-карточке.

Очередь pending user inputs (`request_user_input`) устроена зеркально:
`execute_agent_tool` оборачивает `UserInputTransport` attribution-обёрткой, поэтому
`UserInputRequest.origin` несёт тот же `RequestOrigin`, forwarder app-server-а
присваивает `UserInputRequest.seq`, watcher убирает запись при смерти
запросившего (клиентам уходит `UserInputResolved`), а blanket-resolve пустыми
ответами остаётся только на shutdown. Оба поля serde-tolerant: старые
payload-ы без них парсятся с defaults.

`BoundTools` фильтрует видимость через
`ApprovalPolicy::evaluate_visible_tools`: tools с `Allow` видны сразу, tools с
`Ask` видны только если transport умеет интерактивно запросить approval, а
`Deny` tools не попадают в candidates для `BeforeToolSelection`. После этого
selection hooks могут только сузить/ранжировать предыдущий список перед
`CanonicalModelRequest.tools`, но не может вернуть запрещённый policy tool. При фактическом
вызове `BoundTools` использует `ApprovalPolicy::evaluate_call` с реальным
`ToolCall`, поэтому execution policy видит аргументы модели и не зависит от
fake visibility call.

Если `Tool::invoke` возвращает ошибку или превышает `ToolSpec.timeout_ms`, `BoundTools` не роняет turn целиком: он пишет `ToolFinished` с `ToolResult { ok: false }` и передаёт ошибку модели как tool result. Большой `output`/`error` обрезается единым лимитом с visible truncation marker и metadata о truncation.

`ToolContext` содержит `CancellationToken`, чтобы long-running tools могли
кооперативно остановиться. Текущие built-in tools пока в основном полагаются на
host timeout/`kill_on_drop`, но contract уже не требует менять сигнатуру при
добавлении cooperative cancellation. Ожидание сначала регистрируется в
`Notify`, затем проверяет durable-флаг отмены: cancel между этими действиями не
теряется; один cancel пробуждает всех зарегистрированных waiters и каскадится
в дочерние tokens.

`ToolResult.output` остаётся text fallback для текущих adapters. Для platform
path добавлен `ToolResult.content: Vec<ToolContent>` с text/json/image/binary
blocks; новые tools могут возвращать structured output без изменения DTO.

`ToolSpec.surface` описывает только то, как tool показывается модели
конкретным provider adapter-ом (`function`, `freeform` и т.п.). Он не
понижает `ToolSafety`, не обходит visibility/execution policy и не меняет
executor. Если adapter не поддерживает surface, он должен вернуть ошибку
model request, а не делать эвристический fallback к другой форме. Для
freeform это выражено capability `supports_freeform_tools`; ответ provider-а с
другой surface отклоняется до history mutation и исполнения tool-а.

Core не валидирует внутреннюю схему `ask_write`: значение
`module_config.policy.ask_write` передаётся в `policy-pack` как JSON. Имена в
`allow`/`ask_before` влияют только на реально зарегистрированные tools.

## Exec Sandbox В shell-tool

Reference module `shell-tool` (tools `shell`, `exec_command`) сам заворачивает
неэскалированные команды в OS-песочницу `bwrap` (bubblewrap):

- `--unshare-net`: у каждой команды собственный network namespace, внешней сети
  нет. Важное следствие: localhost-сервер, поднятый одним sandboxed-вызовом,
  недостижим из любого другого вызова и с машины пользователя, хотя сам процесс
  стартует успешно. Серверы, к которым нужен доступ, должны запускаться с
  `with_escalated_permissions: true`. Это поведение задокументировано для модели
  в описаниях tools и в секции «Sandbox and escalation» prompt-профиля
  `codex-default.md`.
- `--unshare-pid` вместе с `--proc /proc`: команда видит procfs своего PID
  namespace и не может адресовать процессы host-а по их host PID. Это гарантия
  только этой process boundary, а не общая гарантия изоляции всех IPC-каналов.
- корень ФС монтируется read-only, только workspace — read-write, `/tmp` —
  свежий tmpfs, `/dev` и `/proc` — новые. Неэскалированный `workdir` обязан
  находиться внутри workspace; проверка canonical path учитывает `..` и
  symlink;
- `--die-with-parent`: команда умирает вместе с host-процессом.

Вызов с `with_escalated_permissions: true` исполняется без песочницы и проходит
через approval (см. `codex_policy` ниже). Если `bwrap` недоступен, не executable
через `PATH`, не может создать требуемые namespace/mount isolation или выставлен
`PROTEUS_SHELL_SANDBOX=0`, неэскалированный вызов завершается ошибкой до spawn
пользовательской команды; для явно запрошенного unsandboxed run нужна эскалация.
Путь внешнего терминала (Ptyxis) также считается unsandboxed,
допускается только для эскалированного вызова и сообщает `sandbox: null`,
`escalated: true`.

Независимо от песочницы все команды `shell`/`exec_command` получают
env-нейтрализацию интерактивности: `PAGER`/`GIT_PAGER`/`GH_PAGER=cat`,
`TERM=dumb`, `NO_COLOR=1`, `COLORTERM=""`, `LANG`/`LC_CTYPE`/`LC_ALL=C.UTF-8`
и маркер `PROTEUS_CI=1`. Это копия `UNIFIED_EXEC_ENV` из upstream Codex
(брендовый `CODEX_CI` заменён на `PROTEUS_CI`): без неё `git diff`/`gh`
повисают на интерактивном pager-е внутри PTY-сессии.

Upstream Codex использует другой механизм (seatbelt/landlock+seccomp), где
сервер в песочнице просто не может забиндиться — ошибка громкая. Наш
bwrap-путь допускает тихий старт сервера в изолированной сети, поэтому
per-command изоляция описана модели явно; это задокументированная divergence
поведения exec-песочницы, а не workflow/policy контрактов.

## codex_policy

`codex_policy` поставляется тем же `policy-pack` и используется
основной сборкой, reference `codex` и явными подписочными profiles. Это не отдельный
security layer: core применяет его через тот же `ApprovalPolicy` slot и тот же
mode-aware wrapper.

Порядок решения:

1. если tool name в `deny`, запретить — deny побеждает всё, включая
   `allow_sandboxed`;
2. если tool name в `allow_sandboxed`: не-эскалированный вызов разрешается без
   approval (tool обязан создать песочницу или завершиться ошибкой без запуска;
   unsandboxed fallback запрещён), а вызов с
   `with_escalated_permissions: true` требует approval — кроме случая, когда на
   этот ход уже выдан грант `escalated_exec` (см. ниже);
3. если tool name в `allow`, разрешить;
4. если tool name в `ask_before`, запросить approval;
5. если `ToolSafety::ReadOnly`, разрешить;
6. если `WritesFiles` или `RunsCommands`, запросить approval;
7. если `Network`, `Dangerous` или tool неизвестен, запретить.

Пример:

```toml
[module_config.policy.codex_policy]
allow = ["search", "read_file", "git_diff", "request_user_input", "apply_patch", "write_file", "write_stdin"]
allow_sandboxed = ["shell", "exec_command"]
ask_before = ["shell", "exec_command", "request_permissions", "remember_fact"]
deny = []
```

Packaged `codex` profile разрешает workspace-scoped `apply_patch` и
`write_file` без отдельного approval: оба handler-а проверяют workspace
boundary до записи. Эскалированные `shell` / `exec_command`, изменение durable
memory и остальные явно перечисленные действия сохраняют approval boundary.

Такой профиль делает Codex-подобный hot path явным: read-only и bounded
workspace-write tools видны без approval, неэскалированный shell работает в
sandbox, approval-gated actions требуют интерактивный transport, а
network/dangerous tools не появляются у модели без явной правки config.

### Approval-gated grants и request_permissions

`policy-pack` регистрирует tool `request_permissions`: модель заранее просит
execution-bound эскалацию (сейчас поддерживается только `escalated_exec` —
unsandboxed запуск `shell`/`exec_command`). Механизм генерический и живёт в
contracts (`ExecutionPermissionGrants`): если tool call прошёл через явный user
approval и его успешный результат содержит `metadata.granted_permissions`,
core мержит эти строки в grant store текущего execution binding и передаёт их в
`PolicyContext::granted_permissions`. `codex_policy` при виде гранта
`escalated_exec` пропускает эскалированные вызовы из `allow_sandboxed` без
повторного Ask.

Новый Turn создаёт новый `ExecutionContext`, поэтому его гранты не переживают
ход.
Core учитывает `granted_permissions` только на approved-пути, поэтому
`request_permissions` обязан стоять в `ask_before` — сам approval и есть
выдача гранта. Approval этого tool-а не кэшируется ни между turns, ни внутри
одного turn. Tool в `allow`-списке выдать грант сам себе не может.

Grant store принадлежит `ExecutionContext`, а `RequestOrigin`
всегда содержит `ExecutionId`. Agent layer добавляет optional `ThreadId`,
`TurnId` и label для UI; detached approval не фабрикует chat identity.

Субагенты изолированы структурно: дочерний execution binding получает свежий
`ExecutionPermissionGrants`, поэтому `escalated_exec` родителя не протекает в ребёнка, а
гранты, выданные ребёнку через его собственный approval, не видны
родительскому ходу.

## allow_all

`allow_all` разрешает все tool calls. Используйте его только для тестов или доверенного окружения.

## opencode_policy

`opencode_policy` поставляется тем же `policy-pack` и используется
named config `opencode` (`configs/opencode.config.toml`). Это порт permission
engine OpenCode (`permission/index.ts` + `util/wildcard.ts`); разрешение эффектов
остаётся в Core. Native npm tools дополнительно отклоняют неподдерживаемые
`external_directory` approvals. Native Session/DB approval lifecycle этим
policy export не воспроизводится.

Порядок решения:

1. tool маппится в permission-группу через
   `module_config.policy.opencode_policy.groups` (например, `edit` покрывает
   `edit`/`write`/`patch`); без группы permission = имя tool-а;
2. из аргументов вызова извлекаются patterns по `pattern_args` группы
   (`command` для bash-группы, `path` для file-групп); при
   `split_commands = true` составная команда разбивается по `&& || ; |`
   и переводам строк (`\n`, `\r`);
   если извлечь нечего — pattern `*`;
3. для каждого pattern берётся **последнее** правило из `rules`, совпавшее
   wildcard-ом и по permission, и по pattern (last match wins); без
   совпадений — `ask`;
4. любой `deny` запрещает вызов; иначе любой `ask` требует approval; иначе
   allow.

Wildcard: `*` — любая подстрока, `?` — один символ, матч по всей строке;
pattern с хвостом `" *"` матчит и голый префикс без аргументов
(`"git push *"` матчит `"git push"`).

Видимость tools: tool скрывается из surface только если последнее правило,
совпавшее по его permission (pattern не учитывается), — `deny` с pattern `*`.
Точечные deny по pattern оставляют tool видимым, запрет срабатывает на
вызове.

Пример (upstream build-агент: allow-by-default, точечные ask):

```toml
[module_config.policy.opencode_policy]
rules = [
  { permission = "*", action = "allow" },
  { permission = "read", pattern = "*.env", action = "ask" },
  { permission = "read", pattern = "*.env.example", action = "allow" },
  { permission = "bash", pattern = "git push*", action = "ask" },
]

[module_config.policy.opencode_policy.groups.bash]
tools = ["shell"]
pattern_args = ["command"]
split_commands = true
```

В отличие от `codex_policy` здесь нет sandbox-ветки и turn-scoped grants:
эскалированные вызовы (`with_escalated_permissions`) оцениваются теми же
правилами группы `bash`. Порядок правил значим — более специфичные правила
ставьте ниже общих.

## Terminal Exec Lifecycle

One-shot `shell` учитывает отмену invocation и во время выполнения, и при
ожидании оставшегося вывода фоновых потомков. В обычном режиме с pipes на Unix
отмена и timeout останавливают process group команды; module дожидается
дочернего shell и закрытия stdout/stderr перед завершением вызова. Путь Ptyxis
передаёт отмену через marker живому supervisor, который завершает собственную
process group. Успешный marker публикуется после завершения обоих читателей
вывода. Timeout всегда даёт `ok=false`, даже если команда успела вернуть exit 0.
На Unix владелец PTY сохраняет unreaped identity до завершения группы;
числовой PID завершённого процесса не используется для последующих сигналов.
Усечение UTF-8 вывода пропускает только неполные code points на границах среза.

`exec_command` по умолчанию запускает `sh -lc` с закрытым stdin и pipes для
stdout/stderr. Для интерактивной команды передавайте `tty: true`: тогда
`write_stdin` принимает текст, Ctrl-C и Ctrl-D. Без PTY доступны пустой опрос и
Ctrl-C; прочий ввод возвращает явную ошибку `stdin is closed`, сохраняя session.
В Unix Ctrl-C без PTY посылает SIGINT группе запущенной команды.

Первый вызов ждёт 250–30 000 мс (default 10 000). `write_stdin` с текстом ждёт
250–30 000 мс (default 250), пустой — 5 000–300 000 мс (default 5 000). Выход
процесса завершает ожидание раньше; непрочитанный stdout/stderr забирается с
exit code. После получения terminal result handle удаляется. Ненулевой exit
code остаётся данными успешного tool result. Внешние runtime/export deadlines
могут закончить вызов раньше запрошенного ожидания.

Вызовы `write_stdin` одной session сериализуют всю операцию ввода и чтения.
После ожидания повторно проверяется существование handle; если предыдущий
вызов уже забрал terminal result, следующий получает ошибку неизвестной session.
Вызовы разных sessions могут выполняться параллельно.

`max_output_tokens` по умолчанию равен 10 000 approximate tokens, `0` скрывает
текст вывода; отдельного потолка 25 000 нет. Буфер ограничен 1 МиБ и сохраняет
начало и конец, отмечая пропущенную середину. Сам результат также сокращается
по запрошенному лимиту. Метаданные содержат `tty`, `session_id`, `exited`,
`exit_code`, объём вывода и пропусков.

Registry `exec_command`/`write_stdin` остаётся process-wide как деталь
реализации, но numeric session id служит только locator-ом. Handle принадлежит
runtime session/thread/workspace: тот же thread может продолжить процесс между
turn'ами, а другой session, thread или workspace получает явную ошибку.
Sessions с idle age от 30 минут удаляет минутный janitor; свежая завершённая
session сохраняется до получения её вывода. Общий cap 16 сохраняет
LRU-eviction с приоритетом завершённых sessions. Sessions с выполняющимся
вызовом не вытесняются; если заняты все 16, новый запуск возвращает ошибку
без создания процесса. Cancellation исходного `exec_command` до выдачи session
ID убивает процесс и удаляет handle. Cancellation ожидания `write_stdin`
завершает только текущий poll: handle остаётся живым для следующего turn до
выхода, Ctrl-C/Ctrl-D, Stop в терминале или idle-cleanup. Явное завершение
сессии для pipes и PTY в Unix завершает всю группу команды через SIGKILL,
включая потомков и процессы, игнорирующие SIGHUP.
Граница сравнения с Codex описана в
[codex-baseline.md](../development/codex-baseline.md).

## Известные Ограничения Текущей Реализации

Это текущие gaps, а не целевое поведение:

- process backend `AgentControlRuntime` ограничивает concurrent leases
  semaphore-ом и idle residents глобальным LRU-cap, но не имеет строгого
  wall-clock TTL/janitor;
- collaboration records имеют session ownership и caps, но живут только в
  памяти процесса: после restart нет list/wait/resume прежних handles;
- peer-origin direct messaging и authenticated attach отсутствуют: обмен между
  siblings пока релеится root coordinator-ом;

До устранения этих gaps не считайте process agent/collaboration handles
durable process isolation boundary. Внешний `workdir` допустим только для явно
эскалированного unsandboxed вызова и сам по себе isolation boundary не создаёт.
Целевая Proteus-to-Proteus граница описана в
[subagents.md](../architecture/subagents.md).

## Ограниченный Запуск Components Под Linux

Первый режим задаётся явно в `components.<id>.sandbox`: `mode = "restricted"`,
`read_only`, `read_write`, `network` и optional `read_executable` (по умолчанию
`false`). Без настройки используется `trusted`; default и `codex` сохраняют
доверенный запуск. [Тестовая сборка Restricted](configuration.md#тестовая-сборка-restricted)
ограничивает шесть процессов. Для запуска укажите путь к `configs/fixtures/restricted.toml`.
Полная форма и пример общей launch policy — в
[configuration.md](configuration.md#ограниченный-запуск-под-linux).

Core проверяет launch policy и exact export set; process host применяет
OS-ограничения до старта worker через `/usr/bin/bwrap`. Policy slot по-прежнему
решает `allow/ask/deny` для model-callable операций. Разрешённые callbacks
могут передать worker данные или выполнить host effect вне его прямых OS-grants;
process sandbox не ограничивает эти эффекты сверх slot authority и host policy.
Sandbox component не заменяет
этот путь и не добавляет worker права на callbacks. Сам module не отвечает
за обеспечение собственной изоляции. Существующий sandbox `shell-tool`
сохраняется отдельно.

Restricted component имеет ровно один configured export. OS-права принадлежат
процессу: exports общего executable нельзя изолировать одной лишь callback
authority. Для разных требований к OS-доступу нужны отдельные components либо
выполнение соответствующего эффекта через host. Разрешённые roots не выводятся
из module id, языка или slot. Режим одинаков для Rust и Python workers.

Внутри отдельного root доступны только явные read-only/read-write grants,
служебные `/proc`, `/dev` и временный `/tmp`. Корень read-only; запись в host
filesystem доступна только через явные writable roots. Private `/tmp` доступен
для временных данных; pseudo-filesystems сохраняют служебную семантику.
Нет неявного bind host `/`,
workspace, `HOME`, script parent или runtime directories. Только при явном
`read_executable = true` host добавляет read-only файл выбранной команды:
точный child `PATH` и canonical `cwd` используются один раз, inode закрепляется,
запуск идёт по абсолютному пути без повторного PATH lookup. Родительская папка,
интерпретатор и зависимости не добавляются. Файл может вложиться в явный
read-only grant; любое пересечение с writable source/destination запрещено.
Если конечный symlink команды находится внутри такого read-only directory,
для ELF используется pinned canonical target с исходным логическим `argv[0]`.
Shebang script в этом случае отклоняется; задайте явную команду интерпретатора
и необходимые grants. При обычном file destination или file-only grant
сохраняется логический путь запуска.
Закреплённый inode не является immutable snapshot содержимого и не исключает
внешнюю запись в тот же файл.
Относительные paths разрешаются от workspace; `~` раскрывается до запуска.
Roots должны существовать и быть обычными файлами или каталогами; `cwd` должен
попадать под grant. Перекрывающиеся destinations и canonical sources с writable
authority запрещены; roots с `..`, `/`, сам `/tmp`, trees `/proc`, `/dev`, `/sys`
и `/run` не принимаются. Runtime и dependencies пользователь разрешает явно;
без `read_executable` это относится и к worker. Разрешение `/usr` раскрывает
содержимое этого дерева; любой filesystem
grant означает доверие worker ко всем доступным внутри данным.

Environment backend очищается до запуска: worker получает сохранённый `PATH`,
явные `env_allowlist` и `env`. Разрешённый environment или `module_config`
может содержать credentials; sandbox не скрывает данные, которые пользователь
явно передал worker. Unix sockets в разрешённых filesystem trees также могут
давать доступ к host services. Не передавайте такие trees или credentials
без необходимости.

`network = false` по умолчанию создаёт private network namespace: worker не
получает host IP-сеть и host loopback. `network = true` открывает host network
целиком, без domain allowlist. Это не ограничение всех IPC-каналов.
Неподдерживаемая ОС, отсутствующий backend, неверные roots или ошибка setup
завершают restricted launch ошибкой. Тихого unsandboxed fallback нет.

Sandbox ограничивает persistent process generation, а не каждый invocation.
Teardown/reset или timeout, который уничтожает generation, завершает её OS
потомков, включая потомков с отдельной session (`setsid`). Targeted cooperative
cancel продолжает работать через broker: он не уничтожает generation и сам
по себе не доказывает, что module завершил дочерние OS-процессы.

При проверке этого режима используйте синтетический закрытый файл вне grants,
а не реальные секреты; read-only bind всего host root не считается защитой
чтения. Проверяемые отказы: чтение вне grants, запись вне writable roots,
сеть без разрешения. Дополнительно нужны допустимая работа внутри grants,
завершение descendants при teardown и явный отказ без backend. Команды и
фактические результаты проверок фиксируются отдельно от описания контракта.

### Покрытие И Оставшаяся Работа

Режим покрывает configured process components и явно настроенные stdio MCP
servers. MCP не наследует `components.*.sandbox` или выбор профиля `restricted`:
ему нужен собственный блок `tools.mcp_servers[].sandbox`. Его OS-права
относятся ко всему серверу с любым числом remote tools, а cancel/timeout
завершает всю generation, а не только один invocation.
LSP, Proteus peers и расширения Desktop сохраняют отдельные launch paths.
Desktop самостоятельно запускает GPUI extensions;
изменение Core не ограничивает их OS-права. Sandbox `shell-tool` также не
становится общим launcher-ом этих процессов.

Общая изоляция всех подсистем остаётся отдельной работой. Первый режим не
предоставляет syscall filter, CPU/RAM/resource quotas, контейнерную поставку
или VM; не обещает независимые OS-права нескольких exports одного процесса
и не гарантирует очистку descendants после cooperative invocation cancel.
Универсальная secret policy и фильтрация сети по доменам также не входят
в этот контракт.

## Правила Для Новых Tools

- Всегда задавать корректный `ToolSafety`.
- Валидировать входной JSON до выполнения действия.
- Для file tools проверять workspace boundary.
- Для команд и сети считать действие потенциально опасным.
- Добавлять тест на policy behavior, если tool пишет файлы, запускает команды или ходит в сеть.
- Не исполнять tool в обход `ToolRegistry`, mode-aware `ApprovalPolicy` и
  `BoundTools`; agent-specific enrichment проходит через `execute_agent_tool`.
