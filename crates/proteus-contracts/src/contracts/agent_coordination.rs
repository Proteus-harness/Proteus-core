//! Delegated scheduling choice for a batch already eligible under Core policy.

use serde::{Deserialize, Serialize};

pub const SLOT: &str = "agent_coordination";
pub const CONTRACT_VERSION: &str = "v1";
pub const SCHEDULE_TASKS_METHOD: &str = "schedule_tasks";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "u16", into = "u16")]
pub struct EligibleTaskCount(u16);

impl TryFrom<u16> for EligibleTaskCount {
    type Error = &'static str;

    fn try_from(count: u16) -> Result<Self, Self::Error> {
        if (2..=64).contains(&count) {
            Ok(Self(count))
        } else {
            Err("an eligible task batch must contain 2–64 calls")
        }
    }
}

impl From<EligibleTaskCount> for u16 {
    fn from(count: EligibleTaskCount) -> Self {
        count.0
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ScheduleTasks {
    pub count: EligibleTaskCount,
}

/// Returning Parallel means keeping the eligibility already determined by Core.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TaskBatchSchedule {
    Serial,
    Parallel,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn coordination_wire_only_accepts_bounded_counts_and_two_choices() {
        for json in [
            r#"{"count":0}"#,
            r#"{"count":1}"#,
            r#"{"count":65}"#,
            r#"{"count":2,"prompt":"refuse"}"#,
            r#"{"count":2.0}"#,
        ] {
            assert!(
                serde_json::from_str::<ScheduleTasks>(json).is_err(),
                "{json}"
            );
        }
        let request: ScheduleTasks = serde_json::from_str(r#"{"count":64}"#).unwrap();
        assert_eq!(u16::from(request.count), 64);
        assert_eq!(
            serde_json::from_str::<TaskBatchSchedule>(r#""parallel""#).unwrap(),
            TaskBatchSchedule::Parallel
        );
        assert!(serde_json::from_str::<TaskBatchSchedule>(r#"{"parallel":true}"#).is_err());
    }
}
