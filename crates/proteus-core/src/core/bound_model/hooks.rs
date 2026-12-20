use super::BoundModel;
use crate::contracts::HookEventKind;
use crate::core::{model_call_scope::current_model_call_origin, model_service::shape_request};
use crate::model_standard::{CanonicalModelRequest, ModelOperation};
use anyhow::Result;

impl BoundModel {
    pub(super) async fn apply_before_model(
        &self,
        request: CanonicalModelRequest,
    ) -> Result<CanonicalModelRequest> {
        let has_refs = |req: &CanonicalModelRequest| {
            req.messages.iter().any(|row| {
                row.metadata
                    .get(crate::contracts::HISTORY_REF_KEY)
                    .is_some()
            })
        };
        anyhow::ensure!(
            !has_refs(&request)
                || (current_model_call_origin() == crate::contracts::ModelCallOrigin::Direct
                    && request.operation == ModelOperation::Complete),
            "history reference outside direct sampling"
        );
        if let Some(tools) = &self.tool_authority {
            tools
                .validate_model_tools(&request.tools, &self.hook_cwd)
                .await?;
        }
        let mut request = shape_request(self.adapter.as_ref(), request)?;
        self.binding.bind_request(&mut request)?;
        // Native compaction needs the same configured instruction transforms as
        // a direct request. Ordinary auxiliary generations still bypass hooks,
        // so model calls made by BeforeModel hooks do not recursively re-enter.
        if current_model_call_origin() == crate::contracts::ModelCallOrigin::Auxiliary
            && request.operation != ModelOperation::Compact
        {
            return Ok(request);
        }
        let conversation = if self.hooks.needs_conversation(HookEventKind::BeforeModel) {
            match &self.binding.conversation {
                Some(reader) => Some(reader.read().await?),
                None => None,
            }
        } else {
            None
        };
        let event = self
            .hooks
            .apply(crate::contracts::HookInput {
                event: crate::contracts::HookEvent::BeforeModel {
                    origin: current_model_call_origin(),
                    request,
                },
                attribution: self.binding.attribution(),
                cwd: self.hook_cwd.clone(),
                conversation,
            })
            .await?;
        let crate::contracts::HookEvent::BeforeModel {
            request: transformed,
            ..
        } = event
        else {
            anyhow::bail!("hook changed model event kind");
        };
        anyhow::ensure!(
            !has_refs(&transformed),
            "unresolved history reference in provider request"
        );
        let mut request = shape_request(self.adapter.as_ref(), transformed)?;
        self.binding.bind_request(&mut request)?;
        if let Some(tools) = &self.tool_authority {
            tools
                .validate_model_tools(&request.tools, &self.hook_cwd)
                .await?;
        }
        Ok(request)
    }
}
