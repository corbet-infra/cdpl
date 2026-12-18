//! What a target says must be true of the machine once its activation is over.
//!
//! The contract rides in the target's own shipped receiver config (`receive::shipped_config_path`)
//! next to `healthGate`, so it is generated from the same declarations that built the closure
//! and is judged by the generation that is being judged, never by the one that happened to start
//! the process. This file holds its shape; `receive.rs` reads it and records the parts a resume
//! needs in the transition journal.

use serde::Deserialize;

/// The facts a target declares about its own activation. Absent from a closure's config means
/// the closure declares no contract and only its `healthGate` commands judge it, as before.
///
/// Unknown fields are tolerated for the reason `ReceiverConfig` tolerates them: the file may be
/// rendered by a module newer than this binary, and ignoring one field loses one check, while
/// refusing the file loses the machine's path to its repair.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Contract {
    /// Mount points that must be mounted once the activation is over.
    #[serde(default)]
    pub mounts: Vec<String>,
    /// Services that may be stopped on the way and must be running again at the end.
    #[serde(default)]
    pub must_return: Vec<String>,
}
