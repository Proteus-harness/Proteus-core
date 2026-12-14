//! Session-owned values are routed only to the active model's advertised options.
use std::collections::BTreeMap;

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

use crate::{contracts::ModelSessionOption, domain::ModelRef};

const KEY: &str = "provider-options.json";
const MAX_BYTES: usize = 16 * 1024;

#[derive(Default, Serialize, Deserialize)]
struct Values(Vec<(ModelRef, BTreeMap<String, String>)>);

impl Values {
    fn set(&mut self, model: ModelRef, id: String, value: String) {
        if let Some((_, settings)) = self.0.iter_mut().find(|(owner, _)| owner == &model) {
            settings.insert(id, value);
        } else {
            self.0.push((model, BTreeMap::from([(id, value)])));
        }
    }
}

/// Resolve only the options this provider advertises for this model. An
/// empty schema has no session preference to read, even if storage is unavailable.
pub(crate) async fn effective(
    store: &super::SessionStore,
    model: &ModelRef,
    schema: Vec<ModelSessionOption>,
) -> Result<Option<impl Iterator<Item = (ModelSessionOption, String)> + use<>>> {
    if schema.is_empty() {
        return Ok(None);
    }
    let (Values(values), _) = read_version(store).await?;
    let mut stored = values
        .into_iter()
        .find_map(|(owner, values)| (owner == *model).then_some(values))
        .unwrap_or_default();
    // Descriptors have unique option IDs. Keep their order for display.
    Ok(Some(schema.into_iter().map(move |option| {
        let value = stored
            .remove(&option.id)
            .filter(|value| option.allows(value))
            .unwrap_or_else(|| option.default.clone());
        (option, value)
    })))
}

async fn read_version(store: &super::SessionStore) -> Result<(Values, Option<String>)> {
    let Some(document) = store.read_metadata_document(KEY).await? else {
        return Ok((Values::default(), None));
    };
    anyhow::ensure!(
        crate::json_size::encoded_len(&document.value, MAX_BYTES).is_some(),
        "model session options exceed their size limit"
    );
    Ok((serde_json::from_value(document.value)?, Some(document.etag)))
}

pub(crate) async fn set(
    store: &super::SessionStore,
    model: ModelRef,
    id: String,
    value: String,
) -> Result<()> {
    let (mut stored, etag) = read_version(store).await?;
    stored.set(model, id, value);
    anyhow::ensure!(
        crate::json_size::encoded_len(&stored, MAX_BYTES).is_some(),
        "model session options exceed their size limit"
    );
    store
        .compare_exchange_metadata(KEY.into(), etag, Some(serde_json::to_value(stored)?))
        .await?
        .context("model session option write did not return a document")?;
    Ok(())
}
