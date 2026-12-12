# Документация Proteus

Для первого запуска откройте [README](../README.md). Для конкретной задачи выберите строку в таблице.
[Замысел](product/spec.md), [текущее состояние](product/scope.md) и [план](product/roadmap.md) описывают продукт.

## Куда Смотреть

| Задача | Документ |
|---|---|
| Установить и запустить Proteus | [Главный README](../README.md), [запуск на другой машине](guides/second-pc-bootstrap.md) |
| Работать с чатами из терминала | [Клиент `proteus tui`](guides/terminal.md) |
| Собрать и использовать приложение | [Приложение и расширения клиента](https://github.com/Proteus-harness/Proteus-desktop/blob/main/README.md) |
| Написать или обновить расширение приложения | [Пакеты](https://github.com/Proteus-harness/Proteus-desktop-extensions/blob/main/README.md), [протокол расширений](https://github.com/Proteus-harness/Proteus-desktop-extensions/blob/main/PROTOCOL.md) |
| Настроить профиль, модель и инструменты | [Конфигурация](guides/configuration.md) |
| Отправить изображение и понять его хранение | [Вход с изображениями](guides/images.md) |
| Смотреть и управлять отдельными тестовыми окнами на Linux | [Background GUI](guides/background-gui.md) |
| Разобраться в устройстве и ответственности частей системы | [Архитектура](architecture/architecture.md) |
| Разобрать возможности и ограничения исполнения вне чата | [Исполнение вне чата](architecture/execution-runtime.md) |
| Понять, как собирается и обновляется агент | [План сборки](architecture/assembly-plan.md), [обновление во время работы](architecture/hot-swap.md) |
| Добавить модуль или изменить слот | [Слоты и модули](architecture/modules.md), [запуск модулей](architecture/process-module-architecture.md), [правила добавления слота](architecture/slot-governance.md) |
| Написать внешний Rust tool | [Experimental Rust SDK](guides/rust-module-sdk.md), [самостоятельный starter](../examples/modules/rust-tool/README.md) |
| Разобрать операции hooks/tools и подготовку контекста | [Операции hooks и tools](architecture/hook-tool-operations.md) — действующая граница, checkpoint и replay |
| Проверить согласованность модулей | [Контракты между наборами модулей](architecture/pack-contracts.md) |
| Разобрать взаимодействие агентов | [Взаимодействие агентов](architecture/subagents.md) |
| Разобрать историю, события и повтор выполнения | [Работа во время выполнения](guides/runtime-and-events.md), [данные хода агента](architecture/canonical-turn-data.md) |
| Разобрать инструменты и запросы разрешений | [Инструменты и разрешения](guides/security-and-policy.md) |
| Проверить изменение | [Проверки](development/testing.md) |
| Ограничить расход памяти и проверить оптимизацию | [Расход ОЗУ](development/memory.md) |
| Сверить поведение с Codex | [База сравнения](development/codex-baseline.md) |
| Найти причину сбоя при запуске | [Диагностика](guides/inspect.md), [ручная проверка](development/dogfood-gate.md) |

Правила работы с репозиторием — в [AGENTS.md](../AGENTS.md).
