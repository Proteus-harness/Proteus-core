# Вход С Изображениями

В приложении изображения прикрепляются к сообщению кнопкой «+» в поле ввода,
вставкой из буфера и перетаскиванием файлов в чат; подробности — в
[руководстве приложения](https://github.com/Proteus-harness/Proteus-desktop/blob/main/README.md). Изображения также
передаются через HTTP API и stdio `send` (раздел «Вход И Хранение»).

Host принимает PNG, JPEG, WebP и GIF, до четырёх файлов суммарным размером
до 5 МиБ на сообщение. Допускается сообщение без текста. Ограничения
конкретной модели, включая обработку
анимированных GIF, остаются правилами её API. Автоматического OCR или замены
изображения текстом нет. Аудио и видео в этот вход пока не входят.

## Модель

Общий `ModelCapabilities.supports_image_input` определяет поддержку изображений
для выбранного `ModelRef`. Core отклоняет запрос с изображением к текстовой
модели до вызова provider implementation.

OpenAI Responses, OpenAI-compatible Responses и подписочный `openai_codex`
adapter кодируют изображение как `input_image` с Base64 data URL. Для них
поддержка объявляется явно в module config:

```toml
[module_config.model.openai.capabilities]
supports_image_input = true
```

Вместо `openai` нужен exact id выбранного model export. Поставляемые фрагменты
ChatGPT включают это свойство; общая основа OpenAI-compatible proxy остаётся
консервативной, пока конкретный профиль явно не объявит поддержку vision.
Anthropic Messages adapter объявляет поддержку и отправляет блок `image`
с `source.type = "base64"`. Reference `fake` остаётся текстовым.

## Просмотр файла проекта без графического сеанса

`image__view` возвращает модели само изображение и короткую строку с размерами.
Это отдельный stdio MCP для Linux. Он не снимает экран, не открывает окно,
не загружает URL и не требует [фонового GUI](background-gui.md).

1. Нужны модель с поддержкой изображений в ответах инструментов, `bwrap` с
   user namespaces и системный Python 3 с актуальным Pillow. Проверьте
   `/usr/bin/python3 -IB -c 'from PIL import Image, ImageOps'`.
2. Скопируйте [image_view.py](../../examples/mcp/image_view.py) в доверенный
   каталог вне проектов. В [примере](../../examples/configs/proteus.image-view.example.toml)
   замените оба пути к файлу и сверьте пути библиотек с вашей системой. Добавьте
   блок в профиль. Не задавайте `cwd`: текущий проект станет корнем просмотра.
   Процесс получает доступ к проекту на чтение, без записи и сети. Политика MCP
   `RunsCommands` сохраняется; не добавляйте инструмент в безусловный `allow`.
3. Перезапустите Core и проверьте `tools list` или **Дополнения → MCP**.
   Пример: «Посмотри `build/chat.png` и сравни поля кнопок». Для фрагмента
   передайте `{"path":"build/chat.png","crop":[0,0,380,87]}`. Это координаты
   слева и сверху, ширина и высота в пикселях оригинала после учёта EXIF.
   Координаты уменьшенного превью не подходят для управления мышью.

Поддерживаются PNG, JPEG, WebP и GIF (первый кадр), до 24 МиБ и 32 Мп.
Пути относительно проекта, без `..` и символических ссылок. `max_edge`
ограничивает длинную сторону: 128–2048, по умолчанию 1600, без увеличения.
Результат — PNG без исходных метаданных, до 1 МиБ. Если он не помещается,
используется JPEG с белым фоном и при необходимости меньшим разрешением.
Для точной проверки мелких элементов запрашивайте небольшой фрагмент.

Хотя просмотрщик работает локально, **запрошенные пиксели получает выбранный
провайдер модели**. Результат может сохраниться в истории. Не открывайте
секреты и личные данные; если нужно, выберите только безопасный фрагмент.

## Вход И Хранение

HTTP `SendRequest` и stdio `send` принимают текст и необязательный массив
`images`. Элемент — `ImageAttachment { name, mime_type, data }`, где `data`
содержит Base64 байтов файла. Для текстового сообщения массив пуст.
В Rust полный вход — `UserMessageInput`; `AgentRuntime::run_input` использует
тот же admission и Turn lifecycle, что текстовый `run`.

Host проверяет формат и общий размер до открытия Turn, сохраняет байты в
`<session_dir>/images/<sha256>` и создаёт canonical `ContentPart::Image`
с `ImageRef { id, name, mime_type, path }`. Без session persistence хранилище
располагается под корнем конфигурации либо workspace. Только наличие session
store обеспечивает cold history и resume.

Workflow получает изображения в canonical history, а `AgentTask.text`
содержит текст поручения. Слот и алгоритм workflow сохраняются. Через process
boundary и журнал идут ссылки, поэтому изображения не расходуют лимит
8 МиБ внутренних frames. Байты читает выбранная model implementation при
кодировании запроса; reference implementations используют один общий helper.
Права process exports и общий tool safety path не меняются.

Ссылки сохраняются в canonical history и journal. После перезапуска приложение
получает их в `AppTranscriptMessage.images`; авторизованный `/image` возвращает
байты по `session_dir` и `path=<sha256>`. Здесь `path` является идентификатором,
а не произвольным filesystem path. Исходные файлы владельца не нужны для resume.

Local hook `codex_compact` повторяет pinned upstream: в рабочем replacement
сохраняется текст recent user messages, а исторические image parts удаляются.
Image-only input сохраняет пустой текстовый anchor. Исходные refs и байты остаются
в journal/store. Текущий ввод при pre-turn compaction добавляется после сжатия
и сохраняет изображения. Ошибка capability validation возникает до model
exchange; она сохраняется в `TurnSettled` и cold history.

Доставка очереди передаёт canonical refs в `SteeringDelivered.images`. Live
transcript и reconnect snapshot показывают их до settlement; Base64 в событие
не добавляется. Исходный ввод модели и durable history используют те же refs.
