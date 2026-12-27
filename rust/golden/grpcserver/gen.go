//go:build ignore

// Drives internal/grpcserver and voicx.v1 protobuf/gRPC contracts, printing
// deterministic lines with tabs between fields. Supports -verify where Go's
// real google.golang.org/protobuf/proto.Unmarshal reads Rust-encoded gRPC
// frames and protobuf messages back cleanly.
//
// Run from the repository root:
//
//	go run rust/golden/grpcserver/gen.go
//	go run rust/golden/grpcserver/gen.go -verify <folder>
package main

import (
	"encoding/binary"
	"encoding/hex"
	"encoding/json"
	"flag"
	"fmt"
	"os"
	"path/filepath"
	"sort"

	"google.golang.org/protobuf/proto"

	"noxa/internal/grpcserver"
	noxav1 "noxa/v1"
)

var verifyDir = flag.String("verify", "", "verify Rust-generated gRPC frames and protobuf messages in this directory")

func hb(b []byte) string { return hex.EncodeToString(b) }

func must(err error) {
	if err != nil {
		panic(err)
	}
}

type verifyBundle struct {
	AuthRespFrameHex      string `json:"auth_resp_frame_hex"`
	ListChannelsFrameHex  string `json:"list_channels_frame_hex"`
	ChangeRolesFrameHex   string `json:"change_roles_frame_hex"`
	ChangeChannelFrameHex string `json:"change_channel_frame_hex"`
	SetVoiceFrameHex      string `json:"set_voice_frame_hex"`
	BanRespFrameHex       string `json:"ban_resp_frame_hex"`
	EventFrameHex         string `json:"event_frame_hex"`
}

func unwrapGRPCFrame(hexStr string) []byte {
	raw, err := hex.DecodeString(hexStr)
	must(err)
	if len(raw) < 5 {
		panic(fmt.Sprintf("truncated gRPC frame: len=%d", len(raw)))
	}
	if raw[0] != 0 {
		panic(fmt.Sprintf("unexpected gRPC compression flag: %d", raw[0]))
	}
	n := binary.BigEndian.Uint32(raw[1:5])
	if int(n) != len(raw)-5 {
		panic(fmt.Sprintf("gRPC frame length mismatch: header=%d payload=%d", n, len(raw)-5))
	}
	return raw[5:]
}

func runVerify(dir string) {
	raw, err := os.ReadFile(filepath.Join(dir, "grpcserver_interop.json"))
	must(err)
	var b verifyBundle
	must(json.Unmarshal(raw, &b))

	var authResp noxav1.AuthenticateResponse
	must(proto.Unmarshal(unwrapGRPCFrame(b.AuthRespFrameHex), &authResp))
	if !authResp.GetSuccess() || authResp.GetUserId() != "uid-rust" {
		panic(fmt.Sprintf("AuthenticateResponse mismatch: %+v", &authResp))
	}

	var listCh noxav1.ListChannelsResponse
	must(proto.Unmarshal(unwrapGRPCFrame(b.ListChannelsFrameHex), &listCh))
	if len(listCh.GetChannels()) != 1 || listCh.GetChannels()[0].GetId() != "2" || listCh.GetChannels()[0].GetName() != "Lobby" || !listCh.GetChannels()[0].GetPermanent() {
		panic(fmt.Sprintf("ListChannelsResponse mismatch: %+v", &listCh))
	}

	var cr noxav1.ChangeRolesRequest
	must(proto.Unmarshal(unwrapGRPCFrame(b.ChangeRolesFrameHex), &cr))
	if cr.GetKind() != "role_create" || cr.GetExpectedRevision() != 7 || cr.GetRole().GetName() != "Moderators" {
		panic(fmt.Sprintf("ChangeRolesRequest mismatch: %+v", &cr))
	}

	var cc noxav1.ChangeChannelRequest
	must(proto.Unmarshal(unwrapGRPCFrame(b.ChangeChannelFrameHex), &cc))
	if cc.GetKind() != "channel_move" || cc.OrderIndex == nil || cc.GetOrderIndex() != 0 {
		panic(fmt.Sprintf("ChangeChannelRequest mismatch: %+v", &cc))
	}

	var sv noxav1.SetMemberVoiceRequest
	must(proto.Unmarshal(unwrapGRPCFrame(b.SetVoiceFrameHex), &sv))
	if sv.GetClientId() != "c1" || sv.Muted == nil || !sv.GetMuted() || sv.Deafened != nil {
		panic(fmt.Sprintf("SetMemberVoiceRequest mismatch: %+v", &sv))
	}

	var ban noxav1.BanMemberResponse
	must(proto.Unmarshal(unwrapGRPCFrame(b.BanRespFrameHex), &ban))
	if ban.GetUniqueId() != "u-ban" || ban.GetPersistence() != noxav1.BanPersistence_BAN_PERSISTENCE_SAVED || ban.GetExpiresAt() != 9999 {
		panic(fmt.Sprintf("BanMemberResponse mismatch: %+v", &ban))
	}

	var ev noxav1.Event
	must(proto.Unmarshal(unwrapGRPCFrame(b.EventFrameHex), &ev))
	if ev.GetId() != "ev-1" || ev.GetType() != noxav1.EventType_EVENT_TYPE_ROLE_SNAPSHOT || ev.GetRoleSnapshot() == nil || len(ev.GetRoleSnapshot().GetChannels()) != 1 {
		panic(fmt.Sprintf("Event mismatch: %+v", &ev))
	}
}

func main() {
	flag.Parse()
	if *verifyDir != "" {
		runVerify(*verifyDir)
		return
	}

	// 1. MethodScope parity for every Control method + Events/Subscribe.
	var methods []string
	for _, m := range noxav1.Control_ServiceDesc.Methods {
		methods = append(methods, "/"+noxav1.Control_ServiceDesc.ServiceName+"/"+m.MethodName)
	}
	methods = append(methods, noxav1.Events_Subscribe_FullMethodName)
	sort.Strings(methods)
	for _, full := range methods {
		scope, ok := grpcserver.MethodScope(full)
		fmt.Printf("method_scope\t%s\t%v\t%s\n", full, ok, scope)
	}

	// 2. Protobuf wire encoding parity for key Control & Events messages.
	muted := true
	orderZero := int32(0)
	emptyVal := ""
	msgs := []struct {
		name string
		msg  proto.Message
	}{
		{"auth_resp_uid", &noxav1.AuthenticateResponse{UserId: "uid"}},
		{"auth_resp_ok", &noxav1.AuthenticateResponse{Success: true, UserId: "admin-1"}},
		{"list_channels", &noxav1.ListChannelsResponse{Channels: []*noxav1.Channel{
			{Id: "2", Name: "Lobby", ParentId: "", MaxClients: 10, Permanent: true, CurrentClients: 3},
		}}},
		{"change_roles_req", &noxav1.ChangeRolesRequest{
			Kind: "role_create", ExpectedRevision: 7, RoleId: 10, RoleIds: []int64{10, 20}, UserId: 5,
			Role: &noxav1.RoleDefinition{Id: 10, Name: "Mod", Position: 2, Color: "#ff0000", Hoist: true, Permissions: []string{"speak", "connect"}, Mentionable: true},
		}},
		{"change_channel_move_zero", &noxav1.ChangeChannelRequest{
			Kind: "channel_move", ExpectedRevision: 7, ChannelId: 12, ParentId: 3, SyncToParent: true, OrderIndex: &orderZero,
		}},
		{"set_voice_muted", &noxav1.SetMemberVoiceRequest{ClientId: "c1", ChannelId: 2, Muted: &muted}},
		{"ban_resp_saved", &noxav1.BanMemberResponse{UniqueId: "u1", Persistence: noxav1.BanPersistence_BAN_PERSISTENCE_SAVED, ExpiresAt: 1700000000000, CleanupPending: true}},
		{"set_server_text_clear", &noxav1.SetServerTextRequest{Key: "motd", Value: &emptyVal}},
		{"set_chat_filters_clear", &noxav1.SetChatFiltersRequest{WordFilter: &emptyVal}},
		{"subscribe_req", &noxav1.SubscribeEventsRequest{EventTypes: []noxav1.EventType{noxav1.EventType_EVENT_TYPE_ROLE_SNAPSHOT, noxav1.EventType_EVENT_TYPE_USER_SPEAKING}}},
	}
	for _, item := range msgs {
		wire, err := proto.Marshal(item.msg)
		must(err)
		fmt.Printf("proto\t%s\t%s\n", item.name, hb(wire))
	}
}
