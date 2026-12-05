use super::{config::new_request_id, sessions::server_for_session, state::HttpAppState};
use crate::app_server::{StdioOutput, command_response};

use proteus_contracts::app_protocol::http::{
    DeleteQueuedMessageRequest, EditQueuedMessageRequest, ResendRetainedMessageRequest,
};

pub(super) async fn edit(state: &HttpAppState, request: EditQueuedMessageRequest) -> StdioOutput {
    let result = async {
        let server = server_for_session(state, request.session_dir).await?;
        server
            .edit_queued_user_message(request.message_id, request.text)
            .await?;
        Ok(None)
    }
    .await;
    command_response(request.id, result)
}

pub(super) async fn delete(
    state: &HttpAppState,
    request: DeleteQueuedMessageRequest,
) -> StdioOutput {
    let result = async {
        let server = server_for_session(state, request.session_dir).await?;
        server
            .delete_queued_user_message(request.message_id)
            .await?;
        state.emit_session_activity_for_server(&server).await;
        Ok(None)
    }
    .await;
    command_response(request.id, result)
}

pub(super) async fn resend(
    state: &HttpAppState,
    request: ResendRetainedMessageRequest,
) -> StdioOutput {
    let run_id = request.id.unwrap_or_else(new_request_id);
    let result = async {
        let server = server_for_session(state, request.session_dir).await?;
        server
            .admit_retained_user_message(run_id.clone(), request.message_id)
            .await?;
        state.emit_session_activity_for_server(&server).await;
        Ok(None)
    }
    .await;
    command_response(Some(run_id), result)
}
