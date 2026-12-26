//go:build ignore

// Prints the inputs of the recording, one call a line: `go run gen.go` from
// the repository root. It reads the PNG files of
// rust/crates/noxa-gocompat-png/tests/corpus.txt for the pictures of roles
// and testdata/channel-access-presets.json for the presets of a channel. The
// second half works with the types of the package, so that a call can start
// from what an earlier one answered, as the tests of the package do.
package main

import (
	"bufio"
	"bytes"
	"encoding/base64"
	"encoding/hex"
	"encoding/json"
	"fmt"
	"image"
	"image/png"
	"math"
	"os"
	"slices"
	"strings"

	auth "noxa/internal/authorization"
)

type m = map[string]any

// call prints one call. A call with an empty list in it is printed a second
// time with nil in the place of each empty list, which Go can tell apart.
// A long line is not printed twice: the short ones have every such list.
func call(fn string, args ...any) {
	once(fn, args...)
	if line := marshal(fn, args); len(args) > 0 && len(line) < 4096 && strings.Contains(line, "[]") {
		fmt.Println(strings.ReplaceAll(line, "[]", "null"))
	}
}

// thin lets one call in `of` through. The wide sweeps (each actor with each
// change, each user in each channel) use it to keep the recording under 20
// MB; the strides are primes, so that no value of a loop is left out every
// time. What is no sweep is printed whole: the calls of the Go tests, each
// way a call fails and each limit.
var swept int

func thin(of int) bool {
	swept++
	return swept%of == 0
}

func once(fn string, args ...any) {
	fmt.Println(marshal(fn, args))
}

func marshal(fn string, args []any) string {
	if args == nil {
		args = []any{}
	}
	line, err := json.Marshal(m{"fn": fn, "args": args})
	if err != nil {
		panic(err)
	}
	// A field that is zero is left out, which Go reads as zero: the lines
	// are a third as long. A list stays, empty or nil.
	var value any
	decoder := json.NewDecoder(bytes.NewReader(line))
	decoder.UseNumber()
	if err := decoder.Decode(&value); err != nil {
		panic(err)
	}
	line, err = json.Marshal(withoutZeros(value))
	if err != nil {
		panic(err)
	}
	return string(line)
}

func withoutZeros(value any) any {
	switch value := value.(type) {
	case []any:
		for i := range value {
			value[i] = withoutZeros(value[i])
		}
	case map[string]any:
		for key, field := range value {
			if field == false || field == "" || field == json.Number("0") {
				delete(value, key)
			} else {
				value[key] = withoutZeros(field)
			}
		}
	}
	return value
}

var capabilities = []string{
	"administrator", "view_channel", "read_history", "send_messages", "mention_everyone", "manage_messages",
	"bypass_slowmode", "connect", "speak", "share_camera", "share_screen", "whisper", "priority_speaker",
	"upload_files", "download_files", "manage_files", "move_members", "mute_members", "deafen_members",
	"disconnect_members", "kick_members", "ban_members", "manage_channels", "manage_channel_access",
	"invite_others", "create_temporary_channels", "bypass_channel_password", "manage_roles", "manage_server",
	"manage_emoji", "manage_chat_filters", "view_audit_log", "view_connection_info", "view_remote_addresses",
	"record_channel", "upload_avatar", "poke_members",
}

func role(id int, name string, position int, permissions ...string) m {
	if permissions == nil {
		permissions = []string{}
	}
	return m{"ID": id, "Name": name, "Position": position, "Permissions": permissions}
}

func member(user int, roles ...int) m {
	if roles == nil {
		roles = []int{}
	}
	return m{"UserID": user, "RoleIDs": roles}
}

func allow(roleID, userID int, capability string) m {
	return m{"RoleID": roleID, "UserID": userID, "Capability": capability, "Effect": "allow"}
}

func deny(roleID, userID int, capability string) m {
	return m{"RoleID": roleID, "UserID": userID, "Capability": capability, "Effect": "deny"}
}

func channel(id, parent int, synced bool, overrides ...m) m {
	if overrides == nil {
		overrides = []m{}
	}
	return m{"ChannelID": id, "ParentID": parent, "Synced": synced, "Overrides": overrides}
}

func policy(roles, members, channels []m) m {
	return m{"Revision": 7, "OwnerID": 1, "EveryoneID": 10, "Roles": roles, "Members": members, "Channels": channels}
}

// icon is a PNG of the given size as the data URL a role carries.
func icon(width, height int) string {
	var buf bytes.Buffer
	if err := png.Encode(&buf, image.NewGray(image.Rect(0, 0, width, height))); err != nil {
		panic(err)
	}
	return dataURL(buf.Bytes())
}

func dataURL(file []byte) string {
	return "data:image/png;base64," + base64.StdEncoding.EncodeToString(file)
}

// world is a server with every kind of role, member, override and channel.
// Users: 1 owns it and is a member, 2 member, 3 moderator and member, 4
// administrator, 5 moderator, 6 member and helper with overrides of their
// own, 7 holds the highest role, which grants nothing, 8 has an empty list.
func world() m {
	helper := role(12, "Helper", 2, "mute_members", "move_members", "manage_messages")
	helper["HasIconImage"], helper["IconImage"] = true, icon(2, 3)
	admin := role(14, "Admin", 4, "administrator")
	admin["DeletionProtected"] = true
	quiet := role(15, "Quiet ★", 5)
	quiet["Color"], quiet["Icon"], quiet["Hoist"], quiet["Mentionable"] = "#A0b1C2", "★", true, true
	p := policy([]m{
		role(10, "@everyone", 0, "view_channel", "read_history", "connect"),
		role(11, "Member", 1, "send_messages", "speak", "upload_files", "download_files"),
		helper,
		role(13, "Mod", 3, "manage_roles", "manage_channels", "manage_channel_access", "kick_members", "create_temporary_channels", "invite_others"),
		admin, quiet,
	}, []m{
		member(1, 11), member(2, 11), member(3, 13, 11), member(4, 14), member(5, 13), member(6, 11, 12), member(7, 15), member(8),
	}, []m{
		channel(20, 0, false, deny(10, 0, "view_channel"), allow(11, 0, "view_channel"), deny(12, 0, "send_messages"),
			deny(0, 6, "view_channel"), allow(0, 2, "manage_channel_access"), deny(13, 0, "manage_channels"), allow(13, 0, "view_channel")),
		channel(21, 20, true), channel(22, 21, true),
		channel(23, 20, false, deny(11, 0, "connect"), allow(12, 0, "connect"), allow(10, 0, "send_messages"), deny(0, 3, "manage_channel_access"), allow(0, 9, "speak")),
		channel(24, 0, false), channel(25, 0, false), channel(26, 0, true), channel(27, 23, true), channel(28, 24, false),
		channel(29, 26, false, deny(10, 0, "read_history"), deny(10, 0, "connect")),
	})
	p["DefaultMemberRoleID"] = 11
	p["Channels"].([]m)[4]["SystemKind"] = "home"
	p["Channels"].([]m)[5]["SystemKind"] = "public"
	return p
}

// edited is world() after an edit.
func edited(edit func(p m)) m {
	p := world()
	edit(p)
	return p
}

func roles(p m) []m    { return p["Roles"].([]m) }
func members(p m) []m  { return p["Members"].([]m) }
func channels(p m) []m { return p["Channels"].([]m) }

var (
	users    = []int{-1, 0, 1, 2, 3, 4, 5, 6, 7, 8, 9}
	actors   = []int{1, 4, 3, 5, 2, 7, 0}
	scopes   = []int{-1, 0, 20, 21, 22, 23, 24, 25, 26, 27, 28, 29, 99}
	roleIDs  = []int{0, 10, 11, 12, 13, 14, 15, 99}
	contexts = []int{0, 1, 2}
)

func evaluation() {
	call("Capabilities")
	call("StarterRoles")
	call("MaxRoleIconBytes")
	call("MaxRoleIconDimension")
	call("MaxRoleIconImagesEncoded")
	for _, has := range []bool{false, true} {
		for _, value := range []string{"", "data:image/png;base64,AA==", "x"} {
			call("RoleIconImage", has, value)
		}
	}
	for _, name := range []string{"ErrAuthorizationUnavailable", "ErrAuthorizationBusy", "ErrLifecycleUnchanged", "ErrEnforcementPending", "ErrRoleForbidden", "ErrRoleConflict", "ErrRoleInvalid", "ErrRolesNotConfigured", "ErrRolesInactive", "ErrIncompatibleAdministration"} {
		call(name)
	}
	// Every capability, and two that are none, for every user in every scope.
	once("Evaluate", world(), users, scopes, append([]string{"fly", ""}, capabilities...))
	call("Evaluate", world(), []int{}, scopes, capabilities)
	call("Evaluate", world(), users, []int{}, capabilities)
	call("Evaluate", world(), users, scopes, []string{})
	broken := world()
	broken["OwnerID"] = 0
	call("Evaluate", broken, users, scopes, capabilities)
	call("Evaluator", broken, []m{{"Actor": 1}})
	// The hierarchy: every actor with every target and every role in every scope.
	for _, actor := range users {
		var queries []m
		for i, target := range users {
			for j, roleID := range roleIDs {
				if (i+j+actor)%4 == 0 {
					queries = append(queries, m{"Actor": actor, "Target": target, "Role": roleID, "Channel": scopes[(i+j)%len(scopes)], "Capability": "view_channel"})
				}
			}
		}
		for i, roleID := range roleIDs {
			for j, scope := range scopes {
				if (i+j+actor)%4 != 0 {
					continue
				}
				queries = append(queries, m{"Actor": actor, "Target": actor, "Role": roleID, "Channel": scope, "Capability": "manage_channel_access"})
			}
		}
		call("Evaluator", world(), queries)
	}
	call("Evaluator", world(), []m{})
	call("EvaluatorPolicy", world())
	for _, ctx := range contexts {
		// The world has 6, 8 and 10 entries and 17, 8 and 14 nested ones: 63.
		for i, limit := range []int{-1, 0, 5, 6, 13, 14, 23, 24, 40, 41, 48, 49, 62, 63, 64, 1 << 40} {
			// A context that is over gives its error for every limit.
			if ctx == 0 || i%5 == 0 {
				call("BoundedPolicy", world(), ctx, limit)
			}
		}
		for _, actor := range users {
			for _, source := range scopes {
				if (ctx == 0 && (actor == 1 || thin(7))) || (actor == 1 && source >= 20) {
					call("ImpactDescendants", world(), ctx, actor, source)
				}
			}
		}
	}
}

// validation is every way a policy is refused, and the limits next to them.
func validation() {
	bad := func(edit func(p m)) { call("EvaluatorPolicy", edited(edit)) }
	for _, field := range []string{"Revision", "OwnerID", "EveryoneID"} {
		for _, value := range []int{-1, 0, 1} {
			bad(func(p m) { p[field] = value })
		}
	}
	bad(func(p m) { p["EveryoneID"] = 11 })
	bad(func(p m) { p["EveryoneID"] = 99 })
	bad(func(p m) { p["OwnerID"] = 99 })
	for _, id := range []int{-1, 0, 10, 11, 14, 15, 99} {
		bad(func(p m) { p["DefaultMemberRoleID"] = id })
	}
	set := func(i int, field string, value any) { bad(func(p m) { roles(p)[i][field] = value }) }
	for _, id := range []int{-1, 0, 10, 12, 99} {
		set(1, "ID", id)
	}
	for _, name := range []string{"", " ", "\t\u00a0\u3000", " a ", "a\x00", "a\u0085b", "a\u009fb", "a\u00a0b", "\u200b", "ä", strings.Repeat("a", 100), strings.Repeat("a", 101), strings.Repeat("ä", 50), strings.Repeat("ä", 51), "\U0001F600"} {
		set(1, "Name", name)
	}
	for _, position := range []int{-1, 0, 1, 2, 9, 1 << 40} {
		set(1, "Position", position)
		set(0, "Position", position)
	}
	for _, color := range []string{"", "#", "#123456", "#abcdef", "#ABCDEF", "#abcdeg", "#12345", "#1234567", "123456", "#12345 ", " #123456", "#१२३४५६", "#12345\n"} {
		set(1, "Color", color)
	}
	for _, icon := range []string{"", "a", strings.Repeat("a", 16), strings.Repeat("a", 17), strings.Repeat("★", 16), strings.Repeat("★", 17), "a\tb", "a\u007fb", "e\u0301"} {
		set(1, "Icon", icon)
	}
	for _, permissions := range [][]string{{}, {"fly"}, {""}, {"speak", "speak"}, {"Speak"}, {"speak "}, {"a\"b\\c\n\x01\u00e9\u2028\U0001F600"}, capabilities, {"administrator"}} {
		set(1, "Permissions", permissions)
		set(0, "Permissions", permissions)
	}
	bad(func(p m) { p["Roles"] = []m{} })
	bad(func(p m) { p["Roles"] = append(roles(p), role(11, "Twice", 9)) })
	bad(func(p m) { p["Roles"] = append(roles(p), role(16, "Same place", 3)) })
	for _, user := range []int{-1, 0, 2, 50} {
		bad(func(p m) { members(p)[2]["UserID"] = user })
	}
	for _, ids := range [][]int{{}, {10}, {11, 11}, {99}, {0}, {-1}, {15, 14, 13, 12, 11}} {
		bad(func(p m) { members(p)[2]["RoleIDs"] = ids })
	}
	in := func(i int, field string, value any) { bad(func(p m) { channels(p)[i][field] = value }) }
	for _, id := range []int{-1, 0, 20, 99} {
		in(1, "ChannelID", id)
	}
	for _, parent := range []int{-1, 0, 21, 22, 23, 99} {
		in(1, "ParentID", parent)
		in(0, "ParentID", parent)
	}
	in(0, "Synced", true)
	in(3, "Synced", true)
	in(8, "SystemKind", "home")
	in(8, "SystemKind", "other")
	for _, o := range []m{
		allow(10, 0, "fly"), allow(10, 0, ""), allow(10, 0, "manage_roles"), allow(10, 0, "administrator"), allow(0, 0, "speak"),
		allow(10, 5, "speak"), allow(-1, 5, "speak"), allow(10, -1, "speak"), allow(-1, 0, "speak"), allow(0, -1, "speak"),
		allow(99, 0, "speak"), allow(0, 99, "speak"), {"RoleID": 10, "Capability": "speak", "Effect": "inherit"},
		{"RoleID": 10, "Capability": "speak"}, {"RoleID": 10, "Capability": "speak", "Effect": "Allow"},
		deny(11, 0, "connect"), allow(11, 0, "connect"), deny(0, 3, "manage_channel_access"), allow(0, 3, "connect"), allow(14, 0, "speak"),
	} {
		bad(func(p m) { channels(p)[3]["Overrides"] = append(channels(p)[3]["Overrides"].([]m), o) })
	}
	// Chains of parents: a loop of one, of two, and one into a loop.
	bad(func(p m) { channels(p)[0]["ParentID"] = 20 })
	bad(func(p m) { channels(p)[0]["ParentID"] = 22 })
	bad(func(p m) { channels(p)[8]["ParentID"] = 28 })
	// The picture of a role: its form, its encoding and its size.
	picture := func(value string) {
		pictured := role(11, "Pictured", 1)
		pictured["HasIconImage"], pictured["IconImage"] = true, value
		once("EvaluatorPolicy", policy([]m{role(10, "@everyone", 0), pictured}, []m{}, []m{}))
	}
	valid := icon(1, 1)
	raw, _ := base64.StdEncoding.DecodeString(strings.TrimPrefix(valid, "data:image/png;base64,"))
	for _, value := range []string{
		"", valid, " " + valid, valid + " ", valid + "\n", strings.Replace(valid, "data:", "DATA:", 1), "data:image/png;base64,",
		"data:image/png;base64,AA==", "data:image/png;base64,AA", "data:image/png;base64,AB==", "data:image/png;base64,A\nA==",
		"data:image/png;base64,@@@@", "data:image/jpeg;base64,AA==", strings.TrimPrefix(valid, "data:image/png;base64,"),
		"data:image/png;base64," + base64.URLEncoding.EncodeToString(raw), "data:image/png;base64," + base64.RawStdEncoding.EncodeToString(raw[:len(raw)-1]),
		icon(32, 32), icon(33, 32), icon(32, 33), icon(1, 33), icon(33, 1), icon(200, 200),
	} {
		picture(value)
	}
	// 8 KiB of file is the most, and so is the text that long a file makes.
	for _, size := range []int{8190, 8191, 8192, 8193, 8194, 8195, 9000} {
		padded := append(bytes.Clone(raw), make([]byte, size-len(raw))...)
		picture(dataURL(padded))
		picture(dataURL(padded) + "=")
		picture(dataURL(make([]byte, size)))
	}
	// 128 KiB of pictures in all: 12 roles with a picture near the largest.
	largest := dataURL(append(bytes.Clone(raw), make([]byte, 8192-len(raw))...))
	for _, last := range []int{10946 - 281, 10946 - 280, 10946 - 279, 0} {
		p := policy([]m{role(10, "@everyone", 0)}, []m{}, []m{})
		for i := 1; i <= 12; i++ {
			r := role(10+i, fmt.Sprint("Role ", i), i)
			r["HasIconImage"], r["IconImage"] = true, largest
			if i == 12 {
				shorter := append(bytes.Clone(raw), make([]byte, 8192-len(raw))...)
				for len(dataURL(shorter)) > last && len(shorter) > len(raw) {
					shorter = shorter[:len(shorter)-1]
				}
				r["IconImage"] = dataURL(shorter)
			}
			p["Roles"] = append(roles(p), r)
		}
		call("EvaluatorPolicy", p)
	}
	// Files that Go's decoder was asked about, most of them damaged.
	corpus, err := os.Open("rust/crates/noxa-gocompat-png/tests/corpus.txt")
	if err != nil {
		panic(err)
	}
	defer corpus.Close()
	lines := bufio.NewScanner(corpus)
	lines.Buffer(nil, 1<<20)
	for n := 0; lines.Scan(); n++ {
		if file, _ := hex.DecodeString(strings.Fields(lines.Text())[0]); n%64 == 0 && len(file) < 8400 {
			picture(dataURL(file))
		}
	}
}

func main() {
	evaluation()
	validation()
	packageTests()
	roleChanges()
	channelChanges()
	previews()
	authorities()
}

// The second half: values of the package, printed as the adapter takes them.

func keys(capabilities []auth.Capability) any {
	if capabilities == nil {
		return nil
	}
	result := []string{}
	for _, c := range capabilities {
		result = append(result, string(c))
	}
	return result
}

func rol(r auth.Role) m {
	result := m{"ID": r.ID, "Name": r.Name, "Position": r.Position, "Color": r.Color, "Icon": r.Icon, "Hoist": r.Hoist,
		"Mentionable": r.Mentionable, "DeletionProtected": r.DeletionProtected, "Permissions": keys(r.Permissions)}
	if r.IconImage != nil {
		result["HasIconImage"], result["IconImage"] = true, *r.IconImage
	}
	return result
}

func chn(c auth.ChannelPolicy) m {
	result := m{"SystemKind": c.SystemKind, "ChannelID": c.ChannelID, "ParentID": c.ParentID, "Synced": c.Synced, "Overrides": nil}
	if c.Overrides != nil {
		overrides := []m{}
		for _, o := range c.Overrides {
			overrides = append(overrides, m{"RoleID": o.RoleID, "UserID": o.UserID, "Capability": string(o.Capability), "Effect": string(o.Effect)})
		}
		result["Overrides"] = overrides
	}
	return result
}

func pol(p auth.RolePolicy) m {
	result := m{"Revision": p.Revision, "OwnerID": p.OwnerID, "EveryoneID": p.EveryoneID, "DefaultMemberRoleID": p.DefaultMemberRoleID,
		"Roles": nil, "Members": nil, "Channels": nil}
	if p.Roles != nil {
		list := []m{}
		for _, r := range p.Roles {
			list = append(list, rol(r))
		}
		result["Roles"] = list
	}
	if p.Members != nil {
		list := []m{}
		for _, member := range p.Members {
			list = append(list, m{"UserID": member.UserID, "RoleIDs": member.RoleIDs})
		}
		result["Members"] = list
	}
	if p.Channels != nil {
		list := []m{}
		for _, c := range p.Channels {
			list = append(list, chn(c))
		}
		result["Channels"] = list
	}
	return result
}

func rch(c auth.RoleChange) m {
	return m{"Kind": string(c.Kind), "ExpectedRevision": c.ExpectedRevision, "Role": rol(c.Role), "RoleID": c.RoleID, "RoleIDs": c.RoleIDs,
		"UserID": c.UserID, "MemberUniqueID": c.MemberUniqueID, "Channel": chn(c.Channel), "KeepDeletionProtection": c.KeepDeletionProtection}
}

func tch(c auth.ChannelTreeChange) m {
	result := m{"Kind": string(c.Kind), "ExpectedRevision": c.ExpectedRevision, "ChannelID": c.ChannelID, "ParentID": c.ParentID,
		"Temporary": c.Temporary, "Access": chn(c.Access), "SyncToParent": c.SyncToParent}
	if c.OrderIndex != nil {
		result["HasOrderIndex"], result["OrderIndex"] = true, *c.OrderIndex
	}
	return result
}

// applyRole prints a call of ApplyRoleChange and answers what Go answers.
func applyRole(p auth.RolePolicy, actor int64, change auth.RoleChange) (auth.RolePolicy, error) {
	once("ApplyRoleChange", pol(p), actor, rch(change))
	return auth.ApplyRoleChange(p, actor, change)
}

func applyTree(p auth.RolePolicy, actor int64, change auth.ChannelTreeChange) (auth.RolePolicy, error) {
	once("ApplyChannelTreeChange", pol(p), actor, tch(change))
	return auth.ApplyChannelTreeChange(p, actor, change)
}

func previewAccess(ctx int, p auth.RolePolicy, actor int64, change auth.RoleChange, scope int64, users []int64) {
	once("PreviewChannelAccessInScope", ctx, pol(p), actor, rch(change), scope, users)
}

func previewTree(ctx int, p auth.RolePolicy, actor int64, change auth.ChannelTreeChange, scope int64, users []int64) {
	once("PreviewChannelTreeInScope", ctx, pol(p), actor, tch(change), scope, users)
}

// survey asks an evaluator of p everything: each capability and each
// relation of the hierarchy, for the users and roles and channels of p and
// for some it does not have.
var surveys int

func survey(p auth.RolePolicy) {
	users, scopes, roleIDs := []int64{-1, 0, p.OwnerID, 999}, []int64{0, 999}, []int64{0, 999}
	for _, member := range p.Members {
		if !slices.Contains(users, member.UserID) {
			users = append(users, member.UserID)
		}
	}
	for _, c := range p.Channels {
		scopes = append(scopes, c.ChannelID)
	}
	for _, r := range p.Roles {
		roleIDs = append(roleIDs, r.ID)
	}
	// An eighth of the capabilities and a ninth of the relations, other ones
	// for each policy. evaluation asks all of them of one policy.
	surveys++
	asked := []string{"unknown"}
	for i, info := range auth.Capabilities() {
		if (i+surveys)%8 == 0 {
			asked = append(asked, string(info.Key))
		}
	}
	var relations []m
	for u, user := range users {
		for i, target := range users {
			for j, roleID := range roleIDs {
				if (u+i+j+surveys)%9 != 0 {
					continue
				}
				relations = append(relations, m{"Actor": user, "Target": target, "Role": roleID, "Channel": scopes[(i+j)%len(scopes)], "Capability": "view_channel"})
			}
		}
	}
	once("Evaluate", pol(p), users, scopes, asked)
	once("Evaluator", pol(p), relations)
}

func must[T any](value T, err error) T {
	if err != nil {
		panic(err)
	}
	return value
}

// roleFixture is the policy most tests of the package start from.
func roleFixture() auth.RolePolicy {
	return auth.RolePolicy{
		Revision: 1, OwnerID: 1, EveryoneID: 10,
		Roles: []auth.Role{
			{ID: 10, Name: "@everyone", Position: 0, Permissions: []auth.Capability{auth.ViewChannel, auth.Connect, auth.Speak}},
			{ID: 20, Name: "Member", Position: 1, Permissions: []auth.Capability{auth.SendMessages}},
			{ID: 30, Name: "Moderator", Position: 2, Permissions: []auth.Capability{auth.ManageRoles, auth.KickMembers}},
			{ID: 40, Name: "Admin", Position: 3, Permissions: []auth.Capability{auth.Administrator}},
		},
		Members: []auth.RoleMember{{UserID: 2, RoleIDs: []int64{20, 30}}, {UserID: 3, RoleIDs: []int64{20}}, {UserID: 4, RoleIDs: []int64{40}}},
		Channels: []auth.ChannelPolicy{
			{ChannelID: 100, Overrides: []auth.RoleOverride{
				{RoleID: 10, Capability: auth.ViewChannel, Effect: auth.Deny},
				{RoleID: 20, Capability: auth.ViewChannel, Effect: auth.Deny},
				{RoleID: 30, Capability: auth.ViewChannel, Effect: auth.Allow},
			}},
			{ChannelID: 101, ParentID: 100, Synced: true},
			{ChannelID: 102, ParentID: 100},
		},
	}
}

func impactFixture() auth.RolePolicy {
	return auth.RolePolicy{Revision: 1, OwnerID: 1, EveryoneID: 10,
		Roles: []auth.Role{
			{ID: 10, Name: "@everyone", Permissions: []auth.Capability{auth.ViewChannel, auth.ReadHistory, auth.Connect, auth.Speak}},
			{ID: 20, Name: "Admin", Position: 1, Permissions: []auth.Capability{auth.Administrator}},
		}, Members: []auth.RoleMember{{UserID: 2, RoleIDs: []int64{20}}},
		Channels: []auth.ChannelPolicy{{ChannelID: 100}, {ChannelID: 101, ParentID: 100}},
	}
}

// iconPNG is the picture the tests of the package give a role.
func iconPNG(size int) string {
	var b bytes.Buffer
	img := image.NewNRGBA(image.Rect(0, 0, size, size))
	for y := 0; y < size; y++ {
		for x := 0; x < size; x++ {
			img.Pix[img.PixOffset(x, y)], img.Pix[img.PixOffset(x, y)+1] = uint8(x*7), uint8(y*7)
			img.Pix[img.PixOffset(x, y)+2], img.Pix[img.PixOffset(x, y)+3] = 255, 255
		}
	}
	if err := png.Encode(&b, img); err != nil {
		panic(err)
	}
	return dataURL(b.Bytes())
}

// packageTests is every call the tests of the package make, file by file.
func packageTests() {
	ctx := 0
	// roles_test.go
	survey(roleFixture())
	for _, capability := range []auth.Capability{auth.ManageChannels, auth.ManageChannelAccess, auth.CreateTemporaryChannels} {
		p := roleFixture()
		p.Roles[1].Permissions = []auth.Capability{capability}
		survey(p)
	}
	p := roleFixture()
	p.Channels[0].Overrides = append(p.Channels[0].Overrides, auth.RoleOverride{UserID: 2, Capability: auth.ViewChannel, Effect: auth.Deny})
	for range 2 {
		survey(p)
		slices.Reverse(p.Roles)
		slices.Reverse(p.Members[0].RoleIDs)
	}
	for _, change := range []func(*auth.RolePolicy){
		func(p *auth.RolePolicy) { p.OwnerID = 0 },
		func(p *auth.RolePolicy) { p.Roles[1].Position = 0 },
		func(p *auth.RolePolicy) { p.Members[0].RoleIDs = []int64{999} },
		func(p *auth.RolePolicy) { p.Channels[0].ParentID = 101 },
		func(p *auth.RolePolicy) { p.Channels[0].ParentID = 999 },
		func(p *auth.RolePolicy) { p.Channels[0].Overrides[0].Capability = auth.Administrator },
		func(p *auth.RolePolicy) {
			p.Channels[0].Overrides = append(p.Channels[0].Overrides, p.Channels[0].Overrides[0])
		},
	} {
		p := roleFixture()
		change(&p)
		call("EvaluatorPolicy", pol(p))
	}
	p = roleFixture()
	p.Members = append(p.Members, auth.RoleMember{UserID: 5, RoleIDs: []int64{20}})
	survey(p)
	var moves []m
	for _, pair := range [][2]int64{{3, 5}, {3, 0}, {6, 7}, {1, 4}, {3, 2}, {3, 4}, {3, 1}, {3, 3}, {0, 3}, {-1, 3}, {3, -1}} {
		moves = append(moves, m{"Actor": pair[0], "Target": pair[1]})
	}
	call("Evaluator", pol(p), moves)

	// role_changes_test.go
	for _, tt := range []struct {
		actor  int64
		change auth.RoleChange
	}{
		{1, auth.RoleChange{Kind: auth.RoleCreate, Role: auth.Role{ID: 50, Name: "Admin 2", Permissions: []auth.Capability{auth.Administrator}}}},
		{2, auth.RoleChange{Kind: auth.RoleCreate, Role: auth.Role{ID: 50, Name: "Admin 2", Permissions: []auth.Capability{auth.Administrator}}}},
		{4, auth.RoleChange{Kind: auth.MemberRolesSet, UserID: 3, RoleIDs: []int64{40}}},
		{2, auth.RoleChange{Kind: auth.RoleCreate, Role: auth.Role{ID: 50, Name: "Ban", Permissions: []auth.Capability{auth.BanMembers}}}},
		{2, auth.RoleChange{Kind: auth.RoleCreate, Role: auth.Role{ID: 50, Name: "Helper", Permissions: []auth.Capability{auth.KickMembers}}}},
		{2, auth.RoleChange{Kind: auth.RoleUpdate, Role: auth.Role{ID: 30, Name: "Manager", Position: 2}}},
		{2, auth.RoleChange{Kind: auth.MemberRolesSet, UserID: 3, RoleIDs: []int64{30}}},
		{2, auth.RoleChange{Kind: auth.MemberRolesSet, UserID: 2, RoleIDs: []int64{20}}},
		{1, auth.RoleChange{Kind: auth.MemberRolesSet, UserID: 3, RoleIDs: []int64{40}}},
		{1, auth.RoleChange{Kind: auth.RoleDelete, RoleID: 10}},
		{0, auth.RoleChange{Kind: auth.RoleDelete, RoleID: 20}},
		{1, auth.RoleChange{Kind: auth.MemberRolesSet, MemberUniqueID: "guest", UserID: 3, RoleIDs: []int64{20}}},
		{2, auth.RoleChange{Kind: auth.RolesReorder, RoleIDs: []int64{10, 40, 20, 30}}},
		{1, auth.RoleChange{Kind: auth.RolesReorder, RoleIDs: []int64{10, 40, 20, 30}}},
		{1, auth.RoleChange{Kind: auth.RolesReorder, RoleIDs: []int64{10, 20, 20, 30}}},
		{1, auth.RoleChange{Kind: "unknown"}},
	} {
		tt.change.ExpectedRevision = 1
		if next, err := applyRole(roleFixture(), tt.actor, tt.change); err == nil {
			call("EvaluatorPolicy", pol(next))
		}
	}
	p = roleFixture()
	applyRole(p, 1, auth.RoleChange{Kind: auth.RoleDelete, RoleID: 20, ExpectedRevision: 2})
	p.DefaultMemberRoleID = 20
	survey(must(applyRole(p, 1, auth.RoleChange{Kind: auth.RoleDelete, RoleID: 20, ExpectedRevision: 1})))
	p = roleFixture()
	for _, actor := range []int64{0, 2, 4} {
		applyRole(p, actor, auth.RoleChange{Kind: "owner_transfer", UserID: 3, ExpectedRevision: p.Revision})
	}
	for _, target := range []int64{0, -1, p.OwnerID} {
		applyRole(p, p.OwnerID, auth.RoleChange{Kind: "owner_transfer", UserID: target, ExpectedRevision: p.Revision})
	}
	next := must(applyRole(p, p.OwnerID, auth.RoleChange{Kind: "owner_transfer", UserID: 3, ExpectedRevision: p.Revision}))
	survey(next)
	applyRole(next, p.OwnerID, auth.RoleChange{Kind: "owner_transfer", UserID: 1, ExpectedRevision: next.Revision})
	p = roleFixture()
	p.Roles[2].Permissions = append(p.Roles[2].Permissions, auth.ManageChannelAccess)
	ch := p.Channels[2]
	ch.Overrides = []auth.RoleOverride{{RoleID: 40, Capability: auth.ViewChannel, Effect: auth.Deny}}
	applyRole(p, 2, auth.RoleChange{Kind: auth.ChannelAccessSet, Channel: ch, ExpectedRevision: 1})
	ch.Synced, ch.Overrides = true, nil
	survey(must(applyRole(p, 1, auth.RoleChange{Kind: auth.ChannelAccessSet, Channel: ch, ExpectedRevision: 1})))
	ch.ParentID = 101
	applyRole(p, 1, auth.RoleChange{Kind: auth.ChannelAccessSet, Channel: ch, ExpectedRevision: 1})
	p = roleFixture()
	p.Roles[2].Permissions = []auth.Capability{auth.ManageChannelAccess}
	survey(p)
	ch = p.Channels[2]
	ch.Overrides = []auth.RoleOverride{{RoleID: 20, Capability: auth.ViewChannel, Effect: auth.Allow}}
	applyRole(p, 2, auth.RoleChange{Kind: auth.ChannelAccessSet, Channel: ch, ExpectedRevision: 1})
	applyRole(p, 2, auth.RoleChange{Kind: auth.RoleDelete, RoleID: 20, ExpectedRevision: 1})
	ch.Overrides[0].RoleID = 30
	applyRole(p, 2, auth.RoleChange{Kind: auth.ChannelAccessSet, Channel: ch, ExpectedRevision: 1})

	// channel_changes_test.go and channel_order_test.go
	p = roleFixture()
	for _, sync := range []bool{false, true} {
		survey(must(applyTree(p, 1, auth.ChannelTreeChange{Kind: auth.ChannelMove, ExpectedRevision: 1, ChannelID: 101, ParentID: 102, SyncToParent: sync})))
	}
	p.Roles[2].Permissions = []auth.Capability{auth.ManageChannels}
	move := auth.ChannelTreeChange{Kind: auth.ChannelMove, ExpectedRevision: 1, ChannelID: 101, ParentID: 102}
	applyTree(p, 2, move)
	move.SyncToParent = true
	applyTree(p, 2, move)
	move.SyncToParent = false
	p.Channels[2].Overrides = []auth.RoleOverride{{UserID: 2, Capability: auth.ManageChannels, Effect: auth.Deny}}
	applyTree(p, 2, move)
	p = roleFixture()
	p.Roles[2].Permissions = []auth.Capability{auth.ManageChannels}
	move = auth.ChannelTreeChange{Kind: auth.ChannelMove, ExpectedRevision: 1, ChannelID: 102, SyncToParent: true}
	applyTree(p, 2, move)
	move.SyncToParent = false
	applyTree(p, 2, move)
	p = roleFixture()
	p.Roles[2].Permissions = append(p.Roles[2].Permissions, auth.ManageChannels)
	p.Channels[2].Overrides = []auth.RoleOverride{{UserID: 2, Capability: auth.ManageChannels, Effect: auth.Deny}}
	remove := auth.ChannelTreeChange{Kind: auth.ChannelDelete, ExpectedRevision: 1, ChannelID: 100}
	applyTree(p, 2, remove)
	applyTree(p, 2, auth.ChannelTreeChange{Kind: auth.ChannelMove, ExpectedRevision: 1, ChannelID: 100})
	applyTree(p, 1, remove)
	p = roleFixture()
	p.Roles[1].Permissions = []auth.Capability{auth.CreateTemporaryChannels}
	create := auth.ChannelTreeChange{Kind: auth.ChannelCreate, ExpectedRevision: 1, ChannelID: 200, ParentID: 102, Temporary: true, Access: auth.ChannelPolicy{ChannelID: 200, ParentID: 102, Synced: true}}
	applyTree(p, 3, create)
	create.Temporary = false
	applyTree(p, 3, create)
	create.Temporary = true
	create.Access.Synced = false
	applyTree(p, 3, create)
	p.Roles[2].Permissions = []auth.Capability{auth.ManageChannels, auth.ManageChannelAccess}
	create.ParentID, create.Access.ParentID = 0, 0
	create.Access.Overrides = []auth.RoleOverride{{RoleID: 10, Capability: auth.ViewChannel, Effect: auth.Deny}}
	applyTree(p, 2, create)
	create.Access.Overrides[0].RoleID = 40
	applyTree(p, 2, create)
	p = roleFixture()
	for _, change := range []auth.ChannelTreeChange{
		{Kind: auth.ChannelMove, ExpectedRevision: 1, ChannelID: 100, ParentID: 101},
		{Kind: auth.ChannelMove, ExpectedRevision: 1, ChannelID: 101, ParentID: 101},
		{Kind: auth.ChannelCreate, ExpectedRevision: 1, ChannelID: 100, Access: auth.ChannelPolicy{ChannelID: 100}},
		{Kind: auth.ChannelCreate, ExpectedRevision: 1, ChannelID: 200, Access: auth.ChannelPolicy{ChannelID: 201}},
		{Kind: auth.ChannelDelete, ExpectedRevision: 1, ChannelID: 999},
		{Kind: "cleanup", ExpectedRevision: 1, ChannelID: 100},
	} {
		applyTree(p, 1, change)
	}
	applyTree(p, 0, auth.ChannelTreeChange{Kind: auth.ChannelDelete, ExpectedRevision: 1, ChannelID: 100})
	applyTree(p, 1, auth.ChannelTreeChange{Kind: auth.ChannelDelete, ExpectedRevision: 0, ChannelID: 100})
	p.Channels = append(p.Channels, auth.ChannelPolicy{ChannelID: 103, ParentID: 101, Synced: true}, auth.ChannelPolicy{ChannelID: 104, ParentID: 101})
	survey(must(applyTree(p, 1, auth.ChannelTreeChange{Kind: auth.ChannelMove, ExpectedRevision: 1, ChannelID: 101, ParentID: 102})))
	p = roleFixture()
	move = auth.ChannelTreeChange{Kind: auth.ChannelMove, ExpectedRevision: p.Revision, ChannelID: 101, ParentID: 102}
	for _, order := range []int32{math.MinInt32, 0, math.MaxInt32} {
		move.OrderIndex = &order
		applyTree(p, 1, move)
	}
	for _, kind := range []auth.ChannelChangeKind{auth.ChannelCreate, auth.ChannelEdit, auth.ChannelDelete} {
		move.Kind = kind
		applyTree(p, 1, move)
	}

	// channel_access_gain_test.go
	gain := func(managerSeesChannel bool) auth.RolePolicy {
		p := roleFixture()
		p.Roles[1].Permissions = nil
		p.Members = []auth.RoleMember{{UserID: 2, RoleIDs: []int64{30}}, {UserID: 5, RoleIDs: []int64{}}}
		overrides := []auth.RoleOverride{
			{RoleID: 10, Capability: auth.ViewChannel, Effect: auth.Deny},
			{RoleID: 20, Capability: auth.ViewChannel, Effect: auth.Allow},
		}
		if managerSeesChannel {
			overrides = append(overrides, auth.RoleOverride{RoleID: 30, Capability: auth.ViewChannel, Effect: auth.Allow})
		}
		p.Channels = append(p.Channels, auth.ChannelPolicy{ChannelID: 103, Overrides: overrides})
		return p
	}
	set := auth.RoleChange{Kind: auth.MemberRolesSet, UserID: 5, RoleIDs: []int64{20}, ExpectedRevision: 1}
	applyRole(gain(false), 2, set)
	applyRole(gain(true), 2, set)
	applyRole(gain(false), 1, set)
	p = gain(false)
	p.Members[1].RoleIDs = []int64{20}
	p.Channels[len(p.Channels)-1].Overrides = []auth.RoleOverride{{RoleID: 20, Capability: auth.ViewChannel, Effect: auth.Deny}, {RoleID: 30, Capability: auth.ViewChannel, Effect: auth.Deny}}
	applyRole(p, 2, auth.RoleChange{Kind: auth.MemberRolesSet, UserID: 5, RoleIDs: []int64{}, ExpectedRevision: 1})
	applyRole(p, 2, auth.RoleChange{Kind: auth.MemberRolesSet, UserID: 5, ExpectedRevision: 1})
	p = roleFixture()
	p.Roles[0].Permissions = append(p.Roles[0].Permissions, auth.ReadHistory)
	p.Roles[1].Permissions = nil
	p.Members = []auth.RoleMember{{UserID: 2, RoleIDs: []int64{30}}, {UserID: 5, RoleIDs: []int64{}}}
	p.Channels = append(p.Channels, auth.ChannelPolicy{ChannelID: 103, Overrides: []auth.RoleOverride{
		{RoleID: 10, Capability: auth.ViewChannel, Effect: auth.Deny},
		{RoleID: 20, Capability: auth.ViewChannel, Effect: auth.Allow},
		{RoleID: 30, Capability: auth.ViewChannel, Effect: auth.Allow},
		{RoleID: 30, Capability: auth.ReadHistory, Effect: auth.Deny},
	}})
	applyRole(p, 2, auth.RoleChange{Kind: auth.MemberRolesSet, UserID: 5, RoleIDs: []int64{20}, ExpectedRevision: p.Revision})
	p = roleFixture()
	applyRole(p, 1, auth.RoleChange{Kind: auth.MemberRolesSet, UserID: 3, RoleIDs: []int64{20, 20}, ExpectedRevision: p.Revision})
	applyRole(p, 1, auth.RoleChange{Kind: auth.MemberRolesSet, UserID: 3, RoleIDs: make([]int64, len(p.Roles)+1), ExpectedRevision: p.Revision})
	// A chain of 20000 channels in the package; 2000 here, which is as linear.
	p.Channels = nil
	const depth = 2000
	for id := int64(1); id <= depth; id++ {
		p.Channels = append(p.Channels, auth.ChannelPolicy{ChannelID: id, ParentID: id - 1})
	}
	for _, parent := range []int64{0, depth, depth + 1} {
		p.Channels[0].ParentID = parent
		once("EvaluatorPolicy", pol(p))
	}
	p = roleFixture()
	p.Channels = append(p.Channels, auth.ChannelPolicy{ChannelID: 103, Overrides: []auth.RoleOverride{
		{RoleID: 20, Capability: auth.ViewChannel, Effect: auth.Deny},
	}})
	removeRole := auth.RoleChange{Kind: auth.RoleDelete, RoleID: 20, ExpectedRevision: p.Revision}
	applyRole(p, 2, removeRole)
	applyRole(p, 1, removeRole)
	applyRole(roleFixture(), 2, removeRole)
	denied := []auth.RoleOverride{{RoleID: 30, Capability: auth.ReadHistory, Effect: auth.Deny}, {RoleID: 30, Capability: auth.Connect, Effect: auth.Deny}}
	base := []auth.RoleOverride{
		{RoleID: 10, Capability: auth.ViewChannel, Effect: auth.Deny},
		{RoleID: 20, Capability: auth.ViewChannel, Effect: auth.Allow},
		{RoleID: 30, Capability: auth.ViewChannel, Effect: auth.Allow},
	}
	dependent := func(editorDenied bool) auth.RolePolicy {
		overrides := slices.Clone(base)
		if editorDenied {
			overrides = append(overrides, denied...)
		}
		return auth.RolePolicy{
			Revision: 1, OwnerID: 1, EveryoneID: 10,
			Roles: []auth.Role{
				{ID: 10, Name: "@everyone", Position: 0, Permissions: []auth.Capability{auth.ViewChannel, auth.ReadHistory, auth.Connect, auth.Speak}},
				{ID: 20, Name: "Member", Position: 1},
				{ID: 30, Name: "ChannelMod", Position: 2, Permissions: []auth.Capability{auth.ManageChannels, auth.ManageChannelAccess}},
			},
			Members:  []auth.RoleMember{{UserID: 2, RoleIDs: []int64{30}}},
			Channels: []auth.ChannelPolicy{{ChannelID: 103, Overrides: overrides}},
		}
	}
	access := func(p auth.RolePolicy, actor int64, overrides []auth.RoleOverride) {
		applyRole(p, actor, auth.RoleChange{Kind: auth.ChannelAccessSet, ExpectedRevision: 1, Channel: auth.ChannelPolicy{ChannelID: 103, Overrides: overrides}})
	}
	open := append(slices.Clone(base[1:]), denied...)
	access(dependent(true), 2, open)
	access(dependent(true), 2, append(append(slices.Clone(base), denied...), auth.RoleOverride{UserID: 5, Capability: auth.ViewChannel, Effect: auth.Allow}))
	access(dependent(true), 1, open)
	sameRoles := dependent(true)
	sameRoles.Members = append(sameRoles.Members, auth.RoleMember{UserID: 6, RoleIDs: []int64{40}}, auth.RoleMember{UserID: 7, RoleIDs: []int64{40}})
	sameRoles.Roles = append(sameRoles.Roles[:2:2], auth.Role{ID: 40, Name: "Team", Position: 2}, auth.Role{ID: 30, Name: "ChannelMod", Position: 3, Permissions: sameRoles.Roles[2].Permissions})
	named := append(slices.Clone(sameRoles.Channels[0].Overrides), auth.RoleOverride{UserID: 6, Capability: auth.ViewChannel, Effect: auth.Deny})
	sameRoles.Channels[0].Overrides = named
	access(sameRoles, 2, append(slices.Clone(named), auth.RoleOverride{RoleID: 40, Capability: auth.ViewChannel, Effect: auth.Allow}))
	access(dependent(false), 2, slices.Clone(base[1:]))
	access(dependent(true), 2, append(append(slices.Clone(base), denied...), auth.RoleOverride{RoleID: 20, Capability: auth.Speak, Effect: auth.Deny}))
	access(dependent(true), 2, append(slices.Clone(base[:1]), append(slices.Clone(base[2:]), denied...)...))
	below := func(p auth.RolePolicy, overrides []auth.RoleOverride) {
		applyTree(p, 2, auth.ChannelTreeChange{Kind: auth.ChannelCreate, ExpectedRevision: 1, ChannelID: 104, ParentID: 103,
			Access: auth.ChannelPolicy{ChannelID: 104, ParentID: 103, Overrides: overrides}})
	}
	below(dependent(true), open)
	below(dependent(false), slices.Clone(base[1:]))
	p = roleFixture()
	p.Roles[0].Permissions = []auth.Capability{auth.ViewChannel}
	p.Roles[1].Permissions = nil
	p.Roles[2].Permissions = append(slices.Clone(p.Roles[2].Permissions), auth.ReadHistory)
	p.Members = []auth.RoleMember{{UserID: 2, RoleIDs: []int64{30}}, {UserID: 5, RoleIDs: []int64{20}}}
	p.Channels = append(p.Channels, auth.ChannelPolicy{ChannelID: 103, Overrides: []auth.RoleOverride{
		{RoleID: 10, Capability: auth.ViewChannel, Effect: auth.Deny},
		{RoleID: 20, Capability: auth.ViewChannel, Effect: auth.Allow},
	}})
	updated := p.Roles[1]
	updated.Permissions = []auth.Capability{auth.ReadHistory}
	applyRole(p, 2, auth.RoleChange{Kind: auth.RoleUpdate, Role: updated, ExpectedRevision: p.Revision})
	p2 := roleFixture()
	for i := range p2.Roles {
		if p2.Roles[i].Position >= 2 {
			p2.Roles[i].Position++
		}
	}
	p2.Roles = append(p2.Roles, auth.Role{ID: 25, Name: "Reader", Position: 2, Permissions: []auth.Capability{auth.ReadHistory}})
	p2.Roles[2].Permissions = append(slices.Clone(p2.Roles[2].Permissions), auth.ReadHistory)
	p2.Roles[0].Permissions = []auth.Capability{auth.ViewChannel}
	p2.Roles[1].Permissions = nil
	p2.Members = []auth.RoleMember{{UserID: 2, RoleIDs: []int64{30}}, {UserID: 5, RoleIDs: []int64{20}}}
	p2.Channels = append(p2.Channels, auth.ChannelPolicy{ChannelID: 103, Overrides: []auth.RoleOverride{
		{RoleID: 10, Capability: auth.ViewChannel, Effect: auth.Deny},
		{RoleID: 20, Capability: auth.ViewChannel, Effect: auth.Allow},
	}})
	applyRole(p2, 2, auth.RoleChange{Kind: auth.MemberRolesSet, UserID: 5, RoleIDs: []int64{20, 25}, ExpectedRevision: p2.Revision})

	// access_impact_test.go, channel_tree_impact_test.go, impact_scope_test.go
	p = impactFixture()
	survey(p)
	hide := auth.RoleChange{Kind: auth.ChannelAccessSet, ExpectedRevision: 1,
		Channel: auth.ChannelPolicy{ChannelID: 101, ParentID: 100, Overrides: []auth.RoleOverride{{RoleID: 10, Capability: auth.ViewChannel, Effect: auth.Deny}}}}
	previewAccess(ctx, p, 1, hide, 0, []int64{0, 1, 2, 3})
	survey(must(applyRole(p, 1, hide)))
	same := auth.RoleChange{Kind: auth.ChannelAccessSet, ExpectedRevision: 1, Channel: p.Channels[1]}
	for _, tt := range []struct {
		actor  int64
		change auth.RoleChange
		users  []int64
	}{
		{3, same, []int64{3}},
		{1, auth.RoleChange{Kind: auth.ChannelAccessSet, ExpectedRevision: 2, Channel: p.Channels[1]}, []int64{3}},
		{1, auth.RoleChange{Kind: auth.ChannelAccessSet, ExpectedRevision: 1, Channel: auth.ChannelPolicy{ChannelID: 999}}, []int64{3}},
		{1, auth.RoleChange{Kind: auth.RoleDelete, ExpectedRevision: 1, RoleID: 20}, []int64{3}},
		{1, same, nil},
		{1, same, []int64{}},
		{1, same, []int64{-1}},
		{1, same, []int64{3, 3}},
		{1, same, make([]int64, 102)},
	} {
		previewAccess(ctx, p, tt.actor, tt.change, 0, tt.users)
	}
	previewAccess(1, p, 1, same, 0, []int64{3})
	p.Channels[0].Overrides = []auth.RoleOverride{{RoleID: 10, Capability: auth.Speak, Effect: auth.Deny}, {UserID: 3, Capability: auth.Speak, Effect: auth.Allow}}
	previewAccess(ctx, p, 1, auth.RoleChange{Kind: auth.ChannelAccessSet, ExpectedRevision: 1, Channel: auth.ChannelPolicy{ChannelID: 101, ParentID: 100, Synced: true}}, 0, []int64{3, 4})
	p = impactFixture()
	p.Channels = append(p.Channels, auth.ChannelPolicy{ChannelID: 102, Overrides: []auth.RoleOverride{{RoleID: 10, Capability: auth.Speak, Effect: auth.Deny}}})
	for _, sync := range []bool{false, true} {
		previewTree(ctx, p, 1, auth.ChannelTreeChange{Kind: auth.ChannelMove, ExpectedRevision: 1, ChannelID: 101, ParentID: 102, SyncToParent: sync}, 0, []int64{0, 1, 2, 3})
	}
	p = impactFixture()
	draft := auth.ChannelTreeChange{Kind: auth.ChannelCreate, ExpectedRevision: 1, ParentID: 100, Access: auth.ChannelPolicy{ParentID: 100, Synced: true}}
	previewTree(ctx, p, 1, draft, 0, []int64{0, 1, 2, 3})
	draft.Access.Synced = false
	draft.Access.Overrides = []auth.RoleOverride{{RoleID: 10, Capability: auth.ViewChannel, Effect: auth.Deny}}
	previewTree(ctx, p, 1, draft, 0, []int64{0, 1})
	valid := auth.ChannelTreeChange{Kind: auth.ChannelMove, ExpectedRevision: 1, ChannelID: 101, ParentID: 100}
	for _, tt := range []struct {
		actor  int64
		change auth.ChannelTreeChange
		users  []int64
	}{
		{3, valid, []int64{0}},
		{1, valid, []int64{0, 0}},
		{1, valid, make([]int64, 102)},
		{1, valid, nil},
		{1, valid, []int64{}},
		{1, valid, []int64{-1}},
		{1, auth.ChannelTreeChange{Kind: auth.ChannelMove, ExpectedRevision: 1, ChannelID: 100, ParentID: 101}, []int64{0}},
		{1, auth.ChannelTreeChange{Kind: auth.ChannelMove, ExpectedRevision: 2, ChannelID: 101}, []int64{0}},
		{1, auth.ChannelTreeChange{Kind: auth.ChannelDelete, ExpectedRevision: 1, ChannelID: 101}, []int64{0}},
		{1, auth.ChannelTreeChange{Kind: auth.ChannelCreate, ExpectedRevision: 1, ChannelID: 200}, []int64{0}},
	} {
		previewTree(ctx, p, tt.actor, tt.change, 0, tt.users)
	}
	p = impactFixture()
	p.Channels[1].Synced = true
	p.Channels = append(p.Channels, auth.ChannelPolicy{ChannelID: 102, ParentID: 101, Synced: true},
		auth.ChannelPolicy{ChannelID: 103, ParentID: 100}, auth.ChannelPolicy{ChannelID: 104, ParentID: 103, Synced: true})
	mute := auth.RoleChange{Kind: auth.ChannelAccessSet, ExpectedRevision: 1, Channel: auth.ChannelPolicy{ChannelID: 100,
		Overrides: []auth.RoleOverride{{RoleID: 10, Capability: auth.Speak, Effect: auth.Deny}}}}
	for _, actor := range []int64{1, 2, 3, 0} {
		for _, source := range []int64{100, 101, 102, 103, 104, 999, 0, -1} {
			once("ImpactDescendants", pol(p), ctx, actor, source)
		}
	}
	for _, id := range []int64{100, 101, 102} {
		previewAccess(ctx, p, 1, mute, id, []int64{0, 1})
	}
	for _, id := range []int64{103, 104, 999, -1} {
		previewAccess(ctx, p, 1, mute, id, []int64{0})
	}
	p = impactFixture()
	p.Channels[1].Synced = true
	p.Channels = append(p.Channels, auth.ChannelPolicy{ChannelID: 102, Overrides: []auth.RoleOverride{{RoleID: 10, Capability: auth.Speak, Effect: auth.Deny}}})
	for _, sync := range []bool{false, true} {
		previewTree(ctx, p, 1, auth.ChannelTreeChange{Kind: auth.ChannelMove, ExpectedRevision: 1, ChannelID: 100, ParentID: 102, SyncToParent: sync}, 101, []int64{0})
	}
	previewTree(ctx, p, 1, auth.ChannelTreeChange{Kind: auth.ChannelCreate, ExpectedRevision: 1, Access: auth.ChannelPolicy{Synced: true}}, 101, []int64{0})
	p = impactFixture()
	p.Channels[1].Synced = true
	previewAccess(ctx, p, 3, auth.RoleChange{Kind: auth.ChannelAccessSet, ExpectedRevision: 1, Channel: p.Channels[0]}, 101, []int64{0})

	presets()

	// home_channels_test.go
	p = roleFixture()
	p.Channels[0].SystemKind = "home"
	survey(p)
	for _, kind := range []auth.ChannelChangeKind{auth.ChannelDelete, auth.ChannelMove, auth.ChannelEdit} {
		applyTree(p, 1, auth.ChannelTreeChange{Kind: kind, ChannelID: 100, ExpectedRevision: p.Revision})
	}
	for _, kind := range []string{"", "home", "public"} {
		for _, supplied := range []string{"", "home", "public"} {
			p := roleFixture()
			p.Channels[0].SystemKind = kind
			draft := p.Channels[0]
			draft.SystemKind = supplied
			survey(must(applyRole(p, p.OwnerID, auth.RoleChange{Kind: auth.ChannelAccessSet, ExpectedRevision: p.Revision, Channel: draft})))
		}
	}
	p = roleFixture()
	for _, kind := range []string{"home", "public"} {
		applyTree(p, p.OwnerID, auth.ChannelTreeChange{Kind: auth.ChannelCreate, ExpectedRevision: p.Revision, ChannelID: 999, Access: auth.ChannelPolicy{ChannelID: 999, SystemKind: kind}})
	}

	// revocation_test.go
	p = roleFixture()
	before := pol(p)
	p.Channels[0].Overrides = append(p.Channels[0].Overrides, auth.RoleOverride{UserID: 999, Capability: auth.ViewChannel, Effect: auth.Allow})
	call("RevokedReadScopes", pol(p), before)
	call("RevokedReadScopes", before, pol(p))
	p = roleFixture()
	p.Roles[0].Permissions = nil
	call("RevokedReadScopes", before, pol(p))
	call("RevokedReadScopes", pol(p), before)

	// role_deletion_protection_test.go
	p = roleFixture()
	p.Roles[1].DeletionProtected = true
	for _, actor := range []int64{1, 2, 4} {
		applyRole(p, actor, auth.RoleChange{Kind: auth.RoleDelete, RoleID: 20, ExpectedRevision: p.Revision})
	}
	plain := p.Roles[1]
	plain.DeletionProtected = false
	applyRole(p, 2, auth.RoleChange{Kind: auth.RoleUpdate, Role: plain, ExpectedRevision: p.Revision})
	next = must(applyRole(p, 1, auth.RoleChange{Kind: auth.RoleUpdate, Role: plain, ExpectedRevision: p.Revision}))
	applyRole(next, 1, auth.RoleChange{Kind: auth.RoleDelete, RoleID: 20, ExpectedRevision: next.Revision})
	applyRole(roleFixture(), 1, auth.RoleChange{Kind: auth.RoleCreate, ExpectedRevision: 1, Role: auth.Role{ID: 50, Name: "Admin", Permissions: []auth.Capability{auth.Administrator}}})
	plain.Name = "Renamed"
	for _, actor := range []int64{1, 2} {
		applyRole(p, actor, auth.RoleChange{Kind: auth.RoleUpdate, Role: plain, ExpectedRevision: p.Revision, KeepDeletionProtection: true})
	}

	// role_icons_test.go
	picture := iconPNG(32)
	for _, value := range []string{picture, "", iconPNG(33), "https://example.com/icon.png", "data:image/svg+xml;base64,PHN2Zz4=",
		"data:image/png;base64,%%%%", picture[:len(picture)-16], dataURL(make([]byte, auth.MaxRoleIconBytes+1))} {
		p := roleFixture()
		p.Roles[1].IconImage = &value
		once("EvaluatorPolicy", pol(p))
	}
	p = roleFixture()
	small := iconPNG(16)
	p.Roles[1].IconImage = &small
	once("Evaluator", pol(p), []m{{"Role": 20}, {"Role": 10}, {"Role": 999}})
	renamed := p.Roles[1]
	renamed.IconImage, renamed.Name = nil, "Renamed by old client"
	next = must(applyRole(p, 1, auth.RoleChange{Kind: auth.RoleUpdate, ExpectedRevision: p.Revision, Role: renamed}))
	empty := ""
	renamed = next.Roles[1]
	renamed.IconImage = &empty
	applyRole(next, 1, auth.RoleChange{Kind: auth.RoleUpdate, ExpectedRevision: next.Revision, Role: renamed})
	applyRole(next, 3, auth.RoleChange{Kind: auth.RoleUpdate, ExpectedRevision: next.Revision, Role: renamed})
	p = roleFixture()
	raw := must(base64.StdEncoding.DecodeString(strings.TrimPrefix(picture, "data:image/png;base64,")))
	padded := dataURL(append(raw, make([]byte, auth.MaxRoleIconBytes-len(raw))...))
	for i := 0; i < 20; i++ {
		p.Roles = append(p.Roles, auth.Role{ID: int64(100 + i), Name: "Image", Position: 4 + i, IconImage: &padded})
	}
	once("EvaluatorPolicy", pol(p))

	// role_projection_test.go, role_appearance_test.go, capabilities_test.go
	for _, p := range []auth.RolePolicy{roleFixture(), impactFixture(), rich()} {
		for _, limit := range []int{-1, 0, 1, 50, 60, 61, 62, 63, 64, 1000, math.MaxInt64} {
			call("BoundedPolicy", pol(p), 0, limit)
		}
	}
	p = roleFixture()
	for _, state := range contexts {
		for limit := 8; limit <= 24; limit++ {
			call("BoundedPolicy", pol(p), state, limit)
		}
	}
	for _, key := range []auth.Capability{"manage_invitations", "use_invitations"} {
		p := roleFixture()
		p.Roles[0].Permissions = append(p.Roles[0].Permissions, key)
		call("EvaluatorPolicy", pol(p))
	}
}

// presets is channel_privacy_matrix_test.go: each preset of the frontend,
// on roles that grant and on roles that grant nothing, in each operation.
func presets() {
	var fixture struct {
		Capabilities []auth.Capability `json:"capabilities"`
		Presets      []struct {
			Key       string              `json:"key"`
			Overrides []auth.RoleOverride `json:"overrides"`
		} `json:"presets"`
	}
	if err := json.Unmarshal(must(os.ReadFile("testdata/channel-access-presets.json")), &fixture); err != nil {
		panic(err)
	}
	users := []int64{0, 1, 2, 3, 4, 5}
	for _, preset := range fixture.Presets {
		for _, baseline := range []string{"granted", "empty"} {
			for _, operation := range []string{"set", "customize", "resync", "move_keep", "move_sync", "create_custom", "create_inherit"} {
				exceptions := []auth.RoleOverride{{RoleID: 30, Capability: auth.ViewChannel, Effect: auth.Allow}, {UserID: 4, Capability: auth.ViewChannel, Effect: auth.Deny}}
				presetOverrides := append(slices.Clone(preset.Overrides), exceptions...)
				p := auth.RolePolicy{Revision: 1, OwnerID: 1, EveryoneID: 10,
					Roles:   []auth.Role{{ID: 10, Name: "@everyone", Permissions: fixture.Capabilities}, {ID: 30, Name: "Selected", Position: 1}, {ID: 20, Name: "Administrator", Position: 2, Permissions: []auth.Capability{auth.Administrator}}},
					Members: []auth.RoleMember{{UserID: 2, RoleIDs: []int64{20}}, {UserID: 3, RoleIDs: []int64{30}}, {UserID: 4, RoleIDs: []int64{30}}},
					Channels: []auth.ChannelPolicy{{ChannelID: 90, Overrides: exceptions}, {ChannelID: 100, Overrides: presetOverrides},
						{ChannelID: 101, ParentID: 100, Overrides: exceptions}, {ChannelID: 102, ParentID: 101, Synced: true},
						{ChannelID: 103, ParentID: 101}, {ChannelID: 104, ParentID: 103, Synced: true}},
				}
				if baseline == "empty" {
					p.Roles[0].Permissions = nil
				}
				if operation == "customize" {
					p.Channels[2].Synced, p.Channels[2].Overrides = true, nil
				}
				if operation == "move_keep" || operation == "move_sync" {
					p.Channels[2].ParentID, p.Channels[2].Synced, p.Channels[2].Overrides = 90, true, nil
				}
				role := auth.RoleChange{Kind: auth.ChannelAccessSet, ExpectedRevision: 1, Channel: auth.ChannelPolicy{ChannelID: 101, ParentID: 100, Overrides: presetOverrides}}
				tree := auth.ChannelTreeChange{Kind: auth.ChannelMove, ExpectedRevision: 1, ChannelID: 101, ParentID: 100, SyncToParent: operation == "move_sync"}
				creation := operation == "create_custom" || operation == "create_inherit"
				if creation {
					tree = auth.ChannelTreeChange{Kind: auth.ChannelCreate, ExpectedRevision: 1, ParentID: 100, Access: auth.ChannelPolicy{ParentID: 100, Overrides: presetOverrides}}
				}
				if operation == "resync" {
					role.Channel.Synced, role.Channel.Overrides = true, nil
				}
				if operation == "create_inherit" {
					tree.Access.Synced, tree.Access.Overrides = true, nil
				}
				var next auth.RolePolicy
				useTree := creation || operation == "move_keep" || operation == "move_sync"
				if useTree {
					commit := tree
					if creation {
						commit.ChannelID, commit.Access.ChannelID = 200, 200
					}
					next = must(applyTree(p, 1, commit))
				} else {
					next = must(applyRole(p, 1, role))
				}
				changed := []int64{101, 102}
				if creation {
					changed = []int64{200}
				}
				once("Evaluate", pol(next), users, changed, keys(channelCapabilities()))
				once("Evaluate", pol(next), users, []int64{103, 104}, keys(fixture.Capabilities))
				scopes := []int64{101, 102}
				if creation {
					scopes = []int64{0}
				}
				for _, scope := range scopes {
					if useTree {
						previewTree(0, p, 1, tree, scope, users)
					} else {
						previewAccess(0, p, 1, role, scope, users)
					}
				}
				if operation == "customize" {
					parent := auth.RoleChange{Kind: auth.ChannelAccessSet, ExpectedRevision: next.Revision, Channel: auth.ChannelPolicy{ChannelID: 100, Overrides: []auth.RoleOverride{{RoleID: 10, Capability: auth.ViewChannel, Effect: auth.Deny}}}}
					survey(must(applyRole(next, 1, parent)))
				}
			}
		}
	}
}

// rich is a server with every kind of role, member, override and channel.
// Users: 1 owns it and is a member, 2 member with an override of their own,
// 3 moderator and member, 4 administrator, 5 moderator, 6 member and helper,
// denied by name, 7 holds the highest role, which grants nothing, 8 has an
// empty list of roles.
func rich() auth.RolePolicy {
	allow := func(roleID, userID int64, c auth.Capability) auth.RoleOverride {
		return auth.RoleOverride{RoleID: roleID, UserID: userID, Capability: c, Effect: auth.Allow}
	}
	deny := func(roleID, userID int64, c auth.Capability) auth.RoleOverride {
		return auth.RoleOverride{RoleID: roleID, UserID: userID, Capability: c, Effect: auth.Deny}
	}
	return auth.RolePolicy{
		Revision: 7, OwnerID: 1, EveryoneID: 10, DefaultMemberRoleID: 11,
		Roles: []auth.Role{
			{ID: 10, Name: "@everyone", Position: 0, Permissions: []auth.Capability{auth.ViewChannel, auth.ReadHistory, auth.Connect}},
			{ID: 11, Name: "Member", Position: 1, Permissions: []auth.Capability{auth.SendMessages, auth.Speak}},
			{ID: 12, Name: "Helper", Position: 2, Permissions: []auth.Capability{auth.MuteMembers, auth.MoveMembers, auth.ManageMessages}},
			{ID: 13, Name: "Mod", Position: 3, Permissions: []auth.Capability{auth.ManageRoles, auth.ManageChannels, auth.ManageChannelAccess,
				auth.KickMembers, auth.CreateTemporaryChannels, auth.SendMessages, auth.Speak}},
			{ID: 14, Name: "Admin", Position: 4, DeletionProtected: true, Permissions: []auth.Capability{auth.Administrator}},
			{ID: 15, Name: "Top", Position: 5, Hoist: true},
		},
		Members: []auth.RoleMember{{UserID: 1, RoleIDs: []int64{11}}, {UserID: 2, RoleIDs: []int64{11}}, {UserID: 3, RoleIDs: []int64{13, 11}},
			{UserID: 4, RoleIDs: []int64{14}}, {UserID: 5, RoleIDs: []int64{13}}, {UserID: 6, RoleIDs: []int64{11, 12}},
			{UserID: 7, RoleIDs: []int64{15}}, {UserID: 8, RoleIDs: []int64{}}},
		Channels: []auth.ChannelPolicy{
			{ChannelID: 20, Overrides: []auth.RoleOverride{deny(10, 0, auth.ViewChannel), allow(11, 0, auth.ViewChannel), deny(12, 0, auth.SendMessages),
				deny(0, 6, auth.ViewChannel), allow(0, 2, auth.ManageChannelAccess), deny(13, 0, auth.ManageChannels), allow(13, 0, auth.ViewChannel)}},
			{ChannelID: 21, ParentID: 20, Synced: true},
			{ChannelID: 22, ParentID: 21, Synced: true},
			{ChannelID: 23, ParentID: 20, Overrides: []auth.RoleOverride{deny(11, 0, auth.Connect), allow(12, 0, auth.Connect),
				allow(10, 0, auth.SendMessages), deny(0, 3, auth.ManageChannelAccess)}},
			{ChannelID: 24, SystemKind: "home"},
			{ChannelID: 25, SystemKind: "public"},
			{ChannelID: 26, Overrides: []auth.RoleOverride{}},
			{ChannelID: 27, ParentID: 26, Overrides: []auth.RoleOverride{deny(10, 0, auth.ReadHistory), deny(13, 0, auth.ViewChannel)}},
		},
	}
}

var (
	richActors = []int64{1, 4, 3, 5, 2, 6, 7, 8, 0, -1, 99}
	richRoles  = []int64{10, 11, 12, 13, 14, 15}
)

func channelCapabilities() []auth.Capability {
	var result []auth.Capability
	for _, info := range auth.Capabilities() {
		if info.Channel {
			result = append(result, info.Key)
		}
	}
	return result
}

// roleChanges is every kind of role change, by every kind of actor, on
// every kind of target, and the limits of each.
func roleChanges() {
	p := rich()
	survey(p)
	role := func(id int64) auth.Role {
		for _, r := range p.Roles {
			if r.ID == id {
				return r
			}
		}
		return auth.Role{ID: id, Name: "Missing", Position: 1}
	}
	var changes []auth.RoleChange
	var wide []bool
	add := func(c auth.RoleChange) {
		c.ExpectedRevision = p.Revision
		changes, wide = append(changes, c), append(wide, false)
	}
	// sweep adds a change that is one of many of its kind.
	sweep := func(c auth.RoleChange) {
		add(c)
		wide[len(wide)-1] = true
	}
	// Create: each capability alone, none, nil, all, one twice, one unknown.
	created := func(permissions ...auth.Capability) auth.Role {
		return auth.Role{ID: 50, Name: "New", Permissions: permissions}
	}
	add(auth.RoleChange{Kind: auth.RoleCreate, Role: created()})
	add(auth.RoleChange{Kind: auth.RoleCreate, Role: auth.Role{ID: 50, Name: "New", Permissions: []auth.Capability{}}})
	var all []auth.Capability
	for _, info := range auth.Capabilities() {
		sweep(auth.RoleChange{Kind: auth.RoleCreate, Role: created(info.Key)})
		if info.Key != auth.Administrator {
			all = append(all, info.Key)
		}
	}
	add(auth.RoleChange{Kind: auth.RoleCreate, Role: created(all...)})
	add(auth.RoleChange{Kind: auth.RoleCreate, Role: created(auth.Speak, auth.Speak)})
	add(auth.RoleChange{Kind: auth.RoleCreate, Role: created("fly")})
	for _, id := range []int64{-1, 0, 10, 12, 15, math.MaxInt64} {
		add(auth.RoleChange{Kind: auth.RoleCreate, Role: auth.Role{ID: id, Name: "New"}})
	}
	for _, r := range []auth.Role{
		{ID: 50, Name: ""}, {ID: 50, Name: "New", Position: 3}, {ID: 50, Name: "New", DeletionProtected: true},
		{ID: 50, Name: "New", Color: "#12345"}, {ID: 50, Name: "New", Color: "#123456", Icon: "★", Hoist: true, Mentionable: true},
		{ID: 50, Name: "Member"}, {ID: 50, Name: "New", DeletionProtected: true, Permissions: []auth.Capability{auth.Administrator}},
	} {
		add(auth.RoleChange{Kind: auth.RoleCreate, Role: r})
	}
	// Update: each role gets each capability more, loses each, and changes
	// each other field.
	for _, id := range append([]int64{0, 99}, richRoles...) {
		old := role(id)
		for _, info := range auth.Capabilities() {
			if id != 11 && info.Key != auth.Administrator && info.Key != auth.ReadHistory && info.Key != auth.ManageRoles {
				continue
			}
			more := old
			more.Permissions = append(slices.Clone(old.Permissions), info.Key)
			sweep(auth.RoleChange{Kind: auth.RoleUpdate, Role: more})
		}
		for i := range old.Permissions {
			less := old
			less.Permissions = slices.Delete(slices.Clone(old.Permissions), i, i+1)
			sweep(auth.RoleChange{Kind: auth.RoleUpdate, Role: less})
		}
		for _, edit := range []func(r *auth.Role){
			func(r *auth.Role) {},
			func(r *auth.Role) { r.Name = "Renamed" },
			func(r *auth.Role) { r.Name = "@everyone" },
			func(r *auth.Role) { r.Name = "" },
			func(r *auth.Role) { r.Position++ },
			func(r *auth.Role) { r.Position = 0 },
			func(r *auth.Role) {
				r.Color, r.Icon, r.Hoist, r.Mentionable = "#ffffff", "♥", !r.Hoist, !r.Mentionable
			},
			func(r *auth.Role) { r.DeletionProtected = !r.DeletionProtected },
			func(r *auth.Role) { r.Permissions = nil },
			func(r *auth.Role) { r.Permissions = []auth.Capability{"fly"} },
			func(r *auth.Role) { image := iconPNG(4); r.IconImage = &image },
			func(r *auth.Role) { image := "x"; r.IconImage = &image },
			func(r *auth.Role) { image := ""; r.IconImage = &image },
		} {
			edited := old
			edit(&edited)
			one := add
			if id != 12 {
				one = sweep
			}
			one(auth.RoleChange{Kind: auth.RoleUpdate, Role: edited})
			one(auth.RoleChange{Kind: auth.RoleUpdate, Role: edited, KeepDeletionProtection: true})
		}
	}
	for _, id := range append([]int64{-1, 0, 99}, richRoles...) {
		add(auth.RoleChange{Kind: auth.RoleDelete, RoleID: id})
		add(auth.RoleChange{Kind: auth.DefaultMemberRoleSet, RoleID: id})
	}
	for _, user := range []int64{-1, 0, 1, 2, 4, 8, 99, math.MaxInt64} {
		add(auth.RoleChange{Kind: auth.OwnerTransfer, UserID: user})
	}
	// Reorder: every order of the roles, and lists that are no order.
	var orders func(prefix, rest []int64)
	orders = func(prefix, rest []int64) {
		if len(rest) == 0 {
			sweep(auth.RoleChange{Kind: auth.RolesReorder, RoleIDs: slices.Clone(prefix)})
		}
		for i := range rest {
			orders(append(prefix, rest[i]), slices.Delete(slices.Clone(rest), i, i+1))
		}
	}
	orders([]int64{10}, richRoles[1:])
	for _, ids := range [][]int64{nil, {}, {10}, {11, 10, 12, 13, 14, 15}, {10, 11, 12, 13, 14}, {10, 11, 12, 13, 14, 15, 15}, {10, 11, 12, 13, 14, 14},
		{10, 11, 12, 13, 14, 99}, {10, 10, 12, 13, 14, 15}} {
		add(auth.RoleChange{Kind: auth.RolesReorder, RoleIDs: ids})
	}
	// Members: every set of roles for every kind of member.
	for _, user := range []int64{-1, 0, 1, 2, 3, 4, 6, 8, 9} {
		for set := 0; set < 1<<5; set++ {
			if user < 2 && set%7 != 0 {
				continue
			}
			ids := []int64{}
			for i, id := range richRoles[1:] {
				if set&(1<<i) != 0 {
					ids = append(ids, id)
				}
			}
			sweep(auth.RoleChange{Kind: auth.MemberRolesSet, UserID: user, RoleIDs: ids})
		}
		add(auth.RoleChange{Kind: auth.MemberRolesSet, UserID: user})
		for _, ids := range [][]int64{{10}, {11, 10}, {12, 11}, {99}, {0}, {11, 11}, {11, 12, 13, 14, 15, 10}, {11, 12, 13, 14, 15, 10, 99}} {
			if user == 2 {
				add(auth.RoleChange{Kind: auth.MemberRolesSet, UserID: user, RoleIDs: ids})
			} else {
				sweep(auth.RoleChange{Kind: auth.MemberRolesSet, UserID: user, RoleIDs: ids})
			}
		}
	}
	add(auth.RoleChange{Kind: auth.MemberRolesSet, UserID: 2, RoleIDs: []int64{11}, MemberUniqueID: "guest"})
	for _, kind := range []auth.RoleChangeKind{"", "unknown", "Role_Create", "channel_move"} {
		add(auth.RoleChange{Kind: kind, RoleID: 11, UserID: 2, Role: role(11)})
	}
	for _, actor := range richActors {
		for i, change := range changes {
			// The owner gets every change that is not one of many of its
			// kind, the administrator and a moderator a fifth of them, the
			// others one in 17; of the many, one in 17, one in 37 and one in
			// 199. A deletion, a new owner and a new default role go to the
			// three whole and to the others by a fifth.
			first := actor == 1 || actor == 4 || actor == 3
			var print bool
			switch {
			case change.Kind == auth.RoleDelete || change.Kind == auth.OwnerTransfer || change.Kind == auth.DefaultMemberRoleSet:
				print = first || thin(5)
			case !wide[i]:
				print = actor == 1 || (first && thin(5)) || (!first && thin(17))
			case actor == 1:
				print = thin(17)
			case first:
				print = thin(37)
			default:
				print = thin(199)
			}
			if print {
				applyRole(p, actor, change)
			}
		}
	}
	// What the thinning above may leave out: changes of the kinds that have
	// many, by the administrator and by a moderator.
	for _, actor := range []int64{4, 3} {
		for _, order := range [][]int64{{10, 12, 11, 13, 14, 15}, {10, 11, 13, 12, 14, 15}, {10, 11, 12, 13, 15, 14}} {
			applyRole(p, actor, auth.RoleChange{Kind: auth.RolesReorder, RoleIDs: order, ExpectedRevision: 7})
		}
		for _, ids := range [][]int64{{11, 12}, {12}, {11, 13}} {
			applyRole(p, actor, auth.RoleChange{Kind: auth.MemberRolesSet, UserID: 2, RoleIDs: ids, ExpectedRevision: 7})
		}
	}
	// And the ways the owner's change of a role or of a channel is refused.
	for _, c := range []struct {
		id   int64
		more auth.Capability
	}{{10, auth.Administrator}, {10, auth.ReadHistory}, {11, auth.Administrator}, {11, auth.Speak}, {13, auth.ManageRoles}, {14, auth.Administrator}} {
		more := role(c.id)
		more.Permissions = append(slices.Clone(more.Permissions), c.more)
		applyRole(p, 1, auth.RoleChange{Kind: auth.RoleUpdate, Role: more, ExpectedRevision: 7})
	}
	applyRole(p, 2, auth.RoleChange{Kind: "unknown", RoleID: 11, UserID: 2, Role: role(11), ExpectedRevision: 7})
	top := p.Channels[0]
	top.Synced = true
	applyRole(p, 1, auth.RoleChange{Kind: auth.ChannelAccessSet, Channel: top, ExpectedRevision: 7})
	for _, revision := range []int64{-1, 0, 6, 8, math.MaxInt64} {
		applyRole(p, 1, auth.RoleChange{Kind: auth.RoleDelete, RoleID: 12, ExpectedRevision: revision})
	}
	// Go's revision wraps at the largest value.
	last := rich()
	last.Revision = math.MaxInt64
	applyRole(last, 1, auth.RoleChange{Kind: auth.RoleDelete, RoleID: 12, ExpectedRevision: math.MaxInt64})
	applyTree(last, 1, auth.ChannelTreeChange{Kind: auth.ChannelDelete, ChannelID: 26, ExpectedRevision: math.MaxInt64})
	last = rich()
	last.Roles[5].Position = math.MaxInt64
	once("EvaluatorPolicy", pol(last))
	applyRole(last, 1, auth.RoleChange{Kind: auth.RoleCreate, Role: auth.Role{ID: 50, Name: "New"}, ExpectedRevision: 7})
	// A policy that is not valid is not changed.
	broken := rich()
	broken.OwnerID = 0
	applyRole(broken, 1, auth.RoleChange{Kind: auth.RoleDelete, RoleID: 12, ExpectedRevision: 7})
	applyTree(broken, 1, auth.ChannelTreeChange{Kind: auth.ChannelDelete, ChannelID: 26, ExpectedRevision: 7})
	// 250 roles are the most.
	for _, count := range []int{249, 250} {
		many := auth.RolePolicy{Revision: 1, OwnerID: 1, EveryoneID: 10, Roles: []auth.Role{{ID: 10, Name: "@everyone"}}}
		for i := 1; i < count; i++ {
			many.Roles = append(many.Roles, auth.Role{ID: int64(10 + i), Name: fmt.Sprint("Role ", i), Position: i})
		}
		applyRole(many, 1, auth.RoleChange{Kind: auth.RoleCreate, Role: auth.Role{ID: 5, Name: "New"}, ExpectedRevision: 1})
	}
	many := auth.RolePolicy{Revision: 1, OwnerID: 1, EveryoneID: 10, Roles: []auth.Role{{ID: 10, Name: "@everyone"}}}
	for i := 1; i <= 250; i++ {
		many.Roles = append(many.Roles, auth.Role{ID: int64(10 + i), Name: fmt.Sprint("Role ", i), Position: i})
	}
	once("EvaluatorPolicy", pol(many))

	// Channel access: each override alone, by those who manage the channel
	// and those who do not, and each field of a draft.
	var drafts []auth.ChannelPolicy
	for _, id := range []int64{20, 21, 23, 26, 27} {
		var old auth.ChannelPolicy
		for _, c := range p.Channels {
			if c.ChannelID == id {
				old = c
			}
		}
		for _, roleID := range []int64{10, 11, 13, 14} {
			for i, capability := range channelCapabilities() {
				for j, effect := range []auth.OverrideEffect{auth.Allow, auth.Deny} {
					if id == 23 || (id+int64(i+j))%5 == 0 || capability == auth.ViewChannel {
						draft := old
						draft.Synced = false
						draft.Overrides = append(slices.Clone(old.Overrides), auth.RoleOverride{RoleID: roleID, Capability: capability, Effect: effect})
						drafts = append(drafts, draft)
					}
				}
			}
		}
		for _, user := range []int64{1, 2, 3, 6, 9} {
			for _, effect := range []auth.OverrideEffect{auth.Allow, auth.Deny} {
				for _, capability := range []auth.Capability{auth.ViewChannel, auth.Speak, auth.ManageChannelAccess} {
					draft := old
					draft.Synced = false
					draft.Overrides = append(slices.Clone(old.Overrides), auth.RoleOverride{UserID: user, Capability: capability, Effect: effect})
					drafts = append(drafts, draft)
				}
			}
		}
		for i := range old.Overrides {
			draft := old
			draft.Overrides = slices.Delete(slices.Clone(old.Overrides), i, i+1)
			drafts = append(drafts, draft)
		}
		for _, edit := range []func(c *auth.ChannelPolicy){
			func(c *auth.ChannelPolicy) {},
			func(c *auth.ChannelPolicy) { c.Synced = !c.Synced },
			func(c *auth.ChannelPolicy) { c.Synced, c.Overrides = true, nil },
			func(c *auth.ChannelPolicy) { c.Synced, c.Overrides = false, nil },
			func(c *auth.ChannelPolicy) { c.Synced, c.Overrides = false, []auth.RoleOverride{} },
			func(c *auth.ChannelPolicy) { c.ParentID = 0 },
			func(c *auth.ChannelPolicy) { c.ParentID = 26 },
			func(c *auth.ChannelPolicy) { c.SystemKind = "home" },
			func(c *auth.ChannelPolicy) {
				c.Synced, c.Overrides = false, []auth.RoleOverride{{RoleID: 10, Capability: auth.ManageRoles, Effect: auth.Allow}}
			},
		} {
			draft := old
			edit(&draft)
			drafts = append(drafts, draft)
		}
	}
	drafts = append(drafts, auth.ChannelPolicy{ChannelID: 24}, auth.ChannelPolicy{ChannelID: 25, Overrides: []auth.RoleOverride{{RoleID: 10, Capability: auth.Speak, Effect: auth.Deny}}},
		auth.ChannelPolicy{ChannelID: 99}, auth.ChannelPolicy{}, auth.ChannelPolicy{ChannelID: -1})
	for _, actor := range []int64{1, 4, 3, 5, 2, 6, 0} {
		for i, draft := range drafts {
			// The last five are no draft of a channel of the policy.
			first := actor == 1 || actor == 4 || actor == 3
			if (i >= len(drafts)-5 && first) || (actor == 1 && thin(17)) || (actor != 1 && first && thin(37)) || (!first && thin(199)) {
				applyRole(p, actor, auth.RoleChange{Kind: auth.ChannelAccessSet, Channel: draft, ExpectedRevision: p.Revision})
			}
		}
	}
	// What changing the policy takes away from readers.
	before := pol(p)
	revoked := func(edit func(p *auth.RolePolicy)) {
		after := rich()
		edit(&after)
		once("RevokedReadScopes", before, pol(after))
		once("RevokedReadScopes", pol(after), before)
	}
	for i := range p.Roles {
		revoked(func(p *auth.RolePolicy) { p.Roles[i].Permissions = nil })
		revoked(func(p *auth.RolePolicy) {
			p.Roles[i].Permissions = append(p.Roles[i].Permissions, auth.ManageMessages, auth.DownloadFiles)
		})
	}
	for i := range p.Members {
		revoked(func(p *auth.RolePolicy) { p.Members = slices.Delete(p.Members, i, i+1) })
	}
	for i := range p.Channels {
		revoked(func(p *auth.RolePolicy) { p.Channels[i].Overrides = nil })
		revoked(func(p *auth.RolePolicy) {
			p.Channels[i].Overrides = append(p.Channels[i].Overrides, auth.RoleOverride{RoleID: 11, Capability: auth.ReadHistory, Effect: auth.Deny})
		})
		revoked(func(p *auth.RolePolicy) {
			p.Channels[i].Overrides = append(p.Channels[i].Overrides, auth.RoleOverride{UserID: 77, Capability: auth.ViewChannel, Effect: auth.Deny})
		})
		if p.Channels[i].ParentID != 0 {
			revoked(func(p *auth.RolePolicy) { p.Channels[i].Synced = !p.Channels[i].Synced })
		}
	}
	revoked(func(p *auth.RolePolicy) { p.Channels = p.Channels[:6] })
	revoked(func(p *auth.RolePolicy) { p.OwnerID = 2 })
	revoked(func(p *auth.RolePolicy) {})
	// A policy that is not valid makes no evaluator.
	once("RevokedReadScopes", before, pol(broken))
	once("RevokedReadScopes", pol(broken), before)
}

// channelChanges is every kind of change of the tree of channels.
func channelChanges() {
	p := rich()
	ids := []int64{-1, 0, 20, 21, 22, 23, 24, 25, 26, 27, 99}
	actors := []int64{1, 4, 3, 5, 2, 6, 0}
	for _, actor := range actors {
		for _, id := range ids {
			for _, kind := range []auth.ChannelChangeKind{auth.ChannelDelete, auth.ChannelEdit, "", "channel_rename"} {
				if actor == 1 || actor == 3 || thin(7) {
					applyTree(p, actor, auth.ChannelTreeChange{Kind: kind, ChannelID: id, ExpectedRevision: 7})
				}
			}
			for i, parent := range ids {
				for j, sync := range []bool{false, true} {
					if (actor == 3 || (i+j+int(actor))%5 == 0) && thin(13) {
						applyTree(p, actor, auth.ChannelTreeChange{Kind: auth.ChannelMove, ChannelID: id, ParentID: parent, SyncToParent: sync, ExpectedRevision: 7})
					}
				}
			}
		}
		for i, parent := range ids {
			for j, temporary := range []bool{false, true} {
				if actor != 3 && (i+j+int(actor))%5 != 0 {
					continue
				}
				for _, access := range []auth.ChannelPolicy{
					{ChannelID: 200, ParentID: parent, Synced: true},
					{ChannelID: 200, ParentID: parent},
					{ChannelID: 200, ParentID: parent, Overrides: []auth.RoleOverride{}},
					{ChannelID: 200, ParentID: parent, Overrides: []auth.RoleOverride{{RoleID: 10, Capability: auth.Speak, Effect: auth.Deny}}},
					{ChannelID: 200, ParentID: parent, Overrides: []auth.RoleOverride{{RoleID: 11, Capability: auth.ViewChannel, Effect: auth.Allow}}},
					{ChannelID: 200, ParentID: parent, Overrides: []auth.RoleOverride{{RoleID: 14, Capability: auth.Speak, Effect: auth.Deny}}},
					{ChannelID: 200, ParentID: parent, Overrides: []auth.RoleOverride{{UserID: 2, Capability: auth.ManageChannels, Effect: auth.Allow}}},
					{ChannelID: 200, ParentID: parent, Synced: true, Overrides: []auth.RoleOverride{{RoleID: 10, Capability: auth.Speak, Effect: auth.Deny}}},
					{ChannelID: 200, ParentID: parent, SystemKind: "home"},
					{ChannelID: 201, ParentID: parent},
					{ChannelID: 200, ParentID: 26},
				} {
					if thin(13) {
						applyTree(p, actor, auth.ChannelTreeChange{Kind: auth.ChannelCreate, ChannelID: 200, ParentID: parent, Temporary: temporary, Access: access, ExpectedRevision: 7})
					}
				}
			}
		}
	}
	order := int32(3)
	for _, kind := range []auth.ChannelChangeKind{auth.ChannelMove, auth.ChannelCreate, auth.ChannelEdit, auth.ChannelDelete, ""} {
		applyTree(p, 1, auth.ChannelTreeChange{Kind: kind, ChannelID: 27, ParentID: 26, OrderIndex: &order, ExpectedRevision: 7})
		applyTree(p, 0, auth.ChannelTreeChange{Kind: kind, ChannelID: 27, ParentID: 26, OrderIndex: &order, ExpectedRevision: 8})
	}
	for _, revision := range []int64{-1, 0, 6, 8} {
		applyTree(p, 1, auth.ChannelTreeChange{Kind: auth.ChannelDelete, ChannelID: 26, ExpectedRevision: revision})
	}
	// A chain of 64 channels is the deepest.
	for _, depth := range []int64{62, 63, 64, 65} {
		deep := auth.RolePolicy{Revision: 1, OwnerID: 1, EveryoneID: 10, Roles: []auth.Role{{ID: 10, Name: "@everyone"}}}
		for id := int64(1); id <= depth; id++ {
			deep.Channels = append(deep.Channels, auth.ChannelPolicy{ChannelID: id, ParentID: id - 1})
		}
		deep.Channels = append(deep.Channels, auth.ChannelPolicy{ChannelID: 500}, auth.ChannelPolicy{ChannelID: 501, ParentID: 500})
		applyTree(deep, 1, auth.ChannelTreeChange{Kind: auth.ChannelCreate, ChannelID: 600, ParentID: depth, Access: auth.ChannelPolicy{ChannelID: 600, ParentID: depth, Synced: true}, ExpectedRevision: 1})
		applyTree(deep, 1, auth.ChannelTreeChange{Kind: auth.ChannelMove, ChannelID: 500, ParentID: depth, ExpectedRevision: 1})
		applyTree(deep, 1, auth.ChannelTreeChange{Kind: auth.ChannelMove, ChannelID: 501, ParentID: depth, ExpectedRevision: 1})
		applyTree(deep, 1, auth.ChannelTreeChange{Kind: auth.ChannelEdit, ChannelID: 500, ExpectedRevision: 1})
		applyTree(deep, 1, auth.ChannelTreeChange{Kind: auth.ChannelDelete, ChannelID: 500, ExpectedRevision: 1})
	}
}

// previews is what a draft would change, in each scope, for each kind of
// actor and each list of users.
func previews() {
	p := rich()
	everybody := []int64{0, 1, 2, 3, 6, 8}
	most := make([]int64, 101)
	for i := range most {
		most[i] = int64(i)
	}
	lists := [][]int64{everybody, nil, {}, {0}, {2, 2}, {-1}, {math.MaxInt64}, most, append(slices.Clone(most), 101)}
	hide := []auth.RoleOverride{{RoleID: 10, Capability: auth.ViewChannel, Effect: auth.Deny}}
	open := []auth.RoleOverride{{RoleID: 10, Capability: auth.ViewChannel, Effect: auth.Allow}, {RoleID: 10, Capability: auth.Speak, Effect: auth.Allow}}
	for _, actor := range []int64{1, 4, 3, 2, 6, 0, -1} {
		everybody := everybody
		if actor != 1 && actor != 3 {
			everybody = []int64{0, 2, 6}
		}
		for _, draft := range []auth.ChannelPolicy{
			{ChannelID: 20, Overrides: hide}, {ChannelID: 20, Overrides: open}, {ChannelID: 20},
			{ChannelID: 21, ParentID: 20, Overrides: open}, {ChannelID: 23, ParentID: 20, Synced: true}, {ChannelID: 23, ParentID: 20, Overrides: hide},
			{ChannelID: 26, Overrides: hide}, {ChannelID: 27, ParentID: 26, Synced: true}, {ChannelID: 27, Overrides: open},
			{ChannelID: 24, Overrides: hide}, {ChannelID: 99}, {ChannelID: 0}, {ChannelID: -1},
		} {
			change := auth.RoleChange{Kind: auth.ChannelAccessSet, Channel: draft, ExpectedRevision: 7}
			for i, scope := range []int64{0, 21, 22, 23, 99, -1} {
				if actor != 1 && actor != 3 && (i+int(actor))%2 == 0 {
					continue
				}
				if thin(9) {
					previewAccess(0, p, actor, change, scope, everybody)
				}
			}
		}
		for _, change := range []auth.ChannelTreeChange{
			{Kind: auth.ChannelMove, ChannelID: 20, ParentID: 26}, {Kind: auth.ChannelMove, ChannelID: 20, ParentID: 26, SyncToParent: true},
			{Kind: auth.ChannelMove, ChannelID: 23, ParentID: 0}, {Kind: auth.ChannelMove, ChannelID: 23, ParentID: 27, SyncToParent: true},
			{Kind: auth.ChannelMove, ChannelID: 27, ParentID: 20, SyncToParent: true}, {Kind: auth.ChannelMove, ChannelID: 26, ParentID: 27},
			{Kind: auth.ChannelMove, ChannelID: 24, ParentID: 26}, {Kind: auth.ChannelMove, ChannelID: 99}, {Kind: auth.ChannelMove},
		} {
			change.ExpectedRevision = 7
			for i, scope := range []int64{0, 21, 22, 27, -1} {
				if actor != 1 && actor != 3 && (i+int(actor))%2 == 0 {
					continue
				}
				if thin(9) {
					previewTree(0, p, actor, change, scope, everybody)
				}
			}
		}
		for _, parent := range []int64{0, 20, 21, 23, 24, 25, 26, 27, 99, -1} {
			for _, access := range []auth.ChannelPolicy{{ParentID: parent, Synced: true}, {ParentID: parent}, {ParentID: parent, Overrides: hide},
				{ParentID: parent, Overrides: open}, {ParentID: 26, Synced: true}} {
				if actor != 1 && actor != 3 && (int(parent)+int(actor))%2 == 0 {
					continue
				}
				for _, temporary := range []bool{false, parent == 26} {
					if !thin(9) {
						continue
					}
					previewTree(0, p, actor, auth.ChannelTreeChange{Kind: auth.ChannelCreate, ParentID: parent, Temporary: temporary, Access: access, ExpectedRevision: 7}, 0, everybody)
				}
			}
		}
	}
	// Each field a preview does not take, and each list of users and context.
	same := auth.RoleChange{Kind: auth.ChannelAccessSet, Channel: auth.ChannelPolicy{ChannelID: 26, Overrides: hide}, ExpectedRevision: 7}
	move := auth.ChannelTreeChange{Kind: auth.ChannelMove, ChannelID: 27, ParentID: 20, ExpectedRevision: 7}
	create := auth.ChannelTreeChange{Kind: auth.ChannelCreate, ParentID: 26, Access: auth.ChannelPolicy{ParentID: 26, Overrides: hide}, ExpectedRevision: 7}
	for _, state := range contexts {
		for _, users := range lists {
			previewAccess(state, p, 1, same, 0, users)
			previewTree(state, p, 1, move, 0, users)
			// The longest list goes to the two above: its answer is long.
			if len(users) != len(most) {
				previewTree(state, p, 1, create, 0, users)
			}
		}
	}
	order := int32(0)
	for _, edit := range []func(c *auth.ChannelTreeChange){
		func(c *auth.ChannelTreeChange) { c.Temporary = true },
		func(c *auth.ChannelTreeChange) { c.Access.ChannelID = 27 },
		func(c *auth.ChannelTreeChange) { c.Access.ChannelID = 300 },
		func(c *auth.ChannelTreeChange) { c.ChannelID = 300 },
		func(c *auth.ChannelTreeChange) { c.Access.ParentID = 20 },
		func(c *auth.ChannelTreeChange) { c.Access.Synced = true },
		func(c *auth.ChannelTreeChange) { c.Access.Overrides = hide },
		func(c *auth.ChannelTreeChange) { c.Access.Overrides = []auth.RoleOverride{} },
		func(c *auth.ChannelTreeChange) { c.Access.SystemKind = "home" },
		func(c *auth.ChannelTreeChange) { c.SyncToParent = true },
		func(c *auth.ChannelTreeChange) { c.OrderIndex = &order },
		func(c *auth.ChannelTreeChange) { c.ExpectedRevision = 8 },
		func(c *auth.ChannelTreeChange) { c.Kind = auth.ChannelEdit },
		func(c *auth.ChannelTreeChange) { c.Kind = auth.ChannelDelete },
		func(c *auth.ChannelTreeChange) { c.Kind = "" },
	} {
		for _, change := range []auth.ChannelTreeChange{move, create} {
			change.Access.Overrides = slices.Clone(change.Access.Overrides)
			edit(&change)
			previewTree(0, p, 1, change, 0, everybody)
			previewTree(0, p, 1, change, 27, everybody)
		}
	}
	for _, kind := range []auth.RoleChangeKind{auth.RoleCreate, auth.RoleUpdate, auth.RoleDelete, auth.RolesReorder, auth.MemberRolesSet, auth.DefaultMemberRoleSet, auth.OwnerTransfer, ""} {
		change := same
		change.Kind = kind
		previewAccess(0, p, 1, change, 0, everybody)
	}
	change := same
	change.ExpectedRevision = 8
	previewAccess(0, p, 1, change, 0, everybody)
	change = same
	change.MemberUniqueID = "guest"
	previewAccess(0, p, 1, change, 0, everybody)
	// A policy that is not valid, and one whose channels have every id up to 300.
	broken := rich()
	broken.OwnerID = 0
	previewAccess(0, broken, 1, same, 0, everybody)
	previewTree(0, broken, 1, move, 0, everybody)
	previewTree(0, broken, 1, create, 0, everybody)
	full := auth.RolePolicy{Revision: 7, OwnerID: 1, EveryoneID: 10, Roles: []auth.Role{{ID: 10, Name: "@everyone", Permissions: []auth.Capability{auth.ViewChannel}}}}
	for id := int64(1); id <= 300; id++ {
		full.Channels = append(full.Channels, auth.ChannelPolicy{ChannelID: id})
	}
	create.Access.Overrides = hide
	previewTree(0, full, 1, create, 0, []int64{0, 1})
}

func failure(kind int, text string) m { return m{"Kind": kind, "Text": text} }

// authorities is lives of an Authority: the ones the tests of the package
// lead, and then each method in each state an Authority can be in.
func authorities() {
	fixture := roleFixture()
	script := func(first auth.RolePolicy, steps ...m) { once("Authority", pol(first), steps) }
	remove := rch(auth.RoleChange{Kind: auth.RoleDelete, RoleID: 20, ExpectedRevision: 1})
	access := func(user, channel int64, capability auth.Capability) m {
		return m{"Op": 1, "ActorID": user, "ChannelID": channel, "Capability": string(capability)}
	}
	store := func(p auth.RolePolicy) m { return m{"Op": 0, "HasPolicy": true, "Policy": pol(p)} }
	refresh := func(user int64, answer ...bool) m {
		step := m{"Op": 11, "AdmittedUserID": user}
		if len(answer) > 0 {
			step["HasNoLiveSession"], step["NoLiveSession"] = true, answer[0]
		}
		return step
	}
	with := func(step m, more m) m {
		result := m{}
		for key, value := range step {
			result[key] = value
		}
		for key, value := range more {
			result[key] = value
		}
		return result
	}

	// authority_test.go
	registered := roleFixture()
	registered.DefaultMemberRoleID = 20
	joined := roleFixture()
	joined.DefaultMemberRoleID = 20
	joined.Members = append(joined.Members, auth.RoleMember{UserID: 5, RoleIDs: []int64{20}})
	promoted := roleFixture()
	promoted.DefaultMemberRoleID = 20
	promoted.Members = append(promoted.Members, auth.RoleMember{UserID: 5, RoleIDs: []int64{20}})
	promoted.Members[1].RoleIDs = []int64{20, 30}
	script(registered, refresh(0), store(joined), refresh(5, true), access(5, 102, auth.SendMessages), refresh(5, true), store(promoted), refresh(5, true))
	hidden := roleFixture()
	hidden.DefaultMemberRoleID = 20
	hidden.Channels[2].Overrides = []auth.RoleOverride{{RoleID: 20, Capability: auth.ViewChannel, Effect: auth.Deny}}
	hiddenJoined := hidden
	hiddenJoined.Members = append(slices.Clone(hidden.Members), auth.RoleMember{UserID: 5, RoleIDs: []int64{20}})
	script(hidden, store(hiddenJoined), refresh(5, true))
	script(registered, store(joined), refresh(5, false))
	denied := failure(1, "integration admission unavailable")
	script(fixture, m{"Op": 7, "ActorID": 1, "Change": remove, "HasValidate": true, "Validate": denied}, m{"Op": 5},
		m{"Op": 7, "ActorID": 1, "Change": remove, "HasValidate": true})
	silent := fixture.Roles[0]
	silent.Permissions = nil
	script(fixture, access(3, 102, auth.ViewChannel), m{"Op": 6, "ActorID": 1, "Change": rch(auth.RoleChange{Kind: auth.RoleUpdate, Role: silent, ExpectedRevision: 1})},
		access(3, 102, auth.ViewChannel))
	script(fixture, m{"Op": 6, "ActorID": 1, "Change": remove, "Reconcile": failure(1, "key rotation failed")}, access(1, 102, auth.ViewChannel),
		store(fixture), m{"Op": 10}, store(must(auth.ApplyRoleChange(fixture, 1, auth.RoleChange{Kind: auth.RoleDelete, RoleID: 20, ExpectedRevision: 1}))),
		m{"Op": 10}, access(1, 102, auth.ViewChannel))
	script(fixture, m{"Op": 6, "ActorID": 1, "Change": remove, "CancelInCommit": true}, access(1, 102, auth.ViewChannel))

	// authority_packet_gate_test.go, as far as one thread goes
	script(fixture, m{"Op": 4, "Nested": true}, m{"Op": 3}, m{"Op": 2}, m{"Op": 4})

	// lifecycle_test.go
	deleted := must(auth.ApplyChannelTreeChange(fixture, 1, auth.ChannelTreeChange{Kind: auth.ChannelDelete, ExpectedRevision: 1, ChannelID: 102}))
	script(fixture, m{"Op": 8, "ExpectedRevision": 1, "Commit": failure(2, "")}, m{"Op": 5})
	script(fixture, m{"Op": 8, "ExpectedRevision": 1, "HasPolicy": true, "Policy": pol(deleted)}, access(3, 102, auth.ViewChannel))
	script(fixture, m{"Op": 8, "ExpectedRevision": 1, "HasPolicy": true, "Policy": pol(deleted), "Commit": failure(1, "state mirroring failed after commit")},
		m{"Op": 2}, store(fixture), m{"Op": 10}, store(deleted), m{"Op": 10}, m{"Op": 2})
	script(fixture, m{"Op": 8, "ExpectedRevision": 0, "HasPolicy": true, "Policy": pol(deleted)}, m{"Op": 5})
	script(fixture, m{"Op": 0, "Storage": failure(7, "ambiguous commit")}, m{"Op": 6, "ActorID": 1, "Change": remove}, m{"Op": 10}, m{"Op": 5})

	// A first policy that is not valid makes no Authority.
	broken := roleFixture()
	broken.OwnerID = 0
	script(broken, m{"Op": 5})
	script(auth.RolePolicy{})

	// Each method in each state. The states: open; closed by a failed
	// reconciliation; closed by a commit nobody knows the end of; closed by
	// storage that does not answer; open with newer storage.
	removed := must(auth.ApplyRoleChange(fixture, 1, auth.RoleChange{Kind: auth.RoleDelete, RoleID: 20, ExpectedRevision: 1}))
	older := roleFixture()
	older.Revision = 0
	newer := roleFixture()
	newer.Revision = 5
	newer.Members = newer.Members[:2]
	invalid := roleFixture()
	invalid.Revision, invalid.EveryoneID = 5, 99
	states := [][]m{
		{},
		{{"Op": 6, "ActorID": 1, "Change": remove, "Reconcile": failure(1, "key rotation failed")}},
		{{"Op": 0, "Storage": failure(7, "ambiguous commit")}, {"Op": 6, "ActorID": 1, "Change": remove}, {"Op": 0}},
		{{"Op": 0, "Storage": failure(1, "database is gone")}, {"Op": 10}, {"Op": 0}},
		{store(newer)},
	}
	failures := []m{failure(0, ""), failure(1, "it failed"), failure(1, ""), failure(2, ""), failure(3, ""), failure(4, ""), failure(5, ""), failure(6, "")}
	var probes []m
	for _, state := range contexts {
		for _, op := range []int{1, 2, 3, 4, 5, 10} {
			probes = append(probes, with(access(3, 102, auth.ViewChannel), m{"Op": op, "Ctx": state}))
		}
		probes = append(probes, m{"Op": 4, "Ctx": state, "Nested": true},
			m{"Op": 6, "Ctx": state, "ActorID": 1, "Change": remove},
			m{"Op": 7, "Ctx": state, "ActorID": 1, "Change": remove, "HasValidate": true},
			m{"Op": 7, "Ctx": state, "ActorID": 1, "Change": remove},
			m{"Op": 8, "Ctx": state, "ExpectedRevision": 1, "HasPolicy": true, "Policy": pol(deleted)},
			m{"Op": 9, "Ctx": state, "ExpectedRevision": 1, "HasPolicy": true, "Policy": pol(deleted), "HasValidate": true},
			m{"Op": 9, "Ctx": state, "ExpectedRevision": 1, "HasPolicy": true, "Policy": pol(deleted)},
			with(refresh(0), m{"Ctx": state}), with(refresh(5, true), m{"Ctx": state}))
	}
	for _, f := range failures[1:] {
		for _, op := range []int{1, 2, 3, 4} {
			probes = append(probes, with(access(1, 100, auth.ViewChannel), m{"Op": op, "Effect": f, "Nested": true}))
		}
		probes = append(probes,
			m{"Op": 7, "ActorID": 1, "Change": remove, "HasValidate": true, "Validate": f},
			m{"Op": 9, "ExpectedRevision": 1, "HasPolicy": true, "Policy": pol(deleted), "HasValidate": true, "Validate": f},
			m{"Op": 6, "ActorID": 1, "Change": remove, "Reconcile": f},
			m{"Op": 8, "ExpectedRevision": 1, "HasPolicy": true, "Policy": pol(deleted), "Reconcile": f},
			m{"Op": 10, "Reconcile": f})
		for _, committed := range []any{nil, deleted, fixture, older, newer, invalid} {
			step := m{"Op": 8, "ExpectedRevision": 1, "Commit": f}
			if p, ok := committed.(auth.RolePolicy); ok {
				step["HasPolicy"], step["Policy"] = true, pol(p)
			}
			probes = append(probes, step)
		}
	}
	for _, committed := range []auth.RolePolicy{fixture, older, newer, invalid, {}} {
		probes = append(probes, m{"Op": 8, "ExpectedRevision": 1, "HasPolicy": true, "Policy": pol(committed)})
	}
	probes = append(probes, m{"Op": 8, "ExpectedRevision": 1}, m{"Op": 8, "ExpectedRevision": 2, "HasPolicy": true, "Policy": pol(deleted)},
		m{"Op": 8, "ExpectedRevision": 5, "HasPolicy": true, "Policy": pol(deleted)})
	// Access: who may, where, and what for.
	for _, user := range []int64{-1, 0, 1, 2, 3, 4, 99} {
		for _, channel := range []int64{0, 100, 101, 102, 999} {
			for _, capability := range []auth.Capability{auth.ViewChannel, auth.SendMessages, auth.ManageRoles, "fly"} {
				if thin(4) {
					probes = append(probes, access(user, channel, capability))
				}
			}
		}
	}
	// Role changes through the storage: by whom, and what the storage says.
	for _, actor := range []int64{0, 1, 2, 3, 4} {
		for _, change := range []auth.RoleChange{
			{Kind: auth.RoleDelete, RoleID: 20, ExpectedRevision: 1}, {Kind: auth.RoleDelete, RoleID: 20, ExpectedRevision: 2},
			{Kind: auth.RoleDelete, RoleID: 20, ExpectedRevision: 5}, {Kind: auth.RoleDelete, RoleID: 10, ExpectedRevision: 1},
			{Kind: auth.MemberRolesSet, UserID: 3, RoleIDs: []int64{20, 30}, ExpectedRevision: 1}, {Kind: "unknown", ExpectedRevision: 1},
		} {
			probes = append(probes, m{"Op": 6, "ActorID": actor, "Change": rch(change)})
		}
	}
	for _, f := range append(failures[1:], failure(7, "ambiguous commit")) {
		probes = append(probes, m{"Op": 6, "ActorID": 1, "Change": remove, "Before": m{"Op": 0, "Storage": f}},
			m{"Op": 10, "Before": m{"Op": 0, "Storage": f}}, with(refresh(5, true), m{"Before": m{"Op": 0, "Storage": f}}))
	}
	probes = append(probes, m{"Op": 6, "ActorID": 1, "Change": remove, "CancelInCommit": true},
		m{"Op": 6, "ActorID": 1, "Change": remove, "CancelInCommit": true, "Reconcile": failure(1, "key rotation failed")},
		m{"Op": 6, "ActorID": 2, "Change": remove, "CancelInCommit": true})
	// Refreshing: what the storage has now, who is admitted, and whether
	// they have a session.
	stored := []auth.RolePolicy{fixture, registered, joined, promoted, removed, older, newer, invalid, hiddenJoined}
	two := joined
	two.Members = append(slices.Clone(joined.Members), auth.RoleMember{UserID: 6, RoleIDs: []int64{20}})
	other := joined
	other.Members = append(slices.Clone(registered.Members), auth.RoleMember{UserID: 5, RoleIDs: []int64{30}})
	renamed := joined
	renamed.Roles = slices.Clone(joined.Roles)
	renamed.Roles[1].Name = "Renamed"
	first := joined
	first.Members = append([]auth.RoleMember{{UserID: 5, RoleIDs: []int64{20}}}, registered.Members...)
	stored = append(stored, two, other, renamed, first)
	for _, p := range stored {
		for _, user := range []int64{-1, 0, 5, 6, 3} {
			// The user the tests admit, and a quarter of the others.
			if user != 5 && !thin(4) {
				continue
			}
			probes = append(probes, with(refresh(user), m{"Before": store(p)}), with(refresh(user, true), m{"Before": store(p)}),
				with(refresh(user, false), m{"Before": store(p)}))
		}
		probes = append(probes, m{"Op": 10, "Before": store(p)}, m{"Op": 10, "Before": store(p), "Reconcile": failure(1, "key rotation failed")},
			with(refresh(5, true), m{"Before": store(p), "Reconcile": failure(1, "key rotation failed")}))
	}
	tail := []m{{"Op": 3}, access(3, 102, auth.ViewChannel), {"Op": 10}, {"Op": 5}}
	// Each reading method with a context that is over, in each closed state.
	for _, state := range states[1:4] {
		for _, ctx := range contexts[1:] {
			steps := slices.Clone(state)
			for _, op := range []int{1, 2, 3, 4, 5, 10} {
				steps = append(steps, with(access(3, 102, auth.ViewChannel), m{"Op": op, "Ctx": ctx}))
			}
			script(fixture, steps...)
		}
	}
	for _, base := range []auth.RolePolicy{fixture, registered} {
		for i, state := range states {
			for j, probe := range probes {
				// Every probe runs on an open Authority, and a part in each other state.
				if i > 0 && (j+i)%17 != 0 {
					continue
				}
				if (base.DefaultMemberRoleID != 0) != (probe["Op"] == 11) {
					continue
				}
				steps := slices.Clone(state)
				probe = with(probe, nil)
				if before, ok := probe["Before"].(m); ok {
					steps = append(steps, before)
					delete(probe, "Before")
				}
				steps = append(append(steps, probe), tail...)
				script(base, steps...)
			}
		}
	}
}
