//! Advisory provider-owned sizing for opaque input. It grants no capabilities.
use std::collections::{HashMap, HashSet};

use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::{CanonicalMessage, CanonicalPart, ContentPart};
use crate::domain::{ModelRef, PartId};

pub const INPUT_TOKEN_ESTIMATES_METADATA_KEY: &str = "model/input_token_estimates";
pub const CONTEXT_TOKEN_ESTIMATE_SOURCE_METADATA_KEY: &str = "context/token_estimate_source";

#[derive(Debug, Clone, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct ModelInputEstimateRequest {
    pub model: ModelRef,
    pub parts: Vec<CanonicalPart>,
}

// Both senders describe the same wire structure. P is CanonicalPart for an
// owned request and &CanonicalPart for a selection from borrowed history.
#[derive(Serialize)]
#[serde(rename = "ModelInputEstimateRequest")]
struct EstimateRequestWire<'a, P> {
    model: &'a ModelRef,
    parts: &'a [P],
}

impl Serialize for ModelInputEstimateRequest {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        EstimateRequestWire {
            model: &self.model,
            parts: &self.parts,
        }
        .serialize(serializer)
    }
}

impl ModelInputEstimateRequest {
    /// Validate a selection from borrowed history without cloning opaque data.
    /// Serialize the returned view before releasing the references. Only the
    /// identity check needs to live until the provider sends its response.
    pub fn validated_borrowed<'a>(
        model: &'a ModelRef,
        parts: &'a [&'a CanonicalPart],
    ) -> Result<(impl Serialize + 'a, ModelInputEstimateValidation), String> {
        let validation = ModelInputEstimateValidation::from_parts(parts.iter().copied())?;
        Ok((EstimateRequestWire { model, parts }, validation))
    }

    pub fn validate(&self) -> Result<(), String> {
        self.validation_context().map(drop)
    }

    /// Snapshot only opaque part identities before moving the request to a provider.
    pub fn validation_context(&self) -> Result<ModelInputEstimateValidation, String> {
        ModelInputEstimateValidation::from_parts(&self.parts)
    }
}

/// One validated request, one optional partial response. Never retains opaque payloads.
pub struct ModelInputEstimateValidation {
    ids: HashSet<PartId>,
}

impl ModelInputEstimateValidation {
    fn from_parts<'a>(parts: impl IntoIterator<Item = &'a CanonicalPart>) -> Result<Self, String> {
        let mut ids = HashSet::new();
        for part in parts {
            if !ids.insert(part.part_id) || !matches!(part.payload, ContentPart::Opaque { .. }) {
                return Err("input estimate requires unique canonical opaque parts".into());
            }
        }
        Ok(Self { ids })
    }

    pub fn validate_response(mut self, estimate: &ModelInputEstimate) -> Result<(), String> {
        for part in &estimate.parts {
            if !self.ids.remove(&part.part_id) {
                return Err("input estimate contains an unknown or duplicate part id".into());
            }
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(deny_unknown_fields)]
pub struct ModelInputEstimate {
    pub parts: Vec<ModelPartTokenEstimate>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct ModelPartTokenEstimate {
    pub part_id: PartId,
    pub tokens: u32,
}

impl ModelInputEstimate {
    pub fn validate(&self, request: &ModelInputEstimateRequest) -> Result<(), String> {
        request.validation_context()?.validate_response(self)
    }

    pub fn tokens_for(&self, part: &CanonicalPart) -> Option<u32> {
        if !matches!(part.payload, ContentPart::Opaque { .. }) {
            return None;
        }
        self.parts
            .iter()
            .find(|estimate| estimate.part_id == part.part_id)
            .map(|estimate| estimate.tokens)
    }

    /// Only matching opaque identities survive; a hint never changes material.
    pub fn retain_for(&mut self, messages: &[CanonicalMessage]) {
        let mut opaque_ids = messages
            .iter()
            .flat_map(|message| &message.parts)
            .filter(|part| matches!(part.payload, ContentPart::Opaque { .. }))
            .map(|part| part.part_id);
        match self.parts.as_slice() {
            [] => {}
            // A single checkpoint hint does not need an index of the history.
            [only] => {
                if !opaque_ids.any(|id| id == only.part_id) {
                    self.parts.clear();
                }
            }
            _ => {
                // For a small retained context, use its opaque IDs directly.
                // Otherwise switch after at most one entry per hint: never
                // materialize the full history when only a few hints exist.
                let limit = self.parts.len();
                let mut allowed = HashSet::new();
                let Some(next) = opaque_ids.find(|&id| {
                    if allowed.len() < limit {
                        allowed.insert(id);
                        false
                    } else {
                        !allowed.contains(&id)
                    }
                }) else {
                    self.parts.retain(|hint| allowed.contains(&hint.part_id));
                    return;
                };
                let mut requested = self
                    .parts
                    .iter()
                    .map(|hint| (hint.part_id, allowed.contains(&hint.part_id)))
                    .collect::<HashMap<_, _>>();
                drop(allowed);

                let mut pending = requested.values().filter(|&&found| !found).count();
                if pending == 0 {
                    return;
                }
                for id in std::iter::once(next).chain(opaque_ids) {
                    if let Some(found) = requested.get_mut(&id)
                        && !*found
                    {
                        *found = true;
                        pending -= 1;
                        if pending == 0 {
                            return;
                        }
                    }
                }
                self.parts.retain(|hint| requested[&hint.part_id]);
            }
        }
    }

    pub fn from_metadata(metadata: &Value) -> Option<Self> {
        let value = metadata.get(INPUT_TOKEN_ESTIMATES_METADATA_KEY)?;
        let estimate = Self::deserialize(value).ok()?;
        let mut seen = HashSet::new();
        estimate
            .parts
            .iter()
            .all(|part| seen.insert(part.part_id))
            .then_some(estimate)
    }

    /// Preserve unrelated metadata, including non-object user-owned values.
    pub fn write_metadata(&self, metadata: &mut Value) -> bool {
        let mut seen = HashSet::new();
        if !self.parts.iter().all(|part| seen.insert(part.part_id)) {
            return false;
        }
        if metadata.is_null() {
            *metadata = serde_json::json!({});
        }
        let Some(object) = metadata.as_object_mut() else {
            return false;
        };
        object.insert(
            INPUT_TOKEN_ESTIMATES_METADATA_KEY.into(),
            serde_json::to_value(self).expect("canonical input estimates"),
        );
        true
    }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ContextTokenEstimateSource {
    Estimated,
    Observed,
}

impl ContextTokenEstimateSource {
    pub fn from_metadata(metadata: &Value) -> Option<Self> {
        serde_json::from_value(
            metadata
                .get(CONTEXT_TOKEN_ESTIMATE_SOURCE_METADATA_KEY)?
                .clone(),
        )
        .ok()
    }

    pub fn write_metadata(self, metadata: &mut Value) -> bool {
        if metadata.is_null() {
            *metadata = serde_json::json!({});
        }
        let Some(object) = metadata.as_object_mut() else {
            return false;
        };
        object.insert(
            CONTEXT_TOKEN_ESTIMATE_SOURCE_METADATA_KEY.into(),
            serde_json::to_value(self).expect("canonical estimate source"),
        );
        true
    }
}

#[cfg(test)]
mod tests;
