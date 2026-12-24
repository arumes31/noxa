// SPDX-FileCopyrightText: 2026 The Pion community <https://pion.ly>
// SPDX-License-Identifier: MIT

package gcc

import (
	"math"
	"sync"
	"time"
)

const (
	decreaseEMAAlpha = 0.95
	beta             = 0.85
)

type rateController struct {
	now                  now
	initialTargetBitrate int
	minBitrate           int
	maxBitrate           int

	dsWriter func(DelayStats)

	lock               sync.Mutex
	generation         uint64
	init               bool
	delayStats         DelayStats
	target             int
	pacedBitrate       int
	lastUpdate         time.Time
	lastDecrease       time.Time
	lastOveruse        time.Time
	lastFloorRaise     time.Time
	floorHoldoff       time.Duration
	lossLimitedOveruse time.Time
	lastState          state
	latestRTT          time.Duration
	latestReceivedRate int
	deliveryRatio      float64
	latestDecreaseRate *exponentialMovingAverage
}

type exponentialMovingAverage struct {
	average      float64
	variance     float64
	stdDeviation float64
}

func (a *exponentialMovingAverage) update(value float64) {
	if a.average == 0.0 {
		a.average = value
	} else {
		x := value - a.average
		a.average += decreaseEMAAlpha * x
		a.variance = (1 - decreaseEMAAlpha) * (a.variance + decreaseEMAAlpha*x*x)
		a.stdDeviation = math.Sqrt(a.variance)
	}
}

func newRateController(
	now now, initialTargetBitrate, minBitrate, maxBitrate int, dsw func(DelayStats),
) *rateController {
	return &rateController{
		now:                  now,
		initialTargetBitrate: initialTargetBitrate,
		minBitrate:           minBitrate,
		maxBitrate:           maxBitrate,
		dsWriter:             dsw,
		init:                 false,
		delayStats:           DelayStats{},
		target:               initialTargetBitrate,
		pacedBitrate:         initialTargetBitrate,
		lastUpdate:           time.Time{},
		lastState:            stateIncrease,
		latestRTT:            0,
		latestReceivedRate:   0,
		latestDecreaseRate:   &exponentialMovingAverage{},
	}
}

func (c *rateController) onReceivedRate(rate int) {
	c.lock.Lock()
	defer c.lock.Unlock()
	c.latestReceivedRate = rate
}

func (c *rateController) onDeliveryRatio(ratio float64) {
	c.lock.Lock()
	defer c.lock.Unlock()
	c.deliveryRatio = ratio
}

func (c *rateController) updateRTT(rtt time.Duration) {
	c.lock.Lock()
	defer c.lock.Unlock()
	c.latestRTT = rtt
}

func (c *rateController) onDelayStats(ds DelayStats) {
	c.lock.Lock()
	now := c.now()
	if ds.Usage != usageOver {
		c.lossLimitedOveruse = time.Time{}
	} else {
		c.lastOveruse = now
	}

	if !c.init {
		c.delayStats = ds
		c.delayStats.State = stateIncrease
		c.init = true
		c.lock.Unlock()

		return
	}
	nextState := c.delayStats.State.transition(ds.Usage)
	c.delayStats = ds
	c.delayStats.State = nextState

	if c.delayStats.State == stateHold {
		c.lock.Unlock()
		return
	}

	var next DelayStats

	switch c.delayStats.State {
	case stateHold:
		// should never occur due to check above, but makes the linter happy
	case stateIncrease:
		c.target = clampInt(c.increase(now), c.minBitrate, c.maxBitrate)
		floor := c.usageFloor(now)
		if floor > c.target {
			c.target = clampInt(floor, c.minBitrate, c.maxBitrate)
			c.lastUpdate, c.lastFloorRaise = now, now
		}
		next = DelayStats{
			usageFloor:       floor,
			Measurement:      c.delayStats.Measurement,
			Estimate:         c.delayStats.Estimate,
			Threshold:        c.delayStats.Threshold,
			LastReceiveDelta: c.delayStats.LastReceiveDelta,
			Usage:            c.delayStats.Usage,
			State:            c.delayStats.State,
			TargetBitrate:    c.target,
		}

	case stateDecrease:
		c.target = clampInt(c.decrease(), c.minBitrate, c.maxBitrate)
		next = DelayStats{
			Measurement:      c.delayStats.Measurement,
			Estimate:         c.delayStats.Estimate,
			Threshold:        c.delayStats.Threshold,
			LastReceiveDelta: c.delayStats.LastReceiveDelta,
			Usage:            c.delayStats.Usage,
			State:            c.delayStats.State,
			TargetBitrate:    c.target,
		}
	}
	next.generation = c.generation

	c.lock.Unlock()

	c.dsWriter(next)
}

// Probe transitions serialize with every delay decision, and callbacks run only
// after releasing this lock. The generation invalidates already queued decisions.
func (c *rateController) seedVideoProbe(rate int) uint64 {
	c.lock.Lock()
	defer c.lock.Unlock()
	c.generation++
	c.target = clampInt(rate, c.minBitrate, c.maxBitrate)
	c.pacedBitrate = c.target
	c.lastUpdate = c.now()
	return c.generation
}

const (
	// The delivered rate is proven capacity only if the path kept pace with
	// the sender over the measurement window (send span / receive span).
	// Jitter at the window edges stays well inside this margin at 500 ms.
	usageFloorMinDeliveryRatio = 0.93
	// A decrease this soon after a floor raise means the raise overshot.
	usageFloorOvershootWindow = 3 * time.Second
	usageFloorMaxHoldoff      = 16 * time.Second
	// After this long without any decrease the path is trusted again.
	usageFloorBackoffReset = 30 * time.Second
)

// usageFloorHoldoff is the clean period after the last overuse or decrease
// before delivered throughput may again bound the estimate from below. It
// backs off exponentially while floor raises keep ending in congestion (a
// receiver whose path cannot carry the full stream), so the floor cannot keep
// the pacer above a persistently constrained path.
func (c *rateController) usageFloorHoldoff() time.Duration {
	return max(clampDuration(2*c.latestRTT, time.Second, 2*time.Second), c.floorHoldoff)
}

// usageFloor returns the throughput the receiver has just been delivered when
// the path has been free of delay overuse and backoff for a full hold-off,
// otherwise 0. Bandwidth that was actually carried without queue growth is
// proven capacity: the estimate must not sit below it. This makes recovery
// after transient congestion (and after a spurious jitter-induced decrease)
// follow the real delivered rate instead of a slow AIMD ramp, without any
// probing traffic: when the relay's pacer is backlogged it already offers up
// to its pacing gain over the target, so delivered throughput can rise only
// as far as the path really carries it. Loss is handled by the loss
// controller, whose estimate still bounds the final target.
func (c *rateController) usageFloor(now time.Time) int {
	if c.latestReceivedRate <= 0 || c.deliveryRatio < usageFloorMinDeliveryRatio {
		return 0
	}
	if c.floorHoldoff > 0 && !c.lastDecrease.IsZero() && now.Sub(c.lastDecrease) > usageFloorBackoffReset {
		c.floorHoldoff = 0
	}
	holdoff := c.usageFloorHoldoff()
	if !c.lastDecrease.IsZero() && now.Sub(c.lastDecrease) < holdoff {
		return 0
	}
	if !c.lastOveruse.IsZero() && now.Sub(c.lastOveruse) < holdoff {
		return 0
	}

	return c.latestReceivedRate
}

func (c *rateController) increase(now time.Time) int {
	if c.latestDecreaseRate.average > 0 &&
		float64(c.latestReceivedRate) > c.latestDecreaseRate.average-3*c.latestDecreaseRate.stdDeviation &&
		float64(c.latestReceivedRate) < c.latestDecreaseRate.average+3*c.latestDecreaseRate.stdDeviation {
		bitsPerFrame := float64(c.target) / 30.0
		packetsPerFrame := math.Ceil(bitsPerFrame / (1200 * 8))
		expectedPacketSizeBits := bitsPerFrame / packetsPerFrame

		responseTime := max(time.Millisecond, 100*time.Millisecond+c.latestRTT)
		alpha := 0.5 * math.Min(float64(now.Sub(c.lastUpdate).Milliseconds())/float64(responseTime.Milliseconds()), 1.0)
		increase := int(math.Max(1000.0, alpha*expectedPacketSizeBits))
		c.lastUpdate = now

		// Sparse/application-limited input may lower the throughput cap, but
		// increase must not turn that into evidence of congestion. AIMD only
		// reduces the estimate in its explicit decrease state.
		return max(c.target, int(math.Min(float64(c.target+increase), 1.5*float64(c.latestReceivedRate))))
	}
	eta := math.Pow(1.08, math.Min(float64(now.Sub(c.lastUpdate).Milliseconds())/1000, 1.0))
	c.lastUpdate = now

	rate := int(eta * float64(c.target))

	// maximum increase to 1.5 * received rate
	received := int(1.5 * float64(c.latestReceivedRate))
	return max(c.target, min(rate, received))
}

func (c *rateController) decrease() int {
	now := c.now()
	// Loss control may already have reduced pacing below the throughput in
	// this delayed report. Allow one feedback RTT for that reduction to
	// arrive, but never let a held loss estimate mask continuing queue growth.
	if c.pacedBitrate < c.target && float64(c.pacedBitrate) <= beta*float64(c.latestReceivedRate) {
		if c.lossLimitedOveruse.IsZero() {
			c.lossLimitedOveruse = now
		}
		if now.Sub(c.lossLimitedOveruse) < clampDuration(c.latestRTT, 200*time.Millisecond, time.Second) {
			return c.target
		}
	}
	// Let a changed pacing rate reach the receiver before responding again.
	// A sparse report is not a measurement of the path's maximum capacity.
	if !c.lastDecrease.IsZero() && now.Sub(c.lastDecrease) < clampDuration(c.latestRTT, 200*time.Millisecond, time.Second) {
		return c.target
	}
	target := int(beta * float64(min(c.target, c.pacedBitrate)))
	c.latestDecreaseRate.update(float64(c.latestReceivedRate))
	if !c.lastFloorRaise.IsZero() && now.Sub(c.lastFloorRaise) < usageFloorOvershootWindow {
		c.floorHoldoff = min(2*c.usageFloorHoldoff(), usageFloorMaxHoldoff)
		c.lastFloorRaise = time.Time{}
	}
	c.lastUpdate, c.lastDecrease = now, now

	return min(c.target, target)
}

// Anchor a decrease to the effective rate without erasing accumulated AIMD
// recovery while the loss controller holds its estimate between updates.
func (c *rateController) setPacedBitrate(rate int) {
	c.lock.Lock()
	defer c.lock.Unlock()
	c.pacedBitrate = rate
}
