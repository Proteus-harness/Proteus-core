use super::AppServerHandle;
use crate::{core::SteeringQueueReceipt, domain::MessageId};
use anyhow::Result;
use serde_json::{Value, json};

impl AppServerHandle {
    pub async fn edit_queued_user_message(
        &self,
        message_id: MessageId,
        text: String,
    ) -> Result<()> {
        self.runtime
            .edit_queued_user_message(message_id, text)
            .await
    }

    pub async fn delete_queued_user_message(&self, message_id: MessageId) -> Result<()> {
        self.runtime.delete_queued_user_message(message_id).await
    }
}

// The asynchronous HTTP endpoint alone echoes its request ID in the payload.
pub(super) fn queued_response(receipt: &SteeringQueueReceipt, request_id: Option<&str>) -> Value {
    let mut response = json!({
        "accepted": true,
        "queued": true,
        "message_id": receipt.message_id,
        "active_turn_id": receipt.active_turn_id,
        "queued_count": receipt.queued_count,
    });
    if let Some(request_id) = request_id {
        response["request_id"] = Value::String(request_id.to_owned());
    }
    response
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::TurnId;

    #[test]
    fn queued_payload_preserves_the_two_wire_shapes() {
        let receipt = SteeringQueueReceipt {
            message_id: MessageId::from_u128(1),
            text: "not part of the response".to_owned(),
            active_turn_id: TurnId::from_u128(2),
            queued_count: 2,
        };
        let mut expected = json!({
            "accepted": true,
            "active_turn_id": receipt.active_turn_id,
            "message_id": receipt.message_id,
            "queued": true,
            "queued_count": 2,
        });
        assert_eq!(queued_response(&receipt, None), expected);
        expected["request_id"] = json!("transport-id");
        assert_eq!(queued_response(&receipt, Some("transport-id")), expected);
    }
}
