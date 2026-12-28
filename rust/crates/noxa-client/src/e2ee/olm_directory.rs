//! Olm directory verification boundary (port of `client/olm_directory.go`).
//!
//! Re-exports the canonical verification primitives shared with `ratchet::wire`
//! so every E2EE and Double Ratchet consumer enforces the exact same root-pin
//! and signed-evidence checks.

pub use crate::ratchet::wire::{
    OlmEvidenceError, OlmTrustExpectation, verify_olm_bundle_evidence, verify_olm_claim,
    verify_reserved_claim,
};
