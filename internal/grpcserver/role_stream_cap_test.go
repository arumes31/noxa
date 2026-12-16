package grpcserver

import "testing"

func TestRoleStreamsAreCappedPerAccount(t *testing.T) {
	s := &Server{}
	for i := 0; i < maxRoleStreamsPerAccount; i++ {
		if !s.reserveRoleStream("bot-a") {
			t.Fatalf("stream %d refused below the cap", i)
		}
	}
	if s.reserveRoleStream("bot-a") {
		t.Fatal("one account went over its stream cap")
	}
	if !s.reserveRoleStream("bot-b") {
		t.Fatal("another account was refused")
	}
	s.releaseRoleStream("bot-a")
	if !s.reserveRoleStream("bot-a") {
		t.Fatal("a released stream was not reusable")
	}
	s.releaseRoleStream("bot-b")
	if len(s.roleStreamsByUser) != 1 {
		t.Fatalf("idle accounts stay in the map: %v", s.roleStreamsByUser)
	}
}
