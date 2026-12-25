// reneg_test.go covers server-initiated renegotiation (debounce, rate
// limiting, unanswered-offer tolerance) and benchmarks the forwarding core.
package webrtc

import (
	"errors"
	"fmt"
	"strings"
	"sync"
	"testing"
	"time"

	"github.com/pion/rtp"
	"github.com/pion/webrtc/v4"
)

// newClientPC builds a client-side peer connection with the same codec set as
// the engine, so negotiation with a server-side peer connection succeeds.
func newClientPC(t *testing.T) *webrtc.PeerConnection {
	t.Helper()
	clientME := &webrtc.MediaEngine{}
	if err := registerCodecs(clientME, false); err != nil {
		t.Fatalf("registerCodecs: %v", err)
	}
	pc, err := webrtc.NewAPI(webrtc.WithMediaEngine(clientME)).NewPeerConnection(webrtc.Configuration{})
	if err != nil {
		t.Fatalf("client NewPeerConnection: %v", err)
	}
	t.Cleanup(func() { _ = pc.Close() })
	if _, err := pc.AddTransceiverFromKind(webrtc.RTPCodecTypeAudio); err != nil {
		t.Fatalf("AddTransceiverFromKind: %v", err)
	}
	return pc
}

// establishVoiceSession runs the initial offer/answer exchange between a
// client-side peer connection and the voice facade for clientID.
func establishVoiceSession(t *testing.T, v *Voice, clientPC *webrtc.PeerConnection, clientID string) {
	t.Helper()
	offer, err := clientPC.CreateOffer(nil)
	if err != nil {
		t.Fatalf("client CreateOffer: %v", err)
	}
	if err := clientPC.SetLocalDescription(offer); err != nil {
		t.Fatalf("client SetLocalDescription: %v", err)
	}
	answer, err := v.HandleOffer(clientID, offer.SDP, nil)
	if err != nil {
		t.Fatalf("HandleOffer: %v", err)
	}
	if err := clientPC.SetRemoteDescription(webrtc.SessionDescription{
		Type: webrtc.SDPTypeAnswer, SDP: answer,
	}); err != nil {
		t.Fatalf("client SetRemoteDescription: %v", err)
	}
}

// offerRecorder collects renegotiation offers delivered via SetOfferSender.
type offerRecorder struct {
	mu   sync.Mutex
	sdps []string
}

func TestClientReofferPreservesMediaTransport(t *testing.T) {
	v := runtimeVoice(t)
	e := v.engine
	client := newClientPC(t)
	establishVoiceSession(t, v, client, "camera")
	peer := e.PeerConnection("camera")
	if _, err := client.AddTransceiverFromKind(webrtc.RTPCodecTypeVideo); err != nil {
		t.Fatal(err)
	}
	establishVoiceSession(t, v, client, "camera")
	if e.PeerConnection("camera") != peer {
		t.Fatal("camera renegotiation replaced the live DTLS transport")
	}
	select {
	case <-peer.Done():
		t.Fatal("camera renegotiation closed the existing peer")
	default:
	}
}

func TestOfferCollisionPreservesOutstandingServerOffer(t *testing.T) {
	v := runtimeVoice(t)
	client := newClientPC(t)
	establishVoiceSession(t, v, client, "collision")
	peer := v.engine.PeerConnection("collision")
	serverOffer, err := peer.CreateOffer()
	if err != nil {
		t.Fatal(err)
	}
	clientOffer, err := client.CreateOffer(nil)
	if err != nil {
		t.Fatal(err)
	}
	if _, err := v.HandleOffer("collision", clientOffer.SDP, nil); !errors.Is(err, ErrOfferCollision) {
		t.Fatalf("collision = %v", err)
	}
	if peer.pc.SignalingState() != webrtc.SignalingStateHaveLocalOffer {
		t.Fatal("collision discarded server offer")
	}
	if err := client.SetRemoteDescription(webrtc.SessionDescription{Type: webrtc.SDPTypeOffer, SDP: serverOffer}); err != nil {
		t.Fatal(err)
	}
	answer, err := client.CreateAnswer(nil)
	if err != nil {
		t.Fatal(err)
	}
	if err := client.SetLocalDescription(answer); err != nil {
		t.Fatal(err)
	}
	if err := peer.HandleAnswer(answer.SDP); err != nil {
		t.Fatal(err)
	}
	establishVoiceSession(t, v, client, "collision")
	if v.engine.PeerConnection("collision") != peer {
		t.Fatal("collision replaced transport")
	}
}

func TestPartiallyAppliedReofferRequiresReconnect(t *testing.T) {
	v := runtimeVoice(t)
	client := newClientPC(t)
	establishVoiceSession(t, v, client, "broken-offer")
	offer, err := client.CreateOffer(nil)
	if err != nil {
		t.Fatal(err)
	}
	lines := strings.Split(offer.SDP, "\r\n")
	kept := lines[:0]
	for _, line := range lines {
		if !strings.HasPrefix(line, "a=ice-ufrag:") && !strings.HasPrefix(line, "a=ice-pwd:") {
			kept = append(kept, line)
		}
	}
	_, err = v.HandleOffer("broken-offer", strings.Join(kept, "\r\n"), nil)
	if !errors.Is(err, ErrPeerReset) {
		t.Fatalf("partially applied SDP error = %v, want reconnect", err)
	}
}

func TestReplacementTrackRetiresOnlySupersededClaim(t *testing.T) {
	r := NewRouter(nil)
	r.SetTrackSlots("publisher", map[string]string{"old-screen": SlotScreen, "mic": SlotMic})
	key := SlotScreen + slotSep + "f"
	old, ok := r.claimSlot("publisher", key, "old-screen")
	if !ok {
		t.Fatal("initial screen rejected")
	}
	mic, _ := r.claimSlot("publisher", SlotMic, "mic")
	if _, ok := r.claimSlot("publisher", key, "intruder"); ok {
		t.Fatal("undeclared duplicate stole the live screen")
	}
	r.SetTrackSlots("publisher", map[string]string{"new-screen": SlotScreen, "mic": SlotMic})
	next, ok := r.claimSlot("publisher", key, "new-screen")
	if !ok || r.ownsSlot("publisher", key, old) || !r.ownsSlot("publisher", SlotMic, mic) {
		t.Fatal("replacement failed to retire only the superseded reader")
	}
	r.releaseSlot("publisher", key, old)
	if !r.ownsSlot("publisher", key, next) {
		t.Fatal("old reader cleanup released the replacement")
	}
}

func (o *offerRecorder) add(sdp string) {
	o.mu.Lock()
	o.sdps = append(o.sdps, sdp)
	o.mu.Unlock()
}

func (o *offerRecorder) count() int {
	o.mu.Lock()
	defer o.mu.Unlock()
	return len(o.sdps)
}

func (o *offerRecorder) sdp(i int) string {
	o.mu.Lock()
	defer o.mu.Unlock()
	return o.sdps[i]
}

type manualRenegClock struct {
	mu     sync.Mutex
	now    time.Time
	timers []*manualRenegTimer
}

type manualRenegTimer struct {
	clock    *manualRenegClock
	due      time.Time
	callback func()
	stopped  bool
	fired    bool
}

func newManualRenegClock(now time.Time) *manualRenegClock {
	return &manualRenegClock{now: now, timers: []*manualRenegTimer{}}
}

func (c *manualRenegClock) Now() time.Time {
	c.mu.Lock()
	defer c.mu.Unlock()
	return c.now
}

func (c *manualRenegClock) AfterFunc(delay time.Duration, callback func()) renegTimer {
	c.mu.Lock()
	defer c.mu.Unlock()
	timer := &manualRenegTimer{clock: c, due: c.now.Add(delay), callback: callback}
	c.timers = append(c.timers, timer)
	return timer
}

func (c *manualRenegClock) Advance(duration time.Duration) {
	c.mu.Lock()
	c.now = c.now.Add(duration)
	callbacks := []func(){}
	for _, timer := range c.timers {
		if !timer.stopped && !timer.fired && !timer.due.After(c.now) {
			timer.fired = true
			callbacks = append(callbacks, timer.callback)
		}
	}
	c.mu.Unlock()
	for _, callback := range callbacks {
		callback()
	}
}

func (c *manualRenegClock) Pending() int {
	c.mu.Lock()
	defer c.mu.Unlock()
	count := 0
	for _, timer := range c.timers {
		if !timer.stopped && !timer.fired {
			count++
		}
	}
	return count
}

func (t *manualRenegTimer) Stop() bool {
	t.clock.mu.Lock()
	defer t.clock.mu.Unlock()
	if t.stopped || t.fired {
		return false
	}
	t.stopped = true
	return true
}

func useManualRenegClock(v *Voice, clock *manualRenegClock, debounce, rateLimit time.Duration) {
	v.renegClock = clock
	v.renegDebounce = debounce
	v.renegRateLimit = rateLimit
}

// TestRenegotiationDebounceAndRateLimit verifies a burst of membership
// changes coalesces into a single renegotiation offer, and that a follow-up
// change is delayed to respect the per-peer rate limit.
func TestRenegotiationDebounceAndRateLimit(t *testing.T) {
	const (
		debounce  = 50 * time.Millisecond
		rateLimit = 400 * time.Millisecond
	)
	e, err := New(testLogger(), nil, false)
	if err != nil {
		t.Fatalf("New: %v", err)
	}
	defer func() { _ = e.Close() }()
	r := NewRouter(nil)
	v := NewVoice(e, r, testLogger())
	clock := newManualRenegClock(time.Unix(0, 0))
	useManualRenegClock(v, clock, debounce, rateLimit)
	defer func() { _ = v.ClosePeer("c1") }() // stops pending renegotiation timers

	clientPC := newClientPC(t)
	rec := &offerRecorder{}
	v.SetOfferSender(func(clientID, offerSDP string) error {
		rec.add(offerSDP)
		// Answer immediately so the signaling state returns to stable and the
		// next offer can be created.
		if err := clientPC.SetRemoteDescription(webrtc.SessionDescription{
			Type: webrtc.SDPTypeOffer, SDP: offerSDP,
		}); err != nil {
			t.Errorf("client SetRemoteDescription(offer): %v", err)
			return nil
		}
		answer, err := clientPC.CreateAnswer(nil)
		if err != nil {
			t.Errorf("client CreateAnswer: %v", err)
			return nil
		}
		if err := clientPC.SetLocalDescription(answer); err != nil {
			t.Errorf("client SetLocalDescription: %v", err)
			return nil
		}
		return v.HandleAnswer(clientID, answer.SDP)
	})

	establishVoiceSession(t, v, clientPC, "c1")
	r.JoinChannel(1, "c1")

	// Burst of membership changes: must coalesce into exactly one offer.
	r.JoinChannel(1, "b")
	r.JoinChannel(1, "c")
	r.JoinChannel(1, "d")
	if got := clock.Pending(); got != 1 {
		t.Fatalf("pending debounce callbacks = %d, want 1", got)
	}
	clock.Advance(debounce - time.Nanosecond)
	if got := rec.count(); got != 0 {
		t.Fatalf("offers before debounce expires = %d, want 0", got)
	}
	clock.Advance(time.Nanosecond)
	if got := rec.count(); got != 1 {
		t.Fatalf("offers after debounce = %d, want 1", got)
	}

	// A change right after the first offer is rate-limited: no offer within
	// most of the rate-limit window, then exactly one more.
	r.JoinChannel(1, "e")
	clock.Advance(rateLimit - time.Nanosecond)
	if got := rec.count(); got != 1 {
		t.Fatalf("offers during rate-limit window = %d, want 1 (rate limited)", got)
	}
	clock.Advance(time.Nanosecond)
	if got := rec.count(); got != 2 {
		t.Fatalf("offers at the rate-limit boundary = %d, want 2", got)
	}

	// Settled: no further offers.
	clock.Advance(2 * debounce)
	if got := rec.count(); got != 2 {
		t.Fatalf("total offers = %d, want 2", got)
	}
}

// TestRenegotiationUnansweredTolerance verifies the server tolerates a client
// that never answers a renegotiation offer: the follow-up change is logged
// and skipped without wedging (Pion v3.3 cannot roll back a local offer), and
// once the client answers late, renegotiation resumes.
func TestRenegotiationUnansweredTolerance(t *testing.T) {
	const (
		debounce  = 50 * time.Millisecond
		rateLimit = 300 * time.Millisecond
	)
	e, err := New(testLogger(), nil, false)
	if err != nil {
		t.Fatalf("New: %v", err)
	}
	defer func() { _ = e.Close() }()
	r := NewRouter(nil)
	v := NewVoice(e, r, testLogger())
	clock := newManualRenegClock(time.Unix(0, 0))
	useManualRenegClock(v, clock, debounce, rateLimit)
	defer func() { _ = v.ClosePeer("c1") }() // stops pending renegotiation timers

	clientPC := newClientPC(t)
	rec := &offerRecorder{}
	v.SetOfferSender(func(clientID, offerSDP string) error {
		rec.add(offerSDP)
		return nil // old client: offers are recorded but never answered
	})

	establishVoiceSession(t, v, clientPC, "c1")
	r.JoinChannel(1, "c1")
	r.JoinChannel(1, "b")
	clock.Advance(debounce)
	if got := rec.count(); got != 1 {
		t.Fatalf("initial offers = %d, want 1", got)
	}

	// The client never answers; the next change is skipped (warning logged)
	// and must not produce an offer or wedge the scheduler.
	r.JoinChannel(1, "c")
	clock.Advance(rateLimit)
	if got := rec.count(); got != 1 {
		t.Fatalf("offers while previous is unanswered = %d, want 1 (skipped)", got)
	}
	// Only the unanswered-offer watchdog remains armed; the skipped change
	// waits for the answer (or for the watchdog's rollback).
	if got := clock.Pending(); got != 1 {
		t.Fatalf("pending callbacks after unanswered skip = %d, want 1 (answer watchdog)", got)
	}

	// The client answers the first offer late: renegotiation resumes.
	if err := clientPC.SetRemoteDescription(webrtc.SessionDescription{
		Type: webrtc.SDPTypeOffer, SDP: rec.sdp(0),
	}); err != nil {
		t.Fatalf("client SetRemoteDescription(offer): %v", err)
	}
	answer, err := clientPC.CreateAnswer(nil)
	if err != nil {
		t.Fatalf("client CreateAnswer: %v", err)
	}
	if err := clientPC.SetLocalDescription(answer); err != nil {
		t.Fatalf("client SetLocalDescription: %v", err)
	}
	if err := v.HandleAnswer("c1", answer.SDP); err != nil {
		t.Fatalf("HandleAnswer: %v", err)
	}

	r.JoinChannel(1, "d")
	clock.Advance(debounce)
	if got := rec.count(); got != 2 {
		t.Fatalf("offers after late answer recovery = %d, want 2", got)
	}
}

// TestCreateOfferRequiresStable verifies server-initiated offers are only
// created in the stable signaling state.
func TestCreateOfferRequiresStable(t *testing.T) {
	e, err := New(testLogger(), nil, false)
	if err != nil {
		t.Fatalf("New: %v", err)
	}
	defer func() { _ = e.Close() }()

	wrapper, err := e.NewPeerConnection("c1")
	if err != nil {
		t.Fatalf("NewPeerConnection: %v", err)
	}

	if _, err := wrapper.CreateOffer(); err != nil {
		t.Fatalf("CreateOffer in stable state: %v", err)
	}
	// The first offer is now unanswered (have-local-offer): a second one must
	// be refused.
	if _, err := wrapper.CreateOffer(); err == nil {
		t.Fatal("CreateOffer with unanswered offer: expected error, got nil")
	}
}

// BenchmarkForwardRTP measures the fan-out core: computing the subscriber
// set, resolving per-publisher tracks, and dispatching one RTP packet to
// every channel member. Writes go to real (unbound) TrackLocalStaticRTP
// tracks, so per-subscriber marshaling is excluded; the numbers represent
// pure router dispatch overhead per packet.
func BenchmarkForwardRTP(b *testing.B) {
	pkt := &rtp.Packet{
		Header: rtp.Header{
			Version:        2,
			PayloadType:    111,
			SequenceNumber: 1,
			Timestamp:      960,
			SSRC:           4242,
		},
		Payload: []byte{0xde, 0xad},
	}

	for _, n := range []int{10, 100} {
		b.Run(fmt.Sprintf("subscribers=%d", n), func(b *testing.B) {
			r := NewRouter(nil)
			r.JoinChannel(1, "pub")
			for i := 0; i < n; i++ {
				sub := fmt.Sprintf("sub%d", i)
				track, err := webrtc.NewTrackLocalStaticRTP(
					webrtc.RTPCodecCapability{MimeType: webrtc.MimeTypeOpus, ClockRate: 48000, Channels: 2},
					"pub", "noxa",
				)
				if err != nil {
					b.Fatalf("NewTrackLocalStaticRTP: %v", err)
				}
				r.mu.Lock()
				r.pubTracks[sub] = map[string]*pubTrack{"pub": {
					audio: map[string]*pubSlot{SlotMic: {track: track}},
					video: map[string]*pubSlot{},
				}}
				r.mu.Unlock()
				r.JoinChannel(1, sub)
			}

			b.ResetTimer()
			for i := 0; i < b.N; i++ {
				if sent := r.ForwardRTP("pub", SlotMic, pkt); sent != n {
					b.Fatalf("ForwardRTP sent = %d, want %d", sent, n)
				}
			}
		})
	}
}

// A track change whose offer cannot be created (here: the guard refuses it) is
// retried with backoff instead of waiting for the next track change, and a
// guard that keeps refusing is asked a bounded number of times.
func TestParkedRenegotiationRetries(t *testing.T) {
	const (
		debounce  = 50 * time.Millisecond
		rateLimit = 400 * time.Millisecond
	)
	e, err := New(testLogger(), nil, false)
	if err != nil {
		t.Fatalf("New: %v", err)
	}
	defer func() { _ = e.Close() }()
	r := NewRouter(nil)
	v := NewVoice(e, r, testLogger())
	clock := newManualRenegClock(time.Unix(0, 0))
	useManualRenegClock(v, clock, debounce, rateLimit)
	defer func() { _ = v.ClosePeer("c1") }()

	clientPC := newClientPC(t)
	rec := &offerRecorder{}
	v.SetOfferSender(func(_, offerSDP string) error { rec.add(offerSDP); return nil })
	refuse, asked := 1, 0
	v.SetOfferGuard(func(_ string, send func() error) error {
		asked++
		if asked <= refuse {
			return errors.New("refused")
		}
		return send()
	})
	establishVoiceSession(t, v, clientPC, "c1")
	r.JoinChannel(1, "c1")
	r.JoinChannel(1, "b")
	clock.Advance(debounce)
	if asked != 1 || rec.count() != 0 {
		t.Fatalf("after the refusal: asked %d, offers %d, want 1 and 0", asked, rec.count())
	}
	clock.Advance(rateLimit) // the retry timer
	clock.Advance(debounce)  // the offer it schedules
	if rec.count() != 1 {
		t.Fatalf("offers after the retry = %d, want 1", rec.count())
	}

	// A guard that never lets the offer through is not asked forever.
	if err := v.ClosePeer("c1"); err != nil {
		t.Fatal(err)
	}
	clientPC = newClientPC(t)
	refuse, asked = 1000, 0
	establishVoiceSession(t, v, clientPC, "c1")
	r.JoinChannel(1, "c1")
	r.JoinChannel(1, "d")
	for range 200 {
		clock.Advance(rateLimit)
	}
	if asked < 2 || asked > 1+renegParkedRetries {
		t.Fatalf("a refusing guard was asked %d times, want 2..%d", asked, 1+renegParkedRetries)
	}
}
