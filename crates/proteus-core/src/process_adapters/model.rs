use std::{
    borrow::Cow,
    collections::BTreeMap,
    path::Path,
    pin::Pin,
    sync::{Arc, Mutex as StdMutex},
    time::Duration,
};

use anyhow::{Context, Result, bail};
use async_trait::async_trait;
use futures_util::Stream;
use proteus_module_protocol::{
    ProcessModuleRpcError,
    v1::{
        AsyncHostRequestDispatcher, CancelCause, ComponentBrokerErrorKind, ComponentHostRequest,
        HostRequestFuture, InvocationCancelHandle, InvocationHandle,
    },
};
use serde_json::Value;
use tokio::sync::{Mutex, mpsc};

use super::{ProcessExportClient, ProcessExportConfig};
use crate::{
    contracts::{
        MODEL_HOST_EMIT_METHOD, Model, PROCESS_MODEL_CONTRACT_VERSION,
        PROCESS_MODEL_DESCRIBE_METHOD, PROCESS_MODEL_STREAM_METHOD, ProcessModelDescriptor,
        ProcessModelEvent, ProcessModelInput, ProcessModelOutput, ProcessModelTerminal,
    },
    domain::{ModelRef, ToolSpec},
    model_standard::{CanonicalModelRequest, ModelCapabilities, ModelStreamEvent},
};

mod catalog_cache;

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

pub struct ProcessModel {
    client: Arc<ProcessExportClient>,
    adapter_id: String,
    descriptions: StdMutex<BTreeMap<(String, String), ProcessModelDescriptor>>,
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
        let descriptor: ProcessModelDescriptor = client
            .with_timeout_cap(MODEL_METADATA_BUDGET)
            .invoke_bootstrap(
                PROCESS_MODEL_DESCRIBE_METHOD,
                &crate::contracts::ProcessModelDescribeRequest {
                    model: model.clone(),
                },
            )?;
        crate::contracts::validate_model_session_options(&descriptor.session_options)?;
        if descriptor.adapter_id.trim().is_empty() {
            client.reset();
            bail!("model describe returned an empty adapter_id");
        }
        Ok(Self {
            client,
            adapter_id: descriptor.adapter_id.clone(),
            descriptions: StdMutex::new(BTreeMap::from([(
                (model.provider, model.model),
                descriptor,
            )])),
            stream,
        })
    }

    fn describe_model<T>(
        &self,
        model: &ModelRef,
        select: impl FnOnce(&ProcessModelDescriptor) -> T,
    ) -> Result<T> {
        let key = (model.provider.clone(), model.model.clone());
        if let Some(descriptor) = self.descriptions.lock().unwrap().get(&key) {
            return Ok(select(descriptor));
        }
        // Never hold the cache lock across a broker call: another export of the
        // same component can be the active parent of this callback-free probe.
        let descriptor: ProcessModelDescriptor = self
            .client
            .with_timeout_cap(MODEL_METADATA_BUDGET)
            .invoke_blocking(
                PROCESS_MODEL_DESCRIBE_METHOD,
                &crate::contracts::ProcessModelDescribeRequest {
                    model: model.clone(),
                },
            )?;
        crate::contracts::validate_model_session_options(&descriptor.session_options)?;
        if descriptor.adapter_id != self.adapter_id {
            self.client.reset();
            bail!("model describe changed adapter_id for the same export");
        }
        let selected = select(&descriptor);
        self.descriptions.lock().unwrap().insert(key, descriptor);
        Ok(selected)
    }
}

impl ProcessExportClient {
    async fn start_model_metadata(
        &self,
        method: &str,
        budget: Duration,
    ) -> Result<Option<InvocationHandle>> {
        match self
            .with_timeout_cap(budget)
            .start(
                method,
                Value::Null,
                Arc::new(proteus_module_protocol::v1::NoAsyncHostRequests),
            )
            .await
        {
            Ok(handle) => Ok(Some(handle)),
            Err(error) if error.kind == ComponentBrokerErrorKind::UnsupportedFeature => Ok(None),
            Err(error) => Err(error.into()),
        }
    }

    /// Reads a catalog from the configured export without binding a model.
    pub(crate) async fn model_catalog(
        &self,
        budget: Duration,
    ) -> Result<Option<crate::contracts::ModelCatalog>> {
        let method = crate::contracts::PROCESS_MODEL_CATALOG_METHOD;
        let Some(mut handle) = self
            .start_model_metadata(method, budget)
            .await
            .with_context(|| self.invocation_context(method))?
        else {
            return Ok(None);
        };
        let mut guard = CancelOnDrop(Some(handle.cancel_handle()));
        let terminal = handle
            .result()
            .await
            .with_context(|| self.invocation_context(method))?;
        guard.disarm();
        let result: Option<crate::contracts::ModelCatalog> = self.decode(method, terminal)?;
        if let Some(catalog) = &result {
            if let Err(error) = catalog.validate() {
                self.reset();
                bail!("invalid model catalog: {error}");
            }
        }
        Ok(result)
    }
}

// Explicit metadata cancellation on drop. Stream cancellation is owned by the broker result receiver.
struct CancelOnDrop(Option<InvocationCancelHandle>);

impl CancelOnDrop {
    fn disarm(&mut self) {
        self.0 = None;
    }
}

impl Drop for CancelOnDrop {
    fn drop(&mut self) {
        if let Some(cancel) = self.0.take() {
            let _ = cancel.cancel(CancelCause::User);
        }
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

    async fn catalog(&self) -> Result<Option<crate::contracts::ModelCatalog>> {
        self.client.model_catalog(MODEL_METADATA_BUDGET).await
    }

    async fn quota(&self) -> Result<Option<crate::contracts::ModelQuotaSnapshot>> {
        let method = crate::contracts::PROCESS_MODEL_QUOTA_METHOD;
        let Some(mut handle) = self
            .client
            .start_model_metadata(method, MODEL_METADATA_BUDGET)
            .await?
        else {
            return Ok(None);
        };
        let mut guard = CancelOnDrop(Some(handle.cancel_handle()));
        let terminal = handle.result().await?;
        guard.disarm();
        let result: Option<crate::contracts::ModelQuotaSnapshot> =
            self.client.decode(method, terminal)?;
        if let Some(quota) = &result {
            if let Err(error) = quota.validate() {
                self.client.reset();
                bail!("invalid model quota: {error}");
            }
        }
        Ok(result)
    }

    async fn estimate_input(
        &self,
        request: crate::contracts::ModelInputEstimateRequest,
    ) -> Result<Option<crate::contracts::ModelInputEstimate>> {
        let validation = request.validation_context().map_err(anyhow::Error::msg)?;
        let method = crate::contracts::PROCESS_MODEL_ESTIMATE_METHOD;
        let start = self
            .client
            .start(
                method,
                serde_json::to_value(request)?,
                Arc::new(proteus_module_protocol::v1::NoAsyncHostRequests),
            )
            .await;
        let mut handle = match start {
            Ok(handle) => handle,
            Err(error) if error.kind == ComponentBrokerErrorKind::UnsupportedFeature => {
                return Ok(None);
            }
            Err(error) => return Err(error.into()),
        };
        let mut guard = CancelOnDrop(Some(handle.cancel_handle()));
        let terminal = handle.result().await?;
        guard.disarm();
        let result: Option<crate::contracts::ModelInputEstimate> =
            self.client.decode(method, terminal)?;
        if let Some(estimate) = &result {
            if let Err(error) = validation.validate_response(estimate) {
                self.client.reset();
                bail!("invalid model input estimate: {error}");
            }
        }
        Ok(result)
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
                serde_json::to_value(ProcessModelInput {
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
