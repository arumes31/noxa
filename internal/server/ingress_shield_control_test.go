package server

import (
	"context"
	"testing"

	"noxa/internal/authorization"
	"noxa/internal/netproto"
)

func TestIngressShieldControlNeedsManageServer(t *testing.T) {
	backend := serverRoleFixture()
	backend.policy.Roles[0].Permissions = []authorization.Capability{authorization.ViewChannel}
	authority, err := authorization.NewAuthority(t.Context(), backend, func(context.Context, *authorization.RoleEvaluator, *authorization.RoleEvaluator) error { return nil })
	if err != nil {
		t.Fatal(err)
	}
	env := startTestEnvDeps(t, nil, nil, func(d *Deps) { d.Authority = authority })
	t.Cleanup(env.stop)
	member, _ := dialAuthed(t, env.addr, "admin-uid")
	t.Cleanup(func() { _ = member.Close() })
	owner, _ := dialAuthed(t, env.addr, "user-uid")
	t.Cleanup(func() { _ = owner.Close() })

	for _, override := range []string{"", "on"} {
		send(t, member, netproto.MsgIngressShield, netproto.IngressShieldSet{Override: override})
		if got := readError(t, member); got.Code != errCodePermissionDenied {
			t.Fatalf("member without manage_server, override %q: %+v", override, got)
		}
	}
	ask := func(override string) netproto.IngressShieldStatus {
		t.Helper()
		send(t, owner, netproto.MsgIngressShield, netproto.IngressShieldSet{Override: override})
		var status netproto.IngressShieldStatus
		if err := netproto.Decode(readOfType(t, owner, netproto.MsgIngressShieldResult), &status); err != nil {
			t.Fatal(err)
		}
		return status
	}
	if got := ask(""); got.Active || got.Override != "auto" {
		t.Fatalf("member's refused change took effect: %+v", got)
	}
	if got := ask("on"); !got.Active || got.Override != "on" {
		t.Fatalf("forced on: %+v", got)
	}
	if got := ask("auto"); got.Active || got.Override != "auto" {
		t.Fatalf("back to auto: %+v", got)
	}
	send(t, owner, netproto.MsgIngressShield, netproto.IngressShieldSet{Override: "sideways"})
	if got := readError(t, owner); got.Code != errCodeMalformed {
		t.Fatalf("unknown override: %+v", got)
	}
}
