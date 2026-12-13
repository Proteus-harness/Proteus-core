use std::{
    borrow::Cow,
    fmt,
    path::Path,
    sync::{Arc, Mutex},
    time::Duration,
};

use anyhow::Result;
use async_trait::async_trait;
use tokio::{sync::oneshot, time::timeout};

use super::AgentRuntime;
use crate::{
    contracts::{Model, ModelEventStream, ModelQuotaSnapshot},
    core::{AppConfig, PreparedAssembly},
    domain::ModelRef,
    model_standard::{CanonicalModelRequest, ModelCapabilities},
};

const WAIT: Duration = Duration::from_secs(3);
const STALE_QUOTA: &str = "model provider changed during quota lookup; retry lookup";

#[derive(Debug)]
struct FixtureQuotaError;

impl fmt::Display for FixtureQuotaError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("inert provider quota failure")
    }
}

impl std::error::Error for FixtureQuotaError {}

#[derive(Clone, Copy)]
enum Reply {
    Value,
    Unsupported,
    Error,
}

type QuotaGate = (oneshot::Sender<()>, oneshot::Receiver<()>);

struct OneShotQuotaModel {
    gate: Mutex<Option<QuotaGate>>,
    reply: Reply,
}

fn quota_sample() -> ModelQuotaSnapshot {
    ModelQuotaSnapshot {
        observed_at: 1,
        plan: Some("inert quota".into()),
        buckets: vec![],
        credits: None,
        notices: vec![],
    }
}

#[async_trait]
impl Model for OneShotQuotaModel {
    fn id(&self) -> Cow<'static, str> {
        Cow::Borrowed("fixture-quota")
    }

    fn capabilities(&self, _: &ModelRef) -> Result<ModelCapabilities> {
        Ok(ModelCapabilities::empty())
    }

    async fn stream(&self, _: CanonicalModelRequest) -> Result<ModelEventStream> {
        panic!("a quota lookup must not run inference")
    }

    async fn quota(&self) -> Result<Option<ModelQuotaSnapshot>> {
        let (entered, release) = self.gate.lock().unwrap().take().expect("one quota lookup");
        entered.send(()).expect("test still awaiting quota entry");
        release.await?;
        match self.reply {
            Reply::Value => Ok(Some(quota_sample())),
            Reply::Unsupported => Ok(None),
            Reply::Error => Err(FixtureQuotaError.into()),
        }
    }
}

fn model_free_config() -> AppConfig {
    AppConfig {
        active_provider: None,
        ..AppConfig::default()
    }
}

async fn model_free_runtime(cwd: &Path) -> AgentRuntime {
    AgentRuntime::builder(model_free_config(), cwd.to_owned())
        .with_config_path(None)
        .build_async()
        .await
        .expect("model-free runtime needs no workers")
}

struct Observation {
    quota_result: Result<Option<ModelQuotaSnapshot>>,
    old_snapshot_alive: bool,
    old_inventory_alive: bool,
}

async fn blocked_lookup(reply: Reply, reload: bool) -> Observation {
    let work = tempfile::tempdir().unwrap();
    let runtime = Arc::new(model_free_runtime(work.path()).await);
    let (entered, wait_entered) = oneshot::channel();
    let (release, wait_release) = oneshot::channel();
    let model = Arc::new(OneShotQuotaModel {
        gate: Mutex::new(Some((entered, wait_release))),
        reply,
    });
    let model_weak = Arc::downgrade(&model);
    runtime
        .services
        .execution_state
        .write()
        .await
        .registry_mut()
        .replace_model_for_test(model);
    let (epoch, snapshot, inventory) = {
        let active = runtime.snapshot().await;
        (
            active.epoch,
            Arc::downgrade(&active),
            Arc::downgrade(&active.registry.tool_inventory),
        )
    };
    let reader = {
        let runtime = runtime.clone();
        tokio::spawn(async move { runtime.model_quota().await })
    };
    timeout(WAIT, wait_entered)
        .await
        .expect("inert provider reaches its gate")
        .unwrap();

    let published = if reload {
        // No provider in the replacement: only the pending read needs the old one.
        Some(
            timeout(WAIT, async {
                let next = PreparedAssembly::from_config(
                    model_free_config(),
                    work.path().to_owned(),
                    None,
                )?;
                runtime.reload_assembly(next, None).await
            })
            .await,
        )
    } else {
        None
    };
    let reader_pending = !reader.is_finished();
    let provider_alive = model_weak.upgrade().is_some();
    let old_snapshot_alive = snapshot.upgrade().is_some();
    let old_inventory_alive = inventory.upgrade().is_some();
    let released = release.send(()).is_ok();
    let quota_result = timeout(WAIT, reader)
        .await
        .expect("quota lookup settles")
        .unwrap();

    if let Some(published) = published {
        let report = published.expect("reload while quota waits").unwrap();
        assert_eq!(report.old_epoch, epoch.as_u64());
        assert_eq!(report.new_epoch, epoch.next().as_u64());
        assert!(
            model_weak.upgrade().is_none(),
            "old provider outlived its read"
        );
    } else {
        assert_eq!(runtime.module_epoch().await, epoch);
    }
    assert!(reader_pending && provider_alive && released);
    Observation {
        quota_result,
        old_snapshot_alive,
        old_inventory_alive,
    }
}

#[tokio::test]
async fn quota_lookup_releases_unrelated_snapshot_before_provider_returns() {
    let observed = blocked_lookup(Reply::Value, true).await;
    assert_eq!(observed.quota_result.unwrap_err().to_string(), STALE_QUOTA);
    assert!(
        !observed.old_snapshot_alive,
        "quota kept the old runtime snapshot"
    );
    assert!(
        !observed.old_inventory_alive,
        "quota kept the old tool inventory"
    );
}

#[tokio::test]
async fn quota_lookup_preserves_provider_error_and_epoch_result() {
    let work = tempfile::tempdir().unwrap();
    let runtime = model_free_runtime(work.path()).await;
    assert_eq!(runtime.model_quota().await.unwrap(), None);
    let live = blocked_lookup(Reply::Value, false).await;
    assert_eq!(live.quota_result.unwrap(), Some(quota_sample()));
    assert!(live.old_snapshot_alive && live.old_inventory_alive);
    assert_eq!(
        blocked_lookup(Reply::Unsupported, false)
            .await
            .quota_result
            .unwrap(),
        None
    );
    assert_eq!(
        blocked_lookup(Reply::Unsupported, true)
            .await
            .quota_result
            .unwrap_err()
            .to_string(),
        STALE_QUOTA
    );
    for reload in [false, true] {
        let error = blocked_lookup(Reply::Error, reload)
            .await
            .quota_result
            .unwrap_err();
        assert!(
            error.is::<FixtureQuotaError>(),
            "provider error was replaced: {error:#}"
        );
        assert_eq!(error.to_string(), "inert provider quota failure");
    }
}
