//! Helpers for process-peer terminal results.

use crate::{
    contracts::AgentLifecycleStatus,
    domain::{Event, ThreadId},
};

pub(super) fn finished_event(
    role: String,
    status: AgentLifecycleStatus,
    iterations: u32,
    child_thread_id: ThreadId,
) -> Event {
    Event::SubagentFinished {
        role,
        status: status_label(status),
        iterations,
        child_thread_id,
    }
}

fn status_label(status: AgentLifecycleStatus) -> String {
    match serde_json::to_value(status) {
        Ok(serde_json::Value::String(label)) => label,
        _ => format!("{status:?}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::agent_control::retain_summary;

    #[test]
    fn summary_truncation_respects_char_boundaries() {
        let truncated = retain_summary("й".repeat(4), 5);
        assert_eq!(truncated, "йй");
        assert!(truncated.len() <= 5);
        assert!(truncated.is_char_boundary(truncated.len()));
        assert_eq!(retain_summary("abc".to_owned(), 5), "abc");
    }

    #[test]
    fn summary_releases_the_original_capacity() {
        let text = "я".repeat(1 << 20);
        let summary = retain_summary(text, 8191);
        assert_eq!(summary, "я".repeat(4095));
        assert_eq!(summary.capacity(), summary.len());

        let mut already_short = String::with_capacity(1 << 20);
        already_short.push_str("short");
        let summary = retain_summary(already_short, 8192);
        assert_eq!(summary, "short");
        assert_eq!(summary.capacity(), summary.len());
    }

    #[test]
    fn status_label_is_snake_case() {
        assert_eq!(status_label(AgentLifecycleStatus::Completed), "completed");
        assert_eq!(status_label(AgentLifecycleStatus::TimedOut), "timed_out");
        assert_eq!(status_label(AgentLifecycleStatus::Cancelled), "cancelled");
    }
}
