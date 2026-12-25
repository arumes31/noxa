package webrtc

import (
	"fmt"
	"sync"
	"testing"
	"time"
)

// Every scenario asserts only that each watching viewer eventually renders:
// a keyframe after the step, then frames that keep arriving. No wall-clock
// quality thresholds, so the suite is meaningful on a loaded runner.
const deliveryTimeout = 15 * time.Second

func (v *chaosViewer) renders(since time.Time) bool {
	v.mu.Lock()
	defer v.mu.Unlock()
	if v.keyAt.IsZero() || v.keyAt.Before(since) { // no keyframe yet is not a picture
		return false
	}
	for _, stats := range v.all {
		if time.Since(stats.lastFrameAt) < 700*time.Millisecond && stats.lastFrameAt.After(v.keyAt) {
			return true
		}
	}
	return false
}

func (e *chaosEnv) expectRenders(label string, since time.Time, ids ...string) {
	e.t.Helper()
	for _, id := range ids {
		client := e.clientPC(id)
		if client == nil {
			e.errorf("%s: viewer %s is gone", label, id)
			continue
		}
		viewer := client.viewer
		if !e.waitFor(deliveryTimeout, func() bool { return viewer.renders(since) }) {
			viewer.mu.Lock()
			packets, frames := 0, 0
			for _, stats := range viewer.all {
				packets, frames = packets+stats.packets, frames+stats.frames
			}
			e.errorf("%s: viewer %s got no picture within %v (tracks=%d packets=%d frames=%d keyframe=%v plis=%d)", label, id, deliveryTimeout,
				len(viewer.all), packets, frames, !viewer.keyAt.Before(since), viewer.plis)
			viewer.mu.Unlock()
		}
	}
}

func (e *chaosEnv) setWatch(viewer *chaosViewer, active bool) {
	codecs, level := []string{"h264", "vp8"}, uint8(0)
	if viewer.hevc {
		codecs, level = []string{"h265", "h264", "vp8"}, chaosHEVCLevel
	}
	for _, publication := range e.router.VideoPublications(viewer.id) {
		if publication.PublisherID == chaosPublisherID && publication.Slot == SlotScreen {
			_, _ = e.router.WatchVideoWithFormats(viewer.id, chaosPublisherID, SlotScreen, publication.Generation, publication.WatchRevision+1, e.router.VideoWatchSession(viewer.id), active, codecs, level)
		}
	}
}

func TestVideoViewerDelivery(t *testing.T) {
	if testing.Short() {
		t.Skip("real-transport scenarios")
	}
	run := func(name string, scenario func(e *chaosEnv)) {
		t.Run(name, func(t *testing.T) {
			env := newChaosEnv(t)
			env.startPLI = true
			defer env.teardown()
			scenario(env)
		})
	}

	run("simultaneous joins", func(e *chaosEnv) {
		e.startPublisher(1)
		start := time.Now()
		var wg sync.WaitGroup
		ids := make([]string, 6)
		for i := range ids {
			ids[i] = fmt.Sprintf("v%d", i)
			wg.Add(1)
			go func(id string) { defer wg.Done(); e.joinViewer(id, true) }(ids[i])
		}
		wg.Wait()
		e.expectRenders("simultaneous joins", start, ids...)
	})

	run("join while others watch", func(e *chaosEnv) {
		e.startPublisher(1)
		start := time.Now()
		e.joinViewer("v0", true)
		e.joinViewer("v1", true)
		e.expectRenders("first viewers", start, "v0", "v1")
		for i := 2; i < 6; i++ {
			id, at := fmt.Sprintf("v%d", i), time.Now()
			e.joinViewer(id, true)
			e.expectRenders("late join", at, id)
		}
		e.expectRenders("earlier viewers after joins", start, "v0", "v1")
	})

	run("watch stop watch", func(e *chaosEnv) {
		e.startPublisher(1)
		viewer := e.joinViewer("v0", true)
		e.joinViewer("v1", true)
		e.expectRenders("initial", time.Time{}, "v0", "v1")
		for round := range 6 {
			e.setWatch(viewer, false)
			time.Sleep(time.Duration(round*40) * time.Millisecond)
			at := time.Now()
			e.setWatch(viewer, true)
			e.expectRenders(fmt.Sprintf("re-watch %d", round), at, "v0")
		}
		e.expectRenders("bystander", time.Now().Add(-deliveryTimeout), "v1")
	})

	run("viewer reconnects with the same id", func(e *chaosEnv) {
		e.startPublisher(1)
		e.joinViewer("v0", true)
		e.joinViewer("v1", true)
		e.expectRenders("initial", time.Time{}, "v0", "v1")
		for round := range 4 {
			e.leaveViewer("v0")
			at := time.Now()
			e.joinViewer("v0", true)
			e.expectRenders(fmt.Sprintf("reconnect %d", round), at, "v0")
		}
	})

	run("watch long after joining", func(e *chaosEnv) {
		e.startPublisher(1)
		e.joinViewer("v0", true)
		viewer := e.joinViewer("v1", true)
		e.setWatch(viewer, false)
		time.Sleep(3 * time.Second)
		at := time.Now()
		e.setWatch(viewer, true)
		e.expectRenders("late watch", at, "v1")
	})

	run("viewer present before the stream starts", func(e *chaosEnv) {
		e.joinViewer("v0", true) // nothing to watch yet
		e.joinViewer("v1", false)
		e.startPublisher(1)
		at := time.Now()
		for _, id := range []string{"v0", "v1"} {
			e.watch(e.clientPC(id).viewer)
			e.voice.RefreshSubscriber(id)
		}
		e.expectRenders("watch after publish", at, "v0", "v1")
	})

	run("idle source, viewer joins", func(e *chaosEnv) {
		pub := e.startPublisher(1)
		e.joinViewer("v0", true)
		e.expectRenders("initial", time.Time{}, "v0")
		pub.onDemand.Store(true) // static screen: frames only when asked
		time.Sleep(1500 * time.Millisecond)
		at := time.Now()
		e.joinViewer("v1", true)
		e.expectRenders("join on idle source", at, "v1")
	})

	run("idle source, first keyframe request lost", func(e *chaosEnv) {
		pub := e.startPublisher(1)
		e.joinViewer("v0", true)
		e.expectRenders("initial", time.Time{}, "v0")
		pub.onDemand.Store(true)
		time.Sleep(1500 * time.Millisecond)
		pub.dropPLIs.Store(1)
		at := time.Now()
		e.joinViewer("v1", true)
		e.expectRenders("join on idle source with a lost request", at, "v1")
	})

	run("idle source, every keyframe request lost", func(e *chaosEnv) {
		pub := e.startPublisher(1)
		e.joinViewer("v0", true)
		e.expectRenders("initial", time.Time{}, "v0")
		pub.onDemand.Store(true)
		time.Sleep(1500 * time.Millisecond)
		pub.dropPLIs.Store(1000)
		before := pub.plis.Load()
		viewer := e.joinViewer("v1", true)
		time.Sleep(20 * time.Second) // past the last retry (1+2+4+8 s)
		if asked := pub.plis.Load() - before; asked < 2 || asked > watchStartupTries {
			e.errorf("a viewer that cannot start asked the publisher %d times, want 2..%d", asked, watchStartupTries)
		}
		// The client's automatic repairs of the same watch get one request each, not a new budget.
		for range 3 {
			e.setWatch(viewer, true)
			time.Sleep(4 * time.Second)
		}
		if asked := pub.plis.Load() - before; asked > watchStartupTries+3 {
			e.errorf("three repairs of a stuck watch raised the requests to %d, want at most %d", asked, watchStartupTries+3)
		}
	})

	run("viewer downlink outage at join", func(e *chaosEnv) {
		e.startPublisher(1)
		e.joinViewer("v0", true)
		at := time.Now()
		viewer := e.joinViewer("v1", true)
		viewer.link.setBlackout(true)
		time.Sleep(3 * time.Second)
		viewer.link.setBlackout(false)
		e.expectRenders("after outage", time.Now(), "v1")
		e.expectRenders("bystander", at, "v0")
	})

	run("mixed codecs join and leave", func(e *chaosEnv) {
		e.startPublisher(1)
		e.joinViewer("v0", true)
		e.joinViewer("v1", true)
		e.expectRenders("hevc viewers", time.Time{}, "v0", "v1")
		at := time.Now()
		e.joinViewer("legacy", false)
		e.expectRenders("h264 viewer joined", at, "legacy", "v0", "v1")
		e.leaveViewer("legacy")
		at = time.Now()
		e.expectGeneration("back to hevc", deliveryTimeout)
		e.expectRenders("after h264 viewer left", at, "v0", "v1")
	})
}
