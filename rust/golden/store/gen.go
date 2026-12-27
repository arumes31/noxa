//go:build ignore

// Drives internal/store's pure functions, embedded migrations, PII cipher,
// audit partition date/naming math, index fingerprint comparisons, and
// sentinel errors, printing one deterministic case per line (tab-separated).
//
// rust/tools/golden.sh compares stdout against rust/golden/store/golden.txt,
// runs `cargo test --locked -p noxa-store --test golden`, and invokes `-verify`
// to confirm Go reads back the PII key files and ciphertexts Rust produced.
//
// Run from the repository root:
//
//	go run rust/golden/store/gen.go
//	go run rust/golden/store/gen.go -verify <folder>
package main

import (
	"bytes"
	"crypto/aes"
	"crypto/cipher"
	"crypto/ed25519"
	"crypto/rand"
	"crypto/sha256"
	"encoding/base64"
	"encoding/hex"
	"encoding/json"
	"encoding/pem"
	"errors"
	"flag"
	"fmt"
	"io"
	"os"
	"os/exec"
	"path/filepath"
	"runtime"
	"slices"
	"sort"
	"strconv"
	"strings"
	"time"

	"github.com/lib/pq"

	"noxa/internal/e2ee/admission"
	"noxa/internal/e2ee/olmdir"
	"noxa/internal/netproto"
	"noxa/internal/store"
)

var verify = flag.String("verify", "", "verify Rust-written PII keys and ciphertexts in this directory")

func must(err error) {
	if err != nil {
		panic(err)
	}
}

func h(b []byte) string  { return hex.EncodeToString(b) }
func hs(s string) string { return hex.EncodeToString([]byte(s)) }

func line(fields ...string) {
	if *verify == "" {
		fmt.Println(strings.Join(fields, "\t"))
	}
}

// canonicalMigrationSQL mirrors internal/store/store.go for embedded checksum
// verification (cross-checked against the embedded files on disk).
func canonicalMigrationSQL(content []byte) []byte {
	firstCR := bytes.IndexByte(content, '\r')
	if firstCR < 0 {
		return content
	}
	out := make([]byte, 0, len(content))
	out = append(out, content[:firstCR]...)
	for i := firstCR; i < len(content); i++ {
		if content[i] != '\r' {
			out = append(out, content[i])
			continue
		}
		out = append(out, '\n')
		if i+1 < len(content) && content[i+1] == '\n' {
			i++
		}
	}
	return out
}

func noTransactionMigration(content []byte) bool {
	remaining := string(content)
	for remaining != "" {
		l := remaining
		if end := strings.IndexByte(remaining, '\n'); end >= 0 {
			l, remaining = remaining[:end], remaining[end+1:]
		} else {
			remaining = ""
		}
		l = strings.TrimSpace(l)
		if l != "" {
			return l == "-- voicx:no-transaction"
		}
	}
	return false
}

func piiSealAAD(key, plain, aad []byte) []byte {
	block, err := aes.NewCipher(key)
	must(err)
	gcm, err := cipher.NewGCM(block)
	must(err)
	nonce := make([]byte, gcm.NonceSize())
	_, err = io.ReadFull(rand.Reader, nonce)
	must(err)
	return append(nonce, gcm.Seal(nil, nonce, plain, aad)...)
}

func piiOpenAAD(key, blob, aad []byte) ([]byte, error) {
	block, err := aes.NewCipher(key)
	if err != nil {
		return nil, err
	}
	gcm, err := cipher.NewGCM(block)
	if err != nil {
		return nil, err
	}
	n := gcm.NonceSize()
	if len(blob) < n+gcm.Overhead() {
		return nil, errors.New("invalid encrypted PII")
	}
	plain, err := gcm.Open(nil, blob[:n], blob[n:], aad)
	if err != nil {
		return nil, errors.New("PII authentication failed")
	}
	return plain, nil
}

func piiSeal(key []byte, plain string, userID int64, field string) []byte {
	return piiSealAAD(key, []byte(plain), []byte(fmt.Sprintf("voicx:pii:%d:%s", userID, field)))
}

func piiOpen(key, blob []byte, userID int64, field string) (string, error) {
	plain, err := piiOpenAAD(key, blob, []byte(fmt.Sprintf("voicx:pii:%d:%s", userID, field)))
	if err != nil {
		return "", err
	}
	return string(plain), nil
}

func runVerify(dir string) {
	keyPath := filepath.Join(dir, "rust_pii.key")
	// Confirm Go's exported LoadOrCreatePIICipher accepts the key file Rust wrote.
	if _, err := store.LoadOrCreatePIICipher(keyPath); err != nil {
		panic("LoadOrCreatePIICipher rejected Rust key file: " + err.Error())
	}
	key, err := os.ReadFile(keyPath)
	must(err)
	if len(key) != 32 {
		panic(fmt.Sprintf("rust_pii.key length = %d, want 32", len(key)))
	}

	manifest, err := os.ReadFile(filepath.Join(dir, "pii_blobs.txt"))
	must(err)
	checked := 0
	for _, rawLine := range strings.Split(strings.TrimSpace(string(manifest)), "\n") {
		if rawLine == "" {
			continue
		}
		parts := strings.Split(rawLine, "\t")
		if len(parts) != 4 {
			panic("malformed pii_blobs.txt line: " + rawLine)
		}
		userID, err := strconv.ParseInt(parts[0], 10, 64)
		must(err)
		field := parts[1]
		wantPlainBytes, err := hex.DecodeString(parts[2])
		must(err)
		blob, err := hex.DecodeString(parts[3])
		must(err)

		got, err := piiOpen(key, blob, userID, field)
		if err != nil {
			panic(fmt.Sprintf("Go failed to open Rust PII blob (user=%d field=%s): %v", userID, field, err))
		}
		if got != string(wantPlainBytes) {
			panic(fmt.Sprintf("Go decrypted %q, want %q", got, string(wantPlainBytes)))
		}
		// Wrong user or wrong field must fail authentication.
		if _, err := piiOpen(key, blob, userID+1, field); err == nil {
			panic("Go accepted Rust PII blob with wrong userID")
		}
		if _, err := piiOpen(key, blob, userID, field+"_other"); err == nil {
			panic("Go accepted Rust PII blob with wrong field")
		}
		checked++
	}
	if checked == 0 {
		panic("no Rust PII blobs verified")
	}

	pushManifest, err := os.ReadFile(filepath.Join(dir, "push_auth_blobs.txt"))
	must(err)
	pushChecked := 0
	for _, rawLine := range strings.Split(strings.TrimSpace(string(pushManifest)), "\n") {
		if rawLine == "" {
			continue
		}
		parts := strings.Split(rawLine, "\t")
		if len(parts) != 3 {
			panic("malformed push_auth_blobs.txt line: " + rawLine)
		}
		deviceID := parts[0]
		wantAuth, err := hex.DecodeString(parts[1])
		must(err)
		blob, err := hex.DecodeString(parts[2])
		must(err)
		aad := []byte("voicx:push:" + deviceID + ":auth")
		got, err := piiOpenAAD(key, blob, aad)
		if err != nil {
			panic(fmt.Sprintf("Go failed to open Rust push auth blob (device=%s): %v", deviceID, err))
		}
		if !bytes.Equal(got, wantAuth) {
			panic(fmt.Sprintf("Go decrypted push auth %x, want %x", got, wantAuth))
		}
		if _, err := piiOpenAAD(key, blob, []byte("voicx:push:"+deviceID+"_other:auth")); err == nil {
			panic("Go accepted Rust push auth blob with wrong deviceID")
		}
		pushChecked++
	}
	if pushChecked == 0 {
		panic("no Rust push auth blobs verified")
	}
}

// runMigrationSQLHarness executes internal/store/migration_sql.go verbatim
// inside a throwaway temp main package so every SQL split/parse golden line
// comes straight from the live Go source without duplicating its logic.
func runMigrationSQLHarness() []string {
	src, err := os.ReadFile(filepath.Join("internal", "store", "migration_sql.go"))
	must(err)
	adapted := strings.Replace(string(src), "package store", "package main", 1)

	tmp, err := os.MkdirTemp("", "golden-store-sql-*")
	must(err)
	defer func() { _ = os.RemoveAll(tmp) }()
	must(os.WriteFile(filepath.Join(tmp, "migration_sql.go"), []byte(adapted), 0o600))

	driver := `package main

import (
	"encoding/hex"
	"fmt"
	"strings"
)

func hs(s string) string { return hex.EncodeToString([]byte(s)) }

func main() {
	splitCases := []struct {
		name string
		sql  string
	}{
		{"single_complex", "SELECT\n    'regular;''quoted',\n    E'escape\\';still in string',\n    \"quoted;\"\"identifier\",\n    $$dollar;--not a comment/*nor this*/$$,\n    $tag_1$tagged;string$tag_1$\n/* outer; /* nested; */ still outer; */\n-- line comment;\n;"},
		{"two_stmts", "SELECT 1; SELECT 2;"},
		{"no_trailing_semi", "CREATE TABLE t (id INT)"},
		{"comments_only", "-- comment\n/* block */"},
		{"empty_stmt", "SELECT 1;;"},
		{"leading_semi", ";SELECT 1"},
		{"unterminated_block", "SELECT /* outer /* inner */"},
		{"unterminated_single", "SELECT 'abc"},
		{"unterminated_escape", "SELECT E'abc\\'"},
		{"unterminated_ident", "SELECT \"abc"},
		{"unterminated_dollar", "SELECT $tag$abc"},
		{"bare_dollar_param", "SELECT $1 + $2;"},
		{"e_suffix_ident", "SELECT name'not_escape\\'; SELECT 2;"},
	}
	for _, tc := range splitCases {
		stmts, err := splitPostgreSQLStatements(tc.sql)
		if err != nil {
			fmt.Printf("split\t%s\t%s\terr\t%s\n", tc.name, hs(tc.sql), err.Error())
		} else {
			enc := make([]string, len(stmts))
			for i, s := range stmts {
				enc[i] = hs(s)
			}
			fmt.Printf("split\t%s\t%s\tok\t%d\t%s\n", tc.name, hs(tc.sql), len(stmts), strings.Join(enc, ","))
		}
	}

	parseCases := []struct {
		name string
		sql  string
	}{
		{"rich_valid", "-- voicx:no-transaction\nCREATE/* comment is whitespace */UNIQUE\nINDEX/* outer /* nested */ comment */CONCURRENTLY IF NOT EXISTS \"Message \"\"Key\"\"\"\nON ONLY \"App\".\"Messages\" USING btree\n(\"channel_id\" DESC NULLS LAST, (lower(\"body\"))) INCLUDE (\"version\")\nWITH (fillfactor = 80) TABLESPACE \"Fast Space\"\nWHERE \"body\" <> E'';"},
		{"simple_valid", "-- voicx:no-transaction\nCREATE INDEX CONCURRENTLY IF NOT EXISTS idx_test ON public.users (id);"},
		{"schema_qualified_index", "CREATE UNIQUE INDEX CONCURRENTLY public.idx_u ON public.users (email) TABLESPACE fast_ts;"},
		{"where_before_tablespace_word", "CREATE INDEX CONCURRENTLY idx_w ON public.t (a) WHERE status <> 'tablespace';"},
		{"empty", "-- comments only\n/* no SQL */"},
		{"ordinary_index", "CREATE INDEX idx ON public.messages (id);"},
		{"not_concurrent", "CREATE UNIQUE INDEX idx ON public.messages (id);"},
		{"two_statements", "CREATE INDEX CONCURRENTLY one ON public.messages (id); CREATE INDEX CONCURRENTLY two ON public.messages (id);"},
		{"extra_empty_statement", "CREATE INDEX CONCURRENTLY one ON public.messages (id);;"},
		{"statement_after_comment", "CREATE INDEX CONCURRENTLY one ON public.messages (id); /* ; */ DROP TABLE messages;"},
		{"comment_keyword_splice", "CRE/* not token whitespace */ATE INDEX CONCURRENTLY one ON public.messages (id);"},
		{"overlong_identifier", "CREATE INDEX CONCURRENTLY " + strings.Repeat("a", 64) + " ON public.messages (id);"},
		{"three_part_target", "CREATE INDEX CONCURRENTLY one ON catalog.public.messages (id);"},
		{"unqualified_target", "CREATE INDEX CONCURRENTLY one ON messages (id);"},
		{"unterminated_regular", "CREATE INDEX CONCURRENTLY one ON public.messages ((payload = 'x));"},
		{"unterminated_escape", "CREATE INDEX CONCURRENTLY one ON public.messages ((payload = E'x\\'));"},
		{"unterminated_identifier", "CREATE INDEX CONCURRENTLY \"one ON public.messages (id);"},
		{"unterminated_dollar_quote", "CREATE INDEX CONCURRENTLY one ON public.messages (($tag$x));"},
		{"unterminated_block_comment", "CREATE INDEX CONCURRENTLY one ON public.messages (id) /* outer /* inner */;"},
		{"multiple_tablespace", "CREATE INDEX CONCURRENTLY one ON public.messages (id) TABLESPACE a TABLESPACE b;"},
		{"missing_tablespace_ident", "CREATE INDEX CONCURRENTLY one ON public.messages (id) TABLESPACE ;"},
		{"unbalanced_open", "CREATE INDEX CONCURRENTLY one ON public.messages (id;"},
		{"unbalanced_close", "CREATE INDEX CONCURRENTLY one ON public.messages (id));"},
		{"missing_using_method", "CREATE INDEX CONCURRENTLY one ON public.messages USING (id);"},
		{"missing_key_list", "CREATE INDEX CONCURRENTLY one ON public.messages;"},
		{"control_char_ident", "CREATE INDEX CONCURRENTLY \"bad\x01name\" ON public.messages (id);"},
	}
	for _, tc := range parseCases {
		spec, err := parseNonTransactionalMigration(tc.sql)
		if err != nil {
			fmt.Printf("parse_nontx\t%s\t%s\terr\t%s\n", tc.name, hs(tc.sql), err.Error())
		} else {
			fmt.Printf("parse_nontx\t%s\t%s\tok\t%t\t%s\t%s\t%s\t%s\t%s\t%s\n",
				tc.name, hs(tc.sql), spec.unique,
				hs(spec.index.schema), hs(spec.index.name),
				hs(spec.table.schema), hs(spec.table.name),
				hs(spec.tablespaceName), hs(spec.probeSuffix))
		}
	}
}
`
	must(os.WriteFile(filepath.Join(tmp, "main.go"), []byte(driver), 0o600))
	cmd := exec.Command("go", "run", filepath.Join(tmp, "migration_sql.go"), filepath.Join(tmp, "main.go"))
	out, err := cmd.CombinedOutput()
	if err != nil {
		panic(fmt.Sprintf("migration_sql harness failed: %v\n%s", err, string(out)))
	}
	var lines []string
	for _, l := range strings.Split(strings.TrimRight(string(out), "\n"), "\n") {
		if l != "" {
			lines = append(lines, l)
		}
	}
	return lines
}

type indexFingerprint struct {
	unique, nullsNotDistinct bool
	method                   string
	keyCount                 int
	elements                 []string
	predicate                string
	options                  []string
	tablespace               string
}

func compareIndexFingerprints(want, got indexFingerprint) string {
	switch {
	case want.unique != got.unique:
		return fmt.Sprintf("unique = %t, want %t", got.unique, want.unique)
	case want.nullsNotDistinct != got.nullsNotDistinct:
		return fmt.Sprintf("NULLS NOT DISTINCT = %t, want %t", got.nullsNotDistinct, want.nullsNotDistinct)
	case want.method != got.method:
		return fmt.Sprintf("access method = %q, want %q", got.method, want.method)
	case want.keyCount != got.keyCount:
		return fmt.Sprintf("key count = %d, want %d", got.keyCount, want.keyCount)
	case !slices.Equal(want.elements, got.elements):
		return fmt.Sprintf("ordered key/INCLUDE elements = %q, want %q", got.elements, want.elements)
	case want.predicate != got.predicate:
		return fmt.Sprintf("predicate = %q, want %q", got.predicate, want.predicate)
	case !slices.Equal(want.options, got.options):
		return fmt.Sprintf("storage options = %q, want %q", got.options, want.options)
	case want.tablespace != got.tablespace:
		return fmt.Sprintf("tablespace = %q, want %q", got.tablespace, want.tablespace)
	default:
		return ""
	}
}

func main() {
	flag.Parse()
	if *verify != "" {
		runVerify(*verify)
		return
	}

	// 1. Exported constants and sentinel error texts.
	line("const", "AuditPartitionMonthsAhead", strconv.Itoa(store.AuditPartitionMonthsAhead))
	line("sentinel", "ErrFreshDatabaseRequired", store.ErrFreshDatabaseRequired.Error())
	line("sentinel", "ErrRoleProcessBusy", store.ErrRoleProcessBusy.Error())
	line("sentinel", "ErrNoPII", store.ErrNoPII.Error())
	line("sentinel", "ErrSpoolFull", store.ErrSpoolFull.Error())
	line("sentinel", "ErrRoleSetupOwnerNotFound", store.ErrRoleSetupOwnerNotFound.Error())
	line("sentinel", "ErrRoleSetupSchemaUnavailable", store.ErrRoleSetupSchemaUnavailable.Error())
	line("sentinel", "ErrRoleSetupAlreadyActive", store.ErrRoleSetupAlreadyActive.Error())
	line("sentinel", "ErrRoleSetupNotReady", store.ErrRoleSetupNotReady.Error())
	line("sentinel", "ErrChannelInviteUnavailable", store.ErrChannelInviteUnavailable.Error())
	line("sentinel", "ErrComplaintLimit", store.ErrComplaintLimit.Error())
	line("sentinel", "ErrFileNotFound", store.ErrFileNotFound.Error())
	line("sentinel", "ErrFileExists", store.ErrFileExists.Error())
	line("const", "MaxOpenComplaints", strconv.Itoa(store.MaxOpenComplaints))
	line("const", "MaxListedComplaints", strconv.Itoa(store.MaxListedComplaints))
	line("const", "AuditDetailVersion", strconv.Itoa(store.AuditDetailVersion))
	line("sentinel", "ErrChatEditConflict", store.ErrChatEditConflict.Error())
	line("sentinel", "ErrPinLimit", store.ErrPinLimit.Error())
	line("sentinel", "ErrReactionLimit", store.ErrReactionLimit.Error())
	line("sentinel", "ErrDeviceNotFound", store.ErrDeviceNotFound.Error())
	line("sentinel", "ErrDeviceLimit", store.ErrDeviceLimit.Error())
	line("sentinel", "ErrDeviceKeyInUse", store.ErrDeviceKeyInUse.Error())
	line("sentinel", "ErrHistoryLimit", store.ErrHistoryLimit.Error())
	line("sentinel", "ErrNoPreKeyBundle", store.ErrNoPreKeyBundle.Error())
	line("sentinel", "ErrPasskeyNotFound", store.ErrPasskeyNotFound.Error())
	line("sentinel", "ErrPasskeyHandleConflict", store.ErrPasskeyHandleConflict.Error())
	line("sentinel", "ErrWebhookDenied", store.ErrWebhookDenied.Error())
	line("sentinel", "ErrWebhookRate", store.ErrWebhookRate.Error())
	line("sentinel", "ErrOlmAuthority", store.ErrOlmAuthority.Error())
	line("sentinel", "ErrOlmConflict", store.ErrOlmConflict.Error())
	line("sentinel", "ErrOlmAccountChanged", store.ErrOlmAccountChanged.Error())
	line("sentinel", "ErrOlmExhausted", store.ErrOlmExhausted.Error())
	line("sentinel", "ErrOlmLimit", store.ErrOlmLimit.Error())
	line("sentinel", "ErrOlmRetired", store.ErrOlmRetired.Error())
	line("sentinel", "ErrOlmIncomplete", store.ErrOlmIncomplete.Error())
	line("const", "MaxPinsPerChannel", strconv.Itoa(store.MaxPinsPerChannel))
	line("const", "MaxReactionsPerUser", strconv.Itoa(store.MaxReactionsPerUser))
	line("const", "MaxReactionLabelsPerMessage", strconv.Itoa(store.MaxReactionLabelsPerMessage))
	line("const", "DeviceKindDesktop", store.DeviceKindDesktop)
	line("const", "DeviceKindWeb", store.DeviceKindWeb)
	line("const", "DeviceRevokedByUser", store.DeviceRevokedByUser)
	line("const", "DeviceRevokedByAdminReset", store.DeviceRevokedByAdminReset)
	line("const", "DeviceRevokedIdle", store.DeviceRevokedIdle)
	line("const", "DeviceRevokedByIntegration", store.DeviceRevokedByIntegration)
	line("const", "WebhookRateLimit", strconv.Itoa(store.WebhookRateLimit))
	line("const", "WebhookRateWindowSecs", strconv.FormatInt(int64(store.WebhookRateWindow/time.Second), 10))
	line("const", "OlmDevicePairClaimsPerDay", strconv.Itoa(store.OlmDevicePairClaimsPerDay))
	line("const", "OlmTotalClaimsPerDay", strconv.Itoa(store.OlmTotalClaimsPerDay))
	line("const", "OlmPendingGlobalBytes", strconv.FormatInt(store.OlmPendingGlobalBytes, 10))
	line("const", "OlmPendingAccountBytes", strconv.FormatInt(store.OlmPendingAccountBytes, 10))
	line("const", "OlmPendingSenderBytes", strconv.FormatInt(store.OlmPendingSenderBytes, 10))
	line("const", "OlmPendingSenderControlBytes", strconv.FormatInt(store.OlmPendingSenderControlBytes, 10))
	line("const", "OlmPendingAccountControlBytes", strconv.FormatInt(store.OlmPendingAccountControlBytes, 10))
	line("const", "OlmPendingDeviceBytes", strconv.FormatInt(store.OlmPendingDeviceBytes, 10))
	line("const", "OlmPendingDeviceCopies", strconv.Itoa(store.OlmPendingDeviceCopies))
	line("const", "OlmAbandonedEpochGraceSecs", strconv.FormatInt(int64(store.OlmAbandonedEpochGrace/time.Second), 10))

	// 2. canonicalMigrationSQL & noTransactionMigration.
	canonCases := []struct {
		name string
		raw  []byte
	}{
		{"empty", nil},
		{"lf_only", []byte("SELECT 1;\nSELECT 2;\n")},
		{"crlf", []byte("SELECT 1;\r\nSELECT 2;\r\n")},
		{"cr_only", []byte("SELECT 1;\rSELECT 2;\r")},
		{"mixed", []byte("a\r\nb\rc\nd\r\r\n")},
		{"trailing_cr", []byte("abc\r")},
	}
	for _, tc := range canonCases {
		got := canonicalMigrationSQL(tc.raw)
		sum := sha256.Sum256(got)
		line("canonical", tc.name, h(tc.raw), h(got), fmt.Sprintf("%x", sum))
	}

	noTxCases := []struct {
		name string
		raw  string
	}{
		{"exact", "-- voicx:no-transaction\nCREATE INDEX CONCURRENTLY ..."},
		{"leading_blanks", "\n  \t \n  -- voicx:no-transaction  \nCREATE ..."},
		{"other_comment_first", "-- header\n-- voicx:no-transaction\n"},
		{"wrong_marker", "-- voicx:no-transaction extra\n"},
		{"empty", ""},
		{"whitespace_only", "   \n\t\n"},
	}
	for _, tc := range noTxCases {
		line("notx", tc.name, hs(tc.raw), strconv.FormatBool(noTransactionMigration([]byte(tc.raw))))
	}

	// 3. Embedded migrations manifest (every SQL file in internal/store/migrations/).
	entries, err := os.ReadDir(filepath.Join("internal", "store", "migrations"))
	must(err)
	var files []string
	for _, e := range entries {
		if !e.IsDir() && strings.HasSuffix(e.Name(), ".sql") {
			files = append(files, e.Name())
		}
	}
	sort.Strings(files)
	line("migrations_count", strconv.Itoa(len(files)))
	for _, filename := range files {
		raw, err := os.ReadFile(filepath.Join("internal", "store", "migrations", filename))
		must(err)
		canon := canonicalMigrationSQL(raw)
		sum := sha256.Sum256(canon)
		nonTx := noTransactionMigration(canon)
		line("migration", filename, strconv.Itoa(len(canon)), fmt.Sprintf("%x", sum), strconv.FormatBool(nonTx))
	}

	// 4. SQL splitter and concurrent-index parser driven verbatim from internal/store/migration_sql.go.
	for _, l := range runMigrationSQLHarness() {
		fmt.Println(l)
	}

	// 5. pq.QuoteIdentifier parity.
	for _, id := range []string{"public", "audit_log_202611", `Message "Key"`, "with\x00nul", ""} {
		line("quote_ident", hs(id), hs(pq.QuoteIdentifier(id)))
	}

	// 6. Index fingerprint comparison wording.
	baseFP := indexFingerprint{
		unique:           true,
		nullsNotDistinct: false,
		method:           "btree",
		keyCount:         2,
		elements:         []string{"channel_id", "client_msg_id"},
		predicate:        "client_msg_id IS NOT NULL",
		options:          []string{"fillfactor=80"},
		tablespace:       "fast",
	}
	fpMut := func(fn func(*indexFingerprint)) indexFingerprint {
		cp := baseFP
		cp.elements = append([]string(nil), baseFP.elements...)
		cp.options = append([]string(nil), baseFP.options...)
		fn(&cp)
		return cp
	}
	fpCases := []struct {
		name string
		got  indexFingerprint
	}{
		{"equal", fpMut(func(*indexFingerprint) {})},
		{"unique", fpMut(func(f *indexFingerprint) { f.unique = false })},
		{"nulls_not_distinct", fpMut(func(f *indexFingerprint) { f.nullsNotDistinct = true })},
		{"method", fpMut(func(f *indexFingerprint) { f.method = "hash" })},
		{"key_count", fpMut(func(f *indexFingerprint) { f.keyCount = 1 })},
		{"elements", fpMut(func(f *indexFingerprint) { f.elements = []string{"channel_id", "other"} })},
		{"predicate", fpMut(func(f *indexFingerprint) { f.predicate = "" })},
		{"options", fpMut(func(f *indexFingerprint) { f.options = []string{"fillfactor=90"} })},
		{"tablespace", fpMut(func(f *indexFingerprint) { f.tablespace = "" })},
	}
	for _, tc := range fpCases {
		line("fp_cmp", tc.name, compareIndexFingerprints(baseFP, tc.got))
	}

	// 7. Audit partition date/name/quoting math.
	monthInputs := []string{
		"2026-01-15T13:45:59Z",
		"2026-12-31T23:59:59+02:00",
		"2026-02-28T00:00:00-05:00",
		"2024-02-29T12:00:00Z",
		"2000-01-01T00:00:00Z",
	}
	for _, rawTS := range monthInputs {
		t, err := time.Parse(time.RFC3339, rawTS)
		must(err)
		ms := time.Date(t.UTC().Year(), t.UTC().Month(), 1, 0, 0, 0, 0, time.UTC)
		next12 := ms.AddDate(0, store.AuditPartitionMonthsAhead, 0)
		cutoff6 := ms.AddDate(0, -6, 0)
		partName := fmt.Sprintf("audit_log_%04d%02d", ms.Year(), int(ms.Month()))
		line("audit_month", rawTS, ms.Format(time.RFC3339), partName, next12.Format(time.RFC3339), cutoff6.Format(time.RFC3339))
	}

	for _, name := range []string{
		"audit_log_202611",
		"audit_log_202601",
		"audit_log_202612",
		"audit_log_202600",
		"audit_log_202613",
		"audit_log_default",
		"audit_log_2026",
		"x_202611",
		"audit_log_202611x",
		"audit_log_abcd11",
	} {
		// Exact semantics of internal/store/audit_partitions.go:parseAuditPartition.
		ok := false
		out := "-"
		if strings.HasPrefix(name, "audit_log_") && len(name) == len("audit_log_YYYYMM") {
			digits := name[len("audit_log_"):]
			if y, err1 := strconv.Atoi(digits[:4]); err1 == nil {
				if m, err2 := strconv.Atoi(digits[4:]); err2 == nil && m >= 1 && m <= 12 {
					ok = true
					out = time.Date(y, time.Month(m), 1, 0, 0, 0, 0, time.UTC).Format(time.RFC3339)
				}
			}
		}
		line("audit_parse", name, strconv.FormatBool(ok), out)
	}

	for _, s := range []string{"audit_log_202611", `a"b`, `a'b`, "2026-11-01T00:00:00Z"} {
		qi := `"` + strings.ReplaceAll(s, `"`, `""`) + `"`
		ql := `'` + strings.ReplaceAll(s, `'`, `''`) + `'`
		line("audit_quote", hs(s), hs(qi), hs(ql))
	}

	// 8. PII key validation, LoadOrCreatePIICipher, and Go->Rust ciphertext interop.
	for _, n := range []int{0, 1, 31, 32, 33, 64} {
		_, err := store.NewPIICipher(make([]byte, n))
		res := "ok"
		if err != nil {
			res = err.Error()
		}
		line("pii_key_len", strconv.Itoa(n), res)
	}

	// LoadOrCreatePIICipher edge cases (broad permissions on Unix, malformed length, empty replacement).
	tmpDir, err := os.MkdirTemp("", "golden-store-pii-*")
	must(err)
	defer func() { _ = os.RemoveAll(tmpDir) }()

	shortPath := filepath.Join(tmpDir, "short.key")
	must(os.WriteFile(shortPath, make([]byte, 31), 0o600))
	_, err = store.LoadOrCreatePIICipher(shortPath)
	line("pii_load_err", "short_31", err.Error())

	if runtime.GOOS != "windows" {
		broadPath := filepath.Join(tmpDir, "broad.key")
		must(os.WriteFile(broadPath, make([]byte, 32), 0o644))
		must(os.Chmod(broadPath, 0o644))
		_, err = store.LoadOrCreatePIICipher(broadPath)
		line("pii_load_err", "broad_0644", err.Error())
	}

	// Write fresh Go-generated PII key and sealed ciphertexts into NOXA_GOLDEN_IN
	// so Rust decrypts what Go encrypted, and Rust will write back to NOXA_GOLDEN_OUT
	// for -verify.
	piiTestCases := []struct {
		id    string
		uid   int64
		field string
		plain string
	}{
		{"email", 7, "email", "person@example.test"},
		{"ip", 42, "last_ip", "2001:db8::1"},
		{"utf8", 9999999999, "email", "üser+tag@exämple.test"},
		{"empty_plain", 1, "email", ""},
	}
	inDir := os.Getenv("NOXA_GOLDEN_IN")
	goKey := make([]byte, 32)
	_, err = io.ReadFull(rand.Reader, goKey)
	must(err)
	if inDir != "" {
		must(os.WriteFile(filepath.Join(inDir, "go_pii.key"), goKey, 0o600))
	}
	for _, tc := range piiTestCases {
		blob := piiSeal(goKey, tc.plain, tc.uid, tc.field)
		got, err := piiOpen(goKey, blob, tc.uid, tc.field)
		must(err)
		if got != tc.plain {
			panic("self roundtrip mismatch")
		}
		if inDir != "" {
			must(os.WriteFile(filepath.Join(inDir, "go_pii_"+tc.id+".bin"), blob, 0o600))
		}
		line("pii_interop", tc.id, strconv.FormatInt(tc.uid, 10), tc.field, hs(tc.plain), strconv.Itoa(len(blob)))
	}

	// 9. RoleChannelSettings.Valid() parity.
	settingsCases := []struct {
		name string
		s    store.RoleChannelSettings
	}{
		{"valid_basic", store.RoleChannelSettings{Name: "General", Topic: "Welcome", Description: "Desc", OrderIndex: 1, MaxClients: 10, SlowModeSeconds: 5, OpusBitrate: 48000}},
		{"empty_name", store.RoleChannelSettings{Name: "   "}},
		{"nul_topic", store.RoleChannelSettings{Name: "General", Topic: "bad\x00topic"}},
		{"nul_desc", store.RoleChannelSettings{Name: "General", Description: "bad\x00desc"}},
		{"neg_slowmode", store.RoleChannelSettings{Name: "General", SlowModeSeconds: -1}},
		{"neg_max_clients", store.RoleChannelSettings{Name: "General", MaxClients: -1}},
		{"excess_bitrate", store.RoleChannelSettings{Name: "General", OpusBitrate: 510001}},
		{"max_bitrate", store.RoleChannelSettings{Name: "General", OpusBitrate: 510000}},
	}
	for _, tc := range settingsCases {
		line("role_channel_settings_valid", tc.name, strconv.FormatBool(tc.s.Valid()))
	}

	// 10. NormalizeDeviceName parity.
	for _, tc := range []struct {
		name string
		in   string
	}{
		{"empty", ""},
		{"spaces", "   \t\n  "},
		{"collapse", "  My\t\nDesktop   App  "},
		{"exact_64", strings.Repeat("a", 64)},
		{"over_64", strings.Repeat("a", 70)},
		{"utf8_over_64", strings.Repeat("ü", 70)},
	} {
		line("norm_dev_name", tc.name, hs(tc.in), hs(store.NormalizeDeviceName(tc.in)))
	}

	// 11. CanonicalDeviceKey parity.
	rawKey := make([]byte, 32)
	for i := range rawKey {
		rawKey[i] = byte(i + 1)
	}
	canonPEM := string(pem.EncodeToMemory(&pem.Block{Type: "PUBLIC KEY", Bytes: rawKey}))
	wrappedPEM := "prefix\n-----BEGIN PUBLIC KEY-----\r\n" + base64.StdEncoding.EncodeToString(rawKey)[:20] + "\r\n" + base64.StdEncoding.EncodeToString(rawKey)[20:] + "\r\n-----END PUBLIC KEY-----\r\nsuffix\n"
	headerPEM := "-----BEGIN PUBLIC KEY-----\nFoo: bar\n\n" + base64.StdEncoding.EncodeToString(rawKey) + "\n-----END PUBLIC KEY-----\n"
	wrongTypePEM := string(pem.EncodeToMemory(&pem.Block{Type: "PRIVATE KEY", Bytes: rawKey}))
	shortKeyPEM := string(pem.EncodeToMemory(&pem.Block{Type: "PUBLIC KEY", Bytes: rawKey[:31]}))
	for _, tc := range []struct {
		name string
		in   string
	}{
		{"canonical", canonPEM},
		{"wrapped_with_junk", wrappedPEM},
		{"with_headers", headerPEM},
		{"wrong_type", wrongTypePEM},
		{"short_31", shortKeyPEM},
		{"opaque_string", "not-a-pem-key"},
	} {
		got, ok := store.CanonicalDeviceKey(tc.in)
		line("canon_dev_key", tc.name, hs(tc.in), strconv.FormatBool(ok), hs(got))
	}

	// 12. DMTrusted parity (valid chain, broken intermediate, fallback on invalid root).
	makeDevKey := func(seed byte) (ed25519.PrivateKey, string, string) {
		s := make([]byte, 32)
		s[0] = seed
		s[31] = seed*17 + 3
		priv := ed25519.NewKeyFromSeed(s)
		pub := priv.Public().(ed25519.PublicKey)
		pubPEM := string(pem.EncodeToMemory(&pem.Block{Type: "PUBLIC KEY", Bytes: pub}))
		x := make([]byte, 32)
		for i := range x {
			x[i] = seed + 7
		}
		x[0] &= 248
		x[31] = (x[31] & 127) | 64
		return priv, pubPEM, base64.StdEncoding.EncodeToString(x)
	}
	rootPriv, rootPEM, rootX := makeDevKey(1)
	childPriv, childPEM, childX := makeDevKey(2)
	_, grandPEM, grandX := makeDevKey(3)
	childSig := ed25519.Sign(rootPriv, netproto.DeviceApprovalTranscript("alice", "root", childPEM, childX))
	grandSig := ed25519.Sign(childPriv, netproto.DeviceApprovalTranscript("alice", "child", grandPEM, grandX))
	rootDev := store.Device{DeviceID: "root", Kind: store.DeviceKindDesktop, Ed25519Public: rootPEM, X25519Public: rootX, FirstDevice: true}
	childDev := store.Device{DeviceID: "child", Kind: store.DeviceKindWeb, Ed25519Public: childPEM, X25519Public: childX, ApprovedBy: "root", ApprovalSignature: childSig}
	grandDev := store.Device{DeviceID: "grand", Kind: store.DeviceKindWeb, Ed25519Public: grandPEM, X25519Public: grandX, ApprovedBy: "child", ApprovalSignature: grandSig}
	unapprovedDev := store.Device{DeviceID: "unapproved", Kind: store.DeviceKindWeb, Ed25519Public: grandPEM, X25519Public: grandX}
	revokedChild := childDev
	revokedChild.RevokedAt = time.Unix(1700000000, 0).UTC()

	dmIDs := func(ds []store.Device) string {
		ids := make([]string, len(ds))
		for i, d := range ds {
			ids[i] = d.DeviceID
		}
		return strings.Join(ids, ",")
	}
	line("dm_trusted", "full_chain", dmIDs(store.DMTrusted("alice", []store.Device{rootDev, childDev, grandDev, unapprovedDev})))
	line("dm_trusted", "revoked_intermediate", dmIDs(store.DMTrusted("alice", []store.Device{rootDev, revokedChild, grandDev})))
	line("dm_trusted", "invalid_root_fallback", dmIDs(store.DMTrusted("alice", []store.Device{childDev, unapprovedDev})))

	// 13. Olm pendingLimit math (1/16 control reserve).
	for _, tc := range []struct {
		limit   int64
		control bool
	}{
		{store.OlmPendingGlobalBytes, false},
		{store.OlmPendingGlobalBytes, true},
		{store.OlmPendingAccountBytes, false},
		{store.OlmPendingDeviceBytes, false},
		{0, false},
		{15, false},
		{16, false},
		{17, false},
	} {
		got := tc.limit
		if !tc.control {
			got = tc.limit - int64(float64(tc.limit)*(1.0/16))
		}
		line("olm_pending_limit", strconv.FormatInt(tc.limit, 10), strconv.FormatBool(tc.control), strconv.FormatInt(got, 10))
	}

	// 14. OlmKeyLifecycle proof JSON + SHA-256 parity (including HTML-escaped characters).
	for _, tc := range []struct {
		name   string
		server string
		device string
		epoch  int64
		keyID  string
		state  string
	}{
		{"basic", "tls-sha256:" + strings.Repeat("a", 64), "dev-1", 1, "AAAAAAAAAAA", "closed"},
		{"html_chars", "tls-sha256:" + strings.Repeat("b", 64), `dev<"1">&`, 42, "key&id", "available"},
	} {
		rec := store.OlmKeyLifecycle{
			Server:       tc.server,
			Device:       tc.device,
			AccountEpoch: tc.epoch,
			KeyID:        tc.keyID,
			State:        tc.state,
		}
		b, err := json.Marshal(rec)
		must(err)
		line("olm_key_lifecycle_proof", tc.name, hs(tc.server), hs(tc.device), strconv.FormatInt(tc.epoch, 10), hs(tc.keyID), tc.state, admission.Digest(b))
	}

	// 15. Binary (non-UTF-8) Web Push auth secret PII interop.
	rawPushAuth := []byte{0xff, 0x00, 0xfe, 0x80, 0x7f, 0x01, 0x99, 0xab, 0xcd, 0xef, 0x10, 0x20, 0x30, 0x40, 0x50, 0x60}
	pushDevID := "web-device-1"
	pushAAD := []byte("voicx:push:" + pushDevID + ":auth")
	pushBlob := piiSealAAD(goKey, rawPushAuth, pushAAD)
	openedPush, err := piiOpenAAD(goKey, pushBlob, pushAAD)
	must(err)
	if !bytes.Equal(openedPush, rawPushAuth) {
		panic("push auth self roundtrip mismatch")
	}
	if inDir != "" {
		must(os.WriteFile(filepath.Join(inDir, "go_push_auth.bin"), pushBlob, 0o600))
	}
	line("push_auth_interop", pushDevID, h(rawPushAuth), strconv.Itoa(len(pushBlob)))

	// 16. OlmResetReceipt.digest JSON canonicalization parity (HTML & line-separator escaping).
	resetSig := make([]byte, 64)
	for i := range resetSig {
		resetSig[i] = byte(i + 1)
	}
	for _, tc := range []struct {
		name         string
		transitionID string
	}{
		{"plain", "reset-1"},
		{"html_and_linesep", "reset-<1>&2>\u2028\u2029"},
	} {
		rec := olmdir.Reset{
			Version:           olmdir.ResetVersion,
			Server:            "tls-sha256:" + strings.Repeat("a", 64),
			Principal:         "alice",
			Device:            "dev-1",
			TransitionID:      tc.transitionID,
			OldEpoch:          1,
			OldIdentity:       strings.Repeat("A", 43),
			OldSigning:        strings.Repeat("B", 43),
			NewEpoch:          2,
			NewIdentity:       strings.Repeat("C", 43),
			NewSigning:        strings.Repeat("D", 43),
			Generation:        2,
			PublicationDigest: strings.Repeat("e", 64),
			Reason:            "lost",
			Signature:         resetSig,
		}
		b, err := json.Marshal(rec)
		must(err)
		line("olm_reset_digest", tc.name, hs(tc.transitionID), admission.Digest(b))
	}
}
