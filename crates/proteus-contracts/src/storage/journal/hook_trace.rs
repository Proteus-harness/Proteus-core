//! Lossless journal representation; live hook and analysis DTOs keep their wire format.
use super::MAX_HOOK_TRACE_BYTES as MAX_BYTES;
use crate::{
    contracts::{
        HookEvent, HookInput, HookResponse, HookStep, HookStepOutcome, HookTrace, OperationOwner,
    },
    model_standard::CanonicalMessage,
};
use ring::digest::{SHA256, digest};
use serde::{Deserialize, Deserializer, Serialize, de::Error};
use serde_json::Value;
use std::{
    collections::{HashMap, HashSet},
    io::{self, Write},
};

const ENCODING: &str = "shared_hook_messages_v1";
const SHARED_INPUT_ENCODING: &str = "shared_hook_input_v2";
const MIN_SHARED_BYTES: usize = 4096;
const MAX_REFERENCES: usize = 4096;

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Compact {
    encoding: String,
    trace: Value,
    unchanged_output: bool,
    messages: Vec<Value>,
    references: Vec<Reference>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Reference {
    path: String,
    index: usize,
}

#[derive(Serialize)]
struct TraceFields<'a> {
    owner: &'a OperationOwner,
    input: &'a HookInput,
    steps: &'a [HookStep],
    output: Option<&'a HookEvent>,
}

// The discriminator fixes both paths. A stored document cannot select an
// arbitrary source, replace a hook decision, or refer to another record.
fn shared_input_paths(trace: &Value) -> Option<(&'static str, &'static str)> {
    match trace.pointer("/input/event/event")?.as_str()? {
        "before_tool_selection" => {
            Some(("/input/event/input/candidates", "/input/event/output/tools"))
        }
        "before_context" if trace.pointer("/output/event")?.as_str()? == "before_context" => {
            Some(("/input/event/input", "/output/input"))
        }
        _ => None,
    }
}

// PartialEq treats the signs of floating-point zero as equal. With ordered
// JSON maps it also ignores object insertion order. Both remain observable
// in a recorded hook's canonical JSON.
fn matching_json_bytes<T: Serialize + PartialEq>(
    left: &T,
    right: &T,
) -> serde_json::Result<Option<usize>> {
    if left != right {
        return Ok(None);
    }
    // Compare the second encoding as it is produced instead of holding two
    // complete buffers. Keep serializing after a mismatch to propagate errors.
    struct Compare<'a> {
        remaining: Option<&'a [u8]>,
    }

    impl Write for Compare<'_> {
        #[inline(always)]
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            self.write_all(bytes)?;
            Ok(bytes.len())
        }

        #[inline(always)]
        fn write_all(&mut self, bytes: &[u8]) -> io::Result<()> {
            // Punctuation and escapes dominate small JSON writes.
            self.remaining = self.remaining.and_then(|rest| match bytes {
                [a] => rest
                    .split_first()
                    .and_then(|(x, tail)| (*x == *a).then_some(tail)),
                [a, b] => match rest {
                    [x, y, tail @ ..] if x == a && y == b => Some(tail),
                    _ => None,
                },
                _ => rest.strip_prefix(bytes),
            });
            Ok(())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    let left = serde_json::to_vec(left)?;
    let mut comparison = Compare {
        remaining: Some(&left),
    };
    serde_json::to_writer(&mut comparison, right)?;
    Ok(matches!(comparison.remaining, Some([])).then_some(left.len()))
}

// Preserve the exact persisted JSON length without retaining its bytes.
pub(super) fn encoded_len(value: &impl Serialize) -> serde_json::Result<usize> {
    #[derive(Default)]
    struct Count(usize);

    impl Write for Count {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            self.0 = self
                .0
                .checked_add(bytes.len())
                .ok_or_else(|| io::Error::other("hook trace length overflow"))?;
            Ok(bytes.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    let mut count = Count::default();
    serde_json::to_writer(&mut count, value)?;
    Ok(count.0)
}

fn event_paths(value: &Value, base: &str, paths: &mut Vec<String>) {
    let suffixes: &[&str] = match value.get("event").and_then(Value::as_str) {
        Some("turn_started" | "before_stop") => &["/history"],
        Some("before_model") => &["/request/messages"],
        Some("before_context") => &[
            "/input/messages",
            "/input/request/messages",
            "/output/messages",
        ],
        _ => &[],
    };
    paths.extend(suffixes.iter().map(|suffix| format!("{base}{suffix}")));
}

pub(super) fn message_paths(trace: &Value) -> Vec<String> {
    let mut paths = vec!["/input/conversation/messages".into()];
    event_paths(&trace["input"]["event"], "/input/event", &mut paths);
    event_paths(&trace["output"], "/output", &mut paths);
    if let Some(steps) = trace["steps"].as_array() {
        for (index, step) in steps.iter().enumerate() {
            let response = &step["outcome"]["response"];
            let suffix = match response["action"].as_str() {
                Some("model_context") => Some("/messages"),
                Some("context_preparation") => Some("/output/messages"),
                _ => None,
            };
            if let Some(suffix) = suffix {
                paths.push(format!("/steps/{index}/outcome/response{suffix}"));
            }
        }
    }
    paths
}

pub(super) fn to_value(trace: &HookTrace) -> serde_json::Result<Value> {
    let unchanged_bytes = trace
        .output
        .as_ref()
        .map(|output| matching_json_bytes(&trace.input.event, output))
        .transpose()?
        .flatten();
    let unchanged_output = unchanged_bytes.is_some();
    let mut value = serde_json::to_value(TraceFields {
        owner: &trace.owner,
        input: &trace.input,
        steps: &trace.steps,
        output: trace.output.as_ref().filter(|_| !unchanged_output),
    })?;
    let mut expanded_bytes = encoded_len(&value)?;
    if let Some(bytes) = unchanged_bytes {
        expanded_bytes = expanded_bytes.saturating_sub(4).saturating_add(bytes);
    }
    if expanded_bytes > MAX_BYTES {
        return Err(serde_json::Error::custom(
            "expanded hook trace exceeds maximum",
        ));
    }
    let shared_input = if expanded_bytes >= MIN_SHARED_BYTES
        && let Some((source, target)) = shared_input_paths(&value)
        && let (Some(input), Some(output)) = (value.pointer(source), value.pointer(target))
        && !input.is_null()
        && matching_json_bytes(input, output)?.is_some()
    {
        Some(target)
    } else {
        None
    };
    if let Some(target) = shared_input {
        value.pointer_mut(target).expect("matched input").take();
    }
    let mut groups: HashMap<Vec<u8>, Vec<String>> = HashMap::new();
    // A pool needs two nonempty arrays. Don't serialize and hash an
    // entire history when it is the only possible source.
    let mut arrays = message_paths(&value)
        .into_iter()
        .filter_map(|path| {
            let array = value.pointer(&path)?;
            (!array.as_array()?.is_empty()).then_some((path, array))
        })
        .peekable();
    if let Some(first) = arrays.next()
        && arrays.peek().is_some()
    {
        for (path, array) in std::iter::once(first).chain(arrays) {
            let bytes = serde_json::to_vec(array)?;
            if bytes.len() < MIN_SHARED_BYTES {
                continue;
            }
            let key = digest(&SHA256, &bytes).as_ref().to_vec();
            let paths = groups.entry(key).or_default();
            // Exact equality keeps the transformation lossless even on a digest collision.
            if paths
                .first()
                .is_none_or(|first| value.pointer(first) == Some(array))
            {
                paths.push(path);
            }
        }
    }
    let mut messages = Vec::new();
    let mut references = Vec::new();
    let mut groups: Vec<_> = groups
        .into_values()
        .filter(|paths| paths.len() > 1)
        .collect();
    groups.sort_by(|left, right| left[0].cmp(&right[0]));
    for paths in groups {
        let index = messages.len();
        messages.push(
            value
                .pointer_mut(&paths[0])
                .expect("collected array path")
                .take(),
        );
        for path in paths {
            value
                .pointer_mut(&path)
                .expect("collected array path")
                .take();
            references.push(Reference { path, index });
        }
    }
    if references.len() > MAX_REFERENCES {
        return serde_json::to_value(trace);
    }
    if shared_input.is_none() && !unchanged_output && references.is_empty() {
        return Ok(value);
    }
    let encoding = if shared_input.is_some() {
        SHARED_INPUT_ENCODING
    } else {
        ENCODING
    };
    let mut compact = serde_json::to_value(Compact {
        encoding: encoding.into(),
        trace: Value::Null,
        unchanged_output,
        messages: Vec::new(),
        references,
    })?;
    // Move the potentially large JSON trees into the derived envelope.
    compact["trace"] = value;
    compact["messages"] = Value::Array(messages);
    // Small events can cost more as an envelope. Near the payload limit the
    // canonical representation must remain available instead of emitting an
    // encoding that the bounded storage reader would reject.
    if encoded_len(&compact)? >= expanded_bytes {
        return serde_json::to_value(trace);
    }
    Ok(compact)
}

pub(super) fn deserialize<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<HookTrace, D::Error> {
    from_value(Value::deserialize(deserializer)?).map_err(D::Error::custom)
}

pub(super) fn from_value(value: Value) -> serde_json::Result<HookTrace> {
    decode_with_shared(value, &mut super::replay::SharedMessageFields::default())
}

pub(super) fn decode_with_shared(
    mut value: Value,
    shared: &mut super::replay::SharedMessageFields,
) -> serde_json::Result<HookTrace> {
    if value.get("encoding").is_none() {
        let mut decoded = serde_json::from_value(value)?;
        shared.fill_trace(&mut decoded, "")?;
        return Ok(decoded);
    }
    // Validate the same envelope without deserializing its largest owned
    // trees into fresh Values. Missing fields and wrong types still fail.
    let trace = value.get_mut("trace").map(Value::take);
    let messages = value
        .get_mut("messages")
        .and_then(Value::as_array_mut)
        .map(std::mem::take);
    let mut compact: Compact = serde_json::from_value(value)?;
    compact.trace = trace.expect("validated required trace field");
    compact.messages = messages.expect("validated required messages array");
    let shared_input = compact.encoding == SHARED_INPUT_ENCODING;
    if (!shared_input && compact.encoding != ENCODING)
        || compact.references.len() > MAX_REFERENCES
        || compact.messages.len() > compact.references.len()
    {
        return Err(serde_json::Error::custom(
            "unsupported or oversized hook trace encoding",
        ));
    }
    let mut remaining = vec![0; compact.messages.len()];
    let mut bytes = shared.expanded_trace_bytes(encoded_len(&compact.trace)?);
    if bytes > MAX_BYTES {
        return Err(serde_json::Error::custom(
            "expanded hook trace exceeds maximum",
        ));
    }
    let sizes: Vec<_> = compact
        .messages
        .iter()
        .enumerate()
        .map(|(index, messages)| {
            if !messages.is_array() {
                return Err(serde_json::Error::custom(
                    "hook message pool contains a non-array",
                ));
            }
            if let Some(bytes) = shared.json_bytes(&format!("/messages/{index}")) {
                Ok(bytes)
            } else {
                encoded_len(messages)
            }
        })
        .collect::<Result<_, _>>()?;
    let mut unused_paths: HashSet<_> = if compact.references.is_empty() {
        HashSet::new()
    } else {
        message_paths(&compact.trace).into_iter().collect()
    };
    for reference in &compact.references {
        // Each allowed destination may be restored only once.
        if !unused_paths.remove(&reference.path) {
            return Err(serde_json::Error::custom(
                "hook message reference has an invalid or repeated path",
            ));
        }
        let uses = remaining
            .get_mut(reference.index)
            .ok_or_else(|| serde_json::Error::custom("hook message reference is out of range"))?;
        *uses += 1;
        bytes = bytes
            .saturating_sub(4)
            .saturating_add(sizes[reference.index]);
        if bytes > MAX_BYTES {
            return Err(serde_json::Error::custom(
                "expanded hook trace exceeds maximum",
            ));
        }
        let target = compact
            .trace
            .pointer_mut(&reference.path)
            .filter(|target| target.is_null())
            .ok_or_else(|| {
                serde_json::Error::custom("hook message reference overwrites existing data")
            })?;
        *target = Value::Array(Vec::new());
    }
    drop(unused_paths);
    // Each remaining copy takes a subtree already counted in the current
    // trace. When even doubling per copy fits, avoid encoding the copied
    // fields a second time merely to obtain their individual lengths.
    let copies = u32::from(shared_input) + u32::from(compact.unchanged_output);
    if bytes > MAX_BYTES >> copies {
        // Near the limit, measure the restored sources exactly before copying
        // more fields. The common path can keep the document unexpanded.
        for path in shared.paths() {
            if let Some(trace_path) = path.strip_prefix("/trace") {
                *compact
                    .trace
                    .pointer_mut(trace_path)
                    .expect("checked shared trace slot") =
                    shared.expanded(path)?.expect("checked shared trace path");
            }
        }
        for reference in compact.references {
            let index = reference.index;
            *compact
                .trace
                .pointer_mut(&reference.path)
                .expect("checked target") = shared
                .expanded(&format!("/messages/{index}"))?
                .unwrap_or_else(|| {
                    take_from_pool(&mut compact.messages[index], &mut remaining[index])
                });
        }
        let restored = restore_shared_fields(
            compact.trace,
            shared_input,
            compact.unchanged_output,
            &mut Some(bytes),
        )?;
        return serde_json::from_value(restored);
    }
    let trace = restore_shared_fields(compact.trace, shared_input, false, &mut None)?;
    let unchanged = compact.unchanged_output;
    if unchanged {
        ensure_empty_target(&trace, "/output")?;
    }
    let mut decoded: HookTrace = serde_json::from_value(trace)?;
    shared.fill_trace(&mut decoded, "/trace")?;
    let mut pools = compact
        .messages
        .into_iter()
        .zip(&remaining)
        .enumerate()
        .map(|(index, (pool, uses))| {
            if *uses == 0 || shared.json_bytes(&format!("/messages/{index}")).is_some() {
                Ok(Vec::new())
            } else {
                serde_json::from_value::<Vec<CanonicalMessage>>(pool)
            }
        })
        .collect::<serde_json::Result<Vec<_>>>()?;
    for reference in compact.references {
        let target = message_slot(&mut decoded, &reference.path).ok_or_else(|| {
            serde_json::Error::custom("hook message reference has an invalid target")
        })?;
        let index = reference.index;
        let pool_path = format!("/messages/{index}");
        if shared.json_bytes(&pool_path).is_some() {
            shared.fill(&pool_path, target);
        } else {
            *target = take_from_pool(&mut pools[index], &mut remaining[index]);
        }
    }
    if shared_input
        && let HookEvent::BeforeContext { input, .. } = &decoded.input.event
        && let Some(HookEvent::BeforeContext {
            input: output_input,
            ..
        }) = &mut decoded.output
    {
        // The shared-input restore copied the placeholders. Carry over the
        // restored messages as well as the scalar fields of the source.
        *output_input = input.clone();
    }
    if unchanged {
        decoded.output = Some(decoded.input.event.clone());
    }
    Ok(decoded)
}

// All references to a local pool were counted before restoration. Its last
// consumer can take the array in both the raw and typed decoding paths.
fn take_from_pool<T: Clone + Default>(pool: &mut T, remaining: &mut u32) -> T {
    *remaining -= 1;
    if *remaining == 0 {
        std::mem::take(pool)
    } else {
        pool.clone()
    }
}

pub(super) fn message_slot<'a>(
    trace: &'a mut HookTrace,
    path: &str,
) -> Option<&'a mut Vec<CanonicalMessage>> {
    if path == "/input/conversation/messages" {
        return Some(&mut trace.input.conversation.as_mut()?.messages);
    }
    if let Some(step) = path.strip_prefix("/steps/") {
        let (index, suffix) = step.split_once('/')?;
        let HookStepOutcome::Accepted { response } =
            &mut trace.steps.get_mut(index.parse::<usize>().ok()?)?.outcome
        else {
            return None;
        };
        return match (response, suffix) {
            (HookResponse::ModelContext { messages, .. }, "outcome/response/messages") => {
                Some(messages)
            }
            (HookResponse::ContextPreparation { output }, "outcome/response/output/messages") => {
                Some(&mut output.messages)
            }
            _ => None,
        };
    }
    let (event, suffix) = if let Some(suffix) = path.strip_prefix("/input/event") {
        (&mut trace.input.event, suffix)
    } else {
        (trace.output.as_mut()?, path.strip_prefix("/output")?)
    };
    match (event, suffix) {
        (
            HookEvent::TurnStarted { history, .. } | HookEvent::BeforeStop { history, .. },
            "/history",
        ) => Some(history),
        (HookEvent::BeforeModel { request, .. }, "/request/messages") => {
            Some(&mut request.messages)
        }
        (HookEvent::BeforeContext { input, .. }, "/input/messages") => Some(&mut input.messages),
        (HookEvent::BeforeContext { input, .. }, "/input/request/messages") => {
            Some(&mut input.request.as_mut()?.messages)
        }
        (HookEvent::BeforeContext { output, .. }, "/output/messages") => Some(&mut output.messages),
        _ => None,
    }
}

fn restore_shared_fields(
    mut trace: Value,
    shared_input: bool,
    unchanged_output: bool,
    exact_bytes: &mut Option<usize>,
) -> serde_json::Result<Value> {
    if shared_input {
        let (source, target) = shared_input_paths(&trace).ok_or_else(|| {
            serde_json::Error::custom("shared hook input requires a matching event")
        })?;
        restore_field(&mut trace, source, target, exact_bytes)?;
    }
    if unchanged_output {
        restore_field(&mut trace, "/input/event", "/output", exact_bytes)?;
    }
    Ok(trace)
}

fn ensure_empty_target(trace: &Value, target: &str) -> serde_json::Result<()> {
    if !trace.pointer(target).is_some_and(Value::is_null) {
        return Err(serde_json::Error::custom(
            "shared hook field overwrites existing data",
        ));
    }
    Ok(())
}

fn restore_field(
    trace: &mut Value,
    source: &str,
    target: &str,
    exact_bytes: &mut Option<usize>,
) -> serde_json::Result<()> {
    ensure_empty_target(trace, target)?;
    let input = trace
        .pointer(source)
        .filter(|input| !input.is_null())
        .ok_or_else(|| serde_json::Error::custom("shared hook field is missing"))?;
    if let Some(bytes) = exact_bytes {
        *bytes = bytes.saturating_sub(4).saturating_add(encoded_len(input)?);
        if *bytes > MAX_BYTES {
            return Err(serde_json::Error::custom(
                "expanded hook trace exceeds maximum",
            ));
        }
    }
    let input = input.clone();
    *trace.pointer_mut(target).expect("checked target") = input;
    Ok(())
}

#[cfg(test)]
mod tests;
