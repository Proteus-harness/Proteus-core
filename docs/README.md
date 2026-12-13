# Документация Proteus Core

[Первый запуск](../README.md) · [Совместимость версий](compatibility.md) · [Возможности и ограничения](product/scope.md)

## Настройка и работа

| Задача | Где читать |
|---|---|
| Запустить Proteus | [Сборка CLI и Forge](guides/cli-build.md), [терминальный чат](guides/terminal.md), [Desktop](https://github.com/Proteus-harness/Proteus-desktop), [перенос на другой компьютер](guides/second-pc-bootstrap.md) |
| Настроить агента | [Профили и модели](guides/configuration.md), [формат файла](guides/configuration.md#формат-файла), [изображения](guides/images.md) |
| Проверить доступ | [Инструменты и разрешения](guides/security-and-policy.md), [MCP](guides/configuration.md#mcp) |
| Разобраться в истории | [Хранение чатов](guides/configuration.md#хранение-сессий), [события, HTTP и ACP](guides/runtime-and-events.md), [данные хода](architecture/canonical-turn-data.md) |
| Найти причину сбоя | [Диагностика сборки](guides/inspect.md), [воспроизведение ошибки](development/dogfood-gate.md) |

## Модули и клиенты

- [Архитектура](architecture/architecture.md), [сборка агента](architecture/assembly-plan.md)
  и [смена настроек во время работы](architecture/hot-swap.md).
- [Слоты](architecture/modules.md), [когда нужен новый слот](architecture/slot-governance.md),
  [протокол процессов](architecture/process-module-architecture.md) и [совместимость модулей](architecture/pack-contracts.md).
- [Rust SDK](guides/rust-module-sdk.md), [пример инструмента](../examples/modules/rust-tool/README.md)
  и [взаимодействие обработчиков с инструментами](architecture/hook-tool-operations.md).
- [Дочерние агенты](architecture/subagents.md) и [задачи без чата](architecture/execution-runtime.md).
- [Расширения Desktop](https://github.com/Proteus-harness/Proteus-desktop-extensions)
  и [их протокол](https://github.com/Proteus-harness/Proteus-desktop-extensions/blob/main/PROTOCOL.md).

## Разработка

- [Принципы работы](../AGENTS.md), [замысел](product/spec.md) и [направления развития](product/roadmap.md).
- [Выбор тестов](development/testing.md), [синтетические чаты](development/testing.md#тестовые-длинные-чаты),
  [замеры памяти](development/memory.md) и [проверка окон Linux](guides/background-gui.md).
- [Сравнение с Codex](development/codex-baseline.md).
