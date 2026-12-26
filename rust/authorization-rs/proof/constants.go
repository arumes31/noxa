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
//
// Run from the repository root: go run rust/authorization-rs/proof/constants.go
// The output is constants.txt next to this file. rust/tools/parity.sh
// compares the two, and a test of noxa-authorization compares that file with
// the constants of the port.
package main

import (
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

	for _, text := range lines {
		fmt.Println(text)
	}
}
