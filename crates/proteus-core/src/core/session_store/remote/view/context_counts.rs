//! Process-local display statistics for an already verified append.
use std::sync::Mutex;

use super::super::super::context_summary::ContextHistoryCounts;
use super::RemoteCacheSource;
use crate::model_standard::CanonicalMessage;

const MIN_HISTORY_ROWS: usize = 1_024;

#[derive(Default)]
pub(in crate::core::session_store::remote) struct ContextCountMemo(
    Mutex<Option<Box<PublishedCounts>>>,
);

struct PublishedCounts {
    source: RemoteCacheSource,
    prefix: String,
    counts: ContextHistoryCounts,
}

impl ContextCountMemo {
    fn matching_prefix(
        &self,
        source: &RemoteCacheSource,
        prefix: &str,
        prefix_rows: usize,
    ) -> Option<ContextHistoryCounts> {
        if prefix_rows < MIN_HISTORY_ROWS {
            return None;
        }
        let saved = self.0.lock().expect("context count memo");
        let saved = saved.as_deref()?;
        (saved.source == *source && saved.prefix == prefix && saved.counts.len() == prefix_rows)
            .then(|| saved.counts.clone())
    }

    /// The caller already compared every row in the prefix with its validated
    /// manifest. No cached summary supplies evidence for that comparison.
    pub(super) fn after_verified_prefix(
        &self,
        source: &RemoteCacheSource,
        prefix: &str,
        prefix_rows: usize,
        history: &[CanonicalMessage],
    ) -> ContextHistoryCounts {
        let mut counts = if prefix_rows <= history.len() {
            self.matching_prefix(source, prefix, prefix_rows)
                .unwrap_or_default()
        } else {
            ContextHistoryCounts::default()
        };
        // Do not hold the memo lock during the potentially large cold pass.
        counts.extend(&history[counts.len()..]);
        counts
    }

    /// Seed only from exact counts computed here, and only after HEAD accepts
    /// the new display. A restart or eviction can miss without changing output.
    pub(super) fn remember_published(
        &self,
        source: &RemoteCacheSource,
        prefix: Option<String>,
        counts: ContextHistoryCounts,
    ) {
        let mut memo = self.0.lock().expect("context count memo");
        let Some(prefix) = prefix.filter(|_| counts.len() >= MIN_HISTORY_ROWS) else {
            *memo = None;
            return;
        };
        let saved = PublishedCounts {
            source: source.clone(),
            prefix,
            counts,
        };
        match memo.as_deref_mut() {
            Some(old) => *old = saved,
            None => *memo = Some(Box::new(saved)),
        }
    }
}

#[cfg(test)]
mod tests;
