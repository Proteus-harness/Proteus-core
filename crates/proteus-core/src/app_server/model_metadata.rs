use super::AppServerHandle;

impl AppServerHandle {
    /// Discovery only; independent of chat turns, transcript and UI extensions.
    pub async fn model_quota(
        &self,
    ) -> anyhow::Result<Option<crate::contracts::ModelQuotaSnapshot>> {
        let result = self.runtime.model_quota_with_retirement().await;
        // Failed or generation-stale lookups keep their conservative rearm.
        if !matches!(&result, Ok((_, false))) {
            self.rearm_idle_worker_retirement().await;
        }
        result.map(|(quota, _)| quota)
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    #[tokio::test]
    async fn quota_deadline_follows_the_bound_component_not_the_profile_alias() {
        let workspace = tempfile::tempdir().unwrap();
        let fixture = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/process_model.py");
        for retirable in [false, true] {
            let config = serde_json::from_value(json!({
                "active_provider": "ui-alias",
                "providers": {"ui-alias":{"provider":"fixture-route","model":"test","stream":true}},
                "components": {"model-worker": {
                    "command":"python3","args":["-B", fixture], "release_when_idle":retirable,
                    "exports":{"model":{"fixture-route":{}}}
                }},
                "module_config": {"model":{"fixture-route":{
                    "descriptor":{"adapter_id":"adapter-id-not-route",
                        "capabilities":crate::model_standard::ModelCapabilities::basic_text_and_tools(),
                        "hosted_tools":[],"session_options":[]}
                }}}
            })).unwrap();
            let server =
                super::super::AgentAppServer::launch(config, workspace.path().into(), None)
                    .await
                    .unwrap();
            let mut watch = server.watch_worker_idle().await;
            watch.borrow_and_update();
            assert!(server.model_quota().await.unwrap().is_none());
            assert_eq!(watch.has_changed().unwrap(), retirable);
            server.shutdown().await;
        }
    }
}
