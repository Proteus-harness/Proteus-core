use bytes::Bytes;
use serde_json::{Map, Value, json};
use std::time::{SystemTime, UNIX_EPOCH};
use tokio::sync::broadcast;

pub fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

pub fn id(prefix: &str) -> String {
    use std::sync::atomic::{AtomicU64, Ordering};
    static LAST: AtomicU64 = AtomicU64::new(0);
    let base = now() << 12;
    let value = LAST
        .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |n| {
            Some((n + 1).max(base))
        })
        .unwrap();
    let index = (value + 1).max(base);
    format!(
        "{prefix}_{:012x}{}",
        index & 0xffffffffffff,
        &uuid::Uuid::new_v4().simple().to_string()[..14]
    )
}

pub fn stable(prefix: &str, value: &str) -> String {
    let hash = ring::digest::digest(&ring::digest::SHA256, value.as_bytes());
    let suffix = hash.as_ref()[..13]
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect::<String>();
    format!("{prefix}_{suffix}")
}

pub fn event(kind: &str, data: Value, source: Option<&Output>) -> Bytes {
    // Keep the existing map's wire ordering without rebuilding the owned data tree.
    let mut payload = Value::Object(Map::from_iter([
        ("id".into(), id("evt").into()),
        ("created".into(), now().into()),
        ("type".into(), kind.into()),
        ("data".into(), data),
    ]));
    if let Some(out) = source {
        payload["location"] = out.location.clone();
        // The native v2 store only accepts session transitions with the
        // aggregate envelope. Token deltas and usage are transient events.
        if kind.starts_with("session.")
            && !kind.ends_with(".delta")
            && !matches!(kind, "session.usage.updated" | "session.tool.progress")
        {
            let seq = out
                .sequence
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed)
                + 1;
            payload["durable"] = json!({"aggregateID":out.id, "seq":seq, "version":1});
        }
    }
    Bytes::from(format!("data: {payload}\n\n"))
}

#[derive(Clone)]
pub struct Output {
    pub children: crate::children::Children,
    pub id: String,
    pub location: Value,
    pub tx: broadcast::Sender<Bytes>,
    pub sequence: std::sync::Arc<std::sync::atomic::AtomicU64>,
}

impl Output {
    pub fn frame(&self, kind: &str, mut data: Value) -> Bytes {
        data["sessionID"] = json!(self.id);
        event(kind, data, Some(self))
    }

    pub fn emit(&self, kind: &str, data: Value) {
        let _ = self.tx.send(self.frame(kind, data));
    }
}
pub fn error(message: &str) -> Value {
    error_from_printable(crate::text::printable(message))
}

pub(crate) fn error_from_printable(message: String) -> Value {
    let mut value = json!({"type":"unknown","message":null});
    value["message"] = Value::String(message);
    value
}
pub fn tokens(input: u64, output: u64) -> Value {
    json!({"input":input,"output":output,"reasoning":0,"cache":{"read":0,"write":0}})
}
