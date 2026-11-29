// extras_test.go covers server password, avatars, channel icons, complaints,
// client information, and screen share.
package server

import (
	"context"
	"encoding/base64"
	"encoding/json"
	"net"
	"strings"
	"sync"
	"testing"
	"time"

	"noxa/internal/auth"
	"noxa/internal/authorization"
	"noxa/internal/defaultavatars"
	"noxa/internal/netproto"
	"noxa/internal/store"
)

// --- fakes ------------------------------------------------------------------

// fakeComplaints implements ComplaintBackend, enforcing the open-complaint
// limit per reporter like the store does.
type fakeComplaints struct {
	mu     sync.Mutex
	rows   []store.Complaint
	nextID int64
}

func (f *fakeComplaints) AddComplaint(_ context.Context, reporter, target, reason string) error {
	f.mu.Lock()
	defer f.mu.Unlock()
	open := 0
	for _, c := range f.rows {
		if c.Reporter == reporter {
			open++
		}
	}
	if open >= store.MaxOpenComplaints {
		return store.ErrComplaintLimit
	}
	f.nextID++
	f.rows = append(f.rows, store.Complaint{
		ID: f.nextID, Reporter: reporter, Target: target, Reason: reason,
		CreatedAt: time.Unix(1700000000, 0),
	})
	return nil
}

func (f *fakeComplaints) ListComplaints(context.Context) ([]store.Complaint, error) {
	f.mu.Lock()
	defer f.mu.Unlock()
	return append([]store.Complaint(nil), f.rows...), nil
}

func (f *fakeComplaints) DeleteComplaintsAgainst(_ context.Context, target, reporter string) (int64, error) {
	f.mu.Lock()
	defer f.mu.Unlock()
	kept := f.rows[:0:0]
	var n int64
	for _, c := range f.rows {
		if c.Target == target && (reporter == "" || c.Reporter == reporter) {
			n++
			continue
		}
		kept = append(kept, c)
	}
	f.rows = kept
	return n, nil
}

func (f *fakeComplaints) count(reporter string) int {
	f.mu.Lock()
	defer f.mu.Unlock()
	n := 0
	for _, c := range f.rows {
		if c.Reporter == reporter {
			n++
		}
	}
	return n
}

// tinyPNG is a complete, decodable 1x1 PNG shared by the image-handler tests.
var tinyPNG = func() []byte {
	raw, err := base64.StdEncoding.DecodeString("iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNk+A8AAQUBAScY42YAAAAASUVORK5CYII=")
	if err != nil {
		panic(err)
	}
	return raw
}()

func b64(b []byte) string { return base64.StdEncoding.EncodeToString(b) }

// --- server password ----------------------------------------------------------

// TestServerPassword verifies the global server password gate: open server
// (no hash) accepts, wrong password rejects, correct accepts.
func TestServerPassword(t *testing.T) {
	hash, err := auth.HashPassword("hunter2")
	if err != nil {
		t.Fatalf("HashPassword: %v", err)
	}

	env := startTestEnv(t, nil)
	env.deps.ServerPasswordHash = hash
	defer env.stop()

	// Missing server password: rejected.
	conn := dialRetry(t, env.addr)
	defer func() { _ = conn.Close() }()
	send(t, conn, netproto.MsgAuthenticate, netproto.Authenticate{Username: "user-uid", Password: "pw", AuthorizationModels: []string{netproto.AuthorizationModelRolesV1}})
	f := readOfType(t, conn, netproto.MsgAuthResponse)
	var resp netproto.AuthResponse
	if err := netproto.Decode(f, &resp); err != nil {
		t.Fatalf("decode: %v", err)
	}
	if resp.OK {
		t.Fatal("auth without server password succeeded on a protected server")
	}

	// Wrong server password: rejected.
	send(t, conn, netproto.MsgAuthenticate, netproto.Authenticate{Username: "user-uid", Password: "pw", ServerPassword: "wrong", AuthorizationModels: []string{netproto.AuthorizationModelRolesV1}})
	f = readOfType(t, conn, netproto.MsgAuthResponse)
	if err := netproto.Decode(f, &resp); err != nil {
		t.Fatalf("decode: %v", err)
	}
	if resp.OK {
		t.Fatal("auth with wrong server password succeeded")
	}

	// Correct server password: accepted.
	send(t, conn, netproto.MsgAuthenticate, netproto.Authenticate{Username: "user-uid", Password: "pw", ServerPassword: "hunter2", AuthorizationModels: []string{netproto.AuthorizationModelRolesV1}})
	f = readOfType(t, conn, netproto.MsgAuthResponse)
	if err := netproto.Decode(f, &resp); err != nil {
		t.Fatalf("decode: %v", err)
	}
	if !resp.OK {
		t.Fatalf("auth with correct server password failed: %s", resp.Reason)
	}
}

// --- avatar -----------------------------------------------------------------

// TestAvatarSetGet verifies avatar validation and the set/get round-trip.
func TestAvatarSetGet(t *testing.T) {
	env := startTestEnvWithCapabilities(t, authorization.UploadAvatar)
	defer env.stop()

	conn, _ := dialAuthed(t, env.addr, "user-uid")
	defer func() { _ = conn.Close() }()

	// Accounts without an upload receive the same server-selected portrait.
	for range 2 {
		send(t, conn, netproto.MsgAvatarGet, netproto.AvatarGet{UniqueID: "user-uid"})
		var avatar netproto.AvatarData
		if err := netproto.Decode(readOfType(t, conn, netproto.MsgAvatarData), &avatar); err != nil {
			t.Fatal(err)
		}
		want, err := defaultavatars.Get("user-uid")
		if err != nil || avatar.UniqueID != "user-uid" || avatar.ContentType != "image/webp" || avatar.DataBase64 != b64(want) {
			t.Fatalf("default avatar mismatch: type=%s err=%v", avatar.ContentType, err)
		}
	}

	// Wrong type rejected.
	send(t, conn, netproto.MsgAvatarSet, netproto.AvatarSet{DataBase64: b64([]byte("not an image"))})
	f := readOfType(t, conn, netproto.MsgError)
	var e netproto.Error
	if err := netproto.Decode(f, &e); err != nil {
		t.Fatalf("decode error: %v", err)
	}
	if e.Code != errCodeMalformed {
		t.Fatalf("error code = %d, want %d", e.Code, errCodeMalformed)
	}

	// Valid PNG accepted.
	send(t, conn, netproto.MsgAvatarSet, netproto.AvatarSet{DataBase64: b64(tinyPNG)})
	// Get it back.
	send(t, conn, netproto.MsgAvatarGet, netproto.AvatarGet{UniqueID: "user-uid"})
	f = readOfType(t, conn, netproto.MsgAvatarData)
	var data netproto.AvatarData
	if err := netproto.Decode(f, &data); err != nil {
		t.Fatalf("decode avatar data: %v", err)
	}
	if data.ContentType != "image/png" {
		t.Fatalf("content type = %q, want image/png", data.ContentType)
	}
	raw, err := base64.StdEncoding.DecodeString(data.DataBase64)
	if err != nil || string(raw) != string(tinyPNG) {
		t.Fatalf("avatar round-trip mismatch: %v", err)
	}
}

// TestAvatarOversize verifies oversized images are rejected.
func TestAvatarOversize(t *testing.T) {
	env := startTestEnvWithCapabilities(t, authorization.UploadAvatar)
	defer env.stop()

	conn, _ := dialAuthed(t, env.addr, "user-uid")
	defer func() { _ = conn.Close() }()

	big := make([]byte, maxImageBytes+1)
	copy(big, tinyPNG)
	send(t, conn, netproto.MsgAvatarSet, netproto.AvatarSet{DataBase64: b64(big)})
	f := readOfType(t, conn, netproto.MsgError)
	var e netproto.Error
	if err := netproto.Decode(f, &e); err != nil {
		t.Fatalf("decode error: %v", err)
	}
	if e.Code != errCodeMalformed {
		t.Fatalf("error code = %d, want %d", e.Code, errCodeMalformed)
	}
}

// TestAvatarChangedEvent verifies other clients get avatar_changed on set.
func TestAvatarChangedEvent(t *testing.T) {
	env := startTestEnvWithCapabilities(t, authorization.UploadAvatar)
	defer env.stop()

	adminConn, _ := dialAuthed(t, env.addr, "admin-uid")
	defer func() { _ = adminConn.Close() }()
	userConn, userID := dialAuthed(t, env.addr, "user-uid")
	defer func() { _ = userConn.Close() }()

	send(t, userConn, netproto.MsgAvatarSet, netproto.AvatarSet{DataBase64: b64(tinyPNG)})
	data := readEventOfType(t, adminConn, eventAvatarChanged)
	var ue userEvent
	if err := json.Unmarshal(data, &ue); err != nil {
		t.Fatalf("unmarshal: %v", err)
	}
	if ue.ClientID != userID {
		t.Fatalf("avatar_changed client = %q, want %q", ue.ClientID, userID)
	}
}

func TestAvatarSetRequiresPermission(t *testing.T) {
	env := startTestEnv(t, nil)
	defer env.stop()

	conn, _ := dialAuthed(t, env.addr, "user-uid")
	defer func() { _ = conn.Close() }()

	send(t, conn, netproto.MsgAvatarSet, netproto.AvatarSet{DataBase64: b64(tinyPNG)})
	f := readOfType(t, conn, netproto.MsgError)
	var e netproto.Error
	if err := netproto.Decode(f, &e); err != nil {
		t.Fatalf("decode error: %v", err)
	}
	if e.Code != errCodePermissionDenied {
		t.Fatalf("error code = %d, want %d", e.Code, errCodePermissionDenied)
	}
}

// --- channel icon -------------------------------------------------------------

// TestChannelIconSet verifies the permission gate and storage flag.
func TestChannelIconSet(t *testing.T) {
	env := startTestEnv(t, nil)
	defer env.stop()

	adminConn, _ := dialAuthed(t, env.addr, "admin-uid")
	defer func() { _ = adminConn.Close() }()
	userConn, _ := dialAuthed(t, env.addr, "user-uid")
	defer func() { _ = userConn.Close() }()

	env.state.AddChannel(testChannel(1))

	// A member without ManageChannels is denied.
	send(t, userConn, netproto.MsgChannelIconSet, netproto.ChannelIconSet{ChannelID: 1, DataBase64: b64(tinyPNG)})
	f := readOfType(t, userConn, netproto.MsgError)
	var e netproto.Error
	if err := netproto.Decode(f, &e); err != nil {
		t.Fatalf("decode error: %v", err)
	}
	if e.Code != errCodePermissionDenied {
		t.Fatalf("error code = %d, want %d", e.Code, errCodePermissionDenied)
	}

	// Admin: allowed; channel flagged.
	send(t, adminConn, netproto.MsgChannelIconSet, netproto.ChannelIconSet{ChannelID: 1, DataBase64: b64(tinyPNG)})
	readEventOfType(t, userConn, eventChannelIconChanged)
	ch, ok := env.state.GetChannel(1)
	if !ok || !ch.HasIcon {
		t.Fatal("channel not flagged HasIcon")
	}
}

// --- token use ---------------------------------------------------------------

// TestComplaint verifies filing works up to the per-reporter limit.
func TestComplaint(t *testing.T) {
	env := startTestEnv(t, nil)
	defer env.stop()

	conn, _ := dialAuthed(t, env.addr, "user-uid")
	defer func() { _ = conn.Close() }()

	for i := 0; i < store.MaxOpenComplaints; i++ {
		send(t, conn, netproto.MsgComplaint, netproto.Complaint{TargetUniqueID: "admin-uid", Reason: "spam"})
	}
	// The limit+1-th complaint is rejected.
	send(t, conn, netproto.MsgComplaint, netproto.Complaint{TargetUniqueID: "admin-uid", Reason: "spam"})
	f := readOfType(t, conn, netproto.MsgError)
	var e netproto.Error
	if err := netproto.Decode(f, &e); err != nil {
		t.Fatalf("decode error: %v", err)
	}
	if e.Code != errCodeMalformed {
		t.Fatalf("error code = %d, want %d", e.Code, errCodeMalformed)
	}
	if got := env.complaints.count("user-uid"); got != store.MaxOpenComplaints {
		t.Fatalf("complaints = %d, want %d", got, store.MaxOpenComplaints)
	}
}

// TestComplaintUnknownTarget verifies complaints against unknown users fail.
func TestComplaintUnknownTarget(t *testing.T) {
	env := startTestEnv(t, nil)
	defer env.stop()

	conn, _ := dialAuthed(t, env.addr, "user-uid")
	defer func() { _ = conn.Close() }()

	send(t, conn, netproto.MsgComplaint, netproto.Complaint{TargetUniqueID: "ghost", Reason: "x"})
	f := readOfType(t, conn, netproto.MsgError)
	var e netproto.Error
	if err := netproto.Decode(f, &e); err != nil {
		t.Fatalf("decode error: %v", err)
	}
	if e.Code != errCodeNotFound {
		t.Fatalf("error code = %d, want %d", e.Code, errCodeNotFound)
	}
}

// --- screen share ---------------------------------------------------------------

// TestScreenShare verifies the event relay to channel members.
func TestScreenShare(t *testing.T) {
	env := startTestEnv(t, nil)
	defer env.stop()

	adminConn, _ := dialAuthed(t, env.addr, "admin-uid")
	defer func() { _ = adminConn.Close() }()
	userConn, userID := dialAuthed(t, env.addr, "user-uid")
	defer func() { _ = userConn.Close() }()

	env.state.AddChannel(testChannel(1))
	send(t, adminConn, netproto.MsgJoinChannel, netproto.JoinChannel{ChannelID: 1})
	send(t, userConn, netproto.MsgJoinChannel, netproto.JoinChannel{ChannelID: 1})
	waitFor(t, "both in channel", func() bool {
		return len(env.state.ChannelMembers(1)) == 2
	})

	send(t, userConn, netproto.MsgScreenShare, netproto.ScreenShare{Active: true})
	data := readEventOfType(t, adminConn, eventScreenshareChanged)
	var ev struct {
		ClientID string `json:"client_id"`
		Active   bool   `json:"active"`
	}
	if err := json.Unmarshal(data, &ev); err != nil {
		t.Fatalf("unmarshal: %v", err)
	}
	if ev.ClientID != userID || !ev.Active {
		t.Fatalf("screenshare_changed = %+v", ev)
	}
}

// TestScreenShareDenied verifies screen sharing requires ShareScreen.
func TestScreenShareDenied(t *testing.T) {
	env := startTestEnvWithCapabilities(t)
	defer env.stop()

	conn, _ := dialAuthed(t, env.addr, "user-uid")
	defer func() { _ = conn.Close() }()

	send(t, conn, netproto.MsgScreenShare, netproto.ScreenShare{Active: true})
	f := readOfType(t, conn, netproto.MsgError)
	var e netproto.Error
	if err := netproto.Decode(f, &e); err != nil {
		t.Fatalf("decode error: %v", err)
	}
	if e.Code != errCodePermissionDenied {
		t.Fatalf("error code = %d, want %d", e.Code, errCodePermissionDenied)
	}
}

// --- permissions query -----------------------------------------------------

// dialGuest connects and authenticates as an anonymous guest, returning the
// connection and the auth response.
func dialGuest(t *testing.T, addr, nickname, serverPassword string) (net.Conn, netproto.AuthResponse) {
	t.Helper()
	conn := dialRetry(t, addr)
	send(t, conn, netproto.MsgAuthenticate, netproto.Authenticate{
		AuthorizationModels: []string{netproto.AuthorizationModelRolesV1},
		Anonymous:           true,
		Nickname:            nickname,
		ServerPassword:      serverPassword,
	})
	f := readOfType(t, conn, netproto.MsgAuthResponse)
	var resp netproto.AuthResponse
	if err := netproto.Decode(f, &resp); err != nil {
		t.Fatalf("decode auth response: %v", err)
	}
	if resp.OK {
		readOfType(t, conn, netproto.MsgSnapshot)
	}
	return conn, resp
}

// TestAnonymousAuthHappy verifies an ephemeral guest login: guest: unique ID,
// nickname kept, registered in state, never admin.
func TestAnonymousAuthHappy(t *testing.T) {
	env := startTestEnv(t, nil)
	defer env.stop()

	conn, resp := dialGuest(t, env.addr, "guesty", "")
	defer func() { _ = conn.Close() }()

	if !resp.OK {
		t.Fatalf("guest auth failed: %s", resp.Reason)
	}
	if !strings.HasPrefix(resp.UniqueID, "guest:") {
		t.Fatalf("unique id = %q, want guest: prefix", resp.UniqueID)
	}
	if resp.Nickname != "guesty" {
		t.Fatalf("nickname = %q, want guesty", resp.Nickname)
	}

	sc, ok := env.state.GetClient(resp.ClientID)
	if !ok {
		t.Fatal("guest not registered in state")
	}
	if sc.Nickname != "guesty" || !strings.HasPrefix(sc.UniqueID, "guest:") {
		t.Fatalf("state client = %+v", sc)
	}
}

// TestAnonymousNicknameDedup verifies duplicate guest nicknames get a suffix.
func TestAnonymousNicknameDedup(t *testing.T) {
	env := startTestEnv(t, nil)
	defer env.stop()

	conn1, resp1 := dialGuest(t, env.addr, "guesty", "")
	defer func() { _ = conn1.Close() }()
	conn2, resp2 := dialGuest(t, env.addr, "guesty", "")
	defer func() { _ = conn2.Close() }()

	if resp1.Nickname != "guesty" {
		t.Fatalf("first nickname = %q, want guesty", resp1.Nickname)
	}
	if resp2.Nickname != "guesty#2" {
		t.Fatalf("second nickname = %q, want guesty#2", resp2.Nickname)
	}
}

// TestAnonymousServerPassword verifies the global server password applies to
// guest logins too.
func TestAnonymousServerPassword(t *testing.T) {
	hash, err := auth.HashPassword("hunter2")
	if err != nil {
		t.Fatalf("HashPassword: %v", err)
	}
	env := startTestEnv(t, nil)
	env.deps.ServerPasswordHash = hash
	defer env.stop()

	// Without server password: rejected.
	conn := dialRetry(t, env.addr)
	defer func() { _ = conn.Close() }()
	send(t, conn, netproto.MsgAuthenticate, netproto.Authenticate{Anonymous: true, Nickname: "g", AuthorizationModels: []string{netproto.AuthorizationModelRolesV1}})
	f := readOfType(t, conn, netproto.MsgAuthResponse)
	var resp netproto.AuthResponse
	if err := netproto.Decode(f, &resp); err != nil {
		t.Fatalf("decode: %v", err)
	}
	if resp.OK {
		t.Fatal("guest auth without server password succeeded on a protected server")
	}

	// With server password: accepted.
	send(t, conn, netproto.MsgAuthenticate, netproto.Authenticate{Anonymous: true, Nickname: "g", ServerPassword: "hunter2", AuthorizationModels: []string{netproto.AuthorizationModelRolesV1}})
	f = readOfType(t, conn, netproto.MsgAuthResponse)
	if err := netproto.Decode(f, &resp); err != nil {
		t.Fatalf("decode: %v", err)
	}
	if !resp.OK {
		t.Fatalf("guest auth with server password failed: %s", resp.Reason)
	}
}

// TestAnonymousBannedIP verifies IP bans apply to guests.
func TestAnonymousBannedIP(t *testing.T) {
	env := startTestEnv(t, nil)
	defer env.stop()
	env.auth.bans["127.0.0.1"] = &auth.Ban{ID: 9, Type: 0, Value: "127.0.0.1"}

	conn := dialRetry(t, env.addr)
	defer func() { _ = conn.Close() }()
	send(t, conn, netproto.MsgAuthenticate, netproto.Authenticate{Anonymous: true, Nickname: "g", AuthorizationModels: []string{netproto.AuthorizationModelRolesV1}})
	f := readOfType(t, conn, netproto.MsgAuthResponse)
	var resp netproto.AuthResponse
	if err := netproto.Decode(f, &resp); err != nil {
		t.Fatalf("decode: %v", err)
	}
	if resp.OK {
		t.Fatal("IP-banned guest auth succeeded")
	}
}

// TestGuestWithIdentity verifies the key-derived guest path: challenge +
// signature with a presented public key yields a stable unique ID and the
// requested nickname, without any users row.
func TestGuestWithIdentity(t *testing.T) {
	env := startTestEnv(t, nil)
	defer env.stop()

	pubPEM, privPEM, err := auth.GenerateIdentityKeyPair()
	if err != nil {
		t.Fatalf("GenerateIdentityKeyPair: %v", err)
	}
	uid, err := auth.UniqueIDFromPublicKey(pubPEM)
	if err != nil {
		t.Fatalf("UniqueIDFromPublicKey: %v", err)
	}

	conn := dialRetry(t, env.addr)
	defer func() { _ = conn.Close() }()
	send(t, conn, netproto.MsgAuthenticate, netproto.Authenticate{
		Username:            uid,
		Anonymous:           true,
		Nickname:            "keyguest",
		AuthorizationModels: []string{netproto.AuthorizationModelRolesV1},
	})
	f := readOfType(t, conn, netproto.MsgAuthChallenge)
	var ch netproto.AuthChallenge
	if err := netproto.Decode(f, &ch); err != nil {
		t.Fatalf("decode challenge: %v", err)
	}

	sig, err := auth.SignLoginChallenge(privPEM, loginBindingOf(conn), ch.Challenge)
	if err != nil {
		t.Fatalf("SignChallenge: %v", err)
	}
	send(t, conn, netproto.MsgAuthSignature, netproto.AuthSignature{
		PublicKey: pubPEM,
		Signature: sig,
	})

	f = readOfType(t, conn, netproto.MsgAuthResponse)
	var resp netproto.AuthResponse
	if err := netproto.Decode(f, &resp); err != nil {
		t.Fatalf("decode auth response: %v", err)
	}
	if !resp.OK {
		t.Fatalf("guest-with-identity auth failed: %s", resp.Reason)
	}
	if resp.UniqueID != uid {
		t.Fatalf("unique id = %q, want key-derived %q", resp.UniqueID, uid)
	}
	if resp.Nickname != "keyguest" {
		t.Fatalf("nickname = %q, want keyguest", resp.Nickname)
	}
}

// --- nickname login + identity binding ---------------------------------------

// TestNicknamePasswordLogin verifies password auth by nickname: the account's
// unique ID is returned, and the client's proven public key is bound.
func TestNicknamePasswordLogin(t *testing.T) {
	env := startTestEnv(t, nil)
	defer env.stop()

	env.auth.nicknames["user"] = env.auth.users["user-uid"]

	conn := dialRetry(t, env.addr)
	defer func() { _ = conn.Close() }()
	keys := newLinkTestKeys(t)
	sendProvenPasswordAuth(t, conn, netproto.Authenticate{
		Username:            "user", // nickname, not the unique ID
		Password:            "pw",
		PublicKey:           keys.public,
		AuthorizationModels: []string{netproto.AuthorizationModelRolesV1},
	}, keys.private)
	f := readOfType(t, conn, netproto.MsgAuthResponse)
	var resp netproto.AuthResponse
	if err := netproto.Decode(f, &resp); err != nil {
		t.Fatalf("decode auth response: %v", err)
	}
	if !resp.OK {
		t.Fatalf("nickname login failed: %s", resp.Reason)
	}
	if resp.UniqueID != "user-uid" {
		t.Fatalf("unique id = %q, want canonical user-uid", resp.UniqueID)
	}
	if resp.Nickname != "user" {
		t.Fatalf("nickname = %q, want user", resp.Nickname)
	}

	env.auth.mu.Lock()
	defer env.auth.mu.Unlock()
	if len(env.auth.bindings) != 1 || env.auth.bindings[0][0] != int64(2) || env.auth.bindings[0][1] != keys.public || env.auth.bindings[0][2] != true {
		t.Fatalf("bindings = %v, want [(2, proven key)]", env.auth.bindings)
	}
}

// TestNicknameLoginWrongPassword verifies nickname login with a bad password
// is rejected.
func TestNicknameLoginWrongPassword(t *testing.T) {
	env := startTestEnv(t, nil)
	defer env.stop()

	env.auth.nicknames["user"] = env.auth.users["user-uid"]

	conn := dialRetry(t, env.addr)
	defer func() { _ = conn.Close() }()
	send(t, conn, netproto.MsgAuthenticate, netproto.Authenticate{Username: "user", Password: "wrong"})
	f := readOfType(t, conn, netproto.MsgAuthResponse)
	var resp netproto.AuthResponse
	if err := netproto.Decode(f, &resp); err != nil {
		t.Fatalf("decode auth response: %v", err)
	}
	if resp.OK {
		t.Fatal("nickname login with wrong password succeeded")
	}
}

// TestChallengeAuthWithBoundKey verifies a client whose key was bound to an
// account (via nickname login) can subsequently log in with challenge auth
// and gets the account's canonical unique ID.
func TestChallengeAuthWithBoundKey(t *testing.T) {
	env := startTestEnv(t, nil)
	defer env.stop()

	pubPEM, privPEM, err := auth.GenerateIdentityKeyPair()
	if err != nil {
		t.Fatalf("GenerateIdentityKeyPair: %v", err)
	}
	// The client key is NOT the account's registration key: it was bound to
	// user-uid via a nickname login.
	env.auth.pubkeyIndex[pubPEM] = env.auth.users["user-uid"]
	uid, err := auth.UniqueIDFromPublicKey(pubPEM)
	if err != nil {
		t.Fatalf("UniqueIDFromPublicKey: %v", err)
	}

	conn := dialRetry(t, env.addr)
	defer func() { _ = conn.Close() }()
	send(t, conn, netproto.MsgAuthenticate, netproto.Authenticate{Username: uid, Nickname: "user", Anonymous: true, AuthorizationModels: []string{netproto.AuthorizationModelRolesV1}})
	f := readOfType(t, conn, netproto.MsgAuthChallenge)
	var ch netproto.AuthChallenge
	if err := netproto.Decode(f, &ch); err != nil {
		t.Fatalf("decode challenge: %v", err)
	}

	sig, err := auth.SignLoginChallenge(privPEM, loginBindingOf(conn), ch.Challenge)
	if err != nil {
		t.Fatalf("SignChallenge: %v", err)
	}
	send(t, conn, netproto.MsgAuthSignature, netproto.AuthSignature{PublicKey: pubPEM, Signature: sig})

	f = readOfType(t, conn, netproto.MsgAuthResponse)
	var resp netproto.AuthResponse
	if err := netproto.Decode(f, &resp); err != nil {
		t.Fatalf("decode auth response: %v", err)
	}
	if !resp.OK {
		t.Fatalf("bound-key challenge login failed: %s", resp.Reason)
	}
	if resp.UniqueID != "user-uid" {
		t.Fatalf("unique id = %q, want canonical user-uid", resp.UniqueID)
	}
}

// --- client info -------------------------------------------------------------

// queryClientInfo sends a ClientInfoQuery and decodes the response.
func queryClientInfo(t *testing.T, conn net.Conn, clientID string) netproto.ClientInfoResponse {
	t.Helper()
	send(t, conn, netproto.MsgClientInfoQuery, netproto.ClientInfoQuery{ClientID: clientID})
	f := readOfType(t, conn, netproto.MsgClientInfoResponse)
	var resp netproto.ClientInfoResponse
	if err := netproto.Decode(f, &resp); err != nil {
		t.Fatalf("decode client info: %v", err)
	}
	return resp
}

// TestClientInfoSelf verifies a self query returns full data incl. own IP.
func TestClientInfoSelf(t *testing.T) {
	env := startTestEnv(t, nil)
	defer env.stop()

	conn, clientID := dialAuthed(t, env.addr, "user-uid")
	defer func() { _ = conn.Close() }()

	resp := queryClientInfo(t, conn, clientID)
	if resp.ClientID != clientID || resp.UniqueID != "user-uid" || resp.Nickname != "user" {
		t.Fatalf("info = %+v", resp)
	}
	if resp.IP == "" || resp.Port == 0 {
		t.Fatalf("self query missing ip/port: %+v", resp)
	}
	if resp.ConnectedAt <= 0 {
		t.Fatalf("connected_at = %d, want > 0", resp.ConnectedAt)
	}
	if resp.BytesIn <= 0 {
		t.Fatalf("bytes_in = %d, want > 0 after auth", resp.BytesIn)
	}
	// Ping unknown on loopback without a server ping cycle: -1 or measured.
	if resp.PingMs < -1 {
		t.Fatalf("ping_ms = %d", resp.PingMs)
	}
}

// TestClientInfoOtherGuestDenied verifies a guest querying another client
// gets no IP (deny-on-unset for the remote address permission).
func TestClientInfoOtherGuestDenied(t *testing.T) {
	env := startTestEnv(t, nil)
	defer env.stop()

	bobConn, bobID := dialAuthed(t, env.addr, "user-uid")
	defer func() { _ = bobConn.Close() }()
	guestConn, _ := dialGuest(t, env.addr, "snoopy", "")
	defer func() { _ = guestConn.Close() }()

	resp := queryClientInfo(t, guestConn, bobID)
	if resp.ClientID != bobID {
		t.Fatalf("info = %+v", resp)
	}
	if resp.IP != "" || resp.Port != 0 {
		t.Fatalf("guest query leaked ip/port: %+v", resp)
	}
}

// TestClientInfoOtherGranted verifies the remote-address permission grants
// IP visibility.
func TestClientInfoOtherGranted(t *testing.T) {
	env := startTestEnvWithCapabilities(t, authorization.ViewRemoteAddresses)
	defer env.stop()

	bobConn, bobID := dialAuthed(t, env.addr, "user-uid")
	defer func() { _ = bobConn.Close() }()
	aliceConn, _ := dialAuthed(t, env.addr, "admin-uid")
	defer func() { _ = aliceConn.Close() }()

	resp := queryClientInfo(t, aliceConn, bobID)
	if resp.IP == "" || resp.Port == 0 {
		t.Fatalf("granted query missing ip/port: %+v", resp)
	}
}

// TestClientInfoAdminBypass verifies admins see the remote address without
// an explicit grant.
func TestClientInfoAdminBypass(t *testing.T) {
	env := startTestEnv(t, nil)
	defer env.stop()

	userConn, userID := dialAuthed(t, env.addr, "user-uid")
	defer func() { _ = userConn.Close() }()
	adminConn, _ := dialAuthed(t, env.addr, "admin-uid")
	defer func() { _ = adminConn.Close() }()

	resp := queryClientInfo(t, adminConn, userID)
	if resp.IP == "" || resp.Port == 0 {
		t.Fatalf("admin query missing ip/port: %+v", resp)
	}
}

// TestClientInfoUnknown verifies querying a missing client errors.
func TestClientInfoUnknown(t *testing.T) {
	env := startTestEnv(t, nil)
	defer env.stop()

	conn, _ := dialAuthed(t, env.addr, "user-uid")
	defer func() { _ = conn.Close() }()

	send(t, conn, netproto.MsgClientInfoQuery, netproto.ClientInfoQuery{ClientID: "c-nope"})
	f := readOfType(t, conn, netproto.MsgError)
	var e netproto.Error
	if err := netproto.Decode(f, &e); err != nil {
		t.Fatalf("decode error: %v", err)
	}
	if e.Code != errCodeNotFound {
		t.Fatalf("error code = %d, want %d", e.Code, errCodeNotFound)
	}
}

// TestEWMARTT verifies the smoothed RTT math.
func TestEWMARTT(t *testing.T) {
	if got := ewmaRTT(0, 80, false); got != 80 {
		t.Fatalf("first sample = %d, want 80", got)
	}
	prev := int64(80)
	got := ewmaRTT(prev, 40, true)
	want := prev*7/8 + 40/8
	if got != want {
		t.Fatalf("ewma = %d, want %d", got, want)
	}
}

// --- complaint review (173) --------------------------------------------------

// TestComplaintList verifies an admin sees every complaint with nicknames
// resolved from the users table.
func TestComplaintList(t *testing.T) {
	env := startTestEnv(t, nil)
	defer env.stop()

	userConn, _ := dialAuthed(t, env.addr, "user-uid")
	defer func() { _ = userConn.Close() }()
	send(t, userConn, netproto.MsgComplaint, netproto.Complaint{TargetUniqueID: "admin-uid", Reason: "spam"})

	adminConn, _ := dialAuthed(t, env.addr, "admin-uid")
	defer func() { _ = adminConn.Close() }()
	send(t, adminConn, netproto.MsgComplaintList, netproto.ComplaintList{})

	f := readOfType(t, adminConn, netproto.MsgComplaints)
	var resp netproto.Complaints
	if err := netproto.Decode(f, &resp); err != nil {
		t.Fatalf("decode complaints: %v", err)
	}
	if len(resp.Entries) != 1 {
		t.Fatalf("entries = %d, want 1", len(resp.Entries))
	}
	e := resp.Entries[0]
	if e.TargetUniqueID != "admin-uid" || e.FromUniqueID != "user-uid" || e.Reason != "spam" {
		t.Fatalf("entry = %+v", e)
	}
	if e.TargetNickname != "admin" || e.FromNickname != "user" {
		t.Fatalf("nicknames unresolved: %+v", e)
	}
	if e.CreatedAt == 0 {
		t.Fatal("created_at not set")
	}
}

// TestComplaintClear verifies clearing one reporter's complaint, then all of
// them, and that each clear is audited and returns the refreshed list.
func TestComplaintClear(t *testing.T) {
	env := startTestEnv(t, nil)
	defer env.stop()

	userConn, _ := dialAuthed(t, env.addr, "user-uid")
	defer func() { _ = userConn.Close() }()
	send(t, userConn, netproto.MsgComplaint, netproto.Complaint{TargetUniqueID: "admin-uid", Reason: "spam"})

	adminConn, _ := dialAuthed(t, env.addr, "admin-uid")
	defer func() { _ = adminConn.Close() }()
	send(t, adminConn, netproto.MsgComplaint, netproto.Complaint{TargetUniqueID: "user-uid", Reason: "flood"})

	// Targeted clear: only the complaint from user-uid against admin-uid goes.
	send(t, adminConn, netproto.MsgComplaintClear, netproto.ComplaintClear{
		TargetUniqueID: "admin-uid", FromUniqueID: "user-uid",
	})
	f := readOfType(t, adminConn, netproto.MsgComplaints)
	var resp netproto.Complaints
	if err := netproto.Decode(f, &resp); err != nil {
		t.Fatalf("decode complaints: %v", err)
	}
	if len(resp.Entries) != 1 || resp.Entries[0].TargetUniqueID != "user-uid" {
		t.Fatalf("after targeted clear entries = %+v", resp.Entries)
	}

	// Blanket clear against the remaining target.
	send(t, adminConn, netproto.MsgComplaintClear, netproto.ComplaintClear{TargetUniqueID: "user-uid"})
	f = readOfType(t, adminConn, netproto.MsgComplaints)
	if err := netproto.Decode(f, &resp); err != nil {
		t.Fatalf("decode complaints: %v", err)
	}
	if len(resp.Entries) != 0 {
		t.Fatalf("after blanket clear entries = %+v", resp.Entries)
	}

	// Clearing nothing is a not-found, not a silent success.
	send(t, adminConn, netproto.MsgComplaintClear, netproto.ComplaintClear{TargetUniqueID: "user-uid"})
	if e := readError(t, adminConn); e.Code != errCodeNotFound {
		t.Fatalf("empty clear error = %d, want %d", e.Code, errCodeNotFound)
	}

	var clears int
	for _, a := range env.groups.auditActions() {
		if a == "complaint_clear" {
			clears++
		}
	}
	if clears != 2 {
		t.Fatalf("audited clears = %d, want 2", clears)
	}
}

// TestComplaintReviewDenied verifies a user without the ban gate can neither
// read nor clear complaints.
func TestComplaintReviewDenied(t *testing.T) {
	env := startTestEnv(t, nil)
	defer env.stop()

	conn, _ := dialAuthed(t, env.addr, "user-uid")
	defer func() { _ = conn.Close() }()

	send(t, conn, netproto.MsgComplaintList, netproto.ComplaintList{})
	if e := readError(t, conn); e.Code != errCodePermissionDenied {
		t.Fatalf("list error = %d, want %d", e.Code, errCodePermissionDenied)
	}
	send(t, conn, netproto.MsgComplaintClear, netproto.ComplaintClear{TargetUniqueID: "admin-uid"})
	if e := readError(t, conn); e.Code != errCodePermissionDenied {
		t.Fatalf("clear error = %d, want %d", e.Code, errCodePermissionDenied)
	}
}

// TestComplaintReviewBanPermission verifies BanMembers grants complaint review.
func TestComplaintReviewBanPermission(t *testing.T) {
	env := startTestEnvWithCapabilities(t, authorization.BanMembers)
	defer env.stop()

	conn, _ := dialAuthed(t, env.addr, "user-uid")
	defer func() { _ = conn.Close() }()
	send(t, conn, netproto.MsgComplaintList, netproto.ComplaintList{})

	f := readOfType(t, conn, netproto.MsgComplaints)
	var resp netproto.Complaints
	if err := netproto.Decode(f, &resp); err != nil {
		t.Fatalf("decode complaints: %v", err)
	}
	if len(resp.Entries) != 0 {
		t.Fatalf("entries = %+v", resp.Entries)
	}
}

// --- token management (174) --------------------------------------------------

// An oversized complaint reason is refused before anything is stored.
func TestComplaintReasonIsBounded(t *testing.T) {
	env := startTestEnv(t, nil)
	defer env.stop()

	conn, _ := dialAuthed(t, env.addr, "user-uid")
	defer func() { _ = conn.Close() }()

	send(t, conn, netproto.MsgComplaint, netproto.Complaint{TargetUniqueID: "admin-uid", Reason: strings.Repeat("x", maxComplaintReasonBytes+1)})
	expectChatError(t, conn, "complaint reason too long")
}

// The per-reporter limit cannot bound a guest, so guests file no complaints.
func TestComplaintFromGuestIsRefused(t *testing.T) {
	env := startTestEnv(t, nil)
	defer env.stop()

	conn := dialRetry(t, env.addr)
	defer func() { _ = conn.Close() }()
	send(t, conn, netproto.MsgAuthenticate, netproto.Authenticate{Anonymous: true, Nickname: "Guest", AuthorizationModels: []string{netproto.AuthorizationModelRolesV1}})
	readOfType(t, conn, netproto.MsgSnapshot)

	send(t, conn, netproto.MsgComplaint, netproto.Complaint{TargetUniqueID: "admin-uid", Reason: "spam"})
	expectChatError(t, conn, "guests cannot file complaints")
	if rows, _ := env.complaints.ListComplaints(t.Context()); len(rows) != 0 {
		t.Fatalf("guest complaint stored: %+v", rows)
	}
}

// The largest complaint list (every text at its limit, each byte encoded as
// six) stays far below the frame limit.
func TestComplaintListFitsOneFrame(t *testing.T) {
	id := strings.Repeat("<", maxUniqueIDBytes)
	rows := make([]store.Complaint, store.MaxListedComplaints)
	for i := range rows {
		rows[i] = store.Complaint{Reporter: id, Target: id, Reason: strings.Repeat("<", maxComplaintReasonBytes)}
	}
	resp, err := (&TCPServer{}).complaintRowsResponse(t.Context(), rows)
	if err != nil {
		t.Fatal(err)
	}
	if raw, err := json.Marshal(resp); err != nil || len(raw) > netproto.MaxPayloadSize/2 {
		t.Fatalf("complaint list is %d bytes: %v", len(raw), err)
	}
}
