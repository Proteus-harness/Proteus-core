use super::*;
use crate::contracts::{
    WorkflowCheckpointPrefix, WorkflowHistoryCheckpoint, WorkflowHistoryUpdate,
};

struct AppendProbe;

#[async_trait]
impl Workflow for AppendProbe {
    async fn run(
        &self,
        task: AgentTask,
        history: Vec<CanonicalMessage>,
        ctx: crate::contracts::WorkflowInvocationContext,
    ) -> Result<WorkflowOutput> {
        let ctx = ctx.into_agent()?;
        let recorder = ctx.history_recorder;
        let checkpoint = |rows| WorkflowHistoryCheckpoint {
            history: WorkflowHistoryUpdate::new(rows),
            tool_results: vec![],
            preparation_target: None,
        };
        let rows: Vec<_> = (0..3)
            .map(|i| {
                CanonicalMessage::text(
                    MessageRole::Assistant,
                    format!("{i}{}", "x".repeat(1024 * 1024)),
                )
            })
            .collect();
        let first = WorkflowCheckpointPrefix::of(&rows)?;
        let (ack, confirmed) = recorder
            .checkpoint_append(None, checkpoint(rows.clone()))
            .await?;
        assert!(confirmed);
        assert_eq!(ack.messages[history.len()..], rows);
        let mut wrong = rows.clone();
        wrong[0].metadata = serde_json::json!({"new": true}).into();
        let fake = WorkflowCheckpointPrefix::of(&wrong)?;
        let suffix = CanonicalMessage::text(MessageRole::Assistant, "finished");
        let delta = checkpoint(vec![suffix.clone()]);
        assert!(
            recorder
                .checkpoint_append(Some(fake), delta.clone())
                .await
                .is_err()
        );
        let (ack, _) = recorder.checkpoint_append(Some(first), delta).await?;
        assert_eq!(ack.history.new_messages[..rows.len()], rows);
        assert_eq!(ack.history.new_messages.last(), Some(&suffix));
        assert!(ack.history.new_messages[0].parts.is_cold());
        let mut result = successful_messages(history, task, "finished");
        result.new_messages = ack.history.new_messages;
        Ok(result)
    }
}

#[tokio::test]
async fn checkpoint_append_reuses_cold_rows_and_rejects_a_stale_base_before_committing() {
    let cwd = tempfile::tempdir().unwrap();
    let runtime = AgentRuntime::builder(AppConfig::default(), cwd.path().to_owned())
        .with_session_storage(crate::test_support::storage(std::path::Path::new(".")))
        .with_module_catalog(test_catalog())
        .build()
        .unwrap();
    replace_workflow_for_test(&runtime, Arc::new(AppendProbe)).await;
    runtime.run("probe".into()).await.unwrap();
    let live = runtime.history().await.unwrap();
    assert_eq!(live.len(), 5);
    assert_eq!(live.last().unwrap().display_text(), "finished");
}
