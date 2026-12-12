//! One-way observations published by the owner of a typed domain fact.

use serde::{Deserialize, Serialize};

pub const DOMAIN_OBSERVER_SLOT: &str = "domain_observer";
pub const DOMAIN_OBSERVER_CONTRACT_VERSION: &str = "v1";
pub const DOMAIN_OBSERVER_METHOD: &str = "observe";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ObservationPoint {
    pub owner: String,
    pub name: String,
    pub version: u16,
}

/// Associates a payload type with the exact point declared by its domain.
pub trait ObservationPayload: Serialize {
    const OWNER: &'static str;
    const NAME: &'static str;
    const VERSION: u16;

    fn point() -> ObservationPoint {
        ObservationPoint {
            owner: Self::OWNER.into(),
            name: Self::NAME.into(),
            version: Self::VERSION,
        }
    }
}

/// A trusted declaration is tied to the Rust payload, not just its wire name.
/// It cannot be supplied by a profile or a process manifest.
#[derive(Debug, Clone)]
pub struct ObservationDeclaration {
    point: ObservationPoint,
    payload: std::any::TypeId,
}

impl ObservationDeclaration {
    pub fn of<P: ObservationPayload + 'static>() -> Self {
        Self {
            point: P::point(),
            payload: std::any::TypeId::of::<P>(),
        }
    }

    pub fn point(&self) -> &ObservationPoint {
        &self.point
    }

    pub fn accepts<P: ObservationPayload + 'static>(&self) -> bool {
        self.payload == std::any::TypeId::of::<P>()
    }
}

impl ObservationPoint {
    pub fn selection_key(&self) -> String {
        format!("{}/{}/v{}", self.owner, self.name, self.version)
    }
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DomainObservation<P> {
    pub point: ObservationPoint,
    pub payload: P,
}

/// Observers can acknowledge delivery. Any other fields or reply shapes fail.
#[derive(Debug, Serialize)]
pub struct DomainObservationAck {}

impl<'de> Deserialize<'de> for DomainObservationAck {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let map =
            std::collections::BTreeMap::<String, serde::de::IgnoredAny>::deserialize(deserializer)?;
        if !map.is_empty() {
            return Err(serde::de::Error::custom(
                "observer acknowledgement must be an empty object",
            ));
        }
        Ok(Self {})
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn acknowledgement_is_only_an_empty_object() {
        assert!(serde_json::from_str::<DomainObservationAck>("{}").is_ok());
        for reply in ["[]", "null", "true", r#"{"result":null}"#] {
            assert!(
                serde_json::from_str::<DomainObservationAck>(reply).is_err(),
                "{reply}"
            );
        }
    }
}
