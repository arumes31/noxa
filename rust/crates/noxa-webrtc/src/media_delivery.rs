//! Media delivery routing metadata, commit/guard hooks, and track writer
//! traits (`media_delivery.go`, `router.go:TrackWriter`).

use std::error::Error;
use std::sync::Arc;

use crate::rtp::RtpPacket;

pub use crate::media_egress::MediaDelivery;

/// Boxed thread-safe error returned by [`TrackWriter`] / [`ScopedTrackWriter`]
/// and [`MediaCommit`] / [`MediaGuard`].
pub type MediaWriteError = Box<dyn Error + Send + Sync>;

/// Rechecks the original delivery policy at the final write (`media_delivery.go:MediaCommit`).
///
/// Buffered consumers must invoke it after dequeueing, never retain its write
/// callback, and bound the time spent in that callback.
pub type MediaCommit = Arc<
    dyn Fn(&mut dyn FnMut() -> Result<(), MediaWriteError>) -> Result<(), MediaWriteError>
        + Send
        + Sync,
>;

/// Synchronously authorizes and executes `write` under the same policy
/// revision (`media_delivery.go:MediaGuard`).
pub type MediaGuard = Arc<
    dyn Fn(
            &MediaDelivery,
            &mut dyn FnMut() -> Result<(), MediaWriteError>,
        ) -> Result<(), MediaWriteError>
        + Send
        + Sync,
>;

/// Outbound RTP packet sink matching Go's `webrtc.TrackWriter`.
///
/// Implementations must not retain references to `pkt` beyond the call.
pub trait TrackWriter: Send + Sync {
    fn write_rtp(&self, pkt: &RtpPacket) -> Result<(), MediaWriteError>;

    /// A writer that needs the source of each packet returns itself here; the
    /// router then calls [`ScopedTrackWriter::write_media`] instead.
    fn as_scoped(self: Arc<Self>) -> Option<Arc<dyn ScopedTrackWriter>> {
        None
    }
}

/// Asynchronous scoped tap writer preserving source identity and rechecking
/// policy via [`MediaCommit`] (`media_delivery.go:ScopedTrackWriter`).
pub trait ScopedTrackWriter: TrackWriter {
    fn write_media(
        &self,
        pkt: &RtpPacket,
        delivery: MediaDelivery,
        commit: MediaCommit,
    ) -> Result<(), MediaWriteError>;
}

/// Builds a [`MediaCommit`] that runs an optional [`MediaGuard`] around a
/// scope-gated commit closure (`media_delivery.go:mediaCommit`).
pub fn build_media_commit<S>(
    delivery: MediaDelivery,
    guard: Option<MediaGuard>,
    scope_gate: S,
) -> MediaCommit
where
    S: Fn(
            &MediaDelivery,
            &mut dyn FnMut() -> Result<(), MediaWriteError>,
        ) -> Result<(), MediaWriteError>
        + Send
        + Sync
        + 'static,
{
    Arc::new(move |write| {
        let mut run_scope = || scope_gate(&delivery, write);
        if let Some(ref g) = guard {
            g(&delivery, &mut run_scope)
        } else {
            run_scope()
        }
    })
}

/// Convenience [`MediaCommit`] that always permits `write` unconditionally.
pub fn allow_media_commit() -> MediaCommit {
    Arc::new(|write| write())
}
