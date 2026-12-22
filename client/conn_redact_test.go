package main

import (
	"testing"

	"noxa/internal/netproto"
)

func TestTeeFrameIfEnabledRedactsSensitiveFrames(t *testing.T) {
	var emitted []frameSummary
	m := &connManager{
		emit: func(name string, payload any) {
			if name == "debug_frame" {
				emitted = append(emitted, payload.(frameSummary))
			}
		},
	}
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
	if len(emitted) != len(sensitive) {
		t.Fatalf("emitted = %d, want %d", len(emitted), len(sensitive))
	}
	for i, s := range emitted {
		if s.Payload != "[authentication material redacted]" {
			t.Fatalf("frame %v payload leaked: %q", sensitive[i], s.Payload)
		}
	}
	m.teeFrameIfEnabled("in", &netproto.Frame{Type: uint16(netproto.MsgChat), Payload: []byte("hello")}, true)
	if got := emitted[len(emitted)-1].Payload; got != "hello" {
		t.Fatalf("non-sensitive frame payload = %q, want hello", got)
	}
}
