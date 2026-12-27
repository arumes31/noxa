//go:build golden_client

// Executed alongside the real Wave 7A Go files in `client/` via `go run -overlay`
// by `rust/golden/client/gen.go`.
package main

import (
	"context"
	"crypto/sha256"
	"encoding/hex"
	"encoding/json"
	"errors"
	"flag"
	"fmt"
	"net"
	"os"
	"path/filepath"
	"strings"
	"sync"

	"noxa/internal/tlscert"
)

// Minimal headless shims for App/connManager symbols referenced by methods on
// settings.go, identity.go, srv.go, external_url.go, and bookmark_export.go
// that are not invoked by the pure/storage golden driver.
const (
	updateStartupPendingMessage = "update pending"
	chatTabLayoutLabel          = "noxa/chat-tab-layout/v1"
)

var errRatchetErasedLater = errors.New("erased later")

type loginCredentialState struct {
	mu sync.Mutex
}

type App struct {
	ctx                         context.Context
	settingsPath                string
	settings                    Settings
	settingsMu                  sync.Mutex
	settingsTxMu                sync.Mutex
	settingsEffectMu            sync.Mutex
	settingsGeneration          uint64
	hotkeyEffectGeneration      uint64
	opacityEffectGeneration     uint64
	alwaysOnTopEffectGeneration uint64
	opacityMu                   sync.Mutex
	identityMu                  sync.Mutex
	identityGeneration          uint64
	identityLevelMu             sync.Mutex
	identityLevelID             string
	identityLevelCancel         context.CancelFunc
	loginCredentials            loginCredentialState
	beforeSettingsTransaction   func()
	beforeSettingsEffect        func(uint64, Settings)
}

func (a *App) UpdateStartupPending() bool                       { return false }
func (a *App) emitPlain(string, any)                            {}
func (a *App) applySettingsHotkeys(Settings)                    {}
func (a *App) applyLobbyPrivacy() error                         { return nil }
func (a *App) validateDownloadFolder(string, string) error      { return nil }
func (a *App) finishRatchetDeletion(string) error               { return nil }
func (a *App) deleteIdentityWithStores(*identity, string) error { return nil }
func (a *App) loginPasswordStore() loginPasswordStore           { return loginPasswordStore{} }
func restoreRatchetIdentity(string)                             {}
func normalizeOverlayStyle(string) string                       { return "default" }
func windowOpacityApply(int) error                              { return nil }
func alwaysOnTopApply(context.Context, bool)                    {}
func validateHotkeySpec(string) error                           { return nil }

type connManager struct {
	lookupSRV srvLookup
}

func (m *connManager) dialEndpoint(context.Context, string, string) (net.Conn, error) {
	return nil, errors.New("unused in golden driver")
}

// Local-data hashing helpers (identical to client/ratchet_session.go,
// client/identity_local_data.go, client/dm_identity_trust.go).
func ratchetStoreKey(publicKey string) string {
	sum := sha256.Sum256([]byte("noxa-ratchet-identity-v1\x00" + publicKey))
	return hex.EncodeToString(sum[:16])
}

func localServerScope(pub [32]byte, canonical, fingerprint string) string {
	return fmt.Sprintf("%x\x00%s\x00%s", pub, canonical, fingerprint)
}

func localServerOwner(pub [32]byte, canonical, fingerprint string) [32]byte {
	return sha256.Sum256([]byte(localServerScope(pub, canonical, fingerprint)))
}

func chatTabLayoutName(pub [32]byte, canonical, fingerprint string) [32]byte {
	return sha256.Sum256([]byte(chatTabLayoutLabel + "|name|" + localServerScope(pub, canonical, fingerprint)))
}

func dmPinOwnerTag(local []byte) string {
	sum := sha256.Sum256(append([]byte("noxa-dm-pin-owner-v1\n"), local...))
	return hex.EncodeToString(sum[:])
}

func main() {
	verifyDir := flag.String("verify", "", "verify Rust-generated files in this directory")
	flag.Parse()
	if *verifyDir != "" {
		if err := verifyRust(*verifyDir); err != nil {
			fmt.Fprintf(os.Stderr, "verify failed: %v\n", err)
			os.Exit(1)
		}
		return
	}
	emitGolden()
}

func emitGolden() {
	// 1. TOFU address & fingerprint normalization.
	for _, addr := range []string{
		" Example.COM.:12333 ",
		"127.0.0.1:12",
		"[2001:0db8::1]:443",
		"[::ffff:127.0.0.1]:8443",
		"host",
		"host:0",
		"host:65536",
		"[::1]",
		":123",
	} {
		got, err := normalizeServerAddr(addr)
		fmt.Printf("tofu_addr|%s|ok=%v|%s\n", addr, err == nil, got)
	}

	sampleFP := tlscert.FingerprintDER([]byte("certificate"))
	for _, fp := range []string{strings.ToUpper(sampleFP), "  " + sampleFP + "  ", "", "aa:bb", strings.Repeat("gg:", 31) + "gg"} {
		got, err := normalizeFingerprint(fp)
		fmt.Printf("tofu_fp|%s|ok=%v|%s\n", fp, err == nil, got)
	}

	// 2. External URL allowlist.
	for _, raw := range []string{
		"https://example.com/a?b=c#d",
		"HTTP://example.com",
		"http://[::1]:8080/",
		"file:///C:/Windows/calc.exe",
		`\\host\share\x.exe`,
		"ms-settings:",
		"javascript:alert(1)",
		"https:///nohost",
		"https:example.com",
		"//example.com",
		"https://example.com/\x00",
		"",
	} {
		got, ok := externalURL(raw)
		fmt.Printf("ext_url|%q|ok=%v|%s\n", raw, ok, got)
	}

	// 3. Log secret redaction.
	for _, line := range []string{
		"device link https://chat.example.test/link#id=QmFzZTY0VXJsSWQ&k=c2VjcmV0 created",
		"typed code 7KQ3-PX2M for the phone",
		"resolution 2345-6789 stays",
		`result {"link_id":"abc","secret":"c2Vj","code":"7KQ3-PX2M","qr":"data:image/png;base64,AAAA"}`,
		"https://x.test/app/?token=abc123&page=2",
		"img data:image/png;base64," + strings.Repeat("Q", 100),
		"avatar override upload failed: timeout",
	} {
		fmt.Printf("redact|%s\n", string(redactLogSecrets([]byte(line))))
	}

	// 4. Rotated log filename matching.
	for _, name := range []string{
		"client-20260801.log",
		"client-20260801-120000.log",
		"client-20260801-.log",
		"client-unrelated.log",
		"client.log",
		"other-20260801.log",
	} {
		fmt.Printf("rotname|%s|%v\n", name, isRotatedLogName(name, "client", ".log"))
	}

	// 5. Safety QR payload & account pair digest.
	d := sha256.Sum256([]byte("pair"))
	p1, e1 := safetyQRPayload(safetyQRSchemePairwise, "me+/=", "peer_-", d[:])
	fmt.Printf("sqr_payload|o|ok=%v|%s\n", e1 == nil, p1)
	p2, e2 := safetyQRPayload(safetyQRSchemeAccount, "me", "peer", make([]byte, 32))
	fmt.Printf("sqr_payload|k|ok=%v|%s\n", e2 == nil, p2)
	_, e3 := safetyQRPayload("f", "me", "peer", make([]byte, 32))
	fmt.Printf("sqr_payload|f|ok=%v\n", e3 == nil)

	a, b := make([]byte, 32), make([]byte, 32)
	for i := range a {
		a[i], b[i] = byte(i+1), byte(255-i)
	}
	fmt.Printf("sqr_digest|%s\n", hex.EncodeToString(safetyAccountDigest("alice+/=", a, "Bob_-", b)))

	// 6. SRV serverAddress, canonicalServerDestination, resolveServerAddresses.
	for _, addr := range []string{
		"voice.example",
		"Voice.Example.",
		"voice.example:12333",
		"127.0.0.1",
		"2001:db8::1",
		"[::1]",
		"fe80::1%eth0",
		"[::1]:23456",
		"[::1",
		"https://voice.example",
		" ",
	} {
		trust, host, err := serverAddress(addr)
		if err != nil {
			trust, host = "", ""
		}
		canon, cerr := canonicalServerDestination(addr)
		if cerr != nil {
			canon = ""
		}
		fmt.Printf("srv_addr|%s|ok=%v|%s|%s|canon_ok=%v|%s\n", addr, err == nil, trust, host, cerr == nil, canon)
	}
	addrs, trust, err := resolveServerAddresses(context.Background(), "voice.example",
		func(context.Context, string, string, string) (string, []*net.SRV, error) {
			return "", []*net.SRV{
				{Target: "first.example.", Port: 23456, Priority: 0},
				{Target: "backup.example.", Port: 34567, Priority: 10},
			}, nil
		})
	fmt.Printf("srv_resolve|ok=%v|%s|%s\n", err == nil, trust, strings.Join(addrs, ","))
	nxAddrs, nxTrust, nxErr := resolveServerAddresses(context.Background(), "voice.example",
		func(context.Context, string, string, string) (string, []*net.SRV, error) {
			return "", nil, &net.DNSError{IsNotFound: true}
		})
	fmt.Printf("srv_nx|ok=%v|%s|%s\n", nxErr == nil, nxTrust, strings.Join(nxAddrs, ","))

	// 7. Bookmark credential key detection.
	for _, key := range []string{
		"password",
		"server_password",
		"apiKey",
		"api_key",
		"privateKey",
		"credentials",
		"pw",
		"spw",
		"server_pw",
		"account_pw",
		"password123",
		"my2password",
		"color",
		"nickname",
	} {
		fmt.Printf("credkey|%s|%v\n", key, isCredentialKey(key))
	}

	// 8. Login password key hashing & identity local-data hashes & PoW.
	for _, pair := range [][2]string{
		{"one:12333", "Alice"},
		{"a<b&c>d:12333", "user"},
	} {
		fmt.Printf("pwkey|%s|%s|%s\n", pair[0], pair[1], loginPasswordKey(pair[0], pair[1]))
	}
	fmt.Printf("pow|%d\n", securityLevelOf("dGVzdC1wdWJrZXk=", 0))
	fmt.Printf("pow100|%d\n", securityLevelOf("dGVzdC1wdWJrZXk=", 100))

	var pub32 [32]byte
	for i := range pub32 {
		pub32[i] = byte(i + 1)
	}
	fmt.Printf("ratchet_key|%s\n", ratchetStoreKey("pem-pub-sample"))
	owner := localServerOwner(pub32, "voice.example:12333", "aa:bb")
	layout := chatTabLayoutName(pub32, "voice.example:12333", "aa:bb")
	fmt.Printf("local_owner|%s\n", hex.EncodeToString(owner[:]))
	fmt.Printf("tab_layout|%s\n", hex.EncodeToString(layout[:]))
	fmt.Printf("pin_owner|%s\n", dmPinOwnerTag(pub32[:]))

	// 9. Identity ID validation & slug generation.
	emptyDir, err := os.MkdirTemp("", "noxa-golden-id-*")
	if err == nil {
		defer os.RemoveAll(emptyDir)
		for _, name := range []string{"My Work Profile!", "  ", "___", strings.Repeat("a", 50)} {
			fmt.Printf("id_slug|%s|%s\n", name, identityIDFromName(emptyDir, name))
		}
	}
	for _, id := range []string{"default", "work-2", "", "../x", "A", "a.b"} {
		fmt.Printf("id_valid|%s|%v\n", id, validateIdentityID(id) == nil)
	}

	// 10. Settings migration, normalization, and overlay colors.
	old := DefaultSettings()
	old.SettingsVersion = 0
	old.PlaySounds = false
	old.AutoAwayMessage = ""
	old.WindowOpacity = 0
	old.HotkeyPTT = "Space"
	old.ReconnectOnLoss = false
	old.SoundVolume = 0
	old.SpokenMessages = true
	old.GamingOverlayScale = 100
	old.GamingOverlayPosition = "top-right"
	old.Theme = "dark"
	old.ChatUndoSeconds = 5
	old.EventSounds["join"] = false
	old.EventSounds["kick"] = false
	m := normalizeSettings(migrateSettings(old))
	fmt.Printf("settings_mig|v=%d|ps=%v|away=%s|op=%d|ptt=%q|rec=%v|spk=%v|scale=%d|pos=%s|theme=%s|undo=%d|ocj=%v|ban=%v\n",
		m.SettingsVersion, m.PlaySounds, m.AutoAwayMessage, m.WindowOpacity, m.HotkeyPTT,
		m.ReconnectOnLoss, m.SpokenMessages, m.GamingOverlayScale, m.GamingOverlayPosition,
		m.Theme, m.ChatUndoSeconds, m.EventSounds["own_channel_join"], m.EventSounds["ban"])
	for _, hue := range []int{180, 195, 220, 235} {
		fmt.Printf("overlay_blue|%d|%s\n", hue, overlayBlueColor(hue))
	}
}

func verifyRust(dir string) error {
	// Verify Rust-written settings.json loads cleanly into Go's Settings.
	sPath := filepath.Join(dir, "settings.json")
	s := loadSettingsAt(sPath)
	if s.SettingsVersion != settingsVersion || s.Volume != 77 || s.ChatMaxLines != 333 || s.Theme != "midnight" {
		return fmt.Errorf("settings mismatch: v=%d vol=%d lines=%d theme=%q", s.SettingsVersion, s.Volume, s.ChatMaxLines, s.Theme)
	}
	if len(s.Bookmarks) != 1 || s.Bookmarks[0].Addr != "voice.example:12333" {
		return fmt.Errorf("bookmarks mismatch: %+v", s.Bookmarks)
	}

	// Verify Rust-written known_servers.json loads cleanly into Go's knownServers.
	ks := loadKnownServersAt(filepath.Join(dir, "known_servers.json"))
	if status, err := ks.verify("Voice.Example.:12333", "aa:bb:cc"); err != nil || status != trustOK {
		return fmt.Errorf("tofu verify failed: status=%v err=%v", status, err)
	}

	// Verify Rust-written plaintext identity.json decodes cleanly in Go.
	idRaw, err := os.ReadFile(filepath.Join(dir, "identity.json"))
	if err != nil {
		return err
	}
	id, err := decodeIdentity(idRaw)
	if err != nil {
		return fmt.Errorf("decodeIdentity: %w", err)
	}
	if _, err := id.uniqueID(); err != nil {
		return fmt.Errorf("uniqueID: %w", err)
	}
	if _, _, err := id.x25519(); err != nil {
		return fmt.Errorf("x25519: %w", err)
	}

	// Verify Rust-written bookmark export is valid JSON with credentials stripped.
	bmRaw, err := os.ReadFile(filepath.Join(dir, "bookmarks.json"))
	if err != nil {
		return err
	}
	var bm map[string]any
	if err := json.Unmarshal(bmRaw, &bm); err != nil {
		return fmt.Errorf("bookmarks json: %w", err)
	}
	if bm["include_credentials"] != false {
		return errors.New("expected include_credentials=false")
	}
	if strings.Contains(string(bmRaw), "hunter2") {
		return errors.New("credential leaked in Rust bookmark export")
	}
	return nil
}
