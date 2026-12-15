package server

import (
	"testing"

	"noxa/internal/store"
)

// A closed session must not stay referenced by the receipts it never sent, but
// the rows it was written stay recorded as tried, so the next replay marks
// them delivered instead of awaiting a receipt again.
func TestUnregisterReleasesSpoolWaits(t *testing.T) {
	gone, live, next := &Client{ID: "gone"}, &Client{ID: "live"}, &Client{ID: "next"}
	s := &TCPServer{clients: map[string]*Client{"gone": gone, "live": live},
		spoolAwait: map[int64]spoolWait{1: {client: gone}, 2: {client: live}}}
	s.unregisterClient(gone)
	if len(s.spoolAwait) != 2 || s.spoolAwait[1].client != nil || s.spoolAwait[2].client != live {
		t.Fatalf("spoolAwait = %v", s.spoolAwait)
	}
	s.unregister("live")
	if s.spoolAwait[2].client != nil {
		t.Fatalf("spoolAwait = %v", s.spoolAwait)
	}
	await, skip := s.awaitSpoolReceipt(next, store.SpooledMessage{ID: 1, FromUserID: 7, ClientMsgID: "m1"}, 99)
	if await || skip {
		t.Fatalf("replay after disconnect: await=%v skip=%v, want marked delivered", await, skip)
	}
}
