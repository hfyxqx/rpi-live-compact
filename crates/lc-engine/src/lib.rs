//! Live Compact × Penro Loop engine — pure-logic port of
//! https://github.com/MerkyorLynn/pi-live-compact v0.3.3 (MIT; Penro portions
//! Apache-2.0 by Xiangjin Xie, arXiv:2612.27532).
//!
//! No host dependencies: everything operates on Pi-shaped `serde_json::Value`
//! messages (`{role, content, toolCallId?, toolName?, isError?, stopReason?, usage?}`)
//! and plain Rust types. The `rpi-live-compact` crate wires this to the rpi ABI.
//!
//! UTF-16 note: upstream JS strings are UTF-16 code units. All char-indexed
//! helpers (`safe_slice_start`, `safe_slice_end`, `estimate_tokens`, card
//! truncation) must count in UTF-16 code units, matching JS `String.length`
//! and `charCodeAt`, and keep surrogate pairs intact.

pub mod compaction;
pub mod controller;
pub mod directory;
pub mod estimators;
pub mod fold;
pub mod ids;
pub mod ingress;
pub mod plan;
pub mod policy;
pub mod presets;
pub mod rates;
pub mod recall;
pub mod route;
pub mod shadow;
pub mod structure;
pub mod targets;
pub mod telemetry;

pub use controller::PAUSED;

#[cfg(test)]
pub(crate) fn test_tempdir() -> tempfile::TempDir {
    let dir = tempfile::tempdir().expect("tempdir");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700))
            .expect("private tempdir permissions");
    }
    dir
}

/// A projected session item: `index` is its position in the projection,
/// `source_id` the originating session entry id (empty string when unknown).
#[derive(Debug, Clone)]
pub struct Item {
    pub index: usize,
    pub source_id: String,
    pub message: serde_json::Value,
}
