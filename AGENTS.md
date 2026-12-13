# Работа с Proteus Core

Core собирает агента из профиля, запускает процессы и отвечает за права,
отмену и историю. Публичные типы находятся в [proteus-contracts](crates/proteus-contracts),
реализации слотов — в [Proteus-modules](https://github.com/Proteus-harness/Proteus-modules).
Desktop, терминальный клиент и редакторы обращаются к Core через публичные интерфейсы.

- Для нового поведения сначала посмотрите [каталог слотов](docs/architecture/modules.md#слоты-и-их-выбор).
  Алгоритм и особенности провайдера обычно остаются в модуле.
  [Новый слот](docs/architecture/slot-governance.md) полезен, когда у Core появляется отдельная задача.
- Права вызова зависят от слота и контекста. Инструменты проходят через
  `ToolRegistry`, `ApprovalPolicy` и `ToolSafety`. [Права процесса в ОС](docs/guides/security-and-policy.md)
  задаются отдельно.
- При изменении общего формата сверьте [совместимость](docs/compatibility.md)
  и проверьте обе стороны обмена. Для профилей, повторяющих поведение других
  агентов, сравнивайте конкретные сценарии и ошибки.
- Выбирайте [проверки](docs/development/testing.md) по изменённому поведению.
  Начать можно с `./scripts/test.py -p proteus-core --test cli_dispatch`.
  Производительность сравнивайте на одинаковой нагрузке.

[Запуск](README.md) · [Карта документации](docs/README.md) · [Направления развития](docs/product/roadmap.md)
