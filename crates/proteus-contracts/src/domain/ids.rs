use uuid::Uuid;

pub use proteus_kernel_contracts::ids::{
    CallId, ExecutionId, RecordId, new_call_id, new_execution_id, new_record_id,
};

pub type SessionId = Uuid;
pub type ThreadId = Uuid;
pub type TurnId = Uuid;
pub type MessageId = Uuid;
pub type PartId = Uuid;
pub type ExchangeId = Uuid;
pub type EventId = Uuid;

pub fn new_session_id() -> SessionId {
    Uuid::new_v4()
}

pub fn new_thread_id() -> ThreadId {
    Uuid::new_v4()
}

pub fn new_turn_id() -> TurnId {
    Uuid::new_v4()
}

pub fn new_message_id() -> MessageId {
    Uuid::new_v4()
}

pub fn new_part_id() -> PartId {
    Uuid::new_v4()
}

pub fn new_exchange_id() -> ExchangeId {
    Uuid::new_v4()
}

pub fn new_event_id() -> EventId {
    Uuid::new_v4()
}
