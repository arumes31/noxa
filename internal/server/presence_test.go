// presence_test.go exercises the wave-8b presence handlers: status, pokes,
// and the public server-info query.
package server

import (
	"encoding/json"
	"fmt"
	"sync"
	"testing"
	"time"

	"noxa/internal/authorization"
	"noxa/internal/broadcast"
	"noxa/internal/netproto"
)

func TestPokeTrackerZeroValueIsolationCapacityAndExpiry(t *testing.T) {
	now := time.Now()
	var first, second pokeTracker
	if !first.allow("alice→bob", now) {
		t.Fatal("zero-value tracker rejected its initial poke")
	}
	if first.allow("alice→bob", now) {
		t.Fatal("first tracker admitted a duplicate poke inside the cooldown")
	}
	if !second.allow("alice→bob", now) {
		t.Fatal("second tracker inherited another server's cooldown")
	}
	if first.allow("alice→bob", now.Add(3*time.Second-time.Nanosecond)) {
		t.Fatal("poke allowed before the three-second cooldown ended")
	}
	if !first.allow("alice→bob", now.Add(3*time.Second)) {
		t.Fatal("poke refused at the three-second cooldown boundary")
	}

	var capped pokeTracker
	for i := 0; i < maxPokeEntries; i++ {
		if !capped.allow(fmt.Sprintf("caller-%d→target", i), now) {
			t.Fatalf("tracker rejected entry %d before capacity", i)
		}
	}
	if got := capped.len(); got != maxPokeEntries {
		t.Fatalf("tracker entries = %d, want %d", got, maxPokeEntries)
	}
	if capped.allow("overflow→target", now) {
		t.Fatal("tracker admitted a distinct pair over capacity")
	}
	if capped.allow("caller-0→target", now) {
		t.Fatal("tracker admitted a duplicate at capacity")
	}
	if !capped.allow("fresh→target", now.Add(pokeCooldown)) {
		t.Fatal("tracker did not prune stale entries at exact cooldown expiry")
	}
	if got := capped.len(); got != 1 {
		t.Fatalf("tracker entries after expiry = %d, want 1", got)
	}
}

func TestPokeTrackerConcurrentSameKeyAllowsOnce(t *testing.T) {
	var tracker pokeTracker
	const callers = 32
	var wg sync.WaitGroup
	allowed := make(chan bool, callers)
	now := time.Now()
	for range callers {
		wg.Add(1)
		go func() {
			defer wg.Done()
			allowed <- tracker.allow("alice→bob", now)
		}()
	}
	wg.Wait()
	close(allowed)
	count := 0
	for ok := range allowed {
		if ok {
			count++
		}
	}
	if count != 1 {
		t.Fatalf("allowed %d concurrent pokes, want 1", count)
	}
}

func TestPokeTrackerConcurrentDistinctFloodStaysBounded(t *testing.T) {
	var tracker pokeTracker
	const attempts = maxPokeEntries * 2
	var wg sync.WaitGroup
	allowed := make(chan bool, attempts)
	now := time.Now()
	for i := 0; i < attempts; i++ {
		wg.Add(1)
		go func(i int) {
			defer wg.Done()
			allowed <- tracker.allow(fmt.Sprintf("caller-%d→target", i), now)
		}(i)
	}
	wg.Wait()
	close(allowed)
	admitted := 0
	for ok := range allowed {
		if ok {
			admitted++
		}
	}
	if admitted > maxPokeEntries {
		t.Fatalf("tracker admitted %d distinct pairs, cap is %d", admitted, maxPokeEntries)
	}
	if got := tracker.len(); got > maxPokeEntries {
		t.Fatalf("tracker retained %d pairs, cap is %d", got, maxPokeEntries)
	}
}

// TestSetStatus verifies status updates reach state and the broadcast.
func TestSetStatus(t *testing.T) {
	env := startTestEnv(t, nil)
	defer env.stop()
	env.state.AddChannel(testChannel(1))

	aliceConn, aliceID := dialAuthed(t, env.addr, "user-uid")
	defer func() { _ = aliceConn.Close() }()
	bobConn, bobID := dialAuthed(t, env.addr, "admin-uid")
	defer func() { _ = bobConn.Close() }()
	if err := env.state.MoveClient(aliceID, 1); err != nil {
		t.Fatal(err)
	}
	if err := env.state.MoveClient(bobID, 1); err != nil {
		t.Fatal(err)
	}

	send(t, aliceConn, netproto.MsgSetStatus, netproto.SetStatus{Status: "away", Message: "brb", AckRequested: true})
	readOfType(t, aliceConn, netproto.MsgStatusSaved)
	// A queued membership snapshot can precede this status update. Wait for
	// the observed state so the next update cannot coalesce away the change.
	awaitSnapshot(t, bobConn, "Alice away", func(snapshot *broadcast.TreeSnapshot) bool {
		member := snapshotMember(snapshot, aliceID)
		return member != nil && member.Status == "away" && member.StatusMessage == "brb"
	}, nil)

	sc, ok := env.state.GetClient(aliceID)
	if !ok || sc.Status != "away" || sc.StatusMessage != "brb" {
		t.Fatalf("state status = %+v", sc)
	}

	// "online" clears the status.
	send(t, aliceConn, netproto.MsgSetStatus, netproto.SetStatus{Status: "online", AckRequested: true})
	readOfType(t, aliceConn, netproto.MsgStatusSaved)
	awaitSnapshot(t, bobConn, "Alice online again", func(snapshot *broadcast.TreeSnapshot) bool {
		member := snapshotMember(snapshot, aliceID)
		return member != nil && member.Status == "" && member.StatusMessage == ""
	}, nil)
	sc, _ = env.state.GetClient(aliceID)
	if sc.Status != "" {
		t.Fatalf("status after clearing = %q", sc.Status)
	}

	// Invalid status rejected.
	send(t, aliceConn, netproto.MsgSetStatus, netproto.SetStatus{Status: "sleeping"})
	if e := readError(t, aliceConn); e.Code != errCodeMalformed {
		t.Fatalf("error = %+v, want malformed", e)
	}
}

// TestPoke verifies the gate, the relay, and the cooldown (321/322).
func TestPoke(t *testing.T) {
	env := startTestEnvWithCapabilities(t, authorization.PokeMembers)
	defer env.stop()

	aliceConn, aliceID := dialAuthed(t, env.addr, "user-uid")
	defer func() { _ = aliceConn.Close() }()
	bobConn, _ := dialAuthed(t, env.addr, "admin-uid")
	defer func() { _ = bobConn.Close() }()
	bobID := bobClientID(t, env)

	send(t, aliceConn, netproto.MsgPoke, netproto.Poke{ClientID: bobID, Message: "hey"})
	data := readEventOfType(t, bobConn, "poke")
	var evt pokeEvent
	if err := json.Unmarshal(data, &evt); err != nil {
		t.Fatalf("decode event: %v", err)
	}
	if evt.FromClientID != aliceID || evt.Message != "hey" {
		t.Fatalf("poke event = %+v", evt)
	}

	// Cooldown: an immediate second poke to the same target is refused.
	send(t, aliceConn, netproto.MsgPoke, netproto.Poke{ClientID: bobID, Message: "again"})
	if e := readError(t, aliceConn); e.Code != errCodeMalformed {
		t.Fatalf("error = %+v, want cooldown refusal", e)
	}
}

// TestPokeDenied verifies deny-on-unset for callers without poke permission.
func TestPokeDenied(t *testing.T) {
	env := startTestEnv(t, nil)
	defer env.stop()

	aliceConn, _ := dialAuthed(t, env.addr, "user-uid")
	defer func() { _ = aliceConn.Close() }()
	bobConn, _ := dialAuthed(t, env.addr, "admin-uid")
	defer func() { _ = bobConn.Close() }()

	send(t, aliceConn, netproto.MsgPoke, netproto.Poke{ClientID: bobClientID(t, env)})
	if e := readError(t, aliceConn); e.Code != errCodePermissionDenied {
		t.Fatalf("error = %+v, want permission denied", e)
	}
}

// TestServerInfoQuery verifies the public info response (313).
func TestServerInfoQuery(t *testing.T) {
	env := startTestEnv(t, nil)
	defer env.stop()

	conn, _ := dialAuthed(t, env.addr, "user-uid")
	defer func() { _ = conn.Close() }()

	send(t, conn, netproto.MsgServerInfoQuery, netproto.ServerInfoQuery{})
	f := readOfType(t, conn, netproto.MsgServerInfoResponse)
	var resp netproto.ServerInfoResponse
	if err := netproto.Decode(f, &resp); err != nil {
		t.Fatalf("decode: %v", err)
	}
	if resp.Version == "" || resp.Platform == "" || resp.ClientsOnline < 1 {
		t.Fatalf("server info = %+v", resp)
	}
	if resp.ChatMaxBytes != 2000 {
		t.Fatalf("chat byte limit = %d, want 2000", resp.ChatMaxBytes)
	}
}

// bobClientID returns the admin's client ID in the test env.
func bobClientID(t *testing.T, env *testEnv) string {
	t.Helper()
	deadline := time.Now().Add(2 * time.Second)
	for time.Now().Before(deadline) {
		for _, c := range env.state.ListClients() {
			if c.UniqueID == "admin-uid" {
				return c.ClientID
			}
		}
		time.Sleep(20 * time.Millisecond)
	}
	t.Fatal("admin client not in state")
	return ""
}

// TestInvisibleGate verifies invisible is admin-only (381).
func TestInvisibleGate(t *testing.T) {
	env := startTestEnv(t, nil)
	defer env.stop()

	conn, _ := dialAuthed(t, env.addr, "user-uid")
	defer func() { _ = conn.Close() }()
	send(t, conn, netproto.MsgSetStatus, netproto.SetStatus{Status: "invisible"})
	if e := readError(t, conn); e.Code != errCodePermissionDenied {
		t.Fatalf("error = %+v, want permission denied", e)
	}
}

// readSnapshot reads the post-auth snapshot of a freshly dialed user and
// returns the visible unique IDs.
func snapshotUIDs(t *testing.T, addr, uid string) map[string]bool {
	t.Helper()
	conn := dialRetry(t, addr)
	defer func() { _ = conn.Close() }()
	send(t, conn, netproto.MsgAuthenticate, netproto.Authenticate{Username: uid, Password: "pw"})
	readOfType(t, conn, netproto.MsgAuthResponse)
	f := readOfType(t, conn, netproto.MsgSnapshot)
	var snap struct {
		RootChannels []struct {
			Clients []struct {
				UniqueID string `json:"unique_id"`
			} `json:"clients"`
			Children []struct {
				Clients []struct {
					UniqueID string `json:"unique_id"`
				} `json:"clients"`
			} `json:"children"`
		} `json:"root_channels"`
	}
	if err := netproto.Decode(f, &snap); err != nil {
		t.Fatalf("decode snapshot: %v", err)
	}
	out := map[string]bool{}
	for _, ch := range snap.RootChannels {
		for _, c := range ch.Clients {
			out[c.UniqueID] = true
		}
		for _, child := range ch.Children {
			for _, c := range child.Clients {
				out[c.UniqueID] = true
			}
		}
	}
	return out
}

// TestInvisibleSnapshotFiltering verifies invisible users are hidden from
// non-admin snapshots but visible to admins and themselves (381).
func TestInvisibleSnapshotFiltering(t *testing.T) {
	env := startTestEnv(t, nil)
	defer env.stop()

	adminConn, _ := dialAuthed(t, env.addr, "admin-uid")
	defer func() { _ = adminConn.Close() }()
	userConn, _ := dialAuthed(t, env.addr, "user-uid")
	defer func() { _ = userConn.Close() }()

	// Both users must be in a channel to appear in snapshots.
	env.state.AddChannel(testChannel(1))
	send(t, adminConn, netproto.MsgJoinChannel, netproto.JoinChannel{ChannelID: 1})
	send(t, userConn, netproto.MsgJoinChannel, netproto.JoinChannel{ChannelID: 1})
	waitFor(t, "both clients in channel", func() bool {
		return len(env.state.ChannelMembers(1)) == 2
	})

	// Admin goes invisible.
	send(t, adminConn, netproto.MsgSetStatus, netproto.SetStatus{Status: "invisible"})
	waitFor(t, "admin to become invisible", func() bool {
		for _, client := range env.state.ListClients() {
			if client.UniqueID == "admin-uid" {
				return client.Status == "invisible"
			}
		}
		return false
	})

	// Non-admin snapshot: admin hidden, user visible.
	uids := snapshotUIDs(t, env.addr, "user-uid")
	if uids["admin-uid"] {
		t.Fatal("invisible admin visible in non-admin snapshot")
	}
	if !uids["user-uid"] {
		t.Fatal("user missing from own snapshot")
	}

	// Admin snapshot (also the invisible user's own view): both visible.
	uids = snapshotUIDs(t, env.addr, "admin-uid")
	if !uids["admin-uid"] || !uids["user-uid"] {
		t.Fatalf("admin snapshot missing users: %v", uids)
	}

	// Coming back: non-admin sees a join.
	send(t, adminConn, netproto.MsgSetStatus, netproto.SetStatus{Status: "online"})
	waitFor(t, "admin to return online", func() bool {
		for _, client := range env.state.ListClients() {
			if client.UniqueID == "admin-uid" {
				return client.Status == ""
			}
		}
		return false
	})
	uids = snapshotUIDs(t, env.addr, "user-uid")
	if !uids["admin-uid"] {
		t.Fatal("admin missing after returning online")
	}
}

// An invisible admin's departure must not reach non-admins even as an
// unchanged snapshot, whose arrival would time the hidden presence (381).
func TestInvisibleDepartureSendsNonAdminsNothing(t *testing.T) {
	env := startTestEnv(t, nil)
	defer env.stop()

	adminConn, _ := dialAuthed(t, env.addr, "admin-uid")
	userConn, _ := dialAuthed(t, env.addr, "user-uid")
	defer func() { _ = userConn.Close() }()
	send(t, adminConn, netproto.MsgSetStatus, netproto.SetStatus{Status: "invisible"})
	waitFor(t, "admin to become invisible", func() bool {
		for _, client := range env.state.ListClients() {
			if client.UniqueID == "admin-uid" {
				return client.Status == "invisible"
			}
		}
		return false
	})
	drainFrames(userConn)
	_ = adminConn.Close()
	waitFor(t, "admin session removed", func() bool {
		for _, client := range env.state.ListClients() {
			if client.UniqueID == "admin-uid" {
				return false
			}
		}
		return true
	})
	if drainFrames(userConn)[netproto.MsgSnapshot] {
		t.Fatal("non-admin received a snapshot when the invisible admin left")
	}
}
