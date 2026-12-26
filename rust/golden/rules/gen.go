//go:build ignore

// Drives internal/rules and prints what it answers, one call per line with
// tabs between the fields. rust/tools/golden.sh compares the output with
// golden.txt next to this file, and the tests of noxa-rules repeat every
// line. Texts are hex.
//
//	hash     text                =>  hash
//	fail     settings|db  true|false     (from here on that side fails or not)
//	set      text                =>  ok | error text
//	text                         =>  ok text hash | error text
//	pending  user                =>  ok text hash pending | error text
//	accept   user  hash          =>  ok | error text
//	count                        =>  ok number | error text
//	inspect                      =>  ok text hash number | error text
//
// The settings are a map, as in the package's test. The database is a
// database/sql driver in this file that keeps the acceptance table in a
// map and tells the three statements of the package apart by their first
// words: the SQL itself runs against nothing.
//
// Run from the repository root: go run rust/golden/rules/gen.go
package main

import (
	"context"
	"database/sql"
	"database/sql/driver"
	"encoding/hex"
	"errors"
	"fmt"
	"io"
	"strings"

	"noxa/internal/rules"
)

type settings struct {
	values map[string]string
	fail   bool
}

func (s *settings) GetServerSetting(_ context.Context, key string) (string, uint32, error) {
	if s.fail {
		return "", 0, errors.New("settings down")
	}
	return s.values[key], 0, nil
}

func (s *settings) SetServerSetting(_ context.Context, key, value string, keyID uint32) error {
	if s.fail {
		return errors.New("settings down")
	}
	if keyID != 0 {
		panic("the rules are stored in the clear")
	}
	s.values[key] = value
	return nil
}

// table is the acceptance table and the driver that answers for it.
type table struct {
	accepted map[int64]string
	fail     bool
}

func (t *table) Open(string) (driver.Conn, error) { return t, nil }
func (t *table) Close() error                     { return nil }
func (t *table) Begin() (driver.Tx, error)        { return nil, errors.New("no transactions") }
func (t *table) Prepare(query string) (driver.Stmt, error) {
	return &statement{t, strings.TrimSpace(query)}, nil
}

type statement struct {
	table *table
	query string
}

func (s *statement) Close() error  { return nil }
func (s *statement) NumInput() int { return -1 }

func (s *statement) Exec(args []driver.Value) (driver.Result, error) {
	if s.table.fail {
		return nil, errors.New("db down")
	}
	if !strings.HasPrefix(s.query, "INSERT INTO server_rules_acceptance") {
		panic("unknown statement: " + s.query)
	}
	s.table.accepted[args[0].(int64)] = args[1].(string)
	return driver.RowsAffected(1), nil
}

func (s *statement) Query(args []driver.Value) (driver.Rows, error) {
	if s.table.fail {
		return nil, errors.New("db down")
	}
	switch {
	case strings.HasPrefix(s.query, "SELECT rules_hash FROM server_rules_acceptance"):
		hash, ok := s.table.accepted[args[0].(int64)]
		if !ok {
			return &rows{}, nil
		}
		return &rows{values: []driver.Value{hash}}, nil
	case strings.HasPrefix(s.query, "SELECT COUNT(*) FROM server_rules_acceptance"):
		n := int64(0)
		for _, hash := range s.table.accepted {
			if hash == args[0].(string) {
				n++
			}
		}
		return &rows{values: []driver.Value{n}}, nil
	}
	panic("unknown statement: " + s.query)
}

// rows is no row or one row of one column.
type rows struct{ values []driver.Value }

func (r *rows) Columns() []string { return []string{"value"} }
func (r *rows) Close() error      { return nil }
func (r *rows) Next(dest []driver.Value) error {
	if len(r.values) == 0 {
		return io.EOF
	}
	dest[0] = r.values[0]
	r.values = nil
	return nil
}

func h(s string) string { return hex.EncodeToString([]byte(s)) }

func result(err error, ok ...string) string {
	if err != nil {
		return "error\t" + h(err.Error())
	}
	return strings.Join(append([]string{"ok"}, ok...), "\t")
}

func main() {
	for _, text := range []string{
		"", " ", "   ", "\n\t", "\u00a0", "\u2003\u3000", "\u200b", "be nice", "be nicer", " be nice ", "be nice\n",
		"\xff", " \xff ", "\x00", "Regeln: höflich bleiben 雪",
	} {
		fmt.Printf("hash\t%s\t=>\t%s\n", h(text), rules.Hash(text))
	}

	store := &settings{values: map[string]string{}}
	acceptance := &table{accepted: map[int64]string{}}
	sql.Register("golden", acceptance)
	db, err := sql.Open("golden", "")
	if err != nil {
		panic(err)
	}
	service := rules.New(store, db)
	ctx := context.Background()

	set := func(text string) {
		fmt.Printf("set\t%s\t=>\t%s\n", h(text), result(service.Set(ctx, text)))
	}
	text := func() {
		value, hash, err := service.Text(ctx)
		fmt.Printf("text\t=>\t%s\n", result(err, h(value), hash))
	}
	pending := func(user int64) {
		value, hash, pending, err := service.Pending(ctx, user)
		fmt.Printf("pending\t%d\t=>\t%s\n", user, result(err, h(value), hash, fmt.Sprint(pending)))
	}
	accept := func(user int64, hash string) {
		fmt.Printf("accept\t%d\t%s\t=>\t%s\n", user, h(hash), result(service.Accept(ctx, user, hash)))
	}
	count := func() {
		n, err := service.AcceptedCount(ctx)
		fmt.Printf("count\t=>\t%s\n", result(err, fmt.Sprint(n)))
	}
	inspect := func() {
		value, hash, n, err := service.Inspect(ctx)
		fmt.Printf("inspect\t=>\t%s\n", result(err, h(value), hash, fmt.Sprint(n)))
	}
	fail := func(side string, on bool) {
		if side == "settings" {
			store.fail = on
		} else {
			acceptance.fail = on
		}
		fmt.Printf("fail\t%s\t%v\n", side, on)
	}
	all := func() {
		text()
		pending(1)
		pending(2)
		count()
		inspect()
	}

	// No rules: nothing is asked and nothing can be accepted.
	all()
	accept(1, "")
	accept(1, rules.Hash("be nice"))
	// Blank rules count as none, and the text is still returned.
	set("  \n")
	all()
	accept(1, "")
	// Rules: everybody is asked until they accept this wording.
	set("be nice")
	all()
	accept(1, rules.Hash("be nicer"))
	accept(1, "")
	accept(1, strings.ToUpper(rules.Hash("be nice")))
	accept(1, rules.Hash("be nice"))
	all()
	accept(1, rules.Hash("be nice"))
	accept(2, rules.Hash("be nice"))
	accept(-3, rules.Hash("be nice"))
	all()
	// New wording asks everybody again; the old acceptances stay in the table.
	set("be nicer")
	all()
	accept(2, rules.Hash("be nice"))
	accept(2, rules.Hash("be nicer"))
	all()
	// Back to the first wording: user 1 and -3 accepted it before.
	set("be nice")
	all()
	pending(-3)
	// The database fails.
	fail("db", true)
	all()
	accept(1, rules.Hash("be nice"))
	accept(1, "stale")
	// Both fail: the settings are asked first.
	fail("settings", true)
	all()
	accept(1, rules.Hash("be nice"))
	set("other")
	fail("db", false)
	all()
	accept(1, rules.Hash("be nice"))
	fail("settings", false)
	// Clearing the rules stops the dialog.
	set("")
	all()
	if rules.SettingKey != "server_rules" || store.values[rules.SettingKey] != "" || len(store.values) != 1 {
		panic("the rules are not stored under server_rules")
	}
}
