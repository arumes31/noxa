//go:build ignore

// Drives internal/eventbus and prints deterministic outputs, one check per
// line with tabs between fields. With -verify <dir>, reads protojson Event
// payloads emitted by noxa-eventbus and verifies Go's protojson.Unmarshal
// decodes every field cleanly.
//
// Run from the repository root:
//
//	go run rust/golden/eventbus/gen.go
package main

import (
	"context"
	"flag"
	"fmt"
	"net/http"
	"net/http/httptest"
	"os"
	"path/filepath"
	"strings"

	"go.uber.org/zap"
	"google.golang.org/protobuf/encoding/protojson"

	"noxa/internal/auth"
	"noxa/internal/broadcast"
	"noxa/internal/eventbus"
	noxav1 "noxa/v1"
)

type stubBackend struct {
	enabled bool
	deny    bool
}

func (b *stubBackend) RoleIntegrationsEnabled() bool { return b.enabled }
func (b *stubBackend) AuthenticateIntegration(_ context.Context, _, _, _ string) (auth.IntegrationPrincipal, error) {
	if b.deny {
		return auth.IntegrationPrincipal{}, auth.ErrIntegrationDenied
	}
	return auth.IntegrationPrincipal{}, nil
}
func (b *stubBackend) WithIntegrationSnapshot(ctx context.Context, _ auth.IntegrationPrincipal, deliver func(context.Context, *broadcast.TreeSnapshot) error) error {
	return deliver(ctx, &broadcast.TreeSnapshot{})
}
func (b *stubBackend) WithIntegrationEvent(ctx context.Context, _ auth.IntegrationPrincipal, _ eventbus.Event, deliver func(context.Context, broadcast.IntegrationEvent) error) error {
	return deliver(ctx, broadcast.IntegrationEvent{})
}

func verifyDir(dir string) {
	expect := map[string]func(*noxav1.Event){
		"role_snapshot.json": func(ev *noxav1.Event) {
			if ev.Id != "1" || ev.Type != noxav1.EventType_EVENT_TYPE_ROLE_SNAPSHOT || ev.Timestamp != 1700000000000 {
				panic(fmt.Sprintf("unexpected role_snapshot envelope: %+v", ev))
			}
			snap := ev.GetRoleSnapshot()
			if snap == nil || len(snap.Channels) != 1 || snap.Channels[0].ChannelId != 7 || snap.Channels[0].Name != "Lobby" {
				panic(fmt.Sprintf("unexpected role_snapshot channels: %+v", snap))
			}
			if len(snap.Clients) != 1 || snap.Clients[0].ClientId != "c-1" || snap.Clients[0].Nickname != "Alice" {
				panic(fmt.Sprintf("unexpected role_snapshot clients: %+v", snap))
			}
			if len(snap.SpeakingClientIds) != 1 || snap.SpeakingClientIds[0] != "c-1" {
				panic(fmt.Sprintf("unexpected role_snapshot speaking: %+v", snap))
			}
		},
		"user_speaking.json": func(ev *noxav1.Event) {
			if ev.Id != "2" || ev.Type != noxav1.EventType_EVENT_TYPE_USER_SPEAKING || ev.Timestamp != 1700000001000 {
				panic(fmt.Sprintf("unexpected user_speaking envelope: %+v", ev))
			}
			spk := ev.GetUserSpeaking()
			if spk == nil || spk.ChannelId != "7" || spk.UserId != "c-1" || !spk.Speaking {
				panic(fmt.Sprintf("unexpected user_speaking payload: %+v", spk))
			}
		},
		"device_changed.json": func(ev *noxav1.Event) {
			if ev.Id != "3" || ev.Type != noxav1.EventType_EVENT_TYPE_DEVICE_CHANGED || ev.Timestamp != 1700000002000 {
				panic(fmt.Sprintf("unexpected device_changed envelope: %+v", ev))
			}
			dev := ev.GetDeviceChanged()
			if dev == nil || dev.Action != "revoked" || dev.UniqueId != "uid-1" || dev.Reason != "user" {
				panic(fmt.Sprintf("unexpected device_changed payload: %+v", dev))
			}
			if dev.Device == nil || dev.Device.DeviceId != "dev-42" || !dev.Device.FirstDevice || dev.Device.CreatedAt != 1700000000 {
				panic(fmt.Sprintf("unexpected device record: %+v", dev.Device))
			}
		},
	}
	for name, check := range expect {
		raw, err := os.ReadFile(filepath.Join(dir, name))
		if err != nil {
			panic(fmt.Sprintf("reading %s: %v", name, err))
		}
		var ev noxav1.Event
		if err := protojson.Unmarshal(raw, &ev); err != nil {
			panic(fmt.Sprintf("%s: protojson.Unmarshal: %v\nraw=%s", name, err, raw))
		}
		check(&ev)
	}
}

func main() {
	verify := flag.String("verify", "", "verify protojson Event payloads written by Rust")
	flag.Parse()
	if *verify != "" {
		verifyDir(*verify)
		return
	}

	// Constants & CloseReason values
	fmt.Printf("const\tDefaultBuffer\t%d\n", eventbus.DefaultBuffer)
	fmt.Printf("const\tDefaultMaxDrops\t%d\n", eventbus.DefaultMaxDrops)
	fmt.Printf("const\tDeviceChangedType\t%s\n", eventbus.DeviceChangedType)
	fmt.Printf("const\tCloseReasonOpen\t%d\n", eventbus.CloseReasonOpen)
	fmt.Printf("const\tCloseReasonUnsubscribed\t%d\n", eventbus.CloseReasonUnsubscribed)
	fmt.Printf("const\tCloseReasonSlowConsumer\t%d\n", eventbus.CloseReasonSlowConsumer)
	fmt.Printf("const\tCloseReasonBusClosed\t%d\n", eventbus.CloseReasonBusClosed)

	// Bus lifecycle: fanout, filter, eviction, unsubscribe, close
	bus := eventbus.New(zap.NewNop())
	bus.MaxDrops = 2
	all := bus.Subscribe("all", nil, 8)
	filt := bus.Subscribe("filt", []string{"user_left"}, 8)
	slow := bus.Subscribe("slow", nil, 1)

	bus.Publish("user_joined", []byte(`{"id":1}`))
	bus.Publish("user_left", []byte(`{"id":2}`))
	bus.Publish("user_joined", []byte(`{"id":3}`)) // slow evicted here (1 buffered + 2 drops)

	e1 := <-all.C
	e2 := <-all.C
	e3 := <-all.C
	fmt.Printf("bus\tall\t%d:%s:%s\t%d:%s:%s\t%d:%s:%s\n",
		e1.Seq, e1.Type, string(e1.Data),
		e2.Seq, e2.Type, string(e2.Data),
		e3.Seq, e3.Type, string(e3.Data))

	f1 := <-filt.C
	fmt.Printf("bus\tfilt\t%d:%s:%s\n", f1.Seq, f1.Type, string(f1.Data))

	// Drain slow's 1 buffered event, then confirm closed + SlowConsumer
	s1 := <-slow.C
	_, stillOpen := <-slow.C
	fmt.Printf("bus\tslow\t%d:%s\topen=%v\tdropped=%d\treason=%d\n",
		s1.Seq, s1.Type, stillOpen, slow.Dropped(), slow.CloseReason())

	st := bus.Stats()
	fmt.Printf("bus\tstats_after_evict\tsubs=%d\tpub=%d\tdel=%d\tdrop=%d\tevict=%d\n",
		st.Subscribers, st.Published, st.Delivered, st.Dropped, st.Evicted)

	filt.Unsubscribe()
	fmt.Printf("bus\tfilt_unsub\treason=%d\n", filt.CloseReason())
	bus.Close()
	fmt.Printf("bus\tall_closed\treason=%d\n", all.CloseReason())
	all.Unsubscribe() // must not overwrite BusClosed
	fmt.Printf("bus\tall_after_unsub\treason=%d\n", all.CloseReason())
	fmt.Printf("bus\tsub_after_close\t%v\n", bus.Subscribe("late", nil, 0) == nil)
	bus.Publish("after_close", nil)
	fmt.Printf("bus\tpub_after_close\t%d\n", bus.Stats().Published)

	// HTTP guardrail matrix
	bus2 := eventbus.New(zap.NewNop())
	defer bus2.Close()

	runReq := func(label string, h http.Handler, method, target string, headers map[string][]string, basicUser, basicPass string) {
		r := httptest.NewRequest(method, target, nil)
		r.RemoteAddr = "192.0.2.50:4444"
		for k, vals := range headers {
			for _, v := range vals {
				r.Header.Add(k, v)
			}
		}
		if basicUser != "" || basicPass != "" {
			r.SetBasicAuth(basicUser, basicPass)
		}
		w := httptest.NewRecorder()
		h.ServeHTTP(w, r)
		fmt.Printf("http\t%s\t%d\t%s\t%s\n",
			label,
			w.Code,
			w.Header().Get("Noxa-Authorization-Model"),
			strings.TrimSpace(w.Body.String()),
		)
	}

	unavail := eventbus.HandlerWithRoleBackend(bus2, nil, zap.NewNop(), nil, nil)
	runReq("unavail_nil", unavail, http.MethodGet, "http://localhost/events", nil, "u", "p")

	disabled := eventbus.HandlerWithRoleBackend(bus2, &stubBackend{enabled: false}, zap.NewNop(), nil, nil)
	runReq("unavail_disabled", disabled, http.MethodGet, "http://localhost/events", nil, "u", "p")

	noBus := eventbus.HandlerWithRoleBackend(nil, &stubBackend{enabled: true}, zap.NewNop(), nil, nil)
	runReq("unavail_nobus", noBus, http.MethodGet, "http://localhost/events", nil, "u", "p")

	h := eventbus.HandlerWithRoleBackend(bus2, &stubBackend{enabled: true}, zap.NewNop(), nil, nil)
	runReq("post_method", h, http.MethodPost, "http://localhost/events", nil, "", "")
	runReq("big_auth", h, http.MethodGet, "http://localhost/events", map[string][]string{
		"Authorization": {strings.Repeat("x", 2049)},
	}, "", "")
	runReq("big_query", h, http.MethodGet, "http://localhost/events?types="+strings.Repeat("x", 4097), nil, "", "")
	runReq("missing_model", h, http.MethodGet, "http://localhost/events", nil, "u", "p")
	runReq("legacy_model", h, http.MethodGet, "http://localhost/events", map[string][]string{
		"Noxa-Authorization-Model": {"legacy"},
	}, "u", "p")
	runReq("dup_model", h, http.MethodGet, "http://localhost/events", map[string][]string{
		"Noxa-Authorization-Model": {"roles-v1", "roles-v1"},
	}, "u", "p")
	runReq("bad_filter_raw", h, http.MethodGet, "http://localhost/events?types=user_moved", map[string][]string{
		"Noxa-Authorization-Model": {"roles-v1"},
	}, "u", "p")
	runReq("bad_filter_speaking_only", h, http.MethodGet, "http://localhost/events?types=speaking_changed", map[string][]string{
		"Noxa-Authorization-Model": {"roles-v1"},
	}, "u", "p")
	runReq("bad_filter_dup_param", h, http.MethodGet, "http://localhost/events?types=role_snapshot&types=role_snapshot", map[string][]string{
		"Noxa-Authorization-Model": {"roles-v1"},
	}, "u", "p")
	runReq("missing_auth", h, http.MethodGet, "http://localhost/events?types=role_snapshot,device_changed", map[string][]string{
		"Noxa-Authorization-Model": {"roles-v1"},
	}, "", "")
	runReq("plain_http_no_upgrade", h, http.MethodGet, "http://localhost/events?types=role_snapshot,speaking_changed", map[string][]string{
		"Noxa-Authorization-Model": {"roles-v1"},
	}, "reader", "pw")
	runReq("cross_origin", h, http.MethodGet, "http://localhost/events", map[string][]string{
		"Noxa-Authorization-Model": {"roles-v1"},
		"Upgrade":                  {"websocket"},
		"Connection":               {"Upgrade"},
		"Origin":                   {"https://attacker.example"},
	}, "reader", "pw")

	hDeny := eventbus.HandlerWithRoleBackend(bus2, &stubBackend{enabled: true, deny: true}, zap.NewNop(), nil, nil)
	runReq("denied_creds", hDeny, http.MethodGet, "http://localhost/events", map[string][]string{
		"Noxa-Authorization-Model": {"roles-v1"},
	}, "reader", "wrong")
}
