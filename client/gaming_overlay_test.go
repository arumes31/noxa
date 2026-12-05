package main

import (
	"strings"
	"testing"
	"time"
)

func TestGamingOverlaySnapshotBoundsAndPrivacy(t *testing.T) {
	s := GamingOverlaySnapshot{Active: true, Title: "call\x00\r\ninjected", Status: "Muted", Notification: strings.Repeat("x", 400), Position: "invalid"}
	for range 30 {
		s.Speakers = append(s.Speakers, GamingOverlaySpeaker{Name: strings.Repeat("a", 120), Speaking: true})
	}
	got := normalizeGamingOverlay(s)
	if len(got.Speakers) != 8 || len([]rune(got.Notification)) > 140 || strings.ContainsAny(got.Title, "\x00\r\n") || got.Position != "center-left" {
		t.Fatalf("unbounded overlay: %+v", got)
	}
	if len([]rune(got.Speakers[0].Name)) > 48 {
		t.Fatal("speaker name not bounded")
	}
	s.Active = false
	got = normalizeGamingOverlay(s)
	if got.Title != "" || len(got.Speakers) != 0 || got.Notification != "" {
		t.Fatal("inactive overlay retains private content")
	}
}

func TestGamingOverlayGrowsAroundLeftMidpoint(t *testing.T) {
	for _, height := range []int32{1080, 1440, 2160} {
		monitor := GamingOverlayMonitor{workWidth: 1920, workHeight: height, workLeft: -1920, workTop: 30}
		s := GamingOverlaySnapshot{Active: true}
		var previousTop, previousBottom int32
		for people := 1; people <= 8; people++ {
			s.Speakers = append(s.Speakers, GamingOverlaySpeaker{Name: "Speaker", Speaking: true})
			x, y, _, h := gamingOverlayPlacement(s, monitor)
			if x != -1904 || y+h/2 != 30+height*45/100 {
				t.Fatalf("lost left midpoint with %d speakers: %d,%d height %d", people, x, y, h)
			}
			if people > 1 && (y >= previousTop || y+h <= previousBottom) {
				t.Fatal("overlay did not grow in both directions")
			}
			previousTop, previousBottom = y, y+h
		}
	}
}

func TestGamingOverlayDefaultsAndSilentState(t *testing.T) {
	if !DefaultSettings().GamingOverlay || DefaultSettings().GamingOverlayPosition != "center-left" {
		t.Fatal("overlay must default to the left")
	}
	if !DefaultSettings().GamingOverlayOnlySpeaking || DefaultSettings().GamingOverlayChatPeek || DefaultSettings().GamingOverlayAutoHide {
		t.Fatal("behaviour defaults must keep the speakers-only overlay without peek or auto-hide")
	}
	got := overlayPresentation(GamingOverlaySnapshot{Active: true, Speakers: []GamingOverlaySpeaker{{Name: "Quiet"}, {Name: "Muted", Speaking: true, Muted: true}}}, DefaultSettings())
	for _, speaker := range got.Speakers {
		if speaker.Speaking {
			t.Fatalf("muted or quiet member marked speaking: %+v", got)
		}
	}
	var presence overlayPresence
	if scene := presence.scene(got, time.Now()); scene.visible() || len(scene.snapshot.Speakers) != 0 {
		t.Fatalf("silent overlay should be hidden: %+v", scene)
	}
}

func TestGamingOverlayAnimationUsesIndependentSavedPreference(t *testing.T) {
	s := GamingOverlaySnapshot{Active: true, Speakers: []GamingOverlaySpeaker{{Name: "Alice", Speaking: true}}}
	settings := DefaultSettings()
	if !overlayPresentation(s, settings).Animate {
		t.Fatal("overlay must animate by default, independently of system motion settings")
	}
	settings.GamingOverlayAnimate = false
	s.Animate = true // The frontend cannot override the saved native preference.
	if overlayPresentation(s, settings).Animate {
		t.Fatal("ignored the overlay's disabled animation preference")
	}
}

func TestGamingOverlayMonitorPlacementAndBounds(t *testing.T) {
	monitors := []GamingOverlayMonitor{
		{ID: "primary", Primary: true, Width: 1920, Height: 1080, workWidth: 1920, workHeight: 1040},
		{ID: "left", Width: 1280, Height: 720, workLeft: -1280, workWidth: 1280, workHeight: 680},
	}
	s := normalizeGamingOverlay(GamingOverlaySnapshot{Active: true, Monitor: "left", Position: "custom", X: 100, Y: 100, Scale: 200, Opacity: 1, Speakers: []GamingOverlaySpeaker{{Name: "Alice", Speaking: true}}})
	area := selectOverlayMonitor(monitors, s.Monitor)
	x, y, width, height := gamingOverlayPlacement(s, area)
	if x < -1280 || y < 0 || x+width > 0 || y+height > 680 || width != 416 || s.Opacity != 20 {
		t.Fatalf("overlay outside selected monitor: %d,%d %dx%d %+v", x, y, width, height, s)
	}
	if got := selectOverlayMonitor(monitors, "unplugged"); got.ID != "primary" {
		t.Fatalf("unplugged monitor did not fall back: %+v", got)
	}
	s.Scale = 900
	s.X = -10
	s.Y = 200
	s.Opacity = 500
	s = normalizeGamingOverlay(s)
	if s.Scale != 200 || s.X != 0 || s.Y != 100 || s.Opacity != 100 {
		t.Fatalf("unbounded presentation: %+v", s)
	}
}

func TestOverlayMonitorPlanForExclusiveFullscreen(t *testing.T) {
	primary := GamingOverlayMonitor{ID: "primary", Primary: true}
	left := GamingOverlayMonitor{ID: "left"}
	right := GamingOverlayMonitor{ID: "right"}
	for _, c := range []struct {
		name     string
		monitors []GamingOverlayMonitor
		selected GamingOverlayMonitor
		covered  string
		hinted   bool
		want     string
		hint     bool
	}{
		{"no exclusive fullscreen", []GamingOverlayMonitor{primary, left}, primary, "", false, "primary", false},
		{"game on another monitor", []GamingOverlayMonitor{primary, left}, primary, "left", false, "primary", false},
		{"game on the overlay's monitor: move", []GamingOverlayMonitor{primary, left}, primary, "primary", false, "left", false},
		{"game on a secondary overlay monitor: move to the primary", []GamingOverlayMonitor{left, right, primary}, left, "left", false, "primary", false},
		{"game on the primary: first other monitor", []GamingOverlayMonitor{primary, left, right}, primary, "primary", false, "left", false},
		{"moving never hints", []GamingOverlayMonitor{primary, left}, primary, "primary", true, "left", false},
		{"game ended: back to the overlay's monitor", []GamingOverlayMonitor{primary, left}, left, "", true, "left", false},
		{"single monitor: stay and hint", []GamingOverlayMonitor{primary}, primary, "primary", false, "primary", true},
		{"single monitor: hint only once", []GamingOverlayMonitor{primary}, primary, "primary", true, "primary", false},
		{"single monitor without a game", []GamingOverlayMonitor{primary}, primary, "", false, "primary", false},
		{"unknown covered monitor", []GamingOverlayMonitor{primary}, primary, "gone", false, "primary", false},
		{"no monitors listed", nil, GamingOverlayMonitor{}, "", false, "", false},
	} {
		target, hint := overlayMonitorPlan(c.monitors, c.selected, c.covered, c.hinted)
		if target.ID != c.want || hint != c.hint {
			t.Errorf("%s: got monitor %q hint %v, want %q hint %v", c.name, target.ID, hint, c.want, c.hint)
		}
	}
}

func TestGamingOverlaySpeakersOnlyFiltersBeforeDisplayLimit(t *testing.T) {
	s := GamingOverlaySnapshot{Active: true}
	for range 12 {
		s.Speakers = append(s.Speakers, GamingOverlaySpeaker{Name: "Quiet"})
	}
	s.Speakers = append(s.Speakers, GamingOverlaySpeaker{Name: "Talking", Speaking: true})
	settings := DefaultSettings()
	got := overlayPresentation(s, settings)
	if len(got.Speakers) != 8 || got.Speakers[7].Name != "Talking" || len(s.Speakers) != 13 {
		t.Fatalf("display limit dropped the speaker or mutated input: %+v", got)
	}
	var presence overlayPresence
	scene := presence.scene(got, time.Now())
	if len(scene.snapshot.Speakers) != 1 || scene.snapshot.Speakers[0].Name != "Talking" {
		t.Fatalf("speakers-only scene retained quiet members: %+v", scene.snapshot.Speakers)
	}
}
