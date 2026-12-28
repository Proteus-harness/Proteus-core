use std::{
    borrow::Cow,
    collections::VecDeque,
    path::Path,
    pin::Pin,
    sync::{Arc, Mutex as StdMutex},
    time::Duration,
};

use anyhow::{Result, bail};
use async_trait::async_trait;
use futures_util::Stream;
use proteus_module_protocol::{
    ProcessModuleRpcError,
    v1::{
        AsyncHostRequestDispatcher, ComponentBrokerErrorKind, ComponentHostRequest,
        HostRequestFuture, NoAsyncHostRequests,
    },
};
use serde::de::DeserializeOwned;
use serde_json::Value;
use tokio::sync::{Mutex, mpsc};

use super::{ProcessExportClient, ProcessExportConfig};
use crate::{
    contracts::{
        MODEL_HOST_EMIT_METHOD, Model, ModelCatalog, ModelQuotaSnapshot,
        PROCESS_MODEL_CATALOG_METHOD, PROCESS_MODEL_CONTRACT_VERSION,
        PROCESS_MODEL_DESCRIBE_METHOD, PROCESS_MODEL_STREAM_METHOD, ProcessModelDescriptor,
        ProcessModelEvent, ProcessModelInput, ProcessModelOutput, ProcessModelTerminal,
    },
    domain::{ModelRef, ToolSpec},
    model_standard::{CanonicalModelRequest, ModelCapabilities, ModelStreamEvent},
};

mod catalog_cache;
#[cfg(all(test, unix))]
#[path = "model/metadata_cancellation_tests.rs"]
mod metadata_cancellation_tests;
mod request_encoding;

/// Metadata can be fetched independently of generation. Keep its deadline in
/// the broker so timeout also cancels the invocation in the worker.
const MODEL_METADATA_BUDGET: Duration = Duration::from_secs(5);
// Desktop gives configuration requests a 30-second HTTP deadline. Leave
// time for connection setup and the response around the remote lookup.
const MODEL_DISCOVERY_BUDGET: Duration = Duration::from_secs(25);

pub(crate) enum CatalogRead {
    Interactive,
    Discover,
    Refresh,
}

// An export can be reused while users select many models. Keep recently
// used schemas, not every successfully described model for this generation.
const MAX_CACHED_DESCRIPTORS: usize = 64;

#[derive(Default)]
struct DescriptorCache(VecDeque<(ModelRef, Arc<ProcessModelDescriptor>)>);

impl DescriptorCache {
    fn get(&mut self, model: &ModelRef) -> Option<Arc<ProcessModelDescriptor>> {
        if let Some((key, descriptor)) = self.0.back()
            && key == model
        {
            return Some(Arc::clone(descriptor));
        }
        let index = self.0.iter().rposition(|(key, _)| key == model)?;
        let entry = self.0.remove(index).expect("found model descriptor");
        let descriptor = Arc::clone(&entry.1);
        self.0.push_back(entry);
        Some(descriptor)
    }

    fn insert(
        &mut self,
        model: ModelRef,
        descriptor: Arc<ProcessModelDescriptor>,
    ) -> Option<Arc<ProcessModelDescriptor>> {
        // A concurrent describe may already have installed this key. Replace
        // that entry rather than evicting an additional, still-useful model.
        let retired = if let Some(index) = self.0.iter().rposition(|(key, _)| key == &model) {
            self.0.remove(index)
        } else if self.0.len() == MAX_CACHED_DESCRIPTORS {
            self.0.pop_front()
        } else {
            None
        };
        self.0.push_back((model, descriptor));
        retired.map(|(_, descriptor)| descriptor)
    }
}

#[cfg(test)]
mod descriptor_cache_tests {
    use super::*;

    fn descriptor(label: &str) -> Arc<ProcessModelDescriptor> {
        Arc::new(ProcessModelDescriptor {
            adapter_id: label.into(),
            capabilities: ModelCapabilities::empty(),
            hosted_tools: Vec::new(),
            session_options: Vec::new(),
        })
    }

    #[test]
    fn describing_many_models_retires_only_cold_unowned_descriptors() {
        let mut cache = DescriptorCache::default();
        let hot = ModelRef::new("provider", "hot");
        let old = ModelRef::new("provider", "old");
        let initial = descriptor("old");
        let retired = Arc::downgrade(&initial);
        cache.insert(hot.clone(), descriptor("hot"));
        cache.insert(old.clone(), initial);
        for i in 0..1_024 {
            assert_eq!(cache.get(&hot).unwrap().adapter_id, "hot");
            let key = ModelRef::new("provider", i.to_string());
            cache.insert(key, descriptor("cold"));
        }
        assert!(
            retired.upgrade().is_none(),
            "old descriptor still owned by cache"
        );
        assert!(cache.get(&old).is_none());
        assert_eq!(cache.get(&hot).unwrap().adapter_id, "hot");

        let last = ModelRef::new("provider", "1023");
        let owned = cache.get(&last).unwrap();
        cache.insert(last.clone(), descriptor("replaced"));
        cache.insert(ModelRef::new("other", "1023"), descriptor("other"));
        assert_eq!(owned.adapter_id, "cold");
        assert_eq!(cache.get(&last).unwrap().adapter_id, "replaced");
        assert_eq!(
            cache
                .get(&ModelRef::new("other", "1023"))
                .unwrap()
                .adapter_id,
            "other"
        );
    }
}

pub struct ProcessModel {
    client: Arc<ProcessExportClient>,
    adapter_id: String,
    descriptions: StdMutex<DescriptorCache>,
    stream: bool,
}

impl ProcessModel {
    pub fn new(
        config: ProcessExportConfig,
        cwd: &Path,
        stream: bool,
        timeout_ms: u64,
        model: ModelRef,
    ) -> Result<Self> {
        let client = Arc::new(ProcessExportClient::connect(
            "model",
            PROCESS_MODEL_CONTRACT_VERSION,
            config,
            cwd,
            timeout_ms,
        )?);
        let request = crate::contracts::ProcessModelDescribeRequest { model };
        let descriptor: ProcessModelDescriptor = client
            .with_timeout_cap(MODEL_METADATA_BUDGET)
            .invoke_bootstrap(PROCESS_MODEL_DESCRIBE_METHOD, &request)?;
        crate::contracts::validate_model_session_options(&descriptor.session_options)?;
        if descriptor.adapter_id.trim().is_empty() {
            client.reset();
            bail!("model describe returned an empty adapter_id");
        }
        let model = request.model;
        let adapter_id = descriptor.adapter_id.clone();
        let mut descriptions = DescriptorCache::default();
        descriptions.insert(model, Arc::new(descriptor));
        Ok(Self {
            client,
            adapter_id,
            descriptions: StdMutex::new(descriptions),
            stream,
        })
    }

    fn describe_model<T>(
        &self,
        model: &ModelRef,
        select: impl FnOnce(&ProcessModelDescriptor) -> T,
    ) -> Result<T> {
        let cached = self.descriptions.lock().unwrap().get(model);
        if let Some(descriptor) = cached {
            // Tool schemas and option lists can be sizable. Only the Arc
            // lookup belongs under the metadata cache mutex.
            return Ok(select(&descriptor));
        }
        // Never hold the cache lock across a broker call: another export of the
        // same component can be the active parent of this callback-free probe.
        let request = crate::contracts::ProcessModelDescribeRequest {
            model: model.clone(),
        };
        let descriptor: ProcessModelDescriptor = self
            .client
            .with_timeout_cap(MODEL_METADATA_BUDGET)
            .invoke_blocking(PROCESS_MODEL_DESCRIBE_METHOD, &request)?;
        crate::contracts::validate_model_session_options(&descriptor.session_options)?;
        if descriptor.adapter_id != self.adapter_id {
            self.client.reset();
            bail!("model describe changed adapter_id for the same export");
        }
        let selected = select(&descriptor);
        let model = request.model;
        let descriptor = Arc::new(descriptor);
        let retired = self.descriptions.lock().unwrap().insert(model, descriptor);
        drop(retired);
        Ok(selected)
    }
}

impl ProcessExportClient {
    // Only admission can signal a missing feature. Once admitted, even a
    // provider error named "UnsupportedFeature" is a real invocation error.
    async fn model_metadata<R: DeserializeOwned>(
        &self,
        method: &str,
        params: Value,
        label: &str,
        validate: impl FnOnce(&R) -> Result<(), String>,
    ) -> Result<Option<R>> {
        let broker_error = |error| {
            let error = anyhow::Error::new(error);
            // Catalog discovery includes the export in broker diagnostics.
            if method == PROCESS_MODEL_CATALOG_METHOD {
                error.context(self.invocation_context(method))
            } else {
                error
            }
        };
        let mut handle = match self
            .start(method, params, Arc::new(NoAsyncHostRequests))
            .await
        {
            Ok(handle) => handle,
            Err(error) if error.kind == ComponentBrokerErrorKind::UnsupportedFeature => {
                return Ok(None);
            }
            Err(error) => return Err(broker_error(error)),
        };
        // Closing the terminal receiver wakes the broker's cancellation
        // path. A separate cancel ACK would block a dropped async caller.
        let terminal = handle.result().await.map_err(broker_error)?;
        let result: Option<R> = self.decode(method, terminal)?;
        if let Some(value) = &result
            && let Err(error) = validate(value)
        {
            self.reset();
            bail!("invalid model {label}: {error}");
        }
        Ok(result)
    }

    /// Reads a catalog from the configured export without binding a model.
    pub(crate) async fn model_catalog(&self, budget: Duration) -> Result<Option<ModelCatalog>> {
        self.with_timeout_cap(budget)
            .model_metadata(
                PROCESS_MODEL_CATALOG_METHOD,
                Value::Null,
                "catalog",
                ModelCatalog::validate,
            )
            .await
    }
}

struct EventSink {
    next: Arc<Mutex<u64>>,
    events: mpsc::Sender<Result<ModelStreamEvent>>,
}

impl AsyncHostRequestDispatcher for EventSink {
    fn dispatch(&self, request: ComponentHostRequest) -> HostRequestFuture {
        let events = self.events.clone();
        // Parse synchronously, but serialize validation and acknowledged delivery below.
        let parsed = if request.method == MODEL_HOST_EMIT_METHOD {
            serde_json::from_value::<ProcessModelEvent>(request.params)
                .map_err(|e| ProcessModuleRpcError::new(-32602, e.to_string()))
        } else {
            Err(ProcessModuleRpcError::new(
                -32601,
                "unsupported model host method",
            ))
        };
        // The per-invocation counter is shared by all concurrent callbacks.
        let next = self.next.clone();
        Box::pin(async move {
            let mut next = next.lock().await;
            let input = match parsed.and_then(|input| {
                if input.sequence != *next
                    || matches!(
                        input.event,
                        ModelStreamEvent::Response { .. } | ModelStreamEvent::Error { .. }
                    )
                {
                    Err(ProcessModuleRpcError::new(
                        -32602,
                        "invalid model event sequence or terminal event in emit",
                    ))
                } else {
                    Ok(input)
                }
            }) {
                Ok(input) => input,
                Err(error) => {
                    // A worker cannot turn a rejected callback into success by ignoring its RPC error.
                    let _ = events
                        .send(Err(anyhow::anyhow!(
                            "invalid model stream: {}",
                            error.message
                        )))
                        .await;
                    return Err(error);
                }
            };
            events
                .send(Ok(input.event))
                .await
                .map_err(|_| ProcessModuleRpcError::new(-32000, "model stream consumer closed"))?;
            *next = next.checked_add(1).ok_or_else(|| {
                ProcessModuleRpcError::new(-32602, "model event sequence overflow")
            })?;
            Ok(Value::Null)
        })
    }
}

#[async_trait]
impl Model for ProcessModel {
    fn id(&self) -> Cow<'static, str> {
        Cow::Owned(self.adapter_id.clone())
    }
    fn capabilities(&self, model: &ModelRef) -> anyhow::Result<ModelCapabilities> {
        self.describe_model(model, |descriptor| descriptor.capabilities.clone())
    }
    fn provider_hosted_tools(&self, model: &ModelRef) -> anyhow::Result<Vec<ToolSpec>> {
        self.describe_model(model, |descriptor| descriptor.hosted_tools.clone())
    }

    fn session_options(
        &self,
        model: &ModelRef,
    ) -> Result<Vec<crate::contracts::ModelSessionOption>> {
        self.describe_model(model, |descriptor| descriptor.session_options.clone())
    }

    async fn catalog(&self) -> Result<Option<ModelCatalog>> {
        self.client.model_catalog(MODEL_METADATA_BUDGET).await
    }

    async fn quota(&self) -> Result<Option<ModelQuotaSnapshot>> {
        self.client
            .with_timeout_cap(MODEL_METADATA_BUDGET)
            .model_metadata(
                crate::contracts::PROCESS_MODEL_QUOTA_METHOD,
                Value::Null,
                "quota",
                ModelQuotaSnapshot::validate,
            )
            .await
    }

    async fn estimate_input(
        &self,
        request: crate::contracts::ModelInputEstimateRequest,
    ) -> Result<Option<crate::contracts::ModelInputEstimate>> {
        let validation = request.validation_context().map_err(anyhow::Error::msg)?;
        self.client
            .model_metadata(
                crate::contracts::PROCESS_MODEL_ESTIMATE_METHOD,
                request_encoding::encode_input_estimate(request)?,
                "input estimate",
                |estimate| validation.validate_response(estimate),
            )
            .await
    }

    async fn stream(
        &self,
        request: CanonicalModelRequest,
    ) -> Result<Pin<Box<dyn Stream<Item = Result<ModelStreamEvent>> + Send>>> {
        let (tx, mut rx) = mpsc::channel(1);
        let sink = Arc::new(EventSink {
            next: Arc::new(Mutex::new(0)),
            events: tx,
        });
        let client = self.client.clone();
        let mut handle = client
            .start(
                PROCESS_MODEL_STREAM_METHOD,
                request_encoding::encode(ProcessModelInput {
                    request,
                    stream: self.stream,
                })?,
                sink,
            )
            .await?;
        // Before the first poll the handle owns the result receiver; once
        // polled, handle.result() owns it. Its Drop wakes the broker to cancel
        // an abandoned invocation without waiting for a control ACK here.
        Ok(Box::pin(async_stream::try_stream! {
            let mut terminal = Box::pin(handle.result());
            let mut received = 0u64;
            let terminal = loop {
                let next = tokio::select! {
                    event = rx.recv(), if !rx.is_closed() || !rx.is_empty() => Ok(event),
                    result = &mut terminal => Err(result),
                };
                match next {
                    Ok(Some(event)) => {
                        if event.is_err() { client.reset(); }
                        received += 1;
                        yield event?;
                    }
                    Ok(None) => {},
                    Err(result) => break result,
                }
            };
            // Callback acknowledgement can precede consumer delivery of the last queued item.
            while let Ok(event) = rx.try_recv() {
                if event.is_err() { client.reset(); }
                received += 1; yield event?;
            }
            let output: ProcessModelOutput = client.decode(PROCESS_MODEL_STREAM_METHOD, terminal?).map_err(model_invocation_error)?;
            if output.event_count != received {
                client.reset();
                Err(anyhow::anyhow!("model terminal event_count does not match emitted events"))?;
            }
            match output.terminal {
                ProcessModelTerminal::Response { response } => yield ModelStreamEvent::Response { response },
                ProcessModelTerminal::StreamError { failure } => yield ModelStreamEvent::Error { failure },
                ProcessModelTerminal::RequestError { failure } => Err(anyhow::Error::new(failure))?,
            }
        }))
    }
}

fn model_invocation_error(error: anyhow::Error) -> anyhow::Error {
    if let Some(invocation) = error.downcast_ref::<super::ProcessInvocationError>()
        && matches!(
            invocation.failure(),
            super::ProcessInvocationFailure::Canceled
        )
    {
        return crate::model_standard::ModelFailure::new(
            crate::model_standard::ModelFailureKind::Interrupted,
            error.to_string(),
        )
        .into();
    }
    error
}
