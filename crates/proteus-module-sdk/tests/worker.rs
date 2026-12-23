mod support;

use std::{
    io::{BufRead, BufReader, Write},
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    thread,
    time::Duration,
};

use anyhow::{Result, bail};
use proteus_module_sdk::{
    Export,
    contracts::{
        contracts::{
            ExecutionAttribution, ProcessComponentExportInitialize, ProcessComponentInitialize,
            ProcessInvocationLineage, ProcessModuleCancel, ProcessModuleCancelCause,
            ProcessModuleComposition, ProcessToolDefinition, ProcessToolInvokeInput,
            ProcessToolListResponse, ToolUserCommand,
        },
        domain::{
            SkillRuntimeSettings, ToolCall, ToolResult, ToolSafety, ToolSpec, new_execution_id,
        },
        process_module::ToolModuleHost,
    },
    tool::{ToolExport, ToolModule},
};
use serde_json::{Value, json};

struct Probe;

impl ToolModule for Probe {
    fn definitions(&self) -> Vec<ProcessToolDefinition> {
        vec![ProcessToolDefinition {
            spec: ToolSpec::new(
                "probe",
                "SDK worker test tool",
                json!({"type":"object", "required":["mode"], "properties":{
                    "mode":{"type":"string"}
                }, "additionalProperties":false}),
                ToolSafety::ReadOnly,
            ),
            model_visible: true,
            user_command: None,
        }]
    }

    fn invoke(
        &self,
        input: ProcessToolInvokeInput,
        host: &mut dyn ToolModuleHost,
    ) -> Result<ToolResult> {
        let output = match input.call.args["mode"].as_str().unwrap() {
            "panic" => panic!("fixture-only plugin panic detail"),
            "error" => bail!("synthetic module failure"),
            "domain_error" => return Ok(ToolResult::error(input.call.id, "ordinary tool failure")),
            "callback" => host.conversation_snapshot_json()?,
            "deadline_probe" => match host
                .invocation()
                .and_then(|invocation| invocation.deadline())
            {
                Some(deadline) if std::time::Instant::now() >= deadline => "elapsed".into(),
                Some(_) => "active".into(),
                None => "absent".into(),
            },
            "nested" => host.execute_tool_json(serde_json::to_string(&ToolCall::new(
                "child-tool-call",
                "probe",
                json!({"mode":"ok"}),
            ))?)?,
            "wait" => {
                // Synchronize the host before waiting cooperatively; no sleeps in
                // the test can substitute for proof the invocation actually began.
                host.conversation_snapshot_json()?;
                while !host.is_cancelled()? {
                    thread::sleep(Duration::from_millis(1));
                }
                "cancellation observed".into()
            }
            mode => mode.to_owned(),
        };
        Ok(ToolResult::ok(input.call.id, output))
    }
}

fn binding() -> ProcessComponentExportInitialize {
    ProcessComponentExportInitialize::new(
        "tool",
        "probe",
        "v1",
        ProcessModuleComposition::OrderedMany,
        json!({}),
        Vec::<String>::new(),
    )
}

fn factory(binding: ProcessComponentExportInitialize) -> Result<Box<dyn Export>> {
    if binding.module_id != "probe" || binding.module_config != json!({}) {
        bail!("unsupported export identity or config");
    }
    Ok(Box::new(ToolExport::new(binding, Probe)?))
}

struct Worker {
    writer: Option<support::Writer>,
    reader: BufReader<support::Reader>,
    worker: Option<thread::JoinHandle<Result<()>>>,
}

impl Worker {
    fn new() -> Self {
        Self::with_factory(factory)
    }

    fn with_factory(
        factory: impl Fn(ProcessComponentExportInitialize) -> Result<Box<dyn Export>> + Send + 'static,
    ) -> Self {
        let (worker_reader, host_writer) = support::stream();
        let (host_reader, worker_writer) = support::stream();
        let task = thread::spawn(move || {
            proteus_module_sdk::serve(BufReader::new(worker_reader), worker_writer, factory)
        });
        Self {
            reader: BufReader::new(host_reader.with_timeout()),
            writer: Some(host_writer),
            worker: Some(task),
        }
    }

    fn send(&mut self, frame: Value) {
        serde_json::to_writer(self.writer.as_mut().unwrap(), &frame).unwrap();
        self.writer.as_mut().unwrap().write_all(b"\n").unwrap();
        self.writer.as_mut().unwrap().flush().unwrap();
    }

    fn read(&mut self) -> Value {
        let mut line = String::new();
        assert_ne!(
            self.reader.read_line(&mut line).unwrap(),
            0,
            "worker closed stdout"
        );
        serde_json::from_str(&line).unwrap()
    }

    fn initialize(&mut self) {
        self.send(json!({"jsonrpc":"2.0", "id":"h:7:0", "method":"initialize",
            "params":ProcessComponentInitialize::new("sdk-test", [binding()])}));
        let response = self.read();
        assert_eq!(response["id"], "h:7:0");
        assert_eq!(
            response["result"]["protocol_version"],
            "proteus.component/v1"
        );
        assert_eq!(response["result"]["exports"][0]["module_id"], "probe");
    }

    fn invoke(&mut self, id: &str, mode: &str) {
        self.invoke_with_lineage(id, mode, ProcessInvocationLineage::root(id));
    }

    fn invoke_with_lineage(&mut self, id: &str, mode: &str, lineage: ProcessInvocationLineage) {
        let input = ProcessToolInvokeInput {
            call: ToolCall::new(format!("tool-{id}"), "probe", json!({"mode":mode})),
            cwd: std::env::current_dir().unwrap(),
            attribution: ExecutionAttribution::detached(new_execution_id()),
            skills: SkillRuntimeSettings::default(),
        };
        self.send(
            json!({"jsonrpc":"2.0", "id":id, "method":"invoke", "params":{
                "export":{"slot":"tool", "module_id":"probe"}, "lineage":lineage, "params":input,
            }}),
        );
    }
}

impl Drop for Worker {
    fn drop(&mut self) {
        self.writer.take();
        if let Some(task) = self.worker.take() {
            let outcome = task.join();
            if !thread::panicking() {
                outcome.unwrap().unwrap();
            }
        }
    }
}

fn invocation_deadline_probe(worker: &mut Worker, id: &str, budget: Option<u64>) -> Value {
    let input = ProcessToolInvokeInput {
        call: ToolCall::new(
            format!("tool-{id}"),
            "probe",
            json!({"mode":"deadline_probe"}),
        ),
        cwd: std::env::current_dir().unwrap(),
        attribution: ExecutionAttribution::detached(new_execution_id()),
        skills: SkillRuntimeSettings::default(),
    };
    let mut frame = json!({"jsonrpc":"2.0", "id":id, "method":"invoke", "params":{
        "export":{"slot":"tool", "module_id":"probe"},
        "lineage":ProcessInvocationLineage::root(id), "params":input,
    }});
    if let Some(ms) = budget {
        frame["params"]["budget_ms"] = json!(ms);
    }
    worker.send(frame);
    worker.read()["result"]["result"]["output"].clone()
}

#[test]
fn sdk_worker_compares_optional_invocation_window_without_changing_format() {
    let mut worker = Worker::new();
    worker.initialize();
    assert_eq!(
        invocation_deadline_probe(&mut worker, "h:7:1", None),
        "absent"
    );
    assert_eq!(
        invocation_deadline_probe(&mut worker, "h:7:2", Some(0)),
        "elapsed"
    );
    assert_eq!(
        invocation_deadline_probe(&mut worker, "h:7:3", Some(5_000)),
        "active"
    );
}

#[test]
fn actual_wire_handshake_list_and_detached_tool_invocation() {
    let mut worker = Worker::new();
    worker.initialize();
    worker.send(
        json!({"jsonrpc":"2.0", "id":"h:7:1", "method":"list", "params":{
            "export":{"slot":"tool","module_id":"probe"},
            "lineage":ProcessInvocationLineage::root("h:7:1"), "params":null,
        }}),
    );
    let list = worker.read();
    assert_eq!(list["result"]["result"][0]["spec"]["name"], "probe");
    worker.invoke("h:7:2", "ok");
    let response = worker.read();
    assert_eq!(response["result"]["result"]["call_id"], "tool-h:7:2");
    assert_eq!(response["result"]["result"]["output"], "ok");
}

#[test]
fn list_reuses_the_validated_catalog_and_matches_the_owned_wire_response() {
    struct Catalog {
        definitions: Vec<ProcessToolDefinition>,
        calls: Arc<AtomicUsize>,
    }

    impl ToolModule for Catalog {
        fn definitions(&self) -> Vec<ProcessToolDefinition> {
            self.calls.fetch_add(1, Ordering::Relaxed);
            self.definitions.clone()
        }

        fn invoke(
            &self,
            input: ProcessToolInvokeInput,
            _: &mut dyn ToolModuleHost,
        ) -> Result<ToolResult> {
            Ok(ToolResult::ok(input.call.id, "fixture"))
        }
    }

    let mut definitions = Probe.definitions();
    for number in 0..24 {
        let name = format!("probe-{number}");
        let mut spec = ToolSpec::new(
            name.clone(),
            "Описание 🧪".repeat(2048),
            json!({"type":"object","properties":{"part":{"type":"string",
                "description":"synthetic description"}}, "additionalProperties":false}),
            ToolSafety::ReadOnly,
        );
        spec.metadata = json!({"part": [null, {"пример": [1.5, false]}]});
        definitions.push(ProcessToolDefinition {
            spec,
            model_visible: number % 2 == 0,
            user_command: (number % 2 == 1).then(|| ToolUserCommand {
                name,
                description: "Пример".into(),
                arguments: "{}".into(),
            }),
        });
    }
    let expected = serde_json::to_value(ProcessToolListResponse::new(definitions.clone()))
        .unwrap()
        .to_string();
    let calls = Arc::new(AtomicUsize::new(0));
    let worker_calls = calls.clone();
    let mut worker = Worker::with_factory(move |binding| {
        Ok(Box::new(ToolExport::new(
            binding,
            Catalog {
                definitions: definitions.clone(),
                calls: worker_calls.clone(),
            },
        )?))
    });
    worker.initialize();

    for (id, args) in [
        ("h:7:1", Value::Null),
        ("h:7:2", json!({})),
        ("h:7:3", Value::Null),
    ] {
        worker.send(json!({"jsonrpc":"2.0", "id":id, "method":"list", "params":{
            "export":{"slot":"tool","module_id":"probe"},
            "lineage":ProcessInvocationLineage::root(id), "params":args,
        }}));
        let response = worker.read();
        assert_eq!(response["id"], id);
        if args.is_null() {
            assert_eq!(response["result"].to_string(), expected);
        } else {
            assert_eq!(
                response["error"]["message"],
                "tool list params must be null"
            );
        }
    }
    assert_eq!(calls.load(Ordering::Relaxed), 1);
}

#[test]
fn module_error_is_terminal_but_does_not_destroy_component() {
    let mut worker = Worker::new();
    worker.initialize();
    worker.invoke("h:7:1", "error");
    let failed = worker.read();
    assert_eq!(failed["error"]["code"], -32000);
    assert!(
        failed["error"]["message"]
            .as_str()
            .unwrap()
            .contains("synthetic module failure")
    );
    worker.invoke("h:7:2", "domain_error");
    let failed_tool = worker.read();
    assert_eq!(failed_tool["result"]["result"]["ok"], false);
    assert_eq!(
        failed_tool["result"]["result"]["error"],
        "ordinary tool failure"
    );
    worker.invoke("h:7:3", "ok");
    assert_eq!(worker.read()["result"]["result"]["ok"], true);
}

// Configured export order is intentionally not name order.
struct CatalogProbe;

impl ToolModule for CatalogProbe {
    fn definitions(&self) -> Vec<ProcessToolDefinition> {
        [
            ("write_note", "body"),
            ("ReadNote", "path"),
            ("read_note", "name"),
        ]
        .into_iter()
        .map(|(name, field)| ProcessToolDefinition {
            spec: ToolSpec::new(
                name,
                "SDK catalog fixture",
                json!({
                    "type": "object",
                    "required": [field],
                    "properties": { (field): {"type": "string"} },
                    "additionalProperties": false,
                }),
                ToolSafety::ReadOnly,
            ),
            model_visible: true,
            user_command: None,
        })
        .collect()
    }

    fn invoke(
        &self,
        input: ProcessToolInvokeInput,
        _: &mut dyn ToolModuleHost,
    ) -> Result<ToolResult> {
        Ok(ToolResult::ok(input.call.id, input.call.name))
    }
}

#[test]
fn catalog_lookup_uses_exact_name_and_schema_without_changing_list_order() {
    let mut worker =
        Worker::with_factory(|binding| Ok(Box::new(ToolExport::new(binding, CatalogProbe)?)));
    worker.initialize();
    worker.send(
        json!({"jsonrpc":"2.0", "id":"h:7:1", "method":"list", "params":{
            "export":{"slot":"tool","module_id":"probe"},
            "lineage":ProcessInvocationLineage::root("h:7:1"), "params":null,
        }}),
    );
    let list = worker.read();
    let names = list["result"]["result"]
        .as_array()
        .unwrap()
        .iter()
        .map(|entry| entry["spec"]["name"].as_str().unwrap())
        .collect::<Vec<_>>();
    assert_eq!(names, ["write_note", "ReadNote", "read_note"]);
    for (sequence, name, field, success) in [
        (2, "read_note", "name", true),
        (3, "ReadNote", "path", true),
        (4, "read_note", "path", false),
        (5, "read", "name", false),
    ] {
        let id = format!("h:7:{sequence}");
        let input = ProcessToolInvokeInput {
            call: ToolCall::new(format!("tool-{id}"), name, json!({ (field): "note" })),
            cwd: std::env::current_dir().unwrap(),
            attribution: ExecutionAttribution::detached(new_execution_id()),
            skills: SkillRuntimeSettings::default(),
        };
        worker.send(json!({"jsonrpc":"2.0", "id":id, "method":"invoke", "params":{
            "export":{"slot":"tool","module_id":"probe"}, "lineage":ProcessInvocationLineage::root(&id),
            "params":input,
        }}));
        let response = worker.read();
        assert_eq!(response["id"], id);
        if success {
            assert_eq!(response["result"]["result"]["output"], name);
        } else {
            assert_eq!(response["error"]["code"], -32000);
        }
    }
}

#[test]
fn callback_has_invocation_identity_and_nested_dispatch_is_reentrant() {
    let mut worker = Worker::new();
    worker.initialize();
    worker.invoke("h:7:1", "nested");
    let callback = worker.read();
    assert_eq!(
        callback["method"],
        proteus_module_sdk::contracts::contracts::OPERATION_HOST_EXECUTE_TOOL_METHOD
    );
    assert_eq!(callback["params"]["invocation_id"], "h:7:1");
    assert!(callback["id"].as_str().unwrap().starts_with("m:7:"));
    worker.invoke_with_lineage(
        "h:7:2",
        "ok",
        ProcessInvocationLineage {
            root_invocation_id: "h:7:1".into(),
            parent_invocation_id: Some("h:7:1".into()),
            depth: 1,
        },
    );
    let nested = worker.read();
    assert_eq!(nested["id"], "h:7:2");
    assert_eq!(nested["result"]["result"]["output"], "ok");
    worker.send(json!({"jsonrpc":"2.0", "id":callback["id"], "result":{"output":"child result"}}));
    let parent = worker.read();
    assert_eq!(parent["id"], "h:7:1");
    assert_eq!(
        parent["result"]["result"]["output"],
        "{\"output\":\"child result\"}"
    );
}

#[cfg(panic = "unwind")]
#[test]
fn plugin_panic_produces_a_terminal_error_and_disables_the_worker() {
    let mut worker = Worker::with_factory(|binding| Ok(Box::new(ToolExport::new(binding, Probe)?)));
    let mut sibling = binding();
    sibling.module_id = "sibling".into();
    worker.send(json!({
        "jsonrpc": "2.0", "id": "h:7:0", "method": "initialize",
        "params": ProcessComponentInitialize::new("sdk-test", [binding(), sibling]),
    }));
    assert_eq!(
        worker.read()["result"]["exports"].as_array().unwrap().len(),
        2
    );

    worker.invoke("h:7:1", "callback");
    let callback = worker.read();
    assert_eq!(callback["params"]["invocation_id"], "h:7:1");

    worker.invoke("h:7:2", "panic");
    let failed = worker.read();
    assert_eq!(failed["id"], "h:7:2");
    assert_eq!(failed["error"]["code"], -32000);
    let message = failed["error"]["message"].as_str().unwrap();
    assert!(message.contains("module invocation panicked"));
    assert!(!message.contains("fixture-only plugin panic detail"));

    worker.send(json!({
        "jsonrpc": "2.0", "id": callback["id"], "result": {"messages": []},
    }));
    let pending = worker.read();
    assert_eq!(pending["id"], "h:7:1");
    assert_eq!(pending["error"]["code"], -32000);
    assert_eq!(
        pending["error"]["message"],
        "component unavailable after a panic"
    );

    // This mode would visibly call the host if the failed worker ran it.
    worker.invoke("h:7:3", "callback");
    let next = worker.read();
    assert_eq!(next["id"], "h:7:3");
    assert_eq!(next["error"]["code"], -32000);
    assert!(
        next["error"]["message"]
            .as_str()
            .unwrap()
            .contains("unavailable after a panic")
    );

    worker.send(json!({
        "jsonrpc": "2.0", "id": "h:7:4", "method": "list", "params": {
            "export": {"slot": "tool", "module_id": "sibling"},
            "lineage": ProcessInvocationLineage::root("h:7:4"), "params": null,
        },
    }));
    let sibling = worker.read();
    assert_eq!(sibling["id"], "h:7:4");
    assert_eq!(sibling["error"]["code"], -32000);
    assert_eq!(
        sibling["error"]["message"],
        "component unavailable after a panic"
    );
}

#[test]
fn targeted_cancel_preserves_other_invocation_and_component() {
    let mut worker = Worker::new();
    worker.initialize();
    worker.invoke("h:7:1", "wait");
    let waiting = worker.read();
    assert_eq!(waiting["params"]["invocation_id"], "h:7:1");
    worker.send(json!({"jsonrpc":"2.0", "id":waiting["id"], "result":null}));
    worker.invoke("h:7:2", "callback");
    let other = worker.read();
    assert_eq!(other["params"]["invocation_id"], "h:7:2");
    worker.send(
        json!({"jsonrpc":"2.0", "method":"$/cancelRequest", "params":ProcessModuleCancel::new("h:7:1", ProcessModuleCancelCause::User)}),
    );
    worker.send(json!({"jsonrpc":"2.0", "id":other["id"], "result":{"messages":[]}}));
    let mut results = [worker.read(), worker.read()];
    results.sort_by_key(|response| response["id"].as_str().unwrap().to_owned());
    assert_eq!(results[0]["id"], "h:7:1");
    assert_eq!(results[0]["error"]["code"], -32800);
    assert_eq!(results[1]["id"], "h:7:2");
    assert_eq!(
        results[1]["result"]["result"]["output"],
        "{\"messages\":[]}"
    );
    worker.invoke("h:7:3", "ok");
    assert_eq!(worker.read()["result"]["result"]["ok"], true);
}

#[test]
fn old_wire_version_and_unrecognized_exports_fail_closed() {
    for (version, module_id, config) in [
        ("v3", "probe", json!({})),
        ("v1", "probe", json!({})),
        ("proteus.component/v1", "not-provided", json!({})),
        ("proteus.component/v1", "probe", json!({"unknown": true})),
    ] {
        let mut requested = binding();
        requested.module_id = module_id.into();
        requested.module_config = config;
        let mut initialize = ProcessComponentInitialize::new("sdk-test", [requested]);
        initialize.protocol_version = version.into();
        let line = format!(
            "{}\n",
            json!({"jsonrpc":"2.0", "id":"h:1:0", "method":"initialize", "params":initialize})
        );
        proteus_module_sdk::serve(std::io::Cursor::new(line), std::io::sink(), factory)
            .expect_err("unsupported handshake must fail");
    }
}

#[test]
fn invalid_input_and_cross_slot_method_never_reach_handler() {
    let mut worker = Worker::new();
    worker.initialize();
    for (id, method, params) in [
        ("h:7:1", "stream", Value::Null),
        ("h:7:2", "list", json!({})),
    ] {
        worker.send(json!({"jsonrpc":"2.0", "id":id, "method":method, "params":{
            "export":{"slot":"tool","module_id":"probe"},
            "lineage":ProcessInvocationLineage::root(id), "params":params,
        }}));
        assert_eq!(worker.read()["error"]["code"], -32000);
    }
}

#[test]
fn raw_arguments_are_validated_and_executed_as_the_same_value() {
    let mut worker = Worker::new();
    worker.initialize();
    let input = ProcessToolInvokeInput {
        call: ToolCall::new("raw-call", "probe", json!({}))
            .with_raw_arguments(r#"{"mode":"from-raw"}"#),
        cwd: std::env::current_dir().unwrap(),
        attribution: ExecutionAttribution::detached(new_execution_id()),
        skills: SkillRuntimeSettings::default(),
    };
    worker.send(
        json!({"jsonrpc":"2.0", "id":"h:7:1", "method":"invoke", "params":{
            "export":{"slot":"tool", "module_id":"probe"},
            "lineage":ProcessInvocationLineage::root("h:7:1"), "params":input,
        }}),
    );
    assert_eq!(worker.read()["result"]["result"]["output"], "from-raw");
}

struct ClosingProbe(std::sync::mpsc::Sender<(bool, bool)>);

impl ToolModule for ClosingProbe {
    fn definitions(&self) -> Vec<ProcessToolDefinition> {
        Probe.definitions()
    }

    fn invoke(
        &self,
        input: ProcessToolInvokeInput,
        host: &mut dyn ToolModuleHost,
    ) -> Result<ToolResult> {
        assert!(
            host.conversation_snapshot_json().is_err(),
            "pending callback must wake on shutdown"
        );
        let canceled = host.is_cancelled()?;
        // A callback begun after shutdown must fail immediately as well. It
        // cannot enter the drained map and wait for a reader that has returned.
        let subsequent_callback_failed = host.conversation_snapshot_json().is_err();
        self.0.send((canceled, subsequent_callback_failed))?;
        Ok(ToolResult::ok(input.call.id, "closed"))
    }
}

#[test]
fn eof_and_parse_failure_cancel_active_work_and_release_callback_waiters() {
    for malformed in [false, true] {
        let (worker_reader, mut host_writer) = support::stream();
        let (host_reader, worker_writer) = support::stream();
        let (done_sender, done_receiver) = std::sync::mpsc::channel();
        let task = thread::spawn(move || {
            proteus_module_sdk::serve(
                BufReader::new(worker_reader),
                worker_writer,
                move |binding| {
                    Ok(Box::new(ToolExport::new(
                        binding,
                        ClosingProbe(done_sender.clone()),
                    )?))
                },
            )
        });
        let mut reader = BufReader::new(host_reader.with_timeout());
        let initialize = json!({"jsonrpc":"2.0", "id":"h:7:0", "method":"initialize",
            "params":ProcessComponentInitialize::new("shutdown-test", [binding()])});
        writeln!(host_writer, "{initialize}").unwrap();
        let mut line = String::new();
        reader.read_line(&mut line).unwrap();
        assert!(
            serde_json::from_str::<Value>(&line)
                .unwrap()
                .get("result")
                .is_some()
        );
        let input = ProcessToolInvokeInput {
            call: ToolCall::new("closing-call", "probe", json!({"mode":"callback"})),
            cwd: std::env::current_dir().unwrap(),
            attribution: ExecutionAttribution::detached(new_execution_id()),
            skills: SkillRuntimeSettings::default(),
        };
        let invoke = json!({"jsonrpc":"2.0", "id":"h:7:1", "method":"invoke", "params":{
            "export":{"slot":"tool","module_id":"probe"},
            "lineage":ProcessInvocationLineage::root("h:7:1"), "params":input,
        }});
        writeln!(host_writer, "{invoke}").unwrap();
        line.clear();
        reader.read_line(&mut line).unwrap();
        assert_eq!(
            serde_json::from_str::<Value>(&line).unwrap()["params"]["invocation_id"],
            "h:7:1"
        );
        if malformed {
            writeln!(host_writer, "{{broken-json").unwrap();
        }
        drop(host_writer);
        let outcome = task.join().unwrap();
        assert_eq!(outcome.is_err(), malformed);
        assert_eq!(
            done_receiver.recv_timeout(Duration::from_secs(5)).unwrap(),
            (true, true)
        );
    }
}

#[test]
fn terminal_feature_negotiation_and_side_control_during_long_invoke() {
    use proteus_module_sdk::contracts::{
        contracts::*, process_module::ToolModuleInvocationContext,
    };
    struct TerminalProbe;
    impl ToolModule for TerminalProbe {
        fn supports_terminal_control(&self) -> bool {
            true
        }
        fn definitions(&self) -> Vec<ProcessToolDefinition> {
            Probe.definitions()
        }
        fn invoke(
            &self,
            input: ProcessToolInvokeInput,
            host: &mut dyn ToolModuleHost,
        ) -> Result<ToolResult> {
            assert!(host.supports_terminal_publish());
            host.publish_terminal(ToolTerminalDescriptor {
                handle: "private-handle".into(),
                title: "probe".into(),
                tty: true,
                columns: 80,
                rows: 24,
            })?;
            // This callback intentionally remains unacknowledged until side control completed.
            host.conversation_snapshot_json()?;
            Ok(ToolResult::ok(input.call.id, "done"))
        }
        fn terminal_control(
            &self,
            request: ToolTerminalRequest,
            context: ToolModuleInvocationContext,
        ) -> Result<ToolTerminalResponse> {
            assert_eq!(request.handle, "private-handle");
            assert!(context.cwd.is_absolute());
            match request.action {
                ToolTerminalAction::Input { data_base64 } => assert_eq!(data_base64, "c2VjcmV0"),
                _ => bail!("expected input"),
            }
            Ok(ToolTerminalResponse::Accepted)
        }
    }
    let mut unnegotiated = binding();
    let export = ToolExport::new(unnegotiated.clone(), TerminalProbe).unwrap();
    assert!(export.manifest().module_features.is_empty());
    unnegotiated
        .host_features
        .push(TOOL_TERMINAL_FEATURE.into());
    let export = ToolExport::new(unnegotiated.clone(), TerminalProbe).unwrap();
    assert_eq!(export.manifest().module_features, [TOOL_TERMINAL_FEATURE]);
    let (worker_reader, mut writer) = support::stream();
    let (host_reader, worker_writer) = support::stream();
    let task = thread::spawn(|| {
        proteus_module_sdk::serve(BufReader::new(worker_reader), worker_writer, |binding| {
            Ok(Box::new(ToolExport::new(binding, TerminalProbe)?))
        })
    });
    let mut reader = BufReader::new(host_reader.with_timeout());
    let send = |writer: &mut support::Writer, frame: Value| {
        serde_json::to_writer(&mut *writer, &frame).unwrap();
        writer.write_all(b"\n").unwrap();
        writer.flush().unwrap();
    };
    let read = |reader: &mut BufReader<support::Reader>| {
        let mut line = String::new();
        reader.read_line(&mut line).unwrap();
        serde_json::from_str::<Value>(&line).unwrap()
    };
    send(
        &mut writer,
        json!({"jsonrpc":"2.0","id":"h:7:0","method":"initialize","params":ProcessComponentInitialize::new("terminal",[unnegotiated])}),
    );
    assert_eq!(
        read(&mut reader)["result"]["exports"][0]["module_features"][0],
        TOOL_TERMINAL_FEATURE
    );
    let cwd = std::env::current_dir().unwrap();
    let attribution = ExecutionAttribution::detached(new_execution_id());
    let input = ProcessToolInvokeInput {
        call: ToolCall::new("terminal-call", "probe", json!({"mode":"wait"})),
        cwd: cwd.clone(),
        attribution,
        skills: SkillRuntimeSettings::default(),
    };
    send(
        &mut writer,
        json!({"jsonrpc":"2.0","id":"h:7:1","method":"invoke","params":{"export":{"slot":"tool","module_id":"probe"},"lineage":ProcessInvocationLineage::root("h:7:1"),"params":input}}),
    );
    let publish = read(&mut reader);
    assert_eq!(publish["method"], TOOL_HOST_PUBLISH_TERMINAL_METHOD);
    send(
        &mut writer,
        json!({"jsonrpc":"2.0","id":publish["id"],"result":null}),
    );
    let waiting = read(&mut reader);
    let control = ProcessToolTerminalInput {
        request: ToolTerminalRequest {
            handle: "private-handle".into(),
            action: ToolTerminalAction::Input {
                data_base64: "c2VjcmV0".into(),
            },
        },
        context: ToolModuleInvocationContext {
            cwd,
            attribution,
            skills: SkillRuntimeSettings::default(),
            config: Value::Null,
        },
    };
    send(
        &mut writer,
        json!({"jsonrpc":"2.0","id":"h:7:2","method":PROCESS_TOOL_TERMINAL_METHOD,"params":{"export":{"slot":"tool","module_id":"probe"},"lineage":ProcessInvocationLineage::root("h:7:2"),"params":control}}),
    );
    let accepted = read(&mut reader);
    assert_eq!(accepted["id"], "h:7:2");
    assert_eq!(accepted["result"]["type"], "accepted");
    send(
        &mut writer,
        json!({"jsonrpc":"2.0","id":waiting["id"],"result":{}}),
    );
    assert_eq!(read(&mut reader)["id"], "h:7:1");
    drop(writer);
    task.join().unwrap().unwrap();
}

#[test]
fn manifest_is_validated_and_published_once_per_export() {
    use proteus_module_sdk::{
        contracts::contracts::ProcessComponentExportManifest, hosts::HostBridge,
    };

    struct CountManifest {
        inner: ToolExport<Probe>,
        calls: Arc<AtomicUsize>,
    }

    impl Export for CountManifest {
        fn manifest(&self) -> ProcessComponentExportManifest {
            self.calls.fetch_add(1, Ordering::SeqCst);
            self.inner.manifest()
        }

        fn invoke(&self, method: &str, params: Value, host: &HostBridge) -> Result<Value> {
            self.inner.invoke(method, params, host)
        }
    }

    let calls = Arc::new(AtomicUsize::new(0));
    let factory_calls = Arc::clone(&calls);
    let mut worker = Worker::with_factory(move |binding| {
        let expected = match binding.module_id.as_str() {
            "probe" => json!({}),
            "other" => json!({"fixture":{"value":"second export"}}),
            id => panic!("unexpected export {id}"),
        };
        assert_eq!(binding.module_config, expected);
        Ok(Box::new(CountManifest {
            inner: ToolExport::new(binding, Probe)?,
            calls: Arc::clone(&factory_calls),
        }))
    });
    let other = ProcessComponentExportInitialize::new(
        "tool",
        "other",
        "v1",
        ProcessModuleComposition::OrderedMany,
        json!({"fixture":{"value":"second export"}}),
        Vec::<String>::new(),
    );
    let expected = [&other, &binding()]
        .map(|binding| ToolExport::new(binding.clone(), Probe).unwrap().manifest());
    worker.send(json!({"jsonrpc":"2.0","id":"h:7:0","method":"initialize",
        "params":ProcessComponentInitialize::new("sdk-test", [binding(), other])}));
    let response = worker.read();
    assert_eq!(response["result"]["exports"], json!(expected));
    assert_eq!(calls.load(Ordering::SeqCst), 2);

    for id in ["h:7:1", "h:7:2"] {
        worker.invoke(id, "ok");
        assert_eq!(worker.read()["result"]["result"]["output"], "ok");
    }
    worker.send(
        json!({"jsonrpc":"2.0","id":"h:7:3","method":"unknown_method",
        "params":{"export":{"slot":"tool","module_id":"probe"},
                  "lineage":ProcessInvocationLineage::root("h:7:3"),"params":null}}),
    );
    let rejected = worker.read();
    assert!(
        rejected["error"]["message"]
            .as_str()
            .unwrap()
            .contains("not allowed")
    );
    assert_eq!(calls.load(Ordering::SeqCst), 2);
}

#[test]
fn worker_keeps_identity_and_feature_validation_after_factory() {
    use proteus_module_sdk::{
        contracts::contracts::{ProcessComponentExportManifest, TOOL_TERMINAL_FEATURE},
        hosts::HostBridge,
    };

    struct FixedManifest(ProcessComponentExportManifest);

    impl Export for FixedManifest {
        fn manifest(&self) -> ProcessComponentExportManifest {
            self.0.clone()
        }

        fn invoke(&self, _: &str, _: Value, _: &HostBridge) -> Result<Value> {
            unreachable!("invalid manifest prevents serving calls")
        }
    }

    let mut binding = binding();
    binding.host_features.push(TOOL_TERMINAL_FEATURE.into());
    let manifest = ToolExport::new(binding.clone(), Probe).unwrap().manifest();
    for (invalid, expected) in [
        (
            ProcessComponentExportManifest {
                module_id: "other".into(),
                ..manifest.clone()
            },
            "export factory changed requested identity or contract".into(),
        ),
        (
            ProcessComponentExportManifest {
                module_features: vec!["not-offered".into()],
                ..manifest.clone()
            },
            "export confirmed an unoffered or duplicate feature \"not-offered\"".into(),
        ),
        (
            ProcessComponentExportManifest {
                module_features: vec![TOOL_TERMINAL_FEATURE.into(); 2],
                ..manifest.clone()
            },
            format!("export confirmed an unoffered or duplicate feature {TOOL_TERMINAL_FEATURE:?}"),
        ),
    ] {
        let init = json!({"jsonrpc":"2.0","id":"h:7:0","method":"initialize",
            "params":ProcessComponentInitialize::new("sdk-test", [binding.clone()])});
        let error = proteus_module_sdk::serve(
            std::io::Cursor::new(format!("{init}\n")),
            std::io::sink(),
            |_| Ok(Box::new(FixedManifest(invalid.clone()))),
        )
        .unwrap_err();
        assert_eq!(error.to_string(), expected);
    }
}
