//go:build ignore

// Drives internal/state and prints its answers, one call per line with tabs
// between fields. rust/tools/golden.sh compares the output with golden.txt next
// to this file, and noxa-state repeats every line.
//
// Run from the repository root: go run rust/golden/state/gen.go
package main

import (
	"encoding/json"
	"fmt"
	"sort"
	"strconv"
	"strings"

	"noxa/internal/state"
)

func fmtErr(err error) string {
	if err == nil {
		return "ok"
	}
	return err.Error()
}

func main() {
	m := state.New(nil)

	addChannel := func(id, parent int64, order, maxClients int, textOnly bool, systemKind, name string) {
		m.AddChannel(&state.Channel{
			ChannelID:  id,
			ParentID:   parent,
			OrderIndex: order,
			MaxClients: maxClients,
			TextOnly:   textOnly,
			SystemKind: systemKind,
			Name:       name,
		})
		fmt.Printf("add_channel\t%d\t%d\t%d\t%d\t%t\t%s\t%s\n", id, parent, order, maxClients, textOnly, systemKind, name)
	}
	addClient := func(id, uid, nick string) {
		m.AddClient(&state.Client{ClientID: id, UniqueID: uid, Nickname: nick})
		fmt.Printf("add_client\t%s\t%s\t%s\n", id, uid, nick)
	}
	enroll := func(id, uid string, userID int64) {
		m.EnrollClient(id, uid, userID)
		got := int64(-1)
		if c, ok := m.GetClient(id); ok {
			got = c.UserID
		}
		fmt.Printf("enroll\t%s\t%s\t%d\t%d\n", id, uid, userID, got)
	}
	move := func(id string, ch int64, cap bool) {
		var err error
		if cap {
			err = m.MoveClientWithinCapacity(id, ch)
		} else {
			err = m.MoveClient(id, ch)
		}
		var epoch uint64
		var tokLen int
		if c, ok := m.GetClient(id); ok {
			epoch = c.ChannelEpoch
			tokLen = len(c.PresenceToken)
		}
		fmt.Printf("move\t%s\t%d\t%t\t%s\t%d\t%d\n", id, ch, cap, fmtErr(err), epoch, tokLen)
	}
	leave := func(id string) {
		err := m.LeaveChannel(id)
		var epoch uint64
		if c, ok := m.GetClient(id); ok {
			epoch = c.ChannelEpoch
		}
		fmt.Printf("leave\t%s\t%s\t%d\n", id, fmtErr(err), epoch)
	}
	audio := func(id string, muted, deafened bool) {
		changed, ok := m.SetAudioState(id, muted, deafened)
		var sm, sd, spk bool
		if c, exists := m.GetClient(id); exists {
			sm, sd, spk = c.SelfMuted, c.SelfDeafened, c.IsSpeaking
		}
		fmt.Printf("audio\t%s\t%t\t%t\t%t\t%t\t%t\t%t\t%t\n", id, muted, deafened, changed, ok, sm, sd, spk)
	}
	serverVoice := func(id string, muted, deafened *bool) {
		fmtB := func(b *bool) string {
			if b == nil {
				return "-"
			}
			return strconv.FormatBool(*b)
		}
		c, err := m.SetServerVoiceState(id, muted, deafened)
		out := ""
		if err != nil {
			out = err.Error()
		} else {
			out = fmt.Sprintf("ok:%t:%t:%d:%t", c.ServerMuted, c.ServerDeafened, c.VoiceRevision, c.IsSpeaking)
		}
		fmt.Printf("server_voice\t%s\t%s\t%s\t%s\n", id, fmtB(muted), fmtB(deafened), out)
	}
	speaking := func(id string, on bool) {
		m.SetSpeaking(id, on)
		isSpk := false
		hasLast := false
		if c, ok := m.GetClient(id); ok {
			isSpk = c.IsSpeaking
			hasLast = !c.LastSpokeAt.IsZero()
		}
		fmt.Printf("speaking\t%s\t%t\t%t\t%t\n", id, on, isSpk, hasLast)
	}
	privacy := func(id, status string, hide bool) {
		m.SetStatus(id, status, "msg")
		m.SetLobbyPrivacy(id, hide)
		ms, _ := m.MediaState(id)
		c, _ := m.GetClient(id)
		ph := m.PresenceHidden(c)
		fmt.Printf("privacy\t%s\t%s\t%t\t%d\t%t\t%t\t%t\n", id, status, hide, ms.ChannelID, ms.ServerMuted, ms.Hidden, ph)
	}
	sub := func(id string, chs ...int64) {
		m.Subscribe(id, chs)
		inS := make([]string, len(chs))
		for i, c := range chs {
			inS[i] = strconv.FormatInt(c, 10)
		}
		got := m.Subscriptions(id)
		outS := make([]string, len(got))
		for i, c := range got {
			outS[i] = strconv.FormatInt(c, 10)
		}
		fmt.Printf("sub\t%s\t%s\t%s\n", id, strings.Join(inS, ","), strings.Join(outS, ","))
	}
	unsub := func(id string, chs ...int64) {
		m.Unsubscribe(id, chs)
		inS := make([]string, len(chs))
		for i, c := range chs {
			inS[i] = strconv.FormatInt(c, 10)
		}
		got := m.Subscriptions(id)
		outS := make([]string, len(got))
		for i, c := range got {
			outS[i] = strconv.FormatInt(c, 10)
		}
		fmt.Printf("unsub\t%s\t%s\t%s\n", id, strings.Join(inS, ","), strings.Join(outS, ","))
	}
	queue := func(ch int64, id, act string) {
		who, err := m.UpdateVoiceQueue(ch, id, act)
		out := "ok:" + who
		if err != nil {
			out = "err:" + err.Error()
		}
		fmt.Printf("queue\t%d\t%s\t%s\t%s\n", ch, id, act, out)
	}
	tree := func() {
		var parts []string
		for _, ch := range m.ChannelTreeOrdered() {
			parts = append(parts, fmt.Sprintf("%d:%s:%d", ch.ChannelID, ch.Name, ch.ClientCount))
		}
		fmt.Printf("tree\t%s\n", strings.Join(parts, ","))
	}
	updateCh := func(ch int64, name string) {
		hp := true
		hash := "secret-hash"
		ok := m.UpdateChannel(ch, state.ChannelUpdate{Name: &name, HasPassword: &hp, PasswordHash: &hash})
		safe := true
		if c, exists := m.GetChannel(ch); exists {
			raw, _ := json.Marshal(c)
			s := string(raw)
			safe = !strings.Contains(s, "secret-hash") && strings.Contains(s, `"HasPassword":true`)
		}
		fmt.Printf("update_ch\t%d\t%s\t%t\t%t\n", ch, name, ok, safe)
	}
	removeChannels := func(chs ...int64) {
		res := m.RemoveChannels(chs)
		inS := make([]string, len(chs))
		for i, c := range chs {
			inS[i] = strconv.FormatInt(c, 10)
		}
		var mems []string
		for _, mem := range res.Members {
			mems = append(mems, fmt.Sprintf("%d:%s", mem.ChannelID, mem.ClientID))
		}
		fmt.Printf("remove_channels\t%s\t%s\t%s\n", strings.Join(inS, ","), strings.Join(mems, ","), strings.Join(res.SubscriberIDs, ","))
	}
	removeClient := func(id string) {
		c, ok := m.RemoveClient(id)
		res := "none"
		if ok {
			res = fmt.Sprintf("ok:%d", c.ChannelID)
		}
		fmt.Printf("remove_client\t%s\t%s\n", id, res)
	}
	stats := func() {
		s := m.Stats()
		ids := make([]int64, 0, len(s.ChannelClientCounts))
		for id := range s.ChannelClientCounts {
			ids = append(ids, id)
		}
		sort.Slice(ids, func(i, j int) bool { return ids[i] < ids[j] })
		parts := make([]string, len(ids))
		for i, id := range ids {
			parts[i] = fmt.Sprintf("%d:%d", id, s.ChannelClientCounts[id])
		}
		fmt.Printf("stats\t%d\t%d\t%d\t%s\n", s.ClientCount, s.ChannelCount, s.SpeakingCount, strings.Join(parts, ","))
	}

	// Channels: unsorted parents/orders/tie-breaks, capacity-limited, text-only, home.
	addChannel(5, 1, 2, 0, false, "", "child-b")
	addChannel(3, 1, 2, 0, false, "", "child-a")
	addChannel(1, 0, 0, 1, false, "public", "lobby")
	addChannel(2, 0, 1, 0, true, "", "announcements")
	addChannel(4, 0, 0, 0, false, "home", "home")
	tree()

	// Clients + enrollment edge cases.
	addClient("c1", "u1", "Alice")
	addClient("c2", "u2", "Bob")
	addClient("c3", "u3", "Carol")
	enroll("c1", "wrong-uid", 42)
	enroll("c1", "u1", 0)
	enroll("c1", "u1", 42)
	enroll("c1", "u1", 99) // already enrolled, unchanged

	// Moves, capacity, text/home rejection, leave.
	move("ghost", 1, true)
	move("c1", 999, true)
	move("c1", 2, true)
	move("c1", 4, true)
	move("c1", 1, true)
	move("c1", 1, true) // no-op even at capacity
	move("c2", 1, true) // full
	move("c2", 1, false)
	leave("ghost")
	leave("c3")
	leave("c2")
	move("c2", 3, true)
	move("c3", 3, true)
	tree()

	// Speaking, audio self-mute/deafen, server voice moderation.
	speaking("c1", true)
	audio("c1", false, true) // deafening forces self_muted and stops speaking
	speaking("c1", true)     // blocked while self-muted
	audio("c1", false, false)
	speaking("c1", true)
	t, f := true, false
	serverVoice("ghost", &t, nil)
	serverVoice("c1", &t, nil) // stops speaking, bumps voice_revision
	speaking("c1", true)       // blocked while server-muted
	serverVoice("c1", &f, &t)
	serverVoice("c1", nil, &f)

	// Lobby privacy and invisible status.
	privacy("c3", "online", true)     // in voice channel 3 -> visible
	privacy("c3", "invisible", false) // invisible -> hidden
	leave("c3")
	privacy("c3", "online", true)  // channel 0 + hide -> hidden
	privacy("c3", "online", false) // channel 0 + no hide -> visible

	// Voice queue FIFO + repeated raise + next + lower + clear + errors.
	queue(0, "c2", "raise")
	queue(2, "c2", "raise") // text-only
	queue(3, "ghost", "raise")
	queue(3, "c1", "raise") // not in channel 3
	move("c3", 3, true)
	queue(3, "c3", "raise")
	queue(3, "c2", "raise")
	queue(3, "c3", "raise") // keeps position
	queue(3, "", "next")
	queue(3, "", "next")
	queue(3, "", "next")
	queue(3, "c2", "raise")
	queue(3, "c2", "lower")
	queue(3, "", "clear")

	// Subscriptions, channel update, atomic subtree removal, client replacement & removal.
	sub("ghost", 1, 2)
	sub("c1", 1, 2, 999)
	sub("c2", 1, 3)
	unsub("c1", 2)
	updateCh(999, "nope")
	updateCh(1, "lobby-renamed")
	stats()
	removeChannels(1, 3)
	stats()
	// Replacing an existing client resets its state cleanly.
	addClient("c2", "u2", "Bob2")
	removeClient("c2")
	removeClient("c2")
	stats()
}
