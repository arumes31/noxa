package main

import (
	"testing"

	"noxa/internal/netproto"
)

type redactSink struct{ emitted []frameSummary }

func (s *redactSink) Emit(name string, payload any) {
	if name == "debug_frame" {
		s.emitted = append(s.emitted, payload.(frameSummary))
	}
}

func TestTeeFrameIfEnabledRedactsSensitiveFrames(t *testing.T) {
	sink := &redactSink{}
	m := &connManager{sink: sink}
	sensitive := []netproto.MessageType{
		netproto.MsgAuthenticate,
		netproto.MsgAuthResponse,
		netproto.MsgAuthSignature,
		netproto.MsgJoinChannel,
		netproto.MsgRelayResponse,
		netproto.MsgDeviceRequest,
		netproto.MsgDeviceResult,
		netproto.MsgFileTransferInitResponse,
		netproto.MsgFileLinkResponse,
		netproto.MsgWebhookRequest,
		netproto.MsgWebhookResult,
		netproto.MsgChannelKey,
		netproto.MsgChatKeyBundle,
		netproto.MsgKeyResponse,
	}
	for _, typ := range sensitive {
		m.teeFrameIfEnabled("in", &netproto.Frame{Type: uint16(typ), Payload: []byte("secret-value")}, true)
	}
	if len(sink.emitted) != len(sensitive) {
		t.Fatalf("emitted = %d, want %d", len(sink.emitted), len(sensitive))
	}
	for i, s := range sink.emitted {
		if s.Payload != "[authentication material redacted]" {
			t.Fatalf("frame %v payload leaked: %q", sensitive[i], s.Payload)
		}
	}
	m.teeFrameIfEnabled("in", &netproto.Frame{Type: uint16(netproto.MsgChatSend), Payload: []byte("hello")}, true)
	if got := sink.emitted[len(sink.emitted)-1].Payload; got != "hello" {
		t.Fatalf("non-sensitive frame payload = %q, want hello", got)
	}
}
