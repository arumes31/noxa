package webrtc

import (
	"time"

	"github.com/pion/rtcp"
	"github.com/pion/webrtc/v4"
	"go.uber.org/zap"
)

// RequestKeyframe sends a Picture Loss Indication to the publisher's peer
// connection for the given slot's layer SSRC (or any known SSRC of that slot
// when the layer is unknown). It is a no-op when the publisher is unknown or
// has no RTCP writer.
func (r *Router) RequestKeyframe(publisherID, slot, rid string) {
	r.requestKeyframe(publisherID, slot, rid, keyframeExplicit)
}

func (r *Router) requestKeyframe(publisherID, slot, rid string, reason keyframeRequestReason) {
	r.requestKeyframeMode(publisherID, slot, rid, reason, false)
}

// requestKeyframeAsync is requestKeyframe for the media path (ingress
// dispatch and viewer fanout). Resolution and throttling stay synchronous;
// the RTCP write runs on its own goroutine, single-flighted per source, so a
// slow publisher transport never stalls forwarding to any viewer.
func (r *Router) requestKeyframeAsync(publisherID, slot, rid string, reason keyframeRequestReason) {
	r.requestKeyframeMode(publisherID, slot, rid, reason, true)
}

func (r *Router) requestKeyframeMode(publisherID, slot, rid string, reason keyframeRequestReason, async bool) {
	r.mu.RLock()
	var ssrc uint32
	if src, ok := r.videoSources[publisherID][slot]; ok {
		if s, ok := src[rid]; ok {
			ssrc = s
		} else {
			for selectedRID, s := range src {
				rid = selectedRID
				ssrc = s
				break
			}
		}
	}
	w := r.rtcpWriterLocked(publisherID, slot, rid)
	ingress := r.videoIngress[videoIngressKey{publisherID, slot, rid}]
	if ingress != nil && ingress.ssrc != ssrc {
		ingress = nil
	}
	var epoch time.Time
	if ingress != nil {
		ingress.mu.Lock()
		epoch = ingress.started
		ingress.mu.Unlock()
	}
	r.mu.RUnlock()

	if w == nil || ssrc == 0 {
		return
	}
	// Requests need both a resolved source and writer; absent targets do not
	// claim a request or write. Keep the existing throttle and write ordering.
	ingress.recordKeyframeRequest(reason, keyframeRequested, &epoch)
	if !r.allowKeyframeRequest(ssrc, time.Now()) {
		ingress.recordKeyframeRequest(reason, keyframeCoalesced, &epoch)
		return
	}
	if !async {
		r.writeKeyframeRequest(w, publisherID, ssrc, ingress, reason, epoch)
		return
	}
	r.keyframeWriteMu.Lock()
	if r.keyframeWriting[ssrc] {
		r.keyframeWriteMu.Unlock()
		// The in-flight request already asks this source for a keyframe.
		ingress.recordKeyframeRequest(reason, keyframeCoalesced, &epoch)
		return
	}
	if r.keyframeWriting == nil {
		r.keyframeWriting = make(map[uint32]bool)
	}
	r.keyframeWriting[ssrc] = true
	r.keyframeWriteMu.Unlock()
	go func() {
		defer func() {
			r.keyframeWriteMu.Lock()
			delete(r.keyframeWriting, ssrc)
			r.keyframeWriteMu.Unlock()
		}()
		r.writeKeyframeRequest(w, publisherID, ssrc, ingress, reason, epoch)
	}()
}

// The caller has claimed its request under the appropriate scope/throttle locks.
// Network writes run unlocked; a claimed in-flight request cannot be recalled.
func (r *Router) writeKeyframeRequest(w RTCPWriter, publisherID string, ssrc uint32, ingress *videoIngressDiagnostic, reason keyframeRequestReason, epoch time.Time) {
	if err := w.WriteRTCP([]rtcp.Packet{
		&rtcp.PictureLossIndication{MediaSSRC: ssrc},
	}); err != nil {
		ingress.recordKeyframeRequest(reason, keyframeWriteFailed, &epoch)
		r.logger.Debug("router: PLI write failed",
			zap.String("publisher_id", publisherID),
			zap.Error(err),
		)
	} else {
		ingress.recordKeyframeRequest(reason, keyframeWriteSucceeded, &epoch)
	}
}

// rtcpRelayLoop drains RTCP from one of a subscriber's senders and relays
// keyframe requests (PLI/FIR) to the publisher that owns the referenced SSRC.
// Draining is the point even for audio senders: the read is what feeds the
// interceptor chain (NACK responder, receiver-report bookkeeping). It exits
// when the sender errors (track removed or peer connection closed).
func (r *Router) rtcpRelayLoop(clientID string, sender *webrtc.RTPSender) {
	for {
		pkts, _, err := sender.ReadRTCP()
		if err != nil {
			return
		}
		// All PLIs/FIRs read from this sender name the same output: one relay
		// per compound packet covers a whole burst.
		keyframe := false
		for _, pkt := range pkts {
			switch report := pkt.(type) {
			case *rtcp.ReceiverReport:
				r.recordAudioReceiverReports(clientID, sender, report.Reports)
			case *rtcp.SenderReport:
				r.recordAudioReceiverReports(clientID, sender, report.Reports)
			case *rtcp.PictureLossIndication, *rtcp.FullIntraRequest:
				keyframe = true
			}
		}
		if keyframe {
			r.relayKeyframeRequest(clientID, sender)
		}
	}
}

// RequestViewerKeyframe is a viewer's explicit picture-loss report for one
// publication it currently receives: the encoded-streams transform API has no
// RTCP keyframe request of its own, so an encrypted receiver whose first
// authenticated frame was not a keyframe asks through signaling (Task 2b). It
// takes exactly the viewer-feedback path of an RTCP PLI (GOP-cache refill
// first, feedback gate, coalescing). A publication the viewer does not
// receive requests nothing. A publisher may also refresh its own active
// source after its hardware gate opens, through the same rate-limited path.
func (r *Router) RequestViewerKeyframe(subscriberID, publisherID, slot string) bool {
	r.mu.RLock()
	if subscriberID == publisherID {
		r.watchMu.RLock()
		_, published := r.publications[publicationKey{publisherID, slot}]
		valid := published && r.clientChan[publisherID] > 0 && len(r.videoSources[publisherID][slot]) > 0
		r.watchMu.RUnlock()
		r.mu.RUnlock()
		if valid {
			r.requestKeyframeAsync(publisherID, slot, "", keyframeExplicit)
		}
		return valid
	}
	var sender *webrtc.RTPSender
	if tracks := r.pubTracks[subscriberID][publisherID]; tracks != nil {
		if output := tracks.video[slot]; output != nil {
			sender = output.sender
		}
	}
	r.mu.RUnlock()
	if sender == nil {
		return false
	}
	r.relayKeyframeRequest(subscriberID, sender)
	return true
}

// Pion demultiplexes feedback to the subscriber's sender SSRC, which differs
// from the source SSRC. Resolve that active binding before selecting the
// publisher's current simulcast layer. Removed bindings cannot request frames.
func (r *Router) relayKeyframeRequest(subscriberID string, sender *webrtc.RTPSender) {
	r.mu.RLock()
	var owner, sourceSlot, rid, currentRID string
	var currentKnown bool
	var requester *pubSlot
	for publisherID, tracks := range r.pubTracks[subscriberID] {
		for slot, output := range tracks.video {
			if output.sender == sender && sender != nil {
				owner, sourceSlot, requester = publisherID, slot, output
				rid = r.preferredRIDLocked(subscriberID, publisherID, slot)
				// A switch waits for the desired layer's keyframe while the
				// current layer keeps playing. Repair that current source too.
				current := output.videoSource.Load()
				for candidate, ssrc := range r.videoSources[publisherID][slot] {
					if current != 0 && ssrc == current {
						currentRID, currentKnown = candidate, true
						break
					}
				}
				break
			}
		}
	}
	// A sender binding outlives the watch that justified it. Only a current
	// active watch of the current publication may ask the publisher's shared
	// encoder (or the GOP cache) for work.
	if owner != "" && !r.activeWatchLocked(subscriberID, owner, sourceSlot) {
		owner = ""
	}
	r.mu.RUnlock()
	// One viewer's picture loss is repaired from the GOP cache: a fresh
	// upstream keyframe would cost every other viewer bandwidth and quality.
	// Only an unservable cache, or a refill that went unserved, goes upstream.
	if owner != "" && (!currentKnown || currentRID == rid) && r.gopServable(owner, sourceSlot, rid, requester, time.Now()) &&
		requester.requestGOPRefill(time.Now()) {
		return
	}
	if owner != "" {
		// Every forwarded request makes the publisher's single upload encode
		// a keyframe for all receivers. A receiver that cannot currently take
		// one (its relay backlog would delay it) must not force keyframes on
		// the shared encoder every coalescing window; it repeats its request
		// and is served as soon as its backlog clears (see keyframe.FeedbackGate).
		if !requester.keyframeGate.Allow(time.Now(), requester.videoBacklog()) {
			r.recordDeferredKeyframe(owner, sourceSlot, rid)
			return
		}
		if currentKnown && currentRID != rid {
			r.requestKeyframe(owner, sourceSlot, currentRID, keyframeViewerFeedback)
		}
		r.requestKeyframe(owner, sourceSlot, rid, keyframeViewerFeedback)
	}
}

// activeWatchLocked reports whether subscriber currently and actively watches
// the current publication of publisher's slot. Slots outside video watch
// policy are always allowed. Requires r.mu (read); takes watchMu.
func (r *Router) activeWatchLocked(subscriber, publisher, slot string) bool {
	ws := watchSlot(slot)
	if ws == "" {
		return true
	}
	r.watchMu.RLock()
	defer r.watchMu.RUnlock()
	watch := r.watches[watchKey{subscriber, publisher, ws}]
	return watch.active && watch.publication != 0 && r.publications[publicationKey{publisher, ws}] == watch.publication
}

// recordDeferredKeyframe counts a receiver request held back by its gate on
// the source it would have targeted. Nothing is written to the publisher.
func (r *Router) recordDeferredKeyframe(publisherID, slot, rid string) {
	r.mu.RLock()
	var ssrc uint32
	if src, ok := r.videoSources[publisherID][slot]; ok {
		if s, ok := src[rid]; ok {
			ssrc = s
		} else {
			for selectedRID, s := range src {
				rid, ssrc = selectedRID, s
				break
			}
		}
	}
	ingress := r.videoIngress[videoIngressKey{publisherID, slot, rid}]
	r.mu.RUnlock()
	if ingress == nil || ssrc == 0 || ingress.ssrc != ssrc {
		return
	}
	ingress.recordKeyframeRequest(keyframeViewerFeedback, keyframeRequested, nil)
	ingress.recordKeyframeRequest(keyframeViewerFeedback, keyframeDeferred, nil)
}

// keyframeRequestWindow coalesces simultaneous subscriber PLIs/FIRs. One
// upstream keyframe repairs every subscriber on a source; forwarding the
// entire burst only causes avoidable publisher encoder spikes.
const keyframeRequestWindow = time.Second

func (r *Router) allowKeyframeRequest(ssrc uint32, now time.Time) bool {
	_, ok := r.claimKeyframeRequest(ssrc, now)
	return ok
}

// claimKeyframeRequest records a request for ssrc at now unless one was
// claimed within keyframeRequestWindow; then it returns how long remains of
// that window. It takes only the keyframeMu leaf lock, so callers may hold
// mu (and watchMu) or nothing at all.
func (r *Router) claimKeyframeRequest(ssrc uint32, now time.Time) (time.Duration, bool) {
	r.keyframeMu.Lock()
	defer r.keyframeMu.Unlock()
	if last := r.keyframeLast[ssrc]; !last.IsZero() && now.Sub(last) < keyframeRequestWindow {
		return keyframeRequestWindow - now.Sub(last), false
	}
	r.noteKeyframeRequestKeyframeLocked(ssrc, now)
	return 0, true
}

// keyframeSweepThreshold bounds the throttle map without scanning it on the
// ordinary path. Every publisher restart or codec rebind brings a new random
// SSRC; entries older than the window carry no throttle state and are pruned.
const keyframeSweepThreshold = 64

// noteKeyframeRequestKeyframeLocked records a claimed request. keyframeMu is
// held.
func (r *Router) noteKeyframeRequestKeyframeLocked(ssrc uint32, now time.Time) {
	if r.keyframeLast == nil {
		r.keyframeLast = make(map[uint32]time.Time)
	}
	if len(r.keyframeLast) >= keyframeSweepThreshold {
		for source, last := range r.keyframeLast {
			if now.Sub(last) >= keyframeRequestWindow || now.Before(last) {
				delete(r.keyframeLast, source)
			}
		}
	}
	r.keyframeLast[ssrc] = now
}

// forgetKeyframeSourceLocked drops throttle state once no slot publishes the
// SSRC any more. Router.mu is held.
func (r *Router) forgetKeyframeSourceLocked(ssrc uint32) {
	for _, slots := range r.videoSources {
		for _, layers := range slots {
			for _, source := range layers {
				if source == ssrc {
					return
				}
			}
		}
	}
	r.keyframeMu.Lock()
	delete(r.keyframeLast, ssrc)
	r.keyframeMu.Unlock()
}

// allowVideo evaluates the video-publish gate for clientID, defaulting to
// allowed.
func (r *Router) allowVideo(clientID string) bool {
	r.mu.RLock()
	gate := r.canVideo
	r.mu.RUnlock()
	if gate == nil {
		return true
	}
	return gate(clientID)
}
