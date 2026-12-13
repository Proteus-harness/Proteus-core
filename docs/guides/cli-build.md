# Сборка CLI из исходников

Для [обычной установки](../../README.md#установка-cli) выполните `./install.sh`.
Ниже команды запускаются из корня Proteus-core.

## Пример без установки

Для тестовой модели нужны Git, Rust, Python 3.11+, компилятор C, ripgrep
и на Linux x86_64 линкер LLD. Сборка загружает зависимости, но для запроса
не нужны ключ API, Node.js и npm.

```bash
cargo build --locked -p proteus-core --bin proteus --target-dir target
python3 scripts/build_module.py --bundle target/example-runtime
PATH="$PWD/target/example-runtime/bin:$PATH" \
  ./target/debug/proteus --config examples/configs/proteus.example.toml "Покажи пример ответа"
```

Ожидается ответ `Fake final answer.`. [Профиль](../../examples/configs/proteus.example.toml)
использует самостоятельные модули, включая хранилище чатов `conversation`.
Без `--bundle` команда `python3 scripts/build_module.py --target-dir target`
собирает только `proteus-reference-module` для [тестов](../development/testing.md).

И установщик, и скрипт сборки ищут исходники модулей в одном порядке.

1. Каталог из `PROTEUS_MODULES_SOURCE`, если переменная задана.
2. Соседний репозиторий `../Proteus-modules`, если в нём есть `Cargo.toml`.
3. Копия в `target/sources/modules`, которую скрипт скачивает и переключает
   на ревизию из [repositories.json](../../repositories.json).

При ошибке совместимости проверьте сначала выбранный каталог и ревизию.
Локальные исходники имеют приоритет над закреплённой версией.

## Сборка с Forge

[Forge v0.1.4](https://github.com/0xtlt/forge/releases/tag/v0.1.4) заменяет
бэкенд кодогенерации `rustc`, но сохраняет Cargo и `Cargo.lock`. В этом режиме
используется Rust 1.100.1. Обычные команды Cargo и CI не меняются.
Экспериментальный режим проверяется на Linux x86-64.

Из корня Core:

```sh
./scripts/with-forge cargo build --locked --release -p proteus-core
./scripts/with-forge ./scripts/test.py -p proteus-core --test cli_dispatch
./scripts/with-forge ./install.sh
```

Обёртка использует локальный пилот из `.local/forge-pilot`, если он есть.
Без него установите указанную версию по инструкции Forge в `~/.forge` и
установите Rust 1.100.1 через `rustup`. Для других путей можно передать
`FORGE_HOME`, `FORGE_CARGO` и `FORGE_RUSTC`. Результаты хранятся в
`target/forge-v0.1.4` (или в явно заданном `CARGO_TARGET_DIR`). Обёртка
поддерживает прежний пилот 0.1.3 с его каталогом `target/forge`. Forge может оставить
часть крейтов на LLVM; причины он пишет в журнал сборки.
При установке этот режим действует и на сборку модулей. Для сборки из рабочего
checkout задайте `PROTEUS_MODULES_SOURCE` абсолютным путём.
Для portable-поставки на Forge используйте
[режим сборки Desktop](https://github.com/Proteus-harness/Proteus-desktop/blob/main/BUILDING.md#сборка-с-forge).
