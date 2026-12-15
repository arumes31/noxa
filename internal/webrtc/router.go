// router.go implements the noxa SFU audio router. It tracks channel
// membership, per-peer audio output tracks, and whisper configurations, and
// fans incoming RTP packets out to the appropriate subscribers.
//
// Design notes:
//   - The SFU never decodes or re-encodes media. Contiguous ingress avoids a
//     payload copy for audio. Video dispatch, bounded reordering and H.264
//     access-unit assembly own copies. One released packet is
//     handed to every TrackWriter. Subscriber slots clear connection-specific
//     header extensions on a shallow copy; pion's TrackLocalStaticRTP.WriteRTP
//     then value-copies the rtp.Header into a pooled packet and rewrites
//     Header.SSRC / Header.PayloadType per binding — each output track has its
//     own SSRC and negotiated payload type — while the payload slice stays
//     SHARED with the packet the read loop owns. So headers are rewritten, not
//     forwarded as-is. Video dispatch owns its input before the reader advances.
//     Each (subscriber, publisher) pair has dedicated output tracks, one per
//     media SLOT the publisher occupies (see slotTrackID / slotStreamID), so
//     clients can map an incoming track to (publisher, slot) via the MSID.
//   - The forwarding core works against small interfaces (TrackReader /
//     TrackWriter) so it is testable without real peer connections, DTLS, or
//     ICE. *webrtc.TrackRemote satisfies TrackReader and
//     *webrtc.TrackLocalStaticRTP satisfies TrackWriter.
//   - Voice activity is detected from the ssrc-audio-level RTP header
//     extension (see vad) so no Opus decoding is needed.
package webrtc

import (
	"sync"
	"sync/atomic"
	"time"

	"github.com/pion/interceptor"
	"github.com/pion/rtcp"
	"github.com/pion/rtp"
	"github.com/pion/webrtc/v4"
	"go.uber.org/zap"

	"noxa/internal/mediacc/keyframe"
)

// TrackReader is the subset of *webrtc.TrackRemote the router reads from.
type TrackReader interface {
	ReadRTP() (*rtp.Packet, interceptor.Attributes, error)
}

// TrackWriter is the subset of *webrtc.TrackLocalStaticRTP the router writes
// to.
//
// ALIASING CONTRACT (436): the router fans ONE packet out to every writer
// without cloning it. Audio may alias the read buffer; video dispatch owns
// its packet, but that ownership is not transferred to a writer.
// An implementation therefore MUST NOT mutate pkt or its Payload, and MUST NOT
// retain either past the WriteRTP call — the next ReadRTP invalidates them and
// the writers that follow would see the damage. Recorder taps included: a tap
// that wants the bytes later has to copy them itself.
type TrackWriter interface {
	WriteRTP(pkt *rtp.Packet) error
}

// VideoTrackReader adds the metadata the video path needs (simulcast layer
// via RID, SSRC for PLI routing) to TrackReader. *webrtc.TrackRemote
// satisfies it.
type VideoTrackReader interface {
	TrackReader
	RID() string
	SSRC() webrtc.SSRC
}

// RTCPWriter sends RTCP packets to a peer connection (e.g. PLI keyframe
// requests). *PeerConnectionWrapper satisfies it.
type RTCPWriter interface {
	WriteRTCP(pkts []rtcp.Packet) error
}

// whisperConfig holds a client's whisper settings: while active, the client's
// outgoing audio is routed to the listed clients and the members of the
// listed channels instead of the client's own channel.
type whisperConfig struct {
	active   bool
	revision uint64
	clients  map[string]bool
	channels map[int64]bool
}

// Media slots. A publisher may publish more than one track of a kind, so a
// track alone does not say what it carries: the slot does. Screen audio has
// to reach subscribers as a track of its own instead of being muxed into the
// microphone track (70), and a second shared surface has to be tellable from
// the camera (68). Slot names are unique across kinds, so a slot name alone
// determines the media kind.
const (
	// SlotMic is the default audio slot: the publisher's microphone. An
	// audio track with no declaration lands here.
	SlotMic = "mic"
	// SlotCam is the camera slot. Undeclared legacy video also lands here.
	SlotCam = "cam"
	// SlotScreenAudio is the extra audio slot carrying the system/application
	// audio captured alongside a screen share (70).
	SlotScreenAudio = "screenaudio"
	// SlotScreen is the screen-share slot, independent of camera publication.
	SlotScreen = "screen"
)

// slotKinds maps every known slot to its media kind. A slot outside this map
// is rejected outright: an inbound track the router cannot place must be
// dropped, never merged into another slot's output track (70).
var slotKinds = map[string]webrtc.RTPCodecType{
	SlotMic:         webrtc.RTPCodecTypeAudio,
	SlotCam:         webrtc.RTPCodecTypeVideo,
	SlotScreenAudio: webrtc.RTPCodecTypeAudio,
	SlotScreen:      webrtc.RTPCodecTypeVideo,
}

// slotSep separates the publisher ID from the slot name in the MSID track and
// stream IDs of non-default slots. It is a legal SDP token character and never
// occurs in a client ID, so clients can split on it without ambiguity.
const slotSep = "|"

// isDefaultSlot reports whether slot is the one an undeclared track of its
// kind lands in. Both default slots are reserved before media is published.
func isDefaultSlot(slot string) bool {
	return slot == SlotMic || slot == SlotCam
}

// defaultSlot returns the slot an undeclared inbound track of the given kind
// occupies.
func defaultSlot(kind webrtc.RTPCodecType) string {
	if kind == webrtc.RTPCodecTypeVideo {
		return SlotCam
	}
	return SlotMic
}

// pubSlot is one output track (and its sender) for a single (subscriber,
// publisher, slot) triple.
type pubSlot struct {
	receiverReport    atomic.Pointer[audioReceiverReport] // written under Router.mu read lock; expires with this binding
	track             *webrtc.TrackLocalStaticRTP
	sender            *webrtc.RTPSender
	egress            *mediaEgressStream
	audioMu           sync.Mutex
	audioContinuity   audioContinuity
	videoMu           sync.Mutex
	videoContinuity   videoContinuity
	watchEpoch        uint64 // serialized by videoMu; never decreases
	videoSource       atomic.Uint32
	videoBindingReady atomic.Bool         // Pion Send finished publishing its writer
	videoStartupEpoch atomic.Uint64       // first decodable packet admitted for this watch
	gopRefillAt       atomic.Int64        // UnixNano of a pending cache refill request; 0 = none
	gopRefilledAt     atomic.Int64        // UnixNano of the last cache start delivered
	backfill          []gopBackfillPacket // cached GOP still being admitted; videoMu
	backfilling       bool                // a drainBackfill worker runs; videoMu
	keyframeGate      keyframe.FeedbackGate
}

// videoBacklog is how long media already queued for this subscriber waits
// in its relay pacer before it can be sent. It shares the pacer's single
// drain estimate with the GOP cache's admission bound (videoDrain).
func (s *pubSlot) videoBacklog() time.Duration {
	if s == nil || s.egress == nil {
		return 0
	}
	drain, _ := s.egress.videoDrain(0)
	return drain
}

// WriteRTP starts the subscriber's header-extension space afresh. Publisher
// MID/RID and extension IDs belong to another SDP negotiation: forwarding
// them can route packets to the wrong browser receiver despite a valid SSRC.
// Egress interceptors add their own negotiated transport extensions. Keep
// the payload shared and the source header intact for VAD, taps and fan-out.
func (s *pubSlot) WriteRTP(pkt *rtp.Packet) error {
	out := *pkt
	out.Extension = false
	out.ExtensionProfile = 0
	out.Extensions = nil
	return s.track.WriteRTP(&out)
}

// pubTrack is one publisher's media as seen by one subscriber: one output
// track per slot the publisher occupies. The default slots always exist;
// extra slots appear when the publisher declares them (see SetTrackSlots).
type pubTrack struct {
	audio map[string]*pubSlot // slot -> output track
	video map[string]*pubSlot // slot -> output track
}

// slots returns the slot map holding a media kind.
func (p *pubTrack) slots(kind webrtc.RTPCodecType) map[string]*pubSlot {
	if kind == webrtc.RTPCodecTypeVideo {
		return p.video
	}
	return p.audio
}

// Router tracks channel membership, per-publisher output tracks, simulcast
// sources, and whisper configurations, and forwards RTP packets between
// peers. It is safe for concurrent use.
//
// PER-PUBLISHER MODEL (wave 2a): each subscriber gets one
// TrackLocalStaticRTP per (publisher, slot), bound 1:1 so the client can map
// track -> (publisher, slot) via the MSID (see slotTrackID). When membership
// or a publisher's slot set changes, the server renegotiates with affected
// subscribers (see voice.go renegotiation orchestration).
type Router struct {
	mediaPolicy      MediaPolicy
	timingMu         sync.Mutex
	timingDiagnostic *upstreamTimingSession
	logger           *zap.Logger

	videoBitrateLimit int
	videoBudgets      map[string]videoBudget // publisher session; retained across moves/ICE rebuilds
	videoBudgetMu     sync.Mutex             // leaf lock for videoBudgets, taken after mu
	// Policy writes drain earlier video output writes. Acquire this lock only
	// inside a media guard's write callback, never while entering that guard.
	videoPolicyMu contextRWMutex
	videoPolicy   videoPolicy
	// Control changes take Router.mu before watchMu. Final writes never acquire
	// Router.mu: authority -> video policy -> watch -> egress -> socket.
	watchMu                      contextRWMutex
	echoScopeMu                  contextRWMutex
	echoScopeEpoch               uint64
	echoMembers                  map[string]uint64
	whisperScopeMu               contextRWMutex
	whisperScopeEpoch            uint64
	whisperScopes                map[string]whisperScope
	watchEpoch                   uint64
	publications                 map[publicationKey]uint64
	publicationModes             map[publicationKey]string
	publicationCodecCapabilities map[publicationKey]uint8
	publicationHEVCLevels        map[publicationKey]uint8
	publicationCodecRevisions    map[publicationKey]uint64
	watches                      map[watchKey]videoWatch
	watchSessions                map[string]uint64
	// Preview metadata is not a consent change. Keep its writers off watchMu,
	// whose readers include final socket writes. Lock order: watchMu -> previewMu.
	previewMu      sync.Mutex
	previews       map[publicationKey]videoPreview
	previewBudgets map[string]previewBudget

	mu           sync.RWMutex
	members      map[int64]map[string]bool       // channelID -> member clientIDs
	clientChan   map[string]int64                // clientID -> current channelID
	pubTracks    map[string]map[string]*pubTrack // subscriberID -> publisherID -> tracks
	audioIngress map[publicationKey]*audioIngressDiagnostic
	videoIngress map[videoIngressKey]*videoIngressDiagnostic
	gopCaches    map[videoIngressKey]*gopCache     // current reader per source layer
	pubPeers     map[string]*PeerConnectionWrapper // subscriberID -> its wrapper
	outputs      map[string]TrackWriter            // tap clientID -> audio output track (recorder taps only)
	videoOutputs map[string]TrackWriter            // tap clientID -> video output track (taps only)
	rtcpWriters  map[string]RTCPWriter             // clientID -> RTCP destination (its peer connection)
	// videoSources maps publisherID -> slot -> RID -> SSRC (RID "" =
	// non-simulcast). It is keyed by slot as well because two video slots of
	// the same publisher have independent RID/SSRC spaces.
	videoSources map[string]map[string]map[string]uint32
	videoCodecs  map[videoSourceRef]webrtc.RTPCodecCapability
	videoSeen    map[videoSourceRef]map[string]time.Time
	layerPrefs   map[string]string // subscriberID -> preferred RID ("f"/"h"/"q")
	// keyframeLast (media SSRC -> last forwarded PLI/FIR) is guarded by
	// keyframeMu, a leaf lock, not by mu: the media path consults it for every
	// rejected packet of a viewer awaiting a keyframe, and taking mu there
	// would queue a writer in front of voice's TryRLock.
	keyframeMu   sync.Mutex
	keyframeLast map[uint32]time.Time
	// keyframeWriting single-flights media-path PLI writes per source SSRC.
	// Its mutex is a leaf and is never held across the network write.
	keyframeWriteMu sync.Mutex
	keyframeWriting map[uint32]bool
	// sourceTiming holds publisher SR mappings (see media_timing.go). It has
	// its own lock, independent of mu and every forwarding lock.
	sourceTiming sourceTimingTable
	whispers     map[string]*whisperConfig // clientID -> whisper settings
	// whisperPairs tracks publisher tracks created solely to serve an active
	// whisper (publisherID -> subscriberID), so they can be torn down when
	// the whisper ends without touching channel-justified pairs.
	whisperPairs map[string]map[string]bool

	// trackSlots maps a publisher's inbound tracks to slots: publisherID ->
	// MSID track ID -> slot. Declared by the client alongside its SDP offer;
	// an undeclared track takes its kind's default slot (70).
	trackSlots map[string]map[string]string
	// nativeSlots is trackSlots for the publisher's native media peer
	// (screen and screenaudio only). The latest declaration of a slot wins:
	// declaring it on one peer drops it from the other peer's map.
	nativeSlots map[string]map[string]string
	// nativePeers is each publisher's attached native media peer. Native
	// declaration and detach calls act only for the current one.
	nativePeers map[string]nativePeer
	// slotClaims records which inbound track currently owns each of a
	// publisher's slots (publisherID -> claim key -> token). A second track
	// claiming a live slot is refused, so two sources can never be
	// interleaved into one output track (70).
	slotClaims map[string]map[string]slotClaim
	// trackWake is closed (and dropped) on every slot declaration of a
	// publisher, waking its browser track readers waiting to resume (see
	// browserTrackLoop). Created on demand.
	trackWake map[string]chan struct{}
	// slotEpoch issues claim tokens; a stale read loop may only release the
	// claim it made itself.
	slotEpoch uint64

	// voicePath lets microphone packets avoid waiting for mu (see
	// router_voice_path.go).
	voicePath routerVoicePath

	// deferTrackRemovals and trackRemovals are protected by mu. See
	// beginDeferredTrackRemovalsLocked.
	deferTrackRemovals bool
	trackRemovals      []pendingTrackRemoval

	// canTalk gates outgoing audio per client (talk power); nil allows all.
	// canVideo gates outgoing video per client (video publish permission);
	// nil allows all. onSpeaking reports VAD speaking-state transitions; nil
	// discards them. All are set via SetHandlers/SetVideoHandlers.
	canTalk        func(clientID string) bool
	canVideo       func(clientID string) bool
	mediaGuard     MediaGuard
	publisherGuard PublisherGuard
	onSpeaking     func(clientID string, speaking bool)

	// onForward, when set, is called after each ForwardRTP/ForwardVideo with
	// the media type and the number of packets written (metrics).
	onForward func(media string, n int)

	// onRenegotiate, when set, is called after tracks are added or removed
	// for a subscriber so the signaling layer can renegotiate (debounced by
	// the caller).
	onRenegotiate func(subscriberID string)

	// echoChannel, when non-zero, is the loopback test channel: publishers in
	// it get a self pair track and receive only their own media. Media never
	// crosses between echo participants or into other channels or taps.
	echoChannel int64

	// channelAudio, when set, resolves a channel's Opus audio configuration
	// (bitrate/FEC/DTX/stereo). Music channels (stereo + bitrate >= 96k)
	// bypass the talk-power gate so high-quality publishing is never dropped.
	channelAudio func(channelID int64) ChannelAudio
}

// NewRouter constructs a Router.
func NewRouter(logger *zap.Logger) *Router {
	if logger == nil {
		logger = zap.NewNop()
	}
	return &Router{
		logger:       logger,
		members:      make(map[int64]map[string]bool),
		clientChan:   make(map[string]int64),
		pubTracks:    make(map[string]map[string]*pubTrack),
		pubPeers:     make(map[string]*PeerConnectionWrapper),
		outputs:      make(map[string]TrackWriter),
		videoOutputs: make(map[string]TrackWriter),
		rtcpWriters:  make(map[string]RTCPWriter),
		videoSources: make(map[string]map[string]map[string]uint32),
		videoSeen:    make(map[videoSourceRef]map[string]time.Time),
		layerPrefs:   make(map[string]string),
		keyframeLast: make(map[uint32]time.Time),
		whispers:     make(map[string]*whisperConfig),
		whisperPairs: make(map[string]map[string]bool),
		trackSlots:   make(map[string]map[string]string),
		nativeSlots:  make(map[string]map[string]string),
		slotClaims:   make(map[string]map[string]slotClaim),
	}
}

// SetRenegotiateHook installs the callback invoked when a subscriber's track
// set changes (publisher added/removed), so the signaling layer can
// renegotiate with that subscriber (debounced by the caller).
func (r *Router) SetRenegotiateHook(fn func(subscriberID string)) {
	r.mu.Lock()
	defer r.mu.Unlock()
	r.onRenegotiate = fn
}

// SetEchoChannel sets the loopback test channel (15): publishers in this
// channel get a self pair track and receive only their own media. 0 disables
// the echo channel.
func (r *Router) SetEchoChannel(channelID int64) {
	r.mu.Lock()
	r.beginDeferredTrackRemovalsLocked()
	r.echoChannel = channelID
	r.refreshEchoScopeLocked()
	r.refreshWhisperScopesLocked()
	renegotiate := r.prunePublishersLocked()
	if channelID != 0 {
		for client := range r.members[channelID] {
			if r.addPublisherLocked(client, client) {
				renegotiate[client] = true
			}
		}
	}
	hook := r.onRenegotiate
	r.unlockFlushingTrackRemovals()
	if hook != nil {
		for sub := range renegotiate {
			hook(sub)
		}
	}
}

// EchoChannel returns the currently configured loopback channel; zero disables it.
func (r *Router) EchoChannel() int64 {
	r.mu.RLock()
	defer r.mu.RUnlock()
	return r.echoChannel
}

// SetChannelAudioLookup installs the resolver for per-channel Opus audio
// configuration. Nil disables music-channel detection (the talk-power gate
// then applies everywhere).
func (r *Router) SetChannelAudioLookup(fn func(channelID int64) ChannelAudio) {
	r.mu.Lock()
	defer r.mu.Unlock()
	r.channelAudio = fn
}

// ChannelOf returns the channel a client currently occupies (0 = none).
func (r *Router) ChannelOf(clientID string) (int64, bool) {
	r.mu.RLock()
	defer r.mu.RUnlock()
	id, ok := r.clientChan[clientID]
	return id, ok
}

// isMusicChannelLocked reports whether the client's current channel is a
// music channel (stereo + bitrate >= 96k). Callers must hold at least a read
// lock.
func (r *Router) isMusicChannelLocked(clientID string) bool {
	if r.channelAudio == nil {
		return false
	}
	channelID, ok := r.clientChan[clientID]
	if !ok {
		return false
	}
	return r.channelAudio(channelID).IsMusic()
}

// SetHandlers installs the talk-permission gate and the speaking-state
// callback. Either may be nil: a nil gate allows all clients, a nil callback
// discards speaking events.
func (r *Router) SetHandlers(canTalk func(clientID string) bool, onSpeaking func(clientID string, speaking bool)) {
	r.mu.Lock()
	defer r.mu.Unlock()
	r.canTalk = canTalk
	r.onSpeaking = onSpeaking
	r.publishVoiceHandlersLocked()
}

// SetForwardObserver installs a callback invoked after each forward with the
// media type ("audio"/"video") and the number of packets written. Nil
// disables it.
func (r *Router) SetForwardObserver(fn func(media string, n int)) {
	r.mu.Lock()
	defer r.mu.Unlock()
	r.onForward = fn
	r.publishVoiceHandlersLocked()
}

// SetVideoHandlers installs the video-publish permission gate. A nil gate
// allows all clients.
func (r *Router) SetVideoHandlers(canVideo func(clientID string) bool) {
	r.mu.Lock()
	defer r.mu.Unlock()
	r.canVideo = canVideo
}

// JoinChannel records that clientID has joined channelID. It is idempotent
// and moves the client out of any previous channel (a client occupies exactly
// one channel at a time in noxa). It also creates publisher tracks between
// the client and every other channel member (per-publisher model) and
// schedules renegotiation for peers that have a connection.
func (r *Router) JoinChannel(channelID int64, clientID string) {
	r.mu.Lock()
	r.beginDeferredTrackRemovalsLocked()

	if prev, ok := r.clientChan[clientID]; ok && prev != channelID {
		r.leaveChannelLocked(prev, clientID)
		r.removePairsLocked(prev, clientID)
	}

	set, ok := r.members[channelID]
	if !ok {
		set = make(map[string]bool)
		r.members[channelID] = set
	}
	set[clientID] = true
	r.clientChan[clientID] = channelID
	r.refreshEchoScopeLocked()
	r.refreshWhisperScopesLocked()

	// Create publisher tracks between the new member and every existing
	// member that has a peer connection.
	renegotiate := r.prunePublishersLocked()
	for other := range set {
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

	// Echo channel (15): the new member also gets a self pair so they hear
	// their own audio routed back.
	if channelID == r.echoChannel && r.echoChannel != 0 {
		if r.addPublisherLocked(clientID, clientID) {
			renegotiate[clientID] = true
		}
	}

	// Only actual video consumers need startup keyframes. Channel membership
	// alone must not interrupt every publisher (RTCP writes happen unlocked).
	keyframeTargets := r.videoStartupPublishersLocked(channelID, clientID)
	pref := r.layerPrefLocked(clientID)
	members := len(set)
	hook := r.onRenegotiate
	r.unlockFlushingTrackRemovals()

	for _, ref := range keyframeTargets {
		r.requestKeyframe(ref.publisher, ref.slot, pref, keyframeConsumerStart)
	}
	if hook != nil {
		for sub := range renegotiate {
			hook(sub)
		}
	}

	r.logger.Debug("router: client joined channel",
		zap.Int64("channel_id", channelID),
		zap.String("client_id", clientID),
		zap.Int("members", members),
	)
}

// LeaveChannel removes clientID from channelID. It is a no-op if the client
// is not a member. Publisher tracks between the client and the channel's
// members are torn down.
func (r *Router) LeaveChannel(channelID int64, clientID string) {
	r.mu.Lock()
	r.beginDeferredTrackRemovalsLocked()
	r.leaveChannelLocked(channelID, clientID)
	renegotiate := r.removePairsLocked(channelID, clientID)
	removals := r.endDeferredTrackRemovalsLocked()
	hook := r.onRenegotiate
	r.mu.Unlock()
	flushTrackRemovals(removals)

	if hook != nil {
		for sub := range renegotiate {
			hook(sub)
		}
	}
}

// leaveChannelLocked removes clientID from channelID. Callers must hold mu.
func (r *Router) leaveChannelLocked(channelID int64, clientID string) {
	if set, ok := r.members[channelID]; ok {
		delete(set, clientID)
		if len(set) == 0 {
			delete(r.members, channelID)
		}
	}
	if r.clientChan[clientID] == channelID {
		r.invalidateVideoLocked(clientID)
		r.forgetVoiceFanoutLocked(clientID)
		delete(r.clientChan, clientID)
	}
	r.refreshEchoScopeLocked()
	r.refreshWhisperScopesLocked()
	r.logger.Debug("router: client left channel",
		zap.Int64("channel_id", channelID),
		zap.String("client_id", clientID),
	)
}

// removePairsLocked tears down every publisher track between clientID and
// the members of channelID (in both directions), plus any echo self pair.
// It returns the set of subscribers that need renegotiation. Callers must
// hold mu.
func (r *Router) removePairsLocked(channelID int64, clientID string) map[string]bool {
	out := make(map[string]bool)
	for other := range r.members[channelID] {
		if other == clientID {
			continue
		}
		if r.removePublisherLocked(clientID, other) {
			out[clientID] = true
		}
		if r.removePublisherLocked(other, clientID) {
			out[other] = true
		}
	}
	// Echo self pair (if any): the departing client never needs renegotiation.
	r.removePublisherLocked(clientID, clientID)
	// The departing client never needs renegotiation; its tracks die with it.
	delete(out, clientID)
	return out
}

// ChannelStats describes the member count for a single channel.
type ChannelStats struct {
	ChannelID int64 `json:"channel_id"`
	Members   int   `json:"members"`
}

// RouterStats is an aggregate snapshot of the router state.
type RouterStats struct {
	Channels   int            `json:"channels"`
	Clients    int            `json:"clients"`
	PerChannel []ChannelStats `json:"per_channel"`
}

// Stats returns a snapshot of the router state: number of channels with
// members, number of clients in a channel, and per-channel member counts.
func (r *Router) Stats() RouterStats {
	r.mu.RLock()
	defer r.mu.RUnlock()

	stats := RouterStats{
		Channels:   len(r.members),
		Clients:    len(r.clientChan),
		PerChannel: make([]ChannelStats, 0, len(r.members)),
	}
	for channelID, set := range r.members {
		stats.PerChannel = append(stats.PerChannel, ChannelStats{
			ChannelID: channelID,
			Members:   len(set),
		})
	}
	return stats
}
