# Координация Нескольких Proteus

Статус: typed agent-control DTO v1 и локальный stdio messaging slice
реализованы 2026-08-25; 2026-08-26 loop-oriented module slot заменён узким
root-owned `AgentControl`. Durable дерево, attach и remote transport ещё не
реализованы и не стабилизированы.

## Коротко

Subagent в целевой архитектуре — не облегчённый внутренний loop и не component
worker. Это другой одновременно работающий экземпляр Proteus:

```text
root Proteus
    |
    +-- Proteus: research
    +-- Proteus: coding
    `-- Proteus: review
```

Разговорный subagent запускает полный Proteus со своим `AppConfig`,
`AssemblyPlan`, `AgentRuntime`, журналом, моделью, инструментами и политикой.
Для короткой задачи роль может вызывать выбранный Workflow без чата.

На первом production-срезе root Proteus является координатором: хранит дерево
участников, маршрутизирует сообщения и владеет lifecycle. Прямой mesh, где
каждый процесс самостоятельно соединяется с каждым, не нужен для первого
контракта.

## Кто Чем Владеет

В целевом durable control plane root coordinator владеет:

- устойчивой записью участника и связью parent/child;
- role/profile, адресом подключения и session ownership;
- `spawn`, `send`, `follow-up`, `list`, `wait` и `interrupt`;
- bounded concurrency, mailbox, retention и cleanup;
- маршрутизацией событий, результатов, approval и user-input запросов.

Peer Proteus владеет:

- собственным runtime и полным agent loop;
- своей conversation history и canonical journal;
- своим config snapshot и `AssemblyPlan`;
- своим model/tool/policy authority;
- terminal outcome текущего turn-а.

Сообщение не объединяет права двух экземпляров. Root может передать запрос или
перенаправить approval пользователю, но peer исполняет tool только через свой
`ToolRegistry -> ApprovalPolicy -> ToolSafety` путь. Роль, transport или адрес
не дают дополнительных filesystem/network/process прав.

## Это Не Component Worker

Component Runtime исполняет реализацию конкретного slot под authority host-а.
Peer Proteus сам является host/runtime и может иметь собственные components.
Поэтому agent-to-agent lifecycle нельзя притворять обычным
`slot/module_id` export-ом или пропускать через broad `host.*` callbacks.

Для subagents нужен отдельный типизированный process contract управления
агентами. Он может использовать общие transport/lifecycle primitives, но не
является вторым путём Component Runtime и не возвращает native ABI.

Независимые оси остаются раздельными:

- model-facing surface: `task`, `collaboration`, `none`;
- execution/connection transport: локальный stdio, подключённый app-server,
  будущий remote transport;
- agent profile: model, prompt, workflow, tools и policy;
- workspace policy: общий `cwd`, отдельный worktree или будущая remote
  workspace;
- root-owned semantic record: identity, parent edge, mailbox и terminal state.

## Что Уже Реализовано

Текущий `AgentControlRuntime` и скрытый за ним process backend доказывают
важную часть модели:

- использует typed `AgentAddress`, `AgentControlMessage`, lifecycle snapshots
  и operation receipts из `proteus-contracts`;
- запускает отдельный `proteus server stdio` с named child config;
- держит несколько процессов одновременно;
- поддерживает `spawn`, `wait`, `interrupt`, cancel и process pool;
- предоставляет `send_message` и `followup_task` через тот же process path;
- доставляет bounded адресные сообщения через stdio на ближайшую model/tool
  boundary, сохраняя FIFO одного mailbox;
- пересылает события, approvals и user input между двумя Proteus;
- сохраняет resume, пока соответствующий child process удерживает эту историю.

Переиспользование idle process для новой задачи запускает `NewSession`: OS
process остаётся тем же, прежний runtime закрывается, а новая logical task
получает собственные durable session id и directory с исходными role/config,
cwd и immediate parent. Старый event bridge останавливается и join-ится до
shutdown; `Shutdown` прежней session не попадает в следующий turn. Активный
run или command запрещает rotation; ошибка после закрытия прежнего runtime
делает stdio connection непригодным для pool. Повторное создание runtime не
обещает сохранения прогретых model clients и component processes.
Runtime инвалидирует общий признак её удержания; collaboration больше не
показывает прежний child id как доступный для resume и отклоняет follow-up
до запуска. Поздний completion не возвращает уже утраченную возможность
продолжения. Старый журнал остаётся неизменным и доступен для readonly
просмотра; это не автоматическое durable возобновление после restart.

`child_thread_id` адресует logical task в root control plane, а не durable
session ребёнка. Runner сохраняет exact `SessionStarted` identity; после
durable `TurnOpened`/`TurnStarted` публикует `SubagentSessionBound`. Live DTO
содержит optional `AppSubagentSession`, canonical `task` ToolResult — тот же
ref в `metadata.subagent_session`. Для `task`, `spawn_agent` и terminal
`followup_task` root также записывает компактный immutable journal fact
`SubagentSessionBoundRecorded(SubagentSessionBinding)`: exact source call id,
logical child id и durable ref. Source call id передаётся самим facade в
request metadata; связь не угадывается по role/description. Fact сохраняется
до live binding и может прийти после parent `TurnSettled`, не удерживая
неблокирующий spawn в ожидании child permit. Canonical display projection
прикрепляет ref к исходному tool row и после перезапуска, без чтения
диагностического event log или ожидания `wait_agent`. Ошибка записи fact
завершает child execution с видимой ошибкой и не публикует live-only ссылку.
Bootstrap/rotation включены в role timeout
и cancellation; дополнительные snapshots/полная child history не сохраняются
в родителе. Пока binding отсутствует, открывать child session по догадке нельзя.

Внутренний stdio-канал пула передаёт process runner идентификаторы сессии
и хода, события инструментов и субагентов, текст для частичного результата,
интерактивные запросы и ответы. События и ответы
попадают в одну ограниченную очередь записи. Дочерний Core не материализует
UI transcript в этом канале. При открытии дочернего чата сервер строит
транскрипт из записей сессии через обычный путь чтения. Публичные stdio
подписки сохраняют снимки и поток изменений.

При пересылке runtime events runner переводит только physical root thread
дочерней session в её logical `child_thread_id`. Thread потомка, исходный
turn и execution интерактивного запроса сохраняются; label прямого ребёнка
получает имя его role, label потомка не заменяется. Envelope относится к
принимающей session и получает её event sequence. Identity physical root
хранится вместе с durable session и меняется при `NewSession`, но не при
resume. Это attribution активного forwarding path, не постоянная доставка
из idle peer: фоновые потомки после завершения foreground turn своего
родителя пока не имеют независимого dispatcher-а.

Если отмена уже видна при ожидании role permit, она имеет приоритет даже
при одновременно свободном permit. Свежий запуск не арендует и не создаёт
процесс; зарезервированный resume возвращается в прежний bounded idle pool
без отправки запроса и без очистки истории. `resumable` по-прежнему зависит
от idle cap и сохранности процесса. Отмена после admission остаётся обычным
cancel/write-failure путём; это не обещание отката уже начатого turn-а.

Отмена и role timeout активного process turn используют один bounded
cancel-and-settle путь: адресный `Cancel` и ожидание terminal response исходного
`Send` в пределах `cancel_grace_ms`. Это отдельный cleanup budget после role
deadline; ожидание включает запись, чтение и пересылку событий. Кооперативно
завершившийся peer может остаться resumable, сохраняя `cancelled` или `timed_out`
как причину завершения. ACK самого `Cancel` не заменяет terminal response.
Если setup ещё не завершён, запись JSONL могла быть прервана, доставка сообщений
не подтверждена или grace истёк, connection не переиспользуется и прямой peer
завершается. Принудительный fallback не гарантирует остановку всех потомков:
components и terminal commands могут владеть отдельными process groups.

Real-process boundary test одновременно запускает два полных Proteus,
передаёт им разные payload, проверяет отсутствие cross-delivery, адресный
cancel и изоляцию падения соседнего process. Успешная terminal-гонка не теряет
принятое сообщение: stdio adapter продолжает ту же логическую generation новым
peer turn. Явный cancel синхронно закрывает mailbox цели, отклоняет поздние
сообщения и перед возвратом ждёт уже начатую transport delivery; после
успешного `cancel` новый envelope или continuation уже не достигает peer.

Stdout каждого peer буферизуется отдельно от collaboration mailbox: не более
256 outputs и 32 МиБ суммарного JSONL-размера ожидающих outputs; одна строка
ограничена 8 МиБ, включая перевод строки. Лимит проверяется и для строки без
завершающего перевода. В пределах лимитов сохраняется FIFO без потери событий.
Переполнение, ошибка чтения или некорректный JSONL завершают этот peer явной
ошибкой; его процесс удаляется из пула вместе с возможностью resume. Отдельный
сигнал ошибки прерывает ожидание approval/user input, поэтому заполненная
очередь не скрывает отказ. Закрытие stdout также прерывает такое ожидание.
Остальные peers продолжают работу. Это граница буферизации транспорта, а не
лимит всей памяти дочернего или родительского процесса.

Это ещё не полный целевой control plane:

- semantic agent record пока связан с памятью root process и живым child;
- нельзя подключить уже работающий Proteus по адресу;
- нет durable agent tree и восстановления связи после restart;
- model-facing facade сейчас root-owned: peer-origin message в sibling не
  является прямым вызовом. Root получает результат через `wait_agent` и
  адресно пересылает его следующему участнику; direct peer mesh не добавлен;
- tracked Codex/GLM profiles уже используют полные process peers
  `codex-explore` и `codex-coder`; их model, prompt, workflow, tools и policy
  принадлежат child config, а root role хранит только identity/config reference
  и process/lifecycle bounds;
- внутренний mini-agent path удалён 2026-08-26: Core больше не исполняет
  отдельный child model/tool loop и не читает inline tool/prompt authority
  роли;
- `ModuleKind::Subagent`, `modules.subagent`, catalog registration и
  `NoSubagent` удалены; profiles и process bounds читаются из top-level
  `[agent_control]`;
- `task` является синхронным `spawn + wait`, а collaboration tools используют
  тот же runtime instance через `AgentControlToolHost`.

Waiter, уже получивший shared terminal outcome, сохраняет право однократно
забрать его после вытеснения готовой записи из bounded pending index.
Одновременные waiter-ы не могут оба успешно потребить один result, а отмена
ожидания до потребления не забирает result. Новый `wait` по уже вытесненному
handle по-прежнему отклоняется: shared outcome не превращает index в durable
хранилище или неограниченный cache.

Один mailbox ограничен 32 сообщениями, 64 000 байт суммарно и 16 000 байт на
сообщение. В contract v1 source всегда равен `/root`, а target обязан точно
совпадать с адресом, привязанным root control plane к handle; подменённые
source/target отклоняются до enqueue. `AgentControlMessage` хранит эти поля
отдельно от transport handle, а text projection добавляет source attribution
в model-visible user message. Authority при доставке не объединяется: peer
продолжает исполнять tools только через собственные registry, policy и safety.

## Роль Workflow Без Чата

При `agent_control.surface = "task"` роль может явно выбрать самостоятельный
запуск Workflow.

```toml
[[agent_control.roles]]
name = "inspect"
description = "Проверить собранные данные"
execution = "workflow"
config = "/path/to/inspect.toml"
timeout_ms = 10000
```

Роль указывает Workflow в своём конфиге. Этот же конфиг определяет модель,
доступные инструменты и policy. Каждый обычный вызов `task` получает новый
`ExecutionId`, передаёт Workflow поручение без истории и наследует отмену
родителя. Если у родителя или роли выбран `plan` или legacy `auto`, ребёнок
получает `plan`. В остальных сочетаниях вызовы идут в режиме `normal` через
policy роли и транспорт подтверждений родителя. Действуют таймаут роли,
лимиты параллельных запусков и ограничения вывода.

Результат остаётся в записи `ToolResultRecorded` родительского журнала вместе
с `child_execution_id` и `parent_execution_id`. При холодном чтении результат
доступен через родительский журнал. Для таких ролей пока отсутствует отдельный
каталог выполнений по ID. У Workflow без чата отсутствуют собственная сессия
и `task_id`. Для новой работы вызывайте `task` ещё раз. Параметры `task_id`,
`model`, `effort` и аргументы запуска peer поддерживаются разговорной ролью
`execution = "session"`, которая действует по умолчанию.

## Граница A2A

Работы по переходу на A2A отложены владельцем; production AgentControl
использует local stdio. Ниже описана исследованная граница возможной
адаптации, а не план текущего этапа. При возобновлении работы выбор готового
SDK и перенос runtime требуют отдельной проверки.

| Граница | Направление адаптации |
|---|---|
| Поручение и результат | `SendMessage`, `Task`, `Message`, artifacts |
| Ожидание и наблюдение | `GetTask`, `SubscribeToTask`; terminal state принадлежит задаче |
| Продолжение разговора | Новая задача в том же `contextId` после terminal; history/config остаются у peer |
| Сообщение активной задаче | `SendMessage` с `taskId`; пригодность конкретного handler для живой доставки проверяется отдельно |
| Отмена | `CancelTask`; локальный останов process остаётся обязанностью host |
| Описание агента | Agent Card полного агента; не каталог Component Runtime exports |

Process launch, profiles, session ownership и интеграция локальных
approval/user-input запросов остаются обязанностями Proteus. Component Runtime
v3 эта граница не заменяет. Совпадение `contextId` не доказывает сохранение
истории, а reconnect подписки не доказывает восстановление process после
restart. Собственные wire envelopes поверх A2A, дублирующие стандартные
операции, не являются целью перехода.

Несовпадение текущей mailbox semantics и выбранного SDK отделяется от дефекта
реализации стандарта. Первое требует явного решения о сохранении или изменении
поведения с учётом правил compatible profiles; второе — исправления либо
выбора другой реализации. Дефект одного SDK не отменяет выбор A2A.
Для проверки первого кандидата есть отдельный
[исследовательский стенд](../../examples/research/a2a-sdk-probe/README.md),
который не является новым runtime path или conformance gate Proteus.

## Планирование Группы Задач

По умолчанию Core запускает подряд идущие вызовы инструмента `task` параллельно,
если все роли допускают совмещение. Профиль может выбрать процессный модуль,
который сохраняет параллельный запуск или переводит допустимую группу
в последовательный режим.

```toml
[agent_control]
surface = "task"
coordinator = "serial_queue"

[components.coordinator]
command = "/opt/proteus/serial-coordinator"

[components.coordinator.exports.agent_coordination.serial_queue]
```

`agent_coordination/v1` получает через `schedule_tasks` объект `{"count": 2}`.
Допустимы значения от 2 до 64. Ответом служит `"serial"` или `"parallel"`.
Core проверяет пригодность ролей до вызова модуля. Компонент запускается
отдельно при первом подходящем запросе. При ошибке, истечении секунды или
превышении лимита группы Core запускает её последовательно. Отмена родительского
хода прекращает дальнейший запуск. Модуль получает только размер группы.
Проверка прав каждого инструмента, лимиты выполняемых задач и порядок
результатов принадлежат Core.

Пакет [small-batches](https://github.com/Proteus-harness/Proteus-modules/tree/main/agent_coordination/small-batches)
предоставляет экспорт `agent_coordination/small_batches`. Выберите
`coordinator = "small_batches"` в `[agent_control]`. В группе до четырёх
допущенных задач он сохраняет параллельный запуск, более крупные группы
выполняются последовательно. Порог `max_parallel_batch` в
`[module_config.agent_coordination.small_batches]` принимает значения от 1 до 64.

Потеря ответа координатора приводит к последовательному запуску текущей
группы. В следующей группе брокер может заново запустить процесс.
При обрыве уже запущенного дочернего Workflow родитель получает сообщение
о неподтверждённом выполнении. Его действия могут сохраниться, поэтому
автоматического повтора нет. Завершённые соседние задачи сохраняют свои
результаты. Новое задание получает собственный ID. Роль с
`execution = "workflow"` работает без отдельного чата и не возобновляется
по прежнему `task_id`. После завершения группы в журнале родителя
остаются результаты с ID всех её выполнений, в том числе ошибочных.
При повторном открытии родителя уже записанные дочерние вызовы
не запускаются заново.

[Проверка смены пакета](../../crates/proteus-core/tests/agent_coordination/detached.rs)
запускается с `PROTEUS_TEST_COORDINATOR_MODULE`, указывающим на собранный
`proteus-small-batches-module`, командой
`./scripts/test.py -p proteus-core --test agent_coordination -- --include-ignored`.

## AssemblyPlan И Живая Карта

`AssemblyPlan` фиксирует model-facing `agent_control.surface`, но AgentControl
не является behavior slot и не имеет выбранного subagent runner-а. Role
profiles и process bounds читаются из top-level `[agent_control]`.
План показывает выбранный экспорт `agent_coordination` среди компонентов.
Конкретные peers появляются
и исчезают во время работы и не являются частью статического плана.

Живые экземпляры, их адреса, parent edges, mailbox и состояния относятся к
session-owned runtime state.

## Не Входит В Первый Contract

- автоматическое обнаружение чужих Proteus в сети;
- доверие к произвольному endpoint без authentication;
- distributed consensus или общий scheduler;
- неограниченные mailbox/process residency;
- автоматическое объединение histories или прав;
- component-to-component вызовы в обход root coordinator.
