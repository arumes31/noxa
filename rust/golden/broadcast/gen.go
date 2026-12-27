//go:build ignore

// Drives internal/broadcast and prints its answers, one call per line with
// tabs between fields. rust/tools/golden.sh compares the output with golden.txt
// next to this file, and noxa-broadcast repeats every line.
//
// Run from the repository root: go run rust/golden/broadcast/gen.go
package main

import (
	"fmt"
	"sort"
	"strings"

	"noxa/internal/broadcast"
	"noxa/internal/state"
)

func fmtTree(nodes []*broadcast.ChannelNode) string {
	parts := make([]string, len(nodes))
	for i, n := range nodes {
		// Sort clients by ClientID to match Rust's deterministic BTreeMap order.
		cls := make([]*broadcast.ClientInfo, len(n.Clients))
		copy(cls, n.Clients)
		sort.Slice(cls, func(a, b int) bool { return cls[a].ClientID < cls[b].ClientID })
		cStrs := make([]string, len(cls))
		for j, c := range cls {
			cStrs[j] = fmt.Sprintf("%s:%t:%d", c.ClientID, c.IsGuest, c.HandRaisedOrder)
		}
		parts[i] = fmt.Sprintf("%d(%s;pw=%t;c=[%s];ch=[%s])",
			n.ChannelID, n.Name, n.HasPassword, strings.Join(cStrs, ","), fmtTree(n.Children))
	}
	return strings.Join(parts, "|")
}

func main() {
	sm := state.New(nil)
	b := broadcast.New(nil, sm)
	chs := map[string]<-chan []byte{}

	addCh := func(id, parent int64, order int, hasPw bool, name string) {
		pw := ""
		if hasPw {
			pw = "hash"
		}
		sm.AddChannel(&state.Channel{
			ChannelID: id, ParentID: parent, OrderIndex: order, PasswordHash: pw, Name: name,
		})
		fmt.Printf("add_ch\t%d\t%d\t%d\t%t\t%s\n", id, parent, order, hasPw, name)
	}
	addCl := func(id, uid string, userID int64, status string, hide bool, ch int64) {
		sm.AddClient(&state.Client{
			ClientID: id, UniqueID: uid, UserID: userID, Nickname: id, Status: status, HideLobbyPresence: hide,
		})
		if ch != 0 {
			if err := sm.MoveClient(id, ch); err != nil {
				panic(err)
			}
		}
		fmt.Printf("add_cl\t%s\t%s\t%d\t%s\t%t\t%d\n", id, uid, userID, status, hide, ch)
	}
	raise := func(ch int64, id string) {
		if _, err := sm.UpdateVoiceQueue(ch, id, "raise"); err != nil {
			panic(err)
		}
		fmt.Printf("raise\t%d\t%s\n", ch, id)
	}
	snap := func(forAdmin bool, viewer string) {
		s := broadcast.BuildSnapshot(sm, forAdmin, viewer)
		un := make([]*broadcast.ClientInfo, len(s.UnassignedClients))
		copy(un, s.UnassignedClients)
		sort.Slice(un, func(i, j int) bool { return un[i].ClientID < un[j].ClientID })
		uStrs := make([]string, len(un))
		for i, c := range un {
			uStrs[i] = fmt.Sprintf("%s:%t", c.ClientID, c.IsGuest)
		}
		fmt.Printf("snap\t%t\t%s\t%d\t%d\t%s\t%s\n",
			forAdmin, viewer, s.TotalChannels, s.TotalClients, strings.Join(uStrs, ","), fmtTree(s.RootChannels))
	}
	reg := func(id string) {
		ch, err := b.Register(id)
		res := "ok"
		if err != nil {
			res = err.Error()
		} else {
			chs[id] = ch
		}
		fmt.Printf("reg\t%s\t%s\n", id, res)
	}
	unreg := func(id string) {
		b.Unregister(id)
		delete(chs, id)
		fmt.Printf("unreg\t%s\n", id)
	}
	sendClient := func(id, payload string) {
		err := b.BroadcastToClient(id, []byte(payload))
		res := "ok"
		if err != nil {
			res = err.Error()
		}
		fmt.Printf("send_client\t%s\t%s\t%s\n", id, payload, res)
	}
	sendEvent := func(ev, payload string) {
		b.BroadcastEvent(ev, []byte(payload))
		st := b.Stats()
		fmt.Printf("send_event\t%s\t%s\t%d\t%d\t%d\n", ev, payload, st.Clients, st.Delivered, st.Dropped)
	}
	drain := func(id string) {
		ch := chs[id]
		var msgs []string
		for {
			select {
			case m, ok := <-ch:
				if !ok {
					goto done
				}
				msgs = append(msgs, string(m))
			default:
				goto done
			}
		}
	done:
		fmt.Printf("drain\t%s\t%s\n", id, strings.Join(msgs, "|"))
	}

	// Build tree with parent/child, tiebreak order, password, orphan.
	addCh(5, 1, 1, false, "child-b")
	addCh(3, 1, 1, false, "child-a")
	addCh(1, 0, 0, true, "lobby")
	addCh(9, 777, 0, false, "orphan")
	addCl("c1", "u1", 10, "online", false, 1)
	addCl("c2", "u2", 0, "invisible", false, 1)
	addCl("c3", "u3", 20, "online", true, 0)
	addCl("c4", "u4", 0, "online", false, 0)
	raise(1, "c2")
	raise(1, "c1")

	snap(false, "u1")
	snap(false, "u2")
	snap(false, "u3")
	snap(true, "admin")

	// Broadcaster register, duplicate, missing, fill buffer (16), overflow error, event envelope, close.
	reg("c1")
	reg("c1")
	sendClient("missing", "{}")
	for i := 0; i < 17; i++ {
		sendClient("c1", fmt.Sprintf("m%d", i))
	}
	drain("c1")
	reg("c4")
	sendEvent("user_moved", `{"channel_id":1}`)
	drain("c1")
	drain("c4")
	unreg("c4")
	b.Close()
	_, rErr := b.Register("after")
	sErr := b.BroadcastToClient("c1", []byte("x"))
	fmt.Printf("close\t%s\t%s\n", rErr.Error(), sErr.Error())
}
