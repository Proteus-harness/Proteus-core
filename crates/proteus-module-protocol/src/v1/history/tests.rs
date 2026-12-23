use super::*;
use serde_json::json;

#[test]
fn legacy_full_delta_shares_only_the_entire_unchanged_row_table() -> Result<()> {
    let export = ProcessComponentExportRef::new("workflow", "fixture");
    let original = json!({
        "history": [
            {"id": "1", "text": "Привет"},
            {"id": "2", "text": "answer"},
            {"id": "3", "text": "follow-up"},
        ]
    });
    let mut seed = original.clone();
    let sender = Base::send(None, "h:4:1", &export, "run", &mut seed).unwrap();
    let receiver = Base::receive(None, "h:4:1", &export, "run", &mut seed)?.unwrap();
    assert_eq!(seed, original);

    let mut unchanged = original.clone();
    let sent = Base::send(Some(&sender), "h:4:2", &export, "run", &mut unchanged).unwrap();
    assert_eq!(
        unchanged,
        json!({"history": {"history_base": "h:4:1", "spans": [[0,0,3]], "added": []}})
    );
    let wire = serde_json::to_vec(&unchanged)?;
    let mut unchanged = serde_json::from_slice(&wire)?;
    let received =
        Base::receive(Some(&receiver), "h:4:2", &export, "run", &mut unchanged)?.unwrap();
    assert_eq!(unchanged, original);
    assert!(sender.owns("h:4:1") && sent.owns("h:4:2"));
    assert!(receiver.owns("h:4:1") && received.owns("h:4:2"));
    assert!(Arc::ptr_eq(&sender.messages, &sent.messages));
    assert!(Arc::ptr_eq(&receiver.messages, &received.messages));

    // A strict prefix can be entirely matching without covering the old base.
    // A changed row with the same public id is also a different cache table.
    let mut shortened = original.clone();
    shortened["history"].as_array_mut().unwrap().pop();
    let mut changed = original.clone();
    changed["history"][1]["text"] = json!("updated answer");
    for (id, expected) in [("h:4:3", shortened), ("h:4:4", changed)] {
        let mut params = expected.clone();
        let next_sender = Base::send(Some(&sent), id, &export, "run", &mut params).unwrap();
        let next_receiver =
            Base::receive(Some(&received), id, &export, "run", &mut params)?.unwrap();
        assert_eq!(params, expected);
        assert!(!Arc::ptr_eq(&sent.messages, &next_sender.messages));
        assert!(!Arc::ptr_eq(&received.messages, &next_receiver.messages));
        assert!(Arc::ptr_eq(&sent.messages[0], &next_sender.messages[0]));
        assert!(Arc::ptr_eq(
            &received.messages[0],
            &next_receiver.messages[0]
        ));
        assert_eq!(sent.messages[1]["text"], "answer");
    }
    Ok(())
}

#[cfg(feature = "host")]
#[test]
fn history_ref_handshake_requires_chunks_and_exact_echo_from_this_connection() -> Result<()> {
    use crate::{
        ProcessComponentBinding, ProcessExportBinding, v1::handshake::initialize_transport,
    };
    use proteus_contracts::standard_process_authority::PROCESS_CONTRACT_AUTHORITIES;
    use proteus_process_host::{NewlineJsonFraming, ProcessSpec, ProcessTransport};
    use std::time::Duration;
    let binding = ProcessComponentBinding::new(
        "history",
        [ProcessExportBinding::new(
            "workflow",
            "fixture",
            "v1",
            json!({}),
        )?],
        PROCESS_CONTRACT_AUTHORITIES,
    )?;
    let script = r#"
import json, sys
request = json.loads(sys.stdin.readline())
manifest = request['params']
for export in manifest['exports']:
    export.pop('module_config')
    export['module_features'] = export.pop('host_features')
    export['config_schema'] = None
meta = manifest['_meta']
meta['proteus/history_delta_v1'] = True
if sys.argv[1] == 'legacy': del meta['proteus/history_ref_v1']
if sys.argv[1] == 'stale': meta['proteus/history_ref_v1'][0] ^= 1
if sys.argv[1] == 'no_chunks': del meta['proteus/history_chunks_v1']
print(json.dumps({'jsonrpc':'2.0','id':request['id'],'result':manifest}), flush=True)
sys.stdin.read()
"#;
    for mode in ["legacy", "stale", "no_chunks", "echo"] {
        let transport = ProcessTransport::spawn(
            &ProcessSpec::new("python3").args(["-c", script, mode]),
            NewlineJsonFraming::default(),
        )?;
        let worker = initialize_transport(transport, &binding, 1, Duration::from_secs(5))?;
        assert_eq!(
            worker.chunks.as_ref().and_then(|c| c.scope).is_some(),
            mode == "echo"
        );
    }
    Ok(())
}

#[test]
fn history_ref_large_workflow_round_trip_compacts_tail_and_preserves_diagnostics() -> Result<()> {
    use std::io::{BufRead, BufReader};
    let scope = Some(Scope::new()?);
    let export = ProcessComponentExportRef::new("workflow", "example");
    let id = "h:1:42";
    // Keep each row below a page. Total serialized content alone exceeds the
    // old 32 MiB retention cutoff. Move the one input array through the test.
    let rows = (0..132)
        .map(|i| json!({"id":i,"tool":"x".repeat(256 * 1024)}))
        .collect();
    let mut params = json!({});
    params["history"] = Value::Array(rows);
    assert!(Base::send(None, id, &export, "run", &mut params).is_none());
    assert!(params["history"].is_array());
    let host = Base::send_scoped(scope, None, id, &export, "run", &mut params).unwrap();
    assert!(host.connection_base().is_none());
    assert!(host.messages.is_empty());
    let (ram, disk) = host.reference.as_ref().unwrap().retained_bytes();
    assert!(ram <= 512 * 1024 && disk > LEGACY_MAX_BYTES);
    let mut frame = json!({"jsonrpc":"2.0","id":id,"method":"run","params":{}});
    frame["params"]["params"] = params;
    let chunks::Outgoing::Batch(batch) = chunks::split(frame, 8 * 1024 * 1024).unwrap() else {
        panic!("expected paged seed")
    };
    let (file, bytes) = batch.into_parts();
    assert!(bytes > LEGACY_MAX_BYTES);
    let mut receiver = chunks::Receiver::default();
    let mut frame = None;
    let mut read = 0;
    for line in BufReader::new(file).lines() {
        let line = line?;
        assert!(line.len() < 512 * 1024);
        read += line.len() + 1;
        assert!(frame.is_none());
        frame = receiver.receive(serde_json::from_str(&line)?)?;
    }
    assert_eq!(read, bytes);
    receiver.finish()?;
    let mut params = frame.unwrap()["params"]["params"].take();
    let worker = Base::receive_scoped(scope, None, id, &export, "run", &mut params)?.unwrap();
    assert_eq!(worker.key(), host.key());
    let mut prepare = json!({"input":{"target":"chat"}});
    prepare["input"]["messages"] = params["history"].take();
    let msgs = prepare["input"]["messages"].as_array_mut().unwrap();
    msgs[131]["tool"] = json!("changed under same ID");
    msgs.push(json!({"id":132,"text":"new"}));
    let sent = worker
        .begin("host.context.prepare", &mut prepare, true)?
        .unwrap();
    assert!(serde_json::to_vec(&prepare)?.len() < 512);
    assert_eq!(prepare["input"]["messages"]["spans"], json!([[0, 0, 131]]));
    assert_eq!(
        prepare["input"]["messages"]["added"]
            .as_array()
            .unwrap()
            .len(),
        2
    );
    let received = host
        .begin("host.context.prepare", &mut prepare, false)?
        .unwrap();
    assert_eq!(
        prepare["input"]["messages"][130]["tool"]
            .as_str()
            .unwrap()
            .len(),
        256 * 1024
    );
    assert_eq!(
        prepare["input"]["messages"][131]["tool"],
        "changed under same ID"
    );
    assert_eq!(prepare["input"]["messages"][132]["text"], "new");
    let mut result = json!({"output":{"target":"chat","diagnostics":[1,2],"changed":false}});
    result["output"]["messages"] = prepare["input"]["messages"].take();
    received.finish(&mut result, true)?;
    assert!(serde_json::to_vec(&result)?.len() < 512);
    assert!(!worker.take_unchanged_preparation(&mut result));
    assert!(sent.take_unchanged_preparation(&mut result));
    assert_eq!(
        result,
        json!({"output":{"messages":[],"target":"chat","diagnostics":[1,2],"changed":false}})
    );
    let mut model = json!({"request":{"messages":[{"id":130,"tool":"x".repeat(256 * 1024)},{"id":132,"text":"new"}]}});
    sent.begin("host.model.complete", &mut model, true)?;
    assert_eq!(
        model["request"]["messages"]["spans"],
        json!([[0, 130, 1], [1, 132, 1]])
    );
    assert!(serde_json::to_vec(&model)?.len() < 512);
    received.begin("host.model.complete", &mut model, false)?;
    assert_eq!(model["request"]["messages"][0]["id"], 130);
    assert_eq!(model["request"]["messages"][1]["id"], 132);
    Ok(())
}

#[test]
fn history_ref_rejects_replay_changed_contents_and_out_of_order_ranges() -> Result<()> {
    let scope = Scope::new()?;
    assert!(Scope::from_offer(&scope.offer()) == Some(scope));
    assert!(Scope::from_offer(&json!(true)).is_none());
    let scope = Some(scope);
    let export = ProcessComponentExportRef::new("workflow", "fixture");
    let mut seed = json!({"history":[{"id":"same","msg":"A"},{"id":"same","msg":"B"},null,null]});
    let host = Base::send_scoped(scope, None, "a", &export, "run", &mut seed).unwrap();
    for (other_scope, id) in [(None, "a"), (Some(Scope::new()?), "a"), (scope, "b")] {
        assert!(
            Base::receive_scoped(other_scope, None, id, &export, "run", &mut seed.clone()).is_err()
        );
    }
    let worker = Base::receive_scoped(scope, None, "a", &export, "run", &mut seed)?.unwrap();
    let mut prepare = json!({"input":{"messages":[{"id":"same","msg":"A"},"new",null,null]}});
    let original = prepare.clone();
    let sent = worker
        .begin("host.context.prepare", &mut prepare, true)?
        .unwrap();
    assert_eq!(
        prepare["input"]["messages"]["spans"],
        json!([[0, 0, 1], [2, 2, 2]])
    );
    for (key, bad) in [
        ("history_ref", json!("bad")),
        ("base", json!("other")),
        ("spans", json!([[0, 1, 1], [2, 2, 2]])),
        ("spans", json!([[0, 0, 1], [2, 0, 2]])),
        ("spans", json!([[0, 0, usize::MAX]])),
        ("added", json!(["tampered"])),
        ("extra", json!(false)),
    ] {
        let mut bad_frame = prepare.clone();
        bad_frame["input"]["messages"][key] = bad;
        assert!(
            host.begin("host.context.prepare", &mut bad_frame, false)
                .is_err()
        );
    }
    let received = host
        .begin("host.context.prepare", &mut prepare, false)?
        .unwrap();
    assert_eq!(prepare, original);
    let mut reply = json!({"output":{"messages":[{"id":"same","msg":"A"},"edited",null,null]}});
    let expected = reply.clone();
    received.finish(&mut reply, true)?;
    assert!(!sent.take_unchanged_preparation(&mut reply));
    sent.finish(&mut reply, false)?;
    assert_eq!(reply, expected);
    Ok(())
}

fn messages() -> Value {
    json!([{"id":"header","text":"initial"},{"id":"tool","parts":[{"output":"x".repeat(128*1024)}]}])
}

#[test]
fn short_hook_runs_keep_a_delta_base_but_ordinary_small_events_do_not() -> Result<()> {
    let hook = ProcessComponentExportRef::new("hook", "fixture");
    let marker = json!({"metadata":{(REF_FEATURE):{"run_v1":19200,"first":"a".repeat(64)}}});
    let input = |row: Value, step| {
        json!({"event":{"event":"before_model","request":{"messages":[
            row, {"id":"stable","text":"x".repeat(8192)}, {"id":"tail","step":step}
        ]}}})
    };
    for scope in [None, Some(Scope::new()?)] {
        let mut ordinary = input(json!({"metadata":{(REF_FEATURE):"a".repeat(64)}}), 0);
        assert!(
            Base::send_scoped(scope, None, "h:1:0", &hook, "hook.invoke", &mut ordinary).is_none()
        );
        let (mut sent, mut received) = (None, None);
        for (step, id) in ["h:1:1", "h:1:2"].into_iter().enumerate() {
            let original = input(marker.clone(), step);
            let mut wire = original.clone();
            sent = Base::send_scoped(scope, sent.as_ref(), id, &hook, "hook.invoke", &mut wire);
            assert!(sent.is_some());
            if step == 1 {
                assert!(serde_json::to_vec(&wire)?.len() < 1024);
            }
            received = Base::receive_scoped(
                scope,
                received.as_ref(),
                id,
                &hook,
                "hook.invoke",
                &mut wire,
            )?;
            assert!(received.is_some());
            assert_eq!(wire, original);
        }
    }
    Ok(())
}

#[test]
fn history_ref_hook_rewrite_is_pinned_to_the_request_across_connection_updates() -> Result<()> {
    let scope = Some(Scope::new()?);
    let hook = ProcessComponentExportRef::new("hook", "fixture");
    let input = |turn| {
        json!({"event":{"event":"before_context","input":{"messages":[
            {"id":"a","parts":[{"text":"Z".repeat(600 * 1024)}]},
            {"id":"b","metadata":{"turn":turn,"score":1.2345678901234567}},
            {"id":"c","extra":true}
        ]}}})
    };
    let mut first = input(0);
    let host = Base::send_scoped(scope, None, "h:1:1", &hook, "hook.invoke", &mut first).unwrap();
    let worker =
        Base::receive_scoped(scope, None, "h:1:1", &hook, "hook.invoke", &mut first)?.unwrap();
    let mut second = input(1);
    let later = Base::send_scoped(
        scope,
        Some(&host),
        "h:1:2",
        &hook,
        "hook.invoke",
        &mut second,
    )
    .unwrap();
    assert_eq!(
        second["event"]["input"]["messages"]["spans"],
        json!([[0, 0, 1], [2, 2, 1]])
    );
    assert!(serde_json::to_vec(&second)?.len() < 512);
    let mut second = serde_json::from_slice(&serde_json::to_vec(&second)?)?;
    Base::receive_scoped(
        scope,
        Some(&worker),
        "h:1:2",
        &hook,
        "hook.invoke",
        &mut second,
    )?
    .unwrap();
    assert_eq!(second, input(1));
    let mut result = json!({"result":{"messages":first["event"]["input"]["messages"]}});
    result["result"]["messages"][1]["metadata"]["turn"] = json!(2);
    let expected = result.clone();
    worker.hook_reply(&mut result, true)?;
    assert!(serde_json::to_vec(&result)?.len() < 512);
    assert!(later.hook_reply(&mut result.clone(), false).is_err());
    host.hook_reply(&mut result, false)?;
    assert_eq!(result, expected);
    Ok(())
}

#[test]
fn history_ref_storage_miss_reseeds_and_sender_only_keeps_the_index() -> Result<()> {
    let scope = Some(Scope::new()?);
    let export = ProcessComponentExportRef::new("session_storage", "fixture");
    let mut host = None;
    let mut worker = None;
    for (id, session, hit) in [
        ("a", 1, false),
        ("b", 1, true),
        ("c", 2, false),
        ("d", 2, false),
    ] {
        if id == "d" {
            worker = None;
        }
        let mut request = json!({"operation":"resume","lease":{"session":session}});
        let reader =
            Read::negotiate_scoped(scope, host.as_ref(), &export, "execute", &mut request, true)
                .unwrap();
        let writer = Read::negotiate_scoped(
            scope,
            worker.as_ref(),
            &export,
            "execute",
            &mut request,
            false,
        )
        .unwrap();
        let mut response = json!({"state":{"conversation":{"messages":messages()}}});
        let original = response.clone();
        worker = writer.send(id, &mut response);
        assert_eq!(
            worker
                .as_ref()
                .unwrap()
                .base
                .reference
                .as_ref()
                .unwrap()
                .retained_bytes(),
            (0, 0)
        );
        assert_eq!(serde_json::to_vec(&response)?.len() < 512, hit);
        host = reader.receive(id, &mut response)?;
        assert_eq!(response, original);
    }
    Ok(())
}

#[test]
fn repeated_model_inputs_send_only_changed_messages() -> Result<()> {
    let export = ProcessComponentExportRef::new("model", "codex");
    let mut sent = None;
    let mut received = None;
    let mut messages = messages();
    for turn in 0..12 {
        messages[0]["text"] = json!(turn);
        messages
            .as_array_mut()
            .unwrap()
            .push(json!({"id":turn.to_string(),"text":"new"}));
        let original = json!({"request":{"messages":messages,"model":"fixture"},"stream":true});
        let mut wire = original.clone();
        let id = turn.to_string();
        sent = Base::send(sent.as_ref(), &id, &export, "stream", &mut wire);
        if turn > 0 {
            assert!(serde_json::to_vec(&wire)?.len() < 512);
        }
        let mut wire = serde_json::from_slice(&serde_json::to_vec(&wire)?)?;
        received = Base::receive(received.as_ref(), &id, &export, "stream", &mut wire)?;
        assert_eq!(wire, original);
    }
    Ok(())
}

#[test]
fn stale_ids_other_exports_and_invalid_ranges_never_expand() -> Result<()> {
    let export = ProcessComponentExportRef::new("workflow", "test");
    let mut original = json!({"history":messages()});
    let base = Base::send(None, "one", &export, "run", &mut original).unwrap();
    let mut next = json!({"history":messages()});
    Base::send(Some(&base), "two", &export, "run", &mut next).unwrap();
    assert!(Base::receive(None, "two", &export, "run", &mut next.clone()).is_err());
    let other = ProcessComponentExportRef::new("workflow", "other");
    assert!(Base::receive(Some(&base), "two", &other, "run", &mut next.clone()).is_err());
    for (key, bad) in [
        ("history_base", json!("stale")),
        ("spans", json!([[0, usize::MAX, 1]])),
        ("spans", json!([[0, 0, usize::MAX]])),
        ("spans", json!([[0, 0, 0]])),
        ("spans", json!([[0, 0, 1], [1, 0, 1]])),
        ("spans", json!([[usize::MAX, 0, 1]])),
    ] {
        let mut invalid = next.clone();
        invalid["history"][key] = bad;
        assert!(Base::receive(Some(&base), "two", &export, "run", &mut invalid).is_err());
    }
    Ok(())
}

#[test]
fn workflow_callbacks_use_only_their_own_input_in_both_directions() -> Result<()> {
    let export = ProcessComponentExportRef::new("workflow", "test");
    let base = Base::capture("one", &export, messages().as_array().unwrap(), None, &[]);
    let other = Base::capture("two", &export, messages().as_array().unwrap(), None, &[]);
    for (method, response, key) in [
        ("host.context.prepare", false, "input"),
        ("host.context.prepare", true, "output"),
        ("host.model.stream.start", false, "request"),
        ("host.model.complete", false, "request"),
    ] {
        let mut payload = json!({key:{"messages":messages()}});
        payload[key]["messages"]
            .as_array_mut()
            .unwrap()
            .insert(0, json!({"id":"added"}));
        let expected = payload.clone();
        base.callback(method, response, &mut payload, true)?;
        assert!(serde_json::to_vec(&payload)?.len() < 256);
        assert!(
            other
                .callback(method, response, &mut payload.clone(), false)
                .is_err()
        );
        base.callback(method, response, &mut payload, false)?;
        assert_eq!(payload, expected);
    }
    Ok(())
}

#[test]
fn storage_reuses_only_the_requested_session_and_recovers_from_eviction() -> Result<()> {
    let export = ProcessComponentExportRef::new("session_storage", "conversation");
    let mut host = None;
    let mut worker = None;
    for (id, session, compact) in [
        ("a", 1, false),
        ("b", 1, true),
        ("c", 2, false),
        ("d", 2, false),
    ] {
        if id == "d" {
            worker = None;
        }
        let mut request = json!({"operation":"resume","lease":{"session":{"session_id":session}}});
        let original = request.clone();
        assert!(
            Read::negotiate(worker.as_ref(), &export, "execute", &mut request, false).is_none()
        );
        let reader =
            Read::negotiate(host.as_ref(), &export, "execute", &mut request, true).unwrap();
        let writer =
            Read::negotiate(worker.as_ref(), &export, "execute", &mut request, false).unwrap();
        assert_eq!(request, original);
        let mut data = json!({"state":{"conversation":{"messages":messages()}}});
        let expected = data.clone();
        worker = writer.send(id, &mut data);
        assert_eq!(serde_json::to_vec(&data)?.len() < 512, compact);
        host = reader.receive(id, &mut data)?;
        assert_eq!(data, expected);
    }
    Ok(())
}

#[test]
fn old_host_and_small_calls_stay_plain() -> Result<()> {
    let export = ProcessComponentExportRef::new("model", "fixture");
    let mut large = json!({"request":{"messages":messages()}});
    let original = large.clone();
    assert!(Base::receive(None, "x", &export, "stream", &mut large)?.is_none());
    assert_eq!(large, original);
    let mut small = json!({"request":{"messages":[{"id":"short"}]}});
    let expected = small.clone();
    assert!(Base::send(None, "x", &export, "stream", &mut small).is_none());
    assert_eq!(small, expected);
    Ok(())
}

#[test]
fn changed_middle_and_inserted_context_reuse_both_sides() -> Result<()> {
    let export = ProcessComponentExportRef::new("hook", "prepare");
    let first = json!({"id":"u","text":"u".repeat(70_000)});
    let last = json!({"id":"r","tool":{"output":"r".repeat(70_000)}});
    let old = json!([first, {"id":"m","metadata":{"rev":1}},last]);
    let base = Base::capture("a", &export, old.as_array().unwrap(), None, &[]);
    let original = json!({"event":{"event":"before_context","input":{"messages":[
        {"id":"system"},first,{"id":"m","metadata":{"rev":2}},last,{"id":"new"}
    ]}}});
    let mut wire = original.clone();
    let sent = Base::send(Some(&base), "b", &export, "hook.invoke", &mut wire).unwrap();
    assert!(serde_json::to_vec(&wire)?.len() < 512);
    assert!(Arc::ptr_eq(&base.messages[0], &sent.messages[1]));
    let received = Base::receive(Some(&base), "b", &export, "hook.invoke", &mut wire)?.unwrap();
    assert!(Arc::ptr_eq(&base.messages[2], &received.messages[3]));
    assert_eq!(wire, original);
    Ok(())
}

#[test]
fn storage_concurrent_reads_pin_their_own_snapshot() -> Result<()> {
    let export = ProcessComponentExportRef::new("session_storage", "conversation");
    let stored = Stored {
        session: json!("session"),
        base: Base::capture("x", &export, messages().as_array().unwrap(), None, &[]),
    };
    let setup = || {
        let mut request = json!({"operation":"read_committed_turn","lease":{"session":"session"}});
        let reader =
            Read::negotiate(Some(&stored), &export, "execute", &mut request, true).unwrap();
        let writer =
            Read::negotiate(Some(&stored), &export, "execute", &mut request, false).unwrap();
        (reader, writer)
    };
    let mut reads = [setup(), setup()];
    for (i, (reader, writer)) in reads.iter_mut().enumerate().rev() {
        let id = format!("r{i}");
        let mut response = json!({"state":{"messages":messages()}});
        response["state"]["messages"][0]["text"] = json!(i);
        let expected = response.clone();
        writer.send(&id, &mut response).unwrap();
        assert!(serde_json::to_vec(&response)?.len() < 512);
        reader.receive(&id, &mut response)?.unwrap();
        assert_eq!(response, expected);
    }
    Ok(())
}

#[test]
fn long_tool_chain_started_from_empty_history_sends_each_large_output_once() -> Result<()> {
    let export = ProcessComponentExportRef::new("workflow", "coding");
    let mut params = json!({"history":[]});
    let mut host = Base::send(None, "run", &export, "run", &mut params).unwrap();
    let mut worker = Base::receive(None, "run", &export, "run", &mut params)?.unwrap();
    let mut messages = vec![];
    for i in 0..12 {
        messages.push(json!({"id":i.to_string(),"tool":"x".repeat(65_536)}));
        let mut prepare = json!({"input":{"messages":messages}});
        let sent = worker
            .begin("host.context.prepare", &mut prepare, true)?
            .unwrap();
        assert!(serde_json::to_vec(&prepare)?.len() < 67_000);
        let received = host
            .begin("host.context.prepare", &mut prepare, false)?
            .unwrap();
        assert_eq!(prepare["input"]["messages"], json!(messages));
        let mut response = json!({"output":{"messages":messages}});
        received.finish(&mut response, true)?;
        assert!(serde_json::to_vec(&response)?.len() < 512);
        sent.finish(&mut response, false)?;
        assert_eq!(response["output"]["messages"], json!(messages));
        host = received;
        worker = sent;
        let mut stream = json!({"request":{"messages":messages}});
        worker.begin("host.model.stream.start", &mut stream, true)?;
        assert!(serde_json::to_vec(&stream)?.len() < 512);
        host.begin("host.model.stream.start", &mut stream, false)?;
        assert_eq!(stream["request"]["messages"], json!(messages));
        // A concurrent plain preparation must not replace the rolling base.
        assert!(
            host.begin("host.context.prepare", &mut prepare, false)?
                .is_none()
        );
    }
    Ok(())
}

#[test]
fn before_model_trace_and_hook_reply_keep_rewrites_without_repeating_messages() -> Result<()> {
    let storage = ProcessComponentExportRef::new("session_storage", "conversation");
    let hook = ProcessComponentExportRef::new("hook", "working_context");
    let mut before = messages();
    let mut after = messages();
    after[0]["text"] = json!("edited");
    let response = json!({"action":"model_context","messages":after});
    let mut previous = None;
    for id in ["one", "two"] {
        let event = json!({"event":"before_model","request":{"messages":before}});
        let original = json!({"operation":"commit","commit":{"entry":{"kind":"hook_invoked","payload":{
            "input":{"event":event},
            "steps":[{"outcome":{"response":response}}],
            "output":{"request":{"messages":after}}
        }}}});
        let mut wire = original.clone();
        let sent = Base::send(previous.as_ref(), id, &storage, "execute", &mut wire).unwrap();
        let bytes = serde_json::to_vec(&wire)?.len();
        assert!(bytes < if id == "one" { 135_000 } else { 2048 });
        Base::receive(previous.as_ref(), id, &storage, "execute", &mut wire)?.unwrap();
        assert_eq!(wire, original);
        previous = Some(sent);
        let base = Base::send(None, id, &hook, "hook.invoke", &mut json!({"event":event})).unwrap();
        let mut reply = json!({"result":response});
        base.hook_reply(&mut reply, true)?;
        assert!(serde_json::to_vec(&reply)?.len() < 512);
        base.hook_reply(&mut reply, false)?;
        assert_eq!(reply["result"], response);
        before.as_array_mut().unwrap().push(json!({"id":"next"}));
    }
    Ok(())
}

#[test]
fn preparation_reuse_requires_the_exact_current_delta() -> Result<()> {
    let export = ProcessComponentExportRef::new("workflow", "test");
    let base = Base::capture("one", &export, messages().as_array().unwrap(), None, &[]);
    let mut params = json!({"input":{"messages":messages()}});
    let next = base
        .begin("host.context.prepare", &mut params, true)?
        .unwrap();
    let mut result = json!({"output":{"messages":messages(),"changed":false}});
    next.finish(&mut result, true)?;
    let wire = result.clone();
    assert!(!base.take_unchanged_preparation(&mut result));
    assert_eq!(wire, result);
    for (key, bad) in [
        ("spans", json!([[0, 0, 1]])),
        ("spans", json!([[0, 1, 2]])),
        ("added", json!([{"id":"tail"}])),
        ("extra", json!(null)),
    ] {
        let mut candidate = wire.clone();
        candidate["output"]["messages"][key] = bad;
        let original = candidate.clone();
        assert!(!next.take_unchanged_preparation(&mut candidate));
        assert_eq!(candidate, original);
    }
    assert!(next.take_unchanged_preparation(&mut result));
    assert_eq!(result, json!({"output":{"messages":[],"changed":false}}));
    let mut edited = json!({"output":{"messages":messages()}});
    edited["output"]["messages"][0]["text"] = json!("changed under same ID");
    let expected = edited.clone();
    next.finish(&mut edited, true)?;
    assert!(!next.take_unchanged_preparation(&mut edited));
    next.finish(&mut edited, false)?;
    assert_eq!(edited, expected);
    Ok(())
}
