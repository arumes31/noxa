package webrtc

import (
	"time"

	"github.com/pion/rtp"
	"github.com/pion/sdp/v3"
	"github.com/pion/webrtc/v4"
	"go.uber.org/zap"

	"noxa/internal/safecast"
)

// ForwardRTP fans pkt out to the appropriate subscribers of senderID: the
// whisper targets when the sender is whispering, otherwise the other members
// of the sender's current channel. Each subscriber receives the packet on its
// dedicated (publisher, slot) track; a packet whose slot has no output track
// is dropped rather than written somewhere else (70). Taps (e.g. recorders)
// receive it on their single output track. In the echo channel, only the
// sender receives its own audio. It returns the number of successful writes.
//
// pkt is passed to every writer unchanged and uncloned (see TrackWriter's
// aliasing contract). The two slices built here — targetSubscribersLocked's
// result and the writers slice — are the only remaining per-packet
// allocations on the audio hot path (436).
func (r *Router) ForwardRTP(senderID, slot string, pkt *rtp.Packet) int {
	guard, writers := r.voiceFanoutFor(senderID, slot)
	return r.forwardVoice(senderID, pkt, guard, writers)
}

// voiceFanoutLocked selects the outputs of one voice packet. Callers hold at
// least a read lock.
func (r *Router) voiceFanoutLocked(senderID, slot string) (MediaGuard, []mediaOutput) {
	guard := r.mediaGuard
	subs := r.targetSubscribersLocked(senderID, slot)
	writers := make([]mediaOutput, 0, len(subs)+1)
	for _, sub := range subs {
		if tracks, ok := r.pubTracks[sub]; ok {
			if t, ok := tracks[senderID]; ok {
				if s, ok := t.audio[slot]; ok {
					writers = append(writers, r.mediaOutputLocked(senderID, sub, slot, false, s))
				}
			}
		}
	}
	// Taps receive everything from the channel, but they have a single audio
	// output track: only the microphone slot may ride it, or the recording
	// would be two sources muxed into one SSRC (70).
	{
		tapID := r.senderTapID(senderID)
		if w, ok := r.outputs[tapID]; ok {
			_, scoped := w.(ScopedTrackWriter)
			if slot == SlotMic || scoped {
				writers = append(writers, r.mediaOutputLocked(senderID, tapID, slot, true, w))
			}
		}
	}
	return guard, writers
}

func (r *Router) forwardVoice(senderID string, pkt *rtp.Packet, guard MediaGuard, writers []mediaOutput) int {
	sent := 0
	for _, w := range writers {
		if scoped, ok := w.writer.(ScopedTrackWriter); ok {
			commit := r.mediaCommit(w.delivery, guard, 0)
			_ = commit(func() error {
				err := scoped.WriteMedia(pkt, w.delivery, commit)
				if err == nil {
					sent++
				}
				return err
			})
			continue
		}
		if slot, ok := w.writer.(*pubSlot); ok && slot.egress != nil {
			if queued, err := slot.enqueueMedia(pkt, mediaTicket{delivery: w.delivery, guard: guard, router: r}); queued && err == nil {
				sent++
			}
			continue
		}
		written := false
		write := func() error {
			err := w.writer.WriteRTP(pkt)
			written = err == nil
			return err
		}
		err := r.mediaCommit(w.delivery, guard, 0)(write)
		if err != nil {
			r.logger.Debug("router: dropping output with write error",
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
		r.notifyForward("audio", sent)
	}
	return sent
}

// notifyForward invokes the forward observer, if any.
func (r *Router) notifyForward(media string, n int) {
	if obs := r.voiceHandlers().onForward; obs != nil {
		obs(media, n)
	}
}

// senderTapID returns the tap clientID that records a given channel, or ""
// when none is registered. Callers must hold at least a read lock.
func (r *Router) senderTapID(senderID string) string {
	channelID, ok := r.clientChan[senderID]
	if !ok {
		return ""
	}
	for tapID := range r.outputs {
		if r.clientChan[tapID] == channelID {
			return tapID
		}
	}
	return ""
}

// targetSubscribersLocked computes the subscriber IDs that should receive
// senderID's media right now (whisper targets or other channel members, or
// only the sender in echo). Callers must hold at least a read lock.
func (r *Router) targetSubscribersLocked(senderID, slot string) []string {
	out := make([]string, 0, 8)
	if r.inEchoLocked(senderID) {
		return append(out, senderID)
	}

	if cfg, ok := r.whispers[senderID]; slot == SlotMic && ok && cfg.active {
		for clientID := range r.whisperTargetsLocked(senderID, cfg) {
			out = append(out, clientID)
		}
		return out
	}

	channelID, ok := r.clientChan[senderID]
	if !ok {
		return out
	}
	for clientID := range r.members[channelID] {
		if clientID == senderID {
			continue
		}
		out = append(out, clientID)
	}
	return out
}

// ReadLoop reads RTP packets from an incoming audio track until the track
// ends or errors, feeding the VAD and forwarding each packet on the given
// slot. extID is the negotiated ssrc-audio-level header extension ID, or 0
// when the extension was not negotiated (VAD disabled).
func (r *Router) ReadLoop(clientID, slot string, track TrackReader, extID uint8) {
	r.readLoop(clientID, slot, track, extID, nil)
}

// readLoop is ReadLoop for a track of the browser peer (native nil) or of
// clientID's native media peer.
func (r *Router) readLoop(clientID, slot string, track TrackReader, extID uint8, native *PeerConnectionWrapper) {
	token, claimed := r.claimSlotFrom(clientID, slot, inboundTrackID(track), native)
	if !claimed {
		r.logger.Warn("router: dropping audio track, slot already in use",
			zap.String("client_id", clientID),
			zap.String("slot", slot),
		)
		return
	}
	defer r.releaseSlot(clientID, slot, token)
	ingress := r.startAudioIngress(clientID, slot, token)
	defer r.stopAudioIngress(clientID, slot, ingress)

	if slot != SlotMic {
		// Screen audio must not drive the microphone speaking indicator.
		extID = 0
	}

	v := &vad{}
	announcedSpeaking := false
	// Every claim replacement, release and peer detach clears live, so the
	// per-packet ownership check needs no router lock.
	live := r.slotLive(clientID, slot, token)

	for {
		pkt, _, err := track.ReadRTP()
		if err != nil || (live != nil && !live.Load()) || (live == nil && !r.ownsSlot(clientID, slot, token)) {
			break
		}
		ingress.observe(pkt, time.Now())

		// RTP level metadata is optional and supplied by the publisher. It
		// must never decide whether authorization is checked. Recheck each
		// packet so live tracks observe permission changes as well.
		allowed := r.allowTalk(clientID)
		if !allowed {
			r.mu.RLock()
			allowed = r.isMusicChannelLocked(clientID)
			r.mu.RUnlock()
		}
		if !allowed {
			if announcedSpeaking {
				r.speak(clientID, false)
				announcedSpeaking = false
			}
			continue
		}

		if extID != 0 {
			if level, ok := audioLevel(pkt, extID); ok {
				speaking, _ := v.Update(level, time.Now())
				if speaking != announcedSpeaking {
					r.speak(clientID, speaking)
					announcedSpeaking = speaking
				}
			}
		}

		r.ForwardRTP(clientID, slot, pkt)
	}

	// Track ended: make sure the client does not stay marked as speaking.
	if announcedSpeaking {
		r.speak(clientID, false)
	}
}

// allowTalk evaluates the talk gate for clientID, defaulting to allowed.
func (r *Router) allowTalk(clientID string) bool {
	gate := r.voiceHandlers().canTalk
	if gate == nil {
		return true
	}
	return gate(clientID)
}

// speak reports a speaking-state transition, if a callback is registered.
func (r *Router) speak(clientID string, speaking bool) {
	if cb := r.voiceHandlers().onSpeaking; cb != nil {
		cb(clientID, speaking)
	}
}

// audioLevelExtID extracts the negotiated ssrc-audio-level header extension
// ID from the receiver parameters, or 0 when the extension was not
// negotiated.
func audioLevelExtID(receiver *webrtc.RTPReceiver) uint8 {
	return audioLevelExtIDFromExtensions(receiver.GetParameters().HeaderExtensions)
}

func audioLevelExtIDFromExtensions(extensions []webrtc.RTPHeaderExtensionParameter) uint8 {
	for _, ext := range extensions {
		if ext.URI == sdp.AudioLevelURI {
			id, err := safecast.IntToUint8(ext.ID)
			if err == nil && id != 0 {
				return id
			}
		}
	}
	return 0
}

// audioLevel extracts the audio level (0 = loudest, 127 = silence) from the
// ssrc-audio-level header extension of pkt.
func audioLevel(pkt *rtp.Packet, extID uint8) (byte, bool) {
	ext := pkt.GetExtension(extID)
	if len(ext) == 0 {
		return 0, false
	}
	return ext[0] & 0x7F, true
}

// ---------------------------------------------------------------------------
// Voice activity detection
// ---------------------------------------------------------------------------

const (
	// vadSpeakThreshold is the audio level (0 = loudest, 127 = silence) at or
	// below which a reading counts as voice activity.
	vadSpeakThreshold = 55
	// vadHangover is how long the speaking state is held after the last
	// voice-active reading, to avoid flapping during natural pauses.
	vadHangover = 300 * time.Millisecond
)

// vad is a per-track voice activity state machine fed with ssrc-audio-level
// readings.
type vad struct {
	speaking  bool
	lastVoice time.Time
}

// Update feeds one audio-level reading at time now and returns the speaking
// state after this reading and whether it changed.
func (v *vad) Update(level byte, now time.Time) (speaking, changed bool) {
	if level <= vadSpeakThreshold {
		v.lastVoice = now
		if !v.speaking {
			v.speaking = true
			return true, true
		}
		return true, false
	}
	if v.speaking && now.Sub(v.lastVoice) >= vadHangover {
		v.speaking = false
		return false, true
	}
	return v.speaking, false
}
