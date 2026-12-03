use std::{path::Path, sync::Arc};

use anyhow::Result;
use async_trait::async_trait;
use proteus_module_protocol::{
    ProcessModuleRpcError,
    v3::{
        AsyncHostRequestDispatcher, ComponentHostRequest, HostRequestFuture, NoAsyncHostRequests,
    },
};
use serde::Serialize;
use serde_json::Value;

use crate::{
    contracts::{
        CONTEXT_HOST_PROVIDER_METHOD, CancellationToken, ContextBuildInput, ContextBuilder,
        ExecutionAttribution, PROCESS_CONTEXT_BUILD_METHOD, PROCESS_CONTEXT_CONTRACT_VERSION,
        PROCESS_CONTEXT_PROVIDER_CONTRACT_VERSION, PROCESS_CONTEXT_PROVIDER_METHOD,
        ProcessContextChunksResponse, ProcessContextInput, ProcessContextProviderInput,
        ProcessContextResponse,
    },
    domain::{ContextBundle, ContextChunk},
};

use super::{
    ProcessExportClient, ProcessExportConfig,
    host_rpc::{callback_error, decode, encode},
};

const DEFAULT_TIMEOUT_MS: u64 = 30_000;

type ContextProviders = Arc<[(String, Arc<ProcessContextProvider>)]>;

pub struct ProcessContextBuilder {
    client: Arc<ProcessExportClient>,
    providers: ContextProviders,
}

impl ProcessContextBuilder {
    pub fn new(
        config: ProcessExportConfig,
        workspace: &Path,
        providers: Vec<(String, Arc<ProcessContextProvider>)>,
    ) -> Result<Self> {
        Ok(Self {
            client: Arc::new(ProcessExportClient::connect(
                "context",
                PROCESS_CONTEXT_CONTRACT_VERSION,
                config,
                workspace,
                DEFAULT_TIMEOUT_MS,
            )?),
            providers: providers.into(),
        })
    }
}

#[async_trait]
impl ContextBuilder for ProcessContextBuilder {
    async fn build(&self, input: ContextBuildInput) -> Result<ContextBundle> {
        let request = ProcessContextInput {
            task: input.task,
            attribution: input.attribution,
        };
        let cancellation = input.scope.cancellation;
        let dispatcher: Arc<dyn AsyncHostRequestDispatcher> = Arc::new(ContextDispatcher {
            attribution: input.attribution,
            cancellation: cancellation.clone(),
            providers: Arc::clone(&self.providers),
        });
        let response: ProcessContextResponse = self
            .client
            .invoke_with_dispatcher_and_cancellation(
                PROCESS_CONTEXT_BUILD_METHOD,
                request,
                dispatcher,
                &cancellation,
            )
            .await?;
        Ok(response.result)
    }
}

struct ContextDispatcher {
    attribution: ExecutionAttribution,
    cancellation: CancellationToken,
    providers: ContextProviders,
}

impl AsyncHostRequestDispatcher for ContextDispatcher {
    fn dispatch(&self, request: ComponentHostRequest) -> HostRequestFuture {
        let method = request.method;
        match method.as_str() {
            CONTEXT_HOST_PROVIDER_METHOD => {
                let input = match decode::<ProcessContextProviderInput>(request.params, &method) {
                    Ok(input) => input,
                    Err(error) => return Box::pin(async move { Err(error) }),
                };
                let Some(provider) = self
                    .providers
                    .iter()
                    .find(|(id, _)| id == &input.provider_id)
                    .map(|(_, provider)| Arc::clone(provider))
                else {
                    let error = ProcessModuleRpcError::new(
                        -32602,
                        format!("unknown context provider: {}", input.provider_id),
                    );
                    return Box::pin(async move { Err(error) });
                };
                let attribution = self.attribution;
                let cancellation = self.cancellation.clone();
                Box::pin(async move {
                    host_result(
                        provider.provide(input, attribution, &cancellation).await,
                        &method,
                    )
                })
            }
            _ => Box::pin(async move {
                Err(ProcessModuleRpcError::new(
                    -32601,
                    format!("context host method is not implemented: {method}"),
                ))
            }),
        }
    }
}

pub struct ProcessContextProvider {
    client: Arc<ProcessExportClient>,
    skills: crate::domain::SkillRuntimeSettings,
}

impl ProcessContextProvider {
    pub fn new(
        config: ProcessExportConfig,
        workspace: &Path,
        skills: crate::domain::SkillRuntimeSettings,
    ) -> Result<Self> {
        Ok(Self {
            skills,
            client: Arc::new(ProcessExportClient::connect(
                "context_provider",
                PROCESS_CONTEXT_PROVIDER_CONTRACT_VERSION,
                config,
                workspace,
                DEFAULT_TIMEOUT_MS,
            )?),
        })
    }

    async fn provide(
        &self,
        input: ProcessContextProviderInput,
        attribution: ExecutionAttribution,
        cancellation: &CancellationToken,
    ) -> Result<Vec<ContextChunk>> {
        let request = crate::contracts::ProcessContextProviderRequest {
            input,
            attribution,
            skills: self.skills.clone(),
        };
        let response: ProcessContextChunksResponse = self
            .client
            .invoke_with_dispatcher_and_cancellation(
                PROCESS_CONTEXT_PROVIDER_METHOD,
                request,
                Arc::new(NoAsyncHostRequests),
                cancellation,
            )
            .await?;
        Ok(response.result)
    }

    pub(crate) async fn skill_catalog(
        &self,
        cwd: &Path,
    ) -> Result<Option<crate::domain::SkillCatalog>> {
        let mut response: crate::contracts::ProcessSkillCatalogResponse = self
            .client
            .invoke(
                crate::contracts::PROCESS_CONTEXT_PROVIDER_CATALOG_METHOD,
                &crate::contracts::ProcessSkillCatalogInput {
                    cwd: cwd.to_path_buf(),
                    skills: self.skills.clone(),
                },
            )
            .await?;
        if let Some(catalog) = &mut response.result {
            catalog.validate().map_err(anyhow::Error::msg)?;
            for skill in &mut catalog.skills {
                skill.enabled &= !self.skills.disabled.contains(&skill.id);
            }
        }
        Ok(response.result)
    }
}

fn host_result<T: Serialize>(
    result: Result<T>,
    method: &str,
) -> Result<Value, ProcessModuleRpcError> {
    encode(
        result.map_err(|error| callback_error(method, &error))?,
        method,
    )
}
