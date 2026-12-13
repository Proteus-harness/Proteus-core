# Inspect

`inspect` показывает два связанных представления сборки агента:

- `plan` — что конфигурация выбирает до запуска процессов модулей;
- `topology` — схему доступных и выбранных реализаций слотов и инструментов.

Эти команды принадлежат Core и не являются отдельными слотами.

## CLI

```bash
proteus --config codex inspect plan
proteus --config codex inspect plan --format json

proteus --config codex inspect topology
proteus --config codex inspect topology --format table
proteus --config codex inspect topology --format json
proteus --config codex inspect topology --format markdown
proteus --config codex inspect topology --format mermaid
proteus --config codex inspect topology --format runtime
proteus --config codex inspect topology --format runtime-mermaid
proteus --config codex inspect topology --format map
```

`inspect plan` показывает выбранные реализации слотов, команды запуска
модулей, версии контрактов, разрешённые методы Core, запрошенные инструменты
и результаты проверок. Строка «запуск заблокирован» означает, что Core
не соберёт агента с таким планом. Команда не запускает процессы модулей
и не проверяет их начальный ответ. Исходная конфигурация, аргументы запуска,
окружение и секреты поставщика модели в JSON не попадают.

В текстовом плане раздел «запуск модулей» перечисляет команды запуска и
предоставляемые ими реализации слотов. «Модуль не выбран» означает отсутствие
выбора для данного слота; поведение в этом случае задаётся его контрактом.
«Методы Core» — операции, которые выбранная реализация может вызвать у Core.

Форматы:

- plan `text` — короткое описание сборки на русском языке;
- plan `json` — полные данные плана с техническими именами полей;
- `table` — компактные списки слотов, модулей, инструментов и предупреждений;
- `markdown` (по умолчанию для `inspect` и `inspect topology`) — отчёт, который можно сохранить или передать;
- topology `json` — снимок `TopologySnapshot`;
- `mermaid` — полная схема в формате Mermaid;
- `runtime` и `runtime-mermaid` — краткая схема хода в виде текста или Mermaid;
- `map` — текстовая карта подключений. В разделе `Dangling nodes` показаны
  первые 24 несвязанных узла; если их больше, последняя строка сообщает,
  сколько имён не показано.

`inspect topology` строит схему по конфигурации и рабочей папке, не подключаясь
к открытому чату. Для получения описаний инструментов команда может запустить
процессы модулей. Запрос на генерацию ответа модели она не отправляет.

## HTTP

Сервер возвращает план и схему только для активной сессии. Возьмите
абсолютный путь `session_dir` из ответа `POST /new-session` при создании чата
или `POST /resume` при открытии сохранённого. Передайте этот параметр ровно
один раз, закодировав путь для URL. Запросы ниже сами чат не открывают.

- `GET /inspect/plan?session_dir=<absolute-path>` — текущий план `AssemblyPlan` в JSON;
- `GET /inspect/topology?session_dir=<absolute-path>` — снимок `TopologySnapshot` в JSON;
- `GET /inspect/topology.mmd?session_dir=<absolute-path>` — полная схема Mermaid;
- `GET /inspect/topology.runtime?session_dir=<absolute-path>` — краткая схема хода;
- `GET /inspect/topology.runtime.mmd?session_dir=<absolute-path>` — та же схема в Mermaid;
- `GET /inspect/topology.map?session_dir=<absolute-path>` — текстовая карта.

Схема показывает связи компонентов, а не запись конкретного хода. Для
[анализа сохранённого хода](#анализ-сохранённого-хода) используйте
`GET /analysis?session_dir=<absolute-path>[&turn_id=<uuid>]`.
Если сервер требует токен, передайте его так же, как для остальных запросов.

## Данные Схемы

`TopologySnapshot` содержит:

- профиль, рабочий каталог, путь конфигурации и список загруженных файлов;
- номер сборки `module_epoch`;
- режим разрешений;
- выбранного поставщика модели, имя модели и режим потока ответов;
- основные слоты отдельно от поставщиков контекста и списка инструментов;
- доступные реализации модулей;
- зарегистрированные и включённые инструменты;
- связи между узлами схемы;
- предупреждения.

Поле источника реализации использует значения:

```text
builtin | process | config | unknown
```

- `process` — реализация из `[components.<id>.exports...]`;
- `builtin` — записи о встроенных операциях Core; это не способ регистрации
  встроенной реализации модели;
- `config` — запись, заданная конфигурацией;
- `unknown` — выбранное имя, которого нет в списке доступных реализаций.

При отсутствии выбора для слота Core не создаёт модуль с именем `none`
или `default`. Значение `active_module = null` прямо означает отсутствие выбора.

## Tools

Tool node показывает:

- name, description и JSON schema;
- `ToolSafety`;
- source;
- registered/enabled state.

Process tools имеют source `dynamic/process-module`. То, что модуль вернул
tool из `list`, ещё не делает его enabled: model-visible surface определяется
`tools.enabled`, policy и selection hooks.

В конструкторе сборки флаг `runtime_managed` отдельно от `enabled` показывает,
что доступность инструмента задаёт runtime, а не список `tools.enabled`.
Такие инструменты отображаются включёнными с недоступным переключателем;
их имена не добавляются в `tools.enabled` при сохранении. Уже записанное
в config имя сохраняется как есть. Для остальных инструментов переключатель,
счётчик и фильтр «Включённые» отражают текущий черновик `tools.enabled`;
отсутствующие в runtime, но выбранные в config имена остаются видны как
недоступные. `runtime_managed` описывает способ управления состоянием и не
меняет права инструмента, lifecycle или policy.
После сохранения отключённый обычный tool покидает исполняемый runtime
catalog, но остаётся в read-only inventory конструктора с `enabled=false`,
`registered=false`. Переключатель пакета позволяет включить его снова без
ручной правки файла. Наличие в inventory не разрешает исполнение и не
публикует tool модели.

## Edges

Graph различает:

- config -> active selection;
- slot -> active/available module;
- config -> enabled tool;
- tool registry -> registered tool;
- runtime dependencies между slots.

Нет native package origin. Topology graph остаётся contract/export projection:
каждый `slot/module_id` отражается как ordinary process source. Группировку
exports по общему launch/failure domain показывает read-only component section
страницы Configs (`GET /config`). `tool/reference.tools` не имеет особого
статуса.

## Warnings

Snapshot может сообщить:

- invalid active provider;
- несколько merged config files;
- unknown active module;
- error best-effort catalog/tool сборки;

Selected process failure при реальной сборке runtime остаётся hard error, а не
warning/fallback.

## Диагностика приложения

В стандартной поставке Desktop нет страницы «Архитектура сборки».
Карту можно реализовать отдельным [расширением протокола v4](https://github.com/Proteus-harness/Proteus-desktop-extensions/blob/main/PROTOCOL.md).
Для виджета `graph` с данными активного чата объявите обычную страницу
`"surfaces": {"page": {}}` и оставьте `dependencies.core` включённым.
Встроенные настройки (`embedded: true`) не получают сервер и сессию.

В Rust SDK с включённой опцией `http-api` вызов
`host.deferred_shared_api("/inspect/topology", &[])` сам добавляет `session_dir`
выбранного чата. Не дублируйте его в параметрах. Пока ответ не готов, SDK
может вернуть `HttpPending`.

При изменении схемы сверяйте проверки Core и потребителей по
[матрице изменений](../development/testing.md#evidence-matrix).

## Анализ сохранённого хода

Для диагностики сохранённого хода используйте HTTP API. Запрос не вызывает
`/resume`, не запускает процессные модули и не меняет активный чат.
Источник — canonical journal, а не текущий config или live SSE. HTTP
`/analysis` требует абсолютный `session_dir`; без `turn_id` выбирает последний
записанный ход. Неизвестный или некорректный идентификатор возвращает ошибку.
Живая сессия создаёт каталог с первой записью журнала; до этого `/analysis`
отвечает пустым списком ходов, а не ошибкой чтения каталога.
Ответ `AppSessionAnalysis` содержит краткий список ходов, `revision` последней
записи журнала и подробности только выбранного хода. DTO находятся в
`proteus-contracts::app_protocol::analysis`.

Запись шага модели содержит сохранённые инструкции, сообщения, инструменты,
ответ или ошибку и токены провайдера. Запросы
auxiliary model callbacks помечены отдельно. Это вход после подготовки Core, не сырой
HTTP-пакет провайдера; redaction журнала сохраняется. Отсутствие usage
не трактуется как нулевой расход.

Шаг инструмента объединяет запрос, подтверждение, решение и результат по
execution/call identity. Отсутствие результата не считается успешным
выполнением или доказательством отсутствия внешнего эффекта. Время шага
включает ожидание подтверждения. Сжатие истории показывает записанный отчёт.

Статус `unsettled` означает отсутствие `TurnSettled`
в снимке и сам по себе не доказывает, что процесс сейчас работает.

Порядок шагов соответствует journal sequence и не является графом причинных
зависимостей. Отдельные журналы peers и внутренние HTTP-повторы провайдера
не объединяются.

## Отличие От /config

`/config` — клиентская projection настроек и доступных UI choices.
`/inspect/plan` — неизменяемый чертёж текущего module epoch.
`/inspect/topology` — graph catalog-а и фактически зарегистрированных tools,
построенный из этого чертежа. Первый удобен для формы, второй — для ответа
«что хотим собрать», третий — «что подключено и почему».

Подробный contract плана:
[assembly-plan.md](../architecture/assembly-plan.md).
