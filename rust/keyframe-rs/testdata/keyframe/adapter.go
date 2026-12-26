// Package keyframe is the rust-anything adapter for internal/mediacc/keyframe.
// The bridge carries no methods, no time.Time and no time.Duration, so one
// call is one life of a FeedbackGate: the list of its Allow calls, with the
// time as time.Unix(NowSec, NowNsec), so that every time.Time without a
// monotonic clock reading can be given, Go's zero time too, and the backlog
// as nanoseconds. It converts types and does nothing else.
package keyframe

import (
	"time"

	"noxa/internal/mediacc/keyframe"
)

// Step is one call of FeedbackGate.Allow.
type Step struct {
	NowSec  int64
	NowNsec int64
	Backlog int64
}

// Result is what Allow returned and what Deferred returned after it.
type Result struct {
	Allowed  bool
	Deferred uint64
}

// Life is what a FeedbackGate answered: Deferred before the first call, then
// one Result per Step.
type Life struct {
	Initial uint64
	Steps   []Result
}

// FeedbackGate runs steps on the zero value of keyframe.FeedbackGate.
func FeedbackGate(steps []Step) Life {
	var g keyframe.FeedbackGate
	life := Life{Initial: g.Deferred(), Steps: make([]Result, 0, len(steps))}
	for _, s := range steps {
		allowed := g.Allow(time.Unix(s.NowSec, s.NowNsec), time.Duration(s.Backlog))
		life.Steps = append(life.Steps, Result{Allowed: allowed, Deferred: g.Deferred()})
	}
	return life
}

// BacklogLimit is keyframe.BacklogLimit in nanoseconds.
func BacklogLimit() int64 { return int64(keyframe.BacklogLimit) }

// MinBackloggedInterval is keyframe.MinBackloggedInterval in nanoseconds.
func MinBackloggedInterval() int64 { return int64(keyframe.MinBackloggedInterval) }

// MaxBackloggedInterval is keyframe.MaxBackloggedInterval in nanoseconds.
func MaxBackloggedInterval() int64 { return int64(keyframe.MaxBackloggedInterval) }
