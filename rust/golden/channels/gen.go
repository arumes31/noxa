//go:build ignore

// Drives internal/channels and prints deterministic outputs, one check per
// line with tabs between fields.
//
// Run from the repository root:
//
//	go run rust/golden/channels/gen.go
package main

import (
	"context"
	"errors"
	"fmt"
	"time"

	"noxa/internal/authorization"
	"noxa/internal/channels"
	"noxa/internal/state"
)

func main() {
	// Constants & sentinels
	fmt.Printf("const\tChannelTypeTemporary\t%d\n", channels.ChannelTypeTemporary)
	fmt.Printf("const\tChannelTypeSemiPermanent\t%d\n", channels.ChannelTypeSemiPermanent)
	fmt.Printf("const\tChannelTypePermanent\t%d\n", channels.ChannelTypePermanent)
	fmt.Printf("const\tDefaultCleanupDelaySecs\t%d\n", int64(channels.DefaultCleanupDelay/time.Second))
	fmt.Printf("sentinel\tErrChannelNotFound\t%s\n", channels.ErrChannelNotFound.Error())
	fmt.Printf("sentinel\tErrInvalidSpec\t%s\n", channels.ErrInvalidSpec.Error())

	// ParseChannelType matrix
	for _, v := range []int{-256, -1, 0, 1, 2, 3, 256, 65536} {
		got, err := channels.ParseChannelType(v)
		if err != nil {
			fmt.Printf("parse_type\t%d\terr\t%s\n", v, err.Error())
		} else {
			fmt.Printf("parse_type\t%d\tok\t%d\n", v, int(got))
		}
	}

	// ChannelManager in-memory lifecycle checks
	sm := state.New(nil)
	mgr := channels.New(nil, sm, nil)
	defer mgr.Close()

	sm.AddChannel(&state.Channel{ChannelID: 1, Name: "Lobby", ChannelType: channels.ChannelTypePermanent, SystemKind: "home"})
	sm.AddChannel(&state.Channel{ChannelID: 2, ParentID: 1, Name: "Public1", ChannelType: channels.ChannelTypePermanent, MaxClients: 1, SystemKind: "public"})
	sm.AddChannel(&state.Channel{ChannelID: 3, Name: "Notes", ChannelType: channels.ChannelTypePermanent, TextOnly: true})
	sm.AddChannel(&state.Channel{ChannelID: 4, Name: "Temp", ChannelType: channels.ChannelTypeTemporary})
	sm.AddClient(&state.Client{ClientID: "c1"})
	sm.AddClient(&state.Client{ClientID: "c2"})

	// Move errors and capacity enforcement
	_, err := mgr.MoveClientWithinCapacity("missing", 2, nil)
	fmt.Printf("move\tmissing_client\t%s\n", err.Error())
	_, err = mgr.MoveClientWithinCapacity("c1", 999, nil)
	fmt.Printf("move\tmissing_channel\t%s\n", err.Error())
	_, err = mgr.MoveClientWithinCapacity("c1", 1, nil)
	fmt.Printf("move\thome_channel\t%s\n", err.Error())
	_, err = mgr.MoveClientWithinCapacity("c1", 3, nil)
	fmt.Printf("move\ttext_only\t%s\n", err.Error())

	var hookOld int64 = -1
	old, err := mgr.MoveClientWithinCapacity("c1", 2, func(prev int64) { hookOld = prev })
	fmt.Printf("move\tc1_to_2\t%v\t%d\t%d\n", err == nil, old, hookOld)

	_, err = mgr.MoveClientWithinCapacity("c2", 2, nil)
	fmt.Printf("move\tc2_full_2\t%s\n", err.Error())

	old, err = mgr.MoveClientWithinCapacity("c1", 4, func(prev int64) { hookOld = prev })
	fmt.Printf("move\tc1_2_to_4\t%v\t%d\t%d\n", err == nil, old, hookOld)

	// LeaveClient
	_, err = mgr.LeaveClient("missing")
	fmt.Printf("leave\tmissing\t%s\n", err.Error())
	_, err = mgr.LeaveClient("c2")
	fmt.Printf("leave\tnot_in_channel\t%s\n", err.Error())
	leftCh, err := mgr.LeaveClient("c1")
	fmt.Printf("leave\tc1\t%v\t%d\n", err == nil, leftCh)

	// RemoveClient
	_, err = mgr.RemoveClient("missing")
	fmt.Printf("remove\tmissing\t%s\n", err.Error())
	_, err = mgr.MoveClientWithinCapacity("c2", 2, nil)
	if err != nil {
		panic(err)
	}
	removed, err := mgr.RemoveClient("c2")
	fmt.Printf("remove\tc2\t%v\t%s\t%d\n", err == nil, removed.ClientID, removed.ChannelID)

	// WithChannelLifecycle
	err = mgr.WithChannelLifecycle(2, nil)
	fmt.Printf("lifecycle\tnil_op\t%v\t%s\n", errors.Is(err, channels.ErrInvalidSpec), err.Error())
	err = mgr.WithChannelLifecycle(999, func() error { return nil })
	fmt.Printf("lifecycle\tmissing_ch\t%v\t%s\n", errors.Is(err, channels.ErrChannelNotFound), err.Error())
	called := false
	err = mgr.WithChannelLifecycle(2, func() error {
		called = true
		return nil
	})
	fmt.Printf("lifecycle\tok\t%v\t%v\n", err == nil, called)

	// ReconcileRoleChannels nil callback guard
	err = mgr.ReconcileRoleChannels(context.Background(), authorization.RolePolicy{}, nil)
	fmt.Printf("reconcile\tnil_cb\t%v\t%s\n", errors.Is(err, authorization.ErrAuthorizationUnavailable), err.Error())
}
