// app.go defines the Wails-bound application API. Methods on App are
// callable from the frontend; server state lives in the connManager.
package main

import (
	"context"
	"fmt"
	"log"
	"sync"
	"sync/atomic"
	"time"

	wailsRuntime "github.com/wailsapp/wails/v2/pkg/runtime"

	"noxa/internal/netproto"
	"noxa/internal/version"
)

// windowOpacityApply is replaceable in ordering tests. Production uses the
// platform implementation.
var windowOpacityApply = setWindowOpacity

// alwaysOnTopApply is replaceable in effect-ordering tests. Production uses
// Wails only when a live application context is available.
var alwaysOnTopApply = func(ctx context.Context, on bool) {
	if ctx != nil {
		wailsRuntime.WindowSetAlwaysOnTop(ctx, on)
	}
}

var (
	lifecyclePollInterval = 400 * time.Millisecond
	windowIsMinimized     = wailsRuntime.WindowIsMinimised
	windowUnminimize      = wailsRuntime.WindowUnminimise
	windowHide            = wailsRuntime.WindowHide
	windowMarkHidden      = trayMarkHidden
)

// The native window normally exists before DOM-ready. Stop startup polling
// after 20 seconds; DOM-ready gets a final attempt if initialization was slow.
const windowOpacityStartupAttempts = 50

// App is the Wails application.
type App struct {
	fileGrants          fileGrantStore
	displayCapturePower displayCapturePower
	connectionBenchmark connectionBenchmarkOperation
	loginCredentials    loginCredentialState
	update              updateOperation
	overlayMu           sync.Mutex
	overlay             gamingOverlayWindow
	overlayStopped      bool
	ctx                 context.Context
	// Attachment seams keep the native dialog, transfer, and final replacement
	// independently testable without putting plaintext or destination paths on
	// the Wails/JavaScript boundary. Nil fields use production implementations.
	chatAttachmentFetch      func(cm *connManager, channelID int64, folder, storage string) ([]byte, error)
	chatAttachmentSaveDialog func(context.Context, wailsRuntime.SaveDialogOptions) (string, error)
	chatAttachmentWrite      func(string, []byte) error
	lifecycleMu              sync.Mutex
	lifecycleCancel          context.CancelFunc
	lifecycleStopped         bool
	// Wails invokes beforeClose for programmatic Quit as well as window close.
	// Explicit Quit and update restart bypass close-to-tray.
	quitting atomic.Bool
	// update.mu guards the one-shot native restart envelope.
	updateReconnect string
	// The session captured with updateReconnect and its token: the only one
	// an update handover may move (protected by update.mu).
	updateHandoverCM        *connManager
	updateHandoverToken     string
	updateReconnectConsumed bool
	// closeMu guards the renderer readiness and one pending goodbye handshake.
	closeMu                 sync.Mutex
	closeNotificationsReady bool
	closePending            bool
	closeTimer              *time.Timer
	// cm is the ACTIVE tab's connManager (281 multi-server tabs): all
	// bindings keep operating on it. Background tabs live in tabs and their
	// events are journaled/replayed by tabs.go. Access via cmLoad/cmStore
	// (atomic; tab switches race with bindings).
	cm       atomic.Pointer[connManager]
	tabs     map[string]*tabState
	tabOrder []string
	tabsMu   sync.Mutex
	// activationPublishMu serializes frontend reset/replay batches. The
	// generation itself is guarded by tabsMu; publication never holds tabsMu
	// across Wails event delivery.
	activationPublishMu  sync.Mutex
	activationGeneration uint64
	activeID             string
	tabSeq               atomic.Uint64
	settings             Settings
	// settingsMu guards settings fields accessed by background goroutines.
	settingsMu sync.Mutex
	// settingsTxMu serializes the complete durable-settings transaction. It
	// deliberately remains separate from settingsMu: a transaction reads or
	// publishes memory under settingsMu, but holds no settings lock while it
	// writes the snapshot to disk.
	settingsTxMu sync.Mutex
	// settingsEffectMu serializes OS/Wails/hotkey effects independently of
	// settingsMu. Commit generations are per effect family: an always-on-top
	// update must not suppress a pending opacity application (and vice versa).
	settingsEffectMu            sync.Mutex
	lobbyPrivacyMu              sync.Mutex
	hotkeyEffectGeneration      uint64
	opacityEffectGeneration     uint64
	alwaysOnTopEffectGeneration uint64
	settingsGeneration          uint64
	// settingsPath overrides the settings file location (tests; empty =
	// default UserConfigDir path).
	settingsPath string
	// knownServers is the shared TOFU store for all tabs.
	knownServers *knownServers
	// eventEmit is a test seam for observing App-level Wails events. Nil uses
	// the real runtime event emitter.
	eventEmit func(name string, payload any)
	// beforeSettingsEffect is a deterministic test barrier after an effect has
	// read its first snapshot and before it can claim the serialized commit.
	beforeSettingsEffect func(uint64, Settings)
	// beforeSettingsTransaction is a deterministic test seam immediately
	// before a caller queues for the durable-settings transaction.
	beforeSettingsTransaction func()

	hkMu             sync.Mutex
	hotkeys          map[string]*hotkeyReg
	hotkeyGeneration map[string]uint64
	hotkeysClosed    bool
	// hotkeyProfile is the profile of the active tab's bookmark ("" = base keys).
	hotkeyProfile    string

	// opacityMu serialises OS-level setWindowOpacity calls so the background
	// watcher and SetWindowOpacity cannot interleave and leave persisted vs.
	// visible opacity divergent (292).
	opacityMu sync.Mutex

	// dmMu serialises the local DM logs — every append rewrites a whole
	// file, so two concurrent DMs with one peer would otherwise lose one (122).
	dmMu sync.Mutex
	// dmPending holds direct-message edits and deletions whose original has
	// not reached the local log yet (guarded by dmMu, see dm_changes.go).
	dmPending dmPendingChanges
	// dmDisappear schedules disappearing-message expiry (dm_disappearing.go).
	dmDisappear dmDisappearState

	// identityMu serializes identity-store reads and mutations. Identity files
	// are account credentials, so interleaving a switch/regeneration/delete
	// must never select one path and write another.
	identityMu sync.Mutex
	// Cancellation must not wait for the identity-store lock held by the search.
	identityLevelMu     sync.Mutex
	identityLevelID     string
	identityLevelCancel context.CancelFunc
	// identityGeneration invalidates local-history contexts even when the
	// selected identity is changed away and back before the UI catches up.
	// It is guarded by identityMu.
	identityGeneration uint64
	// toasts holds Windows notification registration and issued tokens (501).
	toasts nativeToastState
	// deepLink holds a noxa:// link until the frontend is ready (90).
	deepLink deepLinkInbox
}

// NewApp creates a new App.
func NewApp() *App {
	return &App{
		settings: loadSettings(),
		hotkeys:  make(map[string]*hotkeyReg),
		tabs:     make(map[string]*tabState),
		// Queued before Wails runs, so a second-instance link always arrives later and wins.
		deepLink: deepLinkInbox{pending: launchDeepLink},
	}
}

func (a *App) beforeClose(ctx context.Context) bool {
	return a.requestClose(ctx, false)
}

// Quit exits explicitly, even when closing the window normally hides it.
func (a *App) Quit() {
	if a.ctx == nil {
		return
	}
	if !a.requestClose(a.ctx, true) && !a.quitting.Swap(true) {
		wailsQuit(a.ctx)
	}
}

// cmLoad returns the active tab's connManager (may be nil).
func (a *App) cmLoad() *connManager { return a.cm.Load() }

// requireCM captures the active manager exactly once for an operation. A tab
// switch after this point must not redirect the rest of that operation.
func (a *App) requireCM() (*connManager, error) {
	cm := a.cmLoad()
	if cm == nil {
		return nil, fmt.Errorf("not connected")
	}
	return cm, nil
}

// cmStore sets the active tab's connManager.
func (a *App) cmStore(cm *connManager) { a.cm.Store(cm) }

func (a *App) domReady(ctx context.Context) {
	// A handover window stays hidden until it takes over the session.
	if incomingHandover == nil {
		restoreUpdateWindow()
	}
	if err := a.restoreWindowOpacityOnce(ctx); err != nil && err != context.Canceled {
		log.Printf("window opacity at DOM-ready: %v", err)
	}
	trayRefreshWindowIcon()
}

// startup is called when the app starts.
func (a *App) startup(ctx context.Context) {
	a.ctx = ctx
	if startDesktopTray != nil {
		startDesktopTray()
	}
	// Finish identity deletions interrupted by a crash (restore or erase).
	go guardCrash("ratchet store sweep", a.sweepRatchetStores)
	if path, err := knownServersPath(); err == nil {
		a.knownServers = loadKnownServersAt(path)
	} else {
		a.knownServers = &knownServers{Servers: map[string]string{}, loadErr: trustStoreUnavailable("locate path: %v", err)}
	}
	a.registerHotkeys()
	if h := incomingHandover; h != nil {
		h.watchParent(a)
	}
	// (501) Windows Action Center notifications: per-user registration only.
	go guardCrash("native notifications", a.initNativeToasts)
	// (88, 90) startup entry path refresh and noxa:// registration.
	go guardCrash("desktop integration", registerDesktopIntegration)
	// (F8) an update-started process becomes the single instance once the old one is gone.
	go guardCrash("single instance", a.adoptSingleInstance)
	// (291) restore always-on-top.
	a.settingsMu.Lock()
	alwaysOnTop := a.settings.AlwaysOnTop
	a.settingsMu.Unlock()
	if alwaysOnTop {
		wailsRuntime.WindowSetAlwaysOnTop(ctx, true)
	}
	a.lifecycleMu.Lock()
	if a.lifecycleCancel != nil {
		a.lifecycleCancel()
	}
	watchCtx, cancel := context.WithCancel(ctx)
	a.lifecycleCancel = cancel
	a.lifecycleStopped = false
	a.lifecycleMu.Unlock()
	go guardCrash("window-opacity", func() { a.restoreWindowOpacity(watchCtx) })
	go guardCrash("window-watch", func() { a.watchMinimized(watchCtx) })
	// (28) Disappearing direct messages expire on this device.
	go guardCrash("disappearing messages", func() { a.runDisappearingSweeper(watchCtx.Done()) })
}

// windowWatch restores the persisted opacity once the native window exists
// (292) and polls the minimised state (288). Wails v2 emits no minimize
// event, but WindowIsMinimised is a live query, so acting on the rising edge
// is what puts a minimised window in the tray instead of the taskbar.
func (a *App) restoreWindowOpacity(ctx context.Context) {
	tick := time.NewTicker(lifecyclePollInterval)
	defer tick.Stop()
	for range windowOpacityStartupAttempts {
		select {
		case <-ctx.Done():
			return
		case <-tick.C:
		}
		err := a.restoreWindowOpacityOnce(ctx)
		if err == nil || err == context.Canceled {
			return
		}
	}
}

func (a *App) restoreWindowOpacityOnce(ctx context.Context) error {
	// Use the same effect ordering as settings edits, then read the newest
	// snapshot after acquiring the native effect lock. A delayed startup or
	// DOM-ready restore must not overwrite a newer user-selected opacity.
	a.settingsEffectMu.Lock()
	defer a.settingsEffectMu.Unlock()
	a.opacityMu.Lock()
	defer a.opacityMu.Unlock()
	a.lifecycleMu.Lock()
	defer a.lifecycleMu.Unlock()
	if a.lifecycleStopped || ctx.Err() != nil {
		return context.Canceled
	}
	a.settingsMu.Lock()
	opacity := a.settings.WindowOpacity
	a.settingsMu.Unlock()
	return windowOpacityApply(opacity)
}

func (a *App) watchMinimized(ctx context.Context) {
	tick := time.NewTicker(lifecyclePollInterval)
	defer tick.Stop()
	wasMin := false
	for {
		select {
		case <-ctx.Done():
			return
		case <-tick.C:
		}
		if a.ctx == nil {
			continue
		}
		a.settingsMu.Lock()
		minimizeToTray := a.settings.MinimizeToTray
		a.settingsMu.Unlock()
		min := windowIsMinimized(a.ctx)
		if min && !wasMin && minimizeToTray {
			// unminimise before hiding: a window hidden while minimised comes
			// back minimised when the tray shows it again.
			windowUnminimize(a.ctx)
			windowHide(a.ctx)
			windowMarkHidden()
		}
		wasMin = min
	}
}

// SetWindowOpacity sets the window transparency in percent (292) and persists
// it. The value is clamped so the window can never be made invisible and
// therefore unclickable.
func (a *App) SetWindowOpacity(pct int) string {
	if pct < 20 {
		pct = 20
	}
	if pct > 100 {
		pct = 100
	}
	generation, err := a.updateSettings(func(settings Settings) Settings {
		settings.WindowOpacity = pct
		return settings
	})
	if err != nil {
		return err.Error()
	}
	if err := a.applyOpacityEffect(generation); err != nil {
		return err.Error()
	}
	return ""
}

// shutdown is called when the app closes.
func (a *App) shutdown(_ context.Context) {
	if err := shutdownTaskbarOverlay(); err != nil {
		log.Printf("taskbar shutdown: %v", err)
	}
	if err := a.displayCapturePower.shutdown(); err != nil {
		log.Printf("display capture power shutdown: %v", err)
	}
	a.cancelConnectionBenchmark()
	a.cancelCloseNotification()
	a.closeGamingOverlay()
	a.lifecycleMu.Lock()
	a.lifecycleStopped = true
	if a.lifecycleCancel != nil {
		a.lifecycleCancel()
		a.lifecycleCancel = nil
	}
	a.lifecycleMu.Unlock()
	a.hkMu.Lock()
	a.hotkeysClosed = true
	for action, reg := range a.hotkeys {
		reg.stop()
		delete(a.hotkeys, action)
	}
	a.hkMu.Unlock()
	for _, ts := range a.tabsRegistry() {
		ts.cm.disconnect()
	}
	closeDailyLogs()
}

// Connect dials the server and authenticates. nickname is the account
// nickname (or unique ID); with an empty password the client logs in as a
// guest using its own generated identity. It returns "" on success or the
// failure reason.
func (a *App) Connect(addr, nickname, password, serverPassword string) string {
	return a.ConnectTab(addr, nickname, password, serverPassword)
}

// ConnectGuest dials the server and authenticates as a guest using the
// client's own Ed25519 identity (key-derived unique ID). It returns "" on
// success or the failure reason.
func (a *App) ConnectGuest(addr, nickname string) string {
	return a.ConnectGuestTab(addr, nickname)
}

// Disconnect closes the server connection.
func (a *App) Disconnect() {
	a.tabsMu.Lock()
	activeID := a.activeID
	a.tabsMu.Unlock()
	if activeID != "" {
		a.closeTab(activeID, true)
	}
}

// Connected reports whether the client is connected.
func (a *App) Connected() bool {
	cm := a.cmLoad()
	return cm != nil && cm.connected()
}

// JoinChannel joins (moves into) a channel.
func (a *App) JoinChannel(channelID int64) string {
	cm, err := a.requireCM()
	if err != nil {
		return err.Error()
	}
	return cm.joinChannel(channelID)
}

// JoinChannelForTab keeps channel navigation on its initiating server.
func (a *App) JoinChannelForTab(tabID string, channelID int64) string {
	cm, err := a.requireTabCM(tabID)
	if err != nil {
		return err.Error()
	}
	return cm.joinChannel(channelID)
}

func (cm *connManager) joinChannel(channelID int64) string {
	if err := cm.joinChannelAcknowledged(netproto.JoinChannel{ChannelID: channelID}); err != nil {
		return err.Error()
	}
	return ""
}

// MoveClient moves another client into a channel (gated server-side by
// i_client_move_power; 305 drag & drop).
func (a *App) MoveClient(clientID string, channelID int64) string {
	cm, err := a.requireCM()
	if err != nil {
		return err.Error()
	}
	return cm.moveClient(clientID, channelID)
}

// MoveClientForTab rejects actions from another server's view.
func (a *App) MoveClientForTab(tabID string, clientID string, channelID int64) string {
	cm, err := a.requireTabCM(tabID)
	if err != nil {
		return err.Error()
	}
	return cm.moveClient(clientID, channelID)
}

func (cm *connManager) moveClient(clientID string, channelID int64) string {
	if err := cm.moveClientAcknowledged(netproto.MoveClient{
		ClientID: clientID, ChannelID: channelID,
	}); err != nil {
		return err.Error()
	}
	return ""
}

// GetICEServers returns the ICE servers the server provided at connect
// (STUN/TURN), or nil when the client should use its built-in defaults.
func (a *App) GetICEServers() []netproto.ICEServer {
	cm, err := a.requireCM()
	if err != nil {
		return nil
	}
	return cm.iceServersSnapshot()
}

// GetMediaLimits returns the current connection's advertised publishing limits.
func (a *App) GetMediaLimits() netproto.MediaLimits {
	cm, err := a.requireCM()
	if err != nil {
		return netproto.MediaLimits{}
	}
	return cm.mediaLimitsSnapshot()
}

// ServerFingerprint returns the SHA-256 fingerprint of the current (or last
// attempted) server's control-channel certificate, or "" for plaintext.
func (a *App) ServerFingerprint() string {
	cm := a.cmLoad()
	if cm == nil {
		return ""
	}
	_, fp, _ := cm.securitySnapshot()
	return fp
}

const certificateClockSkewTolerance = 10 * time.Minute

// CertificateClockWarning returns an advisory warning when the local system
// time is well outside the peer certificate's validity window. Fingerprint
// verification remains authoritative; this warning never changes trust state.
func (a *App) CertificateClockWarning() string {
	cm := a.cmLoad()
	if cm == nil || !cm.connected() {
		return ""
	}
	notBefore, notAfter, trusted := cm.certificateValiditySnapshot()
	if !trusted {
		return ""
	}
	return certificateClockWarning(time.Now(), notBefore, notAfter)
}

func certificateClockWarning(now, notBefore, notAfter time.Time) string {
	const trustContext = "noXa connected using fingerprint pinning; certificate dates did not decide trust. "
	if now.IsZero() || notBefore.IsZero() || notAfter.IsZero() {
		return ""
	}
	if !notAfter.After(notBefore) {
		return trustContext + "The server certificate has an invalid validity window; " +
			"certificate-validity checks are unreliable"
	}
	// Certificate dates come from the peer, not an authenticated time source.
	// Keep the diagnosis conditional and advisory; TOFU remains authoritative.
	if now.Before(notBefore.Add(-certificateClockSkewTolerance)) {
		return fmt.Sprintf(
			trustContext+"The local system clock may be inaccurate, or the server certificate dates may be unusual: "+
				"certificate validity starts at %s; check date, time, and time zone before relying on certificate validity",
			notBefore.UTC().Format(time.RFC3339),
		)
	}
	if now.After(notAfter.Add(certificateClockSkewTolerance)) {
		return fmt.Sprintf(
			trustContext+"The local system clock may be inaccurate, or the server certificate may be expired: "+
				"certificate validity ended at %s; check date, time, and time zone before relying on certificate validity",
			notAfter.UTC().Format(time.RFC3339),
		)
	}
	return ""
}

// TrustServerFingerprint pins fp for addr in the TOFU store (explicit user
// action after a fingerprint-mismatch warning).
func (a *App) TrustServerFingerprint(addr, fp string) string {
	ks := a.knownServers
	if ks == nil {
		if cm := a.cmLoad(); cm != nil {
			ks = cm.knownServers
		}
	}
	if ks == nil {
		return "trust store unavailable"
	}
	if addr == "" || fp == "" {
		return "address and fingerprint are required"
	}
	normalized, err := normalizeFingerprint(fp)
	if err != nil {
		return "invalid fingerprint: " + err.Error()
	}
	trustAddr, _, err := serverAddress(addr)
	if err != nil {
		return err.Error()
	}
	if err := ks.trust(trustAddr, normalized); err != nil {
		return err.Error()
	}
	return ""
}

// ConnectionSecurity describes how the current connection is secured, for
// display in the UI: "TLS (fingerprint …[, first seen])", "PLAINTEXT", or
// "offline".
func (a *App) ConnectionSecurity() string {
	cm := a.cmLoad()
	if cm == nil || !cm.connected() {
		return "offline"
	}
	tlsUsed, fp, newServer := cm.securitySnapshot()
	return connectionSecurity(tlsUsed, fp, newServer)
}

func connectionSecurity(tlsUsed bool, fp string, newServer bool) string {
	if !tlsUsed {
		return "PLAINTEXT — traffic is NOT encrypted"
	}
	if newServer {
		return "TLS (new server fingerprint pinned: " + fp + ")"
	}
	return "TLS (fingerprint " + fp + ")"
}

// MOTD returns the server's message of the day delivered in the AuthResponse
// ("" when unset or offline). Surfaced in chat once per connect (133).
func (a *App) MOTD() string {
	cm, err := a.requireCM()
	if err != nil {
		return ""
	}
	return cm.motdSnapshot()
}

// MOTDForTab reads the notice only from the displayed server's connection.
func (a *App) MOTDForTab(tabID string) (string, error) {
	cm, err := a.requireTabCM(tabID)
	if err != nil {
		return "", err
	}
	return cm.motdSnapshot(), nil
}

// AcceptServerRules accepts exactly the rules revision displayed by the
// blocking first-join prompt (216). The server answers with another
// ServerRules frame: an empty payload closes the gate, while changed rules
// replace the prompt and require a fresh click.
func (a *App) AcceptServerRules(hash string) string {
	if hash == "" {
		return "rules hash is required"
	}
	m := a.cmLoad()
	if m == nil {
		return "not connected"
	}
	return m.acceptServerRules(hash)
}

// AcceptServerRulesForTab submits the displayed revision to its original server.
// The server_rules event remains the authoritative acceptance response.
func (a *App) AcceptServerRulesForTab(tabID, hash string) string {
	m, err := a.requireTabCM(tabID)
	if err != nil {
		return err.Error()
	}
	return m.acceptServerRules(hash)
}

func (m *connManager) acceptServerRules(hash string) string {
	if hash == "" {
		return "rules hash is required"
	}
	if err := m.write(netproto.MsgServerRulesAccept, netproto.ServerRulesAccept{Hash: hash}); err != nil {
		return err.Error()
	}
	return ""
}

// ClientID returns the server-assigned client ID of the current connection
// ("" when not connected).
func (a *App) ClientID() string {
	// the tab-switch identity refresh (281) can reach this while no manager is
	// stored, and clientIDSnapshot takes its mutex before reading.
	m := a.cmLoad()
	if m == nil {
		return ""
	}
	return m.clientIDSnapshot()
}

// SetPrioritySpeaker toggles the calling client's priority-speaker flag
// (gated server-side by b_client_priority_speaker). It returns "" on success
// or the failure reason.
func (a *App) SetPrioritySpeaker(active bool) string {
	cm, err := a.requireCM()
	if err != nil {
		return err.Error()
	}
	return cm.mediaControl(netproto.MediaControlSaved{Operation: netproto.MsgPrioritySpeaker, Active: active})
}

// SendChat sends a chat message. scope is "global", "channel", or "direct"
// (target = channel ID for "channel", unique ID for "direct"). Messages are
// encrypted in the backend (4b): DMs are true E2EE (nacl/box), channel and
// global use the server-distributed scope keys (secretbox).
func (a *App) SendChat(scope, target, text string) string {
	return a.sendChat(scope, target, text, 0)
}

// SendChatReply sends a channel/global reply with an explicit parent id.
func (a *App) SendChatReply(scope, target, text string, replyToID int64) string {
	return a.sendChat(scope, target, text, replyToID)
}

// SendChatForTab captures the displayed server before encrypting a message.
func (a *App) SendChatForTab(tabID, scope, target, text string) string {
	return a.SendChatReplyForTab(tabID, scope, target, text, 0)
}

// SendChatReplyForTab binds encryption and delivery to the initiating tab.
func (a *App) SendChatReplyForTab(tabID, scope, target, text string, replyToID int64) string {
	cm, err := a.requireTabCM(tabID)
	if err != nil {
		return err.Error()
	}
	return sendChatWith(cm, scope, target, text, replyToID)
}

func (a *App) sendChat(scope, target, text string, replyToID int64) string {
	if text == "" {
		return "empty message"
	}
	cm, err := a.requireCM()
	if err != nil {
		return err.Error()
	}
	return sendChatWith(cm, scope, target, text, replyToID)
}

// SendChatOperationForTab is SendChatReplyForTab with the caller's stable
// operation ID: the composer mints it once per user operation (attachment,
// voice, quick DM, retry of the same item) and passes the same ID on every
// retry, so an uncertain new-protocol send resolves its original operation
// instead of sealing a second one. Legacy sends ignore it.
func (a *App) SendChatOperationForTab(tabID, scope, target, text string, replyToID int64, operationID string) string {
	cm, err := a.requireTabCM(tabID)
	if err != nil {
		return err.Error()
	}
	// The outbox namespace (identity + server + certificate) is captured
	// BEFORE the send: an uncertain entry never lands in another server's
	// outbox after a reconnect during the send.
	tracked := scope == "direct" && cm.ratchetConfigured() && validOperationID(operationID)
	store, storeErr := chatOutboxStore{}, error(nil)
	if tracked {
		store, storeErr = a.outboxStore(cm)
	}
	var ttl int64
	if scope == "direct" {
		ttl = cm.disappearingTTL(target)
	}
	result, err := sendChatOperationTTL(cm, scope, target, text, replyToID, operationID, ttl)
	// An uncertain new-protocol send becomes an "uncertain" outbox entry under
	// the SAME operation ID: it survives a restart, and only an explicit Retry
	// of that entry resolves the original (a new identical message is a new
	// operation). Success forgets it. Failing to keep it is reported, never
	// silent.
	if tracked {
		if result == "" {
			if storeErr == nil {
				a.forgetOutboxOperation(cm, store, operationID)
			}
		} else if ratchetUncertain(err) {
			if storeErr == nil {
				storeErr = a.keepOutboxOperation(cm, store, scope, target, text, operationID, result, ttl)
			}
			if storeErr != nil {
				result += " (it could not be kept in the outbox for a later retry: " + storeErr.Error() + ")"
			}
		}
	}
	return result
}

func sendChatWith(cm *connManager, scope, target, text string, replyToID int64) string {
	return sendChatOperation(cm, scope, target, text, replyToID, "")
}

func sendChatOperation(cm *connManager, scope, target, text string, replyToID int64, operationID string) string {
	result, _ := sendChatOperationErr(cm, scope, target, text, replyToID, operationID)
	return result
}

// sendChatOperationErr also returns the new-protocol error, so the caller can
// tell an uncertain committed attempt from a send that never started.
func sendChatOperationErr(cm *connManager, scope, target, text string, replyToID int64, operationID string) (string, error) {
	var ttl int64
	if scope == "direct" {
		ttl = cm.disappearingTTL(target)
	}
	return sendChatOperationTTL(cm, scope, target, text, replyToID, operationID, ttl)
}

// sendChatOperationTTL sends with the disappearing-messages timer captured by
// the caller (direct, new protocol only).
func sendChatOperationTTL(cm *connManager, scope, target, text string, replyToID int64, operationID string, ttl int64) (string, error) {
	if text == "" {
		return "empty message", nil
	}
	if scope == "direct" && cm.ratchetConfigured() {
		// One durable operation per user intent; without a caller ID the
		// intent is this single call. No legacy fallback once configured.
		if operationID == "" {
			operationID = newClientMsgID()
		}
		if !validOperationID(operationID) {
			return "invalid message operation", nil
		}
		if _, err := cm.sendRatchetDirect(nil, operationID, target, text, ttl); err != nil {
			return ratchetFailure(err).Error(), err
		}
		return "", nil
	}
	msg, err := cm.encryptChat(scope, target, text)
	if err != nil {
		return encryptFailure(err).Error(), nil
	}
	if scope != "direct" {
		msg.ReplyToID = replyToID
	}
	if err := cm.sendChatWithKeyRetry(msg, text); err != nil {
		return err.Error(), nil
	}
	return "", nil
}

// validOperationID accepts the composer's UUIDs (and other short safe IDs).
func validOperationID(id string) bool {
	if id == "" || len(id) > 128 {
		return false
	}
	for _, r := range id {
		if (r < 'a' || r > 'z') && (r < 'A' || r > 'Z') && (r < '0' || r > '9') && r != '-' && r != '_' && r != ':' {
			return false
		}
	}
	return true
}

// WhisperSet configures the whisper list and mode.
func (a *App) WhisperSet(uniqueIDs []string, channelIDs []int64, active bool) string {
	cm, err := a.requireCM()
	if err != nil {
		return err.Error()
	}
	return cm.mediaControl(netproto.MediaControlSaved{Operation: netproto.MsgWhisperSet, UniqueIDs: uniqueIDs, ChannelIDs: channelIDs, Active: active})
}

// webRTCOfferWith sends the browser's SDP offer and returns the server's
// answer. The offer's tracks declare which slot every outbound track occupies
// (70): the router carries one source per slot, so an undeclared second audio
// track would contend with the microphone for the default slot and one of
// them would be dropped. The declaration REPLACES the previous one, so every
// offer must carry the complete list. Channel media is end-to-end encrypted
// only: the one bridge is WebRTCOfferSecureForTab (media_e2ee.go); there is
// no plaintext offer method.
func (cm *connManager) webRTCOfferWith(offer netproto.WebRTCOffer) (string, error) {
	f, err := cm.request(netproto.MsgWebRTCOffer, netproto.MsgWebRTCAnswer, offer, 10*time.Second)
	if err != nil {
		return "", err
	}
	var answer netproto.WebRTCAnswer
	if err := decodeJSON(f, &answer); err != nil {
		return "", err
	}
	return answer.SDP, nil
}

// WebRTCAnswer forwards a renegotiation answer to the server.
func (a *App) WebRTCAnswer(sdp string) {
	if cm, err := a.requireCM(); err == nil {
		_ = cm.write(netproto.MsgWebRTCAnswer, netproto.WebRTCAnswer{SDP: sdp})
	}
}

// SendICECandidate forwards a browser ICE candidate to the server.
func (a *App) SendICECandidate(candidate, sdpMid string, sdpMLineIndex uint16) {
	cm, err := a.requireCM()
	if err != nil {
		return
	}
	_ = cm.write(netproto.MsgICECandidate, netproto.ICECandidate{
		Candidate:     candidate,
		SDPMid:        sdpMid,
		SDPMLineIndex: sdpMLineIndex,
	})
}

// SetScreenShare declares screen-share state to the channel.
func (a *App) SetScreenShare(active bool) string {
	return a.SetScreenShareQuality(active, 0)
}

// SetScreenShareQuality declares state plus the requested capture height so
// the server can apply the granular 1080p permission.
func (a *App) SetScreenShareQuality(active bool, maxHeight int) string {
	// the voice teardown declares "not sharing" while disconnecting, and a
	// tab switch stores a nil manager: write takes its mutex before looking
	// at the connection, so a nil manager panics rather than erroring.
	m := a.cmLoad()
	if m == nil {
		return "not connected"
	}
	return m.mediaControl(netproto.MediaControlSaved{Operation: netproto.MsgScreenShare, Active: active, MaxHeight: maxHeight})
}

// SetVideoQuality requests a simulcast layer for the video this client
// receives: "high", "mid", or "low" (server maps to RID f/h/q).
func (a *App) SetVideoQuality(quality string) string {
	m := a.cmLoad()
	if m == nil {
		return "not connected"
	}
	return m.mediaControl(netproto.MediaControlSaved{Operation: netproto.MsgVideoQuality, Quality: quality})
}

// SetMuted records the mute state (drives the status display; the actual
// track toggling happens in the frontend).
func (a *App) SetMuted(muted bool) {
	if cm := a.cmLoad(); cm != nil {
		cm.emit("muted", muted)
	}
}

// SetPTT records the push-to-talk state.
func (a *App) SetPTT(active bool) {
	if cm := a.cmLoad(); cm != nil {
		cm.emit("ptt", active)
	}
}

// SetAvatar uploads an avatar image (base64).
func (a *App) SetAvatar(dataBase64 string) string {
	cm, err := a.requireCM()
	if err != nil {
		return err.Error()
	}
	return cm.setAvatar(dataBase64)
}

// SetAvatarForTab rejects actions from another server's view.
func (a *App) SetAvatarForTab(tabID string, dataBase64 string) string {
	cm, err := a.requireTabCM(tabID)
	if err != nil {
		return err.Error()
	}
	return cm.setAvatar(dataBase64)
}

func (cm *connManager) setAvatar(dataBase64 string) string {
	if err := cm.mutateAsset(netproto.MsgAvatarSet, "", "", dataBase64); err != nil {
		return err.Error()
	}
	return ""
}

// SetAlwaysOnTop toggles always-on-top (291) and persists the setting.
func (a *App) SetAlwaysOnTop(on bool) {
	generation, err := a.updateSettings(func(settings Settings) Settings {
		settings.AlwaysOnTop = on
		return settings
	})
	if err != nil {
		log.Printf("saving always-on-top setting failed: %v", err)
		return
	}
	if err := a.applyAlwaysOnTopEffect(generation); err != nil {
		log.Printf("applying always-on-top setting failed: %v", err)
	}
}

// Greet is kept from the scaffold as a binding smoke test.
func (a *App) Greet(name string) string {
	return fmt.Sprintf("Hello %s, welcome to noXa!", name)
}

// ClientVersion returns the full embedded version string.
func (a *App) ClientVersion() string {
	return version.String()
}

// ClientVersionShort returns the canonical semantic build identity.
func (a *App) ClientVersionShort() string {
	return version.Short()
}

// IdentityUID returns the unique ID derived from the client's identity key
// (used by the login screen to show the auto-generated identity).
func (a *App) IdentityUID() string {
	a.identityMu.Lock()
	defer a.identityMu.Unlock()
	id, _, err := a.activeIdentityLocked()
	if err != nil {
		return ""
	}
	uid, err := id.uniqueID()
	if err != nil {
		return ""
	}
	return uid
}

// GetAvatar fetches a user's avatar from the server.
func (a *App) GetAvatar(uniqueID string) (netproto.AvatarData, error) {
	cm, err := a.requireCM()
	if err != nil {
		return netproto.AvatarData{}, err
	}
	return cm.getAvatar(uniqueID)
}

// GetAvatarForTab fetches an avatar from the displayed server only.
func (a *App) GetAvatarForTab(tabID, uniqueID string) (netproto.AvatarData, error) {
	cm, err := a.requireTabCM(tabID)
	if err != nil {
		return netproto.AvatarData{}, err
	}
	return cm.getAvatar(uniqueID)
}

func (cm *connManager) getAvatar(uniqueID string) (netproto.AvatarData, error) {
	f, err := cm.request(netproto.MsgAvatarGet, netproto.MsgAvatarData,
		netproto.AvatarGet{UniqueID: uniqueID}, 5*time.Second)
	if err != nil {
		return netproto.AvatarData{}, err
	}
	var data netproto.AvatarData
	if err := decodeJSON(f, &data); err != nil {
		return netproto.AvatarData{}, err
	}
	return data, nil
}

// GetClientInfo fetches the connection info of an online client (TS3-style
// Client Info dialog).
func (a *App) GetClientInfo(clientID string) (netproto.ClientInfoResponse, error) {
	cm, err := a.requireCM()
	if err != nil {
		return netproto.ClientInfoResponse{}, err
	}
	return cm.getClientInfo(clientID)
}

// GetClientInfoForTab keeps connection queries on their originating server.
func (a *App) GetClientInfoForTab(tabID, clientID string) (netproto.ClientInfoResponse, error) {
	cm, err := a.requireTabCM(tabID)
	if err != nil {
		return netproto.ClientInfoResponse{}, err
	}
	return cm.getClientInfo(clientID)
}

func (cm *connManager) getClientInfo(clientID string) (netproto.ClientInfoResponse, error) {
	f, err := cm.request(netproto.MsgClientInfoQuery, netproto.MsgClientInfoResponse,
		netproto.ClientInfoQuery{ClientID: clientID}, 5*time.Second)
	if err != nil {
		return netproto.ClientInfoResponse{}, err
	}
	var resp netproto.ClientInfoResponse
	if err := decodeJSON(f, &resp); err != nil {
		return netproto.ClientInfoResponse{}, err
	}
	return resp, nil
}
