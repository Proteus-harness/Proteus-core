use super::*;

#[tokio::test]
async fn standalone_execution_routes_require_auth_and_leave_chat_state_alone() {
    let (state, server, _root) = test_state().await;
    let session_dir = server.session_dir_path().unwrap();
    assert!(!session_dir.exists());

    let submission = json!({"submission_id": uuid::Uuid::new_v4(), "values": [3, 1, 4]});
    let execution = format!("/executions/{}", uuid::Uuid::new_v4());
    for mut request in [
        authed_json_request("/executions/aggregate", submission.clone()),
        authed_get_request(&execution),
    ] {
        request.headers_mut().remove(AUTHORIZATION);
        let response = route_request(state.clone(), request).await.unwrap();
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    }

    for (request, status) in [
        (
            authed_json_request("/executions/aggregate", json!({"values": [1]})),
            StatusCode::BAD_REQUEST,
        ),
        (
            authed_get_request("/executions/not-a-uuid"),
            StatusCode::BAD_REQUEST,
        ),
        (
            authed_json_request("/executions/aggregate", submission),
            StatusCode::NOT_FOUND,
        ),
        (authed_get_request(&execution), StatusCode::NOT_FOUND),
    ] {
        let response = route_request(state.clone(), request).await.unwrap();
        assert_eq!(response.status(), status);
        assert_eq!(
            response
                .headers()
                .get("access-control-allow-origin")
                .unwrap(),
            "http://127.0.0.1:1430"
        );
        let body: Value = serde_json::from_slice(&response_bytes(response).await).unwrap();
        assert_eq!(body["ok"], false);
    }

    assert_eq!(state.all_servers().await.len(), 1);
    assert!(!session_dir.exists());
    server.shutdown().await;
}
