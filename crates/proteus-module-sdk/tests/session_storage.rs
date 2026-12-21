mod support;

use std::{
    alloc::{GlobalAlloc, Layout, System},
    cell::Cell,
    io::{BufRead, BufReader, Write},
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    thread,
};

use anyhow::{Result, bail};
use proteus_module_sdk::{
    Export,
    contracts::contracts::{
        ProcessComponentExportInitialize, ProcessComponentInitialize, ProcessModuleComposition,
        SESSION_STORAGE_WORKSPACE_HEALTH_FEATURE, SessionStorageRequest, SessionStorageResponse,
    },
    session_storage::{SessionStorageExport, SessionStorageModule},
};
use serde_json::{Value, json};

// Observe only the exact allocation owned by the constructor's input, not
// allocations made by the harness or other tests running in this process.
thread_local! {
    static CONFIG_ALLOCATION: Cell<Option<usize>> = const { Cell::new(None) };
}

struct AllocationProbe;

#[global_allocator]
static ALLOCATOR: AllocationProbe = AllocationProbe;

unsafe impl GlobalAlloc for AllocationProbe {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        unsafe { System.alloc(layout) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        let _ = CONFIG_ALLOCATION.try_with(|tracked| {
            if tracked.get() == Some(ptr as usize) {
                tracked.set(None);
            }
        });
        unsafe { System.dealloc(ptr, layout) }
    }
}

#[test]
fn storage_export_releases_config_after_the_factory_consumes_it() {
    let mut requested = binding();
    let notes = "fixture retention notes\n".repeat(4096);
    let allocation = notes.as_ptr() as usize;
    requested.module_config = json!({});
    requested.module_config["notes"] = Value::String(notes);
    let cfg = requested.module_config["notes"].as_str().unwrap();
    // A custom factory can derive a small setting and leave the input intact.
    assert_eq!(cfg.as_ptr() as usize, allocation);
    let initial_count = cfg.lines().count();
    requested
        .host_features
        .push(SESSION_STORAGE_WORKSPACE_HEALTH_FEATURE.into());
    CONFIG_ALLOCATION.with(|tracked| tracked.set(Some(allocation)));

    let export =
        SessionStorageExport::new(requested, Probe(Arc::new(AtomicUsize::new(initial_count))))
            .unwrap();
    let released = CONFIG_ALLOCATION.with(|tracked| tracked.replace(None).is_none());

    let manifest = export.manifest();
    assert_eq!(manifest.slot, "session_storage");
    assert_eq!(manifest.module_id, "probe");
    assert_eq!(manifest.contract_version, "v1");
    assert_eq!(manifest.composition, ProcessModuleComposition::SelectOne);
    assert_eq!(
        manifest.module_features,
        [SESSION_STORAGE_WORKSPACE_HEALTH_FEATURE]
    );
    assert!(
        released,
        "already-consumed configuration survived export construction"
    );
}

struct Probe(Arc<AtomicUsize>);

impl SessionStorageModule for Probe {
    fn supports_workspace_health(&self) -> bool {
        true
    }

    fn execute(&self, request: SessionStorageRequest) -> Result<SessionStorageResponse> {
        self.0.fetch_add(1, Ordering::SeqCst);
        match request {
            SessionStorageRequest::ListCandidates { .. }
            | SessionStorageRequest::CheckWorkspace { .. } => {
                Ok(SessionStorageResponse::Candidates { sessions: vec![] })
            }
            SessionStorageRequest::List { .. } => {
                Ok(SessionStorageResponse::Sessions { sessions: vec![] })
            }
            _ => bail!("unexpected probe operation"),
        }
    }
}

fn binding() -> ProcessComponentExportInitialize {
    ProcessComponentExportInitialize::new(
        "session_storage",
        "probe",
        "v1",
        ProcessModuleComposition::SelectOne,
        json!({}),
        Vec::<String>::new(),
    )
}

fn send(writer: &mut impl Write, frame: Value) {
    serde_json::to_writer(&mut *writer, &frame).unwrap();
    writer.write_all(b"\n").unwrap();
    writer.flush().unwrap();
}

fn read(reader: &mut impl BufRead) -> Value {
    let mut line = String::new();
    assert_ne!(reader.read_line(&mut line).unwrap(), 0);
    serde_json::from_str(&line).unwrap()
}

#[test]
fn storage_export_crosses_sdk_frames_without_callbacks_and_rejects_invalid_requests() {
    check_storage_export(false);
}

#[test]
fn storage_export_negotiates_workspace_health() {
    check_storage_export(true);
}

fn check_storage_export(offer_workspace_health: bool) {
    let (worker_reader, mut writer) = support::stream();
    let (reader, worker_writer) = support::stream();
    let calls = Arc::new(AtomicUsize::new(0));
    let backend_calls = calls.clone();
    let worker = thread::spawn(move || {
        proteus_module_sdk::serve(
            BufReader::new(worker_reader),
            worker_writer,
            move |binding| {
                Ok(Box::new(SessionStorageExport::new(
                    binding,
                    Probe(backend_calls.clone()),
                )?) as Box<dyn Export>)
            },
        )
    });
    let mut reader = BufReader::new(reader.with_timeout());
    let mut binding = binding();
    if offer_workspace_health {
        binding
            .host_features
            .push(SESSION_STORAGE_WORKSPACE_HEALTH_FEATURE.into());
    }
    send(
        &mut writer,
        json!({"jsonrpc":"2.0", "id":"h:9:0", "method":"initialize",
        "params":ProcessComponentInitialize::new("storage-test", [binding])}),
    );
    let manifest = read(&mut reader);
    assert_eq!(manifest["result"]["exports"][0]["slot"], "session_storage");
    assert_eq!(
        manifest["result"]["exports"][0]["composition"],
        "select_one"
    );
    assert_eq!(
        manifest["result"]["exports"][0]["module_features"],
        if offer_workspace_health {
            json!([SESSION_STORAGE_WORKSPACE_HEALTH_FEATURE])
        } else {
            json!([])
        }
    );
    let workspace = std::env::current_dir().unwrap();
    for (sequence, method, params, success) in [
        (
            1,
            "execute",
            json!({"operation":"list", "config_root":"/unused", "workspace_path":null, "audit":false}),
            true,
        ),
        (
            2,
            "execute",
            json!({"operation":"read_metadata", "session":{"session_id":"00000000-0000-0000-0000-000000000001", "key":"fixture"}, "key":"../outside"}),
            false,
        ),
        (3, "describe", Value::Null, false),
        (
            4,
            "execute",
            json!({"operation":"list_candidates", "config_root":"/unused", "workspace_path":null}),
            true,
        ),
        (
            5,
            "execute",
            json!({"operation":"check_workspace", "config_root":"/unused", "workspace_path":workspace}),
            offer_workspace_health,
        ),
    ] {
        let id = format!("h:9:{sequence}");
        send(
            &mut writer,
            json!({"jsonrpc":"2.0", "id":id, "method":method,
            "params":{"export":{"slot":"session_storage", "module_id":"probe"},
                "lineage":{"root_invocation_id":id,"parent_invocation_id":null,"depth":0}, "params":params}}),
        );
        let response = read(&mut reader);
        assert_eq!(
            response["id"], id,
            "storage export must not emit a host callback"
        );
        assert_eq!(response.get("result").is_some(), success, "{response}");
        assert_eq!(response.get("error").is_none(), success, "{response}");
    }
    assert_eq!(
        calls.load(Ordering::SeqCst),
        2 + usize::from(offer_workspace_health),
        "invalid input must not reach storage"
    );
    drop(writer);
    worker.join().unwrap().unwrap();
}

#[test]
fn storage_export_rejects_wrong_slot_version_and_composition() {
    for (slot, version, composition) in [
        ("tool", "v1", ProcessModuleComposition::SelectOne),
        ("session_storage", "v2", ProcessModuleComposition::SelectOne),
        (
            "session_storage",
            "v1",
            ProcessModuleComposition::OrderedMany,
        ),
    ] {
        let mut requested = binding();
        requested.slot = slot.into();
        requested.contract_version = version.into();
        requested.composition = composition;
        assert!(
            SessionStorageExport::new(requested, Probe(Arc::new(AtomicUsize::new(0)))).is_err()
        );
    }
}
