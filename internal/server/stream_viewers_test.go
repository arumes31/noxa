package server

import (
	"context"
	"testing"

	"noxa/internal/authorization"
	"noxa/internal/netproto"
)

func TestStreamViewerNamesHideInvisibleMembers(t *testing.T) {
	backend := serverRoleFixture()
	backend.policy.Roles[0].Permissions = []authorization.Capability{authorization.Connect, authorization.ViewChannel, authorization.ShareScreen}
	authority, err := authorization.NewAuthority(t.Context(), backend, func(context.Context, *authorization.RoleEvaluator, *authorization.RoleEvaluator) error { return nil })
	if err != nil {
		t.Fatal(err)
	}
	voice := &sourceQualityVoice{}
	env := startTestEnvDeps(t, nil, nil, func(d *Deps) { d.Authority = authority; d.Voice = voice })
	t.Cleanup(env.stop)
	env.state.AddChannel(testChannel(1))
	pub, pubID := dialAuthed(t, env.addr, "admin-uid")
	t.Cleanup(func() { _ = pub.Close() })
	sub, subID := dialAuthed(t, env.addr, "user-uid")
	t.Cleanup(func() { _ = sub.Close() })
	for _, id := range []string{pubID, subID} {
		if err := env.state.MoveClient(id, 1); err != nil {
			t.Fatal(err)
		}
		voice.videoRouter().JoinChannel(1, id)
	}
	list := func(frame *netproto.Frame) netproto.VideoStreamResult {
		t.Helper()
		var result netproto.VideoStreamResult
		if err := netproto.Decode(frame, &result); err != nil {
			t.Fatal(err)
		}
		return result
	}
	send(t, pub, netproto.MsgVideoStreamControl, netproto.VideoStreamControl{Action: "publish", Slot: "screen", Active: true})
	publication := list(readOfType(t, pub, netproto.MsgVideoStreamResult))
	send(t, sub, netproto.MsgVideoStreamControl, netproto.VideoStreamControl{Action: "list"})
	catalog := list(readOfType(t, sub, netproto.MsgVideoStreamResult))
	send(t, sub, netproto.MsgVideoStreamControl, netproto.VideoStreamControl{Action: "watch", PublisherID: pubID, Slot: "screen", Generation: publication.Generation, Session: catalog.Session, Revision: 1, Active: true})
	readOfType(t, sub, netproto.MsgVideoStreamResult)

	own := func() netproto.VideoStream {
		t.Helper()
		send(t, pub, netproto.MsgVideoStreamControl, netproto.VideoStreamControl{Action: "list"})
		result := list(readOfType(t, pub, netproto.MsgVideoStreamResult))
		if len(result.Streams) != 1 || result.Streams[0].ViewerCount == nil || *result.Streams[0].ViewerCount != 1 {
			t.Fatalf("publisher catalog = %+v", result)
		}
		return result.Streams[0]
	}
	if got := own().Viewers; len(got) != 1 || got[0] != subID {
		t.Fatalf("viewers = %v, want [%s]", got, subID)
	}
	env.state.SetStatus(subID, "invisible", "")
	if got := own().Viewers; len(got) != 0 {
		t.Fatalf("invisible viewer disclosed: %v", got)
	}
	send(t, sub, netproto.MsgVideoStreamControl, netproto.VideoStreamControl{Action: "list"})
	if got := list(readOfType(t, sub, netproto.MsgVideoStreamResult)).Streams[0].Viewers; len(got) != 1 || got[0] != subID {
		t.Fatalf("invisible viewer does not see itself: %v", got)
	}
}
