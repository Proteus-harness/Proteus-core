# Тестирование

Запускайте сценарий, на который повлияла правка. Например, для строгой схемы
проверьте отказ на неизвестном поле. Выбрать подходящую проверку поможет
[таблица](#evidence-matrix). При разборе сбоя в приложении пригодится
[ручная диагностика](dogfood-gate.md).

Изменения транспорта, проекции и хранения проверяйте на [стенде скрытой
истории](history-benchmark.md). [Трассировка по методам](history-wire-tracing.md)
показывает, какие вызовы передают массивы повторно.

В Core GitHub Actions запускаются вручную через `workflow_dispatch`.
Для общей Linux-поставки есть отдельный
[процесс сборки Desktop](https://github.com/Proteus-harness/Proteus-desktop/blob/main/.github/workflows/release.yml).

## Разбор падений

Сопоставьте первое расхождение с ожидаемым поведением. Если происхождение
ошибки неясно, сравните тот же короткий сценарий в тех же условиях на исходной
ревизии. Такое же падение на исходной ревизии показывает, что проблема возникла
раньше. Для ошибки до первого действия сначала проверьте подготовку стенда,
сигнатуры заглушек и соответствие бинарников проверяемому исходнику.

Если нарушен контракт, исправьте реализацию. Если тест требует лишнего или
закрепляет прежнее требование, измените ожидание так, чтобы оно по-прежнему
ловило ошибку в нужном поведении. Если стенд пропускает шаг штатного запуска,
исправьте подготовку. Например, для сброса поля проверьте восстановленное
значение и исчезновение отметки об изменении. Точный
текст подписи проверяйте, когда формулировка входит в требование. В smoke-тесте
поставки Core сам запускает хук, а тест проверяет его эффект. Точную версию
протокола проверяйте там, где предмет теста — совместимость участников.

В сравнении харнесов фиксируйте результат проверки решения, штатное завершение
агента и причину прерывания раздельно. При исключении сетевых сбоев или лимитов
покажите размер оставшейся выборки и сохраните исходные результаты.

## Evidence Matrix

Матрица выбирается по изменённому поведению. Каталог targets ниже помогает
найти проверку; он не является списком команд для каждого изменения.

| Изменение | Достаточная проверка |
|---|---|
| Документация, комментарии | Содержание, локальные ссылки, `git diff --check` |
| Скрипт portable-сборки | Целевой тест изменённой операции упаковки. Если изменился состав поставки, установка ярлыка или запуск, проверьте этот сценарий на собранном пакете |
| Prompt/config без schema change | Загрузка профиля; при подключении готового модуля — один целевой invocation; init/install только при изменении упаковки |
| Чистка tests | Изменённые test targets и сохранённые behavior checks |
| Локальный helper | Затронутый test target |
| Общий DTO/contract | Producers/consumers и полный Rust gate; затронутые клиенты отдельно |
| Assembly/config wiring | Plan → registry/topology, atomic reload, `module_swap`, `doctor` |
| Process protocol/slot adapter | Protocol/conformance, реальный модуль, `module_swap`; failure/restart/cancel по изменению |
| Component sandbox/OS launch | Реальные Rust/Python workers: grants, protected fixture вне grants, network deny, teardown descendants и fail-closed; config → registry/tool в `component_sandbox` |
| Module implementation | Module target; реальный invocation при изменении process boundary или side effects |
| Tool/policy | Поведение tool и общий registry/policy/approval path по изменённой ветке |
| Session storage | Вызов `conversation`, подтверждение записи и потеря ответа, перезапуск, чтение страниц, повреждение данных и открытие сохранённой сессии через Core |
| Workflow/runtime | Canonical journal и проверка живого исполнения; cold history/terminal при изменении recovery |
| Agent control | Real process peers, адресная доставка/отмена и независимые child configs |
| HTTP/session | Затронутые handlers; reconnect/cold history/auth/SSE при изменении этих границ |
| MCP/ACP | Реальный stdio peer; prompt/tools/approval/cancel и cold history по изменению |
| Клиент | Затронутый target в Desktop. Для изменения взаимодействия проверьте сценарий в нативном окне |
| Расширения клиента | Tests `declarative`/`extensions`; пример `Proteus-desktop/examples/extensions` в живом окне при изменении протокола |
| Запуск приложения и portable | Запуск backend, завершение вместе с окном, portable build и запуск собранной папки |

Для проверки профиля можно использовать уже собранный совместимый CLI.
Для изменений общих контрактов, взаимодействия пакетов и проверки релиза
подходит полный прогон.

```bash
cargo fmt --all --check
./scripts/test.py full
git diff --check
```

Для локальной правки используйте, например,
`./scripts/test.py -p proteus-core --lib <filter>` или
`./scripts/test.py -p proteus-core --test <target> <filter>`.
`cargo check` не заменяет поведенческие tests.

## Быстрая Локальная Проверка

`scripts/test.py` принимает обычные Cargo arguments с явным `-p`, а `full`
выбирает весь workspace. Для локального module/helper выбирайте package или
filter из матрицы; полный прогон не нужен после каждого изменения.
Для отдельного `-p proteus-core --lib` runner готовит только reference и
session-storage, не собирая общий комплект независимых модулей. Полный
прогон и проверки, которым нужен этот комплект, сохраняют прежнюю подготовку.

Runner готовит reference-модуль из отдельного Proteus-modules через
`scripts/build_module.py` и передаёт его фактический Cargo artifact path в
`PROTEUS_TEST_REFERENCE_MODULE`. Core fixtures не запускают Cargo и не
угадывают binary в target. Явный `PROTEUS_TEST_REFERENCE_MODULE` используется
и в полном gate; его свежесть обеспечивает вызывающий сценарий. Отсутствующий
файл — ошибка. Отложенный DCP не подготавливается общим runner.

Conformance CLI включается feature `proteus-module-sdk/conformance-cli`.
`full` включает её явно, сохраняя unit tests бинарника. Для отдельной проверки:
`./scripts/test.py -p proteus-module-sdk --features conformance-cli`.
Обычная зависимость от protocol не включает CLI parser; wire, authority,
cancellation и schema validation не меняются. Cargo features объединяются:
отдельно проверьте normal dependency tree выбранного worker, а не только
workspace tests. `Cargo.lock` может сохранять clap для других targets.

`full` проверяет crates из текущего Cargo workspace. Реализации проверяются
своим `python3 scripts/test.py full` в Proteus-modules. В приложении обычный
`python3 scripts/test.py` из Proteus-desktop проверяет только GPUI workspace
и client-common. Проверки с готовыми расширениями включаются явно через
`--extensions`; `--build-extensions` сначала собирает расширения, затем включает
те же проверки.

Defaults runner-а: два build jobs, четыре test threads, loopback в `NO_PROXY`
и отключённые Python bytecode caches. Явные environment settings сохраняются.
После изменения build settings первая сборка заполняет cache заново; скорость
тёплого прогона измеряется отдельно от этой разовой стоимости.

Dev/test сохраняют line tables для backtraces без тяжёлой variable/type debug
информации. Для отладки переменных можно задать `CARGO_PROFILE_DEV_DEBUG=2`
и `CARGO_PROFILE_TEST_DEBUG=2`; смена этих settings требует пересборки.
На `x86_64-unknown-linux-gnu` настроен установленный `lld` через `cc`;
для Linux development требуется executable `ld.lld`. Остальные targets,
включая WASM, используют свои linker settings.

Git-штамп Core наблюдает HEAD и текущую ссылку. Для packed ref отсутствующий
loose-файл не становится постоянным поводом пересобирать Core: наблюдаются
ближайший существующий каталог внутри `refs` и существующее хранилище ссылок.
Это сохраняет обновление штампа при новом commit, checkout и в linked worktree;
изменение соседних ссылок может консервативно вызвать пересборку.
Short HEAD не включает tags или dirty suffix. Профиль release не меняется.

`python3 -m unittest discover -s scripts -p 'test_build_commit.py'` проверяет
эту границу на маленьком offline Cargo fixture без сборки настоящего Core
или модулей: повторная release-сборка, loose/packed, nested branch,
detached HEAD и linked worktree. Временные checkout и target этого fixture
создаются внутри `target/verification/build-commit` и удаляются после сценария.
Это не performance benchmark.

## Стоимость Runtime И Evidence

Общие правила ownership, lifetime, бюджетов и измерения памяти —
в [стандарте расхода ОЗУ](memory.md). Здесь — инварианты runtime и выбор evidence.

Стоимость привязывайте к владельцу данных и моменту их изменения, не к числу
читателей или вызовов. При правке горячего пути сохраняйте эти правила:

- **Ownership.** Если прежний владелец больше не использует большой history
  или payload, передавайте его move; для чтения используйте borrow. Snapshot
  допустим для frozen admission, rollback или journal/replay, если он должен
  пережить изменение исходных данных. Копируйте нужный срез, не весь runtime.
- **Подготовка и invocation.** Неизменяемые schema/validator и descriptors
  готовьте один раз на bound identity/generation, включая влияющие config
  и schema. Rebind/reload/restart не должен наследовать устаревшее состояние.
  Каждый вызов валидирует свежие arguments и заново проходит policy/approval,
  authority и cancellation. Ошибка compilation остаётся ошибкой той же
  публичной операции, а не разрешающим fallback; момент ошибки не меняйте
  незаметно при переносе работы в constructor.
- **Представление.** В одном процессе сохраняйте typed DTO/`Value`.
  Концептуально: `Value → JSON string → Value → handler` заменяется на
  `Value → handler`; кодируйте один раз на настоящей wire/storage границе.
  Если внешний API действительно требует JSON string или подпись зависит
  от точных bytes, кодируйте там. Не отменяйте strict DTO/schema validation.
- **Derived state и caches.** Новый delta должен обновлять только зависимый
  срез. Append-only prefix можно переиспользовать; edit/truncate, смена
  revision/config или reset требуют invalidation. Если соответствие нельзя
  доказать, явно перестройте из canonical state, не отдавайте stale данные.
  Для cache задайте ключ, предел entries/bytes, lifetime,
  eviction/invalidation и поведение при ошибках. Не кешируйте effective
  authority или решения policy в derived cache. Явные grants/remembered
  approvals принадлежат policy contract; его владелец заново проверяет
  их scope/lifetime для каждого invocation.
- **Journal reads.** Для metadata, display и продолжения сессии используйте
  общий `JournalReadSnapshot` и строгие typed folds. Не накапливайте все
  гидратированные записи ради производного результата. Полный `JournalProjection`
  допустим для явно запрошенных replay/inspection. Проверяйте не только число
  сообщений, но и объём старых hook/request/checkpoint payload, размер одной
  записи и semantic identity indexes. Renderer получает источник после полной
  validation; повторные проходы читают тот же complete prefix. Бюджет страницы
  SQLite не является пределом памяти восстановления.
- **Очереди.** Сначала проверьте admission/зарезервируйте ёмкость, затем
  выделяйте крупный payload и сериализуйте. Reservation освобождается по
  окончании её области владения, не по одному запросу cancel активной
  записи/effect. До дорогой подготовки объединяйте только события, для которых
  контракт допускает замену более новым состоянием; journal facts, terminal
  events, порядок и backpressure от этого не становятся необязательными.

Достаточно кратко назвать исключение рядом с затратной операцией; отдельный
отчёт или запрет всех `clone`/JSON/cache не нужен. Для изменённой семантики
используйте существующий boundary target из матрицы: свежие args/permissions,
смену generation, ошибку или отмену проверяйте там, где это затронуто.
Сохранение correctness, durability и protocol contracts важнее экономии.

Разделяйте выводы: «убран второй deep clone/parse/compile» подтверждается
потоком данных в исходниках; «меньше latency/RSS/CPU» требует сопоставимого
замера с закреплёнными revisions, одинаковыми входами и настройками.
Укажите размер history/payload, concurrency, cold/warm режим и границу замера;
вынесенная в startup работа всё ещё имеет цену. Без замера не заявляйте
величину выигрыша или ускорение полного turn. Используйте существующие
performance probes, описанные ниже, а не новый обязательный benchmark
для каждой низкорисковой правки.

## Каталог Проверок

Имена в таблицах — package, integration target или Rust module filter.
Точные cases и fixtures находятся в указанных исходниках; отдельный пересказ
каждого сценария в справочнике не поддерживается.

### Process И Modules

Запись и восстановление context build проверяют `proteus-core --lib bound_context`
и `core::session_journal::context_tests`. Process wire/authority не меняются;
подмена context implementation продолжает проверяться `module_swap` и profile swap.

| Граница | Target / исходники |
|---|---|
| Framing, child lifecycle, bounded transport | `proteus-process-host`, включая собственный runner `tests/session.rs` |
| Restricted Linux component launch | [`proteus-process-host --test sandbox`](../../crates/proteus-process-host/tests/sandbox.rs), [`proteus-core --test component_sandbox`](../../crates/proteus-core/tests/component_sandbox.rs); strict config — `proteus-core --lib process_adapters::sandbox` |
| Restricted stdio MCP launch | [`proteus-core --test mcp_client`](../../crates/proteus-core/tests/mcp_client.rs): реальные discovery/invocation, явные filesystem/network grants, общий lifecycle нескольких remote tools, cancel/timeout/restart без trusted fallback |
| RPC envelope, wire ID, handshake, export identity, callback authority, multiplexing | `proteus-module-protocol` (`v3::frame`, `v3::wire_id`), `tests/broker_v1.rs` |
| Подмена implementation, structural absence, shared component и failure/restart | [`proteus-core --test module_swap`](../../crates/proteus-core/tests/module_swap.rs) |
| Rust worker SDK: framing, typed tool, errors, reentrancy, cancellation и закрытие transport | `proteus-module-sdk --test worker`; внешний executable — [rust-tool smoke](../../examples/modules/rust-tool/README.md) |
| Reference exports, descriptors, tools и callbacks | [`proteus-reference-module --test conformance`](https://github.com/Proteus-harness/Proteus-modules/blob/main/components/process-module/tests/conformance.rs) |
| Ordered hooks, actual effect и следующий живой turn после interruption и recorded Success/Error | [`proteus-core --test hook_runtime`](../../crates/proteus-core/tests/hook_runtime.rs) |
| JS/TS hook SDK, перенос handlers, multiplexing и targeted cancel | `node --test examples/modules/hook-process/tests/*.test.mjs`; настоящие slot/journal — `hook_runtime::js_ports` и `hook_runtime::review` |
| Model process, catalog/quota/local input estimates и cancellation | `proteus-core --test model_process`, `proteus-reference-module --test model_exports` |
| Skills/MCP/Agent Plugins management и автоподхват профиля | `proteus-core --lib app_server::http::tests::addons`, `app_server::profile_watch`, `core::agent_plugins`; загрузка и фильтрация — `skill-pack` |
| Execution attribution и операции без chat identity | `proteus-core --test execution_boundary`, `core::runtime::tests::execution`, `core::bound_model`, `core::bound_tools` |
| Один process с callback-связанными exports и journal | `proteus-reference-module --test topology_journal` |
| Patch transaction через заменяемые process tools | `proteus-reference-module --test patch_transaction`; runtime workdir/freeform — `module_swap::patch` |

Для изменения restricted launcher Linux gate использует настоящий `/usr/bin/bwrap`;
недоступный backend или запрещённые user namespaces — failure, а не успешный skip.
При изменении `read_executable` дополнительно проверяются точный child `PATH`,
relative/absolute command и canonical `cwd`, отсутствие parent-directory grant,
отсутствие повторного PATH lookup, executable внутри read-only runtime и отказ
при пересечении с writable tree. Для конечного symlink внутри read-only
directory нужны настоящий системный interpreter, сохранение logical `argv[0]`,
pin canonical ELF target и явный отказ для shebang script; file-only grant и
обычные script commands проверяются отдельно. Pin файла не доказывает неизменность его bytes
при внешней записи в тот же inode. `doctor` должен проверять команду с тем же
child environment.

Рабочий `restricted` проверяется как конкретная сборка: шесть single-export
components и их OS-grants, сохранённые tools/роли, assets установленного
CLI и перенесённого portable. Runtime smoke использует синтетическую модель и
временные каталоги личного состояния. Installer и portable проверяют одну
штатную композицию без отложенного DCP. Успешный fake turn не является
проверкой живого provider или оценкой качества/стоимости. Default и `codex`
проверяются отдельно на сохранение прежней композиции.

Fixture содержит только синтетические данные. Targeted cooperative cancel
проверяется отдельно от teardown generation: он не обещает очистку OS descendants.
Для MCP cancel/timeout завершает всю server generation: отдельно проверяются
очистка descendants, ошибки concurrent calls и новый handshake при следующем
явном вызове. Sandbox MCP не должен менять effective `RunsCommands`, policy
или approval. Trusted MCP path проверяется прежними cases; наличие нового поля
не переключает его автоматически. Неверные mode/fields проверяются на общей
strict config boundary; runtime setup failure должен оставлять server без
зарегистрированных tools с диагностикой вместо запуска без sandbox.
Команды для focused запуска:

```bash
./scripts/test.py -p proteus-process-host --test sandbox
./scripts/test.py -p proteus-process-host --lib
./scripts/test.py -p proteus-core --test config_profiles
./scripts/test.py -p proteus-core --test component_sandbox
./scripts/test.py -p proteus-core --test mcp_client
./scripts/test.py -p proteus-core --lib process_adapters::sandbox
```

Новый callback проходит единую authority table и dispatcher всего slot.
Проверяются разрешённый вызов и отказ из другого slot; привилегия конкретного
reference `module_id` не является корректным evidence.
Protocol tests покрывают malformed/missing/unknown fields, неверные ids и
exports, запрещённые методы, oversized frames, child exit, module error,
timeout/cancel. Producer, consumer и fixtures меняются вместе; старый reader
ради compatibility не добавляется.

Conformance CLI без probe проверяет handshake, но не поведение slot.
Команды для внешних Python examples находятся рядом с ними:
[search](../../examples/modules/search-process/README.md),
[tgrep search](../../examples/modules/tgrep-search/README.md),
[preparation hook](../../examples/modules/context-preparation-process/README.md),
[workflow](../../examples/modules/agent-worker/README.md).

### Runtime, Journal И Replay

Для runtime-поведения источник истины — canonical journal:

- prompt replay сверяет post-shaping model request;
- cold `/history` подтверждает durable projection;
- `TurnSettled` фиксирует terminal state.

Исходы хода проверяются через settlement и cold history. Чтение не должно
повторять вызовы модели или инструментов либо менять исходный журнал. Для checkpoints проверяются history revision, точный
`execution_call`, выбранные results и их положение относительно model/tool
facts; совпавший final output не заменяет эти проверки.

| Граница | Target / filter |
|---|---|
| History, settlement, recovery, redaction | `proteus-core --lib core::session_journal`, `core::session_store`, `core::runtime` |
| Единственный OS writer | `proteus-core --test session_writer_lock` |
| Prompt replay | `proteus-core --lib core::prompt_replay` |
| Codex stream/retry/tool progress/cold resume | `proteus-reference-module --test codex_model_resume` |
| Context preparation и совместимость стратегий | `codex-context-preparation`, `context-pack`, module targets `codex_compaction`, `context_preparation_interop` |
| Model-free controller | `coding-workflow project_check`, module target `project_check_workflow` |
| Frozen admission и run intent | `core::runtime::tests::snapshot_atomicity`, `coding-workflow intents` |
| Изображения: process workflow, cold resume, capability refusal, replay | `proteus-core --test execution_boundary images::`, provider encoding в `model-pack`, сохранение parts в `codex-context-preparation` |
| Process peers и их tool surfaces | Core targets `process_agent_control`, `process_agent_pool` |

`scripts/test.py` собирает самостоятельный `proteus-session-storage-module`
для Core fixtures и задаёт `PROTEUS_TEST_SESSION_STORAGE_MODULE`. При прямом
запуске `cargo test` эта переменная должна указывать на актуальный executable.
Storage selection в fixture задаётся явно, как в обычном agent config.

В Proteus-modules общий набор `cargo test -p session-storage
-p proteus-session-storage-module` проверяет JSONL и SQLite, включая
idempotency, metadata CAS, blobs, deletion fencing и writer ownership.
Process tests убивают настоящий SDK worker после durable commit до получения
ACK приложением, затем проверяют восстановление и dedup по исходному id.
Проверки страниц дописывают journal между чтениями и подтверждают сохранение
закреплённого prefix при отказе на его повреждение.

При изменении storage boundary дополнительно проверяются нормальный запуск
Core с выбранным service, продолжение сохранённого чата, холодный HTTP history,
удаление при живом writer и replay. Replay сравнивает session revision и hash
canonical prefix до и после чтения. Для обоих backend используются одинаковые
сценарии и утверждения о фактах исполнения.

Recovery измеряется отдельно от steady-state append. Redaction сохраняет JSON
schemas и удаляет credentials из metadata/arguments. Durability подтверждается
реальной записью и восстановлением после завершения worker.

Pinned upstream revision, подтверждённые срезы и ограничения реконструкции
собраны в [codex-baseline.md](codex-baseline.md) и module `UPSTREAM.md`.
Новый upstream output сначала классифицируется как parity change,
unsupported capability или намеренный divergence. Snapshot не обновляется
вслепую. Replay проверяет эквивалентность; качество и расход на живых задачах
проверяются отдельным eval по [roadmap](../product/roadmap.md).

Постоянные стенды, команды сборки и правила сравнения RSS/PSS, длинных историй,
process peers и запуска Desktop собраны в
[индексе performance](../../examples/performance/README.md).

Синтетические performance probes запускаются явно и не утверждают скорость
модели или полного turn: `scripts/test.py -p proteus-core --lib
projection_clone_benchmark -- --ignored --nocapture` измеряет подготовку
транзакций validation, `execution_state_benchmark` — прежние два полных чтения
против состояния прогретого writer. Одинаковые данные и correctness-проверки
обязательны; результаты времени не являются test assertions. В Modules
`rg-search --lib benchmark_single_parse_matches_double_parse_reference`
с теми же `--ignored --nocapture` сравнивает стадии разбора Unicode match frames
при полном равенстве DTO. Cold и warm HTTP чтения измеряются отдельно.

Сравнение локальных SQL read indexes вынесено в самостоятельный
[session-db benchmark](../../examples/performance/session-db/README.md):
фиксированные SQLite/Turso, одинаковые schema/data/durability, новые процессы
и bounded keyset pages. Он не входит в обычный Rust gate и не меняет canonical
выбранный canonical journal; его результаты не заменяют замеры HTTP и нативного первого кадра.

[Multi-agent benchmark](../../examples/performance/multi-agent/README.md)
сравнивает 1/5/10 настоящих process peers с локальной fake model: PSS, CPU,
запись, конкурентность, resident pool и replay каждого хода вне замера.

### Config, Tools И Transport

| Граница | Target / filter |
|---|---|
| TOML/JSON, includes, profiles | `proteus-core --test config_profiles`, `core::config`, `core::assembly` |
| Выбор context implementation | `proteus-reference-module --test context_profile_swap` |
| CLI dispatch до загрузки config | `proteus-core --test cli_dispatch` |
| Полноэкранный терминал, HTTP/SSE, очередь и восстановление TTY | [Проверка TUI](#проверка-tui) |
| MCP discovery/result mapping/cancel/restart | `proteus-core --test mcp_client` |
| ACP prompt/approval/cancel, model/mode selectors | `proteus-core --test acp_server`, `--lib app_server::acp` |
| HTTP адресация, очереди, SSE и cold reads | `proteus-core --lib app_server::http` |
| Live projections и client revisions | `app_server::events`, `app_server::turn_progress`, `proteus-client-common` |
| OAuth/Responses/Anthropic mapping и retries | `model-pack`; module targets `auth_commands`, `model_exports` |
| Terminal processes | `shell-tool`; модуль `codex_model_resume terminal::` |

Изменённые configs должны загружаться через текущий reader. При изменении
schema обновляются все tracked producers/consumers/examples. Для проверки
сборки без model request используйте `doctor`, `modules list` или `tools list`
на затронутом профиле. Его команды запуска должны разрешаться в готовые
бинарники выбранных модулей. Reference-модуль нужен только профилю, который его использует.

Tool проверяется по собственной semantics: input, safety, visibility,
allow/ask/deny, path, timeout/cancel или output limits — когда эта ветка
затронута. Process tool проходит `list`/`invoke`, а runtime-вызов — общий
`BoundTools -> ToolRegistry -> policy`. Workflow вызывает tools через host,
а не исполняет команды самостоятельно.

Fixtures используют локальные HTTP/stdio peers, без live credentials.
Runner явно собирает reference-модуль до Core tests; это не production dependency
Core на reference crates. Shell fixtures разбирают JSON-RPC id JSON-парсером,
не полагаясь на порядок ключей.

### Клиенты И Установка

Клиент использует собственный Cargo workspace и toolchain. При изменении
клиентского DTO в `proteus-contracts` проверьте затронутые операции Core и
клиента. Команды для локального теста, проверки расширений и проверки готовой
поставки приведены в [руководстве Desktop](https://github.com/Proteus-harness/Proteus-desktop/blob/main/BUILDING.md#запуск-и-проверки).
После проверенной правки исполняемого компонента обновите его в рабочей поставке
по правилам соответствующего репозитория.

- Изолированная проверка installer: `./scripts/install-smoke.sh`.
  Она сама собирает и устанавливает Core и самостоятельные process modules
  во временные каталоги (reference aggregate не поставляется),
  проверяет fake turn, внешний Python component и process peers. Отдельная
  предварительная установка для этого smoke не нужна.
  `sh scripts/install-smoke-env.sh` выполняет тот же сценарий с подставным
  внешним `PROTEUS_CONFIG_PATH` и проверяет, что его файл не изменился.
  Smoke снимает этот override и направляет `init` в явный временный config.
  Process fixtures привязаны к установленным executable из `current`:
  shell launchers требуют пользовательский env, который component fixture
  намеренно не наследует. Launchers проверяются отдельными CLI этапами smoke.

## Ordered Hook Evidence

`hook_runtime` проверяет реальные process hooks: изменение instructions и
результатов tools, pre-tool block, ошибки, отмену и сохранение записей.
Подготовка Codex/Python history проверяется существующими runtime targets.

DCP отложен: общий gate не устанавливает его npm dependencies и не запускает
его проверки. Node tests сохранены в `Proteus-modules/research/dcp`; прежние
Rust integration fixtures — в [examples/research/dcp](../../examples/research/dcp/README.md).

## Slash-команды

`proteus-core --lib app_server::http::tests::slash` проверяет общий каталог,
prompt expansion и настоящую process-команду: allow/deny approval, idle admission,
cancel и cold journal без Turn/model call.
User-only tool не попадает в model catalog и отклоняется model-request validation.

## Typed Hook Boundary

Отбор tools через `BeforeToolSelection` проверяется существующим
`module_swap::tool_selection`: реальные Rust/Python hooks, ordered narrowing,
metadata, запрещённое восстановление ранее скрытого tool и неизменность specs.
Standalone selection
проверяет отсутствие модели/conversation и общий policy/cancellation path.

Для `hook/v1` проверяются strict DTO/response validation, одинаковая authority
с общими model/tool callbacks по actionable phase, config order и отсутствие duplicate/unknown selection.
Boundary chain покрывает A→B/B→A, pre-effect failure, actual tool outcome
при post-effect failure, targeted cancellation и component restart. Config
builder roundtrip сохраняет order при изменении других slots. Изменение model
request/tool result проверяется через canonical journal; чтение истории не
применяет записанные transformed outcomes повторно.
`context_preparation_interop` проверяет model-aware Codex и model-free Python с
nullable request и detached attribution. Failed/unchanged preparation также
сохраняет hook trace и owner/parent tree дочерних операций без требования changed checkpoint. Объём production gate
для новой общей границы остаётся full workspace плюс `module_swap`.

## Замена модуля памяти в открытой сессии

Соберите Core и укажите каталог с тремя исполняемыми файлами из поставки
Modules — `proteus-session-storage-module`, `proteus-policy-pack-module` и
`proteus-memory-pack-module`. Из корня Core запустите проверку с Python 3.11
или новее.

```sh
python3 scripts/test_remember.py --proteus "${CARGO_TARGET_DIR:-target}/debug/proteus" \
  --modules /path/to/Proteus/bin
```

Для каждого транспорта, HTTP и stdio, сценарий открывает одну временную
сессию с отдельным профилем. В ней он отключает JSONL-память, подключает
тестовый процесс с тем же инструментом `remember_fact`, включает режим
планирования и возвращает исходную конфигурацию.

После каждого изменения проверяются каталог, `/help`, команда
`/remember fact …` и запрос `remember` с полями `kind` и `content`.
Команда возвращает текст, а прямой запрос сохраняет структуру и пробелы
исходного значения. Без инструмента команда скрыта, а в режиме планирования
видна, но обе формы вызова отклоняются. Сценарий сверяет записи в обоих
хранилищах, идентичность сессии и отсутствие ходов и запросов к модели.

## Проверка TUI

Из корня Core выполните

```sh
./scripts/test.py -p proteus-tui
./scripts/test.py -p proteus-core --test cli_dispatch
python3 scripts/test_tui.py --bin-dir /path/to/Proteus/bin
```

Для проверки отдельных сборок замените последнюю команду следующей.

```sh
python3 scripts/test_tui.py --proteus "${CARGO_TARGET_DIR:-target}/debug/proteus" \
  --modules /path/to/Proteus/bin --client /path/to/proteus-tui
```

Для PTY-проверки нужны Linux, Python 3, `tmux`, `proteus`, нативный
[`proteus-tui`](../guides/terminal.md) и собранные модули
`proteus-session-storage-module`, `proteus-context-pack-module` и
`proteus-coding-workflow-module`. Режим `--bin-dir` использует комплект из
одного каталога и игнорирует внешний `PROTEUS_TUI_CLIENT`. При раздельной
проверке можно задать эту переменную вместо `--client`.

Сценарий создаёт временные HOME, профили, проекты и сокеты tmux. В настоящем
PTY проверяются ввод и изменение размера окна, поток тестовой модели на Python,
явный отказ и разрешение одного вызова, выбор ответа, очередь, отмена,
модель и значение `reasoning.effort` в запросе к ней. Тест различает
уточнение и отложенную задачу после отмены. В двух проектах одного профиля
он проверяет переключатель «Все проекты» и каталог исполнения команды.
Повторный запуск проверяет продолжение по идентификатору, по папке и через
`-c`, навигацию по длинной истории и восстановление `stty` при выходе,
ошибке и SIGTERM.
Тем же бинарником проверяются разовая задача и построчный REPL. Достаточно
локальной связи через loopback, учётные записи и графическая сессия не нужны.

## Тестовые длинные чаты

Нужен `proteus-session-storage-module` в `PATH` или путь в
`PROTEUS_TEST_SESSION_STORAGE_MODULE`. Для установленного CLI можно указать
`export PROTEUS_TEST_SESSION_STORAGE_MODULE="$HOME/.proteus/current/bin/proteus-session-storage-module"`.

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
