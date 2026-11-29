package server

import (
	"context"
	"net"
	"testing"
	"time"

	"go.uber.org/zap"

	"noxa/internal/authorization"
	"noxa/internal/config"
	"noxa/internal/netproto"
	"noxa/internal/state"
)

// Structural events queued directly behind one another produce one snapshot;
// every other event, the recipient's own kick included, keeps its place.
func TestBroadcastWriterCoalescesQueuedStructuralEvents(t *testing.T) {
	authority, err := authorization.NewAuthority(t.Context(), serverRoleFixture(), func(context.Context, *authorization.RoleEvaluator, *authorization.RoleEvaluator) error { return nil })
	if err != nil {
		t.Fatal(err)
	}
	srv := New(&config.Config{}, zap.NewNop(), &Deps{Authority: authority, State: state.New(zap.NewNop())})
	server, peer := net.Pipe()
	defer func() { _ = server.Close(); _ = peer.Close() }()
	client := &Client{ID: "user", Conn: server}

	out := make(chan []byte, 8)
	for _, event := range []struct {
		kind string
		data any
	}{
		{eventUserJoined, userEvent{ClientID: "other"}},
		{eventUserMoved, userEvent{ClientID: "other"}},
		{eventKicked, kickEvent{ClientID: "other"}},
		{eventKicked, kickEvent{ClientID: client.ID}},
		{eventEmojiAdded, struct{}{}},
		{eventUserLeft, userEvent{ClientID: "other"}},
	} {
		payload, err := eventEnvelope(event.kind, event.data)
		if err != nil {
			t.Fatal(err)
		}
		out <- payload
	}
	close(out)
	done := make(chan struct{})
	go func() { defer close(done); srv.broadcastWriter(client, out) }()

	_ = peer.SetReadDeadline(time.Now().Add(5 * time.Second))
	var got []string
	for range 4 {
		frame, err := netproto.ReadFrame(peer)
		if err != nil {
			t.Fatalf("after %v: %v", got, err)
		}
		kind := netproto.MessageType(frame.Type).String()
		if frame.Type == uint16(netproto.MsgEvent) {
			kind, _ = decodeEvent(t, frame)
		}
		got = append(got, kind)
	}
	<-done // nothing is written after the fourth frame
	want := []string{netproto.MsgSnapshot.String(), eventKicked, eventEmojiAdded, netproto.MsgSnapshot.String()}
	for i := range want {
		if got[i] != want[i] {
			t.Fatalf("frames = %v, want %v", got, want)
		}
	}
}
