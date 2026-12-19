use super::*;

const LIMIT: usize = 1024;

fn rows() -> Value {
    json!(
        (0..40)
            .map(|i| json!({"id":i,"text":"я🦀\n\"\\".repeat(16)}))
            .collect::<Vec<_>>()
    )
}

fn batch(frame: Value) -> Vec<Value> {
    let Outgoing::Batch(parts) = split(frame, LIMIT).unwrap() else {
        panic!("expected chunks")
    };
    parts
}

fn round_trip(frame: Value) -> Result<()> {
    let mut receiver = Receiver::default();
    let parts = batch(frame.clone());
    let last = parts.len() - 1;
    assert!(last > 1);
    for (i, part) in parts.into_iter().enumerate() {
        let line = serde_json::to_vec(&part)?;
        assert!(line.len() < LIMIT);
        let result = receiver.receive(serde_json::from_slice(&line)?)?;
        if i == last {
            assert_eq!(result.as_ref(), Some(&frame));
        } else {
            assert_eq!(result, None);
        }
    }
    receiver.finish()
}

#[test]
fn multiple_arrays_delta_seeds_and_large_utf8_rows_preserve_exact_order() -> Result<()> {
    let rows = rows();
    let big = json!([{"id":1,"text":"\u{0001}🦀\"\\".repeat(1234)},null,{},"𐀀".repeat(513)]);
    round_trip(
        json!({"jsonrpc":"2.0","id":"h:1:2","method":"hook.invoke","params":{"params":{"event":{
            "input":{"messages":{"history_seed":rows}}, "output":{"messages":big}
        }}}}),
    )?;
    for method in ["host.model.complete", "host.model.stream.start", "stream"] {
        round_trip(
            json!({"jsonrpc":"2.0","id":"m:1:3","method":method,"params":{"params":{"request":{
                "messages":{"history_base":"h:1:2","spans":[[0,0,1]],"added":rows}
            }}}}),
        )?;
    }
    round_trip(
        json!({"jsonrpc":"2.0","id":"m:1:4","method":"host.context.prepare","params":{"params":{"input":{"messages":rows}}}}),
    )?;
    for result in [
        json!({"output":{"messages":big}}),
        json!({"state":{"conversation":{"messages":rows}}}),
        json!({"history":{"history_replacement":rows,"new_messages":big},"messages":rows}),
        json!({"result":{"output":{"messages":rows}}}),
    ] {
        round_trip(json!({"jsonrpc":"2.0","id":"m:1:5","result":result}))?;
    }
    Ok(())
}

#[test]
fn newline_is_in_budget_and_unrelated_payloads_do_not_gain_multipart_framing() {
    let frame =
        json!({"jsonrpc":"2.0","id":"h:3:7","method":"run","params":{"params":{"history":rows()}}});
    let size = serde_json::to_vec(&frame).unwrap().len();
    assert!(matches!(split(frame.clone(), size+1), Ok(Outgoing::Single(value)) if value==frame));
    assert!(matches!(split(frame, size), Ok(Outgoing::Batch(_))));
    let cache = json!({"jsonrpc":"2.0","id":"h:3:8","method":"execute","params":{"params":{"value":{"messages":rows()}}}});
    assert!(matches!(split(cache, LIMIT), Ok(Outgoing::Single(_))));
    let oversized_task = json!({"jsonrpc":"2.0","id":"h:3:9","method":"run","params":{"params":{"task":"x".repeat(LIMIT),"history":rows()}}});
    assert!(split(oversized_task, LIMIT).is_err());
}

#[test]
fn reject_missing_duplicate_mixed_or_reordered_parts_before_dispatch() -> Result<()> {
    let parts = batch(
        json!({"jsonrpc":"2.0","id":"h:1:8","result":{"messages":rows(),"output":{"messages":rows()}}}),
    );
    let mut partial = Receiver::default();
    assert!(partial.receive(parts[0].clone())?.is_none());
    assert!(partial.finish().is_err());
    for mutation in 0..10 {
        let mut bad = parts.clone();
        match mutation {
            0 => bad.swap(1, 2),
            1 => bad.insert(1, parts[0].clone()),
            2 => bad[1]["params"]["id"] = json!("h:1:9"),
            3 => bad.last_mut().unwrap()["id"] = json!("h:2:8"),
            4 => bad[1]["params"]["offset"] = json!(u64::MAX),
            5 => bad.last_mut().unwrap()["result"]["messages"]["history_chunks"] = json!(1),
            6 => bad.retain(|p| p["params"]["field"] != 0),
            7 => bad = vec![bad.pop().unwrap()],
            8 => bad[1]["params"]["rows"] = json!([]),
            _ => bad[0]["params"]["rows"] = json!({"start":0,"total":u64::MAX,"text":"a"}),
        }
        let mut receiver = Receiver::default();
        let result = bad.into_iter().try_for_each(|frame| -> Result<()> {
            assert!(
                receiver.receive(frame)?.is_none(),
                "partial result {mutation}"
            );
            Ok(())
        });
        assert!(result.is_err(), "mutation {mutation}");
    }
    Ok(())
}

#[test]
fn receive_part_moves_existing_storage_rows_and_nested_arrays() -> Result<()> {
    let payload = json!([
        {"entry": {"payload": {"messages":[{"parts":[{"text":"новая строка 🦀"}]}]}}},
        {"entry": {"payload": {"messages":[{"parts":[{"text":"second"}]}]}}}
    ]);
    let array = payload.as_array().unwrap().as_ptr();
    let nested = payload
        .pointer("/0/entry/payload/messages/0/parts")
        .unwrap()
        .as_array()
        .unwrap()
        .as_ptr();
    let frame = part("m:1:2", 14, 17, payload);
    let mut frame = frame;
    let parsed = Part::from_frame_params(frame["params"].take())?;
    assert_eq!(
        (parsed.id.as_str(), parsed.field, parsed.offset),
        ("m:1:2", 14, 17)
    );
    assert_eq!(parsed.rows.as_array().unwrap().as_ptr(), array);
    assert_eq!(
        parsed
            .rows
            .pointer("/0/entry/payload/messages/0/parts")
            .unwrap()
            .as_array()
            .unwrap()
            .as_ptr(),
        nested,
    );

    round_trip(json!({
        "jsonrpc":"2.0",
        "id":"m:1:2",
        "result":{"projection":{"state":{"conversation":{"messages":rows()}}}}
    }))
}

#[test]
fn receive_part_preserves_strict_serde_results_for_noncanonical_headers() {
    let examples = [
        json!({"id":"m:1:2","field":1,"offset":2,"rows":[{"text":"готово"}]}),
        json!({"id":"m:1:2","field":u32::MAX as u64 + 1,"offset":0,"rows":[]}),
        json!({"id":"m:1:2","field":1.0,"offset":2,"rows":[]}),
        json!({"id":"m:1:2","field":"1","offset":2,"rows":[]}),
        json!({"id":"m:1:2","field":1,"offset":null,"rows":[]}),
        json!({"id":"m:1:2","field":1,"offset":2,"row":[]}),
        json!({"id":"m:1:2","field":1,"offset":2,"rows":[],"comment":"typo"}),
        json!({"id":"m:1:2","field":1,"offset":2,"rows":{"start":0,"total":4,"text":"null"}}),
        json!({"field":1,"offset":0,"rows":[]}),
        json!(null),
    ];
    for value in examples {
        let stock = serde_json::from_value::<Part>(value.clone());
        let candidate = Part::from_frame_params(value);
        match (stock, candidate) {
            (Ok(old), Ok(new)) => assert_eq!(
                (old.id, old.field, old.offset, old.rows),
                (new.id, new.field, new.offset, new.rows),
            ),
            (Err(old), Err(new)) => assert_eq!(old.to_string(), new.to_string()),
            _ => panic!("Part decoding disagreed with the stock decoder"),
        }
    }
}
