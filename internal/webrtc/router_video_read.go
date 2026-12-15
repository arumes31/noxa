package webrtc

import (
	"strings"
	"time"

	"github.com/pion/rtp"
	"github.com/pion/webrtc/v4"
	"go.uber.org/zap"
)

// ---------------------------------------------------------------------------
// Video forwarding (SFU)
// ---------------------------------------------------------------------------

// addVideoOutput registers the video output track for clientID (recorder
// taps only; per-publisher video uses pubTracks).
func (r *Router) addVideoOutput(clientID string, w TrackWriter) {
	r.mu.Lock()
	defer r.mu.Unlock()
	r.videoOutputs[clientID] = w
}

// senderVideoTapID returns the tap clientID recording a given channel, or ""
// when none is registered. Callers must hold at least a read lock.
func (r *Router) senderVideoTapID(senderID string) string {
	channelID, ok := r.clientChan[senderID]
	if !ok {
		return ""
	}
	for tapID := range r.videoOutputs {
		if r.clientChan[tapID] == channelID {
			return tapID
		}
	}
	return ""
}

// A publisher's screen takes precedence on the recorder's single video
// output, matching the former camera-replacement behavior. Concurrent camera
// packets must never be interleaved with that publisher's screen stream.
func (r *Router) recordingVideoSlotLocked(publisherID string) string {
	for _, declared := range []map[string]string{r.trackSlots[publisherID], r.nativeSlots[publisherID]} {
		for _, slot := range declared {
			if slot == SlotScreen {
				return SlotScreen
			}
		}
	}
	return SlotCam
}

// videoAdmissionWait is how long a new video track retries a refused publish
// gate. It is longer than the longest bounded write a policy commit can wait
// behind (the server's 5 s control write ceiling), so contention alone cannot
// outlast it.
var videoAdmissionWait = 6 * time.Second

// ReadVideoLoop reads RTP packets from an incoming video track until the
// track ends or errors and forwards each packet on the given slot. Video from
// clients without publish permission is dropped; the gate is rechecked for
// every packet to enforce revocation on live tracks. The track's RID is registered
// under the slot so subscribers can select layers and PLIs can be routed back
// to this publisher.
func (r *Router) ReadVideoLoop(clientID, slot string, track VideoTrackReader) {
	r.readVideoLoop(clientID, slot, track, nil)
}

// readVideoLoop is ReadVideoLoop for a track of the browser peer (native nil)
// or of clientID's native media peer, which then receives its PLI/FIR.
func (r *Router) readVideoLoop(clientID, slot string, track VideoTrackReader, native *PeerConnectionWrapper) {
	r.mu.RLock()
	encrypted := r.mediaPolicy.E2EE
	r.mu.RUnlock()
	policy := r.videoPolicySnapshot()
	dimensions := vp8BoundsInspector{bounds: policy.bounds}
	encryptedDimensions := h264BoundsInspector{bounds: policy.bounds, encrypted: true}
	boundsRevision := policy.boundsRevision
	var currentCodec func() webrtc.RTPCodecParameters
	if codec, ok := track.(interface {
		Codec() webrtc.RTPCodecParameters
	}); ok {
		currentCodec = codec.Codec
	}
	if policy.bounds != (VideoBounds{}) && (currentCodec == nil || !strings.EqualFold(currentCodec().MimeType, webrtc.MimeTypeVP8) && (!encrypted || !strings.EqualFold(currentCodec().MimeType, webrtc.MimeTypeH264))) {
		return
	}
	// The gate never waits (it also runs per packet), so it reads a policy
	// commit in progress as "no". Ending the reader on that would leave a new
	// share black until re-shared: retry briefly before treating it as denied.
	allowed := r.allowVideo(clientID)
	for deadline := time.Now().Add(videoAdmissionWait); !allowed && time.Now().Before(deadline); allowed = r.allowVideo(clientID) {
		time.Sleep(25 * time.Millisecond)
	}
	if !allowed {
		r.logger.Info("router: video publish denied",
			zap.String("client_id", clientID),
		)
		return
	}

	rid := track.RID()
	ssrc := uint32(track.SSRC())
	// Simulcast layers are separate inbound tracks of the SAME slot, so the
	// RID is part of the claim key (70).
	claimKey := slot + slotSep + rid
	token, claimed := r.claimSlotFrom(clientID, claimKey, inboundTrackID(track), native)
	if !claimed {
		r.logger.Warn("router: dropping video track, slot layer already in use",
			zap.String("client_id", clientID),
			zap.String("slot", slot),
			zap.String("rid", rid),
		)
		return
	}
	defer r.releaseSlot(clientID, claimKey, token)

	r.mu.Lock()
	if r.slotClaims[clientID][claimKey].token != token {
		r.mu.Unlock()
		return
	}
	ownedSource := r.slotClaims[clientID][claimKey]
	// Encrypted frames retain their authenticated IV and membership-key epoch.
	// Replaying a whole GOP under new RTP headers cannot repair an existing
	// receiver's replay window, nor start a viewer with a newer key epoch.
	// Without a cache, joins and picture loss request a fresh source keyframe;
	// ordinary packet-level NACK/RTX repair still uses the egress history.
	ownedSource.gop = nil
	if !encrypted {
		ownedSource.gop = &gopCache{}
		if r.gopCaches == nil {
			r.gopCaches = make(map[videoIngressKey]*gopCache)
		}
		r.gopCaches[videoIngressKey{clientID, slot, rid}] = ownedSource.gop
	}
	bySlot, ok := r.videoSources[clientID]
	if !ok {
		bySlot = make(map[string]map[string]uint32)
		r.videoSources[clientID] = bySlot
	}
	src, ok := bySlot[slot]
	if !ok {
		src = make(map[string]uint32)
		bySlot[slot] = src
	}
	src[rid] = ssrc
	ingressKey := videoIngressKey{clientID, slot, rid}
	var ingress *videoIngressDiagnostic
	if diagnosticVideoRID(rid) {
		ingress = &videoIngressDiagnostic{ssrc: ssrc, started: time.Now()}
		if r.videoIngress == nil {
			r.videoIngress = make(map[videoIngressKey]*videoIngressDiagnostic)
		}
		r.videoIngress[ingressKey] = ingress
	}
	ref := videoSourceRef{clientID, slot}
	if r.videoSeen[ref] == nil {
		r.videoSeen[ref] = make(map[string]time.Time)
	}
	// Give a new layer a bounded chance to start. Padding alone must not
	// keep a source eligible indefinitely while another layer has frames.
	r.videoSeen[ref][rid] = time.Now()
	r.mu.Unlock()

	defer func() {
		r.mu.Lock()
		defer r.mu.Unlock()
		if r.slotClaims[clientID][claimKey].token != token {
			return
		}
		if r.videoIngress[ingressKey] == ingress {
			delete(r.videoIngress, ingressKey)
		}
		if r.gopCaches[ingressKey] == ownedSource.gop {
			delete(r.gopCaches, ingressKey)
		}
		// Re-look up: a peer rebuild may have replaced these maps, and this
		// loop must not unregister the layer that succeeded it.
		if bySlot := r.videoSources[clientID]; bySlot != nil {
			if src := bySlot[slot]; src[rid] == ssrc {
				delete(src, rid)
				delete(r.videoSeen[videoSourceRef{clientID, slot}], rid)
				if len(src) == 0 {
					delete(bySlot, slot)
					delete(r.videoSeen, videoSourceRef{clientID, slot})
				}
			}
			if len(bySlot) == 0 {
				delete(r.videoSources, clientID)
			}
		}
		r.forgetKeyframeSourceLocked(ssrc)
	}()

	codecSnapshot := func() webrtc.RTPCodecCapability {
		if currentCodec != nil {
			return currentCodec().RTPCodecCapability
		}
		return webrtc.RTPCodecCapability{MimeType: webrtc.MimeTypeVP8, ClockRate: 90000}
	}
	h264Frame := h264ForwardFrame{encrypted: encrypted}
	var h264RecoveryPending bool
	var h265Frame h265ForwardFrame
	var h265RecoveryPending bool
	var lastAdmittedCodec webrtc.RTPCodecCapability
	var hasAdmittedCodec bool
	if ingress != nil {
		h264Frame.onReject = ingress.rejectH264
	}
	r.mu.RLock()
	repairPeer, _ := r.rtcpWriterLocked(clientID, slot, rid).(interface {
		RequestVideoRepairRTT() *videoRepairRTTResult
	})
	r.mu.RUnlock()
	var requestRepairRTT func() *videoRepairRTTResult
	if repairPeer != nil {
		requestRepairRTT = repairPeer.RequestVideoRepairRTT
	}
	// The claim's live flag is cleared under Router.mu whenever the claim is
	// replaced, released or detached, and never set again. Reading it keeps
	// the per-packet ingress read off Router.mu: a control operation holding
	// the router lock (track creation for a joining viewer, a slow Pion call)
	// must not stall RTP reads and thereby every viewer of this source.
	current := func() bool { return ownedSource.live != nil && ownedSource.live.Load() }
	var dispatch *videoIngressDispatch
	dispatchRecovery := false
	dispatchVP8 := vp8BoundsInspector{bounds: VideoBounds{16383, 16383}}
	dispatch = newVideoIngressDispatch(current, func(pkt *rtp.Packet, codec webrtc.RTPCodecCapability, enqueuedAt time.Time, discontinuity bool) {
		mime := codec.MimeType
		if discontinuity {
			// Never assemble across local dispatch loss, even if a complete
			// frame was dropped and sequence numbers wrapped while stalled.
			if len(h264Frame.packets) > 0 {
				h264Frame.reject(h264RejectDiscontinuity)
			}
			h264Frame.clearUnit()
			if len(h265Frame.packets) > 0 {
				h265Frame = h265ForwardFrame{rejected: true, rejectedSSRC: h265Frame.ssrc, rejectedTimestamp: h265Frame.timestamp}
			} else {
				h265Frame = h265ForwardFrame{}
			}
			dimensions = vp8BoundsInspector{bounds: policy.bounds}
			dispatchVP8 = vp8BoundsInspector{bounds: VideoBounds{16383, 16383}}
			dispatchRecovery = true
			ownedSource.gop.invalidate()
		}
		if dispatch.cancelled.Load() || !current() {
			return
		}
		if !r.allowVideo(clientID) {
			return
		}
		policy = r.videoPolicySnapshot()
		if boundsRevision != policy.boundsRevision {
			dimensions = vp8BoundsInspector{bounds: policy.bounds}
			h264Frame = h264ForwardFrame{encrypted: encrypted, onReject: h264Frame.onReject}
			h265Frame = h265ForwardFrame{}
			boundsRevision = policy.boundsRevision
			encryptedDimensions = h264BoundsInspector{bounds: policy.bounds, encrypted: true}
		}
		if policy.bounds != (VideoBounds{}) && (!encrypted || !strings.EqualFold(mime, webrtc.MimeTypeH264)) {
			// Pion updates codec metadata on payload-type changes during ReadRTP.
			if currentCodec == nil || !strings.EqualFold(mime, webrtc.MimeTypeVP8) {
				// An admitted track can switch to VP8 during renegotiation.
				// Drop this packet without losing the reader for that switch.
				return
			}
			// An old retransmission cannot repair a frame already discarded
			// for an unknown reference, nor invalidate a newer valid keyframe.
			if dimensions.stale(pkt) {
				return
			}
			if !dimensions.accept(pkt) {
				r.requestKeyframeAsync(clientID, slot, rid, keyframeVP8Bounds)
				return
			}
		}
		if !r.setVideoCodec(clientID, slot, rid, token, codec) {
			// Never complete an access unit across a rejected format transition.
			// Quarantine its timestamp too: a later Baseline-labelled slice alone
			// cannot make that rejected unit complete. Preserve the diagnostics hook.
			h264Frame = h264ForwardFrame{encrypted: encrypted, onReject: h264Frame.onReject,
				rejected: true, rejectedSSRC: pkt.SSRC, rejectedTimestamp: pkt.Timestamp}
			h264RecoveryPending = true
			h265Frame = h265ForwardFrame{rejected: true, rejectedSSRC: pkt.SSRC, rejectedTimestamp: pkt.Timestamp}
			h265RecoveryPending = true
			ownedSource.gop.invalidate()
			return
		}
		if hasAdmittedCodec && !sameVideoCodec(lastAdmittedCodec, codec) {
			ownedSource.gop.invalidate()
			oldH264, oldH265 := h264Frame, h265Frame
			h264Frame = h264ForwardFrame{encrypted: encrypted, onReject: oldH264.onReject}
			h265Frame = h265ForwardFrame{}
			if len(oldH264.packets) > 0 {
				h264Frame.rejected = true
				h264Frame.rejectedSSRC = oldH264.ssrc
				h264Frame.rejectedTimestamp = oldH264.timestamp
			}
			if len(oldH265.packets) > 0 {
				h265Frame.rejected = true
				h265Frame.rejectedSSRC = oldH265.ssrc
				h265Frame.rejectedTimestamp = oldH265.timestamp
			}
			h264RecoveryPending, h265RecoveryPending = true, true
		}
		lastAdmittedCodec, hasAdmittedCodec = codec, true
		now := enqueuedAt // Reorder emission time; kernel/read arrival is recorded separately.
		if strings.EqualFold(mime, webrtc.MimeTypeH265) {
			h264Frame = h264ForwardFrame{encrypted: encrypted, onReject: h264Frame.onReject}
			h264RecoveryPending = false
			packets, keyframe, lost := h265Frame.push(pkt, now)
			if dispatchRecovery && len(packets) > 0 {
				if !keyframe {
					dispatch.discardRecovery(len(packets))
					ownedSource.gop.invalidate()
					if !isVideoPadding(pkt) {
						r.requestKeyframeAsync(clientID, slot, rid, keyframeH265Assembly)
					}
					return
				}
				dispatchRecovery = false
			}
			if h265RecoveryPending && len(packets) > 0 && !isVideoPadding(pkt) {
				lost = true
				h265RecoveryPending = false
			}
			if lost && !keyframe {
				r.requestKeyframeAsync(clientID, slot, rid, keyframeH265Assembly)
			}
			for i, packet := range packets {
				if dispatch.cancelled.Load() || !current() {
					return
				}
				r.forwardVideoFrameAtPolicyCodecSource(clientID, slot, rid, packet, now, policy, true, mime, keyframe && i == 0, &ownedSource, packets)
			}
			ownedSource.gop.observe(mime, packets, keyframe, lost, now)
			return
		}
		h265Frame = h265ForwardFrame{}
		h265RecoveryPending = false
		if strings.EqualFold(mime, webrtc.MimeTypeH264) {
			packets, keyframe, lost := h264Frame.push(pkt, now)
			if encrypted && len(packets) > 0 && !isVideoPadding(pkt) {
				var admitted *h264AccessUnit
				for _, packet := range packets {
					unit, err := encryptedDimensions.push(packet, now)
					if err != nil {
						admitted = nil
						break
					}
					if unit != nil {
						admitted = unit
					}
				}
				if admitted == nil {
					ownedSource.gop.invalidate()
					r.requestKeyframeAsync(clientID, slot, rid, keyframeH264Assembly)
					return
				}
			}
			if dispatchRecovery && len(packets) > 0 {
				if !keyframe {
					dispatch.discardRecovery(len(packets))
					ownedSource.gop.invalidate()
					if !isVideoPadding(pkt) {
						r.requestKeyframeAsync(clientID, slot, rid, keyframeH264Assembly)
					}
					return
				}
				dispatchRecovery = false
			}
			if h264RecoveryPending && len(packets) > 0 && !isVideoPadding(pkt) {
				// Carry the skipped dependency past quarantined tails, padding and
				// incomplete fragments. Decide at the next complete media unit so
				// an intact replacement keyframe avoids a redundant PLI.
				lost = true
				h264RecoveryPending = false
			}
			// A complete SPS/PPS-before-IDR unit already repairs an abandoned
			// predecessor. Keep its rejection diagnostics, but do not request
			// another keyframe; incomplete replacements still need recovery.
			if lost && !keyframe {
				r.requestKeyframeAsync(clientID, slot, rid, keyframeH264Assembly)
			}
			for i, packet := range packets {
				if dispatch.cancelled.Load() || !current() {
					return
				}
				r.forwardVideoFrameAtPolicyCodecSource(clientID, slot, rid, packet, now, policy, true, mime, keyframe && i == 0, &ownedSource)
			}
			ownedSource.gop.observe(mime, packets, keyframe, lost, now)
			return
		}
		h264Frame = h264ForwardFrame{encrypted: encrypted, onReject: h264Frame.onReject}
		h264RecoveryPending = false
		if dispatchRecovery {
			if !strings.EqualFold(mime, webrtc.MimeTypeVP8) || isVideoPadding(pkt) || !dispatchVP8.accept(pkt) {
				dispatch.discardRecovery(1)
				if !isVideoPadding(pkt) {
					r.requestKeyframeAsync(clientID, slot, rid, keyframeVP8Bounds)
				}
				return
			}
			dispatchRecovery = false
		}
		r.forwardVideoFrameAtPolicyCodecSource(clientID, slot, rid, pkt, now, policy, true, mime, false, &ownedSource)
	})
	if ingress != nil {
		ingress.dispatch.Store(dispatch)
	}
	// Join before source/ingress cleanup. EOF drains admitted work while the
	// claim is current; replacement/revocation discards it. No detached worker.
	defer func() { dispatch.finish(current()) }()
	readOrderedVideoAdaptiveFormats(track, current, codecSnapshot, func(packet *rtp.Packet, codec webrtc.RTPCodecCapability) {
		dispatch.enqueue(packet, codec)
	}, func(packet *rtp.Packet) {
		if ingress != nil {
			ingress.observe(packet, time.Now())
		}
	}, &upstreamReadStageTracker{input: ingress}, requestRepairRTT)
}
