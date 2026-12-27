//go:build ignore

// Prints the constants of internal/authorization that the Rust port spells
// out, one per line with tabs between the fields:
//
//	const       type, name, value: every exported constant
//	capability  key, group, English, German, channel, requires: the catalog
//	starter     name, position, color, icon, hoist, mentionable, protected,
//	            permissions: the starter roles
//	error       name, text: every exported error value
//	reason      text: every reason the source gives a decision
//	json_catalog  JSON of Capabilities()
//	json        type, input, output-or-refused: what encoding/json reads and writes
//
// Run from the repository root: go run rust/authorization-rs/proof/constants.go
// The output is constants.txt next to this file. rust/tools/parity.sh
// compares the two, and a test of noxa-authorization compares that file with
// the constants and JSON form of the port.
package main

import (
	"encoding/json"
	"fmt"
	"go/ast"
	"go/constant"
	"go/importer"
	"go/parser"
	"go/token"
	"go/types"
	"io/fs"
	"slices"
	"strconv"
	"strings"

	auth "noxa/internal/authorization"
)

var lines []string

// line keeps one line. No field may hold what separates fields or lines.
func line(fields ...string) {
	for _, field := range fields {
		if strings.ContainsAny(field, "\t\n\r") {
			panic(fmt.Sprintf("a field with a tab or a line break: %q", field))
		}
	}
	lines = append(lines, strings.Join(fields, "\t"))
}

func keys(capabilities []auth.Capability) string {
	var names []string
	for _, c := range capabilities {
		names = append(names, string(c))
	}
	return strings.Join(names, ",")
}

// errorValues is every exported error of the package. The names are checked
// against the source below, so that a new one cannot be forgotten here.
var errorValues = map[string]error{
	"ErrAuthorizationBusy":          auth.ErrAuthorizationBusy,
	"ErrAuthorizationUnavailable":   auth.ErrAuthorizationUnavailable,
	"ErrEnforcementPending":         auth.ErrEnforcementPending,
	"ErrIncompatibleAdministration": auth.ErrIncompatibleAdministration,
	"ErrLifecycleUnchanged":         auth.ErrLifecycleUnchanged,
	"ErrRoleConflict":               auth.ErrRoleConflict,
	"ErrRoleForbidden":              auth.ErrRoleForbidden,
	"ErrRoleInvalid":                auth.ErrRoleInvalid,
	"ErrRolesInactive":              auth.ErrRolesInactive,
	"ErrRolesNotConfigured":         auth.ErrRolesNotConfigured,
}

func main() {
	// The source of the package, without its tests, with types: the
	// constants and the error values are read from it and not listed by hand.
	files := token.NewFileSet()
	parsed, err := parser.ParseDir(files, "internal/authorization", func(info fs.FileInfo) bool {
		return !strings.HasSuffix(info.Name(), "_test.go")
	}, 0)
	if err != nil {
		panic(err)
	}
	var sources []*ast.File
	var names []string
	for name := range parsed["authorization"].Files {
		names = append(names, name)
	}
	slices.Sort(names)
	for _, name := range names {
		sources = append(sources, parsed["authorization"].Files[name])
	}
	config := types.Config{Importer: importer.ForCompiler(files, "source", nil)}
	pkg, err := config.Check("noxa/internal/authorization", files, sources, nil)
	if err != nil {
		panic(err)
	}
	errorType := types.Universe.Lookup("error").Type()
	var errorNames []string
	for _, name := range pkg.Scope().Names() {
		switch object := pkg.Scope().Lookup(name).(type) {
		case *types.Const:
			if !object.Exported() {
				continue
			}
			kind := object.Type().String()
			if named, ok := object.Type().(*types.Named); ok {
				kind = named.Obj().Name()
			}
			value := object.Val().ExactString()
			if object.Val().Kind() == constant.String {
				value = constant.StringVal(object.Val())
			}
			line("const", kind, name, value)
		case *types.Var:
			if object.Exported() && types.Identical(object.Type(), errorType) {
				errorNames = append(errorNames, name)
			}
		}
	}
	slices.Sort(lines)

	for _, info := range auth.Capabilities() {
		line("capability", string(info.Key), info.Group, info.English, info.German, strconv.FormatBool(info.Channel), keys(info.Requires))
	}
	for _, role := range auth.StarterRoles() {
		if role.ID != 0 || role.IconImage != nil {
			panic("a starter role with an id or a picture")
		}
		line("starter", role.Name, strconv.Itoa(role.Position), role.Color, role.Icon, strconv.FormatBool(role.Hoist),
			strconv.FormatBool(role.Mentionable), strconv.FormatBool(role.DeletionProtected), keys(role.Permissions))
	}

	if len(errorNames) != len(errorValues) {
		panic(fmt.Sprintf("the package has the errors %v", errorNames))
	}
	for _, name := range errorNames {
		value, ok := errorValues[name]
		if !ok {
			panic("an error that is not listed here: " + name)
		}
		line("error", name, value.Error())
	}

	// A reason is a text the source writes into the field Reason.
	var reasons []string
	reason := func(target, value ast.Expr) {
		text, ok := value.(*ast.BasicLit)
		if !ok || text.Kind != token.STRING {
			return
		}
		switch target := target.(type) {
		case *ast.SelectorExpr:
			if target.Sel.Name != "Reason" {
				return
			}
		case *ast.Ident:
			if target.Name != "Reason" {
				return
			}
		default:
			return
		}
		unquoted, err := strconv.Unquote(text.Value)
		if err != nil {
			panic(err)
		}
		if !slices.Contains(reasons, unquoted) {
			reasons = append(reasons, unquoted)
		}
	}
	for _, source := range sources {
		ast.Inspect(source, func(node ast.Node) bool {
			switch node := node.(type) {
			case *ast.AssignStmt:
				if len(node.Lhs) == len(node.Rhs) {
					for i := range node.Lhs {
						reason(node.Lhs[i], node.Rhs[i])
					}
				}
			case *ast.KeyValueExpr:
				reason(node.Key, node.Value)
			}
			return true
		})
	}
	slices.Sort(reasons)
	for _, text := range reasons {
		line("reason", text)
	}

	// JSON of the capability catalog as Go marshals it.
	catalogJSON, err := json.Marshal(auth.Capabilities())
	if err != nil {
		panic(err)
	}
	line("json_catalog", string(catalogJSON))

	// JSON encode/decode vectors for every wire/policy struct with json tags.
	for _, in := range jsonInputs {
		kind, text, _ := strings.Cut(in, " ")
		switch kind {
		case "Role":
			jsonVector[auth.Role](kind, text)
		case "RoleMember":
			jsonVector[auth.RoleMember](kind, text)
		case "RoleOverride":
			jsonVector[auth.RoleOverride](kind, text)
		case "ChannelPolicy":
			jsonVector[auth.ChannelPolicy](kind, text)
		case "RolePolicy":
			jsonVector[auth.RolePolicy](kind, text)
		case "RoleDecision":
			jsonVector[auth.RoleDecision](kind, text)
		case "RoleChange":
			jsonVector[auth.RoleChange](kind, text)
		case "ChannelTreeChange":
			jsonVector[auth.ChannelTreeChange](kind, text)
		case "AccessImpactChange":
			jsonVector[auth.AccessImpactChange](kind, text)
		case "MemberAccessImpact":
			jsonVector[auth.MemberAccessImpact](kind, text)
		case "RoleAccessImpact":
			jsonVector[auth.RoleAccessImpact](kind, text)
		case "ChannelAccessImpact":
			jsonVector[auth.ChannelAccessImpact](kind, text)
		case "RoleAppearance":
			jsonVector[auth.RoleAppearance](kind, text)
		case "MemberQuery":
			jsonVector[auth.MemberQuery](kind, text)
		case "MemberIdentity":
			jsonVector[auth.MemberIdentity](kind, text)
		case "MemberPage":
			jsonVector[auth.MemberPage](kind, text)
		default:
			panic("unknown json type: " + kind)
		}
	}

	for _, text := range lines {
		fmt.Println(text)
	}
}

func jsonVector[T any](kind, in string) {
	var v T
	answer := "refused"
	if err := json.Unmarshal([]byte(in), &v); err == nil {
		out, err := json.Marshal(v)
		if err != nil {
			panic(err)
		}
		answer = string(out)
	}
	line("json", kind, in, answer)
}

var jsonInputs = []string{
	// Zero values (empty object) for every type.
	`Role {}`,
	`RoleMember {}`,
	`RoleOverride {}`,
	`ChannelPolicy {}`,
	`RolePolicy {}`,
	`RoleDecision {"reason":"not_granted"}`,
	`RoleChange {}`,
	`ChannelTreeChange {}`,
	`AccessImpactChange {}`,
	`MemberAccessImpact {}`,
	`RoleAccessImpact {}`,
	`ChannelAccessImpact {}`,
	`RoleAppearance {}`,
	`MemberQuery {}`,
	`MemberIdentity {}`,
	`MemberPage {}`,
	// Null for every field: leaves zero values.
	`Role {"id":null,"name":null,"position":null,"color":null,"icon":null,"icon_image":null,"hoist":null,"mentionable":null,"deletion_protected":null,"permissions":null}`,
	`RoleMember {"user_id":null,"role_ids":null}`,
	`RoleOverride {"role_id":null,"user_id":null,"capability":null,"effect":null}`,
	`ChannelPolicy {"system_kind":null,"channel_id":null,"parent_id":null,"synced":null,"overrides":null}`,
	`RolePolicy {"revision":null,"owner_id":null,"everyone_id":null,"default_member_role_id":null,"roles":null,"members":null,"channels":null}`,
	`RoleDecision {"allowed":null,"reason":"not_granted","role_ids":null,"channel_id":null,"requirement":null,"revision":null}`,
	`RoleChange {"kind":null,"expected_revision":null,"role":null,"role_id":null,"role_ids":null,"user_id":null,"member_unique_id":null,"channel":null}`,
	`ChannelTreeChange {"kind":null,"expected_revision":null,"channel_id":null,"parent_id":null,"temporary":null,"access":null,"sync_to_parent":null,"order_index":null}`,
	`AccessImpactChange {"capability":null,"before":null,"after":null}`,
	`MemberAccessImpact {"user_id":null,"changes":null,"permissions":null}`,
	`RoleAccessImpact {"role_id":null,"name":null,"changes":null}`,
	`ChannelAccessImpact {"revision":null,"channel_id":null,"members":null,"roles":null}`,
	`RoleAppearance {"id":null,"name":null,"position":null,"color":null,"icon":null,"hoist":null}`,
	`MemberQuery {"channel_id":null,"expected_revision":null,"search":null,"after_id":null}`,
	`MemberIdentity {"user_id":null,"unique_id":null,"nickname":null,"role_ids":null,"manageable":null}`,
	`MemberPage {"revision":null,"entries":null,"more":null}`,
	// Null elements inside slices become zero values.
	`Role {"permissions":[null,"view_channel"]}`,
	`RoleMember {"role_ids":[null,5]}`,
	`ChannelPolicy {"overrides":[null,{"role_id":2,"capability":"speak","effect":"allow"}]}`,
	`MemberAccessImpact {"changes":[null,{"capability":"speak","before":false,"after":true}]}`,
	`MemberPage {"entries":[null,{"user_id":7,"nickname":"alice"}]}`,
	// Pointer fields and omitempty edge cases.
	`Role {"id":1,"name":"Mod","position":2,"color":"#112233","icon":"*","icon_image":"","hoist":true,"mentionable":true,"deletion_protected":true,"permissions":["view_channel","speak"]}`,
	`Role {"id":2,"name":"Img","icon_image":"data:image/png;base64,abc"}`,
	`ChannelTreeChange {"kind":"channel_move","expected_revision":3,"channel_id":10,"parent_id":2,"temporary":true,"access":{"system_kind":"home","channel_id":10,"parent_id":2,"synced":true},"sync_to_parent":true,"order_index":0}`,
	`ChannelTreeChange {"kind":"channel_move","order_index":4}`,
	`RoleOverride {"role_id":5,"capability":"send_messages","effect":"deny"}`,
	`RoleOverride {"user_id":9,"capability":"connect","effect":"allow"}`,
	`RoleDecision {"allowed":true,"reason":"role_grant","role_ids":[2,3],"channel_id":11,"requirement":"view_channel","revision":4}`,
	`RoleDecision {"allowed":false,"reason":"requires","role_ids":[],"channel_id":0,"requirement":"","revision":5}`,
	`RoleAppearance {"id":3,"name":"VIP","position":4,"color":"#ff00aa","icon":"star","hoist":true}`,
	// json:"-" field is ignored on decode and omitted on encode.
	`RoleChange {"kind":"role_update","expected_revision":7,"role":{"id":2,"name":"Edit","permissions":["speak"]},"role_id":2,"role_ids":[1,2],"user_id":8,"member_unique_id":"uid-1","channel":{"channel_id":4,"parent_id":1,"synced":false,"overrides":[{"user_id":8,"capability":"speak","effect":"allow"}]},"keep_deletion_protection":true,"KeepDeletionProtection":true}`,
	// Full nested objects.
	`RolePolicy {"revision":12,"owner_id":1,"everyone_id":2,"default_member_role_id":3,"roles":[{"id":2,"name":"@everyone","position":0,"color":"","icon":"","hoist":false,"mentionable":false,"deletion_protected":false,"permissions":["view_channel"]}],"members":[{"user_id":5,"role_ids":[3]}],"channels":[{"system_kind":"public","channel_id":10,"parent_id":0,"synced":false,"overrides":[{"role_id":2,"capability":"speak","effect":"deny"}]}]}`,
	`ChannelAccessImpact {"revision":9,"channel_id":10,"members":[{"user_id":5,"changes":[{"capability":"speak","before":false,"after":true}],"permissions":[{"capability":"view_channel","before":true,"after":true},{"capability":"speak","before":false,"after":true}]}],"roles":[{"role_id":2,"name":"@everyone","changes":[{"capability":"speak","before":false,"after":true}]}]}`,
	`MemberQuery {"channel_id":10,"expected_revision":3,"search":"bob","after_id":42}`,
	`MemberPage {"revision":6,"entries":[{"user_id":7,"unique_id":"u7","nickname":"Bob","role_ids":[3,4],"manageable":true}],"more":true}`,
	// Unknown/extra fields ignored by Go encoding/json.
	`MemberQuery {"channel_id":1,"extra_field":{"nested":[1,2,3]}}`,
	// Invalid inputs refused by both.
	`Role {"id":"not-a-number"}`,
	`RolePolicy {"revision":1.5}`,
	`ChannelTreeChange {"order_index":2147483648}`,
	`ChannelTreeChange {"order_index":-2147483649}`,
	`MemberQuery {"channel_id":9223372036854775807,"after_id":-9223372036854775808}`,
	`MemberQuery {"channel_id":9223372036854775808}`,
	`MemberQuery {"channel_id":1.0}`,
	`MemberQuery {"channel_id":1e2}`,
	`MemberQuery {"channel_id":1} trailing`,
	`MemberQuery {"channel_id":1,}`,
	`RoleMember {"role_ids":"bad"}`,
	`RolePolicy `,
	// Known differences from Go (held explicitly in the Rust test, like olmdir).
	`Role {"permissions":[]}`,
	`RoleDecision {}`,
	`RoleDecision {"reason":null}`,
	`RoleDecision {"reason":"custom_unknown"}`,
	`RolePolicy null`,
	`MemberQuery {"ChannelID":9,"SEARCH":"x"}`,
	`MemberQuery {"channel_id":1,"channel_id":2}`,
	`MemberQuery {"search":"a","search":null}`,
	`MemberQuery {"search":"\ud800"}`,
	`MemberQuery {"channel_id":-0}`,
	`MemberQuery {"search":"<&>\u2028\u2029"}`,
	`MemberQuery []`,
}
