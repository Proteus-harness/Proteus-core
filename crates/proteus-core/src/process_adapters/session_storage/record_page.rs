use proteus_contracts::contracts::{SessionStorageResponse, StorageRecordPage};
use serde_json::Value;

/// The transport already owns JSON. For the ordinary records envelope, hand
/// its page directly to the same strict DTO rather than materializing a second
/// recursive Serde Content tree. Keep the canonical enum for other envelopes.
pub(super) fn decode(value: Value) -> serde_json::Result<SessionStorageResponse> {
    let Value::Object(mut fields) = value else {
        return serde_json::from_value(value);
    };
    if fields.len() == 2
        && fields.get("result").and_then(Value::as_str) == Some("records")
        && let Some(page) = fields.shift_remove("page")
    {
        return serde_json::from_value::<StorageRecordPage>(page)
            .map(|page| SessionStorageResponse::Records { page });
    }
    serde_json::from_value(Value::Object(fields))
}
