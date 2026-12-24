// Package server hosts the long-running noxa server components. This file
// implements the TCP control listener: it accepts connections, frames messages
// using the netproto wire format, dispatches them to per-message-type
// handlers, and tracks connected clients in a thread-safe registry.
//
// The handlers live in handlers_*.go and are wired to the auth, state,
// channels, broadcast, and permissions backends via Deps (see deps.go). A
// client must authenticate before any command other than Authenticate and
// Ping is accepted.
package server

import (
	"context"
	"crypto/rand"
	"crypto/tls"
	"encoding/hex"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"net"
	"noxa/internal/traffic"
	"sync"
	"sync/atomic"
	"time"

	"go.uber.org/zap"

	"noxa/internal/auth"
	"noxa/internal/authorization"
	"noxa/internal/broadcast"
	"noxa/internal/chatcrypto"
	"noxa/internal/config"
	"noxa/internal/filetransfer"
	"noxa/internal/linkpreview"
	"noxa/internal/metrics"
	"noxa/internal/netproto"
	"noxa/internal/state"
	"noxa/internal/tlscert"
	"noxa/internal/webrtc"
)

// Error codes sent in MsgError frames.
const (
	errCodeUnknown          = 1 // unknown message type
	errCodeMalformed        = 2 // malformed message payload
	errCodeNotAuthenticated = 3 // command requires authentication
	errCodePermissionDenied = 4 // caller lacks the required permission
	errCodeUnavailable      = 5 // backend dependency unavailable
	errCodeNotFound         = 6 // referenced entity not found
	errCodeConflict         = 7 // optimistic concurrency precondition failed
)

// Client represents a single connected control-channel client.
type Client struct {
	pow      powState // anti-raid proof of work for this connection; guarded by mu
	ID       string
	Conn     net.Conn
	Username string // nickname, once authenticated
	UniqueID string // TS3-style unique ID, once authenticated
	UserID   int64  // database users.id, once authenticated

	// talkDecision caches the last uncontended Speak evaluation (canTalk).
	talkDecision atomic.Pointer[talkDecision]
	// videoDecision is the same cache for canPublishVideo.
	videoDecision atomic.Pointer[talkDecision]

	mu                   sync.RWMutex
	lastOwnChannelMove   *broadcast.OwnChannelMove // recipient-only cause, protected by mu
	lastSnapshotDigest   [32]byte                  // digest of the last snapshot written, protected by mu
	snapshotStagedDigest [32]byte                  // digest awaiting a successful write, protected by mu
	snapshotStaged       bool                      // snapshotStagedDigest is valid, protected by mu
	authRequests         int
	requestBudget        sessionRequestBudget
	authed               bool
	revoked              bool   // role-mode removal closes protected work before socket cleanup
	disconnectCleaned    bool   // membership/media cleanup is idempotent
	bot                  bool   // authenticated account metadata, not a capability
	authorizationModel   string // negotiated before any authentication path
	// rulesPending gates a session that still owes the operator's rules an
	// answer (215). It is per connection, not per account, because a guest
	// has no users row to record an acceptance against.
	rulesPending bool
	// The authentication snapshot covers updates before queue registration.
	// A pending delivery deadline covers both queue residence and socket writes.
	mediaLimitsReady           bool
	mediaLimitsPending         uint64
	mediaLimitsTimer           *time.Timer
	mediaLimitsTimerGeneration uint64

	// Activity and connection stats (Client Info dialog).
	relayRevokeAfter    time.Time // guarded by mu; bounds client-driven relay mutations
	lastActive          time.Time // last received frame
	lastPositionAt      time.Time // last accepted positional metadata update
	bytesIn             int64     // payload bytes received
	bytesOut            int64     // payload bytes sent
	lastPingAt          time.Time // last server-initiated Ping sent
	rttNs               int64     // smoothed RTT in nanoseconds (EWMA)
	rttObservedAt       time.Time
	rttKnown            bool // whether any Pong was received
	voiceTelemetry      *netproto.VoiceTelemetry
	voiceTelemetryAt    time.Time
	voiceTelemetryEpoch uint64
	voiceHistory        []netproto.VoiceHistoryPoint
	voiceHistoryEpoch   uint64
	voiceHistorySession string
	clientVersion       string // self-reported at authentication, protected by mu
	hideLobbyPresence   bool   // requested session privacy, protected by mu

	// Pending challenge-response handshake state (set on Authenticate without
	// a password, consumed by AuthSignature).
	challenge     []byte
	challengeUID  string
	challengeNick string
	challengeExp  time.Time

	// x25519Key is the encryption key presented at authenticate time so the
	// server can seal the global generation and the MOTD into the auth
	// response (133). The identity PublicKey is Ed25519 and cannot be sealed
	// to, hence the separate field.
	x25519Key string
	// Retained only after successful guest proof, for explicit role enrollment.
	verifiedGuestKey string
	authSigningKey   string                                      // bound to the successful authentication attempt
	authKeyProven    bool                                        // the login signed for authSigningKey
	deviceID         string                                      // linked device of this session, if registered
	deviceIndex      *deviceSessionIndex                         // set by register; keeps the device -> sessions index current
	webTransport     atomic.Bool                                 // connected through the mobile web app
	webOrigin        string                                      // its handshake Origin; set before the session starts
	closeCause       atomic.Pointer[netproto.ControlCloseReason] // first server-side close cause
	resyncPending    atomic.Bool                                 // a resync snapshot is queued (role_delivery.go)
	readClose        atomic.Pointer[netproto.ControlCloseReason] // why the read loop ended
	saidGoodbye      atomic.Bool                                 // client sent MsgGoodbye before closing
	updating         atomic.Bool                                 // that goodbye said the client restarts into an update
	replaced         atomic.Bool                                 // the same device reconnected on a newer session
	resumeTakeover   atomic.Bool                                 // a resume of this session is closing it
	gone             chan struct{}                               // closed once the connection's cleanup finished
	resumeOffer      string                                      // presented resume token, protected by mu
	announcesResume  bool                                        // client presents resume tokens, protected by mu
	handover         *handoverStandby                            // update handover login state, protected by mu
	announcesGoodbye bool                                        // client sends MsgGoodbye before a deliberate close, protected by mu
	announcesFastHB  bool                                        // client pings every netproto.FastHeartbeatInterval, protected by mu
	fastHeartbeat    atomic.Bool                                 // armed by its first ping after login: silence means lost in seconds
	readWaitSince    atomic.Int64                                // monoEpoch offset (ns) the read loop last got bytes; 0 while it dispatches
	inputAt          time.Time                                   // last input a desktop reported (activity)
	webHidden        bool                                        // the web app reported it is in the background
	passkey          *passkeyCeremony
	dmKeyRecord      string // signed directory record; never used for scope-key sealing

	wmu contextMutex // serializes frame writes to Conn
	// Role-mode member operations lock after acquiring the policy lease, so
	// a concurrent move cannot change the scope checked by a moderation action.
	// Scope mutations retain exclusive access through lockRoleAction.
	roleActionMu sync.RWMutex
	// mediaFence is the realtime packet side of roleActionMu. Packet writes
	// take only this fence (TryRLock, never waiting). lockRoleAction acquires it
	// exclusively after roleActionMu, so media-scope mutations still exclude
	// every in-flight packet, while shared roleActionMu leases (renegotiation
	// offers, ICE/answer signaling) and writers merely queued behind them never
	// block voice. Never acquire mediaFence without first holding roleActionMu.
	mediaFence sync.RWMutex
}

// lockRoleAction takes the exclusive member barrier including the packet
// fence. Use it for any change to an input of guardRoleMedia.
func (c *Client) lockRoleAction() {
	c.roleActionMu.Lock()
	c.mediaFence.Lock()
}

func (c *Client) unlockRoleAction() {
	c.mediaFence.Unlock()
	c.roleActionMu.Unlock()
}

// isAuthed reports whether the client has completed authentication.
func (c *Client) isAuthed() bool {
	c.mu.RLock()
	defer c.mu.RUnlock()
	return c.authed && !c.revoked
}

func (c *Client) sessionRevoked() bool { c.mu.RLock(); defer c.mu.RUnlock(); return c.revoked }

func (c *Client) revokeSession() { c.mu.Lock(); defer c.mu.Unlock(); c.revoked = true }

func (c *Client) needsDisconnectCleanup() bool {
	c.mu.RLock()
	defer c.mu.RUnlock()
	return c.authed && !c.disconnectCleaned
}

func (c *Client) markDisconnectCleaned() {
	c.mu.Lock()
	defer c.mu.Unlock()
	c.disconnectCleaned = true
	c.mediaLimitsReady = false
	c.mediaLimitsPending = 0
	if c.mediaLimitsTimer != nil {
		c.mediaLimitsTimer.Stop()
		c.mediaLimitsTimer = nil
	}
}

// setIdentity atomically records the authenticated identity on the client.
func (c *Client) setIdentity(uniqueID, nickname string, userID int64, bot bool) {
	c.mu.Lock()
	defer c.mu.Unlock()
	c.UniqueID = uniqueID
	c.Username = nickname
	c.UserID = userID
	c.bot = userID != 0 && bot
	c.authed = true
}

func (c *Client) nickname() string {
	c.mu.RLock()
	defer c.mu.RUnlock()
	return c.Username
}

func (c *Client) userID() int64 {
	c.mu.RLock()
	defer c.mu.RUnlock()
	return c.UserID
}

// uniqueID returns the client's authenticated unique ID ("" before auth).
func (c *Client) uniqueID() string {
	c.mu.RLock()
	defer c.mu.RUnlock()
	return c.UniqueID
}

// setX25519 records the encryption key presented at authenticate time.
func (c *Client) setX25519(key string) {
	c.mu.Lock()
	defer c.mu.Unlock()
	c.x25519Key = key
}

// x25519 returns the encryption key presented at authenticate time ("" for
// clients that supplied none).
func (c *Client) x25519() string {
	c.mu.RLock()
	defer c.mu.RUnlock()
	return c.x25519Key
}

// noteReceived records inbound activity for the Client Info stats.
func (c *Client) noteReceived(payloadBytes int) {
	c.mu.Lock()
	defer c.mu.Unlock()
	c.lastActive = time.Now()
	c.bytesIn += int64(payloadBytes)
}

func (c *Client) lastActivity() time.Time {
	c.mu.RLock()
	defer c.mu.RUnlock()
	return c.lastActive
}

// noteSent records outbound payload bytes for the Client Info stats.
func (c *Client) noteSent(payloadBytes int) {
	c.mu.Lock()
	defer c.mu.Unlock()
	c.bytesOut += int64(payloadBytes)
}

// notePingSent records that a server-initiated Ping was sent (for RTT
// matching).
func (c *Client) notePingSent() {
	c.mu.Lock()
	defer c.mu.Unlock()
	c.lastPingAt = time.Now()
}

// notePong measures the RTT against the last server Ping and folds it into
// the smoothed value.
func (c *Client) notePong() {
	c.mu.Lock()
	defer c.mu.Unlock()
	if c.lastPingAt.IsZero() {
		return
	}
	sample := time.Since(c.lastPingAt).Nanoseconds()
	c.rttNs = ewmaRTT(c.rttNs, sample, c.rttKnown)
	c.rttKnown = true
	c.rttObservedAt = time.Now()
}

// ewmaRTT folds a new RTT sample into the exponentially weighted moving
// average (alpha = 1/8). The first sample seeds the average.
func ewmaRTT(prev, sample int64, known bool) int64 {
	if !known {
		return sample
	}
	return prev*7/8 + sample/8
}

// clientStats returns a snapshot of the Client Info stats.
type clientStats struct {
	bytesIn  int64
	bytesOut int64
	rttNs    int64
	rttKnown bool
}

// stats returns a snapshot of the activity stats.
func (c *Client) stats() clientStats {
	c.mu.RLock()
	defer c.mu.RUnlock()
	return clientStats{
		bytesIn:  c.bytesIn,
		bytesOut: c.bytesOut,
		rttNs:    c.rttNs,
		rttKnown: c.rttKnown,
	}
}

// setChallenge stores a pending auth challenge for the challenge-response
// handshake, along with the requested nickname (used for guest logins).
func (c *Client) setChallenge(uniqueID, nickname string, challenge []byte, expires time.Time) {
	c.mu.Lock()
	defer c.mu.Unlock()
	c.challengeUID = uniqueID
	c.challengeNick = nickname
	c.challenge = challenge
	c.challengeExp = expires
}

// takeChallenge returns and clears the pending challenge if it belongs to
// uniqueID and has not expired. An empty uniqueID matches any pending
// challenge (used by the guest public-key path, which does not know its
// unique ID in advance). It also returns the stored nickname.
func (c *Client) takeChallenge(uniqueID string) ([]byte, string, bool) {
	c.mu.Lock()
	defer c.mu.Unlock()
	if c.challenge == nil || time.Now().After(c.challengeExp) {
		return nil, "", false
	}
	if uniqueID != "" && c.challengeUID != uniqueID {
		return nil, "", false
	}
	ch := c.challenge
	nick := c.challengeNick
	c.challenge = nil
	c.challengeUID = ""
	c.challengeNick = ""
	c.challengeExp = time.Time{}
	return ch, nick, true
}

// TCPServer accepts and serves control-channel connections.
type TCPServer struct {
	// presence reports dropped connections and reconnects to observers.
	presence presenceTracker
	// resume holds the resume tokens and parked sessions (session_resume.go).
	resume resumeStore
	// handoverReserved holds the client IDs whose slot is reserved for a
	// handover commit until it publishes (protected by mu).
	handoverReserved map[string]int
	// connecting marks members whose voice is still connecting (voice_connecting.go).
	connecting voiceConnecting
	// noxa-olm-v1 admission (frame 202), ON by default and advertised as
	// netproto.CapabilityOlmAdmission whenever the Olm directory is available.
	olmAdmissionEnabled bool
	// mediaE2EE requires end-to-end encrypted channel media (Task 2), ON by
	// default; advertised as netproto.CapabilityMediaE2EE when available.
	mediaE2EE bool
	// Per-device noxa-olm-v1 budgets separate from chat sends (olm_rate.go).
	olmBudget             *olmBudgets
	mediaSeats            mediaSeats // encrypted voice seats (media_seats.go)
	olmDoorbell           olmDoorbells
	keyLookupRate         *chatRateLimiter
	speechSynthRate       *chatRateLimiter // new name clips per account (speech_names.go)
	previewOnce           sync.Once
	previewService        *linkpreview.Service
	previewInFlight       sync.Map // unique ID -> struct{}: one preview fetch per user
	spoolDelivery         [64]sync.Mutex
	spoolAwaitMu          sync.Mutex
	spoolAwait            map[int64]spoolWait // spooled row id -> session whose receipt it awaits
	privateCallsMu        sync.Mutex
	privateCalls          map[string]netproto.CallSession
	privateCallByClient   map[string]string
	privateCallDirty      map[string]bool
	privateCallHidden     map[string]map[string]bool // call ID -> sessions that get no events of it
	recordingNotices      sync.Map                   // channel ID -> *recordingNotice; protected by roleRecordingMu
	recordingNoticeWG     sync.WaitGroup
	recordingNoticeStop   chan struct{}
	roleRecordingOwners   sync.Map   // channel ID -> initiating registered user ID
	roleRevokedRecordings sync.Map   // channel IDs awaiting cleanup; tap delivery is denied
	roleRecordingMu       sync.Mutex // serialize recording start/stop and ownership publication
	// Order: Authority, roleMetadataMu, client roleActionMu, backend locks.
	// SDP metadata must not cross membership/status changes. Packet delivery
	// does not acquire this mutex, so a slow SDP reader cannot stall all audio.
	roleMetadataMu sync.Mutex
	// publisherGuardMu makes snapshot and installation of the voice publisher
	// guard atomic, so the last installed guard is always the newest snapshot
	// (taken after roleMetadataMu/roleActionMu, before backend locks).
	publisherGuardMu    sync.Mutex
	cfg                 *config.Config
	logger              *zap.Logger
	deps                *Deps
	configMu            sync.RWMutex
	configSaveMu        contextMutex // persistence, runtime publication and audit order
	mediaLimitsRevision uint64       // protected with cfg's media fields by configMu
	serverTextMu        contextMutex // text edits and join-time re-seal write-back

	// lifecycleMu protects the listener lifecycle, raw accepted-connection
	// registry, and every connWG.Add. Shutdown transitions to stopping while
	// holding this lock, so Wait can never race a later Add.
	lifecycleMu      sync.Mutex
	lifecycleState   tcpLifecycleState
	listener         net.Listener
	quic             *quicListener // nil unless quic_enabled
	acceptedConns    map[net.Conn]struct{}
	links            *deviceLinks
	push             *pushState
	preauth          map[net.Conn]string
	preauthByIP      map[string]int
	connWG           sync.WaitGroup
	listen           func(context.Context, string, string) (net.Listener, error)
	prepareTLS       func() (tls.Certificate, string, error)
	startup          *tcpStartup
	started          chan struct{}
	acceptDone       chan struct{}
	shutdownDone     chan struct{}
	shutdownErr      error
	shutdownDoneOK   bool
	shutdownTimedOut bool

	// tlsFingerprint is the SHA-256 fingerprint of the control-channel
	// certificate (empty when TLS is disabled). Set in Start, or earlier by
	// UseTLSMaterial.
	tlsFingerprint string

	// tlsCert is the control-channel certificate when the caller supplied it
	// up front. The file-transfer port must present the SAME certificate, so
	// the binary generates it once and hands it to both rather than letting
	// two racing tlscert.Ensure calls mint two self-signed certs.
	tlsCert    *tls.Certificate
	tlsCertSet bool

	// chatKeys manages the per-scope chat encryption keys and their
	// persisted generations (91).
	chatKeys *chatKeyManager

	// rotPending coalesces channel key rotations inside
	// chat_key_rotate_min_seconds so a flapping client cannot mint one
	// persisted generation per reconnect.
	rotMu         sync.Mutex
	rotPending    map[int64]bool
	rotationAfter func(time.Duration, func())

	// Chat infrastructure (wave 5a): rate limiter, spam tracker, slow-mode
	// tracker, and the memoised runtime moderation lists (117/118).
	chatRate             *chatRateLimiter
	callSignalRate       *chatRateLimiter
	conversationReadRate *chatRateLimiter
	// conversationSignalRate bounds private-group typing relays per user
	// across all groups, before any membership lookup.
	conversationSignalRate *chatRateLimiter
	conversationFiles      conversationFileAccess
	conversationActivity   conversationActivityRevocations
	chatSpam               *spamTracker
	chatSlow               *slowTracker
	typingRate             *typingTracker
	chatFilters            *chatFilterCache
	pokes                  pokeTracker
	beforeHandle           func()
	afterAccept            func()

	loginLimiter           *auth.LoginFailureLimiter
	channelPasswordLimiter *auth.LoginFailureLimiter
	// verifiedSecrets lets a known-correct server or channel password skip
	// the KDF (verified_secrets.go).
	verifiedSecrets verifiedSecrets

	mu      sync.RWMutex
	clients map[string]*Client
	// deviceSessions indexes live sessions by linked device (doorbells).
	deviceSessions *deviceSessionIndex

	// startedAt feeds the public server-info uptime (313).
	startedAt time.Time

	stopOnce   sync.Once
	stopCh     chan struct{}
	shutdownAt atomic.Int64 // unix nanos of an announced shutdown, 0 if none
	shield     ingressShield
}

type tcpLifecycleState uint8

const (
	tcpLifecycleNew tcpLifecycleState = iota
	tcpLifecycleStarting
	tcpLifecycleRunning
	tcpLifecycleStopping
	tcpLifecycleStopped
)

// tcpStartup owns listener preparation before publication. Shutdown cancels
// it and waits for done before declaring the terminal lifecycle result.
type tcpStartup struct {
	cancel context.CancelFunc
	done   chan struct{}
}

// New constructs a TCPServer wired to the given backend dependencies. The
// listener is created lazily in Start so that construction never blocks and
// Shutdown is always safe to call. deps may be nil; handlers that need a
// missing dependency reply with an "unavailable" error.
func New(cfg *config.Config, logger *zap.Logger, deps *Deps) *TCPServer {
	var scopeKeys ScopeKeyStore
	var kek *chatcrypto.KEKRing
	var chatCryptoFailure func(string)
	loginLimiter := auth.NewLoginFailureLimiter(auth.LoginFailureLimiterConfig{})
	if deps != nil {
		scopeKeys, kek = deps.ScopeKeys, deps.ChatKEK
		if deps.Metrics != nil {
			chatCryptoFailure = deps.Metrics.IncChatCryptoFailure
		}
		if deps.LoginLimiter != nil {
			loginLimiter = deps.LoginLimiter
		}
	}
	s := &TCPServer{
		olmAdmissionEnabled: true,
		mediaE2EE:           true,
		olmBudget:           newOlmBudgets(),
		keyLookupRate:       newChatRateLimiter(keyLookups, olmBudgetWindow),
		speechSynthRate:     newChatRateLimiter(speechSynthesisBurst, speechSynthesisWindow),
		cfg:                 cfg,
		logger:              logger,
		deps:                deps,
		acceptedConns:       make(map[net.Conn]struct{}),
		links:               newDeviceLinks(),
		push:                newPushState(),
		preauth:             make(map[net.Conn]string),
		preauthByIP:         make(map[string]int),
		listen: func(ctx context.Context, network, address string) (net.Listener, error) {
			return (&net.ListenConfig{}).Listen(ctx, network, address)
		},
		prepareTLS: func() (tls.Certificate, string, error) {
			return tlscert.Ensure(cfg.TLSDir, cfg.TLSCertFile, cfg.TLSKeyFile,
				[]string{"localhost", cfg.ServerName})
		},
		shutdownDone:   make(chan struct{}),
		started:        make(chan struct{}),
		clients:        make(map[string]*Client),
		deviceSessions: newDeviceSessionIndex(),
		stopCh:         make(chan struct{}),
		startedAt:      time.Now(),
		chatKeys:       newChatKeyManager(scopeKeys, kek, logger, chatCryptoFailure),
		rotPending:     make(map[int64]bool),
		rotationAfter: func(delay time.Duration, callback func()) {
			time.AfterFunc(delay, callback)
		},
		chatRate:               newChatRateLimiter(cfg.ChatRateMsgs, time.Duration(cfg.ChatRateWindowSeconds)*time.Second),
		callSignalRate:         newChatRateLimiter(32, time.Second),
		conversationReadRate:   newChatRateLimiter(32, time.Second),
		conversationSignalRate: newChatRateLimiter(8, 4*time.Second),
		chatSpam:               newSpamTracker(),
		chatSlow:               newSlowTracker(),
		typingRate:             newTypingTracker(),
		loginLimiter:           loginLimiter,
		channelPasswordLimiter: auth.NewLoginFailureLimiter(auth.LoginFailureLimiterConfig{MaxConcurrentKDF: 2}),

		chatFilters: &chatFilterCache{},
	}
	// Install the voice pipeline callbacks (talk/video permission gates,
	// speaking-state announcements, and renegotiation offer delivery).
	if deps != nil && deps.Authority != nil && deps.FileTransfer != nil {
		deps.FileTransfer.SetAccessGuard(s.guardRoleFileTransfer)
	}
	if deps != nil && deps.Voice != nil {
		deps.Voice.SetHandlers(s.canTalk, s.onSpeakingChanged)
		deps.Voice.SetVideoHandlers(s.canPublishVideo)
		if states, ok := deps.Voice.(interface{ SetPeerStateHandler(func(string, bool)) }); ok {
			states.SetPeerStateHandler(s.onPeerState)
		}
		if deps.Authority != nil {
			deps.Voice.SetMediaGuard(s.guardRoleMedia)
			deps.Voice.SetPublisherGuard(func(webrtc.PublisherAccess) bool { return false })
			deps.Voice.SetOfferGuard(func(clientID string, send func() error) error {
				client, ok := s.clientByID(clientID)
				if !ok {
					return authorization.ErrRoleForbidden
				}
				// A shared member lease: the offer write (up to the TCP write
				// ceiling) must not close this client's packet fence, or every
				// renegotiation (e.g. a screen share starting) would drop all
				// voice to and from it. Membership/moderation changes still
				// serialize against it, and roleMetadataMu stays exclusive.
				// The publisher snapshot is refreshed by the policy, membership
				// and visibility changes themselves; PrepareSubscriber applies it.
				return s.withRoleChannelLease(context.Background(), client, authorization.Connect, true, true, func(context.Context, int64) error {
					return send()
				})
			})
		}
		deps.Voice.SetOfferSender(func(clientID, offerSDP string) error {
			client, ok := s.clientByID(clientID)
			if !ok {
				return errors.New("client not connected")
			}
			// OfferGuard already holds the current policy and membership lease.
			return s.writeMessage(client, netproto.MsgWebRTCOffer, netproto.WebRTCOffer{SDP: offerSDP})
		})
	}
	if deps != nil && deps.Broadcast != nil {
		deps.Broadcast.SetOverflowHandler(s.closeOverflowedClient)
		// Only the role writer turns the resync marker into a snapshot.
		if deps.Authority != nil {
			deps.Broadcast.SetResyncHandler(s.requestResync, snapshotRecovers)
		}
	}
	return s
}

// closeOverflowedClient disconnects a client whose broadcast queue overflowed
// and whose writer then stopped draining it: it is stuck, and a reconnect
// resends a fresh snapshot and history. A client that catches up is resynced
// in place instead (requestResync).
func (s *TCPServer) closeOverflowedClient(clientID string) {
	if client, ok := s.clientByID(clientID); ok {
		s.logger.Warn("closing a client that fell behind its broadcast queue", zap.String("client_id", clientID))
		client.markCloseCause(netproto.ControlCloseWriteTimeout)
		_ = client.Conn.Close()
	}
}

// Start binds the TCP listener and serves connections until ctx is cancelled
// or Shutdown is called. It returns when the accept loop exits. When
// tls_enabled is set the listener is wrapped in TLS (self-signed cert from
// tls_dir or the configured cert/key files).
func (s *TCPServer) Start(ctx context.Context) error {
	if ctx == nil {
		ctx = context.Background()
	}
	if err := ctx.Err(); err != nil {
		return err
	}

	s.lifecycleMu.Lock()
	if s.lifecycleState != tcpLifecycleNew {
		s.lifecycleMu.Unlock()
		return nil
	}
	startCtx, cancelStart := context.WithCancel(ctx)
	startup := &tcpStartup{cancel: cancelStart, done: make(chan struct{})}
	s.lifecycleState = tcpLifecycleStarting
	s.startup = startup
	tlsCert, tlsFingerprint, tlsCertSet := s.tlsCert, s.tlsFingerprint, s.tlsCertSet
	s.lifecycleMu.Unlock()
	defer cancelStart()
	defer close(startup.done)

	var cert tls.Certificate
	if s.cfg.TLSEnabled {
		if tlsCertSet {
			cert = *tlsCert
		} else {
			preparedCert, fingerprint, err := s.prepareTLS()
			if err != nil {
				if s.finishStartFailure(startup) {
					return fmt.Errorf("preparing control-channel TLS: %w", err)
				}
				return nil
			}
			cert, tlsFingerprint = preparedCert, fingerprint
		}
	}
	if err := startCtx.Err(); err != nil {
		if s.finishStartFailure(startup) {
			return err
		}
		return nil
	}

	ln, err := s.listen(startCtx, "tcp", s.cfg.TCPAddr)
	if err != nil {
		if s.finishStartFailure(startup) {
			return fmt.Errorf("tcp listen on %s: %w", s.cfg.TCPAddr, err)
		}
		return nil
	}
	if err := startCtx.Err(); err != nil {
		_ = ln.Close()
		if s.finishStartFailure(startup) {
			return err
		}
		return nil
	}
	if s.deps != nil {
		ln = traffic.WrapListener(ln, s.deps.Traffic)
	}
	if s.cfg.TLSEnabled {
		ln = tls.NewListener(ln, &tls.Config{Certificates: []tls.Certificate{cert}, MinVersion: tls.VersionTLS13, CurvePreferences: tlscert.CurvePreferences()})
	}
	var quicLn *quicListener
	if s.cfg.QUICEnabled && s.cfg.TLSEnabled && s.quicPortShared() { // QUIC has no plaintext mode
		s.logger.Warn("QUIC control listener skipped: another UDP listener uses its port", zap.String("addr", s.quicAddr()))
	} else if s.cfg.QUICEnabled && s.cfg.TLSEnabled {
		quicLn, err = s.listenQUIC(startCtx, ctx, cert)
		if err != nil {
			// QUIC is on by default, so a taken UDP port must not stop a server
			// that worked before the upgrade. Clients fall back to TCP.
			s.logger.Warn("QUIC control listener unavailable, serving TCP only", zap.String("addr", s.quicAddr()), zap.Error(err))
			quicLn = nil
		}
	}

	// Start and Shutdown only serialize the state transition itself. Listener
	// and TLS preparation stay outside the mutex, so a stalled startup cannot
	// make Shutdown miss its caller deadline. A shutdown that wins this final
	// check closes this unpublished listener instead of ever exposing it.
	s.lifecycleMu.Lock()
	if s.lifecycleState != tcpLifecycleStarting || s.startup != startup {
		s.lifecycleMu.Unlock()
		_ = ln.Close()
		_ = quicLn.stopAccepting()
		_ = quicLn.close()
		return nil
	}
	acceptDone := make(chan struct{})
	s.listener = ln
	s.quic = quicLn
	s.acceptDone = acceptDone
	s.lifecycleState = tcpLifecycleRunning
	s.startup = nil
	s.tlsFingerprint = tlsFingerprint
	close(s.started)
	s.lifecycleMu.Unlock()
	if s.cfg.TLSEnabled {
		s.logger.Info("TCP control listener started (TLS)",
			zap.String("addr", s.cfg.TCPAddr),
			zap.String("tls_fingerprint", tlsFingerprint),
		)
	} else {
		s.logger.Info("TCP control listener started (plaintext!)", zap.String("addr", s.cfg.TCPAddr))
	}
	if quicLn != nil {
		s.logger.Info("QUIC control listener started", zap.String("addr", quicLn.socket.LocalAddr().String()))
		go quicLn.accept(ctx)
	}
	go s.pruneAvatarsDaily(ctx)

	// Close the listener when the context is cancelled so Accept unblocks.
	go func() {
		select {
		case <-ctx.Done():
			shutdownCtx, cancel := context.WithTimeout(context.WithoutCancel(ctx), s.shutdownTimeout())
			_ = s.Shutdown(shutdownCtx)
			cancel()
		case <-s.stopCh:
		}
	}()

	defer close(acceptDone)
	for {
		conn, err := ln.Accept()
		if err != nil {
			if s.stopping() {
				return nil
			}
			s.stopOnce.Do(s.beginShutdown)
			return fmt.Errorf("tcp accept: %w", err)
		}
		if s.afterAccept != nil {
			s.afterAccept()
		}
		s.lifecycleMu.Lock()
		if s.lifecycleState != tcpLifecycleRunning || s.listener != ln {
			s.lifecycleMu.Unlock()
			_ = conn.Close()
			continue
		}
		// Count an IPv6 /64 as one source; the stored key is what release uses.
		ip := auth.SourceAddressKey(remoteIP(conn))
		if len(s.preauth) >= maxPreauthConnections || s.preauthByIP[ip] >= maxPreauthPerIP {
			s.lifecycleMu.Unlock()
			_ = conn.Close()
			s.metricsSink().IncControlDisconnect(controlTransport(conn), string(netproto.ControlClosePreauthRejected))
			continue
		}
		s.preauth[conn] = ip
		s.preauthByIP[ip]++
		s.acceptedConns[conn] = struct{}{}
		s.connWG.Add(1)
		s.lifecycleMu.Unlock()
		s.noteIngressArrival(ip, time.Now())
		s.logger.Debug("TCP connection accepted", zap.String("remote", conn.RemoteAddr().String()))
		s.metricsSink().IncTCPConnections()
		go s.serveConn(ctx, conn)
	}
}

// finishStartFailure clears a startup claim only when shutdown did not win it.
// It reports whether Start should return the original startup error.
func (s *TCPServer) finishStartFailure(startup *tcpStartup) bool {
	s.lifecycleMu.Lock()
	defer s.lifecycleMu.Unlock()
	if s.lifecycleState != tcpLifecycleStarting || s.startup != startup {
		return false
	}
	s.lifecycleState = tcpLifecycleNew
	s.startup = nil
	return true
}

// TLSFingerprint returns the SHA-256 fingerprint of the control-channel
// certificate, or "" when TLS is disabled.
func (s *TCPServer) TLSFingerprint() string {
	s.lifecycleMu.Lock()
	defer s.lifecycleMu.Unlock()
	return s.tlsFingerprint
}

// UseTLSMaterial installs the control-channel certificate instead of letting
// Start mint its own. The file-transfer port presents the same certificate,
// and two independent tlscert.Ensure calls on a fresh install would race to
// create two different self-signed certs. Call before Start.
func (s *TCPServer) UseTLSMaterial(cert tls.Certificate, fingerprint string) {
	s.lifecycleMu.Lock()
	defer s.lifecycleMu.Unlock()
	s.tlsCert, s.tlsFingerprint, s.tlsCertSet = &cert, fingerprint, true
}

// EnsureGlobalScopeKey mints the global chat generation at boot. Global is a
// fixed, known scope, so minting it eagerly is safe and removes the only
// legitimate lazy mint from a hot path (91).
func (s *TCPServer) EnsureGlobalScopeKey(ctx context.Context) error {
	_, _, err := s.chatKeys.EnsureScope(ctx, globalChatScope)
	return err
}

// Shutdown permanently stops the listener, closes every accepted raw
// connection, and waits for their handlers to exit. Callers share one
// terminal result; the first incomplete caller deadline becomes that result.
func (s *TCPServer) Shutdown(ctx context.Context) error {
	if ctx == nil {
		ctx = context.Background()
	}
	s.stopOnce.Do(s.beginShutdown)

	// Shield transition audits are written asynchronously; let them finish
	// before the caller closes the audit store.
	defer s.drainShieldAudits(ctx)

	select {
	case <-s.shutdownDone:
		return s.shutdownResult()
	case <-ctx.Done():
		// A completed graceful shutdown wins a simultaneous context deadline.
		select {
		case <-s.shutdownDone:
			return s.shutdownResult()
		default:
		}
		return s.recordShutdownDeadline(ctx.Err())
	}
}

func (s *TCPServer) beginShutdown() {
	s.lifecycleMu.Lock()
	s.lifecycleState = tcpLifecycleStopping
	startup := s.startup
	s.startup = nil
	listener := s.listener
	quicLn := s.quic
	acceptDone := s.acceptDone
	connections := make([]net.Conn, 0, len(s.acceptedConns))
	for conn := range s.acceptedConns {
		connections = append(connections, conn)
	}
	s.lifecycleMu.Unlock()
	if startup != nil {
		startup.cancel()
	}

	s.mu.RLock()
	for _, client := range s.clients {
		client.markCloseCause(netproto.ControlCloseShutdown)
	}
	s.mu.RUnlock()
	close(s.stopCh)
	go func() {
		var shutdownErr error
		shutdownErr = joinTCPShutdownError(shutdownErr, closeTCPListener(listener))
		shutdownErr = joinTCPShutdownError(shutdownErr, quicLn.stopAccepting())
		// Give authenticated clients a fixed semantic reason before EOF. Raw
		// unauthenticated sockets still close immediately. Writes run in parallel
		// and each has a short deadline, independent of the number of clients.
		s.mu.RLock()
		clients := make([]*Client, 0, len(s.clients))
		for _, client := range s.clients {
			if client.isAuthed() {
				clients = append(clients, client)
			}
		}
		s.mu.RUnlock()
		var notices sync.WaitGroup
		for _, client := range clients {
			notices.Add(1)
			go func() {
				defer notices.Done()
				s.sendTerminalEvent(client, "server_shutdown", struct{}{})
			}()
		}
		notices.Wait()
		for _, conn := range connections {
			shutdownErr = joinTCPShutdownError(shutdownErr, conn.Close())
		}
		if startup != nil {
			<-startup.done
		}
		if acceptDone != nil {
			<-acceptDone
		}
		s.connWG.Wait()
		shutdownErr = joinTCPShutdownError(shutdownErr, quicLn.close())
		// No handler can start another capture after this point. Drain lifecycle
		// audits before returning and allowing the database to close.
		if s.deps != nil && s.deps.Recorder != nil {
			if closer, ok := s.deps.Recorder.(interface{ Close() error }); ok {
				shutdownErr = joinTCPShutdownError(shutdownErr, closer.Close())
			}
		}
		s.roleRecordingMu.Lock()
		if s.recordingNoticeStop != nil {
			close(s.recordingNoticeStop)
		}
		s.roleRecordingMu.Unlock()
		s.recordingNoticeWG.Wait()
		s.completeShutdown(shutdownErr)
	}()
}

func closeTCPListener(listener net.Listener) error {
	if listener == nil {
		return nil
	}
	return listener.Close()
}

func joinTCPShutdownError(current, err error) error {
	if err == nil || errors.Is(err, net.ErrClosed) {
		return current
	}
	return errors.Join(current, err)
}

func (s *TCPServer) shutdownResult() error {
	s.lifecycleMu.Lock()
	defer s.lifecycleMu.Unlock()
	return s.shutdownErr
}

func (s *TCPServer) completeShutdown(closeErr error) {
	s.lifecycleMu.Lock()
	timedOut := s.shutdownTimedOut
	if !timedOut {
		s.shutdownErr = errors.Join(s.shutdownErr, closeErr)
	}
	s.lifecycleState = tcpLifecycleStopped
	s.shutdownDoneOK = true
	close(s.shutdownDone)
	s.lifecycleMu.Unlock()

	if timedOut && closeErr != nil {
		s.logger.Warn("TCP shutdown cleanup error after deadline", zap.Error(closeErr))
	}
}

// recordShutdownDeadline makes the first caller deadline the shared terminal
// result. Later callers cannot observe a successful result after an earlier
// bounded shutdown has already timed out.
func (s *TCPServer) recordShutdownDeadline(ctxErr error) error {
	s.lifecycleMu.Lock()
	defer s.lifecycleMu.Unlock()
	if s.shutdownDoneOK {
		return s.shutdownErr
	}
	if !s.shutdownTimedOut {
		if s.shutdownErr == nil {
			s.shutdownErr = ctxErr
		} else {
			s.shutdownErr = errors.Join(s.shutdownErr, ctxErr)
		}
		s.shutdownTimedOut = true
	}
	return s.shutdownErr
}

func (s *TCPServer) stopping() bool {
	s.lifecycleMu.Lock()
	defer s.lifecycleMu.Unlock()
	return s.lifecycleState >= tcpLifecycleStopping
}

func (s *TCPServer) shutdownTimeout() time.Duration {
	if s.cfg != nil && s.cfg.ShutdownTimeout > 0 {
		return s.cfg.ShutdownTimeout
	}
	return 30 * time.Second
}

// serveConn is deliberately the outermost handler boundary. handleConn's
// cleanup defers run first on a panic; only then does this wrapper log the
// fixed, non-payload panic metadata and retire lifecycle bookkeeping.
func (s *TCPServer) serveConn(ctx context.Context, conn net.Conn) {
	defer s.connWG.Done()
	defer s.releasePreauth(conn)
	defer func() {
		s.lifecycleMu.Lock()
		delete(s.acceptedConns, conn)
		s.lifecycleMu.Unlock()
	}()
	defer func() {
		if recovered := recover(); recovered != nil {
			s.logger.Error("TCP connection handler panic",
				zap.String("panic_type", fmt.Sprintf("%T", recovered)),
				zap.Stack("stack"),
			)
		}
	}()

	s.handleConn(ctx, conn)
}

// handleConn services a single client connection for its lifetime.
func (s *TCPServer) handleConn(ctx context.Context, conn net.Conn) {
	defer func() {
		if err := conn.Close(); err != nil && !errors.Is(err, net.ErrClosed) {
			s.logger.Debug("closing client connection", zap.Error(err))
		}
	}()

	// Bound the entire unauthenticated exchange, including TLS and blocked
	// replies. Incoming pings or partial frames must not renew this deadline.
	authTimeout := 10 * time.Second
	s.configMu.RLock()
	if timeout := s.cfg.ClientTimeoutSeconds; timeout > 0 && timeout < 10 {
		authTimeout = time.Duration(timeout) * time.Second
	}
	s.configMu.RUnlock()
	authDeadline := time.Now().Add(authTimeout)
	if err := conn.SetDeadline(authDeadline); err != nil {
		s.metricsSink().IncControlDisconnect(controlTransport(conn), string(netproto.ControlCloseLocal))
		return
	}
	authCtx, cancelAuth := context.WithDeadline(ctx, authDeadline)
	defer cancelAuth()
	passkeyWindowGranted := false
	powWindowGranted := false
	standbyWindowGranted := false

	_, web := conn.(webTransportConn)
	client := &Client{
		ID:         newClientID(),
		Conn:       conn,
		lastActive: time.Now(),
		gone:       make(chan struct{}),
	}
	client.webTransport.Store(web)
	if origin, ok := conn.(webOriginConn); ok {
		client.webOrigin = origin.WebOrigin()
	}
	client.noteReadWait()
	reader := activityReader{conn: conn, client: client}
	var closeReason netproto.ControlCloseReason
	defer func() {
		reason := closeReason
		recovered := recover()
		if recovered != nil {
			reason = netproto.ControlClosePanic
		} else if cause := client.closeCause.Load(); cause != nil {
			reason = *cause
		}
		if reason == "" {
			reason = netproto.ControlCloseLocal
		}
		s.metricsSink().IncControlDisconnect(controlTransport(conn), string(reason))
		if recovered != nil {
			panic(recovered) // serveConn owns panic logging and isolation
		}
	}()
	s.register(client)
	defer func() {
		// A resume of this session waits for its cleanup before reusing the ID.
		defer close(client.gone)
		client.readClose.Store(&closeReason)
		if s.deps != nil && s.deps.Authority != nil {
			// Keep the session discoverable until serialized cleanup marks it
			// revoked; account bans must also find connections already closing.
			s.onDisconnect(client)
			s.unregisterClient(client)
			return
		}
		s.unregisterClient(client)
		s.onDisconnect(client)
	}()

	s.logger.Info("client connected",
		zap.String("client_id", client.ID),
		zap.String("remote", conn.RemoteAddr().String()),
	)

	// Server-initiated keepalive: Ping every 15s; matching Pongs feed the
	// smoothed RTT reported in Client Info. It also closes silent clients.
	pingStop := make(chan struct{})
	pingDone := make(chan struct{})
	defer func() {
		close(pingStop)
		// A ping write can be blocked while the connection handler is leaving.
		// Closing the raw connection before waiting guarantees the child exits.
		_ = conn.Close()
		<-pingDone
	}()
	go s.servePingLoop(client, pingStop, pingDone)
	if s.beforeHandle != nil {
		s.beforeHandle()
	}

	for {
		select {
		case <-ctx.Done():
			closeReason = netproto.ControlCloseShutdown
			return
		case <-s.stopCh:
			closeReason = netproto.ControlCloseShutdown
			return
		default:
		}

		limit := uint32(netproto.MaxFrameSize)
		if !client.isAuthed() {
			limit = preauthFrameLimit
		}
		// The body buffer is pooled and released once dispatch returns:
		// handlers decode payloads synchronously (encoding/json copies) and
		// keep no reference to the frame (#3).
		frame, err := netproto.ReadFrameLimitPooled(reader, limit)
		if err != nil {
			closeReason = netproto.ControlReadCloseReason(err)
			if closeReason == netproto.ControlCloseReadTimeout && !authDeadline.IsZero() {
				closeReason = netproto.ControlCloseAuthTimeout
			}
			if errors.Is(err, io.EOF) || errors.Is(err, net.ErrClosed) {
				s.logger.Info("client disconnected",
					zap.String("reason", string(closeReason)),
				)
				return
			}
			s.logger.Warn("read frame error",
				zap.String("reason", string(closeReason)),
			)
			return
		}

		client.noteReceived(len(frame.Payload))
		if !authDeadline.IsZero() && !time.Now().Before(authDeadline) {
			frame.Release()
			closeReason = netproto.ControlCloseAuthTimeout
			return
		}

		// An accepted commit gets its own bounded completion window; the
		// standby deadline only cuts off when a commit may start.
		if !authDeadline.IsZero() && netproto.MessageType(frame.Type) == netproto.MsgHandoverCommit && client.inHandoverStandby() {
			cancelAuth()
			authDeadline = time.Now().Add(handoverCommitWindow)
			authCtx, cancelAuth = context.WithDeadline(ctx, authDeadline)
			defer cancelAuth()
			if err := conn.SetDeadline(authDeadline); err != nil {
				frame.Release()
				return
			}
		}
		requestCtx := ctx
		if !authDeadline.IsZero() {
			requestCtx = authCtx
		}
		// A slow handler stops this loop from reading; that is not silence.
		client.readWaitSince.Store(0)
		err = s.dispatch(requestCtx, client, frame)
		client.noteReadWait()
		msgType := frame.Type
		frame.Release()
		if err != nil {
			closeReason = dispatchCloseReason(err)
			s.logger.Warn("dispatch error",
				zap.String("client_id", client.ID),
				zap.String("msg_type", netproto.MessageType(msgType).String()),
				zap.Error(err),
			)
			return
		}
		// Android's credential chooser needs user interaction beyond the ordinary
		// ten-second handshake. Grant one bounded ceremony window; subsequent
		// challenges and pings cannot renew it or evade admission/request limits.
		if !authDeadline.IsZero() && !passkeyWindowGranted && client.isWebTransport() && !client.isAuthed() {
			if deadline := client.passkeyLoginDeadline(); deadline.After(authDeadline) {
				if authCtx.Err() != nil {
					return
				}
				cancelAuth()
				authDeadline = deadline
				authCtx, cancelAuth = context.WithDeadline(ctx, authDeadline)
				defer cancelAuth()
				passkeyWindowGranted = true
				if err := conn.SetDeadline(authDeadline); err != nil {
					return
				}
			}
		}
		// (#7) Solving an anti-raid challenge takes time on slow devices: the
		// first challenge on a connection extends the pre-auth deadline once,
		// to its expiry; later challenges cannot renew it.
		if !authDeadline.IsZero() && !powWindowGranted && !client.isAuthed() {
			if deadline := client.powLoginDeadline(); deadline.After(authDeadline) {
				if authCtx.Err() != nil {
					return
				}
				cancelAuth()
				authDeadline = deadline
				authCtx, cancelAuth = context.WithDeadline(ctx, authDeadline)
				defer cancelAuth()
				powWindowGranted = true
				if err := conn.SetDeadline(authDeadline); err != nil {
					return
				}
			}
		}
		// An update handover standby stays unauthenticated (and in its
		// pre-auth admission slot) until it commits or its window ends.
		if !authDeadline.IsZero() && !standbyWindowGranted && !client.isAuthed() {
			if deadline := client.handoverDeadline(); !deadline.IsZero() {
				if authCtx.Err() != nil {
					return
				}
				cancelAuth()
				authDeadline = deadline
				authCtx, cancelAuth = context.WithDeadline(ctx, authDeadline)
				defer cancelAuth()
				standbyWindowGranted = true
				if err := conn.SetDeadline(authDeadline); err != nil {
					return
				}
			}
		}
		if !authDeadline.IsZero() && client.isAuthed() {
			if authCtx.Err() != nil {
				return
			}
			if err := conn.SetDeadline(time.Time{}); err != nil {
				return
			}
			s.releasePreauth(conn)
			cancelAuth()
			authDeadline = time.Time{}
		}
	}
}

// dispatch routes a frame to the appropriate handler based on its type. Any
// command other than Authenticate and Ping is rejected until the client has
// authenticated.
func (s *TCPServer) dispatch(ctx context.Context, client *Client, f *netproto.Frame) error {
	mt := netproto.MessageType(f.Type)
	ctx = context.WithValue(ctx, requestOriginContextKey{}, mt)
	// A handover standby may only commit (or keep its connection alive).
	if client.inHandoverStandby() && mt != netproto.MsgHandoverCommit && mt != netproto.MsgPing && mt != netproto.MsgPong {
		return errHandoverUnavailable
	}
	if !client.isAuthed() && (mt == netproto.MsgAuthenticate || mt == netproto.MsgAuthSignature || mt == netproto.MsgDeviceRequest) {
		client.mu.Lock()
		client.authRequests++
		exhausted := client.authRequests > 16
		client.mu.Unlock()
		if exhausted {
			return errors.New("authentication request budget exhausted")
		}
	}

	if !client.isAuthed() {
		if handled, err := s.preauthGate(client, f, mt, time.Now()); handled {
			return err
		}
	}

	if !client.isAuthed() && mt != netproto.MsgAuthenticate && mt != netproto.MsgAuthSignature && mt != netproto.MsgPing &&
		mt != netproto.MsgDeviceRequest && mt != netproto.MsgHandoverCommit && mt != netproto.MsgPong {
		return s.sendErrorFor(client, mt, errCodeNotAuthenticated, "not authenticated")
	}
	if client.isAuthed() && !client.requestBudget.allow(mt, time.Now()) {
		return s.sendErrorFor(client, mt, errCodeMalformed, netproto.RequestRateLimitMessage)
	}
	if client.rulesBlocked() && !allowedWhileRulesPending[mt] {
		return s.sendErrorFor(client, mt, errCodePermissionDenied, "accept the server rules before continuing")
	}
	switch mt {
	case netproto.MsgSpokenNameGet:
		return s.handleSpokenNameGet(ctx, client, f)
	case netproto.MsgLinkPreviewRequest:
		return s.handleLinkPreview(ctx, client, f)
	case netproto.MsgRelayRequest:
		return s.handleRelay(ctx, client, f)
	case netproto.MsgChannelInviteRequest:
		return s.handleChannelInvite(ctx, client, f)
	case netproto.MsgDeviceRequest:
		return s.handleDeviceRequest(ctx, client, f)
	case netproto.MsgRoleChannelQuery:
		return s.handleRoleChannelQuery(ctx, client, f)
	case netproto.MsgRoleChannelChange:
		return s.handleRoleChannelChange(ctx, client, f)
	case netproto.MsgRoleQuery:
		return s.rolePolicyRead(ctx, client, func(ctx context.Context) error { return s.handleRoleQuery(ctx, client, f) })
	case netproto.MsgRoleMemberQuery:
		return s.rolePolicyRead(ctx, client, func(ctx context.Context) error { return s.handleRoleMembers(ctx, client, f) })
	case netproto.MsgRoleChange:
		return s.handleRoleChange(ctx, client, f)
	case netproto.MsgAccessCheck:
		return s.rolePolicyRead(ctx, client, func(ctx context.Context) error { return s.handleAccessCheck(ctx, client, f) })
	case netproto.MsgChannelAccessPreview:
		return s.rolePolicyRead(ctx, client, func(ctx context.Context) error { return s.handleChannelAccessPreview(ctx, client, f) })
	case netproto.MsgAuthenticate:
		return s.handleAuthenticate(ctx, client, f)
	case netproto.MsgAuthSignature:
		return s.handleAuthSignature(ctx, client, f)
	case netproto.MsgJoinChannel:
		return s.handleJoinChannel(ctx, client, f)
	case netproto.MsgMoveClient:
		return s.handleMoveClient(ctx, client, f)
	case netproto.MsgKickClient:
		return s.handleKickClient(ctx, client, f)
	case netproto.MsgChatSend:
		return s.handleChatSend(ctx, client, f)
	case netproto.MsgWebRTCOffer:
		return s.handleWebRTCOffer(ctx, client, f)
	case netproto.MsgMemberVoiceSet:
		return s.handleMemberVoiceSet(ctx, client, f)
	case netproto.MsgWebRTCAnswer:
		return s.handleWebRTCAnswer(ctx, client, f)
	case netproto.MsgICECandidate:
		return s.handleICECandidate(ctx, client, f)
	case netproto.MsgWhisperSet:
		return s.handleWhisperSet(ctx, client, f)
	case netproto.MsgPositionUpdate:
		return s.handlePositionUpdate(ctx, client, f)
	case netproto.MsgVideoQuality:
		return s.handleVideoQuality(ctx, client, f)
	case netproto.MsgVideoStreamControl:
		return s.handleVideoStreamControl(ctx, client, f)
	case netproto.MsgPollRequest:
		return s.handlePoll(ctx, client, f)
	case netproto.MsgDiscussionRequest:
		return s.handleDiscussion(ctx, client, f)
	case netproto.MsgWebhookRequest:
		return s.handleWebhook(ctx, client, f)
	case netproto.MsgConversationRequest:
		return s.handleConversation(ctx, client, f)
	case netproto.MsgCallRequest:
		return s.handlePrivateCall(ctx, client, f)
	case netproto.MsgPrioritySpeaker:
		return s.handlePrioritySpeaker(ctx, client, f)
	case netproto.MsgRecordingControl:
		return s.handleRecordingControl(ctx, client, f)
	case netproto.MsgFileTransferInit:
		return s.handleFileTransferInit(ctx, client, f)
	case netproto.MsgFileList:
		return s.handleFileList(ctx, client, f)
	case netproto.MsgFileDelete:
		return s.handleFileDelete(ctx, client, f)
	case netproto.MsgFileRename:
		return s.handleFileRename(ctx, client, f)
	case netproto.MsgFileVersions:
		return s.handleFileVersions(ctx, client, f)
	case netproto.MsgFileLink:
		return s.handleFileLink(ctx, client, f)
	case netproto.MsgServerIconSet:
		return s.handleServerIconSet(ctx, client, f)
	case netproto.MsgServerIconGet:
		return s.handleServerIconGet(ctx, client, f)
	case netproto.MsgServerBannerSet:
		return s.handleServerBannerSet(ctx, client, f)
	case netproto.MsgServerBannerGet:
		return s.handleServerBannerGet(ctx, client, f)
	case netproto.MsgSetStatus:
		return s.handleSetStatus(ctx, client, f)
	case netproto.MsgDisplayNameSet:
		return s.handleDisplayNameSet(ctx, client, f)
	case netproto.MsgVoiceQueueRequest:
		return s.handleVoiceQueue(ctx, client, f)
	case netproto.MsgAudioStateSet:
		return s.handleAudioStateSet(ctx, client, f)
	case netproto.MsgPoke:
		return s.handlePoke(ctx, client, f)
	case netproto.MsgServerInfoQuery:
		return s.handleServerInfoQuery(ctx, client, f)
	case netproto.MsgAvatarSet:
		return s.handleAvatarSet(ctx, client, f)
	case netproto.MsgAvatarGet:
		return s.handleAvatarGet(ctx, client, f)
	case netproto.MsgChannelIconSet:
		return s.handleChannelIconSet(ctx, client, f)
	case netproto.MsgChannelIconGet:
		return s.handleChannelIconGet(ctx, client, f)
	case netproto.MsgComplaint:
		return s.handleComplaint(ctx, client, f)
	case netproto.MsgScreenShare:
		return s.handleScreenShare(ctx, client, f)
	case netproto.MsgOlmAdmissionRequest:
		return s.handleOlmAdmission(ctx, client, f)
	case netproto.MsgOlmDirectoryRequest:
		return s.handleOlmDirectory(ctx, client, f)
	case netproto.MsgKeyPublish:
		return s.handleKeyPublish(ctx, client, f)
	case netproto.MsgKeyRequest:
		return s.handleKeyRequest(ctx, client, f)
	case netproto.MsgChatHistory:
		return s.handleChatHistory(ctx, client, f)
	case netproto.MsgChatEdit:
		return s.handleChatEdit(ctx, client, f)
	case netproto.MsgChatDelete:
		return s.handleChatDelete(ctx, client, f)
	case netproto.MsgChatPin:
		return s.handleChatPin(ctx, client, f)
	case netproto.MsgChatPins:
		return s.handleChatPins(ctx, client, f)
	case netproto.MsgChatKeyRequest:
		return s.handleChatKeyRequest(ctx, client, f)
	case netproto.MsgChatReact:
		return s.handleChatReact(ctx, client, f)
	case netproto.MsgChatFilterGet:
		return s.handleChatFilterGet(ctx, client, f)
	case netproto.MsgChatFilterSet:
		return s.handleChatFilterSet(ctx, client, f)
	case netproto.MsgTyping:
		return s.handleTyping(ctx, client, f)
	case netproto.MsgChatDelivered:
		return s.handleChatDelivered(ctx, client, f)
	case netproto.MsgChatRead:
		return s.handleChatRead(ctx, client, f)
	case netproto.MsgEmojiUpload:
		return s.handleEmojiUpload(ctx, client, f)
	case netproto.MsgEmojiList:
		return s.handleEmojiList(ctx, client, f)
	case netproto.MsgEmojiGet:
		return s.handleEmojiGet(ctx, client, f)
	case netproto.MsgEmojiDelete:
		return s.handleEmojiDelete(ctx, client, f)
	case netproto.MsgEmojiRename:
		return s.handleEmojiRename(ctx, client, f)
	case netproto.MsgServerConfigQuery:
		return s.handleServerConfigQuery(ctx, client, f)
	case netproto.MsgServerConfigSet:
		return s.handleServerConfigSet(ctx, client, f)
	case netproto.MsgMediaLimitsSet:
		return s.handleMediaLimitsSet(ctx, client, f)
	case netproto.MsgIngressShield:
		return s.handleIngressShield(ctx, client, f)
	case netproto.MsgPreKeyPublish:
		return s.handlePreKeyPublish(ctx, client, f)
	case netproto.MsgPreKeyQuery:
		return s.handlePreKeyQuery(ctx, client, f)
	case netproto.MsgClientInfoQuery:
		return s.handleClientInfoQuery(ctx, client, f)
	case netproto.MsgVoiceTelemetry:
		return s.handleVoiceTelemetry(ctx, client, f)
	case netproto.MsgAuditLog:
		return s.handleAuditLog(ctx, client, f)
	case netproto.MsgBanList:
		return s.handleBanList(ctx, client, f)
	case netproto.MsgRoleBanRemove:
		return s.handleRoleBanRemove(ctx, client, f)
	case netproto.MsgRoleChannelIconSet:
		return s.handleRoleChannelIconSet(ctx, client, f)
	case netproto.MsgComplaintList:
		return s.handleComplaintList(ctx, client, f)
	case netproto.MsgComplaintClear:
		return s.handleComplaintClear(ctx, client, f)
	case netproto.MsgServerRulesAccept:
		return s.handleServerRulesAccept(ctx, client, f)
	case netproto.MsgChannelSubscribe:
		return s.handleChannelSubscribe(ctx, client, f)
	case netproto.MsgPing:
		return s.handlePing(ctx, client, f)
	case netproto.MsgPong:
		client.notePong()
		return nil
	case netproto.MsgHandoverCommit:
		return s.handleHandoverCommit(ctx, client)
	case netproto.MsgGoodbye:
		client.updating.Store(goodbyeIsUpdate(f.Payload))
		client.saidGoodbye.Store(true)
		return nil
	default:
		s.logger.Warn("unknown message type",
			zap.String("client_id", client.ID),
			zap.Uint16("msg_type", f.Type),
		)
		return s.sendErrorFor(client, mt, errCodeUnknown, fmt.Sprintf("unknown message type %d", f.Type))
	}
}

// goodbyeIsUpdate reports whether a MsgGoodbye payload says the client quits
// to install an update. The reason is optional: an empty or unreadable
// payload is a plain goodbye.
func goodbyeIsUpdate(payload []byte) bool {
	var goodbye netproto.Goodbye
	return json.Unmarshal(payload, &goodbye) == nil && goodbye.Reason == netproto.GoodbyeReasonUpdate
}

// requestOriginContextKey keeps the immutable origin local to one dispatch
// call. Helpers already receive ctx, so forwarding it avoids mutable Client
// state while retaining explicit sendErrorFor origin arguments at every call
// site.
type requestOriginContextKey struct{}

func requestOrigin(ctx context.Context) netproto.MessageType {
	origin, _ := ctx.Value(requestOriginContextKey{}).(netproto.MessageType)
	return origin
}

// allowedWhileRulesPending is deliberately small: central dispatch denies new
// message types by default until the client accepts the current rules.
var allowedWhileRulesPending = map[netproto.MessageType]bool{
	netproto.MsgServerRulesAccept: true,
	netproto.MsgPing:              true,
	netproto.MsgPong:              true,
	netproto.MsgGoodbye:           true,
}

// servePingLoop contains the per-connection child goroutine so a panic there
// cannot escape the process or outlive handleConn's cleanup boundary.
func (s *TCPServer) servePingLoop(client *Client, stop <-chan struct{}, done chan<- struct{}) {
	defer close(done)
	defer func() {
		if recovered := recover(); recovered != nil {
			s.logger.Error("TCP ping loop panic",
				zap.String("panic_type", fmt.Sprintf("%T", recovered)),
				zap.Stack("stack"),
			)
		}
	}()
	s.pingLoop(client, stop)
}

// Server ping cadence (faster for a fast-heartbeat client, so its short read
// timeout never fires while a slow handler holds back the pong), how often a
// fast-heartbeat client's silence is checked, and the tick gap that means this
// process itself was paused.
const (
	serverPingInterval     = 15 * time.Second
	fastServerPingInterval = 3 * time.Second
	fastHeartbeatCheck     = time.Second
	fastHeartbeatStall     = 2 * time.Second
	pingWriteTimeout       = roleWriteCeiling
)

// monoEpoch anchors readWaitSince on the monotonic clock, so a wall-clock
// step cannot make every fast-heartbeat client look silent.
var monoEpoch = time.Now()

// noteReadWait records that the read loop received bytes or is waiting again.
func (c *Client) noteReadWait() {
	c.readWaitSince.Store(int64(time.Since(monoEpoch)) + 1) // never 0, which means dispatching
}

// activityReader stamps readWaitSince whenever a read returns data. Over TLS
// that is once per decrypted record (up to 16 KiB), so a large frame arriving
// over a slow link still counts as activity record by record.
type activityReader struct {
	conn   net.Conn
	client *Client
}

func (r activityReader) Read(p []byte) (int, error) {
	n, err := r.conn.Read(p)
	if n > 0 {
		r.client.noteReadWait()
	}
	return n, err
}

// fastHeartbeatLost reports a fast-heartbeat client whose read loop has been
// waiting without data for longer than netproto.FastHeartbeatTimeout.
func (c *Client) fastHeartbeatLost(now time.Time) (time.Duration, bool) {
	// Armed is read first: arming happens while dispatching (readWaitSince 0),
	// so an older wait can never be judged under the fast rule.
	if !c.fastHeartbeat.Load() {
		return 0, false
	}
	since := c.readWaitSince.Load()
	if since == 0 || c.inHandoverStandby() {
		return 0, false
	}
	idle := now.Sub(monoEpoch) - time.Duration(since)
	return idle, idle > netproto.FastHeartbeatTimeout
}

// pingLoop sends a server-initiated Ping every 15s (3s on the fast heartbeat)
// until stopped; matching Pongs feed the client's smoothed RTT. A client on
// the fast heartbeat is closed as soon as it falls silent (fastHeartbeatLost);
// others only after client_timeout_seconds without a frame. Ping writes are
// bounded by pingWriteTimeout, so a stalled write pauses the checks briefly at
// most, and a write that times out closes the connection itself.
func (s *TCPServer) pingLoop(client *Client, stop <-chan struct{}) {
	ticker := time.NewTicker(fastHeartbeatCheck)
	defer ticker.Stop()
	lastPing := time.Now()
	lastTick := lastPing
	for {
		select {
		case <-stop:
			return
		case <-s.stopCh:
			return
		case <-ticker.C:
			// The tick's own timestamp hides delivery delay, so measure the
			// pause from the processing time. A paused process (GC, VM) froze
			// every read loop too: skip one round of both checks so the
			// buffered bytes are read before anyone is judged.
			now := time.Now()
			stalled := now.Sub(lastTick) > fastHeartbeatStall
			lastTick = now
			s.configMu.RLock()
			timeout := s.cfg.ClientTimeoutSeconds
			s.configMu.RUnlock()
			if idle, lost := client.fastHeartbeatLost(now); lost && timeout > 0 && !stalled {
				client.markCloseCause(netproto.ControlCloseServerInactivity)
				s.logger.Info("control connection closed",
					zap.String("reason", string(netproto.ControlCloseServerInactivity)),
					zap.Int64("idle_ms", idle.Milliseconds()),
					zap.Bool("fast_heartbeat", true),
				)
				_ = client.Conn.Close()
				return
			}
			interval := serverPingInterval
			if client.fastHeartbeat.Load() {
				interval = fastServerPingInterval
			}
			if now.Sub(lastPing) < interval {
				continue
			}
			lastPing = now
			last := client.lastActivity()
			if idle := time.Since(last); !stalled && timeout > 0 && !last.IsZero() && idle > time.Duration(timeout)*time.Second {
				client.markCloseCause(netproto.ControlCloseServerInactivity)
				s.logger.Info("control connection closed",
					zap.String("reason", string(netproto.ControlCloseServerInactivity)),
					zap.Int64("idle_ms", idle.Milliseconds()),
					zap.Int("timeout_seconds", timeout),
				)
				_ = client.Conn.Close()
				return
			}
			client.notePingSent()
			ctx, cancel := context.WithTimeout(context.Background(), pingWriteTimeout)
			// A failed write closed the connection (or only skipped this ping
			// behind a busy writer); handleConn stops the loop either way.
			_ = s.writeMessageInContext(ctx, client, netproto.MsgPing, netproto.Ping{})
			cancel()
		}
	}
}

// onDisconnect performs the post-disconnect cleanup for an authenticated
// client: remove it from the state manager and the broadcaster, announce the
// departure to the remaining clients, and trigger the temp-channel cleanup
// check for the channel it left.
func (s *TCPServer) onDisconnect(client *Client) {
	if clientID, pending := client.dropHandover(); pending {
		s.resume.endHandover(clientID, client)
	}
	if s.deps != nil && s.deps.Relay != nil {
		s.deps.Relay.Remove(client.ID)
	}
	if !client.needsDisconnectCleanup() || s.deps == nil {
		// Already removed (a kick or ban cleans up itself): never resumable.
		s.resume.revoke(client)
		return
	}
	if s.deps.Authority != nil && s.deps.FileTransfer != nil {
		s.deps.FileTransfer.RevokeTransfers(func(p filetransfer.Principal, _ int64, _ string) bool {
			return p.SessionID != client.ID
		})
	}

	var channelID int64
	var wasInvisible bool
	var alreadyCleaned bool
	// Revoked before this cleanup (kick, ban, removal, device revocation):
	// such a session never keeps its place for a resume.
	revoked := client.sessionRevoked()
	departure := client.departureReason()
	kept := false
	func() {
		if s.deps.Authority != nil {
			s.roleMetadataMu.Lock()
			defer s.roleMetadataMu.Unlock()
			client.lockRoleAction()
			defer client.unlockRoleAction()
		}
		if !client.needsDisconnectCleanup() {
			alreadyCleaned = true
			return
		}
		if s.deps.Authority != nil {
			client.revokeSession()
			s.unregisterClient(client)
		}
		if s.deps.State != nil {
			var removed *state.Client
			if s.deps.Channels != nil {
				removed, _ = s.deps.Channels.RemoveClient(client.ID)
			} else {
				removed, _ = s.deps.State.RemoveClient(client.ID)
			}
			if removed != nil {
				channelID = removed.ChannelID
				wasInvisible = s.deps.State.PresenceHidden(removed)
				// Recorded before the user_left broadcast so its snapshots carry the reason.
				if key, _ := client.presenceSessionKey(); key != "" {
					now := time.Now()
					departure = client.departureReason()
					if reason := s.parkSession(client, removed, departure, revoked, now); reason != "" {
						departure, kept = reason, true
					} else if departure == netproto.DepartureUpdating {
						departure = "" // not kept: an ordinary leave, no "updating" place
					}
					s.presence.noteDeparture(client.ID, key, departure, channelID, wasInvisible, now)
					// A session taken over by its own resume needs no kept place.
					if (departure == netproto.DepartureUpdating || departure == netproto.DepartureReconnecting) && !client.resumeTakeover.Load() {
						ghost := updatingGhost(removed)
						// A desktop (fast heartbeat armed) dropped without a goodbye (shutdown,
						// crash, silence) is announced at once; the 2 min grace only keeps its
						// place for a resume. Phones drop on every screen lock: they stay quiet.
						ghost.LostAloud = departure == netproto.DepartureReconnecting && client.fastHeartbeat.Load()
						s.presence.noteUpdating(key, ghost, departure, wasInvisible, now)
						id, uniqueID, nickname := client.ID, client.UniqueID, client.nickname()
						time.AfterFunc(presenceUpdateWindow, func() { s.expireUpdatingDeparture(key, id, uniqueID, nickname, now) })
					}
				}
			}
		}
		// Remove voice metadata in the same membership critical section. Key
		// rotation below acquires Authority and must run after releasing it.
		s.mediaSeats.release(client.ID)
		if s.deps.Voice != nil {
			if err := s.deps.Voice.ClosePeer(client.ID); err != nil {
				s.logger.Warn("voice session teardown failed", zap.String("client_id", client.ID), zap.Error(err))
			}
		}
		client.markDisconnectCleaned()
	}()
	// Released again outside the membership section: a seat taken by a request
	// that raced the cleanup (no Authority locks) never outlives the session.
	s.mediaSeats.release(client.ID)
	if alreadyCleaned {
		s.resume.revoke(client)
		return
	}
	if !kept {
		s.resume.revoke(client)
	}
	s.forgetVoiceConnecting(client.ID)
	s.disconnectPrivateCall(client.ID)

	if s.deps.Broadcast != nil {
		s.deps.Broadcast.Unregister(client.ID)
		// A session taken over by its resume continues at once under the same
		// client ID, so its departure stays silent.
		switch {
		// Only while the session was actually parked for that resume: a
		// takeover that gave up must not leave a member nobody saw leave.
		case kept && client.resumeTakeover.Load():
		case wasInvisible:
			// Invisible users were never visible to non-admins; their leave
			// is admin-only too (381).
			s.broadcastToAdmins(context.Background(), eventUserLeft, userEvent{
				ClientID: client.ID,
				UniqueID: client.UniqueID,
				Nickname: client.nickname(),
				Reason:   departure,
			}, client.UniqueID)
		default:
			s.broadcastEvent(eventUserLeft, userEvent{
				ClientID: client.ID,
				UniqueID: client.UniqueID,
				Nickname: client.nickname(),
				Reason:   departure,
			})
		}
	}

	// Rotate the chat key of the channel the client left (4b).
	if channelID != 0 {
		s.rotateScopeKey(context.Background(), channelID)
	}

}

// --- helpers ---------------------------------------------------------------

// dispatchCloseReason separates a failed reply write from a request the
// server refused to process.
func dispatchCloseReason(err error) netproto.ControlCloseReason {
	var networkError net.Error
	if errors.Is(err, net.ErrClosed) || errors.Is(err, io.ErrClosedPipe) || errors.As(err, &networkError) {
		return netproto.ControlWriteCloseReason(err)
	}
	return netproto.ControlCloseProtocolError
}

// markCloseCause records why the server is closing this connection. The
// first cause wins, so a later generic close cannot overwrite a specific one.
func (c *Client) markCloseCause(reason netproto.ControlCloseReason) {
	c.closeCause.CompareAndSwap(nil, &reason)
}

// controlTransport is the bounded metric label for a control connection.
func controlTransport(conn net.Conn) string {
	if _, web := conn.(webTransportConn); web {
		return "ws"
	}
	if _, ok := conn.(*quicConn); ok {
		return "quic"
	}
	return "tcp"
}

// metricsSink returns the configured metrics sink, or a no-op when none is
// wired.
func (s *TCPServer) metricsSink() metrics.Sink {
	if s.deps == nil || s.deps.Metrics == nil {
		return metrics.Noop{}
	}
	return s.deps.Metrics
}

// writeMessage encodes and writes a single message to the client connection.
// Writes are serialized per client so handler replies and broadcast events
// never interleave on the wire.
func (s *TCPServer) writeMessage(client *Client, mt netproto.MessageType, msg any) error {
	return s.writeMessageInContext(context.Background(), client, mt, msg)
}

func (s *TCPServer) writeMessageInContext(ctx context.Context, client *Client, mt netproto.MessageType, msg any) error {
	frame, err := netproto.Encode(mt, msg)
	if err != nil {
		return err
	}
	return s.writeFrameInContext(ctx, client, frame)
}

func (s *TCPServer) writeFrameInContext(ctx context.Context, client *Client, frame *netproto.Frame) error {
	// Waiting for a busy writer and the write itself share one ceiling: a
	// broadcast queued behind a stalled connection holds the authorization
	// lease, and an unbounded wait would block revocation (kicks, role changes).
	lockCtx := ctx
	if s.deps != nil && s.deps.Authority != nil {
		var cancel context.CancelFunc
		lockCtx, cancel = context.WithTimeout(ctx, roleWriteCeiling)
		defer cancel()
	}
	if err := client.wmu.LockContext(lockCtx); err != nil {
		// Another write to this client was stuck for the whole write ceiling:
		// it fell behind, and the frame dropped here would leave it with a
		// stale view. Close it so it resyncs. A caller's own shorter deadline
		// or cancellation only skips this write; a slow but healthy link may
		// legitimately hold the writer for up to the ceiling.
		if errors.Is(err, context.DeadlineExceeded) && ctx.Err() == nil && client.Conn != nil {
			client.markCloseCause(netproto.ControlCloseWriteTimeout)
			_ = client.Conn.Close()
		}
		return err
	}
	defer client.wmu.Unlock()
	return s.writeFrameLocked(lockCtx, client, frame)
}

// roleWriteCeiling bounds each role-mode write, including waiting for the
// connection's writer, so no write holds an authorization lease indefinitely.
const roleWriteCeiling = 5 * time.Second

// writeFrameLocked requires client.wmu. Authentication takes that lock before
// reading its configuration baseline, so queued updates cannot overtake it.
func (s *TCPServer) writeFrameLocked(ctx context.Context, client *Client, frame *netproto.Frame) error {
	if err := ctx.Err(); err != nil {
		return err
	}
	// Explicit operation/reply deadlines also apply in legacy mode. Role-mode
	// writes additionally have a five-second ceiling so they cannot hold an
	// authorization lease indefinitely and prevent revocation.
	deadline, _ := ctx.Deadline()
	if s.deps != nil && s.deps.Authority != nil {
		ceiling := time.Now().Add(roleWriteCeiling)
		if deadline.IsZero() || ceiling.Before(deadline) {
			deadline = ceiling
		}
	}
	if !deadline.IsZero() {
		if err := client.Conn.SetWriteDeadline(deadline); err != nil {
			return err
		}
		defer func() { _ = client.Conn.SetWriteDeadline(time.Time{}) }()
	}
	if err := netproto.WriteFrame(client.Conn, frame); err != nil {
		reason := netproto.ControlWriteCloseReason(err)
		s.logger.Warn("write error",
			zap.String("reason", string(reason)),
			zap.String("msg_type", netproto.MessageType(frame.Type).String()),
		)
		// A timed-out write may have sent part of the frame, so the stream is
		// unusable; closing it also stops later writes from stalling again.
		client.markCloseCause(reason)
		_ = client.Conn.Close()
		return err
	}
	client.noteSent(len(frame.Payload))
	return nil
}

// sendErrorFor writes an Error frame explicitly correlated to one inbound
// request. The origin travels as an immutable argument; it is never stored on
// Client, so concurrent dispatches cannot leak one request's origin into
// another response.
func (s *TCPServer) sendErrorFor(client *Client, origin netproto.MessageType, code uint16, message string) error {
	errMsg := netproto.Error{Code: code, Message: message, OriginType: uint16(origin)}
	return s.writeMessage(client, netproto.MsgError, errMsg)
}

// sendMetadataErrorFor is sendErrorFor while holding roleMetadataMu, which
// every other delivery waits for: it shares their short write ceiling.
func (s *TCPServer) sendMetadataErrorFor(client *Client, origin netproto.MessageType, code uint16, message string) error {
	return s.writeMetadataReply(client, netproto.MsgError, netproto.Error{Code: code, Message: message, OriginType: uint16(origin)})
}

// sendGlobalError is for asynchronous server-originated failures, which have
// no inbound request to correlate.
func (s *TCPServer) sendGlobalError(client *Client, code uint16, message string) error {
	return s.writeMessage(client, netproto.MsgError, netproto.Error{Code: code, Message: message})
}

// register adds a client to the registry.
func (s *TCPServer) register(c *Client) {
	s.mu.Lock()
	s.clients[c.ID] = c
	s.mu.Unlock()
	c.attachDeviceIndex(s.deviceSessions)
}

// unregister removes a client from the registry.
func (s *TCPServer) unregister(id string) {
	s.mu.Lock()
	c := s.clients[id]
	delete(s.clients, id)
	s.mu.Unlock()
	if c != nil {
		c.detachDeviceIndex()
		s.forgetSpoolWaits(c)
	}
}

// unregisterClient removes c only while it still owns its ID: a resumed
// session may already have taken the ID over.
func (s *TCPServer) unregisterClient(c *Client) {
	s.mu.Lock()
	owned := s.clients[c.ID] == c
	if owned {
		delete(s.clients, c.ID)
	}
	s.mu.Unlock()
	if owned {
		c.detachDeviceIndex()
	}
	s.forgetSpoolWaits(c)
}

// clientCount returns the number of registered connections (217).
func (s *TCPServer) clientCount() int {
	s.mu.RLock()
	defer s.mu.RUnlock()
	return len(s.clients)
}

// clientByID returns the registered client with the given ID, if any.
func (s *TCPServer) clientByID(id string) (*Client, bool) {
	s.mu.RLock()
	defer s.mu.RUnlock()
	c, ok := s.clients[id]
	return c, ok
}

// clientByUniqueID returns the registered, authenticated client with the
// given unique ID, if any.
func (s *TCPServer) clientByUniqueID(uniqueID string) (*Client, bool) {
	s.mu.RLock()
	defer s.mu.RUnlock()
	for _, c := range s.clients {
		if c.uniqueID() == uniqueID {
			return c, true
		}
	}
	return nil, false
}

// sessionIDsByUniqueID returns the client IDs of every registered session for
// the given unique ID. A principal may hold several sessions (linked devices),
// so a visibility check must consider all of them, not just the first match.
func (s *TCPServer) sessionIDsByUniqueID(uniqueID string) []string {
	s.mu.RLock()
	defer s.mu.RUnlock()
	var ids []string
	for _, c := range s.clients {
		if c.uniqueID() == uniqueID {
			ids = append(ids, c.ID)
		}
	}
	return ids
}

// newClientID returns a short random hex identifier suitable for logging and
// registry keys. It is not a security-sensitive value.
func newClientID() string {
	var b [8]byte
	if _, err := rand.Read(b[:]); err != nil {
		// Fallback to a timestamp-based ID if crypto/rand fails.
		return fmt.Sprintf("c-%x", time.Now().UnixNano())
	}
	return "c-" + hex.EncodeToString(b[:])
}
