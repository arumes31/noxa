//! What the operator can see of running voice and video
//! (`voice_diagnostics.go`, `video_diagnostics.go`,
//! `video_operator_diagnostics.go`, `stream_operator_route.go`,
//! `stream_operator_timing.go`).

use noxa_netproto::{
    VideoOperatorDiagnostics, VideoOperatorPublication, VideoOperatorViewer,
    VideoStreamDiagnostics, VideoStreamLayerDiagnostics, VoiceMediaPath, VoiceServerTrack,
};

use super::*;
use crate::diagnostics::{
    MAX_VIDEO_OPERATOR_PUBLICATIONS, MAX_VIDEO_OPERATOR_VIEWERS, MAX_VOICE_DIAGNOSTIC_TRACKS,
    StreamRouteDiagnostics, StreamRouteUnavailableError, evaluate_stream_route,
    voice_server_track_from_report,
};
use crate::rtp::{ReceptionReport, unix_milli};
use crate::upstream_timing_diagnostic::{
    StreamRouteRequest, StreamTimingDiagnostics, StreamTimingRequest, UPSTREAM_TIMING_DURATION,
    UPSTREAM_TIMING_RETENTION, UpstreamTimingSession,
};

/// Everything that must stay the same while a route or a capture is reported.
struct RouteScope {
    peer: Arc<PeerConnectionWrapper>,
    channel_id: i64,
    rid: String,
    ingress: Arc<VideoIngressDiagnostic>,
}

impl RouteScope {
    fn same(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.peer, &other.peer)
            && Arc::ptr_eq(&self.ingress, &other.ingress)
            && self.channel_id == other.channel_id
            && self.rid == other.rid
    }
}

/// The peer that carries a video of `publisher`
/// (`router_slots.go:publisherPeerLocked`).
fn publisher_peer_locked(
    st: &RouterState,
    publisher: &str,
    slot: &str,
) -> Option<Arc<PeerConnectionWrapper>> {
    let prefix = format!("{slot}{SLOT_SEP}");
    st.slot_claims
        .get(publisher)
        .and_then(|claims| {
            claims
                .iter()
                .filter(|(key, _)| key.starts_with(&prefix))
                .find_map(|(_, claim)| claim.native.clone())
        })
        .or_else(|| st.pub_peers.get(publisher).cloned())
}

/// The live layers of one video, sorted by layer name.
fn video_layers_locked(
    st: &RouterState,
    publisher: &str,
    slot: &str,
    now: Time,
) -> Vec<VideoStreamLayerDiagnostics> {
    let Some(sources) = st.video_sources.get(publisher).and_then(|m| m.get(slot)) else {
        return Vec::new();
    };
    let mut layers: Vec<_> = sources
        .iter()
        .filter_map(|(rid, &ssrc)| {
            let ingress = st.video_ingress.get(&VideoIngressKey {
                publisher: publisher.to_owned(),
                slot: slot.to_owned(),
                rid: rid.clone(),
            })?;
            (ingress.ssrc() == ssrc).then(|| ingress.layer_snapshot(rid, now))
        })
        .collect();
    layers.sort_by(|a, b| a.rid.cmp(&b.rid));
    layers
}

impl Router {
    /// Keeps the latest report of `subscriber` about each voice it hears
    /// (`voice_diagnostics.go:recordAudioReceiverReports`).
    pub(super) fn record_audio_reports(&self, subscriber: &str, reports: &[ReceptionReport]) {
        let now = now_time();
        let st = self.state.read().unwrap_or_else(|e| e.into_inner());
        let Some(by_publisher) = st.pub_tracks.get(subscriber) else {
            return;
        };
        for output in by_publisher.values().flat_map(|t| t.audio.values()) {
            let ssrc = output.track.ssrc();
            if let Some(report) = reports.iter().find(|r| r.ssrc == ssrc) {
                *output
                    .receiver_report
                    .lock()
                    .unwrap_or_else(|e| e.into_inner()) = Some((report.clone(), now));
            }
        }
    }

    /// What `client_id` reports about the voices it hears
    /// (`voice_diagnostics.go:voiceReceiverReports`).
    pub fn voice_receiver_reports(&self, client_id: &str) -> Vec<VoiceServerTrack> {
        let now = now_time();
        let st = self.state.read().unwrap_or_else(|e| e.into_inner());
        let mut out = Vec::new();
        for (publisher, tracks) in st.pub_tracks.get(client_id).into_iter().flatten() {
            for (slot, output) in &tracks.audio {
                let report = output
                    .receiver_report
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                if let Some((report, at)) = report.as_ref() {
                    out.push(voice_server_track_from_report(
                        publisher, slot, report, *at, now,
                    ));
                }
            }
        }
        out.sort_by_key(|t| t.ssrc);
        out.truncate(MAX_VOICE_DIAGNOSTIC_TRACKS);
        out
    }

    /// The voices sent to `client_id` and how they arrive at the server
    /// (`voice_diagnostics.go:voiceMediaPaths`).
    pub fn voice_media_paths(&self, client_id: &str) -> Vec<VoiceMediaPath> {
        let now = now_time();
        let st = self.state.read().unwrap_or_else(|e| e.into_inner());
        let mut out = Vec::new();
        for (publisher, tracks) in st.pub_tracks.get(client_id).into_iter().flatten() {
            for (slot, output) in &tracks.audio {
                if let Some(ingress) = st.audio_ingress.get(&(publisher.clone(), slot.clone())) {
                    out.push(VoiceMediaPath {
                        publisher_id: publisher.clone(),
                        slot: slot.clone(),
                        output_ssrc: output.track.ssrc(),
                        ingress: ingress.snapshot(now),
                    });
                }
            }
        }
        out.sort_by_key(|p| p.output_ssrc);
        out.truncate(MAX_VOICE_DIAGNOSTIC_TRACKS);
        out
    }

    /// One video as a member of its channel may see it
    /// (`video_diagnostics.go:Router.StreamDiagnostics`).
    pub fn stream_diagnostics(
        &self,
        subscriber: &str,
        publisher: &str,
        slot: &str,
        generation: u64,
        session: u64,
    ) -> Result<VideoStreamDiagnostics, VideoWatchError> {
        const STALE: VideoWatchError = VideoWatchError::WatchStaleOrUnavailable;
        if (slot != SLOT_CAM && slot != SLOT_SCREEN) || generation == 0 || session == 0 {
            return Err(STALE);
        }
        let now = now_time();
        let st = self.state.read().unwrap_or_else(|e| e.into_inner());
        let channel = st.client_chan.get(subscriber).copied().unwrap_or(0);
        if channel <= 0
            || st.client_chan.get(publisher) != Some(&channel)
            || !self.publisher_allowed_locked(&st, subscriber, publisher)
        {
            return Err(STALE);
        }
        let wm = self.watch_mgr.read().unwrap_or_else(|e| e.into_inner());
        if wm.current_session(subscriber) != session
            || wm.current_publication(publisher, slot) != generation
        {
            return Err(STALE);
        }
        let watch = wm.current_watch(subscriber, publisher, slot);
        let forwarding = watch.filter(|w| w.active).and_then(|w| {
            let egress = video_egress_locked(&st, subscriber, publisher, slot)?;
            Some(egress.forward_snapshot(generation, w.epoch, now)?.0)
        });
        Ok(VideoStreamDiagnostics {
            publisher_id: publisher.to_owned(),
            slot: slot.to_owned(),
            generation,
            session,
            sampled_at: unix_milli(now),
            sender_report: None,
            layers: video_layers_locked(&st, publisher, slot, now),
            forwarding,
        })
    }

    /// Every running video with its viewers
    /// (`video_operator_diagnostics.go:Router.VideoOperatorDiagnostics`).
    pub fn video_operator_diagnostics(&self) -> VideoOperatorDiagnostics {
        let now = now_time();
        let st = self.state.read().unwrap_or_else(|e| e.into_inner());
        let wm = self.watch_mgr.read().unwrap_or_else(|e| e.into_inner());
        let mut running: Vec<(&str, &str, u64, i64)> = wm
            .current_publications()
            .filter_map(|(publisher, slot, generation)| {
                let channel = st.client_chan.get(publisher).copied().unwrap_or(0);
                (channel > 0).then_some((publisher, slot, generation, channel))
            })
            .collect();
        running.sort_unstable();
        let truncated = running.len() > MAX_VIDEO_OPERATOR_PUBLICATIONS;
        running.truncate(MAX_VIDEO_OPERATOR_PUBLICATIONS);

        let publications = running
            .into_iter()
            .map(|(publisher, slot, generation, channel_id)| {
                let mut members: Vec<&String> = st
                    .members
                    .get(&channel_id)
                    .into_iter()
                    .flatten()
                    .filter(|id| {
                        *id != publisher && self.publisher_allowed_locked(&st, id, publisher)
                    })
                    .collect();
                members.sort_unstable();
                let viewers_truncated = members.len() > MAX_VIDEO_OPERATOR_VIEWERS;
                members.truncate(MAX_VIDEO_OPERATOR_VIEWERS);
                VideoOperatorPublication {
                    upstream_feedback: publisher_peer_locked(&st, publisher, slot)
                        .map(|peer| peer.inner.upstream.snapshot(now)),
                    publisher_id: publisher.to_owned(),
                    slot: slot.to_owned(),
                    generation,
                    channel_id,
                    layers: video_layers_locked(&st, publisher, slot, now),
                    viewers: members
                        .into_iter()
                        .map(|id| operator_viewer_locked(&st, &wm, id, publisher, slot, now))
                        .collect(),
                    viewers_truncated,
                    ..Default::default()
                }
            })
            .collect();
        VideoOperatorDiagnostics {
            sampled_at: unix_milli(now),
            publications,
            truncated,
        }
    }

    fn route_scope(
        &self,
        request: &StreamRouteRequest,
    ) -> Result<RouteScope, StreamRouteUnavailableError> {
        let st = self.state.read().unwrap_or_else(|e| e.into_inner());
        let wm = self.watch_mgr.read().unwrap_or_else(|e| e.into_inner());
        let (publisher, slot) = (request.publisher_id.as_str(), request.slot.as_str());
        let channel_id = st.client_chan.get(publisher).copied().unwrap_or(0);
        if channel_id <= 0
            || request.generation == 0
            || wm.current_publication(publisher, slot) != request.generation
        {
            return Err(StreamRouteUnavailableError);
        }
        let mut layers = st
            .video_sources
            .get(publisher)
            .and_then(|m| m.get(slot))
            .into_iter()
            .flatten()
            .filter(|(_, ssrc)| **ssrc == request.ssrc)
            .filter_map(|(rid, _)| {
                let ingress = st.video_ingress.get(&VideoIngressKey {
                    publisher: publisher.to_owned(),
                    slot: slot.to_owned(),
                    rid: rid.clone(),
                })?;
                (ingress.ssrc() == request.ssrc).then(|| (rid.clone(), Arc::clone(ingress)))
            });
        let (Some((rid, ingress)), None) = (layers.next(), layers.next()) else {
            return Err(StreamRouteUnavailableError);
        };
        Ok(RouteScope {
            peer: publisher_peer_locked(&st, publisher, slot).ok_or(StreamRouteUnavailableError)?,
            channel_id,
            rid,
            ingress,
        })
    }

    /// The network path of one video (`stream_operator_route.go:streamRoute`).
    pub fn stream_route(
        &self,
        request: &StreamRouteRequest,
    ) -> Result<StreamRouteDiagnostics, StreamRouteUnavailableError> {
        self.scoped_route(request).map(|(route, _)| route)
    }

    fn scoped_route(
        &self,
        request: &StreamRouteRequest,
    ) -> Result<(StreamRouteDiagnostics, RouteScope), StreamRouteUnavailableError> {
        let scope = self.route_scope(request)?;
        // The peer is asked outside the locks of the router.
        let route = evaluate_stream_route(
            request,
            scope.channel_id,
            &scope.rid,
            unix_milli(scope.ingress.started()),
            now_time(),
            || scope.peer.selected_route(),
        )?;
        if !self.route_scope(request)?.same(&scope) {
            return Err(StreamRouteUnavailableError);
        }
        Ok((route, scope))
    }

    /// Arms, reads or stops the one timing capture of this server
    /// (`stream_operator_timing.go:streamTiming`).
    pub fn stream_timing(
        self: &Arc<Self>,
        request: &StreamTimingRequest,
        action: &str,
    ) -> Result<StreamTimingDiagnostics, StreamRouteUnavailableError> {
        let mut armed = None;
        let result = self.timing.handle_action(
            request.clone(),
            action,
            now_time(),
            |route| {
                let (found, scope) = self.scoped_route(route)?;
                armed = Some(scope);
                Ok(found)
            },
            |session| self.guard_capture(session, request),
        )?;
        if action != "arm" {
            return Ok(result);
        }
        let (Some(scope), Some(session)) = (armed, self.timing.current()) else {
            return Err(StreamRouteUnavailableError);
        };
        if !scope.peer.inner.upstream.attach(&session) {
            self.timing.expire_and_clear(&session);
            return Err(StreamRouteUnavailableError);
        }
        scope.ingress.set_read_timing(Some(&session));
        self.watch_capture(session, scope);
        Ok(result)
    }

    /// Stops the capture when its stream is no longer the one it was armed for.
    fn guard_capture(
        self: &Arc<Self>,
        session: UpstreamTimingSession,
        request: &StreamTimingRequest,
    ) -> Result<UpstreamTimingSession, StreamRouteUnavailableError> {
        let expected = self.route_scope(&request.route)?;
        if unix_milli(expected.ingress.started()) != request.ingress_started_at {
            return Err(StreamRouteUnavailableError);
        }
        let router = Arc::downgrade(self);
        let route = request.route.clone();
        Ok(session.with_guard(move || {
            let same = router
                .upgrade()
                .and_then(|r| r.route_scope(&route).ok())
                .is_some_and(|now| now.same(&expected));
            (same, true)
        }))
    }

    /// Ends the capture after a minute and forgets it five minutes later.
    fn watch_capture(self: &Arc<Self>, session: Arc<UpstreamTimingSession>, scope: RouteScope) {
        let router = Arc::downgrade(self);
        thread::spawn(move || {
            let ends = Instant::now() + Duration::from_nanos(UPSTREAM_TIMING_DURATION as u64);
            while !session.is_stopped() {
                if Instant::now() >= ends {
                    session.stop("complete", now_time());
                } else if session.scope_ok(now_time()) {
                    thread::sleep(Duration::from_millis(500));
                }
            }
            scope.peer.inner.upstream.detach(&session);
            scope.ingress.set_read_timing(None);
            drop(scope);
            let forget = ends + Duration::from_nanos(UPSTREAM_TIMING_RETENTION as u64);
            thread::sleep(forget.saturating_duration_since(Instant::now()));
            if let Some(router) = router.upgrade() {
                router.timing.expire_and_clear(&session);
            }
        });
    }
}

fn video_egress_locked<'a>(
    st: &'a RouterState,
    subscriber: &str,
    publisher: &str,
    slot: &str,
) -> Option<&'a Arc<MediaEgressStream>> {
    let tracks = st.pub_tracks.get(subscriber)?.get(publisher)?;
    tracks.video.get(slot)?.egress.as_ref()
}

/// (`video_operator_diagnostics.go:videoOperatorViewerLocked`)
fn operator_viewer_locked(
    st: &RouterState,
    wm: &VideoWatchManager,
    client_id: &str,
    publisher: &str,
    slot: &str,
    now: Time,
) -> VideoOperatorViewer {
    let mut viewer = VideoOperatorViewer {
        client_id: client_id.to_owned(),
        session: wm.current_session(client_id),
        connection_state: st.pub_peers.get(client_id).map_or_else(
            || "missing".to_owned(),
            |peer| format!("{:?}", peer.connection_state()).to_ascii_lowercase(),
        ),
        ..Default::default()
    };
    let generation = wm.current_publication(publisher, slot);
    if let Some(watch) = wm.current_watch(client_id, publisher, slot) {
        viewer.watch_revision = watch.revision;
        viewer.watch_epoch = watch.epoch;
        viewer.watching = watch.active;
    }
    let Some(output) = st
        .pub_tracks
        .get(client_id)
        .and_then(|m| m.get(publisher))
        .and_then(|t| t.video.get(slot))
    else {
        return viewer;
    };
    viewer.output_exists = true;
    let Some(egress) = output.egress.as_ref() else {
        return viewer;
    };
    viewer.output_active = egress.active();
    viewer.output_ssrc = egress.output_ssrc();
    viewer.pacer = output
        .pacer
        .as_ref()
        .map(|p| p.diagnostic_snapshot(now).into());
    if viewer.watching
        && let Some((forwarding, repairs)) =
            egress.forward_snapshot(generation, viewer.watch_epoch, now)
    {
        viewer.forwarding = Some(forwarding);
        viewer.rtx_repairs = Some(repairs);
    }
    viewer
}
