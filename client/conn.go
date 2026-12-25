// conn.go implements the noxa control-protocol connection manager for the
// client: dial, authenticate (password path), frame read loop, and event
// fan-out to the Wails frontend. All server state lives here; the frontend
// is a dumb UI fed by Wails runtime events.
package main

import (
	"context"
	"crypto/tls"
	"encoding/json"
	"errors"
	"fmt"
	"log"
	"net"
	"slices"
	"strings"
	"sync"
	"sync/atomic"
	"time"

	wailsRuntime "github.com/wailsapp/wails/v2/pkg/runtime"

	"noxa/internal/auth"
	"noxa/internal/framecrypt"
	"noxa/internal/netproto"
	"noxa/internal/tlscert"
	"noxa/internal/version"
)

// eventSink receives backend events: the Wails runtime in production, a
// recorder in tests.
type eventSink interface {
	Emit(name string, payload any)
}

// wailsSink forwards events to the Wails runtime.
type wailsSink struct {
	ctx context.Context
}

// Emit implements eventSink.
func (s wailsSink) Emit(name string, payload any) {
	if s.ctx != nil {
		wailsRuntime.EventsEmit(s.ctx, name, payload)
	}
}

// connManager owns the control-channel connection and its read loop.
type connManager struct {
	outboxServer *chatOutboxServer // last authenticated storage binding; survives transport teardown
	sink         eventSink
	lookupSRV    srvLookup // nil uses the system resolver; injectable for DNS tests

	// tabID identifies the owning server tab (281). Empty means the legacy
	// single-connection manager (tests, headless tools): events go out under
	// their plain names. Tabbed managers route through tabSink, which journals
	// state events for replay and also forwards active-tab events under their
	// plain names.
	tabID string

	// revocationNotices are device revocations already reported this session
	// (uid + "\x00" + device); revocationBaseline marks accounts whose first
	// device list this session was taken as the starting point (38).
	revocationNotices  map[string]bool
	revocationBaseline map[string]bool

	mu                             sync.Mutex
	writeMu                        sync.Mutex
	displayNameMu                  sync.Mutex
	audioStateMu                   sync.Mutex
	supportsAudioState             bool
	supportsLobbyPrivacy           bool
	lobbyPrivacyApplied            bool
	lobbyPrivacyPreference         func() bool
	reconcileLobbyPrivacy          func() error
	supportsVoiceTelemetry         bool
	supportsStreamVideoQuality     bool
	supportsStreamDiagnostics      bool
	supportsStreamSourceQuality    bool
	supportsStreamCodec            bool
	supportsStreamHEVC             bool
	supportsStreamCodecRefresh     bool
	supportsStreamReceiverRecovery bool
	// supportsConversationActivity gates private-group typing and shared read
	// receipts: an older server would relay a group typing frame as global.
	supportsConversationActivity bool
	conn                         net.Conn
	connEpoch                    uint64
	addr                         string // control address (tab info)
	clientID                     string
	// resumeToken continues this session after a lost connection or an
	// update restart. Memory only: never persisted or given to the renderer.
	resumeToken string
	// supportsHandover: the server keeps an update handover login in standby
	// until it commits (handover_v1).
	supportsHandover bool
	// fastHeartbeat: the server watches this connection's fast heartbeat
	// (heartbeat_fast_v1), so ping every netproto.FastHeartbeatInterval.
	fastHeartbeat bool
	// handoverBegin, set only on an update handover login, is called once the
	// server holds the login in standby; true commits it.
	handoverBegin func() bool
	// handoverCommitted: the server accepted this login's handover commit, so
	// the session lives here now even if the connection setup fails later.
	handoverCommitted   bool
	uniqueID            string
	deviceID            string              // linked device of this session (devices_v1)
	callMediaCache      callMediaStateCache // call state behind call media-key targets (#12)
	callSignalMu        sync.Mutex          // paces call signals (paceCallSignal)
	callSignalNext      time.Time
	supportsDevices     bool
	supportsWebLogin    bool
	supportsLinkPreview bool
	supportsSpokenNames bool
	supportsShield      bool
	supportsDMDevices   bool                      // per-device direct messages (dm_devices_v1)
	activityReportedAt  time.Time                 // last input report (devices_v1)
	deviceLinks         map[string]deviceLinkKeys // links created by this session
	nickname            string
	displayName         string // requested public name; separate from the account login
	isGuest             bool
	// keyless: an ephemeral "guest:" session without an identity key (only a
	// third-party client can get one: the desktop always signs in with its key).
	keyless bool
	// supportsMediaE2EE: the server requires end-to-end encrypted channel
	// media and supports its key transport (Task 2).
	supportsMediaE2EE bool
	// Native screen share (native_share.go): server capability, the running
	// share and the mirrored "self|screen" media keys of this session.
	supportsNativeMediaPeer bool
	nativeShare             *nativeShare
	nativeKeyring           *framecrypt.Encryptor
	nativeAudioKeyring      *framecrypt.Encryptor
	nativeCallKeys          *nativeCallKeys // the private call's "self|screen" keys
	detachedNative          []*nativeShare  // detached with their connection, closed by finishDetach
	// mediaKeyFailures: when each key send failure code was last logged.
	mediaKeyFailures map[string]time.Time
	// ratchetWake: the server's olm_pending doorbell wakes the drain loop.
	ratchetWake        chan struct{}
	authorizationModel string
	closed             bool
	reconnectTerminal  bool // authenticated rejection or trust failure; guarded by mu
	// The latest snapshot is replayed when a tab becomes active.
	lastSnapshot string
	// lastSubscriptions is the newest authoritative subscription set (312).
	lastSubscriptions string
	// rulesPending remembers a prompt on this connection until its acceptance ACK.
	rulesPending bool
	// iceServers are the ICE servers delivered by the server in the
	// AuthResponse (nil = use client defaults).
	iceServers          []netproto.ICEServer
	managedRelay        bool
	recommendedVersion  string // the server's recommended client version from AUTH
	relayLease          netproto.RelayResponse
	relayRefreshAt      time.Time
	mediaLimits         netproto.MediaLimits
	mediaLimitsRevision uint64
	// motd is the server's message of the day from the AuthResponse
	// ("" when unset); surfaced in chat once per connect (133).
	motd string

	// id is the client's Ed25519 identity (nil = load lazily on connect;
	// tests inject a temp one).
	id *identity

	// E2EE chat (wave 4b): peer key cache + per-scope channel keys.
	pubKeys           *pubKeyCache
	legacyDMs         legacyDMReplay
	scopeKeys         *scopeKeyStore
	confirmPeerChange func(server, uid, oldFingerprint, newFingerprint string) bool
	decryptSem        chan struct{}

	// attachmentSlotCh limits concurrent attachment downloads (see attachmentSlots).
	attachmentSlotsOnce sync.Once
	attachmentSlotCh    chan struct{}

	// dmDevices caches verified device lists per account (dm_devices_v1).
	dmDevices dmDeviceCache
	// dmChanges persists a received direct-message edit or deletion and
	// returns the conversation it belongs to; set once by the App for tab
	// managers, nil otherwise.
	dmChanges func(m *connManager, peer string, c dmChange) string
	// ratchetCfg overrides the noxa-olm-v1 session configuration (tests:
	// in-memory transports, store dir, protection). Every authenticated
	// session uses the new protocol (ratchetDefault); supportsOlm records the
	// server's capability. ratchetSess is the consumer of the current
	// (conn, epoch); ratchetProject persists its records (App): one live
	// record, or the whole archive replayed at session start.
	ratchetCfg     *ratchetConfig
	ratchetDefault bool
	supportsOlm    bool
	ratchetSess    *ratchetSession
	ratchetProject func(m *connManager, records []RatchetRecord, isNew bool)
	// dmTTL returns a direct conversation's disappearing-messages timer
	// (App, dm_disappearing.go); nil = off.
	dmTTL func(peer string) int64
	// ratchetControls receive delivered media controls (ratchet_control.go).
	ratchetControls []func(RatchetControl)
	controlQueue    []RatchetControl
	// mediaRoster is the roster media keys may be sent to (media_roster.go):
	// client ID -> session; mediaRosterLast the channels of sessions that left.
	mediaRoster     map[string]mediaRosterEntry
	mediaRosterLast map[string]int64
	controlRunning  bool
	// ratchetEdits maps an uncertain edit operation (peer, ref, text) to its
	// logical ID until it is accepted, so a retry resolves it.
	ratchetEdits sync.Map
	// ratchetStartErr is the last session-start failure of the current
	// connection (surfaced on waiting outbox entries); ratchetStartAt bounds
	// background retries.
	ratchetStartErr     error
	ratchetStartAt      time.Time
	ratchetStartingConn net.Conn // single-flight per connection

	// debugFrames tees frame summaries to the "debug_frame" event (327 debug
	// console) when enabled.
	debugFrames bool

	// Transport security (wave 4a): TLS with TOFU fingerprint pinning.
	// quicDisabled reports the user's "use QUIC" setting; nil means enabled.
	quicDisabled func() bool
	// allowPlaintext permits falling back to plaintext for dev servers.
	// knownServers nil disables verification (tests, tools).
	allowPlaintext bool
	knownServers   *knownServers
	// tlsUsed/fingerprint/newServer describe the current connection for the
	// UI ("connected via TLS, fingerprint …, first seen"). The certificate
	// validity window is retained separately so the UI can warn about a local
	// clock that is too far outside it without weakening TOFU verification.
	tlsUsed             bool
	fingerprint         string
	peerCertificateDER  []byte
	newServer           bool
	certNotBefore       time.Time
	certNotAfter        time.Time
	certValidityTrusted bool

	// The wire protocol has no request ID, so same-reply-type requests remain
	// serialized. Servers attach Error.OriginType, letting an error for
	// a fire-and-forget command stay global instead of failing this request.
	// Timed-out background reads keep their reply slot until drained; other
	// timeouts close the transport. Late replies cannot satisfy new requests.
	requestGatesMu sync.Mutex
	requestGates   map[netproto.MessageType]*sync.Mutex
	pending        map[netproto.MessageType]pendingRequest
	// beforeDispatchLock is a test-only barrier used to prove that an already
	// parsed frame cannot race a replacement connection's waiter.
	beforeDispatchLock func()
	transfers          transferRegistry
	downloads          downloadHistory
	progress           transferProgressReporter
	// transferEpoch and acceptingTransfers bind data-port workers to one
	// authenticated control connection. A disconnect flips the gate before
	// transfer entries are detached, so a worker that finishes dialing cannot
	// register an orphan into a later reconnect.
	transferEpoch      uint64
	acceptingTransfers bool

	// The defaults keep an idle connected control channel alive while making a
	// peer that stops responding fail in bounded time. Tests may shorten them.
	heartbeatInterval time.Duration
	probeUntil        time.Time // pending liveness probe; any frame clears it
	// deadlineMu serializes computing and applying the read deadline between
	// the read loop and a liveness probe. Lock it before mu, never inside.
	deadlineMu          sync.Mutex
	readTimeout         time.Duration
	writeTimeout        time.Duration
	requestDrainTimeout time.Duration
}

type requestResult struct {
	frame *netproto.Frame
	err   error
}

type pendingRequest struct {
	request    netproto.MessageType
	reply      netproto.MessageType
	result     chan requestResult
	abandoned  bool
	drainTimer *time.Timer
}

const (
	defaultHeartbeatInterval = 15 * time.Second
	defaultReadTimeout       = 45 * time.Second
	defaultWriteTimeout      = 10 * time.Second
	// minUploadBytesPerSecond extends a frame's write deadline by its size.
	minUploadBytesPerSecond = 4096
	// fastReadTimeout replaces the read timeout on a fast-heartbeat connection,
	// whose server answers a ping every 1.5 s. It stays above the server's own
	// 5 s window and tolerates a slow server handler delaying the pong.
	fastReadTimeout = 10 * time.Second
)

func newConnManager(wailsCtx context.Context) *connManager {
	m := &connManager{
		sink:                wailsSink{ctx: wailsCtx},
		confirmPeerChange:   frontendPeerConfirmation(wailsCtx),
		pending:             make(map[netproto.MessageType]pendingRequest),
		requestGates:        make(map[netproto.MessageType]*sync.Mutex),
		heartbeatInterval:   defaultHeartbeatInterval,
		readTimeout:         defaultReadTimeout,
		writeTimeout:        defaultWriteTimeout,
		requestDrainTimeout: 10 * time.Second,
		pubKeys:             newPubKeyCache(),
		scopeKeys:           newScopeKeyStore(),
		decryptSem:          make(chan struct{}, maxAsyncDecrypts),
		ratchetWake:         make(chan struct{}, 1),
	}
	// Media keys are relayed to the frontend from the first session on.
	m.ratchetControls = append(m.ratchetControls, m.relayMediaKey)
	return m
}

// identity returns the client's key pair, loading or generating it lazily.
func (m *connManager) identity() (*identity, error) {
	m.mu.Lock()
	defer m.mu.Unlock()
	if m.id != nil {
		return m.id, nil
	}
	id, err := loadOrCreateIdentity()
	if err != nil {
		return nil, err
	}
	m.id = id
	return id, nil
}

// dialEndpoint dials the control channel with TLS and verifies the
// certificate fingerprint against the TOFU store: first-seen servers are
// accepted and pinned; a changed fingerprint fails hard
// (errFingerprintMismatch). When the server does not speak TLS, it falls
// back to plaintext only if allowPlaintext is set and the server has no TLS
// pin: an attacker who breaks the handshake of a known TLS server must not be
// able to downgrade the session to cleartext.
func (m *connManager) dialEndpoint(ctx context.Context, addr, trustAddr string) (net.Conn, error) {
	m.mu.Lock()
	ks := m.knownServers
	// A failed redial must not leave certificate metadata from an earlier
	// transport available to diagnostics.
	m.tlsUsed = false
	m.fingerprint = ""
	m.peerCertificateDER = nil
	m.newServer = false
	m.certNotBefore = time.Time{}
	m.certNotAfter = time.Time{}
	m.certValidityTrusted = false
	m.mu.Unlock()
	canonicalAddr := ""
	if ks != nil {
		var err error
		canonicalAddr, err = normalizeServerAddr(trustAddr)
		if err != nil {
			return nil, trustStoreUnavailable("normalize server address %q: %v", addr, err)
		}
	}
	useQUIC := m.quicDisabled == nil || !m.quicDisabled()
	dialed := dialPinned(ctx, addr, ks, canonicalAddr, useQUIC)
	conn, err := dialed.conn, dialed.err
	fingerprint, peerCertificateDER, firstSeen := dialed.fingerprint, dialed.certDER, dialed.firstSeen
	certNotBefore, certNotAfter := dialed.notBefore, dialed.notAfter
	if err == nil {
		if ks != nil && firstSeen {
			if err := ks.trust(canonicalAddr, fingerprint); err != nil {
				_ = conn.Close()
				return nil, fmt.Errorf("pinning server fingerprint: %w", err)
			}
		}
		m.mu.Lock()
		m.tlsUsed = true
		m.fingerprint = fingerprint
		m.peerCertificateDER = append([]byte(nil), peerCertificateDER...)
		m.newServer = firstSeen
		m.certNotBefore = certNotBefore
		m.certNotAfter = certNotAfter
		// Retain dates only when the certificate fingerprint was accepted by
		// the TOFU store. Pinning authenticates continuity, not the dates as a
		// time source; the dates are used only for a conditional advisory.
		m.certValidityTrusted = ks != nil
		m.mu.Unlock()
		return conn, nil
	}
	tlsErr := err
	if errors.Is(tlsErr, errFingerprintMismatch) {
		m.mu.Lock()
		m.tlsUsed = true
		m.fingerprint = fingerprint
		m.newServer = false
		m.certNotBefore = certNotBefore
		m.certNotAfter = certNotAfter
		m.certValidityTrusted = false
		m.mu.Unlock()
		return nil, errFingerprintMismatch
	}
	if errors.Is(tlsErr, errTrustStoreUnavailable) {
		return nil, tlsErr
	}

	m.mu.Lock()
	allowPlain := m.allowPlaintext
	m.mu.Unlock()
	if !allowPlain {
		return nil, fmt.Errorf("TLS connection failed: %v", tlsErr)
	}
	if ks != nil {
		pinned, err := ks.pinned(canonicalAddr)
		if err != nil {
			return nil, fmt.Errorf("TLS connection failed and the TLS trust store cannot confirm the server is unpinned; refusing plaintext fallback: %w", err)
		}
		if pinned {
			return nil, fmt.Errorf("TLS connection failed for a server pinned over TLS; refusing plaintext fallback: %v", tlsErr)
		}
	}

	m.mu.Lock()
	m.tlsUsed = false
	m.fingerprint = ""
	m.peerCertificateDER = nil
	m.newServer = false
	m.certNotBefore = time.Time{}
	m.certNotAfter = time.Time{}
	m.certValidityTrusted = false
	m.mu.Unlock()
	return (&net.Dialer{Timeout: 5 * time.Second}).DialContext(ctx, "tcp", addr)
}

// securitySnapshot reports how the current connection is secured, for
// display in the UI (About / login flow).
func (m *connManager) securitySnapshot() (tlsUsed bool, fingerprint string, newServer bool) {
	m.mu.Lock()
	defer m.mu.Unlock()
	return m.tlsUsed, m.fingerprint, m.newServer
}

// certificateValiditySnapshot reports the peer certificate's validity window
// and whether the fingerprint-pinned transport authenticated that metadata.
func (m *connManager) certificateValiditySnapshot() (notBefore, notAfter time.Time, trusted bool) {
	m.mu.Lock()
	defer m.mu.Unlock()
	return m.certNotBefore, m.certNotAfter, m.certValidityTrusted
}

// connect dials and authenticates. With a password it is an account login
// (nickname or unique ID + password); without one it is a guest login using
// the client's own Ed25519 identity (key-derived unique ID). It returns ""
// on success or the failure reason.
func (m *connManager) connect(addr, nickname, password, serverPassword string) string {
	return m.connectNamed(addr, nickname, "", password, serverPassword)
}

func (m *connManager) connectNamed(addr, nickname, displayName, password, serverPassword string) string {
	if displayName != "" {
		var err error
		displayName, err = netproto.NormalizeDisplayName(displayName)
		if err != nil {
			return err.Error()
		}
	}
	id, err := m.identity()
	if err != nil {
		return err.Error()
	}

	// The X25519 key rides along with auth so the server can seal the global
	// chat generation and the MOTD into the AuthResponse itself (133).
	encPub := m.x25519PublicB64()

	if password != "" {
		return m.connectWith(addr, netproto.Authenticate{
			Username:        nickname, // unique ID or nickname; the server resolves both
			Nickname:        displayName,
			Password:        password,
			ServerPassword:  serverPassword,
			PublicKey:       id.PublicKey,
			X25519PublicKey: encPub,
		}, loginSigner(id)) // proves PublicKey (Authenticate.PublicKeyProof)
	}

	// Guest login with the client's own identity (key-derived unique ID). The
	// Ed25519 key is supplied by the signer callback, not here.
	uid, err := id.uniqueID()
	if err != nil {
		return err.Error()
	}
	if displayName != "" {
		nickname = displayName
	}
	return m.connectWith(addr, netproto.Authenticate{
		Username:        uid,
		Anonymous:       true,
		Nickname:        nickname,
		ServerPassword:  serverPassword,
		X25519PublicKey: encPub,
	}, loginSigner(id))
}

// loginSigner answers a login challenge: domain-separated, fixed-size and
// bound to one server, so a server can never obtain a signature over a
// transcript of its choosing (a device approval or link binding statement)
// or one that signs this identity in anywhere else.
func loginSigner(id *identity) challengeSigner {
	return func(serverBinding string, challenge []byte) ([]byte, string, error) {
		sig, err := auth.SignLoginChallenge(id.PrivateKey, serverBinding, challenge)
		return sig, id.PublicKey, err
	}
}

// errServerLoginOutdated: the server does not advertise the server-bound
// login scheme, so this client refuses to sign its challenge.
const errServerLoginOutdated = "this server needs an update: it does not support secure sign-in; ask the administrator to update the server"

// answerChallenge signs a login challenge only under the advertised
// server-bound scheme and only for serverBinding, the certificate of this
// client's own connection (never a value the server sent). Another scheme
// gets no signature at all (the reason is errServerLoginOutdated), and so
// does a connection without TLS (auth.ErrNoServerBinding).
func answerChallenge(ch netproto.AuthChallenge, serverBinding string, signer challengeSigner) ([]byte, string, string) {
	if ch.Scheme != netproto.AuthChallengeSchemeV2 {
		return nil, "", errServerLoginOutdated
	}
	sig, pub, err := signer(serverBinding, ch.Challenge)
	if err != nil {
		return nil, "", err.Error()
	}
	return sig, pub, ""
}

// loginReasonTerminal reports login refusals that retrying cannot fix: an
// outdated server, a connection without TLS, or a challenge this client
// refuses to sign (a malicious or broken server must not keep the desktop
// retrying).
func loginReasonTerminal(reason string) bool {
	return reason == errServerLoginOutdated || reason == auth.ErrUnsafeChallenge.Error() || reason == auth.ErrNoServerBinding.Error()
}

// loginReasonRetryable reports refusals that a later attempt can overcome:
// a server error, the login rate limit, busy password checks, or a server
// that is restarting (#52).
func loginReasonRetryable(reason string) bool {
	if reason == "internal error" || reason == "too many failed logins, try again later" || reason == netproto.ReasonServerBusy {
		return true
	}
	_, restarting := netproto.ParseRestartingReason(reason)
	return restarting
}

// powSolveTimeout bounds the proof-of-work search; the server's challenge
// expires after a minute.
const powSolveTimeout = 45 * time.Second

// solvePowChallenge finds a nonce for an anti-raid challenge (#7).
func solvePowChallenge(ch netproto.PowChallenge) (uint64, bool) {
	ctx, cancel := context.WithTimeout(context.Background(), powSolveTimeout)
	defer cancel()
	return netproto.SolvePow(ctx, ch)
}

// challengeSigner signs a server challenge for the server named by
// serverBinding and returns the signature and the public key to present in
// AuthSignature.
type challengeSigner func(serverBinding string, challenge []byte) (signature []byte, publicKey string, err error)

// connectWith dials and authenticates using the given Authenticate message.
// When the server replies with a challenge and signer is non-nil, the
// challenge handshake is completed. It returns "" on success or the failure
// reason.
func (m *connManager) connectWith(addr string, authMsg netproto.Authenticate, signer challengeSigner) string {
	m.mu.Lock()
	m.reconnectTerminal = false
	authMsg.ResumeToken = m.resumeToken
	handoverBegin := m.handoverBegin
	heartbeat := m.heartbeatInterval > 0
	m.handoverBegin = nil // one handover attempt; later logins are ordinary
	m.handoverCommitted = false
	m.mu.Unlock()
	authMsg.AuthorizationModels = []string{netproto.AuthorizationModelRolesV1}
	authMsg.ClientVersion = version.Short()
	authMsg.ClientFeatures = []string{netproto.ClientFeaturePow, netproto.ClientFeatureRetryHint, netproto.ClientFeatureGoodbye, netproto.ClientFeatureResume, netproto.ClientFeatureBusy, netproto.ClientFeatureBoundLogin}
	if heartbeat { // the server only watches a heartbeat that runs
		authMsg.ClientFeatures = append(authMsg.ClientFeatures, netproto.ClientFeatureFastHeartbeat)
	}
	if handoverBegin != nil {
		authMsg.Handover = true
		authMsg.ClientFeatures = append(authMsg.ClientFeatures, netproto.ClientFeatureHandover)
	}
	if m.lobbyPrivacyPreference != nil {
		authMsg.HideLobbyPresence = m.lobbyPrivacyPreference()
	}
	conn, err := m.dialTransport(addr)
	if err != nil {
		if errors.Is(err, errFingerprintMismatch) || errors.Is(err, errTrustStoreUnavailable) {
			m.markReconnectTerminal()
		}
		return err.Error()
	}

	// A login proof names the server it is for: the certificate this client
	// saw on the connection it just opened and checked against its pin. A
	// plaintext connection has none, so no proof is made on it.
	_, fingerprint, _ := m.securitySnapshot()
	serverBinding, _ := ratchetBindingFor(fingerprint, "")

	// A password login proves its identity key: a password-less probe on this
	// connection fetches a challenge, which the password login then signs.
	// Servers only bind (and sign with) a proven key, and a probe answered
	// without a challenge is the answer. Without TLS there is nothing to
	// sign, so the password login goes out directly and the key stays unproven.
	proving := authMsg.Password != "" && authMsg.PublicKey != "" && signer != nil && serverBinding != ""
	pending := authMsg
	if proving {
		pending.Password, pending.PublicKey, pending.ResumeToken, pending.Handover = "", "", "", false
	}
	if err := m.writeConn(conn, netproto.MsgAuthenticate, pending); err != nil {
		_ = conn.Close()
		return err.Error()
	}

	// Read until AuthResponse, completing a challenge round if the server
	// asks for one.
	var resp netproto.AuthResponse
	powAnswered := false
	committed := false
	for {
		// A commit waits for the server to close the old session first.
		timeout := 5 * time.Second
		if committed {
			timeout = 15 * time.Second
		}
		f, err := readOfType(conn, timeout, netproto.MsgAuthResponse, netproto.MsgAuthChallenge, netproto.MsgPowChallenge)
		if err != nil {
			_ = conn.Close()
			return err.Error()
		}
		if netproto.MessageType(f.Type) == netproto.MsgPowChallenge {
			// (#7) The server's anti-raid shield is raised: prove some work,
			// then repeat the login on the same connection. One challenge per
			// connection; a second one means the server rejected the answer.
			if powAnswered {
				_ = conn.Close()
				return "proof of work rejected"
			}
			var ch netproto.PowChallenge
			if err := netproto.Decode(f, &ch); err != nil {
				_ = conn.Close()
				return err.Error()
			}
			nonce, ok := solvePowChallenge(ch)
			if !ok {
				_ = conn.Close()
				return "the server asked for an unsupported proof of work"
			}
			powAnswered = true
			retry := pending
			retry.PowPrefix, retry.PowNonce = ch.Prefix, nonce
			if err := m.writeConn(conn, netproto.MsgAuthenticate, retry); err != nil {
				_ = conn.Close()
				return err.Error()
			}
			continue
		}
		if netproto.MessageType(f.Type) == netproto.MsgAuthChallenge && proving {
			proving = false
			var ch netproto.AuthChallenge
			if err := netproto.Decode(f, &ch); err != nil {
				_ = conn.Close()
				return err.Error()
			}
			// A challenge this client will not sign leaves the login unproven,
			// as before; the password still decides.
			if sig, _, reason := answerChallenge(ch, serverBinding, signer); reason == "" {
				authMsg.PublicKeyProof = sig
			}
			pending = authMsg
			if err := m.writeConn(conn, netproto.MsgAuthenticate, pending); err != nil {
				_ = conn.Close()
				return err.Error()
			}
			continue
		}
		if netproto.MessageType(f.Type) == netproto.MsgAuthChallenge {
			if signer == nil || authMsg.Password != "" {
				_ = conn.Close()
				return "server requested a challenge but no identity is available"
			}
			var ch netproto.AuthChallenge
			if err := netproto.Decode(f, &ch); err != nil {
				_ = conn.Close()
				return err.Error()
			}
			sig, pub, reason := answerChallenge(ch, serverBinding, signer)
			if reason != "" {
				_ = conn.Close()
				if loginReasonTerminal(reason) {
					m.markReconnectTerminal() // no reconnect loop: an update or another server is needed
				}
				return reason
			}
			if err := m.writeConn(conn, netproto.MsgAuthSignature, netproto.AuthSignature{
				UniqueID:        authMsg.Username,
				PublicKey:       pub,
				Signature:       sig,
				X25519PublicKey: authMsg.X25519PublicKey,
			}); err != nil {
				_ = conn.Close()
				return err.Error()
			}
			continue
		}
		resp = netproto.AuthResponse{} // a commit reply replaces the standby one
		if err := netproto.Decode(f, &resp); err != nil {
			_ = conn.Close()
			return err.Error()
		}
		if proving && !resp.OK && resp.Reason == netproto.ReasonNoServerBinding {
			// TLS ends at a proxy: the server has nothing to bind a proof to.
			// The password still decides; the key stays unproven.
			proving = false
			pending = authMsg
			if err := m.writeConn(conn, netproto.MsgAuthenticate, pending); err != nil {
				_ = conn.Close()
				return err.Error()
			}
			continue
		}
		if resp.OK && resp.Standby && handoverBegin != nil && !committed {
			// Standby: the old process keeps the session until this commit.
			if !handoverBegin() {
				_ = conn.Close()
				return "update handover cancelled"
			}
			committed = true
			// From here on the session may already live here: never hand it
			// back, whether or not the reply arrives (its token stays valid).
			m.mu.Lock()
			m.handoverCommitted = true
			m.mu.Unlock()
			if err := m.writeConn(conn, netproto.MsgHandoverCommit, struct{}{}); err != nil {
				_ = conn.Close()
				return err.Error()
			}
			continue
		}
		if resp.Standby {
			_ = conn.Close()
			return netproto.ReasonHandoverUnavailable
		}
		if resp.OK && handoverBegin != nil && !committed {
			// A server that ignored the standby request already moved the
			// session here: keep it like a commit, never as a plain login.
			m.mu.Lock()
			m.handoverCommitted = true
			m.mu.Unlock()
		}
		if resp.OK {
			// Keep the issued token before anything else can fail: the server
			// now holds this session (after a handover commit, the only one)
			// under it, and a resume needs it.
			m.mu.Lock()
			m.resumeToken = resp.ResumeToken
			m.mu.Unlock()
		}
		if resp.OK && resp.MediaLimitsRevision != 0 && !hasCompleteAuthMediaLimits(f) {
			m.markReconnectTerminal()
			_ = conn.Close()
			return "invalid server media limits"
		}
		break
	}

	if !resp.OK {
		_ = conn.Close()
		if !loginReasonRetryable(resp.Reason) {
			m.markReconnectTerminal()
		}
		if resp.Reason != "" {
			return resp.Reason
		}
		return "authentication failed"
	}

	if resp.AuthorizationModel != netproto.AuthorizationModelRolesV1 {
		m.markReconnectTerminal()
		_ = conn.Close()
		return "unsupported server authorization model; upgrade noXa"
	}
	if authMsg.HideLobbyPresence && !slices.Contains(resp.Capabilities, netproto.CapabilityLobbyPrivacy) {
		m.markReconnectTerminal()
		_ = conn.Close()
		return "this server does not support hiding lobby presence; upgrade the server or disable this privacy setting"
	}
	if (resp.MediaLimits != nil && !resp.MediaLimits.Valid()) || (resp.MediaLimitsRevision != 0 && resp.MediaLimits == nil) {
		m.markReconnectTerminal()
		_ = conn.Close()
		return "invalid server media limits"
	}
	// The global generation and the MOTD sealed under it are resolved BEFORE
	// this returns, so App.MOTD() stays a correct one-shot read with no event
	// and no re-render path (133). installCurrentKeys takes m.mu via
	// identity(), so it must run outside the state lock below.
	m.installCurrentKeys(0, resp.ChatKeys)
	motd := m.openMOTD(resp)
	if m.pubKeys != nil {
		m.pubKeys.clear()
	}
	m.dmDevices.clear()
	// Establishment writes happen before the transport becomes externally
	// installed. If the peer closes after auth but before KeyPublish, Connect
	// fails cleanly with no disconnected event and no reader/heartbeat loops.
	if err := m.publishE2EKeyConn(conn, resp.UniqueID); err != nil {
		_ = conn.Close()
		return "e2e key publish failed: " + err.Error()
	}

	m.mu.Lock()
	m.conn = conn
	m.connEpoch++
	m.probeUntil = time.Time{} // a probe belongs to the connection it was sent on
	m.rulesPending = false
	m.addr = addr
	m.clientID = resp.ClientID
	m.resumeToken = resp.ResumeToken
	m.uniqueID = resp.UniqueID
	m.deviceID = resp.DeviceID
	m.supportsDevices = slices.Contains(resp.Capabilities, netproto.CapabilityDevices)
	m.supportsWebLogin = slices.Contains(resp.Capabilities, netproto.CapabilityWebLogin)
	m.supportsLinkPreview = slices.Contains(resp.Capabilities, netproto.CapabilityLinkPreview)
	m.supportsSpokenNames = slices.Contains(resp.Capabilities, netproto.CapabilitySpokenNames)
	m.supportsShield = slices.Contains(resp.Capabilities, netproto.CapabilityIngressShield)
	m.supportsDMDevices = m.supportsDevices && slices.Contains(resp.Capabilities, netproto.CapabilityDMDevices)
	m.applySecureAuthLocked(resp, authMsg.Anonymous)
	m.activityReportedAt = time.Time{}
	m.deviceLinks = nil
	m.nickname = resp.Nickname
	m.displayName = authMsg.Nickname
	m.authorizationModel = resp.AuthorizationModel
	m.supportsAudioState = slices.Contains(resp.Capabilities, netproto.CapabilityAudioState)
	m.supportsLobbyPrivacy = slices.Contains(resp.Capabilities, netproto.CapabilityLobbyPrivacy)
	m.lobbyPrivacyApplied = authMsg.HideLobbyPresence
	m.supportsVoiceTelemetry = slices.Contains(resp.Capabilities, netproto.CapabilityVoiceTelemetry)
	m.supportsStreamVideoQuality = slices.Contains(resp.Capabilities, netproto.CapabilityStreamVideoQuality)
	m.supportsStreamDiagnostics = slices.Contains(resp.Capabilities, netproto.CapabilityStreamDiagnostics)
	m.supportsStreamSourceQuality = slices.Contains(resp.Capabilities, netproto.CapabilityStreamSourceQuality)
	m.supportsStreamCodec = slices.Contains(resp.Capabilities, netproto.CapabilityStreamCodec)
	m.supportsStreamHEVC = slices.Contains(resp.Capabilities, netproto.CapabilityStreamHEVC)
	m.supportsStreamCodecRefresh = slices.Contains(resp.Capabilities, netproto.CapabilityStreamCodecRefresh)
	m.supportsStreamReceiverRecovery = slices.Contains(resp.Capabilities, netproto.CapabilityStreamReceiverRecovery)
	m.supportsConversationActivity = slices.Contains(resp.Capabilities, netproto.CapabilityConversationActivity)
	m.supportsHandover = slices.Contains(resp.Capabilities, netproto.CapabilityHandover)
	m.fastHeartbeat = slices.Contains(resp.Capabilities, netproto.CapabilityFastHeartbeat)
	m.iceServers = resp.ICEServers
	m.supportsNativeMediaPeer = slices.Contains(resp.Capabilities, netproto.CapabilityNativeMediaPeer)
	m.nativeKeyring, m.nativeAudioKeyring, m.nativeCallKeys = nil, nil, nil
	// A native share never outlives its connection's keys.
	staleNative := m.nativeShare
	m.nativeShare = nil
	m.managedRelay = slices.Contains(resp.Capabilities, netproto.CapabilityManagedRelay)
	m.recommendedVersion = resp.ClientRecommendedVersion
	m.relayLease = netproto.RelayResponse{}
	m.relayRefreshAt = time.Time{}
	m.mediaLimits = netproto.MediaLimits{}
	m.mediaLimitsRevision = resp.MediaLimitsRevision
	if resp.MediaLimits != nil {
		m.mediaLimits = *resp.MediaLimits
	}
	m.motd = motd
	m.closed = false
	m.transferEpoch++
	m.acceptingTransfers = true
	m.mu.Unlock()
	if staleNative != nil {
		staleNative.close()
	}
	m.rememberOutboxServer()

	// The KeyPublish above triggers the server to answer with sealed
	// scope keys on the read loop below. Account reconnect and state
	// synchronization are driven by server broadcasts upon authentication.

	// recover is per-goroutine: the read loop needs its own guard (331).
	go guardCrash("readLoop", func() {
		defer func() {
			if r := recover(); r != nil {
				m.terminateConn(conn, true, netproto.ControlClosePanic)
				panic(r)
			}
		}()
		m.readLoop(conn)
	})
	go guardCrash("heartbeat", func() { m.heartbeatLoop(conn) })
	go guardCrash("relay renewal", func() { m.relayRenewalLoop(conn) })
	go guardCrash("device registration", func() {
		m.ensureDeviceRegistered(conn)
		m.approvePasskeyDevices(conn)
		m.startRatchetRecorded(conn)
		m.publishKeyClaim(conn)
	})
	// Settings may change during authentication. The reader now permits a
	// confirmed correction without exposing another tab's settings failure.
	if m.reconcileLobbyPrivacy != nil {
		if err := m.reconcileLobbyPrivacy(); err != nil {
			_ = conn.Close()
			return err.Error()
		}
	}
	return ""
}

// applySecureAuthLocked records what an authentication result means for
// secure messaging (m.mu held). Direct and private-group messages use
// noxa-olm-v1 only: every authenticated session has no legacy send path (an
// old server or a keyless session gets an explicit "unavailable" instead).
// The server resolves the session kind; an updated server reports it, since
// every password-less key login sends Anonymous, members included.
func (m *connManager) applySecureAuthLocked(resp netproto.AuthResponse, anonymous bool) {
	m.supportsOlm = slices.Contains(resp.Capabilities, netproto.CapabilityOlmAdmission) && slices.Contains(resp.Capabilities, netproto.CapabilityOlmDirectory)
	m.supportsMediaE2EE = m.supportsOlm && mediaE2EESupported(resp.Capabilities)
	m.ratchetDefault = true
	m.isGuest = anonymous
	if slices.Contains(resp.Capabilities, netproto.CapabilityOlmAdmission) {
		m.isGuest = resp.Guest
	}
	m.keyless = strings.HasPrefix(resp.UniqueID, "guest:")
}

// openMOTD unseals the AuthResponse MOTD with the global generation that came
// with it. A sealed MOTD the client cannot open resolves to "" — the raw
// ciphertext must never reach the banner.
func (m *connManager) openMOTD(resp netproto.AuthResponse) string {
	if !resp.MOTDEnc {
		return resp.MOTD
	}
	key, ok := m.scopeKeys.get(0, resp.MOTDKeyID)
	if !ok {
		return ""
	}
	plain, err := openScope(resp.MOTD, key)
	if err != nil {
		return ""
	}
	return plain
}

// detachLocked clears manager-owned connection state while m.mu is held. The
// caller owns closing the returned connection and notifying the returned
// waiters after unlocking.
func (m *connManager) detachLocked() (net.Conn, []chan requestResult, []net.Conn) {
	conn := m.conn
	waiters := make([]chan requestResult, 0, len(m.pending))
	for _, pending := range m.pending {
		if pending.drainTimer != nil {
			pending.drainTimer.Stop()
		}
		waiters = append(waiters, pending.result)
	}
	clear(m.pending)
	m.iceServers = nil
	m.managedRelay = false
	m.relayLease = netproto.RelayResponse{}
	m.relayRefreshAt = time.Time{}
	m.authorizationModel = ""
	m.motd = ""
	m.tlsUsed = false
	m.fingerprint = ""
	m.peerCertificateDER = nil
	m.newServer = false
	m.certNotBefore = time.Time{}
	m.certNotAfter = time.Time{}
	m.certValidityTrusted = false
	// (312) subscriptions are per connection and the server forgets them on
	// disconnect, so keeping the cached set would show tabs that no longer
	// receive anything.
	m.lastSubscriptions = ""
	m.rulesPending = false
	m.mediaLimits = netproto.MediaLimits{}
	m.mediaLimitsRevision = 0
	m.closed = true
	m.conn = nil
	m.connEpoch++
	m.probeUntil = time.Time{}
	// A start failure belongs to its connection only.
	m.ratchetStartErr, m.ratchetStartAt = nil, time.Time{}
	// Controls are fenced to their connection: one queued before a reconnect
	// is never emitted afterwards.
	m.controlQueue = nil
	// The media-key roster belongs to its connection too.
	m.mediaRoster, m.mediaRosterLast = nil, nil
	// So does a native share: finishDetach stops its capture and peer.
	if m.nativeShare != nil {
		m.detachedNative, m.nativeShare = append(m.detachedNative, m.nativeShare), nil
	}
	// The consumer is fenced by the epoch change; stopping awaits its
	// in-flight operation (which takes m.mu), so it runs after unlocking.
	if s := m.takeRatchetLocked(); s != nil {
		go s.stop()
	}
	m.acceptingTransfers = false
	m.transferEpoch++
	transferConns := m.detachTransfersLocked()
	return conn, waiters, transferConns
}

// disconnect closes the connection, if any.
func (m *connManager) disconnect() {
	m.mu.Lock()
	epoch := m.connEpoch
	conn, waiters, transferConns := m.detachLocked()
	m.mu.Unlock()
	if conn != nil {
		m.sendGoodbye(conn)
		log.Printf("control connection closed reason=%s epoch=%d", netproto.ControlCloseLocal, epoch)
	}
	m.finishDetach(conn, waiters, transferConns, false)
}

// goodbyeWriteTimeout keeps a quit on a dead network from waiting for the
// regular write timeout.
const goodbyeWriteTimeout = 500 * time.Millisecond

// quitForUpdate is set once the process quits to restart into an update, so
// the goodbyes of the shutdown tell observers it will be back shortly.
var quitForUpdate atomic.Bool

// sendGoodbye tells the server this close is deliberate, so observers hear a
// leave rather than a lost connection. Best effort and bounded as a whole: a
// write stuck on the lock or the wire only changes which cue other users hear.
func (m *connManager) sendGoodbye(conn net.Conn) {
	var goodbye netproto.Goodbye
	if quitForUpdate.Load() {
		goodbye.Reason = netproto.GoodbyeReasonUpdate
	}
	f, err := netproto.Encode(netproto.MsgGoodbye, goodbye)
	if err != nil {
		return
	}
	deadline := time.Now().Add(goodbyeWriteTimeout)
	for !m.writeMu.TryLock() {
		if time.Now().After(deadline) {
			return // a write is stuck; the close below unblocks it
		}
		time.Sleep(5 * time.Millisecond)
	}
	defer m.writeMu.Unlock()
	_ = conn.SetWriteDeadline(deadline)
	_ = netproto.WriteFrame(conn, f)
}

func (m *connManager) finishDetach(conn net.Conn, waiters []chan requestResult, transferConns []net.Conn, emitDisconnected bool) {
	m.mu.Lock()
	detached := m.detachedNative
	m.detachedNative = nil
	m.mu.Unlock()
	for _, native := range detached {
		native.close() // conn is detached: no native offer reaches a later session
	}
	if m.pubKeys != nil {
		m.pubKeys.clear()
	}
	m.dmDevices.clear()
	if conn != nil {
		_ = conn.Close()
	}
	m.notifyWaiters(waiters, requestResult{err: net.ErrClosed})
	closeTransfers(transferConns)
	if emitDisconnected && !deferHandoverDisconnect(m) {
		m.emit("disconnected", "")
	}
}

// terminateConn is the single unexpected-termination owner. It detaches only
// the active transport, wakes waiters and emits disconnected exactly once.
// A stale read/write loop can never clear or signal a replacement connection.
func (m *connManager) terminateConn(conn net.Conn, emitDisconnected bool, reason netproto.ControlCloseReason) bool {
	m.mu.Lock()
	if m.conn != conn {
		m.mu.Unlock()
		return false
	}
	epoch := m.connEpoch
	toClose, waiters, transferConns := m.detachLocked()
	m.mu.Unlock()
	log.Printf("control connection closed reason=%s epoch=%d", reason, epoch)
	m.finishDetach(toClose, waiters, transferConns, emitDisconnected)
	return true
}

func (m *connManager) notifyWaiters(waiters []chan requestResult, result requestResult) {
	for _, waiter := range waiters {
		select {
		case waiter <- result:
		default:
		}
	}
}

// iceServersSnapshot returns the ICE servers the server provided at connect
// (nil = use client defaults).
func (m *connManager) iceServersSnapshot() []netproto.ICEServer {
	m.mu.Lock()
	defer m.mu.Unlock()
	servers := slices.Clone(m.iceServers)
	for i := range servers {
		servers[i].URLs = slices.Clone(servers[i].URLs)
	}
	return servers
}

func (m *connManager) mediaLimitsSnapshot() netproto.MediaLimits {
	m.mu.Lock()
	defer m.mu.Unlock()
	return m.mediaLimits
}

// motdSnapshot returns the server's message of the day delivered in the
// AuthResponse ("" when unset or offline).
func (m *connManager) motdSnapshot() string {
	m.mu.Lock()
	defer m.mu.Unlock()
	return m.motd
}

// clientIDSnapshot returns the server-assigned client ID ("" when not
// connected).
func (m *connManager) clientIDSnapshot() string {
	m.mu.Lock()
	defer m.mu.Unlock()
	return m.clientID
}

// isGuestSnapshot reports whether the current session authenticated through
// the anonymous guest flow. Guest identities can be stable, so the unique ID
// alone is not a reliable way for the frontend to distinguish an account.
func (m *connManager) isGuestSnapshot() bool {
	m.mu.Lock()
	defer m.mu.Unlock()
	return m.isGuest
}

// connected reports whether a live connection exists.
func (m *connManager) connected() bool {
	m.mu.Lock()
	defer m.mu.Unlock()
	return m.conn != nil
}

// write encodes and writes a control message.
func (m *connManager) write(mt netproto.MessageType, msg any) error {
	m.mu.Lock()
	conn := m.conn
	m.mu.Unlock()
	if conn == nil {
		return fmt.Errorf("not connected")
	}
	return m.writeConn(conn, mt, msg)
}

func (m *connManager) writeConn(conn net.Conn, mt netproto.MessageType, msg any) error {
	m.mu.Lock()
	timeout := m.writeTimeout
	debugFrames := m.debugFrames
	m.mu.Unlock()

	m.writeMu.Lock()
	f, err := netproto.Encode(mt, msg)
	if err != nil {
		m.writeMu.Unlock()
		return err
	}
	if timeout > 0 {
		// A large frame (an avatar upload) may cross a slow uplink at a few KiB/s.
		timeout += time.Duration(len(f.Payload)) * time.Second / minUploadBytesPerSecond
		_ = conn.SetWriteDeadline(time.Now().Add(timeout))
	}
	err = netproto.WriteFrame(conn, f)
	if timeout > 0 {
		_ = conn.SetWriteDeadline(time.Time{})
	}
	m.writeMu.Unlock()
	if err != nil {
		m.terminateConn(conn, true, netproto.ControlWriteCloseReason(err))
		return err
	}
	// Event sinks may re-enter write. Emit only after releasing writeMu and
	// only for a completed wire write.
	m.teeFrameIfEnabled("out", f, debugFrames)
	return err
}

func (m *connManager) heartbeatPeriod() time.Duration {
	m.mu.Lock()
	defer m.mu.Unlock()
	if m.fastHeartbeat && m.heartbeatInterval > netproto.FastHeartbeatInterval {
		return netproto.FastHeartbeatInterval
	}
	return m.heartbeatInterval
}

func (m *connManager) heartbeatLoop(conn net.Conn) {
	period := m.heartbeatPeriod()
	if period <= 0 {
		return
	}
	ticker := time.NewTicker(period)
	defer ticker.Stop()
	for range ticker.C {
		m.mu.Lock()
		owned := m.conn == conn
		m.mu.Unlock()
		if !owned {
			return
		}
		if err := m.writeConn(conn, netproto.MsgPing, netproto.Ping{}); err != nil {
			return
		}
	}
}

// frameSummary is the debug console's per-frame record (327).
type frameSummary struct {
	Dir     string `json:"dir"` // "in" | "out"
	Type    string `json:"type"`
	Payload string `json:"payload"`
	At      int64  `json:"at"` // unix millis
}

// teeFrame emits a frame summary when the debug console is listening.
func (m *connManager) teeFrame(dir string, f *netproto.Frame) {
	m.mu.Lock()
	on := m.debugFrames
	m.mu.Unlock()
	m.teeFrameIfEnabled(dir, f, on)
}

func (m *connManager) teeFrameIfEnabled(dir string, f *netproto.Frame, on bool) {
	if !on {
		return
	}
	payload := string(f.Payload)
	switch netproto.MessageType(f.Type) {
	case netproto.MsgAuthenticate,
		netproto.MsgAuthResponse,
		netproto.MsgAuthSignature,
		netproto.MsgJoinChannel,
		netproto.MsgRelayResponse,
		netproto.MsgDeviceRequest,
		netproto.MsgDeviceResult,
		netproto.MsgFileTransferInitResponse,
		netproto.MsgFileLinkResponse,
		netproto.MsgWebhookRequest,
		netproto.MsgWebhookResult,
		netproto.MsgChannelKey,
		netproto.MsgChatKeyBundle,
		netproto.MsgKeyResponse:
		payload = "[authentication material redacted]"
	}
	if len(payload) > 4000 {
		payload = payload[:4000] + "…"
	}
	m.emit("debug_frame", frameSummary{
		Dir:     dir,
		Type:    netproto.MessageType(f.Type).String(),
		Payload: payload,
		At:      time.Now().UnixMilli(),
	})
}

type requestFailure struct {
	response netproto.Error
}

func (e *requestFailure) Error() string { return e.response.Message }

// request sends a message and waits for a typed response.
func (m *connManager) request(send, reply netproto.MessageType, msg any, timeout time.Duration) (*netproto.Frame, error) {
	return m.requestOn(nil, send, reply, msg, timeout)
}

// requestOn pins retries to the connection that started the operation.
func (m *connManager) requestOn(expected net.Conn, send, reply netproto.MessageType, msg any, timeout time.Duration) (*netproto.Frame, error) {
	gate := m.requestGate(reply)
	gate.Lock()
	defer gate.Unlock()

	ch := make(chan requestResult, 1)
	m.mu.Lock()
	conn := m.conn
	if conn == nil || (expected != nil && conn != expected) {
		m.mu.Unlock()
		return nil, fmt.Errorf("not connected")
	}
	if m.pending == nil {
		m.pending = make(map[netproto.MessageType]pendingRequest)
	}
	if _, exists := m.pending[reply]; exists {
		m.mu.Unlock()
		return nil, fmt.Errorf("previous request still pending for %s", reply)
	}
	m.pending[reply] = pendingRequest{request: send, reply: reply, result: ch}
	m.mu.Unlock()
	defer func() {
		m.mu.Lock()
		if pending, ok := m.pending[reply]; ok && pending.result == ch && !pending.abandoned {
			delete(m.pending, reply)
		}
		m.mu.Unlock()
	}()

	if err := m.writeConn(conn, send, msg); err != nil {
		return nil, err
	}
	select {
	case result := <-ch:
		if result.err != nil {
			return nil, result.err
		}
		f := result.frame
		if f.Type == uint16(netproto.MsgError) {
			var e netproto.Error
			if err := netproto.Decode(f, &e); err == nil && e.Message != "" {
				return nil, &requestFailure{response: e}
			}
			return nil, fmt.Errorf("server error")
		}
		return f, nil
	case <-time.After(timeout):
		if canDrainRequest(send) || isPollRead(send, msg) || isConversationRead(send, msg) || isPrivateCallRead(send, msg) || isStreamDiagnosticsRead(send, msg) || isShieldRead(send, msg) {
			m.abandonRequest(conn, reply, ch)
		} else {
			// Mutations may have succeeded without a reply. Disconnect until
			// their state can be reconciled, instead of leaving unknown state.
			m.terminateConn(conn, true, netproto.ControlCloseRequestTimeout)
		}
		return nil, fmt.Errorf("timeout waiting for %s", reply)
	}
}

// Only background reads with no state to reconcile may outlive their caller.
// Keep this explicit: queries such as pre-key retrieval can consume state.
func canDrainRequest(send netproto.MessageType) bool {
	switch send {
	case netproto.MsgLinkPreviewRequest, netproto.MsgRelayRequest, netproto.MsgAvatarGet, netproto.MsgClientInfoQuery, netproto.MsgServerInfoQuery,
		netproto.MsgServerIconGet, netproto.MsgServerBannerGet, netproto.MsgChannelIconGet,
		netproto.MsgEmojiGet, netproto.MsgSpokenNameGet:
		return true
	default:
		return false
	}
}

func (m *connManager) abandonRequest(conn net.Conn, reply netproto.MessageType, result chan requestResult) {
	m.mu.Lock()
	defer m.mu.Unlock()
	pending, ok := m.pending[reply]
	if m.conn != conn || !ok || pending.result != result {
		return // A reply or disconnect already claimed this request.
	}
	pending.abandoned = true
	delay := m.requestDrainTimeout
	if delay <= 0 {
		delay = 10 * time.Second
	}
	pending.drainTimer = time.AfterFunc(delay, func() {
		m.mu.Lock()
		current, exists := m.pending[reply]
		if m.conn != conn || !exists || current.result != result || !current.abandoned {
			m.mu.Unlock()
			return
		}
		// Claim expiration and detach atomically with respect to reply delivery.
		epoch := m.connEpoch
		toClose, waiters, transfers := m.detachLocked()
		m.mu.Unlock()
		log.Printf("control connection closed reason=%s epoch=%d", netproto.ControlCloseRequestDrainTimeout, epoch)
		m.finishDetach(toClose, waiters, transfers, true)
	})
	m.pending[reply] = pending
}

// requestGate serializes only requests that expect the same reply type. The
// wire protocol has no request ID, so those requests cannot be distinguished;
// unrelated replies may proceed concurrently.
func (m *connManager) requestGate(reply netproto.MessageType) *sync.Mutex {
	m.requestGatesMu.Lock()
	defer m.requestGatesMu.Unlock()
	if m.requestGates == nil {
		m.requestGates = make(map[netproto.MessageType]*sync.Mutex)
	}
	gate := m.requestGates[reply]
	if gate == nil {
		gate = &sync.Mutex{}
		m.requestGates[reply] = gate
	}
	return gate
}

// readLoop dispatches incoming frames until the connection fails.
func (m *connManager) readLoop(conn net.Conn) {
	m.mu.Lock()
	epoch := m.connEpoch
	m.mu.Unlock()
	defer func() { _ = conn.SetReadDeadline(time.Time{}) }()
	for {
		// A zero deadline is applied too: it clears an answered probe's
		// deadline when no read timeout is configured.
		m.deadlineMu.Lock()
		_ = conn.SetReadDeadline(m.nextReadDeadline())
		m.deadlineMu.Unlock()
		f, err := netproto.ReadFrame(progressReader{conn: conn, m: m})
		if err != nil {
			// Intentional closes (Disconnect/CloseTab) end the loop quietly;
			// only unexpected drops are reported. An old loop may only detach
			// the exact transport it was started for.
			reason := netproto.ControlReadCloseReason(err)
			if m.terminateConn(conn, true, reason) && reason == netproto.ControlCloseReadError {
				log.Printf("control read failed %s", readFailure(conn, err))
			}
			return
		}
		m.clearProbe()
		m.dispatchFrom(conn, epoch, f)
	}
}

// dispatch is the test/direct-call wrapper. A live read loop uses
// dispatchFrom with its installed connection epoch.
func (m *connManager) dispatch(f *netproto.Frame) {
	// Unit tests and synthetic state replay intentionally inject a frame
	// without a transport. Live readers always use dispatchFrom below.
	m.dispatchAccepted(nil, 0, false, f)
}

// dispatchFrom drops an already-read frame unless its exact source connection
// and generation are still installed. This check happens before pending/UI
// effects, so an old read loop cannot complete a replacement's request.
func (m *connManager) dispatchFrom(conn net.Conn, epoch uint64, f *netproto.Frame) {
	m.dispatchAccepted(conn, epoch, true, f)
}

// dispatchAccepted validates a live frame's source and claims any matching
// waiter in one mutex critical section. In particular, an old read loop can
// never observe a valid connection, unlock, and then complete a waiter that a
// replacement connection installed in the gap.
func (m *connManager) dispatchAccepted(conn net.Conn, epoch uint64, checkSource bool, f *netproto.Frame) {
	mt := netproto.MessageType(f.Type)
	var mediaUpdate netproto.MediaLimitsChanged
	var mediaUpdateErr error
	if mt == netproto.MsgMediaLimitsChanged {
		mediaUpdate, mediaUpdateErr = decodeMediaLimitsChanged(f)
	}
	var protocolErr netproto.Error
	if mt == netproto.MsgError {
		if err := netproto.Decode(f, &protocolErr); err != nil {
			return
		}
	}
	if hook := m.beforeDispatchLock; hook != nil {
		hook()
	}

	m.mu.Lock()
	if checkSource && (conn == nil || m.conn != conn || m.connEpoch != epoch) {
		m.mu.Unlock()
		return
	}
	if mt == netproto.MsgMediaLimitsChanged {
		if mediaUpdateErr != nil {
			m.mu.Unlock()
			if checkSource {
				m.terminateConn(conn, true, netproto.ControlCloseProtocolError)
			}
			return
		}
		if mediaUpdate.Revision <= m.mediaLimitsRevision {
			m.mu.Unlock()
			return
		}
		changed := m.mediaLimits != mediaUpdate.MediaLimits
		m.mediaLimits, m.mediaLimitsRevision = mediaUpdate.MediaLimits, mediaUpdate.Revision
		native := m.nativeShare
		m.mu.Unlock()
		if changed && native != nil {
			native.applyLimits(mediaUpdate.MediaLimits)
		}
		m.teeFrame("in", f)
		if changed {
			// An invalidation carries no snapshot that could become stale while
			// a tab/reconnect event is queued. The UI must read the active tab's
			// current limits and recheck its voice/session ownership afterward.
			m.emit("media_limits_changed", "")
		}
		return
	}
	var waiter chan requestResult
	var abandoned bool
	if mt != netproto.MsgError {
		if pending, ok := m.pending[mt]; ok {
			if pending.drainTimer != nil {
				pending.drainTimer.Stop()
			}
			abandoned = pending.abandoned
			delete(m.pending, mt)
			waiter = pending.result
		}
	} else if protocolErr.OriginType != 0 {
		origin := netproto.MessageType(protocolErr.OriginType)
		for reply, pending := range m.pending {
			if pending.request == origin {
				if pending.drainTimer != nil {
					pending.drainTimer.Stop()
				}
				abandoned = pending.abandoned
				delete(m.pending, reply)
				waiter = pending.result
				break
			}
		}
	}
	m.mu.Unlock()
	m.teeFrame("in", f)
	if abandoned {
		return
	}
	if waiter != nil {
		select {
		case waiter <- requestResult{frame: f}:
		default:
		}
		return
	}

	switch mt {
	case netproto.MsgSnapshot:
		m.mu.Lock()
		m.lastSnapshot = string(f.Payload)
		m.mu.Unlock()
		m.noteRosterSnapshot(f.Payload)
		m.emit("snapshot", string(f.Payload))
	case netproto.MsgEvent:
		if isOlmDoorbell(f.Payload) {
			m.ringRatchet()
			return
		}
		if isRosterEvent(f.Payload) {
			m.noteRosterEvent(string(f.Payload))
		}
		// Sealed payloads (chat bodies, edits, announcements) are opened in
		// the backend; DMs decrypt asynchronously and re-emit, which is what
		// the empty return means.
		if out := m.maybeDecryptEvent(string(f.Payload)); out != "" {
			m.emit("event", out)
		}
	case netproto.MsgChannelKey:
		m.handleChannelKey(f)
	case netproto.MsgChatKeyBundle:
		// Answer to a pull (99/100). Archival generations only: they never
		// advance the send key, and a waiter in awaitScopeText wakes on the
		// install.
		m.handleChatKeyBundle(f)
	case netproto.MsgDeviceEvent:
		m.handleDeviceEvent(f)
	case netproto.MsgSubscriptionState:
		// (312) always the authoritative full set, so it is cached and
		// replayed verbatim on a tab switch like the other state frames.
		m.mu.Lock()
		m.lastSubscriptions = string(f.Payload)
		m.mu.Unlock()
		m.emit("subscriptions", string(f.Payload))
	case netproto.MsgServerRules:
		// (216) The webview owns the blocking prompt, but the frame stays a
		// typed backend event so operator text is never interpreted as markup.
		m.emit("server_rules", string(f.Payload))
		if checkSource {
			if err := m.republishE2EKeyAfterRules(conn, epoch, f); err != nil {
				m.emit("servererror", "encryption identity publish failed after accepting server rules")
			}
		}
	case netproto.MsgICECandidate:
		var candidate netproto.ICECandidate
		if netproto.Decode(f, &candidate) == nil && m.routeNativeCandidate(candidate) {
			return
		}
		m.emit("ice", string(f.Payload))
	case netproto.MsgWebRTCOffer:
		m.emit("offer", string(f.Payload))
	case netproto.MsgAvatarData:
		m.emit("avatar", string(f.Payload))
	case netproto.MsgError:
		// OriginType was absent from legacy Error frames. It is unsafe to
		// continue because an eventual uncorrelated reply could satisfy a
		// later request, so terminate this exact transport and wake all
		// current waiters immediately. The global error remains observable.
		if protocolErr.OriginType == 0 && checkSource {
			m.terminateConn(conn, true, netproto.ControlCloseProtocolError)
		}
		// Capability probes (121 read state) are sent speculatively, so an
		// older server answering "unknown message type" is an expected
		// negative, not something to show the user.
		if strings.Contains(protocolErr.Message, "unknown message type") {
			return
		}
		m.emit("servererror", fmt.Sprintf("%d: %s", protocolErr.Code, protocolErr.Message))
	case netproto.MsgPong, netproto.MsgChatBroadcast, netproto.MsgAuthResponse:
		// Nothing to do.
	case netproto.MsgPing:
		// Answer server-initiated keepalive pings (feeds server-side RTT for
		// the Client Info dialog).
		_ = m.write(netproto.MsgPong, netproto.Pong{})
	default:
		// Unknown frame: ignore.
	}
}

// emit sends a backend event to the sink.
func (m *connManager) emit(name string, payload any) {
	if m.sink != nil {
		m.sink.Emit(name, payload)
	}
}

// readOfType reads frames until one of the wanted types arrives or the
// deadline passes (used during the synchronous auth handshake).
func readOfType(conn net.Conn, timeout time.Duration, wanted ...netproto.MessageType) (*netproto.Frame, error) {
	_ = conn.SetReadDeadline(time.Now().Add(timeout))
	defer func() { _ = conn.SetReadDeadline(time.Time{}) }()
	for {
		f, err := netproto.ReadFrame(conn)
		if err != nil {
			return nil, err
		}
		for _, mt := range wanted {
			if netproto.MessageType(f.Type) == mt {
				return f, nil
			}
		}
	}
}

// decodeJSON is a small helper for the bound API.
func decodeJSON(f *netproto.Frame, v any) error {
	return json.Unmarshal(f.Payload, v)
}

// tlsConfig checks the server certificate against the TOFU store on either
// transport and records it in d.
func (d *pinnedDial) tlsConfig(ks *knownServers, canonicalAddr string) *tls.Config {
	return &tls.Config{
		// #nosec G402 -- VerifyConnection enforces the TOFU pin on every full or resumed handshake.
		InsecureSkipVerify: true,
		MinVersion:         tls.VersionTLS13,
		CurvePreferences:   tlscert.CurvePreferences(),
		VerifyConnection: func(state tls.ConnectionState) error {
			if len(state.PeerCertificates) == 0 {
				return fmt.Errorf("server presented no TLS certificate")
			}
			leaf := state.PeerCertificates[0]
			d.fingerprint = tlscert.FingerprintDER(leaf.Raw)
			d.certDER = append(d.certDER[:0], leaf.Raw...)
			d.notBefore = leaf.NotBefore
			d.notAfter = leaf.NotAfter
			if ks == nil {
				return nil
			}
			status, err := ks.verify(canonicalAddr, d.fingerprint)
			if err != nil {
				return fmt.Errorf("TLS trust store unavailable: %w", err)
			}
			switch status {
			case trustUnknown:
				d.firstSeen = true
				return nil
			case trustMismatch:
				return errFingerprintMismatch
			default:
				return nil
			}
		},
	}
}
