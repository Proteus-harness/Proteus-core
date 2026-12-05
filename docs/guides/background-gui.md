# Background GUI на Linux

Proteus может использовать локально установленный навык Codex `background-gui`
через его `scripts/bgui.py`. Это не плагин `Computer Use`: утилита запускает
отдельный Weston/niri и управляет окнами в нём, а не открытыми окнами рабочего
стола. Wayland, ввод и буфер обмена изолированы; файловая система и сеть — нет.

## Подключение

1. Проверьте установку: `python3 "$HOME/.codex/skills/background-gui/scripts/bgui.py" doctor`.
2. Возьмите [пример MCP-конфигурации](../../examples/configs/proteus.background-gui.example.toml).
   Замените оба пути в `args` абсолютными. Добавьте блок в отдельный
   профиль с моделью, [поддерживающей изображения](images.md), или подключите
   файл через `include`. В обычных профилях этот сервер не включён.
   Используйте режим `normal` с политикой, запрашивающей подтверждение для
   `RunsCommands`. Не добавляйте инструменты в `tools.enabled`: их обнаруживает MCP.
3. Запустите отдельный сеанс и приложение из вашего терминала:

   ```sh
   bgui="$HOME/.codex/skills/background-gui/scripts/bgui.py"
   python3 "$bgui" start --name 'Proteus · проверка UI' --width 1024 --height 768
   # Возьмите SESSION из поля session предыдущего ответа.
   python3 "$bgui" run "$SESSION" --cwd /absolute/project -- /absolute/path/to/app
   python3 "$bgui" watch "$SESSION"  # необязательно: наблюдение на workspace Agent
   PROTEUS_BACKGROUND_GUI_SESSION="$SESSION" /path/to/Proteus/proteus-native \
     /absolute/project --config /absolute/path/to/profile.toml
   ```

   Проверяйте обнаруженные инструменты и диагностику в **Addons → MCP**.
   Смена `SESSION` требует нового процесса Proteus: ID берётся из его
   окружения, а не из аргументов инструмента.

## Работа

`background_gui__windows` перечисляет окна; `background_gui__focus` выбирает
окно по ID. `background_gui__screenshot` отдаёт модели PNG всего приватного
экрана или выбранного окна. Для `click` и `move` берите координаты только из
снимка **всего** приватного экрана: начало координат оконного снимка другое.
`press_key`, `type_text` и `scroll` направляют ввод только в этот сеанс.
После изменения интерфейса сделайте свежий снимок и сверьте результат.

Снимки больше 1 МиБ отклоняются: выберите меньший экран или окно.
Временный PNG удаляется после ответа; сам снимок может попасть в историю
сессии Proteus и передаётся выбранному vision-провайдеру. Не открывайте в
этом сеансе секреты или личные данные. MCP не умеет запускать приложения,
переключаться на другой сеанс или останавливать его. После работы выполните
`python3 "$bgui" stop "$SESSION"`.
