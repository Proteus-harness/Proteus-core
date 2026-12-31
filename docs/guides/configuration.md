# Конфигурация агента

Начните с [готового профиля](../../configs/config.toml). При обычной установке
его копия находится в `~/.config/Proteus-harness/configs/config.toml`.
Для проверки своей копии укажите путь явно.

```sh
proteus --config /path/to/config.toml inspect plan
proteus --config /path/to/config.toml --cwd /path/to/project doctor
```

| Задача | Раздел |
|---|---|
| Выбрать агента | [Профили](#поведение-поставляемых-профилей), [поиск файла и include](#выбор-файла) |
| Подключить модель | [Именованные настройки](#именованные-настройки-моделей), [OpenCode Go](#opencode-go), [ChatGPT](#chatgpt-subscription-через-oauth), [проба без ключа](#пример-с-тестовой-моделью) |
| Настроить поведение | [Слоты](#выбор-behavior-modules), [процессы](#process-components-и-exports), [история](#хранение-сессий), [роли](#subagents) |
| Управлять доступом | [Инструменты](#tools), [MCP](#mcp), [разрешения](#policy-и-permissions), [ограничения Linux](#ограниченный-запуск-под-linux) |
| Сохранить изменения | [Конструктор настроек](#config-builder), [выбор модели в чате](#сохранение-выбора-модели-в-app-server) |

## Формат файла

Профили поддерживают TOML и JSON. Укажите `schema_version = 1` в начале
TOML, до первой таблицы. В JSON это поле корневого объекта с целым числом
`"schema_version": 1`. Пример начала профиля с именованной моделью приведён ниже.

```toml
schema_version = 1
model = "cheap"

[models.cheap]
provider = "opencode"
model = "deepseek-v4.1-flash"
effort = "high"
summary = true
stream = true
```

Ранние файлы без номера читаются как версия 1. Core проверяет каждый файл
до объединения настроек, включая файлы из `include`, части каталога и
`config-builder.toml`. Другой номер или неверный тип, например строка
`"1"`, приведёт к ошибке с путём к файлу. При сохранении конструктор
явно записывает номер в изменяемый файл.

Номер относится только к файлу. Во вложенной роли, в `AppConfig` и в запросе
HTTP к конструктору это поле не задают. Неизвестные поля профиля отклоняются.
См. [совместимость форматов](../compatibility.md).

## Самодостаточный конфиг агента

В [config.toml](../../configs/config.toml) собраны настройки моделей,
слотов, инструментов, разрешений, команд запуска и двух ролей: `explore`
для чтения и `editor` для правок. Дополнительные файлы профилей не нужны.
Инструкции роли задаёт `instructions.text`, базовые шаблоны поставляет
выбранный модуль. Состав агента определяют `modules` и `components`.
Поле `profile.name` служит именем.

На другой компьютер перенесите профиль вместе со сборкой, которая содержит
его модули. Настройте авторизацию отдельно. Внешний вид Desktop и привязки
окон к профилям хранятся [отдельно от агента](second-pc-bootstrap.md#оформление-desktop).

В `[[agent_control.roles]]` поле `config` принимает путь, имя профиля или
вложенную конфигурацию. Инструменты, политику, контекст и разрешения роли
задают независимо. Для примера см. `[agent_control.roles.config.modules]`
в [config.toml](../../configs/config.toml). Чтобы закрепить модель за встроенной
ролью, укажите `model = "cheap"` в `[agent_control.roles.config]`. Без явного
выбора результат зависит от [типа запуска роли](#именованные-настройки-моделей).

В профиле `codex` основной агент и его роли используют `codex_base_instructions`
и `codex_compact`. У `default` свои короткие инструкции и [рабочий контекст](#рабочий-контекст).
Роль `explore` сохраняет права только на чтение. Для coder с собственным worktree есть самостоятельный
`codex-task.config.toml`, использующий уже поддержанный `surface = "task"`.
В `default` параметр `agent_control.shared_editor` разрешает одного `editor` в общей
рабочей копии. Закрепляйте за ним отдельные файлы. Без явного выбора модели он
следует за текущей моделью и уровнем рассуждений родителя. У редактора Bash,
Code Mode и те же хуки рабочего контекста, но собственная память. У `explore` и
`editor` в поставляемом `config.toml` включено [наследование режима разрешений](#subagents).
Инструменты и правила задаются отдельно в секции роли, а не копируются при запуске.
Остальные роли для `spawn_agent` должны быть `parallel_safe` без worktree.
Дочерние роли по умолчанию не делегируют дальше (`surface = "none"`).

При загрузке внутренний reference роли указывает на ту же секцию исходного
файла: `config.toml#agent=/explore`. Имя роли кодируется как JSON pointer token
(`~0` для `~`, `~1` для `/`); несколько токенов выбирают вложенные роли. Такие
references создаёт loader; вручную перечислять их в самодостаточном конфиге
не нужно. Дочерние процессы читают свою секцию и следят за изменениями исходного
файла, без временных копий конфигурации. История остаётся в общем config store;
выбор модели и история правок конфигурации разделены по роли. Сохранение настроек
роли меняет её секцию, сохраняя родителя и соседей. Ошибки вложенных конфигов
проверяются уже при загрузке родителя. Inline-роли требуют одного исходного
файла, а не directory mode.

## Рабочий контекст

В `default` агент читает и меняет файлы через `exec_command` (Bash).
`write_stdin` продолжает запущенный процесс. Доступны Code Mode, навыки,
подключённые MCP, веб-запросы, вопросы пользователю и делегирование.
Проверки прав действуют и для команд внутри Code Mode.

В длинном чате агент выбирает, какие блоки убрать из следующих запросов.
Сообщения пользователя, незавершённые вызовы и последний ещё не прочитанный
результат остаются. Полная переписка сохраняется в журнале. Старая команда
с недоступным в этом сеансе терминалом может появиться в индексе с
`terminalUnavailable: true`. Это не означает, что команда завершилась успешно.

Для обычной работы читать счётчики не нужно. Хук передаёт модели ориентир
`target_tokens` (по умолчанию 100 000) из `[module_config.hook.working_context]`.
Это желаемый средний размер запроса, а не предел провайдера `max_input_tokens`.
Ориентир действует и при неизвестном окне. При наличии статистики хук
добавляет после группы завершённых вызовов вход и кэш предыдущего шага.
Если известен размер текущего окна, вход также показан как доля этого окна.
После завершения этапа агент сам решает, что ещё нужно для работы. Ждать
предупреждения не обязательно. При достаточном объёме старых блоков хук
может напомнить об этом с 120 000 токенов даже при высоком попадании в кэш.
Составные команды и вызовы Code Mode учитываются, даже если для них нельзя
оценить окупаемость очистки. Ориентир после сокращения — около 60 000,
но не ниже размера текста, который нельзя убрать. Не нужно сокращать
контекст ради самой цифры. Напоминания не запрещают вызовы и не редактируют
память. Перед сокращением запишите проверенный результат, полезные пути,
незавершённую работу и следующий шаг. Не исключайте единственное свидетельство
текущего результата, не сохранив ссылку на него.

- `$PROTEUS_CONTEXT/index.jsonl` содержит ID, тип, размер и начало каждого доступного блока.
  Чтобы оценить, сколько места освободится, смотрите на `visibleBytes`, а не на
  размер архива. Это число байтов, оставшихся в блоке после сокращения длинных
  выводов. Метка `keepRecent: true` рекомендует сохранить блок, но не отменяет
  явное исключение через `exclude`.
- `$PROTEUS_CONTEXT/meter.json` показывает оценку размера запроса, лимит окна и доступную статистику предыдущего вызова внутри хода.
- `$PROTEUS_MEMORY` указывает на `work/memory.json`. Поле `notes` хранит заметки чата, `exclude` содержит ID исключённых блоков. Удаление ID возвращает блок до следующего сжатия. Все остальные поля сохраняйте. Заменяйте файл атомарно через временный файл в том же каталоге.
- `/compact` запускает штатное сжатие. При заполнении 90% известного окна оно также срабатывает автоматически. После сжатия остаются заметки и текстовый архив. Из архива текст можно прочесть снова.

Исключённые блоки и доступная для архивации часть истории перед сжатием
попадают в `$PROTEUS_ARCHIVES/<сеанс>/archive/blocks/*.txt`. Новый чат
в том же каталоге может найти текст командой `rg -g '*.txt' 'фраза' "$PROTEUS_ARCHIVES"`.
Роль `explore` вызывает `search` с `scope = "archive"` и буквальным `query`.

Локальные файлы лежат в `$PROTEUS_HOME/working-context` или, без этой переменной,
в `~/.local/state/Proteus-harness/working-context`. Ключ проекта зависит от полного
пути к каталогу. Архив может содержать личные данные из вывода программ.
Храните его вместе с другими приватными данными. Удаление истории чата
само по себе не удаляет эти файлы.

## Поведение поставляемых профилей

| Профиль | Назначение | Подключение по умолчанию |
|---|---|---|
| [config.toml](../../configs/config.toml) | Bash, Code Mode, навыки, веб-запросы, рабочая память, `explore` и `editor` | ChatGPT, GPT-6.3 Astra. Доступен `cheap` через OpenCode Go |
| [codex](../../configs/codex.config.toml) | Цикл Codex с пятью основными инструментами и ролью `explore` | OpenCode Go |
| [codex-task](../../configs/codex-task.config.toml) | Делегирование задачи роли `coder` с отдельным Git worktree | OpenCode Go |
| [pi](../../configs/pi.config.toml) | Цикл Pi, четыре инструмента, подготовка инструкций и сжатие истории | OpenCode Go |
| [opencode](../../configs/opencode.config.toml) | Инструменты, инструкции, сжатие и продолжение задачи OpenCode | OpenCode Go |
| [codex-subscription](../../configs/codex-subscription.config.toml) | Цикл Codex с пятью основными инструментами | ChatGPT через OAuth |

Профили самостоятельны. Изменение основного агента не затрагивает остальные.
Для Go в них выбран набор `cheap`. Pi и OpenCode используют свои алгоритмы,
а Core отвечает за разрешения, порядок записи событий и подтверждение
контрольных точек. В этих двух профилях по умолчанию отключены сторонние
плагины, MCP и дочерние агенты.

Pi загружает SYSTEM/APPEND_SYSTEM через native resource loader с его правилами
приоритета; загрузка этих инструкций не активирует сторонние пакеты или extensions.
Для workflow и compactor явно выбран `catalog_provider = "opencode-go"`.
Поддерживаются native Pi model-info каталоги `opencode-go` и `openai-codex`:
неизвестная им модель отклоняется, даже если другой model adapter её предлагает.
Core доставляет steering на model boundary; native Pi переключение между
отдельными tools и весь follow-up lifecycle требуют дополнительного контракта.

При типизированном context-window overflow OpenCode применяет выбранный native
compactor и повторяет запрос после подтверждённого Core checkpoint. На один
model step допускается одно такое восстановление; отказ/отсутствие изменения,
неподтверждённый checkpoint и cancellation не запускают повтор. Уже принятые
tool effects сохраняются. Background jobs, remote provider compaction и весь
partial-assistant/session recovery lifecycle остаются отдельными границами.

## Именованные Настройки Моделей

Имя в `model` выбирает запись из `models`, например `cheap` в
[начале профиля](#формат-файла). Ключом может быть любая непустая строка.

`provider` — ID реализации model slot. Настройки её соединения и авторизации
остаются в `components` и `module_config.model`. Определение поддерживает
`reasoning_efforts`, а также `effort`, `summary`, `budget_tokens`; reasoning
можно записать вложенной таблицей, не дублируя те же поля на верхнем уровне.
Неподдержанные параметры и неизвестное имя ссылки вызывают ошибку. Нельзя
одновременно задавать `model` и `active_provider`, а также `models` и `providers`.

Встроенная роль видит именованные модели родителя. При совпадении имён
её локальное определение имеет приоритет. Вместе с каталогом доступны
привязки и `module_config.model`, но не права инструментов и остальные слоты.
Старый формат `providers` с явным выбором задаёт независимый каталог.

**Разговорная роль** (`execution = "session"`, по умолчанию). Для новой задачи
встроенная роль без своего выбора получает модель и настройки рассуждения
текущего хода родителя, включая временный выбор в чате. Явный выбор задают
либо в `role.model`, либо в `role.config.model`, но не в обоих местах.
У роли с внешним файлом без `role.model` действует её собственный профиль;
имя в `role.model` ищется в каталоге родителя.

При запуске такой роли через `spawn_agent` или `task` можно переопределить
`model` и `effort`. Имя набора может сменить адаптер, точный ID модели
использует выбранное подключение. Для внешнего профиля без `role.model`
переопределение `effort` требует указать и `model`. Проверка идёт до генерации;
неподдержанный `effort` не заменяется другим значением.

Новая сессия получает этот выбор даже при повторном использовании процесса.
Он не меняет профиль роли. При продолжении действует выбор сессии: передавать
`model` или `effort` вместе с `task_id` нельзя. Изменение подключения в профиле
может [сбросить выбор сессии](#сохранение-выбора-модели-в-app-server).

**[Workflow без чата](../architecture/subagents.md#роль-workflow-без-чата)**
(`execution = "workflow"`, только `surface = "task"`). Перед запуском Core
читает профиль роли. Без отдельного выбора встроенная роль берёт имя модели
из сохранённого профиля родителя, а не из текущего чата. Внешний профиль
самостоятелен. Такой `task` не принимает `model`, `effort` или `task_id`.

## Выбор файла

Без `--config` Core использует первое заданное значение из списка.
Порядок зависит от переменных окружения, а не от наличия файла.

1. `PROTEUS_CONFIG_PATH`
2. `$PROTEUS_CONFIG_HOME/configs/config.toml`
3. `$HOME/.config/Proteus-harness/configs/config.toml`
4. `$XDG_CONFIG_HOME/Proteus-harness/configs/config.toml`, если `HOME` не задана

`--config codex` ищет `codex.config.toml` рядом с основным файлом.
Значение с разделителем пути или расширением, например `./my.toml`,
используется как путь. Папку с именем `my` укажите как `./my`.

Каталог подходит для **одного** профиля, разбитого на части. Файлы
`.toml` и `.json` объединяются в лексикографическом порядке. Последним
применяется `config-builder.toml` с полной заменой `modules`,
`module_config` и `active_provider`, когда они в нём заданы. В репозитории
папка `configs/` содержит разные профили. Выберите один из них.

```toml
schema_version = 1
include = "../../configs/proteus.provider.example.toml"
```

`include` принимает строку или массив строк. Относительные пути считаются
от файла с этим полем. Сначала применяются включённые файлы слева направо,
потом текущий файл. Объекты объединяются рекурсивно, массивы и скалярные
значения заменяются целиком. Циклические ссылки отклоняются.

При сохранении обычного файла-обёртки с `include` Config Builder сохраняет
исходную форму унаследованного выбора (`model` или `active_provider`) независимо
от написания каталога. Несвязанный Save не закрепляет выбор локально;
переключение переопределяет тот же ключ. Включённые файлы и каталог не меняются.
Очистка унаследованного выбора и изменение его каталога из обёртки отклоняются
до записи: редактируйте источник-владелец. Локальный выбор над include без
выбранной модели, включая JSON `null`, можно очищать. Inline-роли, directory
overlay и локальные каталоги сохраняют свои правила. Эта проверка не создаёт
транзакционный snapshot одновременно изменяемых includes.

Общие [фрагменты](../../configs/fragments) применяются только через
`include`. Например, [тестовый профиль Linux](../../configs/fixtures/restricted.toml)
подключает отдельно модель, поведение и параметры запуска процессов.
Параметры `components` объединяются рекурсивно, поэтому можно добавить
экспорт, сохранив исходные команды запуска.

### OpenCode Go

В поставляемых профилях Go параметры подключения уже есть.
Для своей сборки можно использовать [фрагмент OpenCode Go](../../configs/fragments/opencode-go.toml).

Каталог моделей и точные варианты
effort предоставляет SDK OpenCode через `model.catalog.v1`; статический TOML
с записью каждой модели не нужен. Каталог обновляется по запросу с кешем на
пять минут и не выбирает workflow, context или policy. В самостоятельных
Go-профилях это уже описано внутри файла. Для отдельной сборки доступен overlay:

```toml
include = ["/путь/к/Proteus/share/configs/fragments/opencode-go.toml"]
active_provider = "opencode-go"

[providers.opencode-go]
model = "deepseek-v4.1-flash"
[providers.opencode-go.reasoning]
effort = "high"
```

При сборке вручную установите среду Node.js из Proteus-modules командой
`python3 workflow/opencode-runtime/install.py --prefix /путь/к/Proteus`.
Для авторизации подключите OpenCode Go в OpenCode 2. Адаптер читает
базу `$XDG_DATA_HOME/opencode/opencode.db` (обычно
`~/.local/share/opencode/opencode.db`). Если запись отсутствует, доступны
переменные окружения из каталога провайдера, разрешённые через
`env_allowlist`. Неподходящая сохранённая запись вызывает ошибку.
Поддерживаются ключи API, обновление OAuth здесь недоступно.

Явный `api_key` в `[module_config.model.opencode]` имеет приоритет над
базой и окружением. Он сохраняется в файле профиля. Не публикуйте такой
файл. При необходимости здесь же задаются `database_path`, `models_file`
и `models_url`. [Справка адаптера](https://github.com/Proteus-harness/Proteus-modules/blob/main/workflow/opencode-runtime/README.md).

Общий model overlay может подключаться и родителем, и дочерними profiles;
при этом роль продолжает владеть своими tools, permissions и instructions.

Пути `instructions.file` разрешаются относительно корневого файла profile,
а не вложенного include. Если личный wrapper включает поставляемый child
profile, его `prompts/` должен указывать на общую папку промптов поставки
либо содержать рабочие копии этих файлов. Сам `include` базу путей не меняет.

`~`, `$HOME` и `${HOME}` раскрываются в path fields.

## Тестовая сборка Restricted

[fixtures/restricted.toml](../../configs/fixtures/restricted.toml) проверяет
частичную OS-изоляцию выбранных components на Linux. Она хранится вместе
с тестовыми fixtures, используется в smoke-проверках и скрыта из
переключателя конфигов Desktop. Fixture сохраняет подписочную модель,
19 tools и исследовательскую роль через общие fragments.

Для запуска из checkout:

```bash
proteus --config /absolute/path/to/Proteus-core/configs/fixtures/restricted.toml doctor
```

Installer и portable поставляют fixture в `configs/fixtures/restricted.toml`.
При ручной проверке установленной копии передавайте её полный путь.

Нужны Linux, исполняемый `/usr/bin/bwrap` и разрешённые user namespaces.
Профиль явно разрешает чтение `/usr`, `/lib`, `/lib64` и `/bin`: все эти пути
должны существовать. На другой раскладке runtime измените grants в собственной
копии profile. Для reference search нужен ripgrep. Для поставляемых JS hook
adapters portable нужен системный Node.js 22.18+; DCP отложен и не поставляется.
Недоступный backend или неверный grant приводят
к ошибке запуска, без trusted fallback.

| Component / export | Прямой OS-доступ |
|---|---|
| `workflow/coding.codex_loop`, `policy/codex_policy`, `hook/codex_compact` | Только read-only runtime и файл executable; `cwd = "/usr"`, workspace не смонтирован |
| `context/codex_context`, `tool/rg_search`, `context_provider/rg_search` | Read-only runtime, executable и workspace |

Это шесть отдельных одноэкспортных процессов. У всех `network = false`,
нет `read_write` grants и передачи `HOME` через environment. Доступ к самому
executable задаёт `read_executable = true`; соседний каталог не открывается.
Разрешение workspace на чтение включает все данные внутри него.

Model credentials, пользовательские/plugin skills, запись файлов/patch/памяти,
`shell`, `exec_command`, `write_stdin`, LSP и peers сохраняют прежние доверенные
пути. У shell/exec остаётся собственная изоляция отдельной команды. Desktop extensions не ограничены
этим profile. Дочерние роли используют прежние child profiles, а не наследуют
OS-grants родителя автоматически.

OS-ограничения относятся к persistent process generation, а не к каждому
вызову. Workflow, policy и compact обращаются к данным и действиям через
разрешённые slot callbacks. Host policy по-прежнему может разрешить callback,
который читает данные или выполняет эффект за пределами прямых OS-grants worker.
Этот профиль не обещает изоляцию всего агента или скрытие данных callback-а
от его получателя. Общий контракт — [ниже](#ограниченный-запуск-под-linux).

## Личные Настройки В Checkout

`configs/` — поставляемые profiles, fragments и prompts для installer и
проверок. Рабочие копии с личными настройками можно хранить в игнорируемом
`.local/configs/`:

```bash
mkdir -p .local
cp -a configs .local/configs
PROTEUS_CONFIG_HOME="$PWD/.local" proteus --config codex
```

Копирование выполняется один раз в отсутствующий `.local/configs/`; затем
редактируются рабочие копии. `PROTEUS_CONFIG_HOME` сохраняет named resolution
и для child profiles. Для постоянного использования того же каталога из CLI
и приложения можно направить `~/.config/Proteus-harness/configs` на абсолютный путь
к `.local/configs/`. Прямая ссылка на tracked `configs/` превращает личные
правки в изменения исходников.

Installer сохраняет существующие named configs, но обновляет managed
`fragments/` и `prompts/`. Личные overrides задаются в named config или его
собственном include. Настройка сворачивания карточек tools хранится клиентом;
устаревшая секция `[web]` не принимается agent config.

## Пример С Тестовой Моделью

Для запуска без API-ключа используйте
[`proteus.example.toml`](../../examples/configs/proteus.example.toml). Он
подключает модель `fake` и хранилище чатов `conversation` через отдельные
модули. Инструмент `jsonl_memory` отвечает за память агента, а не за чаты.

В [тестовом примере](../../examples/configs/proteus.one-component.example.toml)
несколько слотов обслуживает один процесс. Для него отдельно соберите
`proteus-reference-module` и добавьте его в `PATH`: в штатную поставку он
не входит. Для чатов по-прежнему нужен отдельный `proteus-session-storage-module`.

Если не заданы ни `model`, ни `active_provider`, Core не создаёт адаптер модели.
Пустой или неизвестный идентификатор выбранной модели вызывает ошибку. Обращение workflow к отсутствующей модели
также даёт явную ошибку. Пример сборки без модели:
[`proteus.project-check.example.toml`](../../examples/configs/proteus.project-check.example.toml).
У неё ошибка тестов возвращается с выводом команды; для дополнительного
объяснения можно явно настроить provider и model export.

## Provider Profiles

`active_provider` выбирает key из `[providers]`:

```toml
active_provider = "anthropic"

[providers.anthropic]
provider = "anthropic"
model = "claude-sonnet-4-20250514"
stream = true

[providers.anthropic.reasoning]
effort = "high"
summary = true
budget_tokens = 8192

[module_config.model.anthropic]
implementation = "anthropic"
api_key_env = "ANTHROPIC_API_KEY"
base_url = "https://api.anthropic.com"
auth = "x-api-key"
api_version = "2023-06-01"

[components.reference-model]
command = "proteus-reference-module"
env_allowlist = ["HOME", "ANTHROPIC_API_KEY"]

[components.reference-model.exports.model.anthropic]
```

Reference-модуль экспортирует следующие model implementations:

- `fake`;
- `openai`;
- `openai_compatible`;
- `openai_codex` (ChatGPT subscription OAuth);
- `anthropic`.

Верхнеуровневый список `disabled_model_connections = ["backup"]` отключает
экспорты `model` по ID подключения, а не по имени пресета. Модели не попадают
в каталог, но параметры подключения и пресеты сохраняются. Сначала смените
модель чата, основную модель или модель роли, если они используют это подключение.
При открытии другого чата с отключённым подключением Core оставляет активной
модель профиля. Само открытие не меняет сохранённый выбор чата. Если выбрать
другую модель, старый выбор уже не вернётся при включении подключения.
В API `GET /config/model-connections` возвращает карту `id → enabled`,
`POST` с `{"id":"backup","enabled":false}` применяет изменение и возвращает
снимок настроек. Оба запроса адресуются сессии так же, как `/config/components`.

`providers.<name>.provider` — exact id model-export, не встроенный provider enum.
Reference `model-pack` требует `module_config.model.<id>.implementation`
(`fake`, `openai`, `openai_compatible`, `openai_codex`, `anthropic`). Id export произвольный:
два exports могут выбрать одну implementation с разными endpoint/settings.
Core этого ключа не интерпретирует.
Для каждого id нужен явный `[components.<component>.exports.model.<id>]`.
Несколько profiles могут использовать один export, меняя model/stream/reasoning;
разные endpoint, credentials или capabilities требуют разных exports.

`module_config.model.<id>` — opaque provider-owned object. Актуальные варианты
OpenAI/Anthropic shaping лучше брать из tracked configs, а не копировать по
памяти. Credentials можно читать из environment или JSON-файла:

```toml
[module_config.model.openai]
implementation = "openai"
api_key_file = "$HOME/.config/Proteus-harness/secrets/openai.json"
api_key_json_key = "openai_api_key"
base_url_file = "$HOME/.config/Proteus-harness/secrets/openai.json"
base_url_json_key = "base_url"
```

### ChatGPT Subscription Через OAuth

`openai_codex` обращается напрямую к Codex Responses backend с ChatGPT OAuth.
Workflow и исполнение tools остаются в Proteus. Установленный Codex CLI,
OpenCode или отдельный API proxy не требуются.

После `./install.sh`:

```bash
proteus-model-pack-module auth openai_codex login
proteus-model-pack-module auth openai_codex status
proteus --config codex-subscription
```

Для машины без callback в браузере:

```bash
proteus-model-pack-module auth openai_codex login --device-auth
```

Device-code login должен быть разрешён в настройках ChatGPT. Обычный вход
слушает `127.0.0.1:1455`, открывает браузер и проверяет PKCE/state. Если порт
занят другим login, команда завершается ошибкой. `--no-browser` печатает ссылку
без автоматического открытия. Вход ограничен 15 минутами, Ctrl+C отменяет его.

Credentials хранятся только у provider-а в
`$HOME/.config/Proteus-harness/secrets/chatgpt.json`. `login`, `status` и `logout`
принимают `--auth-file /absolute/path/chatgpt.json`; тот же путь необходимо
задать в `module_config.model.<id>.auth_file` у всех нужных profiles. Путь к
файлу можно настроить независимо от каталогов установки. Файлы Codex/OpenCode
не читаются и не импортируются. На Unix файл записывается атомарно с mode 0600;
отдельный OS lock сериализует login/logout/refresh между процессами. Refresh
token автоматически обновляется вместе с access token. `status` не раскрывает
токены и не запрашивает сетевой остаток allowance; `logout` удаляет локальную
сессию Proteus, не отзывает все сессии ChatGPT.

```bash
proteus-model-pack-module auth openai_codex logout
```

Вспомогательный `codex-subscription` использует `gpt-6.2-sol`.
Его дочерняя роль также обращается через подписку. Модель при
запуске задаётся в `providers.chatgpt.model`; доступные
модели и лимиты определяются аккаунтом. Фрагмент `fragments/openai-chatgpt.toml` задаёт explicit
model export, capabilities и консервативный порог контекста 200000 tokens.

Основной `config.toml` и reference `codex.config.toml` самостоятельны.
В обоих доступен OpenCode Go. Основной конфиг также содержит подключение
ChatGPT и инструмент `code_mode`; его состав настраивается независимо.
DCP отложен и
исключён из штатных профилей и поставки. Его исходники сохранены в
[Proteus-modules/research/dcp](https://github.com/Proteus-harness/Proteus-modules/tree/main/research/dcp).

`openai_codex` сам запрашивает `GET /backend-api/codex/models` с ChatGPT OAuth.
Интерфейс приложения показывает все возвращённые модели, включая entries с отметкой «скрытая»,
и только их `supported_reasoning_levels`, включая новые строковые значения.
Успешный каталог кэшируется в модуле на 5 минут; следующая загрузка настроек
после expiry запрашивает его снова. Параллельные загрузки объединяются.
Каталог не расходует inference tokens. При ошибке интерфейс показывает причину,
список не подменяется статическим или API-каталогом. Ошибка не мешает загрузке
остального `/config`; текущая модель остаётся видна. Доступность в каталоге не
означает гарантию квоты на каждый последующий запрос.

Сетевые ошибки каталога и квоты сохраняют первопричину транспорта без URL,
headers и тела ответа. Например, `proxy authorization required` (HTTP 407)
относится к авторизации прокси, а не к ChatGPT OAuth. Эти запросы используют
окружение model component: проверьте `components.<id>.env` и `env_allowlist`.
Личные `HTTPS_PROXY` / `https_proxy` overrides перекрывают окружение родителя;
для прямого подключения удалите overrides и не передавайте proxy-переменные
из родительского процесса.

Остаток подписки доступен через `GET /model/quota` и самостоятельную панель
«Лимиты модели». `openai_codex` читает `https://chatgpt.com/backend-api/wham/usage`
с текущей авторизацией Proteus: основную группу, дополнительные группы, реальные
длительности окон, время сброса и credits, если они предоставлены. Успешный
snapshot кэшируется 30 секунд с объединением параллельных запросов; общий deadline
30 секунд. После expiry ошибка не подменяется старым остатком. После 401 допускается
один refresh; 429 возвращается без повторов. Чтение не запускает inference.

Provider config:

```toml
[providers.chatgpt]
provider = "openai_codex"
model = "gpt-6.2-sol"
stream = true

[module_config.model.openai_codex]
implementation = "openai_codex"
auth_file = "$HOME/.config/Proteus-harness/secrets/chatgpt.json"

[components.reference-model]
command = "proteus-reference-module"
env_allowlist = ["HOME"]

[components.reference-model.exports.model.openai_codex]
```

По умолчанию используются `https://auth.openai.com` и
`https://chatgpt.com/backend-api/codex`. Явные `oauth_issuer` и `base_url` нужны
для тестовых/настроенных endpoints: допустимы HTTPS или loopback HTTP, без
credentials, query и fragment. `quota_url` отдельно задаёт полный endpoint квоты
с теми же ограничениями; по умолчанию это указанный выше `/wham/usage`, независимо
от `base_url`. Для локальных fixtures его задают явно. Provider не следует HTTP redirects.

Подписочный transport всегда SSE с `store=false`; `stream=false`, включая
внутренний complete, собирает ответ из одного SSE request без промежуточных
events. Поле `max_output_tokens` не отправляется, как в выбранном OpenCode;
оно не является provider-enforced output cap этого режима. Общие deadline и
cancellation продолжают действовать. API-key settings,
`stream_error_fallback=true` и `prompt_cache_retention` отклоняются.
HTTP 401 допускает один refresh и повтор запроса; 429 возвращает ошибку лимита
без повторов и без переключения на платный API. Расход идёт по подписочному
доступу/кредитам аккаунта, а не исчезает. Provenance и точные отличия:
[model-pack/UPSTREAM.md](https://github.com/Proteus-harness/Proteus-modules/blob/main/model/model-pack/UPSTREAM.md).

### OpenAI Responses Transport

OpenAI adapter по умолчанию использует согласованную HTTP-версию `reqwest`.
Если OpenAI-compatible proxy некорректно обслуживает Responses API через
HTTP/2, задайте `http1_only = true` в `module_config.model.<id>`. Это transport
compatibility switch конкретного provider profile, а не fallback workflow или
исключение для module id.

В OpenAI и OpenAI-compatible adapter `request_max_retries` задаёт число
HTTP-повторов после первой попытки: по умолчанию 4, `0` отключает повторы,
значения выше 100 ограничиваются 100, как в выбранном Codex. Ключ находится
в `module_config.model.<id>` и принимает только неотрицательное целое число.
Повторяются транспортные ошибки отправки и HTTP 5xx; HTTP 4xx, включая 429,
возвращаются сразу. Задержки начинаются с 200 мс и растут вдвое со случайным
множителем от 0,9 до 1,1. После исчерпания попыток сохраняется последняя ошибка
провайдера. Общий model deadline и cancellation охватывают запросы и задержки,
а не назначаются заново каждой попытке.

Повторы заканчиваются после успешных HTTP-заголовков: ошибки чтения/разбора
JSON body и уже открытого SSE stream не запускают эту политику повторно.
Диагностический `stream_error_fallback` остаётся отдельной явной настройкой;
поставляемая подписочная сборка её не включает.

Для SSE OpenAI и OpenAI-compatible adapter принимает
`module_config.model.<id>.stream_idle_timeout_ms`: неотрицательное целое число,
по умолчанию `300000` (5 минут), как в закреплённом Codex. Это ожидание следующего
целого SSE-события после успешных HTTP-заголовков. Полученное событие, даже
игнорируемое adapter-ом, запускает новый интервал; отдельные байты, незаконченный
event и комментарии keep-alive его не продлевают. Время обработки события и
ожидание downstream consumer не входят в этот интервал. `0` задаёт нулевое
ожидание, а не отключает таймер. Non-stream JSON и ожидание HTTP-заголовков
этой настройкой не ограничиваются. Общий model deadline и cancellation
по-прежнему могут остановить запрос раньше.

При idle timeout adapter возвращает `StreamDisconnected` с сообщением
`idle timeout waiting for SSE` и закрывает поток. Это не HTTP retry и не
переход к non-stream запросу: дальнейшее восстановление выбирает workflow.

У `coding.codex_loop` есть отдельный `stream_max_retries` в
`module_config.workflow."coding.codex_loop"`.
По умолчанию это 5 повторов после первой попытки; `0` отключает их, значения
выше 100 ограничиваются 100. Принимается только неотрицательное целое число.
Workflow повторяет `ModelFailureKind::StreamDisconnected` и `Retryable`.
Первая причина обозначает обрыв установленного SSE, idle timeout или EOF без
terminal event. Вторая — временный сбой провайдера, включая retryable
`response.failed` и HTTP 500 после исчерпания внутренних HTTP attempts. Каждый
повтор получает завершённые assistant messages и прежние tool results;
checkpoint сохраняет их до backoff. Задержка начинается с 200 мс, удваивается
со случайным множителем 0,9–1,1 и прерывается отменой. Если `Retryable` содержит
`retry_delay_ms`, используется указанная провайдером задержка. Успешный model response
завершает этот бюджет; следующий model round получает новый. Завершённый item
оборванного потока не обнуляет счётчик. `Other`, ошибки canonical данных,
отмена и общий model deadline не запускают этот retry. Каждый вызов модели
имеет свой model deadline, а общий workflow deadline охватывает все попытки.

Environment читается внутри модуля: нужные переменные (`HOME`, API key,
proxy variables) явно перечисляются в `env_allowlist` component. Это относится
и к `$HOME` в путях JSON secrets. Core не читает credential и не знает схему
настроек провайдера. Reference modules разрешают ключ при первом запросе;
`doctor` проверяет selection, handshake и descriptor, но не доступность ключа
и не соединение с API. Не храните secret literal в tracked config.

Для implementations без discovery варианты reasoning задаются
`providers.<name>.reasoning_efforts` явно. Настроенный default effort остаётся
доступен в меню после отключения reasoning или выбора другого уровня.
Если model export поддерживает
`catalog`, меню использует его модели и effort выбранной модели; список
конфига не дополняет live catalog. Core не выводит effort из имени модели
или endpoint. `/model` и stdio `set_model` возвращают выбранную модель вместе
с актуальным `config`; приложение применяет модель и effort одновременно. При смене
модели поддерживаемый effort сохраняется, иначе выбирается default из каталога.
Неизвестные модель или effort отклоняются. Явный effort `none` сохраняется в
model request как `none`, отключая summary/budget; он показывается в live меню
только если входит в supported efforts.
Anthropic adapter передаёт это отключение отсутствием `thinking` и
`output_config.effort`, сохраняя прежнюю семантику своего endpoint.

### Сохранение Выбора Модели В App-server

Выбор модели, включение рассуждений и effort через app-server сохраняются
отдельно от общего профиля. Metadata key `model-selection.json` выбранного
storage service восстанавливает выбор чата, а
`<config store>/model-selections/<hash>.json` хранит последний
выбор для новых чатов того же канонического пути профиля, имени профиля и
provider alias. Новый чат фиксирует унаследованный выбор в своих metadata;
последующее изменение в соседнем чате его не заменяет. Старый чат без
сохранённого выбора использует baseline профиля.
При отсутствии file-backed профиля или SessionStore эти операции остаются
только runtime overrides.

Каждое сохранённое значение ограничено 16 KiB и содержит версию, модель,
рассуждения и hash привязки. Чтение выбора использует metadata API storage.
JSONL backend импортирует прежний отдельный файл при первом обращении.
Привязка учитывает baseline модели/рассуждений и относящиеся к выбранному
model export настройки component и module config. Их изменение отменяет
старую привязку; правка несвязанного раздела профиля сама по себе её не меняет.
Учётные данные и config целиком в эти файлы не копируются.

При изменении привязки reload применяет модель и reasoning нового baseline —
так же, как холодное открытие отклоняет устаревшую запись выбора. Несвязанные
изменения профиля сохраняют пользовательский выбор. Scoped-конфигурации
дочерних задач проверяются по своей отдельной привязке; сессии без config path
сохраняют прежние правила in-memory reload.

Явный новый выбор проходит обычную проверку доступных модели и effort.
Восстановление ранее сохранённого выбора с совпадающей привязкой не запрашивает
сетевой каталог повторно: оно не требует доступности API при открытии чата.
Это не подтверждение того, что провайдер продолжает обслуживать модель.
Неподдерживаемая версия, некорректный JSON и превышение лимита дают ошибку;
несовпадение привязки возвращает к baseline.

Перед публикацией нового runtime записываются оба файла. Каждый заменяется
атомарно; обычная ошибка записи общего default вызывает откат файла чата.
Отмена HTTP caller не обрывает уже принятую операцию persistence/publication.
Два файла не образуют единую crash-atomic транзакцию: аварийное завершение
между заменами может оставить выбор чата новее default для новых чатов.
Хранится один заменяемый default на профиль/provider alias, без нового файла
на каждую правку конфигурации.

### Генерация Codex-профиля

`proteus init codex` создаёт top-level `config.toml`, parent/peer fragments,
prompts и named child configs `codex-explore.config.toml` /
`codex-coder.config.toml`. Это самостоятельный генератор конфигурации с выбранным
provider example, а не установка подписочного `codex`. Provider example
явно встраивается как в parent, так и в оба child config. Созданные child configs
независимы от одноимённых поставляемых подписочных profiles.
Явные поставляемые подписочные примеры и их named peers используют ChatGPT
OAuth и `gpt-6.2-sol`. В `default` выбрана `gpt-6.3-astra`.
В generated runtime роли ссылаются на абсолютные пути созданных рядом
child profiles; запуск parent по явному пути не подхватывает одноимённый
профиль из глобального config home.

## Выбор Behavior Modules

`[modules]` выбирает реализации storage и behavior slots. Ordered hooks
задаются отдельным списком.

```toml
[modules]
session_storage = "conversation"
workflow = "coding.single_loop"
context = "repo_aware"
policy = "ask_write"
hooks = ["tool_selection.dynamic", "codex_compact"]
```

Каждый выбранный id должен иметь exact component export. Model выбирается
через provider profile и потому не находится в `[modules]`; root-owned
`AgentControl` настраивается отдельно в `[agent_control]` и behavior slot-ом
не является.

Поле можно опустить. Отсутствие означает structural host behavior, а не
автоматический выбор какого-либо reference module. Для обычных behavior slots
специальных ids `none`, `default`, `process`, `text` и `all_visible` нет;
отсутствующий slot остаётся отсутствующим без compatibility fallback.

## Хранение Сессий

Штатный модуль сохраняет чаты в Conversation. Выберите в профиле его
единственный экспорт и укажите команду запуска модуля.

```toml
[modules]
session_storage = "conversation"

[components.session-storage]
command = "proteus-session-storage-module"
transport.max_frame_bytes = 134217728

[components.session-storage.exports.session_storage.conversation]
```

Если в файле уже есть `[modules]`, добавьте в неё строку `session_storage` без повторного заголовка. Worker должен быть
доступен в `PATH` или указан абсолютным путём. Повышенный frame budget позволяет
прочитать целиком большие ранее сохранённые records и blobs. Остальные
components сохраняют собственные бюджеты. По умолчанию экспорт использует
пустой объект `module_config`.

Данные чата находятся в `.conversation`. Журналы старых чатов
`journal.jsonl` и `journal.sqlite` не открываются и не конвертируются.
При обновлении своего профиля замените имя экспорта и выбор в
`modules.session_storage` на `conversation`. Удалите настройки формата
из `module_config.session_storage`. Сохранение памяти и отчётов
самостоятельных операций настраивается отдельно.

Без `modules.session_storage` runtime работает с историей в памяти. Для нового
persistent SessionStore также нужен file-backed config. Операции открытия
сохранённой сессии, catalog, doctor и replay используют выбранный service.

Уже созданный runtime удерживает свой storage service. Изменение его selection,
launch descriptor или module config требует открытия нового runtime. HTTP server
сохраняет ту же привязку для своего каталога сессий и требует перезапуска после
её изменения. Настройки модели и tools продолжают применяться через обычный
reload при прежней storage-привязке.

## Process Components И Exports

### Временное отключение компонента

В Desktop на странице «Модули» переключатель отключает весь процессный
компонент, а не только один его инструмент. Список `disabled_components`
в профиле хранит идентификаторы отключённых компонентов и, для инструментов
без явного владельца, их имена в `unbound_tools`. Core не запускает такой
компонент для обнаружения инструментов и не подключает его инструменты,
хуки и источники контекста. Объявление, настройки и выбор инструментов и
хуков сохраняются для повторного включения.

`GET /config/components?session_dir=…` возвращает объект `id → bool` только
для переключаемых компонентов. `POST` по тому же адресу с телом
`{"id":"codex-auto-review","enabled":false}` сразу сохраняет изменение
и возвращает обновлённый снимок конструктора. Обязательные зависимости
(в том числе выбранные политика, хранилище и workflow), модели и отдельные
службы этим способом отключать нельзя.

### Настройки Codex Context И Preparation Hook

Reference context implementations `simple`, `repo_aware` и `codex_context`
отвергают неизвестные поля в своём `module_config.context.<id>` при
инициализации модуля. В `repo_aware` и `codex_context` нулевой `memory_limit`
исключает результаты памяти, а `max_search_results = 0` отключает
предварительный поиск.

Автоматическое чтение требует явных `search_provider` / `memory_provider` —
ids объявленных context provider exports. Без id соответствующее чтение
отключено; простого включения tool недостаточно. В packaged profiles поиск
привязан к `rg_search`, а автоматическая память включается только там, где
явно задан `memory_provider`. Provider получает structured query в opaque
metadata, host-owned attribution/settings и cancellation текущей execution.
Context builder не вызывает tools и не получает права записи памяти.

`module_config.context.codex_context.project_doc_max_bytes` по умолчанию равен
`32768`: это общий бюджет исходных байтов проектных инструкций от корня до cwd.
В каждом каталоге выбирается первый непустой `AGENTS.override.md` или `AGENTS.md`;
следующий каталог получает оставшийся бюджет. Один файл может занять все 32 КиБ.
Это отдельная настройка от `max_bytes_per_file` для прочих файлов и
`max_context_bytes` для всего context bundle. Обёртки инструкций добавляются
после чтения; текст сохраняется на границе UTF-8.

В `repo_aware` и `codex_context` загруженные project instructions занимают
`max_context_bytes` первыми; score поиска или памяти не может вытеснить правила.
Остальные chunks выбираются по score и возвращаются в исходном порядке.
Если весь загруженный текст инструкций с обёртками не помещается, context build
завершается явной ошибкой. Уменьшайте исходный `project_doc_max_bytes` либо
увеличивайте общий бюджет, вместо незаметного удаления AGENTS.md.

Hook `codex_compact` по умолчанию запускается при достижении 90% известного
сырого окна модели. `module_config.hook.codex_compact.trigger_tokens` задаёт
абсолютный порог, ограниченный теми же 90%. Если окно неизвестно и явного порога
нет, автоматическое сжатие не запускается. `trigger_fraction` и прежние
environment overrides удалены; старые/неизвестные module-config keys отвергаются.
Summary использует текущую модель и её инструкции/reasoning/cache, без tools
и отдельного лимита 4000 токенов. Срез совместимости и ограничения описаны в
[codex-baseline.md](../development/codex-baseline.md).

Как в pinned Codex, replacement сохраняет только текст исторических user
сообщений: старые изображения удаляются из рабочего контекста. Исходные image
refs и файлы остаются в journal/store. Текущий ввод при pre-turn compaction
добавляется после сжатия и сохраняет свои изображения.

`module_config.hook.codex_compact.stream_max_retries` задаёт число повторов summary
после первой попытки: по умолчанию `5`, `0` отключает повторы, значения выше
`100` ограничиваются сотней, как в выбранном Codex. Это отдельная настройка
hook; она не наследует retry budget workflow или HTTP provider. Для
сравнения одной сборки задавайте одинаковый stream budget явно. При переполнении
контекста hook сокращает историю и сбрасывает счётчик повторов; переполнение
запроса из одного summary prompt, отмена и session budget завершаются сразу.

Без export override hook наследует общий `runtime.workflow_timeout_ms`:
внутренние model/tool calls и повторные попытки расходуют оставшийся бюджет turn.
`runtime.model_timeout_ms` ограничивает отдельный model call. Protocol deadline
hook имеет запас 1000 мс для settlement внешнего timeout; общий лимит turn
от этого не увеличивается. `components.<id>.exports.hook.<module>.timeout_ms`
может явно ограничить всю compaction сильнее. При `workflow_timeout_ms = 0`
hook использует явный положительный export timeout либо общий protocol
default 30000 мс. Эти правила одинаковы для всех hook implementations.

### Объявление Exports

```toml
[components.python-search]
command = "python3"
args = ["examples/modules/search-process/search.py"]
cwd = "."
env_allowlist = ["SEARCH_TOKEN"]
env = { SEARCH_MODE = "local" }
handshake_timeout_ms = 30000
description = "Python ripgrep example"

[components.python-search.exports.tool.python_rg]
timeout_ms = 60000
description = "Python ripgrep export"

[components.python-search.exports.context_provider.python_rg]
timeout_ms = 60000
```

Поля component:

| Key | Значение |
|---|---|
| `command` | executable, обязательно |
| `args` | argv после executable |
| `cwd` | absolute или relative к workspace |
| `env_allowlist` | parent env names, разрешённые child process |
| `env` | scoped literal env; перекрывает allowlist |
| `handshake_timeout_ms` | единый initialize timeout: подготовка, запись и ответ |
| `release_when_idle` | разрешает завершить процесс компонента сразу при восстановлении сохранённого чата через HTTP, через 15 секунд простоя после работы или после ответа дочернего stdio Core. При следующем вызове процесс запускается заново. По умолчанию выключено |
| `http_model_idle_ms` | разрешает выгружать процесс модели в HTTP-сессии. После хода процесс сохраняется указанное число миллисекунд, минимум 15 секунд. Если с открытия не было хода или команды, достаточно 15 секунд. Значение — целое число от 1 до 4294967295. Совместимо только с экспортами `model`, без `release_when_idle = true`. По умолчанию выключено |
| `http_model_warm_limit` | сколько простаивающих экземпляров модели сохранять после работы на одно подключение в проекте. Целое число от 1 до 65535, требует `http_model_idle_ms`. Без поля каждый чат сохраняет свой процесс до собственного срока |
| `release_after_discovery` | разрешает завершить процесс пакета инструментов после получения списка при сборке сессии. Первый вызов запускает его заново. После первого рабочего вызова процесс сохраняет состояние между ходами. Применимо только к компонентам со слотом `tool`; по умолчанию выключено. Для пакетов инструментов с `release_when_idle` такое освобождение уже включено |
| `transport.max_frame_bytes` | предел кадра в байтах от 1 до 134217728. По умолчанию 64 МиБ для компонентов модели и 8 МиБ для остальных |
| `description` | fallback observability text для exports |
| `exports.<slot>.<module_id>` | непустая exact export map, обязательно |
| `sandbox` | strict launch policy; без поля используется `mode = "trusted"` |

#### Выгрузка модели в уже установленном профиле

Сначала обновите Core на всех машинах, где используется этот профиль. Старые
версии отклоняют неизвестные параметры. Перед откатом уберите строки,
которых нет в целевой версии. Обновление бинарника без правки профиля
сохраняет прежнее поведение.

В существующей секции компонента с командой `proteus-model-pack-module`
перед первой таблицей `exports` укажите (не дублируйте уже заданные поля):

```toml
http_model_idle_ms = 300000
http_model_warm_limit = 1
```

В штатном `config.toml` это секции `[components.reference-model]` и
`[components.opencode-model]`, в `codex-subscription.config.toml` только
`[components.reference-model]`. Сохраните существующие параметры подключения
и `env_allowlist`. Для других модулей включайте выгрузку только если они
поддерживают продолжение чата после перезапуска процесса.

Лимит относится к резерву **после** 15 секунд непрерывного простоя, а не
к числу параллельных запросов. Например, отправьте сообщения в пяти чатах
одного проекта через одно подключение. Пока все получают ответы, у каждого
есть свой процесс. После перехода всех пяти в простой при лимите `1` до
пяти минут сохраняется процесс чата, в котором последним завершился ход
или команда. Возврат в другой чат запускает для него отдельный процесс.
Чтобы оставлять два процесса в резерве, задайте `2`. Удалите только
`http_model_warm_limit`, чтобы вернуть независимые таймеры.

Проверить настройку можно по процессам `proteus-model-pack-module`. Откройте
сохранённый чат без отправки сообщений и переключитесь на другой чат. Через
15 секунд простоя первый процесс может завершиться. После отправки сообщения
проверяйте через пять минут простоя. Новый ход продлевает срок хранения
соединения. Запросы каталога и квоты дают процессу ещё 15 секунд
простоя, сохраняя прежнее время последнего хода. При следующем обращении Core
заново запускает процесс. На первый ответ после паузы может потребоваться
дополнительное время для подключения. История, выбранная модель и настройки
рассуждения сохраняются. Параметр не меняет время жизни дочернего stdio Core.

Поля export:

| Key | Значение |
|---|---|
| `timeout_ms` | invocation timeout override только этого export |
| `description` | observability text только этого export |

Environment процесса очищается. Process host сохраняет минимальный `PATH`,
затем применяет allowlist и literal env. Один component запускается один раз
на canonical workspace; все его exports делят child lifecycle и restart.
Launch config не принимает вложенный module `config`.

Для component, которому нужны большие записи, бюджет задаётся явно:

```toml
[components.session-storage.transport]
max_frame_bytes = 134217728
```

Лимит общий для всех экспортов компонента и обоих направлений обмена.
Для компонента с экспортом `model` Core допускает до 64 МиБ при отсутствии
настройки транспорта. В штатных профилях Codex и основном профиле у Workflow
и подготовки контекста задано 128 МиБ: они получают историю до отбора сообщений
для модели. Этот лимит действует и для обратных вызовов Workflow. Явное
значение имеет приоритет. Память выделяется по мере поступления данных.

Если Core и модуль согласовали `proteus/history_chunks_v1`, большая история
передаётся частями в обоих направлениях. `max_frame_bytes` ограничивает
каждый кадр. Общий предел отдельной передачи — 512 МиБ. Для старых модулей
запрос или ответ должен целиком помещаться в кадр.

Если запрос превышает лимит до отправки, Core сообщает размер и предел.
Остальные запросы продолжают работать. При получении слишком большого
ответа Core закрывает соединение с модулем.

До `initialize` host передаёт согласованный предел в служебной переменной
`PROTEUS_MODULE_MAX_FRAME_BYTES`. Её нельзя задавать через `components.*.env`:
источник настройки — `transport.max_frame_bytes`. Rust SDK читает её в `run`,
ограничивает чтение stdin и проверяет размер ответа до записи stdout. При
встраивании SDK `serve` использует обычный предел; `serve_with_transport`
принимает явный бюджет. Worker на другом SDK/языке должен самостоятельно
применять переданный предел; настройка host не увеличивает его внутренний лимит.

Module-owned config:

```toml
[module_config.context.repo_aware]
search_provider = "python_rg"
max_search_results = 50
```

Core требует object, но не интерпретирует его поля. Object соответствующего
export передаётся в component initialize.

Ошибки без compatibility fallback:

- selected id не зарегистрирован;
- duplicate `slot/module_id` внутри или между components;
- unsupported process slot;
- пустые component id/export identity/command;
- component без exports;
- zero timeout;
- unknown component/export field;
- non-object module config;
- handshake component id или exact export-set mismatch.

Один процесс может обслуживать несколько слотов, но их права не складываются:
Core проверяет обратные вызовы по активному экспорту. Допустимы параллельные
и вложенные вызовы одного компонента. Цепочку вызовов, глубину, количество
и сроки контролирует Core во время работы, а не загрузчик профиля.
[Как устроен обмен с процессом](../architecture/process-module-architecture.md).

Отдельный runnable пример с workflow, context, preparation hook и capabilities в
одном component — `examples/configs/proteus.one-component.example.toml`.
Это evidence topology, а не новый default: несколько components по-прежнему
нужны, когда владелец хочет разные failure domains.

Model-optional control-flow проверяет отдельный runnable профиль
`examples/configs/proteus.project-check.example.toml`. Он выбирает
`coding.project_check`, `ask_write` и только `git_status`, `list_dir`, `shell`;
запуск test command проходит явный approval.
Активный provider для `AppConfig` необязателен: пример выполняется без
модели на success/unsupported/blocked ветках. Для содержательного объяснения
failed test можно явно выбрать обычный provider; вызов отсутствующей модели
завершится явной ошибкой, скрытый fake adapter не создаётся.

### Ограниченный Запуск Под Linux

`components.<id>.sandbox` задаёт OS-права всего процесса component, отдельно
от protocol authority его export. Stdio MCP принимает ту же launch policy в
`tools.mcp_servers[].sandbox`; пример — в [разделе MCP](#mcp).
Это strict tagged object:

- `{ mode = "trusted" }` — запуск с OS-правами пользователя; это же поведение
  при отсутствии `sandbox`. Поля `read_only`, `read_write`, `network` и
  `read_executable` в этом варианте запрещены.
- `{ mode = "restricted", read_only = [...], read_write = [...], network = false, read_executable = false }`
  — явный запуск через `/usr/bin/bwrap` под Linux. Массивы путей по умолчанию
  пусты, `network` и `read_executable` по умолчанию `false`. Для component
  допустим ровно один configured export;
  второй export — ошибка config validation, даже если он не выбран в профиле.

Пример блока component для запуска из workspace, равного checkout Proteus-core.
Он использует существующий Python example и только один `tool/python_rg` export.
Требуются установленный `bubblewrap`, Python 3 и ripgrep. На системе с указанными
runtime directories блок можно добавить в профиль без другого `python_rg`
export; в `tools.enabled` выберите `search`:

```toml
[components.python-search]
command = "/usr/bin/python3"
args = ["-B", "examples/modules/search-process/search.py"]
cwd = "."

[components.python-search.sandbox]
mode = "restricted"
read_only = ["/usr", "/lib", "/lib64", "/bin", "."]
read_write = []
network = false

[components.python-search.exports.tool.python_rg]
timeout_ms = 60000
```

Здесь `.` явно разрешает чтение workspace, включая script и его imports.
Если tool требуется запись, перенесите нужный root из `read_only` в
`read_write`. Если worker находится вне workspace, добавьте его
файл и каталоги нужных imports отдельными grants. Runtime-пути зависят от
системы: удалите отсутствующие aliases и явно разрешите другие необходимые
библиотеки. Каждый root должен существовать и быть обычным файлом или каталогом;
неизвестные поля и неверные paths завершают подготовку ошибкой. Grants не могут
перекрываться по destination; пересечение canonical sources также запрещено,
если хотя бы один grant writable. Несколько read-only aliases одного runtime
допустимы. Root `/`, сам `/tmp`, а также trees `/proc`, `/dev`, `/sys` и `/run`
зарезервированы; grant ниже `/tmp`, например `/tmp/my-workspace`, допустим.
Parent traversal (`..`) в sandbox roots запрещён.

Относительные roots отсчитываются от workspace, а не от config file или `cwd`;
`~` раскрывается до запуска. Рабочий каталог должен попадать под явный grant.
Нет автоматического доступа к workspace, `HOME`, runtime libraries, script
или родительскому каталогу script. Без `read_executable` команда также должна
быть доступна внутри явных grants. Все зависимости worker разрешаются явно.
Backend создаёт отдельный root с `/proc`, `/dev`
и временным `/tmp`; корень read-only, запись в host filesystem доступна
только через явные `read_write` roots. Private `/tmp` доступен для временных
данных; `/proc` и `/dev` имеют собственную служебную семантику. Весь host `/`
внутрь не монтируется.

`read_executable = true` добавляет только read-only файл выбранной команды.
Например, для уже объявленного одноэкспортного worker:

```toml
[components.worker]
command = "/opt/my-worker/bin/worker"
cwd = "/usr"

[components.worker.sandbox]
mode = "restricted"
read_executable = true
read_only = ["/usr", "/lib", "/lib64", "/bin"]
network = false
```

Host выбирает executable один раз по точному child `PATH` и canonical `cwd`,
закрепляет inode файла и передаёт backend абсолютный путь. Внутри sandbox
повторного поиска по `PATH` нет. Родительский каталог executable, его libraries,
интерпретатор script и resource files не добавляются: они требуют своих grants.
Проверка команды в `doctor` использует тот же child `PATH`.

Если конечное имя команды — symlink внутри уже разрешённого read-only каталога,
ELF executable монтируется и запускается по canonical target, а исходный
логический путь передаётся через `argv[0]`. Это позволяет запускать, например,
системный `python3` без file bind поверх symlink. Для shebang script такой
случай отклоняется: задайте явную команду интерпретатора и grants для script
и runtime. Обычный файл команды и отдельный file-only grant сохраняют прежний
логический путь запуска. При `read_executable = true` host использует canonical
`cwd`; без executable pinning сохраняется configured логический путь.

Внутренний file mount executable может находиться внутри явного read-only root;
это не разрешает пересечение пользовательских roots между собой. Любое
пересечение executable с writable source/destination запрещено, в том числе
если binary находится внутри `read_write` workspace. В таком случае перенесите
binary за пределы writable tree. Закрепление inode защищает выбор файла при
замене directory entry, но не является неизменяемым snapshot его содержимого:
внешняя запись в тот же inode не блокируется.

Host очищает environment до запуска backend; внутри worker доступны только
обычный `PATH`, поля `env_allowlist` и `env`. Разрешённое имя `HOME` не даёт
доступа к соответствующему каталогу без filesystem grant. Credentials в env
или `module_config` передаются worker как явные полномочия пользователя.

`network = false` создаёт private network namespace и закрывает host IP-сеть,
включая host loopback. `true` разрешает всю host network, без domain filter.
Unix sockets, доступные через явно разрешённое filesystem tree, остаются
возможным каналом взаимодействия. Не разрешайте дерево с сокетами, если такой
доступ не нужен.

Неподдерживаемая ОС, недоступный backend или ошибка подготовки ограниченного
запуска возвращают ошибку без запуска с правами пользователя. Режим действует
на всю persistent generation, а не на отдельный tool call. Завершение/reset
всей generation завершает её descendants; targeted cooperative cancel сохраняет
broker semantics и сам по себе не доказывает очистку дочерних OS-процессов.
Это не syscall filter, CPU/RAM quota или VM. MCP server требует собственной
настройки `sandbox`: он не наследует `components.*.sandbox` или выбор рабочего
профиля `restricted`. LSP, peers и Desktop extensions сохраняют отдельные
launch paths без этой настройки.

Подробная граница и оставшаяся работа — в
[security-and-policy.md](security-and-policy.md#ограниченный-запуск-components-под-linux).

## Ordered-Many Modules

`tool` и `context_provider` не имеют keys в `[modules]`. Все объявленные
exports этих slots являются contributions:

```toml
[components.reference-capabilities]
command = "proteus-reference-module"

[components.reference-capabilities.exports.context_provider.skills]

[components.reference-capabilities.exports.tool."reference.tools"]
```

Map iteration даёт детерминированный key order, но не является пользовательской
priority surface. Tool registration фильтруется `tools.enabled`; context
builder запрашивает provider по id через `host.context.provide`, а нужный
порядок providers задаёт его собственный `module_config`.

Пак tools — один такой export, а не отдельная обязательная программа. Например,
`exports.tool.git_tools` и `exports.tool.file_tools` под одним `component`
предоставляют независимые паки в общем процессе. Codex-family fragments
выбирают узкие reference exports `file_tools`, `git_tools`, `shell_tools`,
`plan_tool`, `rust_lsp`, `skill_tool`, `policy_tools` вместо агрегата
`reference.tools`; состав tools и правила их исполнения сохранены. Агрегат
остаётся отдельным допустимым выбором для других сборок.

Tool export получает список specs с bootstrap timeout 30 000 мс. При исполнении
каждого tool process adapter использует его `ToolSpec.timeout_ms` (при отсутствии
— 30 000 мс) с запасом 1000 мс для settlement внешнего tool timeout. Явный
`components.<id>.exports.tool.<module>.timeout_ms` переопределяет protocol budget
всех tools этого export; общий бюджет turn и timeout самого tool продолжают
действовать. Это одинаковый путь для любого component/export, без исключений
по имени tool или реализации.

## Reference Inventory

Удобный dogfood executable `proteus-reference-module` публикует:

```text
model:            fake, openai, openai_compatible, openai_codex, anthropic
workflow:         coding.single_loop, coding.codex_loop,
                  coding.plan_execute_review, coding.project_check
context:          simple, repo_aware, codex_context
context_provider: skills, rg_search, jsonl_memory, sqlite_memory
policy:           allow_all, ask_write, codex_policy, opencode_policy
hook:             tool_selection.dynamic, codex_compact, hook.instructions, hook.output_budget
tool:             reference.tools и узкие selectors, direct_patch, codex_patch,
                  rg_search, jsonl_memory, sqlite_memory, code_mode
```

Это reference/test inventory, не обязательный пакет. Любой другой executable,
прошедший тот же contract, настраивается тем же способом.

Отдельных selections `modules.search`, `modules.memory` и `modules.patch` нет.
Имена `rg_search`, `jsonl_memory`, `sqlite_memory`, `direct_patch` и `codex_patch`
обозначают implementations общих tool/provider contracts. Имя export и имя tool
различаются: например, `tool/rg_search` предоставляет model-visible `search`.

`tool/rg_search` предоставляет `search`, а `tool/jsonl_memory` либо
`tool/sqlite_memory` — `remember_fact` и `recall_memory`. Эти exports не входят
в `reference.tools`; нужные имена включаются через `tools.enabled`. Подключайте
одну реализацию для каждого имени tool. `/remember` требует enabled
`remember_fact` и проходит тот же policy/approval path.

Для индексируемого `search` есть внешний
[пример на tgrep](../../examples/modules/tgrep-search/README.md) и
[самостоятельный профиль](../../examples/configs/proteus.tgrep-search.example.toml).
Он заменяет tool implementation; context provider отдельно не добавляется.

Для выполнения JavaScript со вложенными вызовами инструментов есть отдельный
пакет `code-mode` в Proteus-modules. Он подключён в
[основном `config.toml`](../../configs/config.toml).
Export `tool/code_mode` предоставляет инструмент `code_mode`; массив
`tools.enabled` должен содержать также настоящие имена вызываемых инструментов.
`await tools.call(name, args)` возвращает `ToolResult`, а `text()` и `console.log()`
выбирают короткий вывод, который модель получает одним ответом после скрипта.
Дочерние вызовы проходят общий policy/approval и сохраняются в журнале;
клиент чата получает их настоящую родительскую связь, а не дополнительный
ответ модели. JavaScript сам по себе не получает файловые, сетевые
или системные API. Это process tool, а не формат Agent Plugins 1.0.
API, ограничения и сборка — в
[документации пакета](https://github.com/Proteus-harness/Proteus-modules/tree/main/tool/code-mode).

[Профиль Pi](../../configs/pi.config.toml) использует компонент `proteus-pi-module`
из Proteus-modules. Для установки выполните в Modules
`python3 tool/pi-tools/install.py --prefix /путь/к/Proteus`. Требуется Node.js
версии 22.19 или выше. Пакет закрепляет Pi 1.5.2 и его зависимости в npm lockfile.

`pi_tools` экспортирует штатные `read`, `bash`, `edit` и `write`. Экспорт
`pi_context` загружает контекст проекта через Pi. Workflow `pi_loop` строит
системный промпт штатным генератором и вызывает upstream agent loop. Hook
`pi_compact` использует порог, выбор сохраняемой истории и генерацию сводки Pi.
Все запросы к модели и действия инструментов проходят через host Proteus.
Экспорт модели `pi_codex` вызывает Pi ModelRuntime с `openai-codex` и читает
авторизацию Pi. Для DeepSeek в стенде выбраны `opencode-go` в этом экспорте
и тот же `catalog_provider` в `pi_loop` и `pi_compact`.
Для `bash`, `edit` и `write` интерактивная policy запрашивает разрешение.
В стенде тестов доступ на запись ограничивается внешней песочницей.

Одноимённые `context_provider` exports добавляют результаты автоматического
чтения; они не зависят от `tools.enabled` и не вызывают tools. Каждый export
получает отдельный config. Для общего хранилища задайте одинаковый `path`:

```toml
[components.reference-capabilities.exports.tool.sqlite_memory]
[components.reference-capabilities.exports.context_provider.sqlite_memory]

[module_config.tool.sqlite_memory]
path = ".proteus/memory.sqlite"

[module_config.context_provider.sqlite_memory]
path = ".proteus/memory.sqlite"

[module_config.context.repo_aware]
memory_provider = "sqlite_memory"
```

JSONL использует первые substring-совпадения, SQLite — FTS. Алгоритм поиска,
storage и их параметры принадлежат implementation, а не Core.

Codex-family fragments подключают exact tool export
`components.reference-capabilities.exports.tool.codex_patch`; остальные packaged
profiles подключают `tool.direct_patch`. Оба предоставляют `apply_patch`, который
включается через `tools.enabled`; одновременно подключать оба нельзя из-за
дублирующегося имени tool. Отдельной настройки выбора patch slot нет.
Core не знает алгоритма. При смене export согласуйте синтаксис в instructions:
`prompts/codex-default.md` описывает `codex_patch`,
`prompts/direct-patch.md` — `direct_patch`. Installer публикует оба prompt assets.

В рабочих Codex fragments задано
`module_config.tool.codex_patch.reject_self_move = true`: перенос на тот же
нормализованный путь отклоняется до записи любых hunks. Это явное отличие
от pinned Codex. У export настройка по умолчанию выключена; для точного
сравнения используйте `false`. [Граница режима](https://github.com/Proteus-harness/Proteus-modules/blob/main/tool/codex-patch/UPSTREAM.md).

## Instructions

Каждая запись `[[instructions]]` задаёт тип (`kind`), приоритет (`priority`) и один
источник текста. Используйте `file` для файла или `text` для строки в конфигурации.

```toml
[[instructions]]
kind = "System"
file = "prompts/codex-default.md"
priority = 100

[[instructions]]
kind = "Developer"
text = "Отвечай по-русски."
priority = 50
```

Core читает файл при загрузке. Относительный путь отсчитывается от каталога конфигурации.
Отсутствующий файл вызывает ошибку. Блоки `InstructionBlock` сохраняют порядок
записей, тип и приоритет. При восстановлении отдельного профиля Config Builder
сохраняет исходные пути и встроенный текст. Файлы по этим путям должны оставаться доступны.

Профиль `opencode` получает системные инструкции из `@opencode/core`.
Файл `prompts/opencode-default.md` поставляется как пример для собственного профиля.
[Устройство профиля OpenCode](https://github.com/Proteus-harness/Proteus-modules/blob/main/workflow/opencode-runtime/README.md).

### Skills

`skill-pack` ищет `SKILL.md` в подкаталогах `.proteus/skills` корня проекта
и `${PROTEUS_HOME}/skills` (по умолчанию `~/.proteus/skills`). Project skill
заменяет user skill с тем же именем. Frontmatter содержит `name` и
`description`; имя совпадает с именем каталога.
Для user skills процессу capabilities нужны `HOME` и `PROTEUS_HOME` в
`env_allowlist`; поставляемые профили задают их явно.

Отключение отдельных навыков хранится в профиле, а не в настройках приложения:

```toml
[addons]
disabled_skills = ["review", "team.tools:deploy"]
disabled_mcp_servers = ["team.tools:database"]
```

Отключённый skill отсутствует в доступном модели списке и не загружается
инструментом `skill`. Каталог управления сохраняет его описание и состояние.
Core не читает `SKILL.md`: любой `context_provider/v1` может предоставить
typed skill catalog, либо вернуть `null`, если не поддерживает эту возможность.
Одинаковые host-owned `SkillRuntimeSettings` передаются context provider и
`tool/v1`; в reference skill-pack один фильтр используется для списка и загрузки.
`name` ограничен 64 ASCII-символами без `--`, `description` — 1024 символами;
дополнительные поля Agent Skills не предоставляют новых прав tools.

### Локальные Agent Plugins

```toml
[[addons.plugins]]
path = "/home/user/agent-plugins/team-tools"
enabled = true
# Необязательно: постоянный ключ данных при смене папки версии.
# data_key = "team-tools-installation"
```

Поддерживается локальный каталог [Agent Plugins 1.0](https://agent-plugins.org/specification):
обязательный `plugin.json` с `$schema`, непосредственные подкаталоги `skills/`
с `SKILL.md` и необязательный `mcp.json`. Относительный `path` отсчитывается
от рабочего каталога агента. Навык пакета вызывается по `plugin-name:skill-name`,
MCP-сервер получает имя `plugin-name:server-name`; навыки проекта и пользователя
сохраняют прежний выбор по имени. Отключение пакета выключает все его contributions.
Индивидуальное отключение MCP работает через `addons.disabled_mcp_servers` для
серверов любого происхождения.

Загрузчик выбирает локальные правила по точному `$schema`; сеть для загрузки схем
не используется. Неизвестные поля корневого manifest сообщаются и игнорируются
по правилам стандарта; прочая ошибка manifest отклоняет пакет. Ошибка `skills/`
или `mcp.json` не блокирует независимые части; неверный skill или MCP entry
пропускается с диагностикой. Неизвестные client extension namespaces игнорируются:
hooks, process exports и панели интерфейса из пакета не исполняются.

MCP импортируется только для `type = "stdio"`; валидные `streamable-http` и
`sse` entries отмечаются как неподдержанные, без смены transport. Пути пакета
не могут разрешаться за пределами его root. `command` остаётся одним executable
token, аргументы передаются отдельно; его `./`-путь разрешается от пакета.
По умолчанию `cwd` — root пакета. `${PLUGIN_ROOT}` и `${PLUGIN_DATA}` разворачиваются
однократно в `args`, `env`, `cwd`, но не в `command`. Persistent data находятся в
`.proteus/plugin-data/<hash data_key>` рабочего каталога; без `data_key` ключом
служит canonical root пакета. Reload и выключение сохраняют этот адрес.
При переносе или обновлении в другую папку сохраните прежний `data_key`; если
он ещё не задан, запишите точную строку прежнего canonical root перед заменой
`path`. Тогда новая версия и rollback используют прежние данные без копирования.
Не связывайте независимые установки одинаковым ключом только из-за совпадения
имени в manifest. Installer, registry и автоматическое
скачивание пакетов здесь не реализованы.

`GET /addons?session_dir=…` возвращает настройки, provider-owned skill catalogs,
состояния обнаружения MCP и диагностику пакетов. `POST /addons?session_dir=…`
заменяет `{ addons, mcp_servers }`, проверяет новую сборку и сохраняет её тем же
atomic profile path, что Config Builder. Новые exports он не создаёт. Оба endpoint
используют обычные session addressing и token/origin checks. Эти операции
не открывают Turn и не требуют модели. Каталог может запускать настроенный
context provider, но не вызывает skills или tools.

Context provider `skills` передаёт модели только имя, описание и путь.
Тело загружается tool `skill` по имени. Пишите короткое описание конкретного
сценария: например, «создание и проверка миграции БД», а не «любая работа
с данными». Для нескольких workflows оставляйте в `SKILL.md` условия выбора
и ссылки на нужные справочники, чтобы модель читала их по необходимости.

Поставляемый skill [interactive-response](../../configs/skills/interactive-response/SKILL.md)
описывает визуальные ответы `json-render`: карточки, таблицы, графики и вкладки.
Он загружается по обычному skill contract; инструкции рендерера не добавляются
в каждый системный prompt. Рендерер таких ответов был в удалённом
веб-приложении; текущий клиент показывает их как обычный текст.

## Tools

```toml
[tools]
enabled = [
  "search",
  "read_file",
  "grep",
  "apply_patch",
  "shell",
]
```

`tools.enabled` выбирает tools объявленных component exports и core facade
`request_user_input` / `AskUserQuestion`. Неизвестное имя и name collision —
ошибка. Сам export делает tool доступным для обнаружения; только включённый
tool попадает в исполняемый registry и набор кандидатов модели. Выключенные
process tools остаются видны в диагностическом каталоге.

MCP tools подключаются отдельно через включённый `tools.mcp_servers` и
discovery; их не добавляют в `tools.enabled`. Provider-hosted tools и
AgentControl facades определяются выбранной моделью и `agent_control.surface`.
Все эти sources проходят общий registry/policy/approval path.

### Собственный Process Tool

Собственные tools предоставляются через component export `tool/v1`.
Описание tool, входная схема, safety, parallel permission и исполнение
принадлежат модулю; Core не разбирает его алгоритм или собственные настройки.
Работающий пример, который запускает `rg`, —
[`search-process`](../../examples/modules/search-process/README.md):

```toml
[tools]
enabled = ["search"]

[components.python-search]
command = "python3"
args = ["examples/modules/search-process/search.py"]

[components.python-search.exports.tool.python_rg]
timeout_ms = 60000
```

Пути `tools.configured`, `tools.path` и inline MCP executor удалены;
они вызывают ошибку неизвестного поля. Каталог `tools/` и
`PROTEUS_TOOLS_PATH` не загружают tools автоматически. Для вызова обычного
скрипта модуль реализует `list` / `invoke` по общему component contract;
отдельного script execution protocol в Core нет.

`ToolSpec.supports_parallel_tool_calls` по умолчанию `false`: вызов ждёт
предыдущие tools и удерживает следующие до завершения. Значение `true`
разрешает совместное исполнение соседних parallel calls через тот же
registry/policy/approval path. `ReadOnly` само по себе разрешения не даёт.

### MCP

```toml
[[tools.mcp_servers]]
name = "local_echo"
enabled = true
command = "sh"
args = ["examples/mcp/echo_server.sh"]
safety = "RunsCommands"
supports_parallel_tool_calls = false
timeout_ms = 30000
protocol_version = "2025-11-25"
max_response_bytes = 20000
metadata = { scope = "local-smoke-test" }
```

По умолчанию сервер работает в `trusted` режиме с OS-правами пользователя.
Для stdio server под Linux можно явно задать `sandbox` той же strict формы,
что и у [components](#ограниченный-запуск-под-linux). Например, вместо блока
выше для workspace, равного checkout Proteus-core:

```toml
[[tools.mcp_servers]]
name = "local_echo"
enabled = true
command = "sh"
args = ["examples/mcp/echo_server.sh"]
cwd = "."
safety = "RunsCommands"
timeout_ms = 30000

[tools.mcp_servers.sandbox]
mode = "restricted"
read_executable = true
read_only = ["/usr", "/lib", "/lib64", "/bin", "."]
read_write = []
network = false
```

Нужны рабочий `/usr/bin/bwrap`, user namespaces и существующие runtime paths.
Относительные grants отсчитываются от workspace, независимо от config file
и `cwd`; относительный `cwd` также отсчитывается от workspace и разрешается
один раз. `.` в примере раскрывает весь workspace на чтение, включая server
script; разрешайте только необходимые деревья. `read_executable` добавляет
лишь выбранный файл команды, а runtime, interpreter, imports и данные требуют
явных grants. `env_allowlist`/`env` работают как у trusted server, но переданный
`HOME` не монтирует каталог автоматически. Сеть закрыта по умолчанию;
`network = true` разрешает host network целиком. Ошибка sandbox setup не
приводит к запуску без ограничений.
Неизвестные mode/fields отклоняются при чтении config. Неверные grants,
недоступный backend или другая ошибка подготовки запуска оставляют этот server
без зарегистрированных tools с диагностикой в `/addons`; остальные servers
продолжают подготовку.

Sandbox принадлежит всему MCP server generation и всем обнаруженным у него
tools. Требование одного component export здесь не применяется: один MCP
server может предоставить несколько remote tools, разделяющих OS-права и
lifecycle. Изоляция процесса не снижает `ToolSafety` и не отменяет policy
или approval для вызова. LSP, peers и Desktop extensions не получают эти
ограничения вследствие настройки MCP.

MCP client использует официальный Rust SDK `rmcp` 3.3.0 поверх общего
`ProcessTransport`: SDK отвечает за handshake, typed tool discovery/invocation
и pagination `tools/list`; host сохраняет framing, receive limits и lifecycle
дочернего процесса. `protocol_version` задаёт предпочитаемую версию в
`initialize`; по умолчанию используется `2025-11-25`. Неизвестная SDK версия
в config или ответе сервера отклоняется. Сервер обязан объявить capability
`tools`.

`enabled = false` исключает сервер из запуска и discovery. Необязательный `cwd`
задаёт рабочий каталог процесса; относительный путь отсчитывается от workspace.
Неудачный start/handshake/list изолируется на этом сервере: его tools не
регистрируются, остальные подключения работают, ошибка видна в `/addons`.
Весь discovered list сначала проверяется, включая input schemas; ошибка любого
элемента отклоняет весь список до регистрации, без сохранения valid prefix.
Только успешно подготовленный список участвует в общей регистрации, где name
collision остаётся блокирующей ошибкой сборки. Если список содержит и invalid
schema, и потенциальную collision, сначала отклоняется discovery этого сервера:
collision из уже отклонённого списка не проверяется. Список `tools` в MCP status
отражает discovery при подготовке epoch, а не непрерывную проверку live health.

Текущий MCP scope — stdio tool discovery/invocation. HTTP, OAuth, resources,
prompts, subscriptions, sampling и elicitation не включаются автоматически
вместе с SDK и не входят в реализованную границу.
Один допущенный вызов tool отправляет один `tools/call` и ожидает завершённый
`CallToolResult`. Автоматические дополнительные раунды SDK (MRTR) и task
continuations не выполняются; иной вид результата завершает generation
с ошибкой.
Для discovered tool параллельный запуск разрешён, если у сервера задано
`supports_parallel_tool_calls = true` или tool объявил MCP
`annotations.readOnlyHint = true`. Без обоих признаков вызов последовательный.
Это правило scheduling не понижает `ToolSafety` и не отменяет approval.
Поддержка multiplexing в SDK сама по себе также не разрешает parallel calls.

Отмена или timeout вызова завершает текущий процесс configured MCP server;
остальные concurrent calls этого сервера получают ошибку. Следующий явный
вызов запускает новый процесс и повторяет handshake, но завершившийся ошибкой
вызов автоматически не переигрывается. Обычный tool result с `isError = true`
становится failed `ToolResult` и не требует restart сервера.
При restricted launch завершение generation очищает её OS descendants,
включая потомков с отдельной session. Это отличается от cooperative cancel
отдельного component invocation, который сохраняет его process generation.

Если `structuredContent` присутствует и не равно `null`, оно сериализуется в JSON
как текст результата для модели и имеет приоритет над `content`; `{}` тоже
является текстовым результатом. При отсутствии поля или `null` текст берётся
из `content`. Независимо от приоритета текста блоки `content` типа `image`
сохраняются отдельно как `ToolContent::Image`, без копии Base64 в тексте.
Исходное структурированное значение также сохраняется в metadata; `isError`
сохраняет статус ошибки при обоих способах представления.

Для управления отдельными тестовыми окнами на Linux см. [Background GUI](background-gui.md).

## Policy И Permissions

```toml
[permissions]
mode = "normal" # plan | normal | full_access

[module_config.policy.ask_write]
allow = ["search", "read_file", "grep"]
ask_before = ["apply_patch", "write_file", "shell"]
```

`ModeAwarePolicy` применяется в core поверх выбранной process policy.
Модуль не может обойти `ToolSafety` или approval transport. `plan` допускает
только `ReadOnly`; `normal` применяет правила выбранного профиля; `full_access`
снимает `Ask` для всех safety classes, сохраняя явные `Deny` и отдельные
ограничения sandbox. В основной experimental-сборке `configs/config.toml`
`normal` запрашивает подтверждение записи и shell; точные reference profiles
Codex, Pi и OpenCode задают собственные правила.

Сохранённый `auto` остаётся прежним отдельным режимом: разрешены чтение и
запись, команды, сеть и опасные инструменты запрещены. Он не переводится в
`full_access` и принимается действующими config/API/CLI клиентами, но не
предлагается для нового выбора. Session settings показывают его лишь как
текущее legacy значение. Config Builder публикует `plan`, `normal`,
`full_access`; сохранение других настроек не меняет прежний `auto`.

Смена mode текущей сессии — временный override: она не меняет default профиля
и не переносится в файл при сохранении других настроек, в том числе первом
сохранении. Изменение самого `[permissions].mode` через Config Builder или файл
применяется к открытым сессиям при публикации обновлённого профиля.

`allow_all` полезен только для контролируемых profiles; это ordinary
reference implementation с той же authority.

## Отбор Инструментов

Codex-family profiles не подключают selection hook: workflow получает весь
набор policy-visible tools без hot set и дополнительных `proteus_tool_*`
посредников. Состав задаётся `tools.enabled` и AgentControl surface;
approval проверяется при исполнении.

Для своей сборки можно включить `hook/tool_selection.dynamic` — эвристику
Proteus, не копию upstream Codex `tool_search`:

```toml
[modules]
hooks = ["tool_selection.dynamic", "codex_compact"]

[components.reference-capabilities]
command = "proteus-reference-module"

[components.reference-capabilities.exports.hook."tool_selection.dynamic"]
[components.reference-capabilities.exports.hook.codex_compact]

[module_config.hook."tool_selection.dynamic"]
max_hot_tools = 16
```

Массив `modules.hooks` заменяется целиком: сохраните все другие contributions
своего профиля. Selection выполняется
на `BeforeToolSelection` до `BeforeContext`, поэтому подготовка учитывает schemas
уже отобранных tools. На остальных events selector возвращает Continue.

`max_hot_tools` — положительное целое, `always_include` — массив непустых
имён tools; пустой массив очищает поставляемый список. Config передаётся hook
export при initialize. Неизвестные keys и неверные типы отвергаются.
Без contribution host сохраняет все policy-visible candidates; это не скрытая
implementation. Каждый hook может только сузить/переупорядочить предыдущий
набор без изменения specs. Отбор, обнаружение скрытых tools и разрешение
исполнения сохраняют разные ответственности.

Configs `ask_write`, `codex_policy` и `opencode_policy` также отвергают
неизвестные поля, включая опечатки в `allow`, `ask_before` и `deny`.

## Subagents

`max_depth` задаёт оставшуюся допустимую глубину делегирования: `0` запрещает
запуск ребёнка, `1` разрешает ребёнка без внуков. Host уменьшает бюджет перед
созданием процесса и передаёт его через bootstrap окружение
`PROTEUS_AGENT_CONTROL_REMAINING_DEPTH`. Дочерний профиль может дополнительно
уменьшить этот бюджет своим `max_depth`; увеличить унаследованный предел он
не может. Tool request metadata не меняет бюджет, поэтому циклы A → A и
A → B → A ограничиваются до создания запрещённого потомка.

```toml
[agent_control]
surface = "task" # task | collaboration | none
max_depth = 1
cancel_grace_ms = 5000
max_parallel = 8
max_idle_processes = 8

[[agent_control.roles]]
name = "explore"
description = "Read-only codebase explorer."
config = "codex-explore"
parallel_safe = true
max_processes = 4
timeout_ms = 14400000
max_summary_bytes = 8192

[[agent_control.roles]]
name = "coder"
description = "Worktree-isolated coding peer."
config = "codex-coder"
isolation = "worktree"
max_processes = 4
timeout_ms = 14400000
max_summary_bytes = 8192
```

`config` — named config (`<config-dir>/<name>.config.toml`) или явный путь к
конфигу другого полного Proteus. Его provider/model, instructions, workflow,
tools и policy задаются в профиле роли.

`inherit_permission_mode = true` в `[[agent_control.roles]]` передаёт процессу
режим родительского хода на один запуск, в том числе при продолжении по `task_id`.
Настройки дочерней сессии не меняются. Если у одной из сторон `plan`, действует
`plan`; иначе `auto` любой стороны сохраняет запрет команд и сети. В остальных
случаях `normal` оставляет подтверждения на усмотрение политики роли, а
`full_access` снимает `Ask` (например, для `exec_command`), но не отменяет `Deny`,
проверку зарегистрированных инструментов и sandbox. По умолчанию поле равно
`false`: ранее сохранённые списки ролей сохраняют свои режимы, даже если роль
называется `editor`. На `execution = "workflow"` поле не действует.

В основном `config.toml` наследование режима включено у `explore` и `editor`.
В обычном режиме этим ролям [разрешён `web_fetch`](security-and-policy.md#чтение-страницы-по-ссылке)
без запроса на каждую страницу. Чтобы вернуть подтверждения в отдельной роли,
перенесите `"web_fetch"` из `allow` в `ask_before` её секции
`[agent_control.roles.config.module_config.policy.codex_policy]`.

Поставляемые `config.toml` и `codex.config.toml` описывают read-only
explorer inline. Named `codex-explore` и `codex-coder` остаются отдельными
примерами полных peers; их tool surfaces и policy находятся в child profiles.
После ответа пул сохраняет дочерний Core, историю сессии и выбранную модель
для продолжения по тому же `task_id`. В штатных ролях Codex процессы файловых
и Git-инструментов и других компонентов с `release_when_idle = true`
завершаются в простое и запускаются при следующем обращении. Модель и
хранилище сессий остаются запущенными. Живой терминал роли coder также
доступен при продолжении. Общий предел простаивающих дочерних Core задаёт
`max_idle_processes`. После вытеснения самого Core прежний `task_id` истекает.
Параметр роли `max_processes` ограничивает параллельное исполнение.
При заданном `max_summary_bytes` родитель удерживает UTF-8-префикс ответа
в этом бюджете, в том числе во время получения текста для частичного результата.
`codex-task.config.toml` явно выбирает task facade и inline coder с worktree.

Профиль `codex-go` включает актуальный `codex.config.toml` и каталог
`fragments/codex-go-models.toml`: workflow, upstream-инструкции, context, tools и
policy принадлежат Codex-сборке, запросы моделей идут через OpenCode Go.
По умолчанию выбрана `deepseek-v4.1-flash`. Остальные записи Go доступны в выборе
модели. Роли используют `codex-go-explore` и `codex-go-coder`, поэтому их
запросы также идут через Go. Это process peers с собственными child profiles.
Для общего набора Go `apply_patch` представлен как function tool с той же
грамматикой patch в строковом аргументе, а не как свободный custom tool.
Для model slot нужен `proteus-pi-module` (установка из Modules:
`python3 tool/pi-tools/install.py --prefix /absolute/Proteus`), Node.js >=22.19.
Используется только model adapter с `implementation = "opencode-go"`:
он выбирает API и поддерживаемые параметры каждой модели. Workflow и tools
из `pi.config.toml` не подключаются.
Ключ читается из `~/.config/Proteus-agent/pi-go/auth.json` в формате
`{"opencode-go":{"type":"api_key","key":"..."}}`; файл хранится вне
репозитория с правами `0600`. Worker передаёт identity и session id
поставляемому адаптеру Go.
Каталог в fragment — явный снимок моделей, его обновление требует обновить
профиль; наличие записи не подтверждает доступность модели для аккаунта.

In-process mini-agent, loop-oriented slot и его inline role schema удалены без
legacy alias, fallback или dual-read. `agent_control` — отдельная top-level
секция: `modules.subagent` и `module_config.subagent.*` являются неизвестной
формой config и завершаются явной ошибкой.

`surface` выбирает model-facing facade:

- `task` — один delegation tool;
- `collaboration` — spawn/list/wait/interrupt и bounded
  `send_message`/`followup_task` через единый process backend;
- `none` — agent-control tools не регистрируются.

В `collaboration` по умолчанию допускаются только роли `parallel_safe` без
изоляции. Опциональное `agent_control.shared_editor = "editor"` допускает
ещё одну именованную роль в общем workspace. Для неё нужны `execution =
"session"`, `parallel_safe = false`, `max_processes = 1` и отсутствие
`isolation`. Сам флаг не даёт прав на запись: в профиле этой роли отдельно
настройте `apply_patch` и подтверждение правок. Не поручайте родителю и
редактору одновременные изменения одних файлов.

Инструменты выбранной facade управляются runtime: topology и редактор
профиля показывают их включёнными и не добавляют их в `tools.enabled`.
Их состав изменяется через `agent_control.surface` и настроенные роли.

Это единственный `none` в schema: enum UI surface, а не module id. Текущий
активный baseline считает process agent отдельным полным Proteus; старый
loop-oriented slot удалён, а process pool и обе facade скрыты за единым
`AgentControlRuntime`. См. [subagents.md](../architecture/subagents.md).

## Runtime, Server И Events

```toml
[runtime]
model_timeout_ms = 10800000
context_timeout_ms = 30000
workflow_timeout_ms = 14400000

[app_server]
approval_timeout_ms = 0

[event_log]
path = ".proteus/events.jsonl"
persist_deltas = false
```

Zero `approval_timeout_ms` означает отсутствие server-side deadline для
ожидания ответа пользователя. Export timeouts задаются в component config
и не заменяют общие runtime limits.

Настройки отображения не входят в agent config. Компактные карточки
инструментов включаются в разделе «Настройки → Чат» и сохраняются в клиенте
для всех его чатов. Секция `[web]` не принимается; автоматического переноса
старой настройки из config нет.

## Ordered Hooks

```toml
[modules]
hooks = ["hook.instructions", "hook.output_budget"]

[components.hooks]
command = "proteus-reference-module"

[components.hooks.exports.hook."hook.instructions"]
timeout_ms = 5000

[components.hooks.exports.hook."hook.output_budget"]
timeout_ms = 5000

[module_config.hook."hook.instructions"]
text = "Объясняй результат по-русски."
placement = "append"

[module_config.hook."hook.output_budget"]
max_bytes = 4096
head_bytes = 1024
```

Порядок массива является порядком выполнения, не сортируется по id или
component. Пустой массив (default) отключает contributions. Blank, duplicate
и неизвестные ids отклоняются до сборки runtime. Не выбранный hook export
остаётся available. Config принадлежит `module_config.hook.<id>`; timeout
отдельного export перекрывает default 5000 ms.

В настройках приложения страница «Агент → Hooks» включает hooks и
меняет их порядок кнопками. Save других slots сохраняет этот список.
`POST /config/builder` принимает отдельное `hooks: string[]`; отсутствие поля
сохраняет прежний список, пустой массив отключает hooks.

Для собственных JS/TS handlers есть внешний
[`hook-process` модуль и SDK](../../examples/modules/hook-process/README.md).
Node.js 22.18+ загружает entry-файл, `hooks.on` регистрирует canonical события,
а optional `tools` фильтрует точные имена инструментов. Export config содержит
`entry` и необязательный object `settings`. Обёртки помогают переносить узкие
Pi/OpenCode tool handlers (включая изменение args), JSON-stdin PreToolUse
`updatedInput` и Stop scripts Codex/Claude Code. Completion review сохраняет
root turn, имеет общий workflow deadline и лимит 8 продолжений.
Неподдержанные upstream действия отклоняются явно; это адаптер переноса,
не загрузчик чужих plugins. Модуль использует тот же `hook/v1`, без отдельной
registration или authority surface в Core.

### DCP — Отложенный Эксперимент

DCP исключён из штатных профилей, installer, portable и общих test runners.
Код и отдельные Node tests сохранены в
[Proteus-modules/research/dcp](https://github.com/Proteus-harness/Proteus-modules/tree/main/research/dcp);
прежний профиль и интеграционные fixtures — в
[examples/research/dcp](../../examples/research/dcp/README.md).

### Prompt-команды

Profile может добавить текстовые команды в общий каталог CLI/приложения:

```toml
[commands.review]
description = "Проверить изменения"
prompt = "Review $ARGUMENTS carefully"
```

`/review src/main.rs` готовит текст `Review src/main.rs carefully`, который клиент
отправляет обычным ходом агента. `$ARGUMENTS` — буквальная подстановка остатка
строки, не shell expansion. Команда не запускает tools сама и не выдаёт новых прав.
Имена проверяются; пустой prompt или результат expansion, дубли с host/module
командами, зарезервированные `exit`/`quit` и неизвестные поля дают ошибку.
Module-команды объявляются реализацией tool через `tool/v1`,
а не этим блоком; отключение tool убирает его команду из каталога.

Полный список текущей сборки — `/help`; [семантика и API](runtime-and-events.md#slash-команды).

## Config Builder

App-server автоматически перечитывает профиль через обычный reader: includes,
directory overlay, instructions и fixed metadata подключённых Agent Plugins.
Metadata проверяется каждые 300 ms. Даже при неизменившихся metadata обычный
reader повторно проверяет семантику после 3 s от начала предыдущего чтения:
metadata — быстрый сигнал, а не бессрочное подтверждение неизменности файла.
3 s — предварительный баланс idle-cost и задержки, который требует измерения;
это не жёсткий deadline планировщика. Для внешней правки нужны два одинаковых
чтения и успешная подготовка сборки, поэтому к интервалу добавляются следующий
poll, время чтения и подготовки. Открытые сессии одного профиля подхватывают
и ручные правки файла, и сохранение из другой сессии. Изменения относятся ко всему
профилю, включая component launch/config, но не заменяют код worker-а на месте.
Текущий ход сохраняет snapshot; следующий использует новый epoch. При ошибке
остаётся последняя проверенная сборка, `ProfileReloadStatus` сообщает ошибку или
восстановление; сообщение также доступно в `/addons.reload_error` и warnings
Config Builder. Комментарий или переформатирование без изменения значения не
пересобирают runtime.

Model/reasoning overrides сессии, включая сохранённый выбор app-server,
и временный mode override сохраняются при правке других частей профиля;
изменение соответствующего default применяется ко всем открытым
сессиям. Повторное включение reasoning и выбор effort после отключения берут
defaults из текущей опубликованной сборки, а не из профиля на момент запуска.
Неудачный reload не меняет эти defaults; уже принятый ход сохраняет свои
effective settings. Приложение обновляет селекторы и shared settings draft по server events,
сохраняя несохранённые изменения в отредактированных областях.

Блок «Подключения» в настройках приложения показывает, откуда берутся части
сборки: Modules — процессные components, MCP — серверы `tools.mcp_servers` и
пакетов, Skills — каталоги skills от context providers, Packages —
`addons.plugins`. Состояния MCP, каталоги и диагностика пакетов читаются из
`GET /addons` текущей сборки. Переключатели и формы редактируют общий черновик
`addon_settings` и сохраняются той же кнопкой через `POST /config/builder`;
сервер заменяет списки `addons` и `tools.mcp_servers` профиля целиком.
Сервер любого происхождения выключается записью в
`addons.disabled_mcp_servers`; включение сервера профиля также снимает его
собственный `enabled = false`. Навык выключается id в `addons.disabled_skills`,
пакет — своим `enabled`. Записи `disabled_skills` без совпадения в каталоге
показываются отдельно, чтобы их можно было убрать.

Страница MCP добавляет, правит и удаляет серверы профиля: имя, команду,
аргументы, рабочую папку, `env`, `safety`, а в разделе «Дополнительно» —
`env_allowlist`, `supports_parallel_tool_calls`, `timeout_ms`,
`max_response_bytes` и `protocol_version`. Пустое имя или команда и имя,
занятое другим сервером профиля или пакета, блокируют сохранение. При
переименовании запись `disabled_mcp_servers` переходит к новому имени, при
удалении сервера — убирается. Серверы пакетов (`пакет:сервер`) только
включаются и выключаются. Страница Packages добавляет папку пакета через
системный выбор папки (повторный выбор включает уже записанный пакет) и
убирает пакет из профиля; сохранение отклоняется, если записанная папка не
загружается как пакет Agent Plugins.

Страница «Каталог» (первый пункт настроек) подключает git-репозитории с
`proteus-catalog.json` в корне: URL и необязательная ветка хранятся в
настройках клиента и правятся в окне «Источники». Репозиторий без индекса
читается как репозиторий Agent Skills: каждая папка с `SKILL.md` становится
записью skill с теми же правилами имени и описания, что у агентского
discovery. Окно «Источники» предлагает открытые каталоги skills (Anthropic,
OpenAI, Superpowers, Hugging Face); они добавляются только по нажатию. Поиск, фильтры по
состоянию и типу и необязательный `README.md` в панели записи помогают
выбрать запись; обновление запрашивается явно через системный `git`, при
ошибке остаётся последний корректный кэш. Источник скачивается частично:
дерево репозитория и файлы, из которых строится список (индекс или
`SKILL.md`); README и файлы записи скачиваются при её открытии и установке.
Нескачанный источник загружается при открытии каталога. Поддержаны расширения клиента,
Agent Plugins, пользовательские skills и готовые MCP-конфигурации.
Расширения и skills копируются сразу. Пакет и MCP-сервер сразу записываются
в сохранённый профиль через `/config/builder`, минуя черновик; при
несохранённых правках на других страницах установка ждёт их сохранения или
сброса. Источник и версия установки запоминаются после успешной записи;
другая версия предлагает обновление. Удаление пакета отключает его от
профиля, но не удаляет файлы, на которые ещё могут ссылаться профили.
Packages также импортирует ZIP с `plugin.json` в корне. Установка локальная,
без сборки или установки зависимостей; добавление `components.*` не
поддерживается. [Формат, пути установки и пример](https://github.com/Proteus-harness/Proteus-desktop/blob/main/examples/catalog/README.md).

Блок «Агент» в настройках приложения меняет selection, provider, permission
mode, enabled tools, hooks и `module_config`, затем сначала строит и проверяет
новый `AssemblyPlan`. Только после
успешной сборки соответствующего `PreparedAssembly` config сохраняется, а
runtime snapshot меняется одним обновлением. Он не создаёт components/exports
из воздуха: selection доступен только для entries текущего catalog. Existing
`components` и opaque `module_config` сохраняются.

Именованные настройки моделей отделены от подключений: `model_modules` и
`module_config.model.<id>` описывают соединения, `models` — именованные наборы
`provider/model/stream/reasoning/reasoning_efforts`, а `model` — выбор агента.
`GET /config/builder` показывает сохранённый baseline профиля, даже если текущая
сессия временно выбрала другую модель, effort или route.

`POST /config/builder` принимает `models` как полную замену собственного
каталога; отсутствие поля сохраняет определения. Desktop также передаёт
`expected_models` с baseline своего черновика: несовпадение с актуальным
каталогом отклоняется до записи истории/runtime. Это защищает определения,
добавленные из другого окна; явный API-клиент может не передавать CAS baseline
для намеренной безусловной замены. Поле `model` различает
отсутствие (сохранить выбор), строку (выбрать имя) и JSON null (снять собственный
выбор). Ключи `role_models` обозначают непосредственные встроенные роли.
Строка задаёт имя набора, `null` снимает отдельный выбор роли. Если ключ
пропущен, выбор не меняется. В `model_roles` видны исходные имена наборов,
доступность правки и пояснение. Совпадение параметров не объединяет имена.

Например, в профиле выбрана модель A, а в чате родителя действует B. После
сброса новая разговорная задача без переопределений получит B, а встроенный
Workflow возьмёт A из профиля.

У встроенной роли с `execution = "workflow"` редактор сохраняет выбор в
`config.model`, в том числе при первом назначении и после сброса. Поле
`model` на самой роли для такого запуска запрещено.

Перед публикацией модельное изменение проходит обычную загрузку и нормализацию
исходного документа без промежуточной записи. Поэтому удаление используемого
имени, неверная ссылка роли и устаревшее resolved значение не сохраняются.
История включает определения и ссылки ролей. TOML сохраняет не затронутые
таблицы, комментарии и исходное плоское/вложенное написание reasoning.

`models_writable=false` обозначает каталог, который нельзя полностью править
в этом исходнике: includes, directory fragments и частичные определения
редактируют в файле-владельце, а не копируют в wrapper. Внешние конфиги ролей, собственные
каталоги/полные определения роли и унаследованные секции показаны read-only.
Для inline child отсутствие собственного выбора показано как `model=null`, а
не как нормализованная bootstrap-модель родителя. Такой null восстанавливает
наследование и при откате истории. `model_writable=false` обозначает полное
исходное определение, которое нельзя безопасно заменить выбором alias.
У additive include-wrapper нельзя удалить унаследованный root-выбор.
Обычное сохранение других полей не материализует каталоги и настройки модели.
У inline-роли сохраняется её исходная частичная `module_config.model`, а не
объединённая карта настроек родителя и ребёнка. Поэтому последующие изменения
унаследованных подключений родителя остаются видны. Намеренная правка этих
настроек в ребёнке создаёт собственное переопределение.

Именованные режимы поведения задаются отдельно от моделей:

```toml
[modes.review]
title = "Проверка"
instructions = "Проверь изменения и объясни найденные проблемы."
permission_mode = "plan"
tools = ["read_file", "search"]
hooks = []

[modes.work]
title = "Работа"
permission_mode = "normal"
```

`modes.<id>` принимает только `title`, `instructions`, `tools`, `hooks` и
`permission_mode`. Строки instructions добавляются к инструкциям профиля;
они не заменяют исходный prompt. Отсутствующий список наследует полную доступность baseline. Непустой tools —
полный allowlist, включая автоматически добавляемые tools; `tools=[]` закрывает все вызываемые инструменты, включая автоматически
зарегистрированные MCP, agent-control и provider-hosted tools. `hooks=[]`
отключает hooks; непустой список задаёт их точный порядок. Пустые и повторные
имена в списках отвергаются, а не удаляются автоматически. Режим выбирает
существующие возможности и не отменяет policy, approval или sandbox каждого
вызова. Неизвестные инструменты/hooks выбранного режима дают обычную ошибку
сборки; предыдущее рабочее состояние остаётся доступным.

`GET /config/builder` возвращает `modes` и `modes_writable`.
`POST /config/builder` принимает полную локальную замену `modes` с необязательным
CAS baseline `expected_modes`; includes, fragments и частично унаследованные
определения меняют в файле-владельце. Определения входят в историю настроек;
TOML-сохранение сохраняет остальные таблицы и комментарии. ID может быть любой
непустой строкой, кроме зарезервированного `_default`; название title, если
задано, тоже должно быть непустым. При пустой карте modes поле можно опустить.

Текущий чат выбирает режим через generic session setting `behavior_mode`;
`_default` возвращает настройки профиля. Обычный setting `mode` по-прежнему
означает только permission mode. Выбор поведения не меняет агентский конфиг,
другие чаты или общие предпочтения для новых чатов. В metadata текущей сессии
хранятся выбранный ID, привязка к профилю/inline-роли/workspace и явное
переопределение разрешений. После reconnect режим сверяется с текущим конфигом:
изменённое определение применяется заново, удалённый ID возвращает baseline.
Повторное создание или восстановление удалённого определения не выбирает его
автоматически ни в живой сессии, ни после reconnect.
Выбор другого режима снимает прежний явный permission override; последующая
ручная смена permissions действует поверх режима в этом чате. В профиле без
именованных режимов также сохраняется выбор, отличный от значения по умолчанию.
После изменения этого значения чат снова следует профилю. Возврат к значению
по умолчанию снимает переопределение.

Выбор поведения требует idle-сессии. Подготовка и запись metadata завершаются
до публикации runtime; ошибка не меняет текущие tools, модель или permissions.
Модель/effort текущего чата и режим поведения сочетаются в обоих направлениях,
включая полную пересборку adapter при смене route/stream. Сохранение/reload
профиля применяет выбранное поведение поверх нового baseline, не копируя
эффективные временные инструкции или списки в исходный конфиг.

`ConfigField.suggestions` — необязательная presentation metadata для списков
строк: `{type:"tools"}` предлагает известные инструменты,
`{type:"exports",slot:"context_provider"}` — exports указанного slot.
Подсказки не являются allowlist: пользовательские строки сохраняются, а
валидация значения и authority по-прежнему принадлежат реализации.

`components.<id>.icon` — необязательная ссылка оформления (путь или asset ID).
Core передаёт её как `plugins[].icon`, не открывает и не загружает ресурс.
Иконка не меняет process launch, permissions или binding сохранённого/временного
выбора модели. Поставщик интерфейса определяет, как разрешать локальную ссылку.

`GET /config/builder` возвращает для каждого модуля nullable `config_schema`.
Модельные exports находятся в `model_modules`, обработчики — в
`hook_modules`, остальные выбираемые реализации — в `slots[].modules`.
`plugins[]` описывает настроенные process components: `id`, `command`,
nullable `description`, все `exports[]` (`slot`, `id`, `active`, описание и
`config_schema`) и `tool_packs[]` (`id` export и имена его tools).
Описание параметров `tool` и `context_provider` доступно в этих exports.
Источник — валидированный manifest его process export, а не таблица
reference module ids в Core или клиенте. После штатной остановки процесса настройки используют последнее проверенное
описание. Для ещё не загруженного компонента Core получает manifest один раз и
завершает процесс. При смене сборки профиля Core заново получает описания.
Вызов модуля проверяет возможности фактического поколения процесса. Ошибка чтения компонента
попадает в `warnings`; настройки остальных компонентов доступны. Описание
содержит порядок полей, подписи, типы, defaults, ограничения, единицы и
признак дополнительных параметров. Оно служит формам интерфейса; проверку
конфигурации при сборке по-прежнему выполняет implementation.
Пустой список `fields` означает, что параметров у export нет; отсутствие
описания — что форма недоступна и параметры правятся только JSON.
Поле `object` с описанными `fields` показывается группой вложенных полей,
`object` без полей и `json` — JSON-полем; `json` с числовым или строковым
default — однострочным полем, где текст, не являющийся JSON, считается строкой
(`80%`). В [настройках Desktop](https://github.com/Proteus-harness/Proteus-desktop/blob/main/docs/usage.md#профили-и-подключение)
можно открыть JSON всего объекта параметров. Имя профиля внизу страницы
открывает его в системном редакторе.
Поля показывают действующее значение: при отсутствии переопределения — default.
Просмотр defaults не добавляет их в `module_config`: значение, равное default,
удаляет ключ, как и сброс поля; вместе с ним удаляются опустевшие вложенные
объекты, а неизвестные описанию поля остаются в общем черновике.

Страница «Подключения → Modules» показывает процессные модули и их паки. Tools
содержит typed `owner: null | {component_id, module_id}`: строка tool ведёт к
своему модулю и паку, а tool MCP-сервера — к серверу из
`/addons.mcp_servers[].tools`.
Принадлежность назначает host по configured export; `source` — только подпись,
не ключ для восстановления владельца. Выключенные process tools входят в
read-only inventory builder с `enabled = false`, `registered = false`, но
не регистрируются для исполнения и не предлагаются модели. Состояния exports,
inventory и схемы параметров читаются из одного runtime snapshot.
Переключатель пака редактирует обычный `tools_enabled` в общем черновике;
частичное включение отображается отдельно. `runtime_managed` tools этим
переключателем не управляются. Модуль не включает все exports разом:
`select_one` выбирается на странице своего slot, hooks сохраняют явный порядок,
а context providers и их параметры показаны на странице Context.
Пакеты Agent Plugins 1.0 (`addons.plugins`, skills/MCP) — другой способ загрузки;
они показаны на странице Packages и не превращаются в process components.

`POST /config/builder` также принимает `component_packages`: список установленных
process-пакетов с `id`, `command` (абсолютный executable и argv), `exports`
в форме `{slot: [module_id]}` из `module.json`, необязательными `replace` и
`env_allowlist` и presentation-only `icon`. Новый component сохраняет авторскую
иконку; replacement без icon сохраняет текущую, с явной icon обновляет её.
`env_allowlist` явно разрешает только указанные имена окружения
нового component; default окружение не расширяется. Registrar принимает
конкретные export ID, а не `*` из шаблона пакета. Без `replace` создаётся новая
запись `components.<id>`; коллизия id — ошибка. Необязательный `initial_config`
имеет форму `{slot:{id:value}}`: настройки добавляются только новым exports
этого пакета. Чужие и уже существующие записи отвергаются; при replacement
непустой seed запрещён. Новое подключение передаёт только свой seed, поэтому
устаревший snapshot другого окна не стирает независимые подключения.
Поле `remove_model_connections` принимает список ID подключений модели.
Удаление убирает соответствующий `model/<id>` export и его
`module_config.model.<id>`. Другие exports того же component сохраняются;
component удаляется после удаления последнего export. Если подключение
используется именованной моделью, запрос завершается ошибкой. Удалять можно
подключение, объявленное в редактируемом файле профиля. Объявление из include
требует изменения исходного файла, иначе оно появилось бы снова при загрузке.
Регистрация подключения в локальном файле поверх include и последующее удаление
поддерживаются. Проверки и подготовка сборки выполняются до записи профиля.
Для обновления aliases клиент явно передаёт `replace: [{id, command}]`, где
`command` — ожидаемый текущий executable. Host проверяет неизменность команды,
совпадение имени бинарника и наличие всех exports alias в пакете. Для команды
из `PATH` обязателен `expected_executable`: абсолютный путь к выбранному ранее
бинарнику. Host разрешает старую команду с точными child environment и cwd,
учитывает executable permissions и сравнивает canonical путь с ожидаемым;
одноимённый wrapper/fork из `components.<id>.env.PATH` не подменяется.
Для абсолютной команды эта дополнительная проверка выполняется, если путь
передан; без него остаётся точное сравнение `command`. Заменяется
только executable. Args, cwd/env, sandbox, descriptions, export subset и
per-export timeouts остаются прежними. Новые slots, hooks и tools автоматически
не выбираются. Подготовка сборки выполняется до записи, поэтому ошибка не
меняет runtime или профиль. Для directory profile builder сохраняет полные
изменённые descriptors в управляемом overlay, оставляя остальные components
зависимыми от своих fragments; обычный Save их не добавляет. TOML принадлежит
host, клиент не редактирует его напрямую.

Save сериализует read/prepare/persist/publish по каноническому пути профиля;
повторное сохранение читает актуальный source, а файл заменяется atomic rename.
После применения request итоговый config проходит те же semantic checks,
что загрузка с диска: выбор provider, допустимые `module_config` slots, hooks
и prompt commands. Неизвестный slot отвергается до подготовки сборки и записи
файла; live config и epoch остаются прежними. Разрешение instruction
files остаётся в reader: уже загруженный текст не проверяется как новый source.
TOML-представимость значений и подготовка runtime остаются отдельными проверками.
Все fallible проверки runtime проходят до persistence. Выбор модели и reload
используют один lock, поэтому изменение selection не может сорвать publication
уже записанного config. Принятый save завершается и при отключении HTTP caller.
Существующие ходы продолжают работу со своим immutable snapshot.

До запуска тот же результат можно проверить отдельно:

```bash
proteus --config codex inspect plan
```

Неизвестный selection или другая блокирующая plan-проверка не запускает
модуля и не заменяет текущий runtime. Поля и ограничения описаны в
[assembly-plan.md](../architecture/assembly-plan.md).

## Проверка

```bash
PATH="$PWD/target/debug:$PATH" cargo run -p proteus-core -- --config configs/config.toml doctor

PATH="$PWD/target/debug:$PATH" cargo run -p proteus-core -- --config configs/config.toml modules list

PATH="$PWD/target/debug:$PATH" cargo run -p proteus-core -- --config configs/config.toml tools list
```

`inspect plan` не запускает components. `doctor` не отправляет model request и
не выполняет behavioral turn, но при сборке фактического tool registry может
поднять model/tool components и выполнить bootstrap `describe`/`list` и handshake.
Остальные selections он проверяет декларативно; полный strict handshake всех
активных exports проверяют conformance gate и реальная сборка runtime snapshot.

По умолчанию `doctor` проверяет каталог и метаданные сессий выбранного проекта
(`--cwd` или текущий каталог). Если модуль хранения не поддерживает
`workspace_health_v1`, сохраняется прежняя проверка журналов проекта.
Для полного аудита журналов всех проектов используйте
`proteus --config codex doctor --all-sessions`. Обе проверки оставляют
историю без изменений.
