use std::fmt::Write as _;

use super::{AssemblyCheckSeverity, AssemblyExportUse, AssemblyModuleSource, AssemblyPlan};

/// Человекочитаемый план: только решения, которые полезны перед запуском.
/// Полное описание разрешённых операций остаётся доступно в JSON.
pub fn render_assembly_plan(plan: &AssemblyPlan) -> String {
    let mut out = format!("План сборки v{}", plan.schema_version);
    let state = if plan.is_valid() {
        "готов к запуску"
    } else {
        "запуск заблокирован"
    };
    write!(
        out,
        "\nсостояние: {state}\nпрофиль: {}\nрабочий каталог: {}\nконфигурация: ",
        plan.profile,
        plan.cwd.display()
    )
    .unwrap();
    match &plan.config_path {
        Some(path) => write!(out, "{}", path.display()).unwrap(),
        None => out.push_str("(по умолчанию)"),
    }
    if let Some(model) = &plan.model {
        write!(
            out,
            "\nмодель: {}/{} (профиль {})",
            model.provider, model.name, model.profile_id
        )
        .unwrap();
    } else {
        out.push_str("\nмодель: не выбрана");
    }
    write!(out, "\nрежим разрешений: {:?}", plan.permission_mode).unwrap();

    out.push_str("\nслоты:");
    for slot in plan.slots.iter().filter(|slot| slot.id != "hook") {
        write!(out, "\n  {}: ", slot.id).unwrap();
        match (&slot.module_id, &slot.source, &slot.component_id) {
            (Some(module_id), Some(source), Some(component_id)) => {
                write!(
                    out,
                    "{module_id} [{}; процесс {component_id}]",
                    source_label(source)
                )
                .unwrap();
            }
            (Some(module_id), Some(source), None) => {
                write!(out, "{module_id} [источник: {}]", source_label(source)).unwrap();
            }
            (Some(module_id), None, _) => out.push_str(module_id),
            (None, _, _) => out.push_str("(модуль не выбран)"),
        }
    }

    out.push_str("\nобработчики hook (порядок вызова): ");
    push_joined(&mut out, &plan.hooks, " -> ");
    out.push_str("\nзапуск модулей:");
    if plan.components.is_empty() {
        out.push_str("\n  (нет)");
    } else {
        for component in &plan.components {
            write!(out, "\n  {}: {}", component.id, component.command).unwrap();
            for export in &component.exports {
                let use_state = match export.use_state {
                    AssemblyExportUse::Selected => "выбрана",
                    AssemblyExportUse::Included => "подключена",
                    AssemblyExportUse::Available => "доступна",
                };
                write!(
                    out,
                    "\n    {}/{} [{}; контракт {}; методы Core: ",
                    export.slot, export.module_id, use_state, export.contract_version
                )
                .unwrap();
                if export.host_methods.is_empty() {
                    out.push_str("нет");
                } else {
                    push_joined(&mut out, &export.host_methods, ", ");
                }
                out.push(']');
            }
        }
    }

    out.push_str("\nзапрошенные инструменты:");
    if plan.tools.requested.is_empty() {
        out.push_str("\n  (нет)");
    } else {
        for name in &plan.tools.requested {
            write!(out, "\n  - {name}").unwrap();
        }
    }

    out.push_str("\nпроверки:");
    if plan.checks.is_empty() {
        out.push_str("\n  ошибок нет");
    } else {
        for check in &plan.checks {
            let level = match check.severity {
                AssemblyCheckSeverity::Warning => "предупреждение",
                AssemblyCheckSeverity::Error => "ошибка",
            };
            write!(out, "\n  {level} [{}]: {}", check.code, check.message).unwrap();
        }
    }
    out
}

fn push_joined(out: &mut String, items: &[String], separator: &str) {
    if let Some((first, rest)) = items.split_first() {
        out.push_str(first);
        for item in rest {
            out.push_str(separator);
            out.push_str(item);
        }
    }
}

fn source_label(source: &AssemblyModuleSource) -> &'static str {
    match source {
        AssemblyModuleSource::Builtin => "Core",
        AssemblyModuleSource::Process => "внешняя программа",
        AssemblyModuleSource::Config => "конфигурация",
        AssemblyModuleSource::Unknown => "неизвестен",
    }
}
