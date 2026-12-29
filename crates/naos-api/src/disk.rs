//! How a disk is served: the two choices a definition makes about it.

use serde::{Deserialize, Serialize};

/// How a disk serves its requests.
///
/// A definition file spells these as the flag does: `uring` and `sync`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(any(test, feature = "clap"), derive(clap::ValueEnum))]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(rename_all = "lowercase")]
pub enum EngineKind {
    /// Through `io_uring`, without waiting for each request.
    #[default]
    Uring,
    /// One request at a time, each one waited for.
    Sync,
}

/// Whether the host keeps its own copy of the image's data in memory.
///
/// A definition file spells these as the flag does: `buffered` and `direct`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(any(test, feature = "clap"), derive(clap::ValueEnum))]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(rename_all = "lowercase")]
pub enum CacheMode {
    /// It does: reads and writes go through the host's page cache.
    #[default]
    Buffered,
    /// It does not: they go straight to the storage (`O_DIRECT`).
    Direct,
}
