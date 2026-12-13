# История в каждой из десяти сессий: память, запуск и работа peers

Стенд проверяет фиксированный физический корпус JSONL. Нужен отдельный тестовый процесс из Proteus-modules, собранный командой `cargo build -p proteus-reference-module --bin proteus-journal-fixture`. Штатное приложение использует Conversation.

Для журнала из нескольких записей передайте генератору `session_index_fixture`
параметр `--append-chunk-rows 128`. Без этого параметра он записывает исходную историю одним Append.

Стенд создаёт настоящие canonical journals через существующий typed
`session_index_fixture`. `--messages 5000 50000 --peers 10` означает **по 5 000
либо 50 000 сообщений в каждой из десяти сессий**, а не суммарно на всех.
Используются только синтетические данные и явные пути к готовым executables.
Python не запускает Cargo, inference внешнего provider или GUI.
Без дополнительных опций вся эта история остаётся активным контекстом модели.
Опция `--model-history-rows 100` задаёт другой сценарий: вся отображаемая
история сохраняется в journal, а активная model history содержит последние
100 исходных canonical сообщений после синтетической compaction.

Чтобы увидеть, **какой процесс занимал память на холодном пике**, после успешного
`resume-idle` выполните `python3 examples/performance/history-scale/launch_peaks.py КАТАЛОГ_КЕЙСА`.
Для первого и повторного запуска отчёт отдельно показывает выборку максимума
общего PSS, Core и session-storage. В каждой строке все три роли относятся
к **одной выборке**. Не складывайте максимумы разных строк. Это КиБ, без
Desktop и управляющего процесса; между замерами могут быть более высокие пики.

При диагностическом запуске одного peer добавьте `--trace-scopes`. Для каждого
отмеченного интервала Core результат содержит максимальный PSS из **полностью
попавших внутрь** обходов дерева. Пограничные обходы посчитаны отдельно и
не приписываются ни одной стороне. Нет наблюдения — нет числа. Для привязки
используются общие для хоста настенные часы, длительность обхода и запас на
наблюдавшиеся колебания часов; это не доказательство владения памятью или
причинности. Фоновая запись может пересекаться с другими операциями.
Для старой одиночной записи можно проверить трассу заново, старые многократные
прогоны без байтовых границ неоднозначны. Без флага старый отчёт не меняется.

Два режима измеряют разные границы:

- `resume-idle` — десять независимых настоящих Core HTTP backends. Каждый
  возобновляет свою seeded session, подтверждает `/health` и получает исходный
  session snapshot через SSE. Затем все десять остаются idle 10 секунд,
  завершаются и повторно запускаются на тех же путях с сохранёнными derived
  caches. Это измерение чтения/возобновления сессий; AgentControl здесь нет.
- `agent-control` — настоящий `AgentControlRuntime` с десятью отдельными roles,
  по одному процессу на роль, global parallel/idle cap 10. Выполняются
  spawn/wait и последующие ходы по полученным `task_id`, с fake model, настоящими
  `coding.codex_loop`, `codex_context`, policy и `read_file`. Количество peers
  можно уменьшить для smoke.

## ОЗУ через 5, 15 и 30 секунд простоя

Чтобы не спутать отложенное освобождение памяти с постоянным расходом,
в новом прогоне задайте `--idle-seconds 32 --interval 0.2`. После обычных
проверок прочитайте **один** завершённый случай, не запуская процессы повторно:

```sh
python3 examples/performance/history-scale/idle_timeline.py OUTPUT/messages-5000-peers-10-repeat-0
```

Из `samples.jsonl` для каждого возраста берётся первый замер с начала сканирования
на этой отметке или не позже чем через секунду после неё. Показаны точный возраст
от маркера наблюдателя и длительность сканирования. Нет маркера, нужной выборки,
полных данных или прогон короче — число не подставляется. Старые прогоны
на 10 с пригодны для отметки 5 с, не 15/30. `first` и `restart` не склеиваются.

Все величины в КиБ: фактический PSS всего дерева, в том числе управляющий
процесс, и PSS/число наблюдаемых процессов каждой группы **в той же выборке**.
В режиме `resume-idle` сюда входит Python-супервизор, в `agent-control` —
драйвер. Отсутствующие метрики ядра остаются null. Private и составляющие
PSS не складываются. Это headless-замеры в конкретные моменты, не пик,
не GUI и не время первого следующего хода. Для сравнения вариантов фиксируйте
корпус, число peers, модельный профиль, интервал и длительность.

## Подготовка executables

Из корня Proteus-core, вне измерения:

```sh
cargo build --locked --release -p proteus-core --bin proteus \
  --example session_index_fixture --example multiagent_perf
```

Reference module собирается отдельно в Proteus-modules. Пары `--binary` и
`--module` должны соответствовать сравниваемой сборке. Один и тот же готовый
`--driver` используется для before/after; он должен включать optional fixture
mode из `../multi-agent/driver.rs`. `--driver` требуется только для
`agent-control`; в `resume-idle` этот executable не запускается. Seeder можно
взять из одной из сравниваемых сборок: общие immutable fixtures создаются один
раз и затем используются в обоих вариантах.
Seeder сохраняет прежний CLI с четырьмя позиционными параметрами; новый
необязательный пятый параметр — число сообщений model history:
`session_index_fixture CONFIG_ROOT WORKSPACE 50000 4 100`. Сначала он записывает
все 50k сообщений, затем выполняет существующий `replace_history` с typed
`changed` compaction report и теми же IDs последних 100 сообщений/parts.
Модель суммаризации не вызывается, token estimates не выдумываются.

## Запуск

Лёгкие проверки без сборки Core и GUI:

```sh
python3 -m unittest discover -s examples/performance/common -p 'test_*.py' -v
python3 -m unittest discover -s examples/performance/history-scale -p 'test_*.py' -v
python3 examples/performance/history-scale/run.py --help
```

Сначала один диагностический повтор. Выберите новые абсолютные пути для
`--output` и `--fixtures`; существующий output не перезаписывается:

```sh
python3 examples/performance/history-scale/run.py \
  --mode resume-idle \
  --binary /absolute/before/bin/proteus \
  --storage /absolute/before/bin/proteus-journal-fixture \
  --module /absolute/before/bin/proteus-reference-module \
  --seeder /absolute/bin/session_index_fixture \
  --fixtures /absolute/performance/shared-history \
  --output /absolute/performance/before-idle \
  --messages 5000 50000 --peers 10 --repeats 1
```

Для after измените только binary/module и output; оставьте **те же** fixtures,
параметры и workspace. `--seed-base` — другое имя того же `--fixtures`.
Workspace находится внутри общей fixture directory и совпадает между A/B.
Без явного `--fixtures` используется `OUTPUT/fixtures`. Спецификация
существующих fixtures должна точно совпадать с messages/peers/text/payload;
для отдельного smoke с другими параметрами используйте другой путь.
По умолчанию `--repeats 3`; это последовательные повторы на прогретом кэше ОС.
`model_history_rows` также входит в спецификацию fixtures. Compacted и
uncompacted inputs нельзя смешивать: для включения опции выберите новый путь.
Старые fixtures без этого поля продолжают означать uncompacted history.

При ограничении диска можно явно добавить `--link-fixtures` **только для
resume-idle**. В этом режиме journal и blobs имеют hardlinks на общие
canonical inputs; metadata и derived caches остаются отдельными у каждой
копии. После запуска проверяются исходные SHA256 всех canonical файлов.
Любая запись в них делает случай неуспешным и означает, что общие fixtures
больше нельзя считать неизменными. Для активных ходов hardlinks запрещены.
Без этой опции применяется `cp --reflink=auto` с обычным копированием там, где
CoW недоступен. Стенд не удаляет и не подчищает evidence автоматически.

Активный сценарий с теми же размерами истории:

```sh
python3 examples/performance/history-scale/run.py \
  --mode agent-control \
  --binary /absolute/after/bin/proteus \
  --storage /absolute/after/bin/proteus-journal-fixture \
  --module /absolute/after/bin/proteus-reference-module \
  --seeder /absolute/bin/session_index_fixture \
  --driver /absolute/bin/multiagent_perf \
  --fixtures /absolute/performance/shared-history \
  --output /absolute/performance/after-active \
  --messages 5000 50000 --peers 10 --repeats 1 --rounds 3
```

Для первого функционального smoke: отдельные fixtures, `--messages 100`,
`--peers 1 --repeats 1 --rounds 1 --idle-seconds 1`. Полные 5k/50k измеряются
самостоятельно; smoke не доказывает их успешность.

Чтобы измерить активных peers с полной отображаемой историей 5k/50k и
ограниченным активным контекстом, используйте отдельные compacted fixtures:

```sh
python3 examples/performance/history-scale/run.py \
  --mode agent-control --model-history-rows 100 \
  --binary /absolute/after/bin/proteus \
  --storage /absolute/after/bin/proteus-journal-fixture \
  --module /absolute/after/bin/proteus-reference-module \
  --seeder /absolute/new/bin/session_index_fixture \
  --driver /absolute/bin/multiagent_perf \
  --fixtures /absolute/performance/shared-compacted-history \
  --output /absolute/performance/after-compacted-active \
  --messages 5000 50000 --peers 10 --repeats 1 --rounds 3
```

Здесь **50k — durable display history, 100 — начальная model history**, а не
50k сообщений в model input. Общий отчёт и каждая строка явно содержат
`history_mode` и `model_history_rows`; seed summaries хранят отдельные counts,
IDs и digests display/model corpora. Следующие turns закономерно расширяют
активную историю; дальнейшие автоматические compactions выключены.

Оба стенда Core принимают `--storage /absolute/bin/proteus-journal-fixture`.
По умолчанию берётся одноимённый JSONL-воркер рядом с `--binary`.
Путь проверяется до начала прогона; стенд записывает исходный SHA-256 файла.
Новые синтетические корпуса сохраняют SHA-256 и путь воркера, создавшего журнал.
У старого корпуса эти сведения могут отсутствовать. Можно повторно использовать
неизменный корпус для сравнения двух сборок с разными воркерами чтения.

Выбранный воркер входит в итог PSS/CPU/I/O при совпадении наблюдаемого пути
исполняемого файла с выбранным. Не сравнивайте
их со старыми итогами, исключавшими этот процесс: повторите оба прогона
с одним и тем же охватом измерения.

### Опубликован ли индекс к повторному запуску

Второй HTTP-процесс использует ту же папку, но это ещё не попадание в кэш.
Для синтетического JSONL в режиме `resume-idle` задайте `--restart-head observe`:
перед первым и повторным запуском, вне таймера открытия, проверяется HEAD
версии 2. Флаг `--restart-head require` дополнительно требует отсутствия HEAD
перед первым запуском и публикации HEAD для нужной истории **у каждого peer**
перед повторным. Неудачная попытка останется в отчёте. Сравнивайте A/B только
с одинаковыми длительностью простоя и режимом проверки: чтение заголовка
может прогреть его страницы в кэше ОС.

В `measurement.display_heads` только статус, номер peer и подтверждённые
числовые метаданные/хеш, без путей и текста. Проверяются формат, сессия,
снимок, ревизия, число строк и etag содержимого. Проверка рассчитана на
целочисленные значения синтетического стенда. Страницы переписки она не читает.
Наличие HEAD не доказывает использование кэша при открытии; отсутствие HEAD
не исключает другого способа восстановления. По файлу после двух запусков или
по старому отчёту без этой отметки состояние до рестарта определить нельзя.

При `--model-history-rows M` в режиме `resume-idle` строка о сжатии
завершает переписку. Поэтому для N исходных сообщений снимок и поле
`transcript.rows` содержат N + 1 строку, а `conversation.rows` и
`summary.message_count` сохраняют M. Стенд проверяет уведомление и сверяет
идентификаторы и текст предшествующих сообщений с исходной историей.

## Проверяемые границы и результаты

Readiness подтверждается session snapshot каждого процесса: точный session ID,
`history.before + transcript.len() == ROWS` и совпадение IDs/текста последних
50 seeded сообщений. Старый полный transcript и новый paged tail принимаются
при одинаковом общем числе сообщений. До/во время замера не запрашивается
полный `/history`. Сохраняются отдельные PID/starttime, время HTTP bind и
snapshot readiness каждого peer, а также время готовности всех десяти.
В `resume-idle` journal и исходные blobs должны остаться побайтно неизменными.
Сводки `/sessions.message_count` и `/conversation.messages` отражают активную
историю и не подтверждают сохранность всех UI rows после compaction.

Для AgentControl `launcher.py` — только benchmark exec adapter. Он принимает
ровно `--config CONFIG --cwd WORKSPACE --new-session server stdio`, проверяет
allowlist config→seed из manifest, заменяет единственный `--new-session` на
`--resume-session SEED` и вызывает `os.execv` настоящего Core. Protocol stdout
не перехватывается. Unit test проверяет сохранение PID при exec и отклонение
дублированных/добавленных flags. Production launch policy не меняется.

В активном режиме hooks/compactor выключены, чтобы seeded corpus не исчез
перед измерением. Opt-in compaction создаётся seeder заранее и сохраняется
как часть canonical fixture; runtime hooks не меняются.
`codex_context.max_context_bytes` ограничивает только
добавленные context chunks, а не историю. Fake model не является настоящим
provider с поддержкой такого context window: этот сценарий проверяет затраты
локального runtime на большую canonical history. Существующие transport frame
limits остаются штатными; большой случай может честно завершиться ошибкой
ещё до model/tool round trip. Такая ошибка сохраняется как **failed**, вся
серия получает failed и exit code 1. Успешный read-only запуск не подменяет
успех активного сценария.

После успешных активных ходов отдельный нетаймируемый verifier проверяет
неизменность исходного journal prefix и blobs, число/IDs/текст seeded сообщений
во всех model requests и checkpoints, отсутствие новых compactions, ожидаемые settled
turns, два fake model calls для каждого уникального завершённого хода и
фактическое пересечение ожиданий peers. JSONL читается по записи/blob, вне
измерения. Стенд не выполняет workflow повторно и не проверяет его детерминизм.

В compacted варианте каждый model request должен содержать все исходные
100 tail messages без изменений и не содержать старые compacted-away IDs.
До измерения HTTP preflight требует ровно N исходных строк и последнюю
системную строку «Контекст автоматически сжат» без ID. Она учитывается
в общем числе строк, но не сдвигает границу исходной истории: ID и текст
последней исходной страницы проверяются с `before=N`. Проверка начальной
страницы также сохраняется. Этап прогревает derived read caches. После активных ходов,
и с compaction, и без неё, свежий HTTP runtime сверяет `snapshot` и
`/history/page.total`: число видимых строк не ниже исходного, а первые и
последние страницы исходной истории совпадают. Эти probes выполняются вне sampled RAM/CPU интервала и сохраняют
свои результаты. Чтение HTTP не меняет journal (SHA-256 до и после
совпадает). Исходный journal prefix и blobs также остаются неизменными;
plain history replacement, сбрасывающий UI transcript, отвергается.

Каждый случай сохраняет configs, manifest, launcher/driver events, stderr,
gzip исходных SSE snapshots, `samples.jsonl`, `measurement.json`, verification,
результаты холодного открытия и `report.json`. Общий `invocation.json`
содержит аргументы, SHA256 executables/источников и allocator environment.
В `sources` входит фактический общий измеритель `common/proc_sampler.py`,
а тесты и офлайн-анализаторы не меняют отпечаток нагрузки. В режиме
`agent-control` записаны исходник и бинарник драйвера; в `resume-idle` драйвер
не используется. В старом отчёте без хэша общего измерителя его версию
подтверждайте отдельно. На ошибке остаются
partial samples, `failure.log` и failed report; следующие случаи выполняются
отдельно. Папка общих fixtures хранит исходные canonical файлы и seed summaries.

Память/CPU/IO снимает `../common/proc_sampler.py`. Основные показатели относятся
только к actual Core backends, reference modules и выбранным session-storage workers; Python supervisor/exec
adapter и Rust driver явно сгруппированы как controller и не входят в
`subject`. Если процесс из дерева исчез между перечислением и чтением его
памяти, проба сохраняется с ID и временем запуска пропущенного процесса.
Случай завершается ошибкой, кроме пропуска корневого процесса контроллера.
Полное дерево также сохранено. RSS повторно считает shared pages;
PSS+SwapPss делит их пропорционально. Отдельно есть SwapPss, private память,
sampled peaks, resident medians и CPU weighted mean по длительности интервалов
(100% — одно ядро). `VmHWM` разных процессов не складывается в пик дерева.

CPU median/peak, weighted mean и phase interval counters включают только
интервалы, целиком начинающиеся не раньше последней наблюдённой метки фазы
(`whole-observed-interval/v1`). Общая проверка используется и при записи subject
сводки, и при чтении raw full-tree samples в `../summarize.py`. В пики памяти
`subject` входят только пробы с учтёнными процессами. Нет пригодных интервалов: CPU равен `null`/`н/д`,
а не измеренному нулю. Суммы counters по пустому множеству остаются нулевыми,
поэтому читать их нужно вместе с `eligible_interval_samples` и
`observed_interval_seconds`, не как стоимость всей фазы.

`excluded_interval_samples`, `excluded_interval_seconds` и
`excluded_interval_counters` явно показывают исключённые наблюдения. Сумма
исключённых секунд не включает неизвестную длительность первой выборки и не
измеряет все ненаблюдённые промежутки. Raw samples и lifetime totals не
перезаписываются, работа из пересекающего интервала не теряется из них.
`phase_interval_policy` отмечает новую семантику. При сравнении старых данных
сохранённые subject phase aggregates показываются без перерасчёта с legacy
предупреждением; full-tree CPU из raw samples без точного начала интервала
показывается как `н/д`, при сохранении памяти. Это явная новая read-time
проекция, а не исправление опубликованных исторических результатов.

Первые запуски используют свежие копии canonical inputs, но кэш ОС не
очищается: это не cold boot и не измерение allocation count. Restart сохраняет
derived files именно своего случая. Sequential `/proc` scan не атомарен;
короткие пики, короткоживущие дети и финальные CPU/IO между последней выборкой
и exit могут быть пропущены. Измерение не доказывает поведение GUI, production
provider или качество ответов модели.

По умолчанию интервал — 200 мс, resident idle — 10 секунд на этап, timeout
случая — 600 секунд, предел subject PSS+SwapPss — 6 ГиБ. `--timeout`,
`--max-pss-mib`, `--interval`, `--idle-seconds`, `--rounds` задаются явно.
Timeout и memory limit сохраняют partial evidence и завершают только
наблюдённые собственные PID с совпадающим starttime; уничтожения по имени
процесса нет. HOME не переопределяется; служебные Proteus/XDG paths изолированы.

### Две одновременно открытые сессии, один живой Core (Linux)

`resume-idle --peers 2` запускает **два** Core. Для двух сессий на одном Core:
```sh
python3 examples/performance/history-scale/sse_detach_probe.py \
  --core /absolute/bin/proteus --storage /absolute/bin/proteus-journal-fixture \
  --reference /absolute/bin/proteus-reference-module --seeder /absolute/bin/session_index_fixture
```
Стенд сам создаёт две временные синтетические истории (100 и 120 сообщений).
Сначала подключена подписка A, затем A и B, затем соединение B закрывается,
пока A остаётся подключённой. B повторно подписывается **без** второго
`POST /resume`. Сверяются идентичность потока, окончательные страницы,
содержимое журнала и blobs. При первом HTTP resume допустим предварительный
хвост без курсора; он проверяется отдельно от полной страницы.

Отчёт включает SHA исполняемых файлов, число процессов и совпавших поколений
по ролям, медиану PSS дерева по пяти выборкам в каждой фазе. Учтены Core
и его дочерние процессы, не контроллер. Это короткий headless-прогон: закрыто
клиентское SSE-соединение, не вкладка Desktop и не серверный runtime. Проверка
не использует удаление сессий, не выполняет модельных ходов и не вызывает инструменты, не измеряет
длинный простой и не прогнозирует память для сотни чатов.

Чтобы проверить также Core с поддержкой `limit=100`, добавьте перед командой
`PROTEUS_BENCH_COMPARE_HISTORY_PAGES=1` (по умолчанию `0`). После всех замеров
стенд сравнит одну выдачу до 100 строк с одной или двумя выдачами до 50
на той же ревизии: от конца истории, перед стандартной страницей и при
`before=0`. Сверяются сами строки и порядок ID по журналу. Для старого Core
этот режим намеренно завершится ошибкой, а без него запросы останутся прежними.
В отчёте `snapshot_rows` показывает длину четырёх снимков SSE в порядке
подписки A/B/B/A, `history_page_comparisons` содержит результаты HTTP для
A и B. `strict_pages` по-прежнему считает только две стандартные страницы.
Число запросов здесь не измеряет скорость, память или размер блоков кэша.

## Локализация Пика Полного Журнала

Число сообщений не ограничивает объём journal: сохранённые model requests
могут многократно содержать одну большую историю. Для отдельного read-only
сценария есть `--seed-model-requests N --request-payload-kib K`. Новый typed
seeder добавляет N auxiliary request/response pairs после исходной истории.
Каждый request содержит неизменённую активную историю и ещё одно System
сообщение ровно K×1024 ASCII bytes. Exchange IDs уникальны; окончательная
canonical/display history не пополняется. Это проверка хранения и чтения
журнала, без вызова модели.

Размеры ограничены: N 0..128, K 0..8192 KiB, дополнительный payload до 1 GiB;
каждый сериализованный request также ограничен 64 MiB. Начинайте с 16×1024 KiB
и одного процесса, увеличивайте только после анализа первого результата.
Лимит N×K учитывает только дополнительное System сообщение. Повторённая
active history входит в каждый request сверх этого объёма: это не предел
общего размера journal или расхода RAM при seed validation.
Этот корпус разрешён только в `resume-idle`; активные turns используют
обычные fixtures и отдельный verifier. Спецификация, SHA и counts сохраняются,
совпадение payload и пар exchange проверяется независимо по journal/blob.
Обычные старые fixtures означают N=K=0.

В каждом результате `resume-idle` сохраняются `text_repeats`, `seed_model_requests`
и `request_payload_kib`. В `../summarize.py` они разделяют строки памяти и
готовности: одинаковая сумма N×K не означает одинаковый объём истории в журнале.
Добавка в КиБ относится к одному запросу, не ко всему журналу.
У прежних отчётов без этих полей стоит «н/д», не ноль. При нескольких
файлах на одной стороне сравнения такие данные группируются только внутри
своего файла. Для старой пары «до/после» проверьте параметры вручную.

Для внутренних фаз есть opt-in Cargo feature `memory-diagnostics`.
Изменение typed seeder требует сборки именно этого example; диагностические
метки требуют отдельного Core. Desktop, renderer extensions и runtime
modules для этого не собираются. Используйте готовый reference module:

```sh
CARGO_BUILD_JOBS=2 cargo build --locked --release -p proteus-core \
  --features memory-diagnostics --bin proteus --example session_index_fixture

python3 examples/performance/history-scale/run.py \
  --mode resume-idle --memory-trace \
  --binary /absolute/diagnostic/proteus \
  --storage /absolute/diagnostic/proteus-journal-fixture \
  --module /absolute/ready/proteus-reference-module \
  --seeder /absolute/diagnostic/session_index_fixture \
  --output /absolute/new-output --fixtures /absolute/new-fixtures \
  --messages 216 --peers 1 --repeats 1 --idle-seconds 3 --interval .05 \
  --seed-model-requests 16 --request-payload-kib 1024 --link-fixtures
```

`--memory-trace` задаёт `PROTEUS_MEMORY_TRACE=OUTPUT/memory-trace.jsonl` только
измеряемым runtime subprocesses. Создание seed и нетаймируемые verification,
HTTP probes получают environment без этой переменной. После каждого кейса runner проверяет
только дописанный этим кейсом диапазон JSONL: схему, PID наблюдавшихся Core,
а для HTTP готовность каждого процесса первого и повторного запуска. Если файл
не появился или доказательство неполно, кейс не проходит. В отчёт попадают
число записей, границы и SHA-256 диапазона, но не сырой trace. Сравнение
показывает диагностические и обычные прогоны отдельно; у старых отчётов
режим неизвестен. Без feature production runtime
вообще не компилирует logger или probe calls; runtime flags/wire не меняются.

JSONL содержит static phase, PID, scope/parent IDs, `wall_time_ns` для
сопоставления с samples, process-local monotonic `elapsed_us`, RSS/VmHWM и
`glibc_allocator_totals_proxy`: arena/uordblks/fordblks/hblkhd. Это общие totals
glibc, не профиль владельцев Rust objects; mmap учитывается отдельно hblkhd.
Нет содержимого сообщений, аргументов tools или путей сессий. Метки стоят
между полным чтением, validation, model-context/render, SQLite save, page
selection/drop и восстановлением/освобождением runtime history. У async
release отдельные point events; синхронные parent scopes не пересекают await.
Запись меток влияет на время и немного на allocation, поэтому trace нужен
для локализации фаз, а latency сравнивайте также без logger на том же binary.

Для проверки формы уже существующего журнала есть отдельный read-only
`clone_read.py`. Он создаёт приватную копию canonical `session.json`,
`journal.jsonl` и blobs, без derived SQLite/cache. Исходник не открывается
runtime на запись. Используется только текущий session/journal format;
старые форматы не преобразуются. Указанный в metadata workspace должен
существовать. Source spec храните локально с правами 0600 вне tracked files:

```json
{"source_session_dir":"/absolute/session/directory","source_identity":"opaque-label"}
```

```sh
python3 examples/performance/history-scale/clone_read.py \
  --source-spec /absolute/private-source.json \
  --binary /absolute/diagnostic/proteus \
  --storage /absolute/diagnostic/proteus-journal-fixture \
  --module /absolute/ready/proteus-reference-module \
  --output /absolute/new-private-output --memory-trace \
  --idle-seconds 2 --interval .05 --max-pss-mib 3072 --timeout 180
```

Первый запуск строит read model заново, restart сохраняет созданные derived
файлы; фактическое попадание в cache проверяйте по phase trace.
Оба работают с одним backend и synthetic profile без hooks/tools, модель
не вызывается. HTTP ограничен loopback health/events/shutdown. Snapshot
проверяется в памяти: session identity, counts, transcript digest и отсутствие
активного execution. В отчёте остаются hashes/counts, не текст сообщений.
SHA canonical файлов проверяется до/после чтения и у источника, и у копии.
Output имеет права 0700: внутри остаются сама копия и приватный stderr,
поэтому его нельзя публиковать целиком. Убедитесь, что source spec и output
исключены из Git. Установленный Core этот стенд не заменяет.

### Память сразу после завершения хода

В строках «Дерево AgentControl после хода» общего `summarize.py` один
завершённый раунд и период после освобождения владельца (`teardown`)
рассматриваются отдельно. Для каждого повтора берётся **одна** выборка с
наибольшим PSS всего дерева в этой фазе; память Core, модулей и контроллера
показана из неё же. Не складывайте отдельные пики групп. При неполном охвате
или отсутствии выборок этой фазы значение не показывается. Это headless-замер,
а не пик Desktop и не точный момент записи хода; для сравнения используйте
одинаковые корпус, число peers, раундов, компакцию и интервал опроса.
