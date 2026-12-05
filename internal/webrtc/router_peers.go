package webrtc

import (
	"time"

	"github.com/pion/webrtc/v4"
	"go.uber.org/zap"
)

// EnsurePublishers creates all missing publisher tracks between clientID and
// the other members of its channel (plus the echo channel's self pair), restores
// its outgoing whisper tracks, and
// asks current video consumers' publishers for a keyframe. A channel member
// without an active watch must not disturb the shared encoding.
// It is called when a peer connection attaches (the initial SDP answer then
// already contains all tracks).
func (r *Router) EnsurePublishers(clientID string) {
	r.mu.Lock()
	channelID, ok := r.clientChan[clientID]
	if !ok {
		r.mu.Unlock()
		return
	}
	renegotiate := make(map[string]bool)
	for other := range r.members[channelID] {
		if other == clientID {
			continue
		}
		if r.addPublisherLocked(clientID, other) {
			renegotiate[clientID] = true
		}
		if r.addPublisherLocked(other, clientID) {
			renegotiate[other] = true
		}
	}
	// Echo channel (15): the self pair dies with the old peer connection, so a
	// rebuild has to recreate it or the client stops hearing itself.
	if channelID == r.echoChannel && r.echoChannel != 0 {
		if r.addPublisherLocked(clientID, clientID) {
			renegotiate[clientID] = true
		}
	}
	if cfg := r.whispers[clientID]; cfg != nil && cfg.active {
		for sub := range r.whisperTargetsLocked(clientID, cfg) {
			if r.addPublisherLocked(sub, clientID) {
				if r.whisperPairs[clientID] == nil {
					r.whisperPairs[clientID] = make(map[string]bool)
				}
				r.whisperPairs[clientID][sub] = true
				renegotiate[sub] = true
			}
		}
	}
	keyframeTargets := r.videoStartupPublishersLocked(channelID, clientID)
	pref := r.layerPrefLocked(clientID)
	hook := r.onRenegotiate
	r.mu.Unlock()

	for _, ref := range keyframeTargets {
		r.requestKeyframe(ref.publisher, ref.slot, pref, keyframeConsumerStart)
	}
	if hook != nil {
		for sub := range renegotiate {
			hook(sub)
		}
	}
}

// SetWhisper replaces the whisper configuration for clientID. Activating a
// whisper creates publisher tracks towards targets that have no track for
// this publisher yet (typically targets outside the client's channel) and
// schedules renegotiation with them; deactivating or replacing the
// configuration tears down the whisper-created tracks again, unless channel
// membership also justifies them.
func (r *Router) SetWhisper(clientID string, clients []string, channels []int64, active bool) {
	cfg := &whisperConfig{
		active:   active,
		clients:  make(map[string]bool, len(clients)),
		channels: make(map[int64]bool, len(channels)),
	}
	for _, c := range clients {
		cfg.clients[c] = true
	}
	for _, ch := range channels {
		cfg.channels[ch] = true
	}

	r.mu.Lock()
	r.beginDeferredTrackRemovalsLocked()
	old := r.whispers[clientID]
	r.whispers[clientID] = cfg
	r.refreshWhisperScopesLocked()

	renegotiate := make(map[string]bool)
	if cfg.active {
		for sub := range r.whisperTargetsLocked(clientID, cfg) {
			if r.addPublisherLocked(sub, clientID) {
				if r.whisperPairs[clientID] == nil {
					r.whisperPairs[clientID] = make(map[string]bool)
				}
				r.whisperPairs[clientID][sub] = true
				renegotiate[sub] = true
			}
		}
	}
	if old != nil && old.active {
		var keep map[string]bool
		if cfg.active {
			keep = r.whisperTargetsLocked(clientID, cfg)
		}
		for sub := range r.whisperTargetsLocked(clientID, old) {
			if keep[sub] || !r.whisperPairs[clientID][sub] {
				continue
			}
			delete(r.whisperPairs[clientID], sub)
			// Keep pairs that channel membership also justifies.
			if chSub, ok1 := r.clientChan[sub]; ok1 {
				if chPub, ok2 := r.clientChan[clientID]; ok2 && chSub == chPub {
					continue
				}
			}
			if r.removePublisherLocked(sub, clientID) {
				renegotiate[sub] = true
			}
		}
		if len(r.whisperPairs[clientID]) == 0 {
			delete(r.whisperPairs, clientID)
		}
	}
	hook := r.onRenegotiate
	r.unlockFlushingTrackRemovals()

	if hook != nil {
		for sub := range renegotiate {
			hook(sub)
		}
	}

	r.logger.Debug("router: whisper set",
		zap.String("client_id", clientID),
		zap.Bool("active", active),
		zap.Int("clients", len(clients)),
		zap.Int("channels", len(channels)),
	)
}

// WhisperTargets returns the client IDs an ACTIVE whisper by clientID reaches
// right now (nil when the client is not whispering). The control server needs
// it to tell the RECEIVING side that a transmission was a whisper and who sent
// it — a whisper is otherwise indistinguishable from ordinary channel audio
// once it leaves the router (32/33).
func (r *Router) WhisperTargets(clientID string) []string {
	r.mu.RLock()
	defer r.mu.RUnlock()
	cfg, ok := r.whispers[clientID]
	if !ok || !cfg.active {
		return nil
	}
	targets := r.whisperTargetsLocked(clientID, cfg)
	if len(targets) == 0 {
		return nil
	}
	out := make([]string, 0, len(targets))
	for id := range targets {
		out = append(out, id)
	}
	return out
}

// whisperTargetsLocked computes the subscriber IDs a whisper configuration
// targets (listed clients plus members of the listed channels), excluding
// the whisperer itself. Callers must hold at least a read lock.
func (r *Router) whisperTargetsLocked(clientID string, cfg *whisperConfig) map[string]bool {
	out := make(map[string]bool)
	if r.inEchoLocked(clientID) {
		return out
	}
	for c := range cfg.clients {
		if !r.inEchoLocked(c) {
			out[c] = true
		}
	}
	for ch := range cfg.channels {
		if r.echoChannel != 0 && ch == r.echoChannel {
			continue
		}
		for c := range r.members[ch] {
			out[c] = true
		}
	}
	delete(out, clientID)
	return out
}

// AddOutput registers the audio output track for clientID (recorder taps
// only; per-publisher audio uses pubTracks).
func (r *Router) AddOutput(clientID string, w TrackWriter) {
	r.mu.Lock()
	defer r.mu.Unlock()
	r.outputs[clientID] = w
}

// AttachPeer prepares a peer connection for routing: it registers the
// wrapper for per-publisher track management and hooks OnTrack to start read
// loops for incoming tracks. No output tracks are created here — they are
// created per publisher via EnsurePublishers before the SDP answer, and via
// membership changes afterwards (each triggering renegotiation).
func (r *Router) AttachPeer(clientID string, pc *PeerConnectionWrapper) error {
	r.mu.Lock()
	r.pubPeers[clientID] = pc
	r.rtcpWriters[clientID] = pc
	r.mu.Unlock()
	pc.videoStartupMu.Lock()
	pc.videoStartupHandler = func() time.Duration { return r.flushWatchStartup(clientID, pc) }
	pc.videoStartupMu.Unlock()
	if pc.pc != nil && pc.pc.ConnectionState() == webrtc.PeerConnectionStateConnected {
		pc.notifyVideoStartup()
	}

	pc.OnTrack(func(remote *webrtc.TrackRemote, receiver *webrtc.RTPReceiver) {
		// Publisher SRs carry the capture-time mapping forwarded to receivers.
		go r.readSourceTiming(clientID, remote, receiver)
		switch remote.Kind() {
		case webrtc.RTPCodecTypeAudio, webrtc.RTPCodecTypeVideo:
			go r.browserTrackLoop(clientID, pc, remote, audioLevelExtID(receiver))
		default:
			r.logger.Debug("router: ignoring unknown track kind",
				zap.String("client_id", clientID),
				zap.String("kind", remote.Kind().String()),
			)
		}
	})

	r.logger.Debug("router: peer attached", zap.String("client_id", clientID))
	return nil
}

// DetachPeer removes all router state for clientID: its wrapper, publisher
// tracks in both directions, tap outputs, RTCP writer, video sources, layer
// preference, whisper configuration, and channel membership.
func (r *Router) DetachPeer(clientID string) {
	r.detachPeer(clientID, true, nil)
}

// DetachPeerKeepChannel is DetachPeer without the channel leave, for peer
// rebuilds (re-offer / ICE restart). Channel membership belongs to the control
// server: leaving and re-joining it here would silently undo a move that lands
// during the rebuild, leaving the router routing the client to the audio of
// the channel it just left (59). The client's slot declarations also survive,
// because they describe the offer that triggers the rebuild (70).
// Confirmed whisper intent and receive quality belong to the voice session,
// not its transport: dropping whisper intent would broadcast private audio.
// Track creation and each packet still pass the current authorization guards.
func (r *Router) DetachPeerKeepChannel(clientID string) {
	r.detachPeer(clientID, false, nil)
}

// detachPeerKeepChannelIf is DetachPeerKeepChannel only while w is still the
// attached peer, so a stale caller cannot detach its replacement.
func (r *Router) detachPeerKeepChannelIf(clientID string, w *PeerConnectionWrapper) {
	r.detachPeer(clientID, false, w)
}

// detachPeer implements DetachPeer / DetachPeerKeepChannel. A non-nil only
// limits it to that attached peer.
func (r *Router) detachPeer(clientID string, leaveChannel bool, only *PeerConnectionWrapper) {
	r.mu.Lock()
	if only != nil && r.pubPeers[clientID] != only {
		r.mu.Unlock()
		return
	}
	r.sourceTiming.forgetPublisher(clientID) // leaf lock
	r.beginDeferredTrackRemovalsLocked()
	r.invalidateVideoLocked(clientID)
	r.forgetVoiceFanoutLocked(clientID)
	delete(r.pubPeers, clientID)
	delete(r.outputs, clientID)
	delete(r.videoOutputs, clientID)
	delete(r.rtcpWriters, clientID)
	if leaveChannel {
		delete(r.whispers, clientID)
		r.refreshWhisperScopesLocked()
		delete(r.layerPrefs, clientID)
		r.previewMu.Lock()
		delete(r.previewBudgets, clientID)
		r.previewMu.Unlock()
	}
	delete(r.whisperPairs, clientID)
	for pub, subs := range r.whisperPairs {
		delete(subs, clientID)
		if len(subs) == 0 {
			delete(r.whisperPairs, pub)
		}
	}
	departed := r.videoSources[clientID]
	delete(r.videoSources, clientID)
	for _, layers := range departed {
		for _, ssrc := range layers {
			r.forgetKeyframeSourceLocked(ssrc)
		}
	}
	for ref := range r.videoCodecs {
		if ref.publisher == clientID {
			delete(r.videoCodecs, ref)
		}
	}
	for ref := range r.videoSeen {
		if ref.publisher == clientID {
			delete(r.videoSeen, ref)
		}
	}
	// The inbound tracks die with the peer connection, so their slots are
	// free again even if the read loops have not noticed yet.
	for _, claim := range r.slotClaims[clientID] {
		if claim.live != nil {
			claim.live.Store(false)
		}
	}
	delete(r.slotClaims, clientID)
	r.wakeTrackReadersLocked(clientID)
	for key := range r.audioIngress {
		if key.publisher == clientID {
			delete(r.audioIngress, key)
		}
	}
	for key := range r.videoIngress {
		if key.publisher == clientID {
			delete(r.videoIngress, key)
		}
	}
	for key, cache := range r.gopCaches {
		if key.publisher == clientID {
			cache.invalidate()
			delete(r.gopCaches, key)
		}
	}
	if leaveChannel {
		delete(r.trackSlots, clientID)
	}
	// Remove pairs where clientID is the subscriber.
	delete(r.pubTracks, clientID)
	// Remove pairs where clientID is the publisher.
	renegotiate := make(map[string]bool)
	for sub, tracks := range r.pubTracks {
		if _, ok := tracks[clientID]; ok {
			renegotiate[sub] = true
			r.removePublisherLocked(sub, clientID)
		}
	}
	channelID, ok := r.clientChan[clientID]
	hook := r.onRenegotiate
	removals := r.endDeferredTrackRemovalsLocked()
	r.mu.Unlock()
	flushTrackRemovals(removals)

	if hook != nil {
		for sub := range renegotiate {
			hook(sub)
		}
	}
	if ok && leaveChannel {
		r.LeaveChannel(channelID, clientID)
	}
	if leaveChannel {
		r.mu.Lock()
		r.videoBudgetMu.Lock()
		delete(r.videoBudgets, clientID)
		r.videoBudgetMu.Unlock()
		r.mu.Unlock()
	}
}
