package server

import "testing"

// A closed session must not stay referenced by the receipts it never sent.
func TestUnregisterForgetsSpoolWaits(t *testing.T) {
	gone, live := &Client{ID: "gone"}, &Client{ID: "live"}
	s := &TCPServer{clients: map[string]*Client{"gone": gone, "live": live},
		spoolAwait: map[int64]spoolWait{1: {client: gone}, 2: {client: gone}, 3: {client: live}}}
	s.unregisterClient(gone)
	if len(s.spoolAwait) != 1 || s.spoolAwait[3].client != live {
		t.Fatalf("spoolAwait = %v", s.spoolAwait)
	}
	s.unregister("live")
	if len(s.spoolAwait) != 0 {
		t.Fatalf("spoolAwait = %v", s.spoolAwait)
	}
}
