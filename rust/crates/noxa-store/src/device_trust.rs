//! Filters an account's active devices down to its valid DM approval chain
//! (port of `internal/store/device_trust.go`).

use std::collections::HashSet;

use noxa_devicetrust::chain;
use noxa_netproto::DmDevice;

use crate::devices::Device;

/// Returns the active devices of `principal` that clients accept for direct
/// messages: those chained to the first device through approvals by active
/// devices (`noxa_devicetrust::chain`). If the chain cannot be walked at all,
/// every active first or approved device is kept (matching Go's `DMTrusted`).
#[must_use]
pub fn dm_trusted(principal: &str, devices: &[Device]) -> Vec<Device> {
    let list: Vec<DmDevice> = devices
        .iter()
        .filter(|d| d.active())
        .map(|d| DmDevice {
            revoked_at: 0,
            device_id: d.device_id.clone(),
            kind: d.kind.clone(),
            ed25519_public: d.ed25519_public.clone(),
            x25519_public: d.x25519_public.clone(),
            first_device: d.first_device,
            approved_by: d.approved_by.clone(),
            approval_signature: d.approval_signature.clone(),
        })
        .collect();

    let chain_res = chain(principal, &list);
    let (trusted, chain_failed): (HashSet<String>, bool) = match chain_res {
        Ok(valid) => (valid.into_iter().map(|d| d.id).collect(), false),
        Err(_) => (HashSet::new(), true),
    };

    devices
        .iter()
        .filter(|d| {
            d.active()
                && (trusted.contains(&d.device_id)
                    || (chain_failed && (d.first_device || !d.approval_signature.is_empty())))
        })
        .cloned()
        .collect()
}
