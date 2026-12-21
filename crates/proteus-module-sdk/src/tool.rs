//! Typed adapter for the existing tool/v1 contract; it defines no new slot.

use anyhow::{Context, Result, bail};
use proteus_contracts::{
    contracts::{
        PROCESS_TOOL_CONTRACT_VERSION, PROCESS_TOOL_INVOKE_METHOD, PROCESS_TOOL_LIST_METHOD,
        PROCESS_TOOL_TERMINAL_METHOD, ProcessComponentExportInitialize,
        ProcessComponentExportManifest, ProcessModuleComposition, ProcessModuleResponse,
        ProcessToolDefinition, ProcessToolInvokeInput, ProcessToolInvokeResponse,
        ProcessToolTerminalInput, TOOL_TERMINAL_FEATURE, ToolTerminalRequest, ToolTerminalResponse,
    },
    domain::{ToolResult, tool_validation::validate_tool_input_schema, validate_tool_call_args},
    process_module::ToolModuleHost,
};
use serde_json::Value;

use crate::{
    Export,
    hosts::{HostBridge, ToolHostBridge},
};

/// A pack of tools belonging to one configured process export.
///
/// Return ordinary domain failures as `Ok(ToolResult::error(..))`; return `Err`
/// for a failed module operation. Check `host.is_cancelled()` during long work.
/// Cancellation is cooperative; the host owns timeout/termination policy.
pub trait ToolModule: Send + Sync {
    fn supports_terminal_control(&self) -> bool {
        false
    }
    fn terminal_control(
        &self,
        _request: ToolTerminalRequest,
        _context: proteus_contracts::process_module::ToolModuleInvocationContext,
    ) -> Result<ToolTerminalResponse> {
        bail!("terminal control unsupported")
    }

    fn definitions(&self) -> Vec<ProcessToolDefinition>;

    fn invoke(
        &self,
        input: ProcessToolInvokeInput,
        host: &mut dyn ToolModuleHost,
    ) -> Result<ToolResult>;
}

pub struct ToolExport<T> {
    module_id: String,
    composition: ProcessModuleComposition,
    terminal_offered: bool,
    tools: T,
    definitions: Vec<ProcessToolDefinition>,
    // Positions sorted by exact name, without changing the public list order.
    names: Vec<usize>,
}

impl<T: ToolModule> ToolExport<T> {
    /// Bind one requested tool/v1 export. The factory must also check module_id
    /// and parse module_config before choosing its implementation.
    pub fn new(binding: ProcessComponentExportInitialize, tools: T) -> Result<Self> {
        if binding.slot != "tool" || binding.contract_version != PROCESS_TOOL_CONTRACT_VERSION {
            bail!("ToolExport requires tool/{PROCESS_TOOL_CONTRACT_VERSION}");
        }
        let definitions = tools.definitions();
        let mut names = std::collections::BTreeMap::new();
        for (index, definition) in definitions.iter().enumerate() {
            validate_tool_input_schema(&definition.spec).map_err(anyhow::Error::msg)?;
            if names.insert(definition.spec.name.as_str(), index).is_some() {
                bail!("tool definition name is repeated: {}", definition.spec.name);
            }
        }
        let names = names.into_values().collect();
        // The caller already selected and configured the implementation. The
        // live export needs neither the raw configuration nor unrelated features.
        Ok(Self {
            module_id: binding.module_id,
            composition: binding.composition,
            terminal_offered: binding
                .host_features
                .iter()
                .any(|feature| feature == TOOL_TERMINAL_FEATURE),
            tools,
            definitions,
            names,
        })
    }

    fn definition(&self, name: &str) -> Option<&ProcessToolDefinition> {
        let index = self
            .names
            .binary_search_by(|&index| self.definitions[index].spec.name.as_str().cmp(name))
            .ok()?;
        self.definitions.get(self.names[index])
    }
}

impl<T: ToolModule> Export for ToolExport<T> {
    fn manifest(&self) -> ProcessComponentExportManifest {
        ProcessComponentExportManifest {
            slot: "tool".into(),
            module_id: self.module_id.clone(),
            contract_version: PROCESS_TOOL_CONTRACT_VERSION.into(),
            composition: self.composition,
            module_features: if self.tools.supports_terminal_control() && self.terminal_offered {
                vec![TOOL_TERMINAL_FEATURE.to_owned()]
            } else {
                Vec::new()
            },
            config_schema: None,
        }
    }

    fn invoke(&self, method: &str, params: Value, host: &HostBridge) -> Result<Value> {
        match method {
            PROCESS_TOOL_TERMINAL_METHOD => {
                if !self.tools.supports_terminal_control() || !self.terminal_offered {
                    bail!("terminal control unsupported");
                }
                let input: ProcessToolTerminalInput = serde_json::from_value(params)?;
                Ok(serde_json::to_value(
                    self.tools.terminal_control(input.request, input.context)?,
                )?)
            }

            PROCESS_TOOL_LIST_METHOD => {
                if !params.is_null() {
                    bail!("tool list params must be null");
                }
                Ok(serde_json::to_value(ProcessModuleResponse::new(
                    self.definitions.as_slice(),
                ))?)
            }
            PROCESS_TOOL_INVOKE_METHOD => {
                let mut input: ProcessToolInvokeInput = serde_json::from_value(params)?;
                // Raw provider arguments are canonical when present. Validate
                // and execute the same value, matching Core's normalization.
                if let Some(raw) = input.call.raw_arguments.as_deref() {
                    input.call.args = serde_json::from_str(raw)?;
                }
                let definition = self
                    .definition(&input.call.name)
                    .ok_or_else(|| anyhow::anyhow!("unknown tool {}", input.call.name))?;
                if let Some(error) = validate_tool_call_args(&input.call, &definition.spec) {
                    bail!("{error}");
                }
                let call_id = input.call.id.clone();
                let mut result = self.tools.invoke(
                    input,
                    &mut ToolHostBridge(host.clone(), self.terminal_offered),
                )?;
                if result.call_id != call_id {
                    bail!("tool result call_id does not match the invocation");
                }
                // Keep the typed response schema, but do not serialize a
                // second copy of the tool's already owned stdout text.
                // As in ordinary JSON string serialization, do not keep
                // spare caller capacity alive while the writer is blocked.
                let output = std::mem::take(&mut result.output)
                    .into_boxed_str()
                    .into_string();
                let mut response = serde_json::to_value(ProcessToolInvokeResponse::new(result))?;
                let field = response
                    .get_mut("result")
                    .and_then(|result| result.get_mut("output"))
                    .context("typed tool response omitted its output field")?;
                *field = Value::String(output);
                Ok(response)
            }
            _ => bail!("unsupported tool method {method:?}"),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };

    use super::*;

    struct AlternatingTerminal(Arc<AtomicUsize>);

    impl ToolModule for AlternatingTerminal {
        fn supports_terminal_control(&self) -> bool {
            self.0.fetch_add(1, Ordering::Relaxed) % 2 == 0
        }

        fn definitions(&self) -> Vec<ProcessToolDefinition> {
            Vec::new()
        }

        fn invoke(
            &self,
            _: ProcessToolInvokeInput,
            _: &mut dyn ToolModuleHost,
        ) -> Result<ToolResult> {
            unreachable!("manifest tests never invoke a tool")
        }
    }

    #[test]
    fn tool_reply_moves_the_owned_output_without_changing_typed_wire_shape() -> Result<()> {
        use proteus_contracts::{
            contracts::ExecutionAttribution,
            domain::{
                SkillRuntimeSettings, ToolCall, ToolContent, ToolSafety, ToolSpec, new_execution_id,
            },
        };
        use serde_json::json;
        use std::{
            io,
            sync::{Mutex, atomic::AtomicBool},
        };

        struct ResultProbe(Mutex<Option<ToolResult>>);

        impl ToolModule for ResultProbe {
            fn definitions(&self) -> Vec<ProcessToolDefinition> {
                vec![ProcessToolDefinition {
                    spec: ToolSpec::new(
                        "lookup",
                        "Read a note",
                        json!({"type": "object"}),
                        ToolSafety::ReadOnly,
                    ),
                    model_visible: true,
                    user_command: None,
                }]
            }

            fn invoke(
                &self,
                _: ProcessToolInvokeInput,
                _: &mut dyn ToolModuleHost,
            ) -> Result<ToolResult> {
                Ok(self.0.lock().unwrap().take().expect("one fixture result"))
            }
        }

        let mut copied = [false; 2];
        for (index, (ok, spare)) in [(true, false), (false, false), (true, true)]
            .into_iter()
            .enumerate()
        {
            let mut output = "Привет 🦀\n\"\\".repeat(24 * 1024);
            if spare {
                output.reserve_exact(2 * 1024 * 1024);
            }
            let result = ToolResult::new(
                "ordinary-call".into(),
                ok,
                output,
                vec![ToolContent::Text {
                    text: "note detail".into(),
                }],
                (!ok).then(|| "ordinary domain error".to_owned()),
                json!({"timings": [1,2], "source": "workspace"}),
            );
            let address = result.output.as_ptr();
            let count = result.output.len();
            let legacy = serde_json::to_value(ProcessToolInvokeResponse::new(result.clone()))?;
            let expected = serde_json::to_vec(&legacy)?;
            let export = ToolExport::new(
                ProcessComponentExportInitialize::new(
                    "tool",
                    "fixture",
                    PROCESS_TOOL_CONTRACT_VERSION,
                    ProcessModuleComposition::OrderedMany,
                    json!({}),
                    Vec::<String>::new(),
                ),
                ResultProbe(Mutex::new(Some(result))),
            )?;
            let host = HostBridge::new(
                Arc::new(crate::transport::ModuleTransport::new(
                    1,
                    io::sink(),
                    1024 * 1024,
                    false,
                )),
                "h:1:1".into(),
                Arc::new(AtomicBool::new(false)),
                None,
            );
            let input = ProcessToolInvokeInput {
                call: ToolCall::new("ordinary-call", "lookup", json!({})),
                cwd: std::env::current_dir()?,
                attribution: ExecutionAttribution::detached(new_execution_id()),
                skills: SkillRuntimeSettings::default(),
            };
            let value = Export::invoke(
                &export,
                PROCESS_TOOL_INVOKE_METHOD,
                serde_json::to_value(input)?,
                &host,
            )?;
            assert!(
                serde_json::to_vec(&value)? == expected,
                "tool reply wire changed"
            );
            let Value::String(actual) = &value["result"]["output"] else {
                panic!("expected a string output");
            };
            assert_eq!(actual.len(), count);
            assert_eq!(
                actual.capacity(),
                count,
                "spare output storage was retained"
            );
            if !spare {
                copied[index] = actual.as_ptr() != address;
                eprintln!(
                    "tool ok={ok}: ordinary {count}-byte output copied={}",
                    copied[index]
                );
            }
        }
        assert_eq!(copied, [false, false], "typed result copied its output");
        Ok(())
    }

    #[test]
    fn manifest_keeps_identity_and_observes_live_terminal_support() {
        for offered in [false, true] {
            let calls = Arc::new(AtomicUsize::new(0));
            let binding = ProcessComponentExportInitialize::new(
                "tool",
                "fixture.ю",
                PROCESS_TOOL_CONTRACT_VERSION,
                ProcessModuleComposition::OrderedMany,
                serde_json::json!({"already_parsed": "fixture"}),
                ["fixture.other"]
                    .into_iter()
                    .chain(offered.then_some(TOOL_TERMINAL_FEATURE)),
            );
            let export = ToolExport::new(binding, AlternatingTerminal(Arc::clone(&calls))).unwrap();
            assert_eq!(calls.load(Ordering::Relaxed), 0);
            for supported in [true, false, true] {
                let manifest = export.manifest();
                assert_eq!(manifest.slot, "tool");
                assert_eq!(manifest.module_id, "fixture.ю");
                assert_eq!(manifest.contract_version, PROCESS_TOOL_CONTRACT_VERSION);
                assert_eq!(manifest.composition, ProcessModuleComposition::OrderedMany);
                assert_eq!(manifest.config_schema, None);
                assert_eq!(
                    manifest.module_features,
                    if offered && supported {
                        vec![TOOL_TERMINAL_FEATURE]
                    } else {
                        Vec::new()
                    },
                );
            }
            assert_eq!(calls.load(Ordering::Relaxed), 3);
        }
    }
}
