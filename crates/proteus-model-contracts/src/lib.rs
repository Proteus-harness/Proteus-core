//! Provider-neutral capability metadata. No execution authority or transport.

mod capabilities;
pub use capabilities::ModelCapabilities;

use serde::{Deserialize, Serialize};

/// Provider-neutral identity of a tool executed inside a model-provider
/// request rather than by the local tool runtime.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum HostedToolKind {
    WebSearch,
    FileSearch,
}

impl HostedToolKind {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::WebSearch => "web_search",
            Self::FileSearch => "file_search",
        }
    }
}
