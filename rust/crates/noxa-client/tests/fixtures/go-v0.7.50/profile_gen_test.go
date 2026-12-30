package main

// Writes the Go client data directory in ./profile with the original client
// code. All data is synthetic. The Go sources were removed from the
// repository, so copy this file into client/ of an extracted tree of
// 3e275935~1 (the v0.7.50 formats), create client/frontend/dist/index.html and
// run there, on Linux:
//
//	NOXA_PROFILE_OUT=<directory> CGO_ENABLED=0 go test -run TestWriteProfile .

import (
	"encoding/json"
	"fmt"
	"os"
	"path/filepath"
	"reflect"
	"testing"

	"noxa/internal/auth"
	"noxa/internal/devicetrust"
)

// fill sets every field to a value that differs from its default.
func fill(v reflect.Value, name string) {
	switch v.Kind() {
	case reflect.Bool:
		v.SetBool(!v.Bool())
	case reflect.Int, reflect.Int64:
		v.SetInt(v.Int() + 1)
	case reflect.Float64:
		v.SetFloat(v.Float() + 0.5)
	case reflect.String:
		v.SetString(name + " äß <&>\u2028")
	case reflect.Pointer:
		v.Set(reflect.New(v.Type().Elem())) // false, the default is true
	case reflect.Slice:
		v.Set(reflect.MakeSlice(v.Type(), 2, 2))
		for i := range 2 {
			fill(v.Index(i), fmt.Sprint(name, i))
		}
	case reflect.Map:
		if v.IsNil() {
			v.Set(reflect.MakeMap(v.Type()))
		}
		item := reflect.New(v.Type().Elem()).Elem()
		fill(item, name)
		v.SetMapIndex(reflect.ValueOf("example.com:12333#7"), item)
	case reflect.Struct:
		for i := range v.NumField() {
			fill(v.Field(i), v.Type().Field(i).Name)
		}
	}
}

func TestWriteProfile(t *testing.T) {
	out := os.Getenv("NOXA_PROFILE_OUT")
	if out == "" {
		t.Skip("NOXA_PROFILE_OUT is not set")
	}
	check := func(err error) {
		t.Helper()
		if err != nil {
			t.Fatal(err)
		}
	}
	ok := func(message string) {
		t.Helper()
		if message != "" {
			t.Fatal(message)
		}
	}
	profile := filepath.Join(out, "profile")
	check(os.RemoveAll(profile))
	dmTrustRootOverride = profile

	a, cm := dmContextTestApp(t)
	a.settingsPath = filepath.Join(profile, "settings.json")
	a.settings = DefaultSettings()
	check(os.MkdirAll(filepath.Join(profile, "identities"), 0o700))
	id, err := newIdentity("Änne")
	check(err)
	check(saveIdentityAt(filepath.Join(profile, "identities", "default.json"), id))
	replaceDMIdentityForTest(a, id)
	cm.mu.Lock()
	cm.addr, cm.fingerprint, cm.tlsUsed, cm.clientID, cm.uniqueID = "Example.COM:12333", "", false, "self", "own-account"
	cm.mu.Unlock()
	cm.rememberOutboxServer()
	owner, err := a.DMHistoryContextForTab("a")
	check(err)

	// Settings: every field, and the nil lists that Go writes as null.
	s := DefaultSettings()
	fill(reflect.ValueOf(&s).Elem(), "")
	s.SettingsBase, s.SettingsVersion = "", settingsVersion
	s.Keywords["no-list"], s.RecentChannels["no-list"] = nil, nil
	check(saveSettingsAt(a.settingsPath, s))
	loaded, err := json.MarshalIndent(loadSettingsAt(a.settingsPath), "", "  ")
	check(err)
	check(os.WriteFile(filepath.Join(out, "expected-settings.json"), loaded, 0o600))

	servers := loadKnownServersAt(filepath.Join(profile, "known_servers.json"))
	check(servers.trust("Example.COM:12333", "aa:bb"))
	check(servers.trust("[2001:DB8::1]:12333", "cc:dd"))

	// DM history: messages with every field, and a cleared conversation.
	var full DMEntry
	fill(reflect.ValueOf(&full).Elem(), "")
	full.Protocol, full.Expired, full.Deleted, full.EncMode = ratchetProtocol, false, false, "e2e"
	history, err := a.dmHistoryForContext(owner)
	check(err)
	check(history.save(dmLog{Peer: "bob", Nickname: "Bob", Messages: []DMEntry{full, {Seq: 2, FromUniqueID: "bob", Body: "legacy", SentAt: 5}},
		Disappearing: 3600, DisappearingAt: 1700000000.25}))
	check(history.save(dmLog{Peer: "cleared", Disappearing: 60, DisappearingAt: 1700000000.5, Messages: []DMEntry{{Seq: 1, Body: "gone", SentAt: 5}}}))
	ok(a.dmHistoryClearWith(history, "cleared"))
	expected, err := json.MarshalIndent(must2(history.load("bob")), "", "  ")
	check(err)
	check(os.WriteFile(filepath.Join(out, "expected-dm.json"), expected, 0o600))

	a.settings.ChatUndoSeconds = 30
	_, err = a.ChatOutboxForTab("a", ChatOutboxRequest{Action: "stage", Scope: "channel", Target: "7", Text: "queued <text>", ReplyToID: 31})
	check(err)
	for _, ref := range []SavedMessageReference{
		{Kind: "channel", ChannelID: 7, MessageID: 20, Collection: "Work"},
		{Kind: "dm", PeerID: "bob", ClientMessageID: "id-1"},
	} {
		_, err = a.SavedMessagesForTab("a", SavedMessageRequest{Action: "save", Reference: ref, DMOwner: &owner})
		check(err)
	}
	ok(a.SaveChatTabLayoutForContext(owner, ChatTabLayout{Order: []string{"dm:bob", "ch:7"}, Pinned: []string{"dm:bob"}, Names: map[string]string{"dm:bob": "Bob"}}))

	// Contact pins and device revocations.
	root, err := auth.LoadPublicKey(id.PublicKey)
	check(err)
	path, _, err := cm.peerPinPath("bob")
	check(err)
	check(writeDMPin(path, dmIdentityPin{Version: 1, Fingerprint: fmt.Sprintf("%064x", 10), Retired: []string{fmt.Sprintf("%064x", 11)}, RatchetReset: fmt.Sprintf("%064x", 10)}))
	check(cm.recordOwnDeviceRevocation("old-phone", root))
	_, _, err = cm.pinSignedRevocations("bob", []devicetrust.VerifiedRevocation{{DeviceID: "stolen", Ed25519Public: "key", SignerID: "signer", SignedAt: 9}})
	check(err)
}

func must2[T any](v T, err error) T {
	if err != nil {
		panic(err)
	}
	return v
}
