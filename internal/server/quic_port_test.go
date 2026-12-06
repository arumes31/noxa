package server

import (
	"testing"

	"noxa/internal/config"
)

func TestQUICStepsAsideForASharedUDPPort(t *testing.T) {
	for _, tc := range []struct {
		name string
		cfg  config.Config
		want bool
	}{
		{"defaults", config.Config{TCPAddr: ":12333", UDPAddr: ":12334"}, false},
		{"probe port", config.Config{TCPAddr: ":12333", UDPAddr: "0.0.0.0:12333"}, true},
		{"webrtc port", config.Config{TCPAddr: ":12333", WebRTC: config.WebRTCConfig{UDPAddr: ":12333"}}, true},
		{"own quic addr", config.Config{TCPAddr: ":12333", QUICAddr: ":12400", UDPAddr: ":12333"}, false},
	} {
		s := &TCPServer{cfg: &tc.cfg}
		if got := s.quicPortShared(); got != tc.want {
			t.Errorf("%s: quicPortShared = %v, want %v", tc.name, got, tc.want)
		}
	}
}
