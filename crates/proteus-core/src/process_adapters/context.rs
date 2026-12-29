use std::{collections::HashSet, path::Path, sync::Arc};

use anyhow::Result;
use async_trait::async_trait;
use proteus_module_protocol::{
    ProcessModuleRpcError,
    v1::{
        AsyncHostRequestDispatcher, ComponentHostRequest, HostRequestFuture, NoAsyncHostRequests,
    },
};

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

pub(crate) type ContextProviders = Arc<[Arc<ProcessContextProvider>]>;

pub struct ProcessContextBuilder {
    client: ProcessExportClient,
    providers: ContextProviders,
    disabled: Arc<[String]>,
}

impl ProcessContextBuilder {
    pub fn new(
        config: ProcessExportConfig,
        workspace: &Path,
        providers: ContextProviders,
        disabled: Arc<[String]>,
    ) -> Result<Self> {
        Ok(Self {
            client: ProcessExportClient::connect(
                "context",
                PROCESS_CONTEXT_CONTRACT_VERSION,
                config,
                workspace,
                DEFAULT_TIMEOUT_MS,
            )?,
            providers,
            disabled,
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
            disabled: Arc::clone(&self.disabled),
        });
        let response: ProcessContextResponse = self
            .client
            .invoke_with_dispatcher_factory(
                PROCESS_CONTEXT_BUILD_METHOD,
                request,
                |input| super::host_rpc::encode_task_input(input, |input| &mut input.task.text),
                move |_| dispatcher,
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
    disabled: Arc<[String]>,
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
                    .find(|provider| provider.module_id() == input.provider_id.as_str())
                    .cloned()
                else {
                    // Context modules may still request an explicitly disabled
                    // source by ID. It contributes nothing, unlike a typo.
                    if self.disabled.contains(&input.provider_id) {
                        return Box::pin(
                            async move { encode(Vec::<ContextChunk>::new(), &method) },
                        );
                    }
                    let error = ProcessModuleRpcError::new(
                        -32602,
                        format!("unknown context provider: {}", input.provider_id),
                    );
                    return Box::pin(async move { Err(error) });
                };
                let attribution = self.attribution;
                let cancellation = self.cancellation.clone();
                Box::pin(async move {
                    let chunks = provider
                        .provide(input, attribution, &cancellation)
                        .await
                        .map_err(|error| callback_error(&method, &error))?;
                    encode_context_chunks(chunks, &method)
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

/// Relay the context builder's owned chunks without allocating a second body.
pub(super) fn encode_context_bundle(
    mut bundle: ContextBundle,
    method: &str,
) -> Result<serde_json::Value, ProcessModuleRpcError> {
    // Preserve the straightforward serializer for empty/small replies.
    let mut bytes = 0usize;
    if !bundle.chunks.iter().any(|chunk| {
        bytes = bytes.saturating_add(chunk.content.len());
        bytes >= 8 * 1024
    }) {
        return encode(bundle, method);
    }
    let chunks = std::mem::take(&mut bundle.chunks);
    let mut value = encode(&bundle, method)?;
    if let Some(slot) = value
        .get_mut("chunks")
        .filter(|slot| slot.as_array().is_some_and(Vec::is_empty))
    {
        *slot = encode_context_chunks(chunks, method)?;
        return Ok(value);
    }
    // The canonical type owns the wire shape, even if the layout changes.
    bundle.chunks = chunks;
    encode(bundle, method)
}

fn encode_context_chunks(
    chunks: Vec<ContextChunk>,
    method: &str,
) -> Result<serde_json::Value, ProcessModuleRpcError> {
    use serde_json::Value;

    let mut encoded = Vec::with_capacity(chunks.len());
    for mut chunk in chunks {
        // The provider already supplied owned text. Serde still owns the
        // field layout and validates paths/metadata without a second body copy.
        let content = std::mem::take(&mut chunk.content);
        let mut item = encode(&chunk, method)?;
        if let Some(slot) = item
            .get_mut("content")
            .filter(|slot| slot.as_str() == Some(""))
        {
            *slot = Value::String(content);
        } else {
            // Keep the normal encoding if the canonical type changes its wire shape.
            chunk.content = content;
            item = encode(chunk, method)?;
        }
        encoded.push(item);
    }
    Ok(Value::Array(encoded))
}

#[cfg(test)]
mod chunk_relay_tests {
    use super::*;
    use crate::domain::ContextRenderMode;

    #[test]
    fn chunk_relay_moves_the_owned_bodies_without_changing_the_wire() {
        let chunks = vec![
            ContextChunk::new("repo", "строка 🦀 \n".repeat(8192))
                .with_path(std::path::PathBuf::from("lib/код"))
                .with_metadata(serde_json::json!({"z": [1], "a": true}))
                .with_render_mode(ContextRenderMode::Verbatim)
                .with_score(0.875),
            ContextChunk::new("empty", ""),
            ContextChunk::new("other", "second").with_score(f32::NAN),
        ];
        let expected = encode(&chunks, "context fixture").unwrap();
        let body_owners = chunks
            .iter()
            .map(|chunk| chunk.content.as_ptr())
            .collect::<Vec<_>>();
        let output = encode_context_chunks(chunks, "context fixture").unwrap();
        assert_eq!(
            serde_json::to_vec(&output).unwrap(),
            serde_json::to_vec(&expected).unwrap()
        );
        let kept = output
            .as_array()
            .unwrap()
            .iter()
            .zip(body_owners)
            .filter(|(row, pointer)| row["content"].as_str().unwrap().as_ptr() == *pointer)
            .count();
        println!("retained original body allocations: {kept}/3");
        assert_eq!(kept, 3);
    }

    #[test]
    fn workflow_context_preserves_exact_bundle_bytes_and_moves_large_chunks() {
        for bytes in [0, 8_191, 8_192, 8_193, 64 * 1024] {
            let bundle = ContextBundle::new(vec![
                ContextChunk::new("repo", "x".repeat(bytes))
                    .with_render_mode(ContextRenderMode::Verbatim)
                    .with_score(0.5)
                    .with_metadata(serde_json::json!({"z": [1, -0.0], "a": true})),
                ContextChunk::new("file", "")
                    .with_path(std::path::PathBuf::from("lib/код"))
                    .with_score(f32::NAN),
            ])
            .with_summary("loaded \u{2028} context".into())
            .with_token_estimate(45);
            let expected = encode(&bundle, "workflow context fixture").unwrap();
            let ptr = bundle.chunks[0].content.as_ptr();
            let reply = encode_context_bundle(bundle, "workflow context fixture").unwrap();
            assert_eq!(
                serde_json::to_vec(&reply).unwrap(),
                serde_json::to_vec(&expected).unwrap()
            );
            if bytes >= 8_192 {
                assert_eq!(
                    reply["chunks"][0]["content"].as_str().unwrap().as_ptr(),
                    ptr
                );
            } else if bytes != 0 {
                assert_ne!(
                    reply["chunks"][0]["content"].as_str().unwrap().as_ptr(),
                    ptr
                );
            }
        }
    }

    #[test]
    fn workflow_context_moves_several_medium_chunks_in_order() {
        let bundle = ContextBundle::new(vec![
            ContextChunk::new("first", "b".repeat(4_096)),
            ContextChunk::new("second", "a".repeat(4_096)),
        ]);
        let pointers = bundle
            .chunks
            .iter()
            .map(|part| part.content.as_ptr())
            .collect::<Vec<_>>();
        let reply = encode_context_bundle(bundle, "workflow context fixture").unwrap();
        for (row, ptr) in reply["chunks"].as_array().unwrap().iter().zip(pointers) {
            assert_eq!(row["content"].as_str().unwrap().as_ptr(), ptr);
        }
    }

    #[cfg(unix)]
    #[test]
    fn chunk_relay_keeps_path_serialization_errors() {
        use std::os::unix::ffi::OsStringExt;
        let invalid = std::ffi::OsString::from_vec(vec![0xff]);
        let chunks = vec![
            ContextChunk::new("valid", "valid"),
            ContextChunk::new("bad path", "body").with_path(invalid.into()),
        ];
        let expected = encode(&chunks, "context fixture").unwrap_err();
        let observed = encode_context_chunks(chunks, "context fixture").unwrap_err();
        assert_eq!(format!("{expected:?}"), format!("{observed:?}"));

        let bundle = ContextBundle::new(vec![
            ContextChunk::new("valid", "a".repeat(8_192)),
            ContextChunk::new("bad path", "body")
                .with_path(std::ffi::OsString::from_vec(vec![0xff]).into()),
        ]);
        let expected = encode(&bundle, "workflow context fixture").unwrap_err();
        let observed = encode_context_bundle(bundle, "workflow context fixture").unwrap_err();
        assert_eq!(format!("{expected:?}"), format!("{observed:?}"));
    }
}

// Both worker methods read the immutable skill inventory from this generation.
#[derive(serde::Serialize)]
struct BorrowedProviderRequest<'a> {
    input: ProcessContextProviderInput,
    attribution: ExecutionAttribution,
    skills: &'a crate::domain::SkillRuntimeSettings,
}

#[derive(serde::Serialize)]
struct BorrowedCatalogInput<'a> {
    cwd: &'a Path,
    skills: &'a crate::domain::SkillRuntimeSettings,
}

pub struct ProcessContextProvider {
    client: ProcessExportClient,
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
            client: ProcessExportClient::connect(
                "context_provider",
                PROCESS_CONTEXT_PROVIDER_CONTRACT_VERSION,
                config,
                workspace,
                DEFAULT_TIMEOUT_MS,
            )?,
        })
    }

    pub(crate) fn module_id(&self) -> &str {
        self.client.module_id()
    }

    async fn provide(
        &self,
        input: ProcessContextProviderInput,
        attribution: ExecutionAttribution,
        cancellation: &CancellationToken,
    ) -> Result<Vec<ContextChunk>> {
        let request = BorrowedProviderRequest {
            input,
            attribution,
            skills: &self.skills,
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
                &BorrowedCatalogInput {
                    cwd,
                    skills: &self.skills,
                },
            )
            .await?;
        if let Some(catalog) = &mut response.result {
            catalog.validate().map_err(anyhow::Error::msg)?;
            let disabled = &self.skills.disabled;
            let index = (disabled.len() > 8 && catalog.skills.len() > 8)
                .then(|| disabled.iter().map(String::as_str).collect::<HashSet<_>>());
            for skill in &mut catalog.skills {
                if skill.enabled {
                    skill.enabled = !index.as_ref().map_or_else(
                        || disabled.contains(&skill.id),
                        |ids| ids.contains(skill.id.as_str()),
                    );
                }
            }
        }
        Ok(response.result)
    }
}
