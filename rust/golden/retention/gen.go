//go:build ignore

// Drives internal/retention and prints what happens, one event per line
// with tabs between the fields. rust/tools/golden.sh compares the output
// with golden.txt next to this file, and the tests of noxa-retention run
// the same scenarios and must see the same events.
//
//	scenario  run   task  deadline 10s
//	scenario  warn  message  dataset=task  error=text
//	scenario  end
//
// "deadline 10s" says the context of the run ends between 9 and 10 seconds
// from its start. The package takes the time and its ticker from the
// runtime, so only the round at startup is reached: the next one would
// come after five minutes.
//
// Run from the repository root: go run rust/golden/retention/gen.go
package main

import (
	"context"
	"errors"
	"fmt"
	"strings"
	"sync"
	"time"

	"go.uber.org/zap"
	"go.uber.org/zap/zapcore"
	"go.uber.org/zap/zaptest/observer"

	"noxa/internal/retention"
)

type scenario struct {
	name   string
	mu     sync.Mutex
	events []string
}

func (s *scenario) event(fields ...string) {
	s.mu.Lock()
	defer s.mu.Unlock()
	s.events = append(s.events, s.name+"\t"+strings.Join(fields, "\t"))
}

// task records its run and then does what `then` says.
func (s *scenario) task(name string, then func(context.Context) error) retention.Task {
	return retention.Task{Name: name, Run: func(ctx context.Context, now time.Time) error {
		if now.Location() != time.UTC || time.Since(now) > time.Minute || time.Since(now) < 0 {
			panic("the time of a run is not now in UTC")
		}
		deadline, ok := ctx.Deadline()
		left := time.Until(deadline)
		if !ok || left <= 9*time.Second || left > 10*time.Second {
			panic("the context of a run does not end within 10 seconds")
		}
		s.event("run", name, "deadline 10s")
		return then(ctx)
	}}
}

// play starts the worker, lets `during` say when to stop it, and prints
// the events with what was logged.
func play(name string, parent context.Context, during func(), tasks func(s *scenario) []retention.Task) {
	s := &scenario{name: name}
	core, logs := observer.New(zapcore.DebugLevel)
	stop := retention.Start(parent, zap.New(core), tasks(s)...)
	during()
	stop()
	stop()
	// The log is written by the worker, which stop joined.
	logged := logs.All()
	at := 0
	for _, event := range s.events {
		fmt.Println(event)
		// A warning belongs after the run it is about.
		fields := strings.Split(event, "\t")
		if at < len(logged) && logged[at].ContextMap()["dataset"] == fields[2] {
			entry := logged[at]
			if entry.Level != zapcore.WarnLevel || len(entry.Context) != 2 {
				panic("a failed run is not logged as a warning with two fields")
			}
			fmt.Printf("%s\twarn\t%s\tdataset=%s\terror=%s\n", name, entry.Message, entry.ContextMap()["dataset"], entry.ContextMap()["error"])
			at++
		}
	}
	if at != len(logged) {
		panic("a warning without its run")
	}
	fmt.Printf("%s\tend\n", name)
}

func main() {
	ok := func(context.Context) error { return nil }
	unavailable := func(context.Context) error { return errors.New("unavailable") }
	background := context.Background()

	// Every task runs once at startup, in order; a failure is logged and
	// does not stop the others.
	reached := make(chan struct{})
	play("startup", background, func() { <-reached; time.Sleep(50 * time.Millisecond) }, func(s *scenario) []retention.Task {
		return []retention.Task{
			s.task("first", ok),
			s.task("failure", unavailable),
			s.task("second failure", func(context.Context) error { return errors.New("") }),
			s.task("last", func(context.Context) error { close(reached); return nil }),
		}
	})

	// Stop waits for the running task, whose error is not logged, and the
	// tasks after it do not run.
	entered := make(chan struct{})
	play("stop during a task", background, func() { <-entered }, func(s *scenario) []retention.Task {
		return []retention.Task{
			s.task("failure", unavailable),
			s.task("pending", func(ctx context.Context) error {
				close(entered)
				<-ctx.Done()
				s.event("run", "pending is over", "deadline 10s")
				return ctx.Err()
			}),
			s.task("must not run", ok),
		}
	})

	// A parent that is over before the start runs nothing.
	canceled, cancel := context.WithCancel(background)
	cancel()
	play("canceled parent", canceled, func() {}, func(s *scenario) []retention.Task {
		return []retention.Task{s.task("must not run", ok)}
	})

	// The parent ends during a task: its error is not logged.
	parent, end := context.WithCancel(background)
	ended := make(chan struct{})
	play("parent ends during a task", parent, func() { <-ended }, func(s *scenario) []retention.Task {
		return []retention.Task{
			s.task("ends the parent", func(context.Context) error { end(); close(ended); return errors.New("unavailable") }),
			s.task("must not run", ok),
		}
	})

	// No tasks: the worker waits and stops.
	play("no tasks", background, func() {}, func(*scenario) []retention.Task { return nil })
}
