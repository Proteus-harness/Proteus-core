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
    fn set(&mut self, model: ModelRef, id: String, value: String) -> bool {
        if let Some((_, settings)) = self.0.iter_mut().find(|(owner, _)| owner == &model) {
            if settings.get(&id) == Some(&value) {
                return false;
            }
            settings.insert(id, value);
        } else {
            self.0.push((model, BTreeMap::from([(id, value)])));
        }
        true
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
    // A retry can acknowledge the exact stored choice without a new CAS.
    // An absent explicit choice still needs a write, even for a default value.
    if !stored.set(model, id, value) {
        return Ok(());
    }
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        contracts::{
            SessionStorage, SessionStorageRequest as Request, SessionStorageResponse as Response,
        },
        core::{SessionStore, StorageService},
        domain::new_session_id,
    };
    use std::sync::{
        Arc,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    };

    struct ObserveOptionWrites {
        inner: StorageService,
        attempts: AtomicUsize,
        refuse: AtomicBool,
    }

    #[async_trait::async_trait]
    impl SessionStorage for ObserveOptionWrites {
        async fn execute(&self, request: Request) -> Result<Response> {
            if let Request::CompareExchangeMetadata { key, .. }
            | Request::CompareExchangeSessionMetadata { key, .. } = &request
                && key == KEY
            {
                self.attempts.fetch_add(1, Ordering::SeqCst);
                anyhow::ensure!(
                    !self.refuse.load(Ordering::SeqCst),
                    "test storage temporarily refuses option writes"
                );
            }
            self.inner.execute(request).await
        }

        fn execute_blocking(&self, request: Request) -> Result<Response> {
            self.inner.execute_blocking(request)
        }
    }

    #[tokio::test]
    async fn repeating_explicit_model_option_does_not_need_another_durable_write() {
        let workspace = tempfile::tempdir().unwrap();
        let root = tempfile::tempdir().unwrap();
        let storage = Arc::new(ObserveOptionWrites {
            inner: crate::test_support::storage(workspace.path()),
            attempts: AtomicUsize::new(0),
            refuse: AtomicBool::new(false),
        });
        let store = SessionStore::new(
            storage.clone(),
            root.path(),
            workspace.path(),
            new_session_id(),
        )
        .unwrap();
        let model = ModelRef::new("provider", "first");
        let other = ModelRef::new("provider", "second");
        let set_option =
            |model: ModelRef, value: &str| set(&store, model, "mode".into(), value.to_owned());
        // An explicit choice is still written the first time, even if it
        // currently equals the provider's default.
        set_option(model.clone(), "standard").await.unwrap();
        let first = store.read_metadata_document(KEY).await.unwrap().unwrap();
        assert_eq!(storage.attempts.load(Ordering::SeqCst), 1);

        storage.refuse.store(true, Ordering::SeqCst);
        let repeat = set_option(model.clone(), "standard").await;
        assert_eq!(
            (repeat.is_ok(), storage.attempts.load(Ordering::SeqCst)),
            (true, 1),
            "a repeated explicit value must not enter the durable writer"
        );
        let same = store.read_metadata_document(KEY).await.unwrap().unwrap();
        assert_eq!(same.etag, first.etag);
        assert_eq!(same.value, first.value);

        // A new value on this model must not pretend to succeed while writes
        // are unavailable. A same-named model option has independent ownership.
        assert!(set_option(model.clone(), "custom").await.is_err());
        assert_eq!(storage.attempts.load(Ordering::SeqCst), 2);
        let refused = store.read_metadata_document(KEY).await.unwrap().unwrap();
        assert_eq!(refused.etag, first.etag);
        assert_eq!(refused.value, first.value);
        storage.refuse.store(false, Ordering::SeqCst);
        set_option(other.clone(), "standard").await.unwrap();
        set_option(model.clone(), "custom").await.unwrap();
        assert_eq!(storage.attempts.load(Ordering::SeqCst), 4);
        let (Values(values), _) = read_version(&store).await.unwrap();
        assert_eq!(
            values,
            [
                (model, BTreeMap::from([("mode".into(), "custom".into())])),
                (other, BTreeMap::from([("mode".into(), "standard".into())])),
            ]
        );
    }
}
