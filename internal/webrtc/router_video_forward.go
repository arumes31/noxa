package webrtc

import (
	"fmt"
	"strings"
	"time"

	"github.com/pion/rtp"
	"github.com/pion/webrtc/v4"
	"go.uber.org/zap"
)

// ForwardVideo fans a video packet out to the appropriate subscribers
// (channel members or whisper targets, sender excluded) on their (publisher,
// slot) tracks for senderID, filtered by each subscriber's simulcast layer
// preference. A packet whose slot has no output track is dropped rather than
// written somewhere else (70). Taps receive it on their single output track.
// It returns the number of successful writes.
//
// Like ForwardRTP, pkt reaches every writer unchanged and uncloned (see
// TrackWriter's aliasing contract), and the subscriber and accepted slices are
// the only remaining per-packet allocations on the video hot path (436).
// With dimension bounds enabled, callers must use ReadVideoLoop so the packet
// carries a current track inspection; direct uninspected forwarding is denied.
func (r *Router) ForwardVideo(senderID, slot, rid string, pkt *rtp.Packet) int {
	return r.forwardVideoAt(senderID, slot, rid, pkt, time.Now())
}

func (r *Router) forwardVideoAt(senderID, slot, rid string, pkt *rtp.Packet, now time.Time) int {
	return r.forwardVideoAtPolicy(senderID, slot, rid, pkt, now, r.videoPolicySnapshot(), false)
}

func (r *Router) forwardVideoAtPolicy(senderID, slot, rid string, pkt *rtp.Packet, now time.Time, policy videoPolicy, inspected bool) int {
	return r.forwardVideoAtPolicyCodec(senderID, slot, rid, pkt, now, policy, inspected, webrtc.MimeTypeVP8)
}

func (r *Router) forwardVideoAtPolicyCodec(senderID, slot, rid string, pkt *rtp.Packet, now time.Time, policy videoPolicy, inspected bool, mime string) int {
	return r.forwardVideoFrameAtPolicyCodec(senderID, slot, rid, pkt, now, policy, inspected, mime, false)
}

func (r *Router) forwardVideoFrameAtPolicyCodec(senderID, slot, rid string, pkt *rtp.Packet, now time.Time, policy videoPolicy, inspected bool, mime string, frameStart bool, hevcUnit ...[]*rtp.Packet) int {
	return r.forwardVideoFrameAtPolicyCodecSource(senderID, slot, rid, pkt, now, policy, inspected, mime, frameStart, nil, hevcUnit...)
}

// A reader supplies its immutable claim, including same-SSRC replacements.
// Direct forwarding callers retain their existing uncaptured-source behavior.
func (r *Router) forwardVideoFrameAtPolicyCodecSource(senderID, slot, rid string, pkt *rtp.Packet, now time.Time, policy videoPolicy, inspected bool, mime string, frameStart bool, source *slotClaim, hevcUnit ...[]*rtp.Packet) int {
	if source != nil && (source.live == nil || !source.live.Load()) {
		return 0
	}

	if policy.bounds != (VideoBounds{}) && !inspected {
		return 0
	}
	if !r.allowVideoPacket(senderID, pkt.MarshalSize(), now) {
		return 0
	}
	r.markVideoSeen(senderID, slot, rid, pkt, now)
	r.mu.RLock()
	if source != nil && r.slotClaims[senderID][slot+slotSep+rid].token != source.token {
		r.mu.RUnlock()
		return 0
	}
	guard := r.mediaGuard
	subs := r.targetSubscribersLocked(senderID, slot)
	accepted := make([]mediaOutput, 0, len(subs)+1)
	for _, sub := range subs {
		if !r.acceptLayerLocked(sub, senderID, slot, rid) {
			continue
		}
		if tracks, ok := r.pubTracks[sub]; ok {
			if t, ok := tracks[senderID]; ok {
				if s, ok := t.video[slot]; ok && strings.EqualFold(s.track.Codec().MimeType, mime) {
					accepted = append(accepted, r.mediaOutputLocked(senderID, sub, slot, false, s))
				}
			}
		}
	}
	// A tap has one video output: select one slot and one simulcast layer.
	{
		tapID := r.senderVideoTapID(senderID)
		if w, ok := r.videoOutputs[tapID]; ok && r.acceptLayerLocked(tapID, senderID, slot, rid) {
			_, scoped := w.(ScopedTrackWriter)
			if scoped || slot == r.recordingVideoSlotLocked(senderID) {
				output := r.mediaOutputLocked(senderID, tapID, slot, true, w)
				output.delivery.SourceEpoch = r.slotClaims[senderID][slot+slotSep+rid].token
				output.delivery.Codec = mime
				accepted = append(accepted, output)
			}
		}
	}
	if source != nil {
		for i := range accepted {
			accepted[i].delivery.SourceEpoch = source.token
			accepted[i].delivery.sourceLive = source.live
		}
	}
	r.mu.RUnlock()

	sent := 0
	for _, w := range accepted {
		if scoped, ok := w.writer.(ScopedTrackWriter); ok {
			commit := r.mediaCommit(w.delivery, guard, policy.revision)
			_ = commit(func() error {
				err := scoped.WriteMedia(pkt, w.delivery, commit)
				if err == nil {
					sent++
				}
				return err
			})
			continue
		}
		written, err := func() (written bool, err error) {
			packet := pkt
			if output, ok := w.writer.(*pubSlot); ok {
				output.videoMu.Lock()
				defer output.videoMu.Unlock()
				intentionalDrop := false
				previousContinuity, previousEpoch := output.videoContinuity, output.watchEpoch
				previousSource := output.videoSource.Load()
				defer func() {
					if !written && !intentionalDrop {
						output.videoContinuity, output.watchEpoch = previousContinuity, previousEpoch
						output.videoSource.Store(previousSource)
					} else if written && (!previousContinuity.seen || previousContinuity.pendingEpoch || previousEpoch != output.watchEpoch) {
						// Do not take a watch write lock on the fanout path: a
						// slow recipient can hold a final-write read lock.
						output.videoStartupEpoch.Store(output.watchEpoch)
					}
				}()
				// Another layer may have committed a keyframe while this packet
				// waited. Do not let a stale accepted packet switch back.
				r.mu.RLock()
				eligible := r.acceptLayerLocked(w.delivery.RecipientID, senderID, slot, rid)
				r.mu.RUnlock()
				if !eligible {
					return false, nil
				}
				var accepted, needsKeyframe bool
				translate := func() {
					// A source switch keeps the receiver's RTP->capture-time
					// mapping when both publisher mappings are known, so no
					// earlier or later SR can mistime either source's frames.
					r.preferTimingOffset(&output.videoContinuity, senderID, pkt)
					switch {
					case strings.EqualFold(mime, webrtc.MimeTypeH265):
						if len(hevcUnit) == 0 || len(hevcUnit[0]) == 0 {
							return
						}
						if output.videoContinuity.h265UnitFirst != hevcUnit[0][0] {
							fresh := !output.videoContinuity.seen || output.videoContinuity.pendingEpoch || output.videoContinuity.ssrc != pkt.SSRC
							allowed := output.videoContinuity.beginH265Frame(hevcUnit[0], frameStart)
							output.videoContinuity.h265DropUnit = !allowed && !fresh
							if !output.videoContinuity.h265DropUnit && pkt != hevcUnit[0][0] {
								// The prefix was not accepted for this viewer. Never
								// turn a complete source unit into an accepted suffix.
								needsKeyframe = true
								return
							}
							output.videoContinuity.h265UnitFirst = hevcUnit[0][0]
						}
						if output.videoContinuity.h265DropUnit {
							intentionalDrop = true
							return
						}
						packet, accepted = output.videoContinuity.translateH265(pkt, now, frameStart)
					case strings.EqualFold(mime, webrtc.MimeTypeH264):
						packet, accepted = output.videoContinuity.translateH264(pkt, now, frameStart)
					case strings.EqualFold(mime, webrtc.MimeTypeVP8):
						packet, accepted = output.videoContinuity.translate(pkt, now)
					}
					needsKeyframe = !accepted
				}
				// A recipient that waits for a keyframe (new watch, or a refill
				// requested by its own PLI) starts from the source's GOP cache
				// at a live unit boundary instead of asking the publisher.
				var cached []gopUnit
				var cache *gopCache
				if source != nil && output.egress != nil && !frameStart && !isVideoPadding(pkt) && gopCacheable(mime) {
					cache = source.gop
				}
				_ = r.withWatchWait(w.delivery, func() error {
					if w.delivery.WatchEpoch < output.watchEpoch {
						return nil
					}
					if w.delivery.WatchEpoch != output.watchEpoch {
						output.watchEpoch = w.delivery.WatchEpoch
						output.videoContinuity.beginEpoch()
					}
					if cache != nil && w.delivery.WatchEpoch != 0 {
						awaiting := !output.videoContinuity.seen || output.videoContinuity.pendingEpoch || output.videoContinuity.ssrc != pkt.SSRC
						if awaiting || output.gopRefillAt.Load() != 0 {
							if cached = cache.snapshotBefore(now, pkt, mime); cached != nil {
								return nil // inject outside the watch gate: admission takes it again
							}
						}
					}
					translate()
					return nil
				})
				// Negotiation can finish between cache admission and fallback.
				// Share one readiness snapshot so a packet that could not try
				// the cache yet cannot ask the publisher for a keyframe instead.
				transportReady := (cached != nil || needsKeyframe) &&
					(output.egress == nil || output.videoTransportReady(r, w.delivery.RecipientID))
				if cached != nil {
					fresh := !output.videoContinuity.seen || output.videoContinuity.pendingEpoch
					started, advanced := false, false
					if transportReady {
						started, advanced = r.injectGOP(output, mediaTicket{delivery: w.delivery, guard: guard, router: r, videoRevision: policy.revision, videoRID: rid}, mime, cached, now)
					}
					if advanced {
						// The cache already advanced this recipient; never roll it back.
						intentionalDrop = true
					}
					if started {
						if fresh {
							output.videoStartupEpoch.Store(output.watchEpoch)
						}
						translate()
					} else {
						// Not admitted (sender unbound, or the burst would not
						// drain within gopCacheMaxDrain). A playing recipient keeps
						// its live media; the refill falls back to the publisher.
						refill := output.gopRefillAt.Swap(0) != 0
						translate()
						if accepted && refill && w.delivery.WatchEpoch != 0 {
							// The cache declined this viewer's own PLI: from here it
							// is an ordinary upstream request, held to the
							// viewer's keyframe feedback gate. The RTCP write is
							// asynchronous; this fanout still holds videoMu.
							if output.keyframeGate.Allow(time.Now(), output.videoBacklog()) {
								r.requestKeyframeAsync(senderID, slot, rid, keyframeViewerFeedback)
							} else {
								r.recordDeferredKeyframe(senderID, slot, rid)
							}
						}
					}
				}
				if accepted && frameStart {
					output.gopRefillAt.Store(0) // a live keyframe restarted it
				}
				if !accepted {
					// Request only for a current watch whose continuity needs a
					// keyframe and whose output can receive it. The first post-ready
					// delta retries here; revoked/contended watches do not send PLIs.
					// The write runs asynchronously: this fanout still has other
					// viewers to serve, and the publisher's RTCP path may be slow.
					if needsKeyframe && w.delivery.WatchEpoch != 0 && !isVideoPadding(pkt) &&
						transportReady {
						// Readiness may change after the unit's first packet. Its
						// suffix cannot snapshot the cache, but the next boundary
						// can. Give that refill its bounded chance before asking
						// the publisher; rejected boundary admissions still fall back.
						if cached == nil && cache.servable(now, mime) && output.requestGOPRefill(now) {
							return false, nil
						}
						r.requestKeyframeAsync(senderID, slot, rid, keyframeAwaitKeyframe)
					}
					return false, nil
				}
				output.videoSource.Store(pkt.SSRC)
			}
			if slot, ok := w.writer.(*pubSlot); ok && slot.egress != nil {
				return slot.enqueueVideoLocked(packet, mediaTicket{delivery: w.delivery, guard: guard, router: r, videoRevision: policy.revision, videoSource: pkt.SSRC, videoRID: rid, timingSSRC: pkt.SSRC, timingTimestamp: pkt.Timestamp})
			}
			written = false
			write := func() error {
				err := w.writer.WriteRTP(packet)
				written = err == nil
				return err
			}
			err = r.mediaCommit(w.delivery, guard, policy.revision)(write)
			return written, err
		}()
		if err != nil {
			r.logger.Debug("router: dropping video output with write error",
				zap.String("sender_id", senderID),
				zap.Error(err),
			)
			continue
		}
		if written {
			sent++
		}
	}
	if sent > 0 {
		r.notifyForward("video", sent)
	}
	return sent
}

// videoSeenRefresh bounds how often the fan-out takes Router.mu exclusively
// to record layer activity. Readers judge activity against a one-second
// horizon, so a coarser timestamp changes no layer decision, while an
// exclusive lock per packet serializes every publisher and control reader
// and contends with voice fan-out (ForwardRTP) on the same lock.
const videoSeenRefresh = 100 * time.Millisecond

func (r *Router) markVideoSeen(senderID, slot, rid string, pkt *rtp.Packet, now time.Time) {
	if isVideoPadding(pkt) {
		return
	}
	ref := videoSourceRef{senderID, slot}
	r.mu.RLock()
	source, ok := r.videoSources[senderID][slot][rid]
	last := r.videoSeen[ref][rid]
	r.mu.RUnlock()
	if !ok || source != pkt.SSRC || (now.Sub(last) >= 0 && now.Sub(last) < videoSeenRefresh) {
		return
	}
	r.mu.Lock()
	defer r.mu.Unlock()
	if source, ok := r.videoSources[senderID][slot][rid]; ok && source == pkt.SSRC {
		if r.videoSeen[ref] == nil {
			r.videoSeen[ref] = make(map[string]time.Time)
		}
		r.videoSeen[ref][rid] = now
	}
}

// qualityToRID maps the client-facing quality names to simulcast RIDs.
var qualityToRID = map[string]string{
	"high": "f",
	"mid":  "h",
	"low":  "q",
}

// SetVideoQuality records the subscriber's preferred simulcast layer and
// requests a keyframe for the new layer from every video source the
// subscriber actively receives (switching layers mid-stream requires a
// keyframe of the new layer). Each request passes that output's keyframe
// gate, so one member cannot make unwatched cameras encode keyframes.
// Quality must be "high", "mid", or "low".
func (r *Router) SetVideoQuality(clientID, quality string) error {
	rid, ok := qualityToRID[quality]
	if !ok {
		return fmt.Errorf("invalid video quality %q (want high, mid, or low)", quality)
	}

	r.mu.Lock()
	r.layerPrefs[clientID] = rid
	var publishers []videoSourceRef
	now := time.Now()
	for publisherID, tracks := range r.pubTracks[clientID] {
		for slot, output := range tracks.video {
			if r.activeWatchLocked(clientID, publisherID, slot) && output.keyframeGate.Allow(now, output.videoBacklog()) {
				publishers = append(publishers, videoSourceRef{publisher: publisherID, slot: slot})
			}
		}
	}
	r.mu.Unlock()

	for _, ref := range publishers {
		r.requestKeyframe(ref.publisher, ref.slot, rid, keyframeQualityChange)
	}
	return nil
}

// videoSourceRef names one video-publishing slot of one publisher.
type videoSourceRef struct {
	publisher string
	slot      string
}

// videoPublishersLocked lists the video slots currently published by the
// members of channelID, excluding exclude. Callers must hold at least a read
// lock.
func (r *Router) videoPublishersLocked(channelID int64, exclude string) []videoSourceRef {
	var out []videoSourceRef
	for publisherID, bySlot := range r.videoSources {
		if publisherID == exclude || !r.members[channelID][publisherID] || !r.echoPublisherAllowedLocked(exclude, publisherID) {
			continue
		}
		for slot := range bySlot {
			out = append(out, videoSourceRef{publisher: publisherID, slot: slot})
		}
	}
	return out
}

// layerPrefLocked returns the subscriber's preferred RID, defaulting to "h"
// (mid). Callers must hold at least a read lock.
func (r *Router) layerPrefLocked(clientID string) string {
	if pref, ok := r.layerPrefs[clientID]; ok {
		return pref
	}
	return "h"
}

// layerFallback returns the RIDs to try in order when the preferred layer is
// not published: high falls down through mid to low, mid prefers low over
// high (less bandwidth), low climbs through mid to high.
func layerFallback(pref string) []string {
	switch pref {
	case "f":
		return []string{"f", "h", "q"}
	case "q":
		return []string{"q", "h", "f"}
	default:
		return []string{"h", "q", "f"}
	}
}

// acceptLayerLocked reports whether a packet from one of publisher's video
// slots carrying the given RID should be forwarded to subscriber. Callers
// must hold at least a read lock.
func (r *Router) acceptLayerLocked(subscriber, publisher, slot, rid string) bool {
	src := r.videoSources[publisher][slot]
	// Unknown publisher or non-simulcast (no RIDs published): accept all.
	if len(src) == 0 {
		return true
	}
	if _, ok := src[""]; ok {
		return true
	}
	selected := r.preferredRIDLocked(subscriber, publisher, slot)
	if selected == "" || rid == selected {
		return true
	}
	// Desired and current layers differ until the desired source provides a
	// switch keyframe. Keep forwarding the current source in that interval.
	if tracks := r.pubTracks[subscriber][publisher]; tracks != nil {
		if output := tracks.video[slot]; output != nil && src[rid] != 0 {
			return output.videoSource.Load() == src[rid]
		}
	}
	return false
}

func (r *Router) preferredRIDLocked(subscriber, publisher, slot string) string {
	src := r.videoSources[publisher][slot]
	seen := r.videoSeen[videoSourceRef{publisher, slot}]
	now := time.Now()
	for _, candidate := range layerFallback(r.streamLayerPrefLocked(subscriber, publisher, slot)) {
		last := seen[candidate]
		if _, ok := src[candidate]; ok && (last.IsZero() || now.Sub(last) < time.Second) {
			return candidate
		}
	}
	return ""
}
