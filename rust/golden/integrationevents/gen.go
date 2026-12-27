//go:build ignore

// Drives internal/integrationevents and prints its answers, one step per line
// with tabs between fields. With -verify <dir>, reads protobuf events emitted
// by noxa-integrationevents and verifies Go's proto.Unmarshal accepts them and
// re-marshals identically.
//
// Run from the repository root: go run rust/golden/integrationevents/gen.go
package main

import (
	"bytes"
	"context"
	"crypto/sha256"
	"encoding/hex"
	"errors"
	"flag"
	"fmt"
	"os"
	"path/filepath"
	"sort"
	"strings"

	"google.golang.org/protobuf/proto"

	"noxa/internal/broadcast"
	"noxa/internal/integrationevents"
	"noxa/internal/state"
	noxav1 "noxa/v1"
)

func verifyDir(dir string) {
	entries, err := os.ReadDir(dir)
	if err != nil {
		panic(err)
	}
	names := make([]string, 0, len(entries))
	for _, e := range entries {
		if !e.IsDir() && strings.HasSuffix(e.Name(), ".pb") {
			names = append(names, e.Name())
		}
	}
	sort.Strings(names)
	if len(names) == 0 {
		panic("no .pb files produced by Rust test")
	}
	for _, name := range names {
		raw, err := os.ReadFile(filepath.Join(dir, name))
		if err != nil {
			panic(err)
		}
		var ev noxav1.Event
		if err := proto.Unmarshal(raw, &ev); err != nil {
			panic(fmt.Sprintf("%s: proto.Unmarshal: %v", name, err))
		}
		if ev.Id == "" {
			panic(fmt.Sprintf("%s: empty event id", name))
		}
		re, err := proto.Marshal(&ev)
		if err != nil {
			panic(fmt.Sprintf("%s: proto.Marshal: %v", name, err))
		}
		if !bytes.Equal(raw, re) {
			panic(fmt.Sprintf("%s: round-trip mismatch\nrust=%x\ngo  =%x", name, raw, re))
		}
	}
}

func sampleSnapshot(name string, c1Speak, c2Speak bool) *broadcast.TreeSnapshot {
	return &broadcast.TreeSnapshot{
		UnassignedClients: []*broadcast.ClientInfo{
			{ClientID: "u-b", UniqueID: "uid-b", Nickname: "Bob", ChannelID: 0, IsSpeaking: false},
			{ClientID: "u-a", UniqueID: "uid-a", Nickname: "Ann", ChannelID: 0, IsSpeaking: c2Speak},
		},
		RootChannels: []*broadcast.ChannelNode{
			{
				Channel: state.Channel{
					ChannelID:       20,
					ParentID:        0,
					Name:            "Music",
					Topic:           "Beats",
					ChannelType:     2,
					MaxClients:      10,
					ClientCount:     1,
					OpusBitrate:     96000,
					OpusFEC:         true,
					OpusDTX:         false,
					OpusStereo:      true,
					SlowModeSeconds: 5,
				},
				Clients: []*broadcast.ClientInfo{
					{ClientID: "c-2", UniqueID: "uid-2", Nickname: "Eve", ChannelID: 20, IsSpeaking: false},
				},
			},
			{
				Channel: state.Channel{
					ChannelID:   10,
					ParentID:    0,
					Name:        name,
					Topic:       "Welcome",
					ChannelType: 2,
					MaxClients:  50,
					ClientCount: 2,
					OpusBitrate: 64000,
					OpusFEC:     true,
					OpusDTX:     true,
					OpusStereo:  false,
				},
				Clients: []*broadcast.ClientInfo{
					{ClientID: "c-1", UniqueID: "uid-1", Nickname: "Alice", ChannelID: 10, IsSpeaking: c1Speak},
				},
				Children: []*broadcast.ChannelNode{
					{
						Channel: state.Channel{
							ChannelID:   15,
							ParentID:    10,
							Name:        "Sub",
							ChannelType: 1,
							MaxClients:  5,
						},
					},
				},
			},
		},
	}
}

func main() {
	verify := flag.String("verify", "", "verify protobuf events written by Rust")
	flag.Parse()
	if *verify != "" {
		verifyDir(*verify)
		return
	}

	var ds integrationevents.DeliveryState

	emit := func(label string, ctx context.Context, proj broadcast.IntegrationEvent, wantSpeaking bool, failDeliver bool) {
		var delivered *noxav1.Event
		err := ds.Send(ctx, proj, wantSpeaking, func(_ context.Context, ev *noxav1.Event) error {
			if failDeliver {
				return errors.New("deliver failed")
			}
			delivered = ev
			return nil
		})
		if err != nil {
			fmt.Printf("%s\terr\t%s\n", label, err.Error())
			return
		}
		if delivered == nil {
			fmt.Printf("%s\tnone\n", label)
			return
		}
		// Normalize wall-clock timestamp to 0 for deterministic protobuf bytes.
		if delivered.Timestamp <= 0 {
			panic("expected positive timestamp")
		}
		delivered.Timestamp = 0
		wire, err := proto.Marshal(delivered)
		if err != nil {
			panic(err)
		}
		sum := sha256.Sum256(wire)
		fmt.Printf("%s\tok\t%s\t%d\t%d\t%s\t%s\n",
			label, delivered.Id, int32(delivered.Type), len(wire), hex.EncodeToString(sum[:]), hex.EncodeToString(wire))
	}

	bg := context.Background()
	canceled, cancel := context.WithCancel(bg)
	cancel()

	emit("empty", bg, broadcast.IntegrationEvent{}, true, false)
	emit("canceled", canceled, broadcast.IntegrationEvent{}, true, false)
	emit("speaking_unwanted", bg, broadcast.IntegrationEvent{
		Speaking: &broadcast.IntegrationSpeaking{ClientID: "c-1", ChannelID: 10, Speaking: true},
	}, false, false)
	emit("speaking_before_snap", bg, broadcast.IntegrationEvent{
		Speaking: &broadcast.IntegrationSpeaking{ClientID: "c-1", ChannelID: 10, Speaking: true},
	}, true, false)
	emit("snap_deliver_err", bg, broadcast.IntegrationEvent{
		Snapshot: sampleSnapshot("Lobby", false, false),
	}, true, true)
	emit("snap_initial", bg, broadcast.IntegrationEvent{
		Snapshot: sampleSnapshot("Lobby", false, false),
	}, true, false)
	emit("snap_dup", bg, broadcast.IntegrationEvent{
		Snapshot: sampleSnapshot("Lobby", false, false),
	}, true, false)
	emit("speaking_start", bg, broadcast.IntegrationEvent{
		Speaking: &broadcast.IntegrationSpeaking{ClientID: "c-1", ChannelID: 10, Speaking: true},
	}, true, false)
	emit("snap_after_speaking_start", bg, broadcast.IntegrationEvent{
		Snapshot: sampleSnapshot("Lobby", true, false),
	}, true, false)
	emit("speaking_stop", bg, broadcast.IntegrationEvent{
		Speaking: &broadcast.IntegrationSpeaking{ClientID: "c-1", ChannelID: 10, Speaking: false},
	}, true, false)
	emit("snap_after_speaking_stop", bg, broadcast.IntegrationEvent{
		Snapshot: sampleSnapshot("Lobby", false, false),
	}, true, false)
	emit("snap_activity_change", bg, broadcast.IntegrationEvent{
		Snapshot: sampleSnapshot("Lobby", false, true),
	}, true, false)
	emit("snap_topology_change", bg, broadcast.IntegrationEvent{
		Snapshot: sampleSnapshot("Main Hall", false, true),
	}, true, false)
	emit("device_changed", bg, broadcast.IntegrationEvent{
		Device: &broadcast.IntegrationDevice{
			Action:      "revoked",
			UniqueID:    "uid-1",
			Reason:      "user",
			DeviceID:    "dev-42",
			Kind:        "desktop",
			Name:        "Workstation",
			Fingerprint: "abcd 1234 5678 ef90",
			FirstDevice: true,
			ApprovedBy:  "dev-root",
			CreatedAt:   1700000000,
			LastSeenAt:  1700000500,
			RevokedAt:   1700000900,
		},
	}, false, false)

	// Exceeding maxItems (10001 items)
	many := make([]*broadcast.ClientInfo, 10001)
	for i := range many {
		many[i] = &broadcast.ClientInfo{ClientID: fmt.Sprintf("m-%05d", i)}
	}
	emit("too_many_items", bg, broadcast.IntegrationEvent{
		Snapshot: &broadcast.TreeSnapshot{UnassignedClients: many},
	}, false, false)

	// Exceeding MaxMessageBytes (8 MiB)
	emit("too_large_device", bg, broadcast.IntegrationEvent{
		Device: &broadcast.IntegrationDevice{
			Action: "linked",
			Name:   strings.Repeat("a", integrationevents.MaxMessageBytes+1),
		},
	}, false, false)
}
