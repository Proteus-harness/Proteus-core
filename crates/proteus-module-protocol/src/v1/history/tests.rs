use super::*;
use serde_json::json;

fn messages() -> Value {
    json!([{"id":"header","text":"initial"},{"id":"tool","parts":[{"output":"x".repeat(128*1024)}]}])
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
