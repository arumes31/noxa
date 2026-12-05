package webrtc

import (
	"sort"
	"strings"
	"sync/atomic"

	"github.com/pion/webrtc/v4"
	"go.uber.org/zap"
)

// publisherStreamID returns the MSID stream ID for a publisher's tracks. It
// must differ per publisher: with one shared stream ID the browser groups every
// publisher into a single MediaStream, and a MediaStreamAudioSourceNode binds
// only that stream's first audio track, so every per-user gain/mute chain ends
// up fed by the same speaker (1, 2, 61).
func publisherStreamID(publisherID string) string {
	return "noxa-" + publisherID
}

// slotTrackID returns the MSID track ID a subscriber sees for one of a
// publisher's slots.
func slotTrackID(publisherID, slot string) string {
	if slot == SlotMic {
		return publisherID
	}
	return publisherID + slotSep + slot
}

// slotStreamID returns the MSID stream ID for one of a publisher's slots.
// Every slot is its own MediaStream: a MediaStreamAudioSourceNode binds a
// stream's FIRST audio track only, so sharing a stream between the microphone
// and screen audio would feed both through one gain chain (1, 2, 61, 70).
func slotStreamID(publisherID, slot string) string {
	if slot == SlotMic {
		return publisherStreamID(publisherID)
	}
	return publisherStreamID(publisherID) + slotSep + slot
}

// publisherSlotsLocked lists the slots a publisher currently occupies: the
// two default slots plus every extra slot it declared, in a stable order.
// Callers must hold mu.
func (r *Router) publisherSlotsLocked(publisherID string) []string {
	extra := make([]string, 0, 2)
	seen := make(map[string]bool, 2)
	for _, declared := range []map[string]string{r.trackSlots[publisherID], r.nativeSlots[publisherID]} {
		for _, slot := range declared {
			if _, ok := slotKinds[slot]; !ok || isDefaultSlot(slot) || seen[slot] {
				continue
			}
			seen[slot] = true
			extra = append(extra, slot)
		}
	}
	sort.Strings(extra)
	return append([]string{SlotMic, SlotCam}, extra...)
}

// addSlotLocked creates the (subscriber, publisher, slot) output track if it
// does not exist yet. It returns true when a track was added. Callers must
// hold mu.
func (r *Router) addSlotLocked(pc *PeerConnectionWrapper, subscriberID, publisherID string, t *pubTrack, slot string) bool {
	kind, ok := slotKinds[slot]
	if !ok {
		return false
	}
	set := t.slots(kind)
	// Existing pairs skip the guard: revocation removes them through
	// prunePublishersLocked, and restore passes revisit every pair.
	if _, exists := set[slot]; exists {
		return false
	}
	if !r.publisherAllowedLocked(subscriberID, publisherID) {
		return false
	}

	codec := webrtc.RTPCodecCapability{MimeType: webrtc.MimeTypeOpus, ClockRate: 48000, Channels: 2}
	if kind == webrtc.RTPCodecTypeVideo {
		codec = r.subscriberVideoCodecLocked(subscriberID, publisherID, slot)
	}
	track, err := webrtc.NewTrackLocalStaticRTP(codec, slotTrackID(publisherID, slot), slotStreamID(publisherID, slot))
	if err != nil {
		r.logger.Warn("router: create output track failed",
			zap.String("subscriber_id", subscriberID), zap.String("publisher_id", publisherID),
			zap.String("slot", slot), zap.Error(err))
		return false
	}
	var localTrack webrtc.TrackLocal = track
	var egress *mediaEgressStream
	if pc.egress != nil {
		egress = &mediaEgressStream{active: true, registry: pc.egress, onVideoReady: pc.notifyVideoStartup}
		localTrack = &guardedLocalTrack{TrackLocalStaticRTP: track, egress: egress}
	}
	sender, err := pc.AddTrack(localTrack)
	if err != nil {
		r.logger.Warn("router: add output track failed",
			zap.String("subscriber_id", subscriberID), zap.String("publisher_id", publisherID),
			zap.String("slot", slot), zap.Error(err))
		return false
	}
	set[slot] = &pubSlot{track: track, sender: sender, egress: egress}

	// RTCP coming back from the subscriber only reaches the interceptor chain
	// when the sender is READ: without this loop NACKs never trigger a
	// retransmission (inflating the loss the client info dialog reports, 57)
	// and a subscriber's PLI/FIR never reaches the publisher.
	go r.rtcpRelayLoop(subscriberID, sender)
	r.logger.Debug("router: publisher track added",
		zap.String("subscriber_id", subscriberID),
		zap.String("publisher_id", publisherID),
		zap.String("slot", slot),
	)
	return true
}

// removeSlotLocked tears down one (subscriber, publisher, slot) output track.
// It returns true when a track was removed. Callers must hold mu.
func (r *Router) removeSlotLocked(pc *PeerConnectionWrapper, t *pubTrack, slot string) bool {
	kind, ok := slotKinds[slot]
	if !ok {
		return false
	}
	set := t.slots(kind)
	s, exists := set[slot]
	if !exists {
		return false
	}
	if r.deferTrackRemovals {
		// The slot leaves routing now; its egress and Pion sender are retired
		// by flushTrackRemovals after Router.mu is released.
		r.trackRemovals = append(r.trackRemovals, pendingTrackRemoval{pc: pc, slot: s})
		delete(set, slot)
		return true
	}
	if s.egress != nil {
		s.egress.stop()
	}
	if pc != nil && s.sender != nil {
		pc.removeSender(s.sender)
	}
	delete(set, slot)
	return true
}

// pendingTrackRemoval is an output already removed from routing whose egress
// stop and Pion RemoveTrack still have to run.
type pendingTrackRemoval struct {
	pc   *PeerConnectionWrapper
	slot *pubSlot
}

// beginDeferredTrackRemovalsLocked makes removeSlotLocked queue Pion work.
// RemoveTrack takes the recipient's Pion lock, which that recipient's own
// SetRemoteDescription can hold for a long time during a renegotiation
// storm. A departing viewer touches every other recipient: retiring them all
// under Router.mu stalled the ingress dispatcher of every source for hundreds
// of milliseconds, expiring queued packets for every viewer.
func (r *Router) beginDeferredTrackRemovalsLocked() {
	r.deferTrackRemovals = true
}

func (r *Router) endDeferredTrackRemovalsLocked() []pendingTrackRemoval {
	removals := r.trackRemovals
	r.trackRemovals, r.deferTrackRemovals = nil, false
	return removals
}

// unlockFlushingTrackRemovals ends a deferral begun under r.mu, releases
// r.mu, and retires the queued outputs without router locks.
func (r *Router) unlockFlushingTrackRemovals() {
	removals := r.endDeferredTrackRemovalsLocked()
	r.mu.Unlock()
	flushTrackRemovals(removals)
}

// flushTrackRemovals runs without router locks and before renegotiation hooks,
// so the following offers no longer carry the removed senders.
func flushTrackRemovals(removals []pendingTrackRemoval) {
	for _, removal := range removals {
		if removal.slot.egress != nil {
			removal.slot.egress.stop()
		}
		if removal.pc != nil && removal.slot.sender != nil {
			// removeSender defers the Pion removal while this recipient's
			// offer/answer is in flight (see PeerConnectionWrapper.removeSender).
			removal.pc.removeSender(removal.slot.sender)
		}
	}
}

// addPublisherLocked creates the per-publisher output tracks for (subscriber,
// publisher) — one per slot the publisher occupies — if the subscriber has a
// peer connection and they do not exist yet. Self pairs (subscriber ==
// publisher) are only created by the echo-channel path; all other callers
// exclude them. It returns true when tracks were added. Callers must hold mu.
func (r *Router) addPublisherLocked(subscriberID, publisherID string) bool {
	// addSlotLocked checks the publisher guard for every slot it creates.
	pc, ok := r.pubPeers[subscriberID]
	if !ok {
		return false // no connection yet; EnsurePublishers syncs on attach
	}
	tracks, ok := r.pubTracks[subscriberID]
	if !ok {
		tracks = make(map[string]*pubTrack)
		r.pubTracks[subscriberID] = tracks
	}
	t, existed := tracks[publisherID]
	if !existed {
		t = &pubTrack{audio: make(map[string]*pubSlot), video: make(map[string]*pubSlot)}
		tracks[publisherID] = t
	}

	changed := false
	for _, slot := range r.publisherSlotsLocked(publisherID) {
		if r.addSlotLocked(pc, subscriberID, publisherID, t, slot) {
			changed = true
		}
	}
	if !existed && !changed {
		// Track creation failed outright; do not leave an empty pair behind.
		delete(tracks, publisherID)
		if len(tracks) == 0 {
			delete(r.pubTracks, subscriberID)
		}
	}
	return changed
}

// removePublisherLocked tears down every (subscriber, publisher) output
// track. It returns true when tracks were removed. Callers must hold mu.
func (r *Router) removePublisherLocked(subscriberID, publisherID string) bool {
	tracks, ok := r.pubTracks[subscriberID]
	if !ok {
		return false
	}
	t, exists := tracks[publisherID]
	if !exists {
		return false
	}
	pc := r.pubPeers[subscriberID]
	for _, set := range []map[string]*pubSlot{t.audio, t.video} {
		for slot := range set {
			r.removeSlotLocked(pc, t, slot)
		}
	}
	delete(tracks, publisherID)
	if len(tracks) == 0 {
		delete(r.pubTracks, subscriberID)
	}
	r.logger.Debug("router: publisher track removed",
		zap.String("subscriber_id", subscriberID),
		zap.String("publisher_id", publisherID),
	)
	return true
}

// SetTrackSlots records which slot each of a publisher's inbound tracks
// occupies. slots is keyed by MSID track ID (as it appears in the client's
// SDP offer) and REPLACES any previous declaration; an unlisted track takes
// its kind's default slot. Extra output tracks are created for — or removed
// from — every subscriber of the publisher, and those subscribers are
// renegotiated. Unknown slot names are rejected: an inbound track the router
// cannot place is dropped rather than merged into another slot (70).
func (r *Router) SetTrackSlots(publisherID string, slots map[string]string) {
	r.setTrackSlots(publisherID, slots, nil)
}

// SetNativeTrackSlots is SetTrackSlots for the publisher's native media peer
// pc, limited to the screen and screenaudio slots, and a no-op unless pc is
// the attached native peer. Declaring a slot on either peer drops the other
// peer's declaration of it, so the newest declared track takes over the slot
// (see claimSlotFrom) and the publication is unchanged. It wakes pc's track
// readers, so a track that lost its slot resumes without a new OnTrack.
func (r *Router) SetNativeTrackSlots(publisherID string, pc *PeerConnectionWrapper, slots map[string]string) {
	r.setTrackSlots(publisherID, slots, pc)
}

func (r *Router) setTrackSlots(publisherID string, slots map[string]string, nativePC *PeerConnectionWrapper) {
	native := nativePC != nil
	r.mu.Lock()
	if native {
		current := r.nativePeers[publisherID]
		if current.pc != nativePC {
			r.mu.Unlock()
			return
		}
		close(current.wake)
		current.wake = make(chan struct{})
		r.nativePeers[publisherID] = current
	}
	r.wakeTrackReadersLocked(publisherID)
	before := r.publisherSlotsLocked(publisherID)
	previousRecordingSlot := r.recordingVideoSlotLocked(publisherID)

	declared := make(map[string]string, len(slots))
	for trackID, slot := range slots {
		if _, ok := slotKinds[slot]; !ok || native && !nativeSlot(slot) {
			r.logger.Warn("router: ignoring unknown track slot",
				zap.String("publisher_id", publisherID),
				zap.String("track_id", trackID),
				zap.String("slot", slot),
				zap.Bool("native", native),
			)
			continue
		}
		declared[trackID] = slot
	}
	own, other := r.trackSlots, r.nativeSlots
	if native {
		own, other = r.nativeSlots, r.trackSlots
	}
	if len(declared) == 0 {
		delete(own, publisherID)
	} else {
		own[publisherID] = declared
	}
	for trackID, slot := range other[publisherID] {
		for _, claimed := range declared {
			if claimed == slot {
				delete(other[publisherID], trackID)
			}
		}
	}
	if len(other[publisherID]) == 0 {
		delete(other, publisherID)
	}
	after := r.publisherSlotsLocked(publisherID)

	added, _ := slotDiff(before, after)
	renegotiate := make(map[string]bool)
	if len(added) > 0 {
		for sub, tracks := range r.pubTracks {
			t, ok := tracks[publisherID]
			if !ok {
				continue
			}
			pc := r.pubPeers[sub]
			for _, slot := range added {
				if pc != nil && r.addSlotLocked(pc, sub, publisherID, t, slot) {
					renegotiate[sub] = true
				}
			}
			// Keep silent output bindings until membership/visibility ends.
			// Repeated publish/stop cycles reuse the same transceivers.
		}
	}
	hook := r.onRenegotiate
	nextRecordingSlot := r.recordingVideoSlotLocked(publisherID)
	tapID := r.senderVideoTapID(publisherID)
	refreshRecording := previousRecordingSlot != nextRecordingSlot && tapID != ""
	recordingRID := r.preferredRIDLocked(tapID, publisherID, nextRecordingSlot)
	r.mu.Unlock()
	if refreshRecording {
		r.requestKeyframe(publisherID, nextRecordingSlot, recordingRID, keyframeRecordingSource)
	}

	if hook != nil {
		for sub := range renegotiate {
			hook(sub)
		}
	}
}

// slotDiff reports the slots present in after but not before, and vice versa.
func slotDiff(before, after []string) (added, removed []string) {
	had := make(map[string]bool, len(before))
	for _, slot := range before {
		had[slot] = true
	}
	has := make(map[string]bool, len(after))
	for _, slot := range after {
		has[slot] = true
		if !had[slot] {
			added = append(added, slot)
		}
	}
	for _, slot := range before {
		if !has[slot] {
			removed = append(removed, slot)
		}
	}
	return added, removed
}

// slotFor resolves the slot an inbound track occupies from the publisher's
// declaration, falling back to the kind's default slot. A declaration naming
// a slot of the wrong media kind is ignored.
func (r *Router) slotFor(clientID, trackID string, kind webrtc.RTPCodecType) string {
	r.mu.RLock()
	slot := r.trackSlots[clientID][trackID]
	r.mu.RUnlock()
	if k, ok := slotKinds[slot]; ok && k == kind {
		return slot
	}
	return defaultSlot(kind)
}

// claimSlot binds an inbound track to one of a publisher's slots for the
// lifetime of its read loop. A slot carries exactly one source: a second
// track claiming a live slot is refused, so an unexpected extra track is
// dropped instead of being interleaved into the first track's output stream
// (70). key is the slot for audio and slot+RID for video, whose simulcast
// layers are separate inbound tracks of the same slot.
type slotClaim struct {
	live    *atomic.Bool
	token   uint64
	trackID string
	gop     *gopCache // video reader's cache; set on the reader's own copy
	// native is the publisher's native media peer when the track arrived on
	// it (nil: the browser peer). It receives the source's PLI/FIR.
	native *PeerConnectionWrapper
}

func (r *Router) claimSlot(clientID, key string, trackIDs ...string) (uint64, bool) {
	trackID := ""
	if len(trackIDs) > 0 {
		trackID = trackIDs[0]
	}
	return r.claimSlotFrom(clientID, key, trackID, nil)
}

// claimSlotFrom is claimSlot for a track of the browser peer (native nil) or
// of the publisher's native media peer. Each peer's declarations judge its
// own tracks.
func (r *Router) claimSlotFrom(clientID, key, trackID string, native *PeerConnectionWrapper) (uint64, bool) {
	r.mu.Lock()
	defer r.mu.Unlock()
	claims, ok := r.slotClaims[clientID]
	if !ok {
		claims = make(map[string]slotClaim)
		r.slotClaims[clientID] = claims
	}
	if previous, taken := claims[key]; taken {
		// The accepted declaration can replace a stopped screen/camera before
		// its old reader wakes and releases the slot. Duplicate live tracks
		// remain forbidden, and an undeclared track cannot steal the slot.
		slot, _, _ := strings.Cut(key, slotSep)
		declared, previousDeclared := r.trackSlots[clientID], r.trackSlots[clientID]
		if native != nil {
			declared = r.nativeSlots[clientID]
		}
		if previous.native != nil {
			previousDeclared = r.nativeSlots[clientID]
		}
		if previous.trackID == "" || trackID == "" || previousDeclared[previous.trackID] != "" || declared[trackID] != slot {
			return 0, false
		}
	}
	if previous := claims[key]; previous.live != nil {
		previous.live.Store(false)
	}
	r.slotEpoch++
	live := new(atomic.Bool)
	live.Store(true)
	claims[key] = slotClaim{token: r.slotEpoch, trackID: trackID, live: live, native: native}
	r.retireOtherPeerSlotLocked(clientID, key, native)
	return r.slotEpoch, true
}

// retireOtherPeerSlotLocked ends every claim of the OTHER peer on the slot
// of keep (any simulcast layer) whose track its peer no longer declares, and
// drops those layers' source registrations: a native "" layer otherwise
// leaves superseded browser f/h/q layers dispatching. Callers hold mu.
func (r *Router) retireOtherPeerSlotLocked(publisherID, keep string, native *PeerConnectionWrapper) {
	slot, _, _ := strings.Cut(keep, slotSep)
	for key, claim := range r.slotClaims[publisherID] {
		claimSlot, rid, video := strings.Cut(key, slotSep)
		if key == keep || claimSlot != slot || (claim.native == nil) == (native == nil) {
			continue
		}
		declared := r.trackSlots[publisherID]
		if claim.native != nil {
			declared = r.nativeSlots[publisherID]
		}
		if declared[claim.trackID] != "" {
			continue
		}
		if claim.live != nil {
			claim.live.Store(false)
		}
		delete(r.slotClaims[publisherID], key)
		if !video {
			continue
		}
		if sources := r.videoSources[publisherID][slot]; sources != nil {
			r.forgetKeyframeSourceLocked(sources[rid])
			delete(sources, rid)
			if len(sources) == 0 {
				delete(r.videoSources[publisherID], slot)
			}
		}
		delete(r.videoSeen[videoSourceRef{publisherID, slot}], rid)
		ingress := videoIngressKey{publisherID, slot, rid}
		delete(r.videoIngress, ingress)
		if cache := r.gopCaches[ingress]; cache != nil {
			cache.invalidate()
			delete(r.gopCaches, ingress)
		}
	}
}

// nativeSlot reports whether the native media peer may publish slot.
func nativeSlot(slot string) bool { return slot == SlotScreen || slot == SlotScreenAudio }

// rtcpWriterLocked returns the RTCP destination of a publisher's source layer:
// the native media peer while it holds the layer's claim, else the browser
// peer. Callers hold mu.
func (r *Router) rtcpWriterLocked(publisherID, slot, rid string) RTCPWriter {
	if claim := r.slotClaims[publisherID][slot+slotSep+rid]; claim.native != nil {
		return claim.native
	}
	return r.rtcpWriters[publisherID]
}

// publisherPeerLocked returns the peer carrying a publisher's video slot (see
// rtcpWriterLocked), for transport diagnostics. Callers hold mu.
func (r *Router) publisherPeerLocked(publisherID, slot string) *PeerConnectionWrapper {
	for key, claim := range r.slotClaims[publisherID] {
		if claim.native != nil && strings.HasPrefix(key, slot+slotSep) {
			return claim.native
		}
	}
	return r.pubPeers[publisherID]
}

// AttachNativePeer routes the tracks of publisherID's native media peer as
// the publisher's own: same slots, publications, permissions and media
// validation as browser-peer tracks. Only tracks declared through
// SetNativeTrackSlots (screen, screenaudio) are read. pc is never a
// subscriber: it gets no output tracks and no renegotiation. owner is the
// browser peer pc belongs to (see Voice.closeNativeOwnedBy).
func (r *Router) AttachNativePeer(publisherID string, pc, owner *PeerConnectionWrapper) {
	r.mu.Lock()
	if previous := r.nativePeers[publisherID]; previous.wake != nil {
		close(previous.wake)
	}
	if r.nativePeers == nil {
		r.nativePeers = make(map[string]nativePeer)
	}
	r.nativePeers[publisherID] = nativePeer{pc: pc, owner: owner, wake: make(chan struct{})}
	delete(r.nativeSlots, publisherID)
	r.mu.Unlock()
	pc.OnTrack(func(remote *webrtc.TrackRemote, receiver *webrtc.RTPReceiver) {
		go r.readSourceTiming(publisherID, remote, receiver)
		go r.nativeTrackLoop(publisherID, pc, remote)
	})
}

// nativeTrackLoop reads one native track whenever it is declared and holds
// its slot. Pion reports a reused receiver only once, so a track that loses
// its slot (or is not declared yet) waits for the next native declaration
// instead of ending, and resumes on the same receiver.
func (r *Router) nativeTrackLoop(publisherID string, pc *PeerConnectionWrapper, remote *webrtc.TrackRemote) {
	for {
		r.mu.RLock()
		current := r.nativePeers[publisherID]
		slot := r.nativeSlots[publisherID][remote.ID()]
		r.mu.RUnlock()
		if current.pc != pc {
			return
		}
		switch {
		case !nativeSlot(slot) || slotKinds[slot] != remote.Kind():
			r.logger.Warn("router: native track not declared as screen or screenaudio",
				zap.String("client_id", publisherID),
				zap.String("track_id", remote.ID()),
				zap.String("kind", remote.Kind().String()),
			)
		case remote.Kind() == webrtc.RTPCodecTypeAudio:
			r.readLoop(publisherID, slot, remote, 0, pc)
		default:
			r.readVideoLoop(publisherID, slot, remote, pc)
		}
		select {
		case <-current.wake:
		case <-pc.Done():
			return
		}
	}
}

// browserTrackLoop reads one browser-peer track. Like nativeTrackLoop it
// survives losing its slot: the browser keeps one transceiver per source and
// reuses it with replaceTrack, and Pion reports a reused receiver only once.
// After its reader ends, the track waits for the publisher's next slot
// declaration and resumes only while explicitly declared (so an undeclared
// track cannot take a default slot later), until pc closes or is replaced.
func (r *Router) browserTrackLoop(clientID string, pc *PeerConnectionWrapper, remote *webrtc.TrackRemote, extID uint8) {
	for first := true; ; first = false {
		r.mu.Lock()
		if r.pubPeers[clientID] != pc {
			// Detached or rebuilt: the new peer reads. A claim this stale
			// reader made after the peer check has been released now, so wake
			// the replacement's readers it may have refused.
			r.wakeTrackReadersLocked(clientID)
			r.mu.Unlock()
			return
		}
		if r.trackWake == nil {
			r.trackWake = make(map[string]chan struct{})
		}
		wake := r.trackWake[clientID]
		if wake == nil {
			wake = make(chan struct{})
			r.trackWake[clientID] = wake
		}
		slot, ok := r.browserSlotLocked(clientID, remote.ID(), remote.Kind(), first)
		r.mu.Unlock()
		if ok {
			if remote.Kind() == webrtc.RTPCodecTypeAudio {
				r.ReadLoop(clientID, slot, remote, extID)
			} else {
				r.ReadVideoLoop(clientID, slot, remote)
			}
		}
		select {
		case <-wake:
		case <-pc.Done():
			return
		}
	}
}

// browserSlotLocked resolves the slot a browser track reads into. Only its
// first read may fall back to the kind's default slot: a resumed track needs
// an explicit declaration, or a screen-audio track whose declaration a native
// share dropped would land in the mic slot. Callers hold mu.
func (r *Router) browserSlotLocked(clientID, trackID string, kind webrtc.RTPCodecType, first bool) (string, bool) {
	slot := r.trackSlots[clientID][trackID]
	if k, ok := slotKinds[slot]; ok && k == kind {
		return slot, true
	}
	return defaultSlot(kind), first
}

// wakeTrackReadersLocked wakes publisherID's waiting browser track readers.
// Callers hold mu.
func (r *Router) wakeTrackReadersLocked(publisherID string) {
	if wake := r.trackWake[publisherID]; wake != nil {
		close(wake)
		delete(r.trackWake, publisherID)
	}
}

// DetachNativePeer forgets pc as publisherID's native media peer: its slot
// declarations end and its readers stop. A stale pc is a no-op, so it cannot
// detach a replacement. The caller closes pc.
func (r *Router) DetachNativePeer(publisherID string, pc *PeerConnectionWrapper) {
	r.mu.Lock()
	defer r.mu.Unlock()
	current := r.nativePeers[publisherID]
	if current.pc != pc {
		return
	}
	close(current.wake)
	delete(r.nativePeers, publisherID)
	delete(r.nativeSlots, publisherID)
	for _, claim := range r.slotClaims[publisherID] {
		if claim.native == pc && claim.live != nil {
			claim.live.Store(false)
		}
	}
}

// nativePeerOf returns publisherID's attached native media peer, if any.
func (r *Router) nativePeerOf(publisherID string) nativePeer {
	r.mu.RLock()
	defer r.mu.RUnlock()
	return r.nativePeers[publisherID]
}

type nativePeer struct {
	pc, owner *PeerConnectionWrapper
	// wake is closed (and replaced) on every native declaration and on
	// detach, waking track readers waiting to resume.
	wake chan struct{}
}

func (r *Router) ownsSlot(clientID, key string, token uint64) bool {
	r.mu.RLock()
	defer r.mu.RUnlock()
	return r.slotClaims[clientID][key].token == token
}

func inboundTrackID(track any) string {
	if identified, ok := track.(interface{ ID() string }); ok {
		return identified.ID()
	}
	return ""
}

// releaseSlot frees a claim made by claimSlot. The token stops a read loop
// that outlived a peer rebuild from releasing the claim of the track that
// replaced it.
func (r *Router) releaseSlot(clientID, key string, token uint64) {
	r.mu.Lock()
	defer r.mu.Unlock()
	claims, ok := r.slotClaims[clientID]
	if !ok || claims[key].token != token {
		return
	}
	if claims[key].live != nil {
		claims[key].live.Store(false)
	}
	delete(claims, key)
	if len(claims) == 0 {
		delete(r.slotClaims, clientID)
	}
}
